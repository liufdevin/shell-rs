use gpui_kit::component::{WindowExt as _, notification::Notification};
use gpui_kit::*;

use super::Workspace;
use crate::app::{TranslateEditor, TranslateSelection, TranslateTerminalBuffer, TranslationAction};
use crate::i18n::t;

impl Workspace {
    pub(super) fn on_translate_editor(
        &mut self,
        action: &TranslateEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editors.get(&action.0).cloned() else {
            return;
        };
        let settings = self.settings().read(cx).settings().translation;
        if !settings.enabled {
            return;
        }
        let (name, text) = {
            let editor = editor.read(cx);
            (editor.name(), editor.text(cx))
        };
        let (translator, credentials) = self.translation.read(cx).services();
        crate::translation::open_document_dialog(
            name,
            text,
            settings,
            translator,
            credentials,
            window,
            cx,
        );
    }

    pub(super) fn on_translate_selection(
        &mut self,
        _: &TranslateSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.settings().read(cx).settings().translation;
        if !settings.enabled {
            return;
        }
        let Some(terminal) = self.active_terminal(window, cx) else {
            return;
        };
        let Some(text) = terminal.read(cx).selection_text(cx) else {
            window.push_notification(Notification::info(t!("translation.error.empty")), cx);
            return;
        };
        let focus = terminal.read(cx).focus_handle();
        self.translation.update(cx, |translation, cx| {
            translation.show(text, settings, focus, window, cx)
        });
    }

    pub(super) fn on_translate_terminal_buffer(
        &mut self,
        _: &TranslateTerminalBuffer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = self.settings().read(cx).settings().translation;
        if !settings.enabled {
            return;
        }
        let Some(terminal) = self.active_terminal(window, cx) else {
            return;
        };
        let (translator, credentials) = self.translation.read(cx).services();
        terminal.update(cx, |terminal, cx| {
            terminal.show_terminal_translation(settings, translator, credentials, window, cx)
        });
    }

    pub(super) fn on_translation_action(
        &mut self,
        action: &TranslationAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.translation.update(cx, |translation, cx| {
            translation.command(action.0, window, cx)
        });
    }
}
