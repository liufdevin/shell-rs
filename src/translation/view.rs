use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use gpui_kit::base::SelectableText;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    popover::Popover,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::*;

use super::credentials::{CredentialForm, load_credentials, open_credentials};
use super::{
    Error, HttpTranslator, Settings, SharedCredentialStore, SystemCredentialStore, Translation,
    TranslationCommand, Translator, error_message, language_label, provider_label,
};
use crate::app::TranslationAction;
use crate::i18n::t;

enum ResultState {
    Idle,
    Loading,
    Ready(Translation),
    Failed(SharedString),
}

pub struct TranslationView {
    settings: Settings,
    text: String,
    open: bool,
    owner_window: Option<WindowId>,
    result: ResultState,
    restore_focus: Option<FocusHandle>,
    popup_focus: FocusHandle,
    action_target: FocusHandle,
    translator: Arc<dyn Translator>,
    credentials: SharedCredentialStore,
    form: Option<WeakEntity<CredentialForm>>,
    task: Option<Task<()>>,
    cancellation: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    last_started: Option<Instant>,
}

impl TranslationView {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn services(&self) -> (Arc<dyn Translator>, SharedCredentialStore) {
        (self.translator.clone(), self.credentials.clone())
    }

    pub fn new(action_target: FocusHandle, cx: &mut Context<Self>) -> Self {
        Self {
            settings: Settings::default(),
            text: String::new(),
            open: false,
            owner_window: None,
            result: ResultState::Idle,
            restore_focus: None,
            popup_focus: cx.focus_handle(),
            action_target,
            translator: Arc::new(HttpTranslator),
            credentials: Arc::new(SystemCredentialStore),
            form: None,
            task: None,
            cancellation: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            last_started: None,
        }
    }

    pub fn set_services(
        &mut self,
        translator: Arc<dyn Translator>,
        credentials: SharedCredentialStore,
    ) {
        self.cancel();
        self.translator = translator;
        self.credentials = credentials;
    }

    pub fn sync_settings(
        &mut self,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings != settings {
            let restore = self.popup_focus.contains_focused(window, cx);
            self.dismiss(restore, window, cx);
            self.settings = settings;
        }
    }

    pub fn show(
        &mut self,
        text: String,
        settings: Settings,
        focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !settings.enabled {
            return;
        }
        let same = self.settings == settings
            && self.text == text
            && matches!(self.result, ResultState::Ready(_));
        self.settings = settings;
        self.owner_window = Some(window.window_handle().window_id());
        self.restore_focus = Some(focus);
        self.open = true;
        if !same {
            self.text = text;
            self.start(window, cx);
        }
        cx.notify();
    }

