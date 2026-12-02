use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::{DialogClose, DialogFooter},
    h_flex,
    input::{Input, InputContentType, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize as _, Zeroizing};

use super::{Credentials, Provider, SharedCredentialStore, TranslationCommand, provider_label};
use crate::app::TranslationAction;
use crate::i18n::t;
use crate::secrets::KeychainSecretStore;

pub trait CredentialStore: Send + Sync + 'static {
    fn load(&self, provider: Provider) -> Result<(String, Zeroizing<String>), String>;
    fn save(&self, provider: Provider, app_id: &str, key: &str) -> Result<(), String>;
    fn delete(&self, provider: Provider) -> Result<(), String>;
}

#[derive(Default)]
pub struct SystemCredentialStore;

#[derive(Serialize, Deserialize)]
struct Stored {
    app_id: String,
    key: String,
}

impl Drop for Stored {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl CredentialStore for SystemCredentialStore {
    fn load(&self, provider: Provider) -> Result<(String, Zeroizing<String>), String> {
        let saved = KeychainSecretStore::read_account(&format!("translation:{}", provider.key()))
            .map_err(|error| error.to_string())?;
        let Some(saved) = saved else {
            return Ok((String::new(), Zeroizing::new(String::new())));
        };
        let mut stored: Stored = serde_json::from_str(&saved)
            .map_err(|_| t!("translation.error.stored_credentials").to_string())?;
        Ok((
            std::mem::take(&mut stored.app_id),
            Zeroizing::new(std::mem::take(&mut stored.key)),
        ))
    }

    fn save(&self, provider: Provider, app_id: &str, key: &str) -> Result<(), String> {
        let stored = Zeroizing::new(
            serde_json::to_string(&Stored {
                app_id: app_id.to_owned(),
                key: key.to_owned(),
            })
            .map_err(|_| t!("translation.error.stored_credentials").to_string())?,
        );
        KeychainSecretStore::write_account(&format!("translation:{}", provider.key()), &stored)
            .map_err(|error| error.to_string())
    }

