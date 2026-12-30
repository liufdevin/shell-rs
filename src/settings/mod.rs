//! 设置: the settings tab, the settings it edits and how they are applied.

mod app_theme;
mod apply;
mod assistant_page;
mod background_images;
mod external_editor_editor;
mod highlight_rules;
mod local_shell_editor;
mod model;
mod settings_panel;
mod settings_scroll;
mod shortcuts_editor;
mod sidebar_tools;
mod store;
mod sync_page;
mod terminal_tab_appearance;
mod terminal_themes;
mod title_bar;
mod translation_page;

pub use apply::apply;
pub use model::{
    AnalyticsSettings, AppSettings, Appearance, AssistantApproval, AssistantRunIn,
    AssistantSettings, Choice, DEFAULT_INTERFACE_FONT_FAMILY, DEFAULT_INTERFACE_FONT_SIZE,
    DeviceLogAppearance, ExternalCliSettings, HostMenuSort, INTERFACE_FONT_SIZE_RANGE,
    InterfaceLanguage, InterfaceSettings, LocalTerminalSettings, NotificationSettings,
    SidebarTools, SyncLocation, SyncSettings, TerminalFontSettings, TerminalHighlightSettings,
    TerminalThemeSettings, UpdateSettings, WindowSettings,
};
pub use model::{BackgroundImageSettings, DEFAULT_BACKGROUND_OPACITY, TerminalBackgroundSettings};
pub use settings_panel::{SettingsPanel, SettingsPanelEvent};
pub use store::{SettingsProblem, SettingsStore, SettingsStoreEvent};
pub use title_bar::{TitleBarDrop, TitleBarItem, TitleBarSettings};
