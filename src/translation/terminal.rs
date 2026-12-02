use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use gpui_kit::base::SelectableText;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use shellrs_translate::{
    DOCUMENT_CHUNK_BYTES, DocumentPart, MAX_DOCUMENT_BYTES, document_parts_with_limit,
};

use super::credentials::load_credentials;
use super::{
    Provider, Settings, SharedCredentialStore, Translator, error_message, language_label,
    provider_label,
};
use crate::app::CatalogIcon;
use crate::i18n::t;

enum Status {
    Reading {
        name: SharedString,
    },
    Working {
        completed: usize,
        total: usize,
    },
    Ready,
    Failed {
        completed: usize,
        total: usize,
        error: SharedString,
    },
}

enum WorkEvent {
    Part { index: usize, text: String },
    Done,
    Failed(SharedString),
}

/// Where a terminal translation's source text came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalTranslationSource {
    /// The visible screen of a full-screen program.
    Screen,
    /// The visible screen after trying and failing to read the editor's file.
    ScreenAfterFile,
    /// The recent output and scrollback.
    History,
    /// A file read back over the terminal's own connection.
    File { name: SharedString },
}

impl TerminalTranslationSource {
    fn label(&self) -> SharedString {
        match self {
            Self::Screen => t!("translation.terminal.screen_source"),
            Self::ScreenAfterFile => t!("translation.terminal.screen_after_file_source"),
            Self::History => t!("translation.terminal.history_source"),
            Self::File { name } => t!("translation.terminal.file_source", name = name.clone()),
        }
    }

