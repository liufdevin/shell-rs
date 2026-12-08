use super::*;

fn settings(provider: Provider) -> Settings {
    Settings {
        enabled: true,
        provider,
        ..Settings::default()
    }
}

fn request(provider: Provider, text: &str) -> Request {
    build_request(
        text,
        &settings(provider),
        &Credentials::new("app".into(), "secret".into()),
        "salt",
        "1700000000",
    )
    .unwrap()
}

#[test]
fn providers_build_requests_with_their_own_authentication_and_language_codes() {
    assert!(!Provider::DeepLWeb.needs_key());
    assert_eq!(
        serde_json::from_str::<Provider>("\"deepl-free\"").unwrap(),
        Provider::DeepLWeb
    );
    let baidu = request(Provider::Baidu, "hello");
    let fields: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(baidu.body.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(fields["to"], "zh");
    assert_eq!(fields["sign"], "4b7f3b8c77b5ee6a7a54cc35699d1fd1");
    assert!(!baidu.url.contains("secret"));
    let youdao = request(Provider::Youdao, "hello");
    let fields: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(youdao.body.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(fields["to"], "zh-CHS");
    assert_eq!(
        fields["sign"],
        format!(
            "{:x}",
            sha2::Sha256::digest(b"apphellosalt1700000000secret")
        )
    );
    assert_eq!(fields["strict"], "true");
    let cloud = request(Provider::GoogleCloud, "hello");
    assert!(cloud.headers.contains(&("X-Goog-Api-Key", "secret".into())));
    assert!(!cloud.url.contains("secret"));
    let web = request(Provider::DeepLWeb, "hello");
    let pro = request(Provider::DeepLPro, "hello");
    assert_eq!(web.url, "https://oneshot-free.www.deepl.com/v1/translate");
    assert!(pro.url.starts_with("https://api.deepl.com/"));
    assert!(
        pro.headers
            .contains(&("Authorization", "DeepL-Auth-Key secret".into()))
    );
    assert!(web.headers.contains(&("Authorization", "None".into())));
    let body: Value = serde_json::from_str(&web.body).unwrap();
    assert_eq!(body["target_lang"], "zh-Hans");
    assert_eq!(body["usage_type"], "translate");
    assert_eq!(body["app_information"]["app_version"], "26.52");
    assert!(body.get("source_lang").is_none());
    let no_credentials = build_request(
        "hello",
        &settings(Provider::DeepLWeb),
        &Credentials::new(String::new(), String::new()),
        "salt",
        "1700000000",
    );
    assert!(no_credentials.is_ok());
    assert!(matches!(
        build_request(
            &"a".repeat(1_501),
            &settings(Provider::DeepLWeb),
            &Credentials::new(String::new(), String::new()),
            "salt",
            "1700000000",
        ),
        Err(Error::ProviderLimit(1_500))
    ));
}

#[test]
fn signing_counts_unicode_characters_and_query_values_are_encoded() {
    let text = "一二三四五六七八九十甲乙丙丁戊己庚辛壬癸天地";
    assert_eq!(
        youdao_input(text),
        "一二三四五六七八九十22丙丁戊己庚辛壬癸天地"
    );
    assert_eq!(youdao_input("你好"), "你好");
    assert_eq!(youdao_input("abcdefghijklmnopqrst"), "abcdefghijklmnopqrst");
    let google = request(Provider::GoogleWeb, "a&b=你\nnext");
    let url = url::Url::parse(&google.url).unwrap();
    let fields: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(fields["q"], "a&b=你\nnext");
    assert!(!fields.contains_key("key"));
}

#[test]
fn parses_each_service_and_joins_google_segments_without_adding_linebreaks() {
    for (provider, response) in [
        (
            Provider::GoogleWeb,
            json!([[["你", "you"], ["好", "hello"]], null, "en"]),
        ),
        (
            Provider::GoogleCloud,
            json!({"data":{"translations":[{"translatedText":"你好","detectedSourceLanguage":"en"}]}}),
        ),
        (
            Provider::Baidu,
            json!({"from":"en","trans_result":[{"dst":"你好"}]}),
        ),
        (
            Provider::Youdao,
            json!({"errorCode":"0","translation":["你好"],"l":"en2zh-CHS"}),
        ),
        (
            Provider::DeepLWeb,
            json!({"translations":[{"text":"你好","detected_source_language":"EN"}]}),
        ),
        (
            Provider::DeepLPro,
            json!({"translations":[{"text":"你好","detected_source_language":"EN"}]}),
        ),
    ] {
        let translated = parse_response(provider, Language::Chinese, &response).unwrap();
        assert_eq!(translated.text(), "你好");
        assert!(!translated.is_dictionary());
    }
}

#[test]
fn dictionary_only_returns_the_requested_direction_and_never_substitutes_web_examples() {
    let value = json!({"ec":{"word":[{"trs":[{"tr":[{"l":{"i":["n. 许可","允许"]}}]}]}]},"web_trans":{"secret":"unrelated"}});
    let translated = parse_response(Provider::YoudaoDictionary, Language::Chinese, &value).unwrap();
    assert_eq!(translated.text(), "n. 许可\n允许");
    assert!(translated.is_dictionary());
    assert!(matches!(
        parse_response(Provider::YoudaoDictionary, Language::English, &value),
        Err(Error::NoResult)
    ));
    let chinese = json!({"ce":{"word":{"trs":[{"tr":[{"l":{"i":["",{"#text":"permission","@href":"app:ds:permission"}]}}]}]}}});
    assert_eq!(
        parse_response(Provider::YoudaoDictionary, Language::English, &chinese)
            .unwrap()
            .text(),
        "permission"
    );
}

#[test]
fn rejects_invalid_requests_before_network_and_classifies_service_errors() {
    let credentials = Credentials::new(String::new(), String::new());
    assert!(matches!(
        build_request(" ", &settings(Provider::GoogleWeb), &credentials, "", ""),
        Err(Error::Empty)
    ));
    assert!(matches!(
        build_request(
            &"x".repeat(MAX_TEXT_BYTES + 1),
            &settings(Provider::GoogleWeb),
            &credentials,
            "",
            ""
        ),
        Err(Error::TooLong)
    ));
    assert!(matches!(
        build_request("hello", &settings(Provider::Baidu), &credentials, "", ""),
        Err(Error::MissingCredentials)
    ));
    assert!(matches!(
        build_request(
            "line\nline",
            &settings(Provider::YoudaoDictionary),
            &credentials,
            "",
            ""
        ),
        Err(Error::DictionaryQuery)
    ));
    assert!(matches!(
        parse_response(
            Provider::Baidu,
            Language::Chinese,
            &json!({"error_code":"54003"})
        ),
        Err(Error::RateLimited)
    ));
    assert!(matches!(
        parse_response(
            Provider::Youdao,
            Language::Chinese,
            &json!({"errorCode":"202"})
        ),
        Err(Error::Authentication)
    ));
    assert_eq!(check_status(429), Err(Error::RateLimited));
    assert_eq!(check_status(456), Err(Error::Quota));
    assert!(matches!(
        parse_response(
            Provider::GoogleWeb,
            Language::Chinese,
            &json!({"unexpected":"shape"})
        ),
        Err(Error::InvalidResponse)
    ));
    let defaults: Settings = serde_json::from_str("{}").unwrap();
    assert!(!defaults.enabled);
    assert!(matches!(
        build_request("hello", &defaults, &credentials, "", ""),
        Err(Error::Disabled)
    ));
}

#[test]
fn documents_split_on_line_boundaries_and_keep_fenced_code_whole() {
    let text = "First paragraph.\n\n```sh\necho hello\n```\n\nSecond paragraph.";
    let parts = document_parts(text);
    assert_eq!(
        parts.iter().map(DocumentPart::text).collect::<String>(),
        text
    );
    assert_eq!(
        parts
            .iter()
            .map(|part| (part.text(), part.is_translatable()))
            .collect::<Vec<_>>(),
        vec![
            ("First paragraph.\n\n", true),
            ("```sh\necho hello\n```\n", false),
            ("\nSecond paragraph.", true),
        ]
    );
}

#[test]
fn long_documents_stay_under_the_request_limit_and_preserve_utf8() {
    let text = "中文段落。\n".repeat(1_000);
    let parts = document_parts(&text);
    assert_eq!(
        parts.iter().map(DocumentPart::text).collect::<String>(),
        text
    );
    assert!(
        parts
            .iter()
            .all(|part| part.text().len() <= DOCUMENT_CHUNK_BYTES)
    );
    assert!(parts.iter().all(DocumentPart::is_translatable));
}

struct TrimmingLineTranslator;

impl Translator for TrimmingLineTranslator {
    fn translate(&self, text: &str, _: &Settings, _: &Credentials) -> Result<Translation, Error> {
        // Mimics providers like Baidu that trim surrounding newlines and strip
        // blank lines between paragraphs.
        let lines: Vec<String> = text
            .trim()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| format!("译:{line}"))
            .collect();
        Ok(Translation::new(lines.join("\n")))
    }
}

#[test]
fn translate_document_part_preserves_chunk_and_paragraph_breaks() {
    let text = "First paragraph.\r\n\r\nSecond line.\r\n\r\n```sh\r\necho hello\r\n```\r\n\r\nThird paragraph.\r\n";
    let parts = document_parts_with_limit(text, 64);
    let config = settings(Provider::Baidu);
    let credentials = Credentials::new("app".into(), "secret".into());
    let output: String = parts
        .iter()
        .map(|part| {
            translate_document_part(&TrimmingLineTranslator, part, &config, &credentials).unwrap()
        })
        .collect();
    assert_eq!(
        output,
        "译:First paragraph.\n\n译:Second line.\n\n```sh\necho hello\n```\n\n译:Third paragraph.\n"
    );
}

#[test]
fn translate_document_part_skips_blank_only_parts_without_failing() {
    let text = "```sh\necho hi\n```\n\n\n";
    let parts = document_parts(text);
    let config = settings(Provider::GoogleWeb);
    let credentials = Credentials::new(String::new(), String::new());
    let output: String = parts
        .iter()
        .map(|part| {
            translate_document_part(&TrimmingLineTranslator, part, &config, &credentials).unwrap()
        })
        .collect();
    assert_eq!(output, text);
}

#[test]
#[ignore = "contacts public translation endpoints with synthetic text"]
fn live_keyless_services_translate_synthetic_text() {
    let credentials = Credentials::new(String::new(), String::new());
    for provider in [
        Provider::GoogleWeb,
        Provider::DeepLWeb,
        Provider::YoudaoDictionary,
    ] {
        let result = HttpTranslator
            .translate("permission", &settings(provider), &credentials)
            .unwrap();
        assert!(!result.text().trim().is_empty());
        assert!(
            result
                .text()
                .chars()
                .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
        );
        println!("{}: {}", provider.key(), result.text());
    }
}
