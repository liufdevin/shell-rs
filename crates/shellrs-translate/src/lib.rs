use std::io::Read;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

pub const MAX_TEXT_BYTES: usize = 4_000;
pub const MAX_DOCUMENT_BYTES: usize = 1_000_000;
pub const DOCUMENT_CHUNK_BYTES: usize = 3_000;
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const DEEPL_WEB_TEXT_LIMIT: usize = 1_500;
const DEEPL_APP_VERSION: &str = "26.52";
const DEEPL_APP_BUILD: &str = "5443737";
const DEEPL_OS_VERSION: &str = "26.0";

fn deepl_instance_id() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

fn deepl_session_id() -> &'static str {
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentPart {
    text: String,
    translate: bool,
}

impl DocumentPart {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_translatable(&self) -> bool {
        self.translate
    }
}

/// Split a document into chunks small enough for one translation request.
/// Fenced code blocks are kept whole and marked for copying unchanged.
pub fn document_parts(text: &str) -> Vec<DocumentPart> {
    document_parts_with_limit(text, DOCUMENT_CHUNK_BYTES)
}

pub fn document_parts_with_limit(text: &str, limit: usize) -> Vec<DocumentPart> {
    let limit = limit.max(1);
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
        if in_fence || fence {
            flush_document_part(&mut parts, &mut current, limit);
            push_document_part(&mut parts, line, false, limit);
            if fence {
                in_fence = !in_fence;
            }
            continue;
        }
        if !current.is_empty() && current.len() + line.len() > limit {
            flush_document_part(&mut parts, &mut current, limit);
        }
        if line.len() > limit {
            flush_document_part(&mut parts, &mut current, limit);
            let mut start = 0;
            while start < line.len() {
                let mut end = (start + limit).min(line.len());
                while end > start && !line.is_char_boundary(end) {
                    end -= 1;
                }
                if end == start {
                    end = line[start..]
                        .char_indices()
                        .nth(1)
                        .map_or(line.len(), |(offset, _)| start + offset);
                }
                push_document_part(&mut parts, &line[start..end], true, limit);
                start = end;
            }
        } else {
            current.push_str(line);
        }
    }
    flush_document_part(&mut parts, &mut current, limit);
    parts
}

fn flush_document_part(parts: &mut Vec<DocumentPart>, current: &mut String, limit: usize) {
    if current.is_empty() {
        return;
    }
    let text = std::mem::take(current);
    push_document_part(parts, &text, true, limit);
}

fn push_document_part(parts: &mut Vec<DocumentPart>, text: &str, translate: bool, limit: usize) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = parts.last_mut()
        && last.translate == translate
        && last.text.len() + text.len() <= limit
    {
        last.text.push_str(text);
        return;
    }
    parts.push(DocumentPart {
        text: text.to_owned(),
        translate,
    });
}

/// Splits leading and trailing line-break runs (`\r` / `\n`) around the
/// translatable body so providers that trim their input cannot drop paragraph
/// breaks between chunks or around fenced code blocks.
pub fn split_edge_newlines(text: &str) -> (&str, &str, &str) {
    let start = text
        .find(|ch: char| ch != '\n' && ch != '\r')
        .unwrap_or(text.len());
    let rest = &text[start..];
    let end = rest
        .rfind(|ch: char| ch != '\n' && ch != '\r')
        .map_or(0, |idx| {
            idx + rest[idx..].chars().next().map_or(0, char::len_utf8)
        });
    (&text[..start], &rest[..end], &rest[end..])
}

/// Translates one [`DocumentPart`] while keeping its surrounding line breaks
/// and internal paragraph breaks intact.
///
/// Non-translatable parts (fenced code blocks) and whitespace-only parts are
/// returned verbatim without issuing a request.
pub fn translate_document_part(
    translator: &dyn Translator,
    part: &DocumentPart,
    settings: &Settings,
    credentials: &Credentials,
) -> Result<String, Error> {
    let normalized;
    let source = if part.text().contains('\r') {
        normalized = part.text().replace("\r\n", "\n").replace('\r', "\n");
        normalized.as_str()
    } else {
        part.text()
    };
    if !part.is_translatable() {
        return Ok(source.to_owned());
    }
    let (leading, body, trailing) = split_edge_newlines(source);
    if body.trim().is_empty() {
        return Ok(source.to_owned());
    }
    let translation = translator.translate(body, settings, credentials)?;
    let translated_raw = translation.text().replace("\r\n", "\n").replace('\r', "\n");
    let (_, translated_body, _) = split_edge_newlines(&translated_raw);
    let restored = restore_blank_lines(body, translated_body);
    let mut output = String::with_capacity(leading.len() + restored.len() + trailing.len());
    output.push_str(leading);
    output.push_str(&restored);
    output.push_str(trailing);
    Ok(output)
}