    fn delete(&self, provider: Provider) -> Result<(), String> {
        KeychainSecretStore::delete_account(&format!("translation:{}", provider.key()))
            .map_err(|error| error.to_string())
    }
}

pub(super) fn load_credentials(
    store: &dyn CredentialStore,
    provider: Provider,
) -> Result<Credentials, String> {
    if !provider.needs_key() {
        return Ok(Credentials::new(String::new(), String::new()));
    }
    let (app_id, key) = store.load(provider)?;
    Ok(Credentials::new(app_id, key.to_string()))
}

pub(super) struct CredentialForm {
    provider: Provider,
    store: SharedCredentialStore,
    app_id: Entity<InputState>,
    key: Entity<InputState>,
    ready: bool,
    busy: bool,
    error: Option<SharedString>,
    open: Arc<AtomicBool>,
    target: FocusHandle,
    task: Option<Task<()>>,
}

impl CredentialForm {
    pub(super) fn new(
        provider: Provider,
        store: SharedCredentialStore,
        target: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let app_id = cx.new(|cx| InputState::new(window, cx));
        let key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let (sender, receiver) = mpsc::sync_channel(1);
        let reader = store.clone();
        std::thread::spawn(move || {
            let _ = sender.send(reader.load(provider));
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                match receiver.try_recv() {
                    Ok(result) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            match result {
                                Ok((app_id, key)) => {
                                    this.app_id.update(cx, |input, cx| {
                                        input.set_value(app_id, window, cx)
                                    });
                                    this.key.update(cx, |input, cx| {
                                        input.set_value(key.to_string(), window, cx)
                                    });
                                    this.ready = true;
                                }
                                Err(error) => {
                                    this.ready = true;
                                    this.error = Some(error.into());
                                }
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
        });
        Self {
            provider,
            store,
            app_id,
            key,
            ready: false,
            busy: false,
            error: None,
            open: Arc::new(AtomicBool::new(true)),
            target,
            task: Some(task),
        }
    }

    pub(super) fn commit(&mut self, clear: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready || self.busy {
            return;
        }
        let app_id = self.app_id.read(cx).value().trim().to_owned();
        let key = Zeroizing::new(self.key.read(cx).value().trim().to_owned());
        if !clear && (key.is_empty() || (self.provider.needs_app_id() && app_id.is_empty())) {
            self.error = Some(t!("translation.error.credentials"));
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let provider = self.provider;
        let (sender, receiver) = mpsc::sync_channel(1);
        self.busy = true;
        self.error = None;
        std::thread::spawn(move || {
            let result = if clear {
                store.delete(provider)
            } else {
                store.save(provider, &app_id, &key)
            };
            let _ = sender.send(result);
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                match receiver.try_recv() {
                    Ok(result) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.busy = false;
                            match result {
                                Ok(()) if this.open.load(Ordering::Acquire) => {
                                    window.close_dialog(cx)
                                }
                                Ok(()) => {}
                                Err(error) => this.error = Some(error.into()),
                            }
                            cx.notify();
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }));
        cx.notify();
    }
}

impl Render for CredentialForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let clear_target = self.target.clone();
        let save_target = self.target.clone();
        v_flex()
            .id("translation-credentials")
            .test_support()
            .gap_3()
            .when(self.provider.needs_app_id(), |view| {
                view.child(t!("translation.settings.app_id")).child(
                    Input::new(&self.app_id)
                        .id("translation-app-id")
                        .disabled(!self.ready || self.busy),
                )
            })
            .child(t!("translation.settings.api_key"))
            .child(
                Input::new(&self.key)
                    .id("translation-api-key")
                    .content_type(InputContentType::Password)
                    .mask_toggle()
                    .disabled(!self.ready || self.busy),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("translation.settings.keychain")),
            )
            .when(!self.ready && self.error.is_none(), |view| {
                view.child(t!("translation.settings.loading"))
            })
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    div()
                        .id("translation-credentials-error")
                        .test_support()
                        .text_color(cx.theme().danger)
                        .child(error),
                )
            })
            .child(
                DialogFooter::new()
                    .w_full()
                    .justify_between()
                    .child(
                        Button::new("translation-clear-credentials")
                            .small()
                            .ghost()
                            .label(t!("translation.settings.clear_credentials"))
                            .disabled(!self.ready || self.busy)
                            .on_click(move |_, window, cx| {
                                clear_target.dispatch_action(
                                    &TranslationAction(TranslationCommand::ClearCredentials),
                                    window,
                                    cx,
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                DialogClose::new().child(
                                    Button::new("cancel")
                                        .small()
                                        .label(t!("common.cancel"))
                                        .disabled(self.busy),
                                ),
                            )
                            .child(
                                Button::new("commit")
                                    .small()
                                    .primary()
                                    .label(t!("common.save"))
                                    .loading(self.busy)
                                    .disabled(!self.ready || self.busy)
                                    .on_click(move |_, window, cx| {
                                        save_target.dispatch_action(
                                            &TranslationAction(TranslationCommand::SaveCredentials),
                                            window,
                                            cx,
                                        )
                                    }),
                            ),
                    ),
            )
    }
}

pub(super) fn open_credentials(
    provider: Provider,
    store: SharedCredentialStore,
    target: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<CredentialForm> {
    let form = cx.new(|cx| CredentialForm::new(provider, store, target.clone(), window, cx));
    let content = form.clone();
    let open = form.read(cx).open.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let save_target = target.clone();
        dialog
            .title(t!(
                "translation.settings.credentials_title",
                provider = provider_label(provider)
            ))
            .overlay_closable(false)
            .child(content.clone())
            .on_close({
                let open = open.clone();
                move |_, _, _| open.store(false, Ordering::Release)
            })
            .on_ok(move |_, window, cx| {
                save_target.dispatch_action(
                    &TranslationAction(TranslationCommand::SaveCredentials),
                    window,
                    cx,
                );
                false
            })
    });
    form
}