    pub fn command(
        &mut self,
        command: TranslationCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            TranslationCommand::Configure(provider) => {
                self.dismiss(false, window, cx);
                self.form = Some(
                    open_credentials(
                        provider,
                        self.credentials.clone(),
                        self.action_target.clone(),
                        window,
                        cx,
                    )
                    .downgrade(),
                );
            }
            TranslationCommand::SaveCredentials | TranslationCommand::ClearCredentials => {
                if let Some(form) = self.form.as_ref().and_then(WeakEntity::upgrade) {
                    form.update(cx, |form, cx| {
                        form.commit(command == TranslationCommand::ClearCredentials, window, cx)
                    });
                }
            }
            TranslationCommand::Retry => {
                if self.open && self.settings.enabled {
                    self.start(window, cx);
                }
            }
            TranslationCommand::Copy => {
                if let ResultState::Ready(result) = &self.result {
                    cx.write_to_clipboard(ClipboardItem::new_string(result.text().to_owned()));
                }
            }
            TranslationCommand::Dismiss => self.dismiss(true, window, cx),
        }
    }

    pub fn dismiss(&mut self, restore: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel();
        self.open = false;
        self.owner_window = None;
        self.text.clear();
        self.result = ResultState::Idle;
        if let Some(focus) = self.restore_focus.take().filter(|_| restore) {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::Release);
        self.task = None;
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel();
        let text = self.text.trim().to_owned();
        if text.is_empty() {
            self.result = ResultState::Failed(error_message(&Error::Empty));
            cx.notify();
            return;
        }
        if text.len() > shellrs_translate::MAX_TEXT_BYTES {
            self.result = ResultState::Failed(error_message(&Error::TooLong));
            cx.notify();
            return;
        }
        if self.running.load(Ordering::Acquire)
            || self
                .last_started
                .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            self.result = ResultState::Failed(t!("translation.error.busy"));
            cx.notify();
            return;
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let settings = self.settings.clone();
        let translator = self.translator.clone();
        let credentials = self.credentials.clone();
        self.cancellation = Arc::new(AtomicBool::new(false));
        let cancelled = self.cancellation.clone();
        let running = self.running.clone();
        running.store(true, Ordering::Release);
        self.last_started = Some(Instant::now());
        self.result = ResultState::Loading;
        std::thread::spawn(move || {
            let result = load_credentials(credentials.as_ref(), settings.provider)
                .map_err(SharedString::from)
                .and_then(|credentials| {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(error_message(&Error::Cancelled));
                    }
                    translator
                        .translate(&text, &settings, &credentials)
                        .map_err(|error| error_message(&error))
                });
            running.store(false, Ordering::Release);
            let _ = sender.send(result);
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                match receiver.try_recv() {
                    Ok(result) => {
                        let _ = this.update_in(cx, |this, _, cx| {
                            this.result = match result {
                                Ok(result) => ResultState::Ready(result),
                                Err(error) => ResultState::Failed(error),
                            };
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

impl Drop for TranslationView {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
    }
}

impl Render for TranslationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match &self.result {
            ResultState::Ready(result) if result.is_dictionary() => t!("translation.dictionary"),
            _ => t!("translation.title"),
        };
        let mut body = v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .gap_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(
                        command_button(
                            "translation-dismiss",
                            t!("translation.close"),
                            TranslationCommand::Dismiss,
                            self.action_target.clone(),
                        )
                        .ghost(),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "{} · {} → {}",
                        provider_label(self.settings.provider),
                        language_label(self.settings.source),
                        language_label(self.settings.target)
                    )),
            )
            .child(
                div()
                    .id("translation-original")
                    .test_support()
                    .aria_label(self.text.clone())
                    .text_sm()
                    .child(SelectableText::new(
                        "translation-original-text",
                        self.text.clone(),
                    )),
            )
            .child(div().border_b_1().border_color(cx.theme().border));
        body = match &self.result {
            ResultState::Idle => body,
            ResultState::Loading => body.child(
                h_flex()
                    .gap_2()
                    .child(Spinner::new().small())
                    .child(t!("translation.loading")),
            ),
            ResultState::Ready(result) => body
                .child(
                    div()
                        .id("translation-result")
                        .test_support()
                        .aria_label(result.text().to_owned())
                        .text_sm()
                        .child(SelectableText::new(
                            "translation-result-text",
                            result.text().to_owned(),
                        )),
                )
                .child(h_flex().justify_end().child(command_button(
                    "translation-copy",
                    t!("translation.copy"),
                    TranslationCommand::Copy,
                    self.action_target.clone(),
                ))),
            ResultState::Failed(error) => body
                .child(
                    div()
                        .id("translation-error")
                        .test_support()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(error.clone()),
                )
                .child(h_flex().justify_end().child(command_button(
                    "translation-retry",
                    t!("translation.retry"),
                    TranslationCommand::Retry,
                    self.action_target.clone(),
                ))),
        };
        body.id("translation-popup")
            .test_support()
            .track_focus(&self.popup_focus)
            .w(rems(26.))
            .max_w_full()
            .max_h(rems(28.))
            .overflow_y_scroll()
    }
}

fn command_button(
    id: &'static str,
    label: SharedString,
    command: TranslationCommand,
    target: FocusHandle,
) -> Button {
    Button::new(id)
        .small()
        .label(label)
        .on_click(move |_, window, cx| {
            target.dispatch_action(&TranslationAction(command), window, cx);
        })
}

pub fn popup(view: &Entity<TranslationView>, window: &Window, cx: &App) -> Option<AnyElement> {
    let state = view.read(cx);
    if !state.open || state.owner_window != Some(window.window_handle().window_id()) {
        return None;
    }
    let focus = state.popup_focus.clone();
    let content = view.clone();
    let owner = view.downgrade();
    Some(
        div()
            .absolute()
            .top_12()
            .right_4()
            .child(
                Popover::new("translation-popover")
                    .anchor(Anchor::TopRight)
                    .open(true)
                    .trigger(
                        Button::new("translation-anchor")
                            .small()
                            .label(t!("translation.title")),
                    )
                    .track_focus(&focus)
                    .on_open_change(move |open, window, cx| {
                        if !open {
                            let _ = owner.update(cx, |view, cx| view.dismiss(false, window, cx));
                        }
                    })
                    .content(move |_, _, _| content.clone()),
            )
            .into_any_element(),
    )
}