/// Some translation APIs (such as Baidu's `trans_result`) strip empty lines
/// between paragraphs and return only one translated entry per non-empty line.
/// When the source contained blank lines, the translation dropped all of them,
/// and the non-empty line counts still match 1:1, put the blank lines back in
/// their original positions.
fn restore_blank_lines(source: &str, translated: &str) -> String {
    let source_lines: Vec<&str> = source.split('\n').collect();
    if !source_lines.iter().any(|line| line.trim().is_empty()) {
        return translated.to_owned();
    }
    let translated_lines: Vec<&str> = translated.split('\n').collect();
    if translated_lines.iter().any(|line| line.trim().is_empty()) {
        return translated.to_owned();
    }
    let source_non_empty = source_lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count();
    if source_non_empty != translated_lines.len() {
        return translated.to_owned();
    }
    let mut next_translated = translated_lines.into_iter();
    let mut restored = Vec::with_capacity(source_lines.len());
    for line in source_lines {
        if line.trim().is_empty() {
            restored.push("");
        } else {
            restored.push(next_translated.next().unwrap_or_default());
        }
    }
    restored.join("\n")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    #[default]
    GoogleWeb,
    YoudaoDictionary,
    GoogleCloud,
    Baidu,
    Youdao,
    #[serde(alias = "deepl-free")]
    DeepLWeb,
    DeepLPro,
}

impl Provider {
    pub const ALL: &'static [Self] = &[
        Self::GoogleWeb,
        Self::YoudaoDictionary,
        Self::GoogleCloud,
        Self::Baidu,
        Self::Youdao,
        Self::DeepLWeb,
        Self::DeepLPro,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::GoogleWeb => "google-web",
            Self::YoudaoDictionary => "youdao-dictionary",
            Self::GoogleCloud => "google-cloud",
            Self::Baidu => "baidu",
            Self::Youdao => "youdao",
            Self::DeepLWeb => "deepl-web",
            Self::DeepLPro => "deepl-pro",
        }
    }

    pub fn needs_key(self) -> bool {
        !matches!(
            self,
            Self::GoogleWeb | Self::YoudaoDictionary | Self::DeepLWeb
        )
    }

    pub fn needs_app_id(self) -> bool {
        matches!(self, Self::Baidu | Self::Youdao)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    #[default]
    Auto,
    Chinese,
    TraditionalChinese,
    English,
    Japanese,
    Korean,
    German,
    French,
    Spanish,
    Russian,
}

impl Language {
    pub const ALL: &'static [Self] = &[
        Self::Auto,
        Self::Chinese,
        Self::TraditionalChinese,
        Self::English,
        Self::Japanese,
        Self::Korean,
        Self::German,
        Self::French,
        Self::Spanish,
        Self::Russian,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Chinese => "zh-CN",
            Self::TraditionalChinese => "zh-TW",
            Self::English => "en",
            Self::Japanese => "ja",
            Self::Korean => "ko",
            Self::German => "de",
            Self::French => "fr",
            Self::Spanish => "es",
            Self::Russian => "ru",
        }
    }

    fn for_provider(self, provider: Provider, source: bool) -> String {
        match provider {
            Provider::Baidu => match self {
                Self::Chinese => "zh",
                Self::TraditionalChinese => "cht",
                Self::Japanese => "jp",
                Self::Korean => "kor",
                Self::French => "fra",
                Self::Spanish => "spa",
                _ => self.code(),
            }
            .to_owned(),
            Provider::Youdao => match self {
                Self::Chinese => "zh-CHS",
                Self::TraditionalChinese => "zh-CHT",
                _ => self.code(),
            }
            .to_owned(),
            Provider::DeepLWeb => match (self, source) {
                (Self::Chinese, true) | (Self::TraditionalChinese, true) => "zh".to_owned(),
                (Self::Chinese, false) => "zh-Hans".to_owned(),
                (Self::TraditionalChinese, false) => "zh-Hant".to_owned(),
                (Self::English, true) => "en".to_owned(),
                (Self::English, false) => "en-US".to_owned(),
                _ => self.code().to_ascii_lowercase(),
            },
            Provider::DeepLPro => match (self, source) {
                (Self::Chinese | Self::TraditionalChinese, true) => "ZH".to_owned(),
                (Self::Chinese, false) => "ZH-HANS".to_owned(),
                (Self::TraditionalChinese, false) => "ZH-HANT".to_owned(),
                _ => self.code().to_ascii_uppercase(),
            },
            _ => self.code().to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Settings {
    pub enabled: bool,
    pub provider: Provider,
    pub source: Language,
    pub target: Language,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: Provider::default(),
            source: Language::Auto,
            target: Language::Chinese,
        }
    }
}