    fn hint(&self) -> Option<SharedString> {
        match self {
            Self::Screen => Some(t!("translation.terminal.screen_hint")),
            Self::ScreenAfterFile => Some(t!("translation.terminal.screen_after_file_hint")),
            Self::File { .. } => Some(t!("translation.terminal.file_hint")),
            Self::History => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalTranslationEvent {
    Closed,
}

/// The translated side of a terminal's left/right split.
pub struct TerminalTranslationView {
    id: SharedString,
    settings: Settings,
    source: TerminalTranslationSource,
    text: String,
    parts: Vec<DocumentPart>,
    output: Vec<String>,
    status: Status,
    translator: Arc<dyn Translator>,
    credentials: SharedCredentialStore,
    cancellation: Arc<AtomicBool>,
    task: Option<Task<()>>,
    scroll: ScrollHandle,
}

impl TerminalTranslationView {
    pub fn new(
        id: SharedString,
        settings: Settings,
        translator: Arc<dyn Translator>,
        credentials: SharedCredentialStore,
        _: &mut Window,
    ) -> Self {
        Self {
            id,
            settings,
            source: TerminalTranslationSource::Screen,
            text: String::new(),
            parts: Vec::new(),
            output: Vec::new(),
            status: Status::Reading {
                name: SharedString::default(),
            },
            translator,
            credentials,
            cancellation: Arc::new(AtomicBool::new(false)),
            task: None,
            scroll: ScrollHandle::new(),
        }
    }

    pub fn root_id(&self) -> ElementId {
        ElementId::from((ElementId::from("terminal-translation"), self.id.clone()))
    }

    /// Show that the file is being read before its text is translated.
    pub fn reading_file(&mut self, name: String, cx: &mut Context<Self>) {
        self.cancel();
        self.source = TerminalTranslationSource::File {
            name: name.clone().into(),
        };
        self.text.clear();
        self.parts.clear();
        self.output.clear();
        self.status = Status::Reading { name: name.into() };
        cx.notify();
    }

    /// Start translating `text`, replacing any translation already under way.
    pub fn begin(
        &mut self,
        text: String,
        source: TerminalTranslationSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel();
        self.source = source;
        self.text = text;
        self.parts.clear();
        self.output.clear();

        if !self.settings.enabled {
            self.fail(t!("translation.error.disabled"));
        } else if self.settings.provider == Provider::YoudaoDictionary {
            self.fail(t!("translation.error.document_unsupported"));
        } else if self.text.trim().is_empty() {
            self.fail(t!("translation.terminal.empty"));
        } else if self.text.len() > MAX_DOCUMENT_BYTES {
            self.fail(t!(
                "translation.terminal.too_long",
                limit = MAX_DOCUMENT_BYTES
            ));
        } else {
            let chunk_bytes = if self.settings.provider == Provider::DeepLWeb {
                1_500
            } else {
                DOCUMENT_CHUNK_BYTES
            };
            self.parts = document_parts_with_limit(&self.text, chunk_bytes);
            if self.parts.iter().all(|part| !part.is_translatable()) {
                self.fail(t!("translation.error.no_result"));
            } else {
                self.output = vec![String::new(); self.parts.len()];
                self.start(window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub(crate) fn text(&self) -> String {
        self.output.concat()
    }

    fn fail(&mut self, error: SharedString) {
        let total = self.parts.len();
        self.output.clear();
        self.status = Status::Failed {
            completed: 0,
            total,
            error,
        };
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::Release);
        self.task = None;
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.parts.is_empty() {
            return;
        }
        self.cancel();
        self.output = vec![String::new(); self.parts.len()];
        self.status = Status::Working {
            completed: 0,
            total: self.parts.len(),
        };
        self.start(window, cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (sender, receiver) = mpsc::sync_channel(8);
        let parts = self.parts.clone();
        let settings = self.settings.clone();
        let translator = self.translator.clone();
        let credentials = self.credentials.clone();
        self.cancellation = Arc::new(AtomicBool::new(false));
        let cancelled = self.cancellation.clone();
        self.status = Status::Working {
            completed: 0,
            total: parts.len(),
        };
        std::thread::spawn(move || {
            let credentials = match load_credentials(credentials.as_ref(), settings.provider) {
                Ok(credentials) => credentials,
                Err(error) => {
                    let _ = sender.send(WorkEvent::Failed(error.into()));
                    return;
                }
            };
            for (index, part) in parts.into_iter().enumerate() {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let text = if part.is_translatable() {
                    match translator.translate(part.text(), &settings, &credentials) {
                        Ok(translation) => translation.text().to_owned(),
                        Err(error) => {
                            let _ = sender.send(WorkEvent::Failed(error_message(&error)));
                            return;
                        }
                    }
                } else {
                    part.text().to_owned()
                };
                if sender.send(WorkEvent::Part { index, text }).is_err() {
                    return;
                }
            }
            let _ = sender.send(WorkEvent::Done);
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                let mut finished = false;
                loop {
                    match receiver.try_recv() {
                        Ok(WorkEvent::Part { index, text }) => {
                            let _ = this.update(cx, |this, cx| {
                                if let Some(slot) = this.output.get_mut(index) {
                                    *slot = text;
                                }
                                if let Status::Working { completed, .. } = &mut this.status {
                                    *completed = (*completed + 1).min(this.parts.len());
                                }
                                cx.notify();
                            });
                        }
                        Ok(WorkEvent::Done) => {
                            let _ = this.update(cx, |this, cx| {
                                this.status = Status::Ready;
                                this.task = None;
                                cx.notify();
                            });
                            finished = true;
                            break;
                        }
                        Ok(WorkEvent::Failed(error)) => {
                            let _ = this.update(cx, |this, cx| {
                                let completed = match &this.status {
                                    Status::Working { completed, .. } => *completed,
                                    _ => 0,
                                };
                                this.status = Status::Failed {
                                    completed,
                                    total: this.parts.len(),
                                    error,
                                };
                                this.task = None;
                                cx.notify();
                            });
                            finished = true;
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            finished = true;
                            break;
                        }
                    }
                }
                if finished {
                    break;
                }
            }
        }));
        cx.notify();
    }
}

impl Drop for TerminalTranslationView {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
    }
}

impl EventEmitter<TerminalTranslationEvent> for TerminalTranslationView {}

impl Render for TerminalTranslationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self.root_id();
        let status = match &self.status {
            Status::Reading { name } => {
                t!("translation.terminal.reading_file", name = name.clone())
            }
            Status::Working { completed, total } => t!(
                "translation.document.progress",
                completed = completed,
                total = total
            ),
            Status::Ready => t!("translation.terminal.ready", count = self.parts.len()),
            Status::Failed {
                completed,
                total,
                error,
            } => {
                if *total == 0 {
                    error.clone()
                } else {
                    t!(
                        "translation.document.failed",
                        completed = completed,
                        total = total,
                        error = error
                    )
                }
            }
        };
        let busy = matches!(self.status, Status::Reading { .. } | Status::Working { .. });
        let ready = matches!(self.status, Status::Ready);
        let failed = matches!(self.status, Status::Failed { .. });
        let source = self.source.clone();
        let hint = source.hint();
        let text = self.text();
        let meta = format!(
            "{} · {} · {} → {}",
            source.label(),
            provider_label(self.settings.provider),
            language_label(self.settings.source),
            language_label(self.settings.target)
        );
        let close_id = ElementId::from((root.clone(), "close"));
        let retry_id = ElementId::from((root.clone(), "retry"));
        let copy_id = ElementId::from((root.clone(), "copy"));
        let status_id = ElementId::from((root.clone(), "status"));
        let result_id = ElementId::from((root.clone(), "result"));
        let text_id = ElementId::from((root.clone(), "text"));

        v_flex()
            .id(root)
            .test_support()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(CatalogIcon::Languages).small())
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("translation.terminal.title")),
                            ),
                    )
                    .child(
                        Button::new(close_id)
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip(t!("translation.close"))
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(TerminalTranslationEvent::Closed);
                            })),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(meta),
            )
            .when_some(hint, |column, hint| {
                column.child(
                    div()
                        .px_3()
                        .pt_1()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(hint),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(
                        div()
                            .id(status_id)
                            .test_support()
                            .role(Role::Status)
                            .aria_label(status.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(status),
                    )
                    .when(busy, |row| row.child(Spinner::new().small())),
            )
            .child(
                div()
                    .id(result_id)
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .px_3()
                    .pb_3()
                    .text_sm()
                    .aria_label(text.clone())
                    .child(SelectableText::new(text_id, text)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .when(failed && !self.parts.is_empty(), |row| {
                        row.child(
                            Button::new(retry_id)
                                .small()
                                .label(t!("translation.retry"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.retry(window, cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new(copy_id)
                            .small()
                            .label(t!("translation.copy"))
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(this.text()));
                            })),
                    ),
            )
    }
}
