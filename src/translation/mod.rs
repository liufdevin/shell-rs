mod credentials;
mod document;
mod terminal;
mod view;

use std::sync::Arc;

use gpui_kit::SharedString;
pub use shellrs_translate::{
    Credentials, Error, HttpTranslator, Language, Provider, Settings, Translation, Translator,
};

use crate::i18n::t;

pub use credentials::{CredentialStore, SystemCredentialStore};
pub(crate) use document::open_document_dialog;
pub use terminal::{TerminalTranslationEvent, TerminalTranslationSource, TerminalTranslationView};
pub use view::{TranslationView, popup};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranslationCommand {
    Configure(Provider),
    SaveCredentials,
    ClearCredentials,
    Retry,
    Copy,
    Dismiss,
}

pub type SharedCredentialStore = Arc<dyn CredentialStore>;

#[derive(Clone, Copy, Default)]
pub struct TranslationEnabled(pub bool);

impl gpui_kit::Global for TranslationEnabled {}

pub fn provider_label(provider: Provider) -> SharedString {
    match provider {
        Provider::GoogleWeb => t!("translation.provider.google_web"),
        Provider::YoudaoDictionary => t!("translation.provider.youdao_dictionary"),
        Provider::GoogleCloud => "Google Cloud Translation".into(),
        Provider::Baidu => t!("translation.provider.baidu"),
        Provider::Youdao => t!("translation.provider.youdao"),
        Provider::DeepLWeb => t!("translation.provider.deepl_web"),
        Provider::DeepLPro => "DeepL API Pro".into(),
    }
}

pub fn language_label(language: Language) -> SharedString {
    match language {
        Language::Auto => t!("translation.language.auto"),
        Language::Chinese => t!("translation.language.zh"),
        Language::TraditionalChinese => t!("translation.language.zh_tw"),
        Language::English => t!("translation.language.en"),
        Language::Japanese => t!("translation.language.ja"),
        Language::Korean => t!("translation.language.ko"),
        Language::German => t!("translation.language.de"),
        Language::French => t!("translation.language.fr"),
        Language::Spanish => t!("translation.language.es"),
        Language::Russian => t!("translation.language.ru"),
    }
}

pub fn error_message(error: &Error) -> SharedString {
    match error {
        Error::Disabled => t!("translation.error.disabled"),
        Error::Empty => t!("translation.error.empty"),
        Error::TooLong => t!(
            "translation.error.too_long",
            limit = shellrs_translate::MAX_TEXT_BYTES
        ),
        Error::ProviderLimit(limit) => t!("translation.error.provider_limit", limit = limit),
        Error::MissingCredentials => t!("translation.error.credentials"),
        Error::UnsupportedLanguage => t!("translation.error.language"),
        Error::DictionaryQuery => t!("translation.error.dictionary_query"),
        Error::NoResult => t!("translation.error.no_result"),
        Error::Network => t!("translation.error.network"),
        Error::Timeout => t!("translation.error.timeout"),
        Error::RateLimited => t!("translation.error.rate_limited"),
        Error::Authentication => t!("translation.error.authentication"),
        Error::Quota => t!("translation.error.quota"),
        Error::Http(status) => t!("translation.error.http", status = status),
        Error::Service(code) => t!("translation.error.service", code = code),
        Error::InvalidResponse => t!("translation.error.response"),
        Error::Cancelled => t!("translation.error.cancelled"),
    }
}
