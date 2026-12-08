use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use gpui_kit::base::SelectableText;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::Button,
    dialog::{DialogClose, DialogFooter},
    h_flex,
    scroll::ScrollableElement as _,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use shellrs_translate::{
    DOCUMENT_CHUNK_BYTES, DocumentPart, MAX_DOCUMENT_BYTES, document_parts_with_limit,
    translate_document_part,
};

use super::credentials::load_credentials;
use super::{Provider, Settings, SharedCredentialStore, Translator, error_message};
use crate::i18n::t;

enum Status {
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

pub struct DocumentTranslationView {
    settings: Settings,
    parts: Vec<DocumentPart>,
    output: Vec<String>,
    status: Status,
    translator: Arc<dyn Translator>,
    credentials: SharedCredentialStore,
    cancellation: Arc<AtomicBool>,
    task: Option<Task<()>>,
    scroll: ScrollHandle,
}

impl DocumentTranslationView {
    fn new(
        text: String,
        settings: Settings,
        translator: Arc<dyn Translator>,
        credentials: SharedCredentialStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            settings,
            parts: Vec::new(),
            output: Vec::new(),
            status: Status::Ready,
            translator,
            credentials,
            cancellation: Arc::new(AtomicBool::new(false)),
            task: None,
            scroll: ScrollHandle::new(),
        };
        if !view.settings.enabled {
            view.fail(t!("translation.error.disabled"));
        } else if view.settings.provider == Provider::YoudaoDictionary {
            view.fail(t!("translation.error.document_unsupported"));
        } else if text.trim().is_empty() {
            view.fail(t!("translation.error.empty"));
        } else if text.len() > MAX_DOCUMENT_BYTES {
            view.fail(t!(
                "translation.error.document_too_long",
                limit = MAX_DOCUMENT_BYTES
            ));
        } else {
            let chunk_bytes = if view.settings.provider == Provider::DeepLWeb {
                1_500
            } else {
                DOCUMENT_CHUNK_BYTES
            };
            view.parts = document_parts_with_limit(&text, chunk_bytes);
            if view.parts.iter().all(|part| !part.is_translatable()) {
                view.fail(t!("translation.error.no_result"));
            } else {
                view.output = vec![String::new(); view.parts.len()];
                view.start(window, cx);
            }
        }
        view
    }

    fn fail(&mut self, error: SharedString) {
        self.status = Status::Failed {
            completed: 0,
            total: self.parts.len(),
            error,
        };
        self.output = vec![String::new(); self.parts.len()];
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
                let text = match translate_document_part(
                    translator.as_ref(),
                    &part,
                    &settings,
                    &credentials,
                ) {
                    Ok(text) => text,
                    Err(error) => {
                        let _ = sender.send(WorkEvent::Failed(error_message(&error)));
                        return;
                    }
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
    }

    fn text(&self) -> String {
        self.output.concat()
    }
}

impl Drop for DocumentTranslationView {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
    }
}

impl Render for DocumentTranslationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let height = window.viewport_size().height * 0.58;
        let text = self.text();
        let (status, busy) = match &self.status {
            Status::Working { completed, total } => (
                t!(
                    "translation.document.progress",
                    completed = completed,
                    total = total
                ),
                true,
            ),
            Status::Ready => (
                t!("translation.document.ready", count = self.parts.len()),
                false,
            ),
            Status::Failed {
                completed,
                total,
                error,
            } => (
                t!(
                    "translation.document.failed",
                    completed = completed,
                    total = total,
                    error = error
                ),
                false,
            ),
        };
        v_flex()
            .id("document-translation")
            .test_support()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("document-translation-status")
                            .test_support()
                            .aria_label(status.clone())
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(status),
                    )
                    .when(busy, |row| row.child(Spinner::new().small())),
            )
            .child(
                div()
                    .relative()
                    .h(height)
                    .w_full()
                    .overflow_hidden()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .child(
                        div()
                            .id("document-translation-result")
                            .test_support()
                            .aria_label(text.clone())
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .p_3()
                            .pr_4()
                            .text_sm()
                            .line_height(relative(1.6))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .child(SelectableText::new("document-translation-text", text)),
                            ),
                    )
                    .vertical_scrollbar(&self.scroll),
            )
    }
}

pub(crate) fn open_document_dialog(
    name: String,
    text: String,
    settings: Settings,
    translator: Arc<dyn Translator>,
    credentials: SharedCredentialStore,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| {
        DocumentTranslationView::new(text, settings, translator, credentials, window, cx)
    });
    let content = view.clone();
    let copy_view = view.clone();
    let retry_view = view.clone();
    let close_view = view.clone();
    let title_name = name.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        let viewport = window.viewport_size();
        let ready = matches!(&content.read(cx).status, Status::Ready);
        let retryable = matches!(&content.read(cx).status, Status::Failed { .. })
            && !content.read(cx).parts.is_empty();
        let copy = copy_view.clone();
        let retry = retry_view.clone();
        let close = close_view.clone();
        dialog
            .title(t!("translation.document.title", name = title_name))
            .w(viewport.width * 0.82)
            .margin_top(viewport.height * 0.05)
            .overlay_closable(false)
            .child(content.clone())
            .footer(
                DialogFooter::new()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .when(retryable, |footer| {
                        footer.child(
                            Button::new("document-translation-retry")
                                .small()
                                .label(t!("translation.retry"))
                                .on_click(move |_, window, cx| {
                                    retry.update(cx, |view, cx| view.retry(window, cx))
                                }),
                        )
                    })
                    .child(
                        DialogClose::new().child(
                            Button::new("document-translation-close")
                                .small()
                                .label(t!("translation.close")),
                        ),
                    )
                    .child(
                        Button::new("document-translation-copy")
                            .small()
                            .label(t!("translation.document.copy"))
                            .disabled(!ready)
                            .on_click(move |_, _, cx| {
                                let text = copy.read(cx).text();
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }),
                    ),
            )
            .on_close(move |_, _, cx| {
                close.update(cx, |view, _| view.cancel());
            })
    });
}