pub struct Credentials {
    app_id: Zeroizing<String>,
    key: Zeroizing<String>,
}

impl Credentials {
    pub fn new(app_id: String, key: String) -> Self {
        Self {
            app_id: Zeroizing::new(app_id),
            key: Zeroizing::new(key),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Translation {
    text: String,
    source: Option<String>,
    dictionary: bool,
}

impl Translation {
    pub fn new(text: String) -> Self {
        Self {
            text,
            source: None,
            dictionary: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }
    pub fn is_dictionary(&self) -> bool {
        self.dictionary
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Disabled,
    Empty,
    TooLong,
    ProviderLimit(usize),
    MissingCredentials,
    UnsupportedLanguage,
    DictionaryQuery,
    NoResult,
    Network,
    Timeout,
    RateLimited,
    Authentication,
    Quota,
    Http(u16),
    Service(String),
    InvalidResponse,
    Cancelled,
}

pub trait Translator: Send + Sync + 'static {
    fn translate(
        &self,
        text: &str,
        settings: &Settings,
        credentials: &Credentials,
    ) -> Result<Translation, Error>;
}

#[derive(Default)]
pub struct HttpTranslator;

impl Translator for HttpTranslator {
    fn translate(
        &self,
        text: &str,
        settings: &Settings,
        credentials: &Credentials,
    ) -> Result<Translation, Error> {
        let salt = uuid::Uuid::new_v4().to_string();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        let request = build_request(text, settings, credentials, &salt, &timestamp)?;
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("ShellLF/translation")
            .build()
            .map_err(network_error)?;
        let get = matches!(request.method, reqwest::Method::GET);
        let mut builder = client.request(request.method, &request.url);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        let response = if get {
            builder.send().map_err(network_error)?
        } else {
            builder
                .body(request.body.to_string())
                .send()
                .map_err(network_error)?
        };
        check_status(response.status().as_u16())?;
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Network)?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(Error::InvalidResponse);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
        parse_response(settings.provider, settings.target, &value)
    }
}

fn network_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::Timeout
    } else {
        Error::Network
    }
}

struct Request {
    method: reqwest::Method,
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Zeroizing<String>,
}

fn form(fields: &[(&str, &str)]) -> Zeroizing<String> {
    Zeroizing::new(
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish(),
    )
}

fn build_request(
    text: &str,
    settings: &Settings,
    credentials: &Credentials,
    salt: &str,
    timestamp: &str,
) -> Result<Request, Error> {
    if !settings.enabled {
        return Err(Error::Disabled);
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Empty);
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(Error::TooLong);
    }
    if settings.target == Language::Auto {
        return Err(Error::UnsupportedLanguage);
    }
    let provider = settings.provider;
    if provider == Provider::DeepLWeb && text.encode_utf16().count() > DEEPL_WEB_TEXT_LIMIT {
        return Err(Error::ProviderLimit(DEEPL_WEB_TEXT_LIMIT));
    }
    if provider.needs_key()
        && (credentials.key.trim().is_empty()
            || (provider.needs_app_id() && credentials.app_id.trim().is_empty()))
    {
        return Err(Error::MissingCredentials);
    }
    let from = settings.source.for_provider(provider, true);
    let to = settings.target.for_provider(provider, false);
    let mut request = Request {
        method: reqwest::Method::POST,
        url: String::new(),
        headers: vec![(
            "Content-Type",
            "application/x-www-form-urlencoded".to_owned(),
        )],
        body: Zeroizing::new(String::new()),
    };
    match provider {
        Provider::GoogleWeb => {
            request.method = reqwest::Method::GET;
            let query = form(&[
                ("client", "gtx"),
                ("sl", &from),
                ("tl", &to),
                ("dt", "t"),
                ("q", text),
            ]);
            request.url = format!(
                "https://translate.googleapis.com/translate_a/single?{}",
                query.as_str()
            );
        }
        Provider::YoudaoDictionary => {
            if !matches!(settings.target, Language::Chinese | Language::English) {
                return Err(Error::UnsupportedLanguage);
            }
            if text.chars().count() > 128 || text.contains(['\r', '\n']) {
                return Err(Error::DictionaryQuery);
            }
            request.method = reqwest::Method::GET;
            let query = form(&[("q", text), ("jsonversion", "2")]);
            request.url = format!("https://dict.youdao.com/jsonapi?{}", query.as_str());
        }
        Provider::GoogleCloud => {
            request.url = "https://translation.googleapis.com/language/translate/v2".to_owned();
            request
                .headers
                .push(("X-Goog-Api-Key", credentials.key.to_string()));
            let mut fields = vec![("q", text), ("target", &to), ("format", "text")];
            if settings.source != Language::Auto {
                fields.push(("source", &from));
            }
            request.body = form(&fields);
        }
        Provider::Baidu => {
            request.url = "https://fanyi-api.baidu.com/api/trans/vip/translate".to_owned();
            let mut signed = Zeroizing::new(String::new());
            for part in [
                credentials.app_id.as_str(),
                text,
                salt,
                credentials.key.as_str(),
            ] {
                signed.push_str(part);
            }
            let sign = format!("{:x}", md5::compute(signed.as_bytes()));
            request.body = form(&[
                ("q", text),
                ("from", &from),
                ("to", &to),
                ("appid", &credentials.app_id),
                ("salt", salt),
                ("sign", &sign),
            ]);
        }
        Provider::Youdao => {
            request.url = "https://openapi.youdao.com/api".to_owned();
            let input = youdao_input(text);
            let mut hash = Sha256::new();
            for part in [
                credentials.app_id.as_str(),
                &input,
                salt,
                timestamp,
                credentials.key.as_str(),
            ] {
                hash.update(part.as_bytes());
            }
            let sign = format!("{:x}", hash.finalize());
            request.body = form(&[
                ("q", text),
                ("from", &from),
                ("to", &to),
                ("appKey", &credentials.app_id),
                ("salt", salt),
                ("curtime", timestamp),
                ("signType", "v3"),
                ("sign", &sign),
                ("strict", "true"),
            ]);
        }
        Provider::DeepLWeb => {
            request.url = "https://oneshot-free.www.deepl.com/v1/translate".to_owned();
            request.headers = vec![
                ("Content-Type", "application/json".to_owned()),
                ("Authorization", "None".to_owned()),
                (
                    "User-Agent",
                    format!("DeepL/{DEEPL_APP_VERSION} CFNetwork/3826.600.41 Darwin/25.0.0"),
                ),
                ("Accept", "*/*".to_owned()),
                ("Accept-Language", "en-US,en;q=0.9".to_owned()),
                ("x-app-os-version", DEEPL_OS_VERSION.to_owned()),
                ("x-app-instance-id", deepl_instance_id().to_owned()),
                ("x-app-session-id", deepl_session_id().to_owned()),
            ];
            let mut body = json!({
                "text": [text],
                "target_lang": to,
                "usage_type": "translate",
                "app_information": {
                    "os": "iOS",
                    "os_version": DEEPL_OS_VERSION,
                    "app_version": DEEPL_APP_VERSION,
                    "app_build": DEEPL_APP_BUILD,
                    "instance_id": deepl_instance_id(),
                }
            });
            if settings.source != Language::Auto {
                body["source_lang"] = from.into();
            }
            request.body = Zeroizing::new(body.to_string());
        }
        Provider::DeepLPro => {
            request.url = "https://api.deepl.com/v2/translate".to_owned();
            request.headers = vec![
                ("Content-Type", "application/json".to_owned()),
                (
                    "Authorization",
                    format!("DeepL-Auth-Key {}", credentials.key.as_str()),
                ),
            ];
            let mut body = json!({"text": [text], "target_lang": to});
            if settings.source != Language::Auto {
                body["source_lang"] = from.into();
            }
            request.body = Zeroizing::new(body.to_string());
        }
    }
    Ok(request)
}

