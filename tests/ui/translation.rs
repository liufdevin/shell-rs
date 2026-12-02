use std::collections::HashMap;
use std::sync::Mutex;

use shellrs::app::{SelectAllTerminal, Shortcut, TranslationAction};
use shellrs::translation::{
    CredentialStore, Credentials, Error, Provider, Settings, Translation, TranslationCommand,
    Translator,
};
use zeroize::Zeroizing;

use crate::support::*;
use crate::terminal::open_workspace_with_factory;

#[derive(Default)]
struct MemoryKeys(Mutex<HashMap<String, (String, String)>>);

impl CredentialStore for MemoryKeys {
    fn load(&self, provider: Provider) -> Result<(String, Zeroizing<String>), String> {
        let (app_id, key) = self
            .0
            .lock()
            .unwrap()
            .get(provider.key())
            .cloned()
            .unwrap_or_default();
        Ok((app_id, Zeroizing::new(key)))
    }

    fn save(&self, provider: Provider, app_id: &str, key: &str) -> Result<(), String> {
        self.0.lock().unwrap().insert(
            provider.key().to_owned(),
            (app_id.to_owned(), key.to_owned()),
        );
        Ok(())
    }

    fn delete(&self, provider: Provider) -> Result<(), String> {
        self.0.lock().unwrap().remove(provider.key());
        Ok(())
    }
}

#[derive(Default)]
struct FakeTranslator {
    requests: Mutex<Vec<(Provider, String)>>,
    pending: Mutex<Option<mpsc::Receiver<()>>>,
    completed: AtomicUsize,
}

impl Translator for FakeTranslator {
    fn translate(
        &self,
        text: &str,
        settings: &Settings,
        _: &Credentials,
    ) -> Result<Translation, Error> {
        self.requests
            .lock()
            .unwrap()
            .push((settings.provider, text.to_owned()));
        if let Some(pending) = self.pending.lock().unwrap().take() {
            let _ = pending.recv_timeout(Duration::from_secs(3));
        }
        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(Translation::new("没有权限".to_owned()))
    }
}

#[gpui_kit::test]
async fn disabling_translation_discards_an_in_flight_response(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::printing("permission denied"));
    let (handle, workspace) = open_workspace_with_factory(cx, factory);
    let (release, pending) = mpsc::channel();
    let translator = Arc::new(FakeTranslator {
        pending: Mutex::new(Some(pending)),
        ..FakeTranslator::default()
    });
    cx.update(|cx| {
        workspace
            .read(cx)
            .translation()
            .clone()
            .update(cx, |view, _| {
                view.set_services(translator.clone(), Arc::new(MemoryKeys::default()));
            });
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.translation.enabled = true, cx);
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("permission denied")
            })
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(SelectAllTerminal), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.press(
            Shortcut::find("translate-selection")
                .unwrap()
                .default_keys(),
            cx,
        )
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        translator.requests.lock().unwrap().len() == 1
    })
    .await;
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.translation.enabled = false, cx);
            });
    });
    release.send(()).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        translator.completed.load(Ordering::SeqCst) == 1
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("translation-popup").is_none())
    });
    in_frame(cx, handle, |window, cx| {
        window.press(
            Shortcut::find("translate-selection")
                .unwrap()
                .default_keys(),
            cx,
        )
    });
    assert_eq!(translator.requests.lock().unwrap().len(), 1);
}

#[gpui_kit::test]
async fn translation_is_opt_in_and_the_shortcut_does_not_touch_the_shell_or_clipboard(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::printing("permission denied"));
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());
    let translator = Arc::new(FakeTranslator::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .translation()
            .clone()
            .update(cx, |view, _| {
                view.set_services(translator.clone(), Arc::new(MemoryKeys::default()));
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("permission denied")
            })
    })
    .await;
    let keys = Shortcut::find("translate-selection")
        .unwrap()
        .default_keys();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(SelectAllTerminal), cx);
    });
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("original clipboard".into())));
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    assert!(translator.requests.lock().unwrap().is_empty());
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("translation-popup").is_none())
    });
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.translation.enabled = true, cx);
            });
    });
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        translator.requests.lock().unwrap().len() == 1
    })
    .await;
    cx.update(|cx| {
        assert!(
            workspace.read(cx).translation().read(cx).is_open(),
            "the request should keep the result surface open"
        )
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("translation-result").is_some()
    })
    .await;
    assert_eq!(translator.requests.lock().unwrap().len(), 1);
    assert!(
        translator.requests.lock().unwrap()[0]
            .1
            .contains("permission denied")
    );
    assert!(factory.written_text().is_empty());
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("original clipboard")
        )
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("translation-result").label(), Some("没有权限"));
        window.click("translation-copy", cx);
    });
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("没有权限")
        )
    });
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("translation-popup").is_none());
        assert_eq!(window.find(("local-terminal", 1u64)).focused(), Some(true));
    });
    assert!(factory.written_text().is_empty());
}

#[gpui_kit::test]
async fn terminal_content_translation_opens_in_a_split_and_can_be_closed(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::printing("permission denied"));
    let (handle, workspace) = open_workspace_with_factory(cx, factory);
    let translator = Arc::new(FakeTranslator::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .translation()
            .clone()
            .update(cx, |view, _| {
                view.set_services(translator.clone(), Arc::new(MemoryKeys::default()));
            });
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.translation.enabled = true, cx);
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("permission denied")
            })
    })
    .await;

    let keys = Shortcut::find("translate-terminal")
        .expect("terminal translation shortcut is registered")
        .default_keys();
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .terminal_translation_text(cx)
                    .is_some_and(|text| text.contains("没有权限"))
            })
    })
    .await;

    assert!(
        translator.requests.lock().unwrap()[0]
            .1
            .contains("permission denied")
    );
    in_frame(cx, handle, |window, cx| {
        let terminal = workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .clone();
        let root = terminal.read(cx).terminal_translation_element_id();
        assert!(window.try_find(root.clone()).is_some());
        assert!(window.try_find(("local-terminal", 1u64)).is_some());
        window.click(ElementId::from((root, "close")), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .has_terminal_translation()
    })
    .await;
}

#[gpui_kit::test]
async fn official_translation_credentials_use_the_injected_keychain_and_never_settings(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace(cx);
    let keys = Arc::new(MemoryKeys::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .translation()
            .clone()
            .update(cx, |view, _| {
                view.set_services(Arc::new(FakeTranslator::default()), keys.clone());
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(TranslationAction(TranslationCommand::Configure(
                Provider::Youdao,
            ))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("commit")
            .is_some_and(|button| button.disabled() != Some(true))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("translation-app-id", cx);
        window.input("example-app", cx);
        window.click("translation-api-key", cx);
        window.input("private-api-secret", cx);
        assert_eq!(
            window.find("translation-app-id").value(),
            Some("example-app")
        );
        assert_ne!(window.find("commit").disabled(), Some(true));
        window.click("commit", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("translation-credentials").is_none()
    })
    .await;
    let (app_id, secret) = keys.load(Provider::Youdao).unwrap();
    assert_eq!(app_id, "example-app");
    assert_eq!(secret.as_str(), "private-api-secret");
    cx.update(|cx| {
        let json =
            serde_json::to_string(&workspace.read(cx).settings().read(cx).settings()).unwrap();
        assert!(!json.contains("private-api-secret"));
        assert!(!json.contains("example-app"));
        assert!(
            !workspace
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .translation
                .enabled
        );
    });
    assert!(keys.load(Provider::Baidu).unwrap().1.is_empty());
}
