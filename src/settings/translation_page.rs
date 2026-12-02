use gpui_kit::component::{
    Sizable as _,
    button::Button,
    setting::{SettingField, SettingGroup, SettingItem},
};
use gpui_kit::*;

use super::SettingsStore;
use crate::app::{Shortcut, TranslationAction};
use crate::i18n::t;
use crate::translation::{Language, Provider, TranslationCommand, language_label, provider_label};

pub(super) fn groups(store: &Entity<SettingsStore>) -> Vec<SettingGroup> {
    let (reader, writer) = (store.clone(), store.clone());
    let enabled = SettingItem::new(
        t!("translation.settings.enabled"),
        SettingField::switch(
            move |cx| reader.read(cx).settings().translation.enabled,
            move |enabled, cx| {
                writer.update(cx, |store, cx| {
                    store.update(|settings| settings.translation.enabled = enabled, cx)
                })
            },
        )
        .default_value(false),
    )
    .description(t!("translation.settings.privacy"));
    let (reader, writer) = (store.clone(), store.clone());
    let provider = SettingItem::new(
        t!("translation.settings.provider"),
        SettingField::dropdown(
            Provider::ALL
                .iter()
                .map(|provider| (provider.key().into(), provider_label(*provider)))
                .collect(),
            move |cx| reader.read(cx).settings().translation.provider.key().into(),
            move |key: SharedString, cx| {
                if let Some(provider) = Provider::ALL
                    .iter()
                    .find(|provider| provider.key() == key.as_ref())
                    .copied()
                {
                    writer.update(cx, |store, cx| {
                        store.update(|settings| settings.translation.provider = provider, cx)
                    });
                }
            },
        )
        .default_value(Provider::default().key()),
    )
    .description(t!("translation.settings.experimental"));
    let languages = SettingGroup::new()
        .title(t!("translation.settings.languages"))
        .items([
            SettingItem::new(
                t!("translation.settings.source"),
                language_field(store, true),
            ),
            SettingItem::new(
                t!("translation.settings.target"),
                language_field(store, false),
            ),
        ]);
    let providers = Provider::ALL
        .iter()
        .filter(|provider| provider.needs_key())
        .map(|provider| {
            let provider = *provider;
            SettingItem::new(
                provider_label(provider),
                SettingField::render(move |options, _, _| {
                    Button::new(SharedString::from(format!(
                        "translation-configure-{}",
                        provider.key()
                    )))
                    .outline()
                    .with_size(options.size())
                    .label(t!("translation.settings.configure"))
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(
                            Box::new(TranslationAction(TranslationCommand::Configure(provider))),
                            cx,
                        )
                    })
                }),
            )
        });
    let selection_shortcut =
        Shortcut::find("translate-selection").expect("translation shortcut is registered");
    let selection_shortcut_id = selection_shortcut.id();
    let terminal_shortcut =
        Shortcut::find("translate-terminal").expect("terminal translation shortcut is registered");
    let terminal_shortcut_id = terminal_shortcut.id();
    let reader = store.clone();
    let terminal_reader = store.clone();
    vec![
        SettingGroup::new()
            .title(t!("translation.settings.access"))
            .items([enabled, provider]),
        languages,
        SettingGroup::new()
            .title(t!("translation.settings.credentials"))
            .description(t!("translation.settings.keychain"))
            .items(providers),
        SettingGroup::new()
            .title(t!("translation.settings.usage"))
            .description(t!("translation.settings.usage_description"))
            .items([
                SettingItem::render(move |_, _, cx| {
                    let keys = reader
                        .read(cx)
                        .settings()
                        .shortcuts
                        .keys(Shortcut::find(selection_shortcut_id).unwrap());
                    let keys = keys
                        .map(|keys| crate::app::key_text(&keys, false))
                        .unwrap_or_else(|| t!("settings.shortcuts.none").to_string());
                    div()
                        .id("translation-shortcut")
                        .test_support()
                        .text_sm()
                        .child(t!("translation.settings.shortcut", keys = keys))
                }),
                SettingItem::render(move |_, _, cx| {
                    let keys = terminal_reader
                        .read(cx)
                        .settings()
                        .shortcuts
                        .keys(Shortcut::find(terminal_shortcut_id).unwrap());
                    let keys = keys
                        .map(|keys| crate::app::key_text(&keys, false))
                        .unwrap_or_else(|| t!("settings.shortcuts.none").to_string());
                    div()
                        .id("translation-terminal-shortcut")
                        .test_support()
                        .text_sm()
                        .child(t!("translation.settings.terminal_shortcut", keys = keys))
                }),
                SettingItem::render(|_, _, _| {
                    div()
                        .text_sm()
                        .child(t!("translation.settings.dictionary_hint"))
                }),
            ]),
    ]
}

fn language_field(store: &Entity<SettingsStore>, source: bool) -> SettingField<SharedString> {
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::dropdown(
        Language::ALL
            .iter()
            .filter(|language| source || **language != Language::Auto)
            .map(|language| (language.code().into(), language_label(*language)))
            .collect(),
        move |cx| {
            let settings = reader.read(cx).settings().translation;
            (if source {
                settings.source
            } else {
                settings.target
            })
            .code()
            .into()
        },
        move |key: SharedString, cx| {
            if let Some(language) = Language::ALL
                .iter()
                .find(|language| language.code() == key.as_ref())
                .copied()
            {
                writer.update(cx, |store, cx| {
                    store.update(
                        |settings| {
                            if source {
                                settings.translation.source = language;
                            } else {
                                settings.translation.target = language;
                            }
                        },
                        cx,
                    )
                });
            }
        },
    )
    .default_value(if source {
        Language::Auto.code()
    } else {
        Language::Chinese.code()
    })
}