fn youdao_input(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= 20 {
        return text.to_owned();
    }
    format!(
        "{}{}{}",
        characters[..10].iter().collect::<String>(),
        characters.len(),
        characters[characters.len() - 10..]
            .iter()
            .collect::<String>()
    )
}

fn check_status(status: u16) -> Result<(), Error> {
    match status {
        200..=299 => Ok(()),
        401 | 403 => Err(Error::Authentication),
        429 => Err(Error::RateLimited),
        456 => Err(Error::Quota),
        other => Err(Error::Http(other)),
    }
}

fn service_code(value: &Value) -> Option<String> {
    let code = value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|code| code.to_string()))?;
    (!code.is_empty() && code.len() <= 12 && code.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(code)
}

fn parse_response(
    provider: Provider,
    target: Language,
    value: &Value,
) -> Result<Translation, Error> {
    let error_code = match provider {
        Provider::Baidu => value.get("error_code"),
        Provider::Youdao => value.get("errorCode"),
        _ => None,
    };
    if let Some(code) = error_code
        .and_then(service_code)
        .filter(|code| code != "0" && code != "52000")
    {
        return Err(match (provider, code.as_str()) {
            (Provider::Baidu, "54003") | (Provider::Youdao, "411" | "412") => Error::RateLimited,
            (Provider::Baidu, "54004") | (Provider::Youdao, "401") => Error::Quota,
            (Provider::Baidu, "52003" | "54001")
            | (Provider::Youdao, "108" | "110" | "202" | "203") => Error::Authentication,
            _ => Error::Service(code),
        });
    }
    let (parts, source, dictionary): (Vec<&str>, Option<&str>, bool) = match provider {
        Provider::GoogleWeb => {
            let rows = value
                .get(0)
                .and_then(Value::as_array)
                .ok_or(Error::InvalidResponse)?;
            (
                rows.iter()
                    .filter_map(|row| row.get(0).and_then(Value::as_str))
                    .collect(),
                value.get(2).and_then(Value::as_str),
                false,
            )
        }
        Provider::GoogleCloud => {
            let rows = value
                .pointer("/data/translations")
                .and_then(Value::as_array)
                .ok_or(Error::InvalidResponse)?;
            (
                rows.iter()
                    .filter_map(|row| row["translatedText"].as_str())
                    .collect(),
                rows.first()
                    .and_then(|row| row["detectedSourceLanguage"].as_str()),
                false,
            )
        }
        Provider::Baidu => {
            let rows = value["trans_result"]
                .as_array()
                .ok_or(Error::InvalidResponse)?;
            (
                rows.iter().filter_map(|row| row["dst"].as_str()).collect(),
                value["from"].as_str(),
                false,
            )
        }
        Provider::Youdao => {
            let rows = value["translation"]
                .as_array()
                .ok_or(Error::InvalidResponse)?;
            (
                rows.iter().filter_map(Value::as_str).collect(),
                value["l"].as_str(),
                false,
            )
        }
        Provider::DeepLWeb | Provider::DeepLPro => {
            let rows = value["translations"]
                .as_array()
                .ok_or(Error::InvalidResponse)?;
            (
                rows.iter().filter_map(|row| row["text"].as_str()).collect(),
                rows.first()
                    .and_then(|row| row["detected_source_language"].as_str()),
                false,
            )
        }
        Provider::YoudaoDictionary => {
            let dictionary = if target == Language::English {
                "ce"
            } else {
                "ec"
            };
            let words = value.pointer(&format!("/{dictionary}/word"));
            let entries: Vec<&Value> = match words {
                Some(Value::Array(words)) => words.iter().collect(),
                Some(word @ Value::Object(_)) => vec![word],
                _ => Vec::new(),
            };
            let mut parts = Vec::new();
            for word in entries {
                if let Some(rows) = word["trs"].as_array() {
                    for row in rows {
                        if let Some(items) = row["tr"].as_array() {
                            for item in items {
                                if let Some(meaning) = item.pointer("/l/i") {
                                    if let Some(values) = meaning.as_array() {
                                        parts.extend(
                                            values
                                                .iter()
                                                .filter_map(|value| {
                                                    value
                                                        .as_str()
                                                        .or_else(|| value["#text"].as_str())
                                                })
                                                .filter(|text| !text.trim().is_empty()),
                                        );
                                    } else if let Some(text) = meaning.as_str() {
                                        parts.push(text);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if parts.is_empty() {
                return Err(Error::NoResult);
            }
            (parts, None, true)
        }
    };
    let separator = if provider == Provider::GoogleWeb {
        ""
    } else {
        "\n"
    };
    let text = parts.join(separator);
    if text.trim().is_empty() {
        return Err(Error::NoResult);
    }
    Ok(Translation {
        text,
        source: source.map(str::to_owned),
        dictionary,
    })
}

#[cfg(test)]
mod tests;
