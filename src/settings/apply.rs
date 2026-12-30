use gpui_kit::component::{
    ActiveTheme as _, Theme, ThemeMode, WindowExt as _, notification::Notification,
};
use gpui_kit::*;

use crate::explorer::{
    ExternalEditor, FileIconStyle, FileSizeFormat, SftpPaneLayout, ShowHiddenFiles,
};
use crate::host::ShowHostDetails;
use crate::i18n::UiLocale;
use crate::terminal::{BackgroundImage, TerminalBackground};
use crate::terminal::{
    HighlightColor, TerminalColors, TerminalFont, TerminalHighlights, TerminalInteraction,
    WideTerminalSettings, is_font_installed,
};

use super::app_theme::{editor_highlight_theme, ui_theme, ui_theme_name};
use super::{AppSettings, DEFAULT_INTERFACE_FONT_FAMILY};

#[derive(Clone, Copy, PartialEq, Eq)]
struct AppliedTerminalTabColor(Option<HighlightColor>);

impl Global for AppliedTerminalTabColor {}

/// Bring the window in line with the settings: the theme chosen for the
/// appearance, in the app and its terminals, the interface's font size, the
/// locale, the terminal font,
/// mouse and highlight rules, the keyboard shortcuts, the SFTP size format and
/// icons, how many files SFTP moves at once, and whether it shows hidden
/// files.
/// Does nothing where they already agree, so it can run on every settings
/// change and every change of the system appearance.
pub fn apply(settings: AppSettings, window: &mut Window, cx: &mut App) {
    cx.set_global(crate::translation::TranslationEnabled(
        settings.translation.enabled,
    ));
    // Here, not only on a settings change: following the system, the theme
    // changes with the appearance.
    let mode = settings.appearance.theme_mode(window.appearance());
    let chosen = settings.terminal_theme.theme(mode);
    let app = settings.terminal_theme.app_theme(mode);
    let tab_color = AppliedTerminalTabColor(settings.terminal_tab_active_color);
    let tab_color_changed = cx.try_global::<AppliedTerminalTabColor>() != Some(&tab_color);
    if tab_color_changed
        || cx.theme().mode != mode
        || *cx.theme().theme_name() != ui_theme_name(app, cx)
        || (settings.terminal_theme.app_follows && TerminalColors::current(cx) != chosen)
    {
        let mut config = ui_theme(app, cx).as_ref().clone();
        if let Some(color) = settings.terminal_tab_active_color {
            config.colors.tab_active = Some(color.to_hex().into());
            config.colors.tab_active_foreground = Some(tab_foreground(color).into());
        }
        let theme = Theme::global_mut(cx);
        match mode {
            ThemeMode::Light => theme.light_theme = config.into(),
            ThemeMode::Dark => theme.dark_theme = config.into(),
        }
        Theme::change(mode, Some(window), cx);
        cx.set_global(tab_color);
        // The theme change resets the list hover to the theme's own.
        crate::app::deepen_list_hover(cx);
    }

    let interface_family = settings
        .interface
        .font_family
        .clone()
        .filter(|family| is_font_installed(family, cx))
        .unwrap_or_else(|| DEFAULT_INTERFACE_FONT_FAMILY.into());
    if cx.theme().font_family != interface_family {
        Theme::global_mut(cx).font_family = interface_family;
        Theme::sync_base(cx);
        window.refresh();
    }

    // 界面字号: the base font the interface's sizes follow. After the theme,
    // whose change keeps it.
    let font_size = px(settings.interface.font_size);
    if cx.theme().font_size != font_size {
        Theme::global_mut(cx).font_size = font_size;
        Theme::sync_base(cx);
        window.refresh();
    }

    let colors = TerminalColors::new(chosen);
    if cx.try_global::<TerminalColors>() != Some(&colors) {
        cx.set_global(colors);
        window.refresh();
    }

    let highlight_theme = editor_highlight_theme(chosen);
    if cx.theme().highlight_theme != highlight_theme {
        Theme::global_mut(cx).highlight_theme = highlight_theme;
        window.refresh();
    }

    let picture = settings.terminal_background.for_mode(mode);
    let background = TerminalBackground::new(
        picture
            .shown()
            .map(|image| BackgroundImage::new(image, picture.opacity)),
    );
    if cx.try_global::<TerminalBackground>() != Some(&background) {
        cx.set_global(background);
        window.refresh();
    }
    let details = ShowHostDetails(settings.host_details);
    if cx.try_global::<ShowHostDetails>() != Some(&details) {
        cx.set_global(details);
    }

    // Text is translated where it is drawn, so a redraw has it in the new
    // language; entities that hand text to gpui-kit to keep observe
    // `UiLocale` and give it again.
    let locale = settings.language.resolved();
    if cx.try_global::<UiLocale>() != Some(&UiLocale(locale)) {
        crate::i18n::set_locale(locale);
        cx.set_global(UiLocale(locale));
        window.refresh();
    }
    // Only the production main window installs the native tray service.
    #[cfg(windows)]
    crate::app::sync_window_tray(settings.window.close_to_tray, window, cx);

    let font = settings.terminal_font;
    let font = TerminalFont {
        // A family uninstalled since it was chosen gives way to the default.
        family: font
            .family
            .filter(|family| is_font_installed(family, cx))
            .map(SharedString::from),
        size: px(font.size),
        line_height: font.line_height,
    };
    if cx.try_global::<TerminalFont>() != Some(&font) {
        cx.set_global(font);
        window.refresh();
    }

    if cx.try_global::<WideTerminalSettings>() != Some(&settings.wide_terminal) {
        cx.set_global(settings.wide_terminal);
    }

    // Terminals observe cursor changes; mouse behavior is read on input.
    if cx.try_global::<TerminalInteraction>() != Some(&settings.terminal_interaction) {
        cx.set_global(settings.terminal_interaction);
    }
    let tab_indicators =
        crate::terminal::TerminalTabIndicators::new(settings.notifications.tab_output);
    if cx.try_global::<crate::terminal::TerminalTabIndicators>() != Some(&tab_indicators) {
        cx.set_global(tab_indicators);
    }
    if cx.try_global::<crate::terminal::SerialPreferences>() != Some(&settings.serial_preferences) {
        cx.set_global(settings.serial_preferences);
    }

    // Compiled once here for every terminal, which observe it; only when
    // the rules change, not on every change of the system appearance.
    let highlight = settings.terminal_highlight;
    let unchanged = cx
        .try_global::<TerminalHighlights>()
        .is_some_and(|current| {
            current
                .set()
                .is_made_of(highlight.enabled, &highlight.rules)
        });
    if !unchanged {
        cx.set_global(TerminalHighlights::new(highlight.enabled, highlight.rules));
    }

    // Rebuilds the keymap only when the user's changes differ from the
    // ones it was built with.
    crate::app::apply_shortcuts(&settings.shortcuts, &settings.snippet_shortcuts, cx);
    if let Some(message) = crate::app::take_system_hotkey_warning(cx) {
        // On startup the window's Root is not installed until construction returns.
        window.defer(cx, move |window, cx| {
            window.push_notification(Notification::warning(message), cx);
        });
    }

    if cx.try_global::<FileSizeFormat>() != Some(&settings.file_size_format) {
        cx.set_global(settings.file_size_format);
        window.refresh();
    }

    if cx.try_global::<FileIconStyle>() != Some(&settings.file_icon_style) {
        cx.set_global(settings.file_icon_style);
        window.refresh();
    }

    if cx.try_global::<SftpPaneLayout>() != Some(&settings.sftp_pane_layout) {
        cx.set_global(settings.sftp_pane_layout);
        window.refresh();
    }

    // For the SFTP worker threads, which have no app to look in.
    crate::sftp::set_parallel_transfers(settings.transfers.parallel);

    // The SFTP lists observe it and list their rows again.
    if cx.try_global::<ShowHiddenFiles>() != Some(&settings.show_hidden) {
        cx.set_global(settings.show_hidden);
    }

    // Read when a file list's menu opens and when the command runs.
    if cx.try_global::<ExternalEditor>() != Some(&settings.external_editor) {
        cx.set_global(settings.external_editor.clone());
    }
}

fn tab_foreground(color: HighlightColor) -> &'static str {
    let hex = color.to_hex();
    let channel = |start| {
        let value =
            u8::from_str_radix(&hex[start..start + 2], 16).unwrap_or_default() as f64 / 255.;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
    let black_contrast = (luminance + 0.05) / 0.05;
    let white_contrast = 1.05 / (luminance + 0.05);
    if black_contrast >= white_contrast {
        "#000000"
    } else {
        "#ffffff"
    }
}

#[cfg(test)]
mod terminal_tab_color_tests {
    use super::tab_foreground;
    use crate::terminal::HighlightColor;

    #[test]
    fn terminal_tab_text_keeps_contrast_against_custom_backgrounds() {
        assert_eq!(
            tab_foreground(HighlightColor::from_rgb(0x17365d)),
            "#ffffff"
        );
        assert_eq!(
            tab_foreground(HighlightColor::from_rgb(0xf1d58a)),
            "#000000"
        );
    }
}
