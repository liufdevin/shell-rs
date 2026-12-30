use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel, PanelEvent, TabGroup},
    group_box::GroupBoxVariant,
    h_flex,
    label::Label,
    menu::PopupMenu,
    separator::Separator,
    setting::{
        NumberFieldOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage,
        Settings,
    },
    switch::Switch,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{
    CatalogIcon, CenterTab, CloseSettings, CopyAgentSkill, InstallAgentSkill, InstallCliCommand,
    RefreshCliIntegration, RemoveAgentSkill, RemoveCliCommand,
};
use crate::cli::{AgentKind, BinaryStatus, CliIntegration, IntegrationStatus, SkillStatus};
use crate::explorer::{FileIcon, FileIconKind};
use crate::host::HostStore;
use crate::i18n::t;
use crate::sftp::{DEFAULT_PARALLEL_TRANSFERS, PARALLEL_TRANSFERS_RANGE};
use crate::shared::{ClosableTabTitle, Segment, SegmentedControl, close_tab_items};
use crate::sync::SyncService;
use crate::terminal::{
    FONT_SIZE_RANGE, LINE_HEIGHT_RANGE, TerminalColors, TerminalCursorStyle, TerminalFont,
    TerminalFontPreview, TerminalHighlights, WideColumns, WideTerminalSettings, is_font_installed,
    monospace_font_families, system_font_families,
};
use crate::update::{build_info, platform};

use super::background_images::{BackgroundImagesEditor, background_group};
use super::external_editor_editor::{ExternalEditorEditor, external_editor_field};
use super::highlight_rules::HighlightRulesEditor;
use super::local_shell_editor::{LocalShellEditor, local_shell_field};
use super::settings_scroll::SettingsScroll;
use super::shortcuts_editor::{ShortcutsEditor, shortcut_groups};
use super::sidebar_tools::sidebar_tools_group;
use super::terminal_tab_appearance::TerminalTabAppearanceEditor;
use super::terminal_themes::{app_follows_item, terminal_theme_item};
use super::{
    AppSettings, Choice, DEFAULT_INTERFACE_FONT_FAMILY, INTERFACE_FONT_SIZE_RANGE,
    NotificationSettings, SettingsStore, WindowSettings,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPanelEvent {
    Activated,
    Closed,
}

/// The 设置 tab in the center. There is at most one: opening settings again
/// brings this tab forward.
///
/// Two columns, from gpui-kit's `Settings`: the categories with a search
/// field on the left, the selected category's settings on the right. The
/// fields read and write the `SettingsStore`; the workspace applies what
/// changes.
pub struct SettingsPanel {
    store: Entity<SettingsStore>,
    flashing_driver_check: Entity<crate::flashing::DriverCheck>,
    rk_flashing_driver_check: Entity<crate::rk_flashing::DriverCheck>,
    /// The hosts' store, for AI 助手's model services, which sync with
    /// the hosts.
    hosts: Entity<HostStore>,
    /// What of the external CLI is installed, for 外部 CLI.
    integration: Entity<CliIntegration>,
    /// Where sync stands, for 同步.
    sync: Entity<SyncService>,
    lan_page: Option<Entity<crate::lan::LanPage>>,
    lan_subscription: Option<Subscription>,
    /// The rule table of 关键字高亮, whose fields keep their state across
    /// the page's renders.
    highlight_rules: Entity<HighlightRulesEditor>,
    background_images: Entity<BackgroundImagesEditor>,
    terminal_tab_appearance: Entity<TerminalTabAppearanceEditor>,
    /// 键盘快捷键, which knows which shortcut is taking new keys.
    shortcuts: Entity<ShortcutsEditor>,
    /// 终端 › 本地终端's field, with the shells installed here.
    local_shell: Entity<LocalShellEditor>,
    /// SFTP › 打开文件's field.
    external_editor: Entity<ExternalEditorEditor>,
    /// The monospace families to choose the terminal font from; empty until
    /// the scan in the background comes back.
    font_families: &'static [SharedString],
    interface_font_families: &'static [SharedString],
    /// The category last shown, for coming back to it. `Settings` keeps its
    /// choice in element state, which goes while the tab is hidden; its
    /// page header records the category it draws.
    shown_category: Rc<Cell<usize>>,
    scroll: Rc<SettingsScroll>,
    /// How many times a category was shown by asking for it: part of the
    /// id `Settings` keeps its choice under.
    restarts: u64,
    focus_handle: FocusHandle,
    tab_group: Option<WeakEntity<TabGroup>>,
    _subscriptions: [Subscription; 10],
    _font_scan: Task<()>,
    _lock_subscription: Option<Subscription>,
}

impl SettingsPanel {
    pub fn new(
        store: Entity<SettingsStore>,
        hosts: Entity<HostStore>,
        integration: Entity<CliIntegration>,
        sync: Entity<SyncService>,
        cmder: Entity<crate::terminal::Cmder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let highlight_rules = cx.new(|cx| HighlightRulesEditor::new(store.clone(), window, cx));
        let background_images = cx.new(|cx| BackgroundImagesEditor::new(store.clone(), window, cx));
        let terminal_tab_appearance =
            cx.new(|cx| TerminalTabAppearanceEditor::new(store.clone(), window, cx));
        let shortcuts = cx.new(|cx| ShortcutsEditor::new(store.clone(), window, cx));
        let local_shell = cx.new(|cx| LocalShellEditor::new(store.clone(), cmder, window, cx));
        let external_editor = cx.new(|cx| ExternalEditorEditor::new(store.clone(), window, cx));
        let flashing_driver_check = cx.new(|_| crate::flashing::DriverCheck::default());
        let rk_flashing_driver_check = cx.new(|_| crate::rk_flashing::DriverCheck::default());
        let subscriptions = [
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.observe(&hosts, |_, _, cx| cx.notify()),
            cx.observe(&background_images, |_, _, cx| cx.notify()),
            cx.observe(&shortcuts, |_, _, cx| cx.notify()),
            cx.observe(&local_shell, |_, _, cx| cx.notify()),
            cx.observe(&external_editor, |_, _, cx| cx.notify()),
            cx.observe(&integration, |_, _, cx| cx.notify()),
            cx.observe(&sync, |_, _, cx| cx.notify()),
            cx.observe(&flashing_driver_check, |_, _, cx| cx.notify()),
            cx.observe(&rk_flashing_driver_check, |_, _, cx| cx.notify()),
        ];
        // Loading every family takes a moment the first time; the process
        // keeps the answer, so later tabs have it at once.
        let text_system = cx.text_system().clone();
        let font_scan = cx.spawn(async move |this, cx| {
            let (families, interface_families) = cx
                .background_spawn(async move {
                    (
                        monospace_font_families(&text_system),
                        system_font_families(&text_system),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.font_families = families;
                this.interface_font_families = interface_families;
                cx.notify();
            });
        });
        let lock_subscription = crate::app_lock::AppLock::global(cx)
            .map(|lock| cx.observe(&lock, |_, _, cx| cx.notify()));
        Self {
            _lock_subscription: lock_subscription,
            store,
            flashing_driver_check,
            rk_flashing_driver_check,
            hosts,
            integration,
            sync,
            lan_page: None,
            lan_subscription: None,
            highlight_rules,
            background_images,
            terminal_tab_appearance,
            shortcuts,
            local_shell,
            external_editor,
            font_families: &[],
            interface_font_families: &[],
            shown_category: Rc::default(),
            scroll: Rc::default(),
            restarts: 0,
            focus_handle: cx.focus_handle(),
            tab_group: None,
            _subscriptions: subscriptions,
            _font_scan: font_scan,
        }
    }

    pub fn tab_group(&self) -> Option<WeakEntity<TabGroup>> {
        self.tab_group.clone()
    }

    pub fn flashing_driver_check(&self) -> &Entity<crate::flashing::DriverCheck> {
        &self.flashing_driver_check
    }

    pub fn rk_flashing_driver_check(&self) -> &Entity<crate::rk_flashing::DriverCheck> {
        &self.rk_flashing_driver_check
    }

    pub fn set_lan(
        &mut self,
        service: Entity<crate::lan::LanService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = cx.new(|cx| crate::lan::LanPage::new(service, window, cx));
        self.lan_subscription = Some(cx.observe(&page, |_, _, cx| cx.notify()));
        self.lan_page = Some(page);
        cx.notify();
    }

    /// Show 设置 › AI 助手, whatever category is on display.
    pub fn show_assistant(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = CATEGORIES
            .iter()
            .position(|category| category.title == "settings.category.assistant")
        {
            self.shown_category.set(ix);
            // `Settings` keeps the category it shows under its id: a new id
            // starts it over at `shown_category`.
            self.restarts += 1;
            cx.notify();
        }
    }

    /// Take the focus, and tell the workspace this is the tab ⌘W closes.
    /// Also called when the tab is opened again while already displayed,
    /// which the tab group does not report.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        cx.emit(SettingsPanelEvent::Activated);
    }
}

impl EventEmitter<PanelEvent> for SettingsPanel {}
impl EventEmitter<SettingsPanelEvent> for SettingsPanel {}

impl Focusable for SettingsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SettingsPanel {
    fn panel_name(&self) -> &'static str {
        "SettingsPanel"
    }

    /// Closing goes through `CloseSettings`; see `ClosableTabTitle`.
    fn closable(&self, _: &App) -> bool {
        false
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active {
            self.show(window, cx);
        }
    }

    fn on_added_to(&mut self, group: WeakEntity<TabGroup>, _: &mut Window, _: &mut Context<Self>) {
        self.tab_group = Some(group);
    }

    fn on_removed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.tab_group = None;
        if crate::shared::is_panel_transfer(cx.entity_id(), cx) {
            return;
        }
        cx.emit(SettingsPanelEvent::Closed);
    }
}

impl Panel for SettingsPanel {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (group, panel) = (self.tab_group.clone(), cx.entity_id());
        ClosableTabTitle::new(
            "settings-tab",
            Icon::new(CatalogIcon::Settings).small(),
            t!("settings.tab.title"),
        )
        .closable("close-settings", Box::new(CloseSettings))
        .context_menu(move |menu, _, cx| tab_menu(menu, group.clone(), panel, cx))
    }

    fn dropdown_menu(
        &mut self,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        tab_menu(menu, self.tab_group.clone(), cx.entity_id(), cx)
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll.begin_frame(window, cx);
        div()
            .id("settings")
            .test_support()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                Settings::new(ElementId::NamedInteger(
                    "settings-categories".into(),
                    self.restarts,
                ))
                // Split geometry is an API boundary that takes `Pixels`.
                .sidebar_width(px(228.))
                .with_group_variant(GroupBoxVariant::Outline)
                // Used only when the tab comes back and `Settings`
                // starts over.
                .default_selected_index(SelectIndex {
                    page_ix: self.shown_category.get(),
                    group_ix: None,
                })
                .pages(
                    CATEGORIES
                        .iter()
                        .enumerate()
                        .map(|(ix, category)| category.page(ix, self, cx)),
                ),
            )
    }
}

/// One category of the left column.
struct Category {
    /// The key of the title.
    title: &'static str,
    icon: CatalogIcon,
    /// The category's settings. `Settings` leaves out a page without groups,
    /// left column entry and all, so a category needs at least one.
    groups: CategoryGroups,
}

/// Builds a category's setting groups over the store they edit.
type CategoryGroups = fn(&SettingsPanel, &App) -> Vec<SettingGroup>;

/// The categories, in the order the left column lists them.
const CATEGORIES: [Category; 12] = [
    Category {
        title: "settings.category.appearance",
        icon: CatalogIcon::Palette,
        groups: appearance_groups,
    },
    Category {
        title: "settings.category.terminal",
        icon: CatalogIcon::Terminal,
        groups: terminal_groups,
    },
    Category {
        title: "settings.category.sftp",
        icon: CatalogIcon::FolderTree,
        groups: sftp_groups,
    },
    Category {
        title: "settings.category.highlight",
        icon: CatalogIcon::Highlighter,
        groups: highlight_groups,
    },
    Category {
        title: "settings.category.shortcuts",
        icon: CatalogIcon::Keyboard,
        groups: shortcuts_groups,
    },
    Category {
        title: "settings.category.external_cli",
        icon: CatalogIcon::SquareTerminal,
        groups: external_cli_groups,
    },
    Category {
        title: "settings.category.assistant",
        icon: CatalogIcon::BotMessageSquare,
        groups: assistant_groups,
    },
    Category {
        title: "settings.category.sync",
        icon: CatalogIcon::CloudSync,
        groups: sync_groups,
    },
    Category {
        title: "settings.category.application",
        icon: CatalogIcon::AppWindow,
        groups: application_groups,
    },
    Category {
        title: "settings.category.lan",
        icon: CatalogIcon::Laptop,
        groups: lan_groups,
    },
    Category {
        title: "translation.settings.title",
        icon: CatalogIcon::Languages,
        groups: translation_groups,
    },
    Category {
        title: "settings.category.about",
        icon: CatalogIcon::Info,
        groups: about_groups,
    },
];

fn lan_groups(panel: &SettingsPanel, _cx: &App) -> Vec<SettingGroup> {
    let Some(page) = panel.lan_page.clone() else {
        return Vec::new();
    };
    let page_for_render = page.clone();
    vec![SettingGroup::new().items([
        SettingItem::render(move |_, _, cx| page_for_render.read(cx).render_settings(cx)).keywords(
            [
                t!("settings.category.lan"),
                t!("lan.tab.connect"),
                t!("lan.tab.share"),
                t!("lan.tab.access"),
                t!("lan.tab.activity"),
                t!("lan.tab.settings"),
                t!("lan.section.firewall"),
                t!("lan.section.password"),
                t!("lan.firewall.configure"),
                t!("lan.blacklist"),
                t!("lan.devices.local_title"),
                t!("lan.power.title"),
            ],
        ),
    ])]
}

impl Category {
    /// The page of the category at `ix` in `CATEGORIES`.
    fn page(&self, ix: usize, panel: &SettingsPanel, cx: &App) -> SettingPage {
        let shown = panel.shown_category.clone();
        SettingPage::new(t!(self.title))
            .icon(Icon::new(self.icon))
            // Drawn only for the page on display: nothing to see, it notes
            // which one that is.
            .title_suffix(move |_, _| {
                shown.set(ix);
                Empty
            })
            .groups(
                (self.groups)(panel, cx)
                    .into_iter()
                    .enumerate()
                    .map(|(group_ix, group)| {
                        let scroll = panel.scroll.clone();
                        group.footer(move |_, _| scroll.marker(ix, group_ix))
                    }),
            )
    }
}

/// 外观.
fn appearance_groups(panel: &SettingsPanel, _: &App) -> Vec<SettingGroup> {
    let store = &panel.store;
    let (status_reader, status_writer) = (store.clone(), store.clone());
    vec![
        SettingGroup::new()
            .title(t!("settings.appearance.interface"))
            .items([
                SettingItem::new(
                    t!("settings.appearance.language"),
                    choice_field(
                        store,
                        |settings| settings.language,
                        |settings, language| settings.language = language,
                    ),
                ),
                SettingItem::new(
                    t!("settings.appearance.mode"),
                    choice_field(
                        store,
                        |settings| settings.appearance,
                        |settings, appearance| settings.appearance = appearance,
                    ),
                ),
                SettingItem::new(
                    t!("settings.appearance.font_family"),
                    interface_font_family_field(panel),
                )
                .description(t!("settings.appearance.font_family_description"))
                .keywords(keywords(t!("settings.appearance.font_family_keywords"))),
                SettingItem::new(
                    t!("settings.appearance.font_size"),
                    font_size_field(
                        store,
                        INTERFACE_FONT_SIZE_RANGE,
                        |settings| settings.interface.font_size,
                        |settings, size| settings.interface.font_size = size,
                    ),
                )
                .description(t!("settings.appearance.font_size_description"))
                .keywords(keywords(t!("settings.appearance.font_size_keywords"))),
                SettingItem::new(
                    t!("settings.appearance.status_system_info"),
                    SettingField::switch(
                        move |cx| status_reader.read(cx).settings().status_system_info,
                        move |on, cx| {
                            status_writer.update(cx, |store, cx| {
                                store.update(|settings| settings.status_system_info = on, cx)
                            });
                        },
                    )
                    .default_value(false),
                )
                .description(t!("settings.appearance.status_system_info_description"))
                .keywords(keywords(t!(
                    "settings.appearance.status_system_info_keywords"
                ))),
                SettingItem::new(
                    t!("settings.appearance.terminal_tab_color"),
                    SettingField::render({
                        let editor = panel.terminal_tab_appearance.clone();
                        move |_, _, _| editor.clone()
                    })
                    .on_reset(
                        {
                            let store = panel.store.clone();
                            move |cx| {
                                store
                                    .read(cx)
                                    .settings()
                                    .terminal_tab_active_color
                                    .is_some()
                            }
                        },
                        {
                            let editor = panel.terminal_tab_appearance.clone();
                            move |window, cx| {
                                editor.update(cx, |editor, cx| editor.reset(window, cx))
                            }
                        },
                    ),
                )
                .description(t!("settings.appearance.terminal_tab_color_description"))
                .keywords(keywords(t!(
                    "settings.appearance.terminal_tab_color_keywords"
                ))),
            ]),
        SettingGroup::new()
            .title(t!("settings.appearance.theme"))
            .description(t!("settings.appearance.theme_description"))
            .items([app_follows_item(store), terminal_theme_item(store)]),
        background_group(
            &panel.background_images,
            store,
            gpui_kit::component::ThemeMode::Light,
        ),
        background_group(
            &panel.background_images,
            store,
            gpui_kit::component::ThemeMode::Dark,
        ),
    ]
}

/// What the preview shows: letters, digits, the characters that are easy to
/// confuse, symbols, Chinese (two cells a character), line drawing, and a
/// command line.
const PREVIEW_LINES: &[&str] = &[
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "abcdefghijklmnopqrstuvwxyz",
    "0123456789  0O 1lI| ,.;:'\"`",
    "~!@#$%^&*()-_=+[]{}<>/\\?",
    "中文预览：你好，世界！", // i18n: keep (shows how two-cell characters look)
    "┌──┬──┐ ░▒▓█ ←↑→↓ ✓",
    "root@web-01:~$ tail -f /var/log/syslog",
];

/// 终端.
fn terminal_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    let store = &panel.store;
    let defaults = AppSettings::default().terminal_font;
    vec![
        SettingGroup::new()
            .title(t!("settings.terminal.font"))
            .items([
                SettingItem::new(t!("settings.terminal.family"), font_family_field(panel, cx))
                    .description(t!("settings.terminal.family_description")),
                SettingItem::new(
                    t!("settings.terminal.size"),
                    font_size_field(
                        store,
                        FONT_SIZE_RANGE,
                        |settings| settings.terminal_font.size,
                        |settings, size| settings.terminal_font.size = size,
                    ),
                )
                .description(t!("settings.terminal.size_description")),
                SettingItem::new(
                    t!("settings.terminal.line_height"),
                    number_field(
                        store,
                        NumberFieldOptions {
                            min: *LINE_HEIGHT_RANGE.start() as f64,
                            max: *LINE_HEIGHT_RANGE.end() as f64,
                            step: 0.1,
                        },
                        |settings| settings.terminal_font.line_height,
                        |settings, line_height| settings.terminal_font.line_height = line_height,
                    )
                    .default_value(defaults.line_height as f64),
                )
                .description(t!("settings.terminal.line_height_description")),
                SettingItem::render(|_, _, cx| {
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(div().text_sm().child(t!("settings.preview")))
                        .child(
                            div()
                                .w_full()
                                .p_3()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(TerminalColors::current(cx).background())
                                .overflow_hidden()
                                .child(TerminalFontPreview::new(
                                    "terminal-font-preview",
                                    PREVIEW_LINES,
                                )),
                        )
                })
                .keywords(keywords(t!("settings.terminal.preview_keywords"))),
            ]),
        interaction_group(store),
        sidebar_tools_group(store),
        notification_group(store),
        wide_terminal_group(store, cx),
        local_terminal_group(panel),
    ]
}

fn wide_terminal_group(store: &Entity<SettingsStore>, cx: &App) -> SettingGroup {
    let defaults = WideTerminalSettings::default();
    let range = WideTerminalSettings::RANGE;
    let (reader, writer) = (store.clone(), store.clone());
    let (fit_reader, fit_writer) = (store.clone(), store.clone());
    SettingGroup::new().title(t!("settings.wide.title")).items([
        SettingItem::new(
            t!("settings.wide.enabled"),
            SettingField::switch(
                move |cx| reader.read(cx).settings().wide_terminal.enabled,
                move |on, cx| {
                    writer.update(cx, |store, cx| {
                        store.update(|settings| settings.wide_terminal.enabled = on, cx)
                    })
                },
            )
            .default_value(defaults.enabled),
        )
        .description(t!("settings.wide.enabled_description"))
        .keywords(keywords(t!("settings.wide.keywords"))),
        SettingItem::new(
            t!("settings.wide.scope"),
            choice_field(
                store,
                |s| s.wide_terminal.scope,
                |s, scope| s.wide_terminal.scope = scope,
            ),
        ),
        SettingItem::new(
            t!("settings.wide.columns"),
            choice_field(
                store,
                |s| s.wide_terminal.columns,
                |s, columns| s.wide_terminal.columns = columns,
            ),
        )
        .description(t!("settings.wide.columns_description")),
        SettingItem::new(
            t!("settings.wide.custom_columns"),
            number_field(
                store,
                NumberFieldOptions {
                    min: *range.start() as f64,
                    max: *range.end() as f64,
                    step: 1.,
                },
                |s| s.wide_terminal.custom_columns as f32,
                |s, count| s.wide_terminal.custom_columns = count.round() as usize,
            )
            .default_value(defaults.custom_columns as f64),
        )
        .description(t!(
            "settings.wide.custom_description",
            min = *range.start(),
            max = *range.end()
        ))
        .disabled(store.read(cx).settings().wide_terminal.columns != WideColumns::Custom),
        SettingItem::new(
            t!("settings.wide.fit"),
            SettingField::switch(
                move |cx| fit_reader.read(cx).settings().wide_terminal.auto_fit,
                move |on, cx| {
                    fit_writer.update(cx, |store, cx| {
                        store.update(|settings| settings.wide_terminal.auto_fit = on, cx)
                    })
                },
            )
            .default_value(defaults.auto_fit),
        )
        .description(t!(
            "settings.wide.fit_description",
            min = *FONT_SIZE_RANGE.start()
        )),
    ])
}

/// 终端 → 本地终端: the program a local terminal runs, and whether 项目's
/// terminals keep their output. The shell's row stacks, so a path with its
/// arguments has the page's width.
fn local_terminal_group(panel: &SettingsPanel) -> SettingGroup {
    let (editor, reset) = (panel.local_shell.clone(), panel.local_shell.clone());
    let start_editor = panel.local_shell.clone();
    let store = panel.store.clone();
    let (reader, writer) = (panel.store.clone(), panel.store.clone());
    let cmder_editor = panel.local_shell.clone();
    SettingGroup::new()
        .title(t!("settings.local_terminal.title"))
        .items([
            SettingItem::new(
                t!("settings.local_terminal.shell"),
                SettingField::render(move |options, _, cx| local_shell_field(&editor, options, cx))
                    .on_reset(
                        move |cx| store.read(cx).settings().local_terminal.shell.is_some(),
                        move |window, cx| {
                            reset.update(cx, |editor, cx| editor.choose(None, window, cx));
                        },
                    ),
            )
            .description(t!("settings.local_terminal.shell_description"))
            .layout(Axis::Vertical)
            .keywords(keywords(t!("settings.local_terminal.keywords"))),
            SettingItem::new(
                t!("settings.local_terminal.start_directory"),
                SettingField::render(move |options, _, cx| {
                    super::local_shell_editor::start_directory_field(&start_editor, options, cx)
                }),
            )
            .layout(Axis::Vertical)
            .description(t!("settings.local_terminal.start_directory_description"))
            .keywords(keywords(t!(
                "settings.local_terminal.start_directory_keywords"
            ))),
            SettingItem::new(
                t!("settings.local_terminal.keep_output"),
                SettingField::switch(
                    move |cx| reader.read(cx).settings().local_terminal.keep_output,
                    move |on, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(|settings| settings.local_terminal.keep_output = on, cx)
                        });
                    },
                )
                .default_value(true),
            )
            .description(t!("settings.local_terminal.keep_output_description"))
            .keywords(keywords(t!("settings.local_terminal.keep_output_keywords"))),
            SettingItem::new(
                t!("settings.local_terminal.cmder"),
                SettingField::render(move |options, _, cx| {
                    super::local_shell_editor::cmder_field(&cmder_editor, options, cx)
                }),
            )
            .layout(Axis::Vertical)
            .description(t!("settings.local_terminal.cmder_description")),
        ])
}

/// 终端 → 终端交互: mouse behavior and the default cursor.
fn interaction_group(store: &Entity<SettingsStore>) -> SettingGroup {
    let (reader, writer) = (store.clone(), store.clone());
    let (cursor_reader, cursor_writer) = (store.clone(), store.clone());
    let (citation_reader, citation_writer) = (store.clone(), store.clone());
    SettingGroup::new()
        .title(t!("settings.interaction.title"))
        .items([
            SettingItem::new(
                t!("settings.interaction.copy_on_select"),
                SettingField::switch(
                    move |cx| {
                        reader
                            .read(cx)
                            .settings()
                            .terminal_interaction
                            .copy_on_select
                    },
                    move |on, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.terminal_interaction.copy_on_select = on,
                                cx,
                            )
                        });
                    },
                )
                .default_value(false),
            )
            .description(t!("settings.interaction.copy_on_select_description")),
            SettingItem::new(
                t!("settings.interaction.right_click"),
                choice_field(
                    store,
                    |settings| settings.terminal_interaction.right_click,
                    |settings, action| settings.terminal_interaction.right_click = action,
                ),
            )
            .description(t!("settings.interaction.right_click_description")),
            SettingItem::new(
                t!("settings.interaction.middle_click"),
                choice_field(
                    store,
                    |settings| settings.terminal_interaction.middle_click,
                    |settings, action| settings.terminal_interaction.middle_click = action,
                ),
            )
            .description(t!("settings.interaction.middle_click_description")),
            SettingItem::new(
                t!("settings.interaction.cursor_style"),
                cursor_style_field(store),
            )
            .description(t!("settings.interaction.cursor_style_description")),
            SettingItem::new(
                t!("settings.interaction.cursor_blinking"),
                SettingField::switch(
                    move |cx| {
                        cursor_reader
                            .read(cx)
                            .settings()
                            .terminal_interaction
                            .cursor_blinking
                    },
                    move |on, cx| {
                        cursor_writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.terminal_interaction.cursor_blinking = on,
                                cx,
                            )
                        });
                    },
                )
                .default_value(true),
            ),
            SettingItem::new(
                t!("settings.interaction.hide_ai_citations"),
                SettingField::switch(
                    move |cx| {
                        citation_reader
                            .read(cx)
                            .settings()
                            .terminal_interaction
                            .hide_ai_citations
                    },
                    move |on, cx| {
                        citation_writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.terminal_interaction.hide_ai_citations = on,
                                cx,
                            )
                        });
                    },
                )
                .default_value(false),
            )
            .description(t!("settings.interaction.hide_ai_citations_description"))
            .keywords(keywords(t!(
                "settings.interaction.hide_ai_citations_keywords"
            ))),
        ])
}

fn cursor_style_field(store: &Entity<SettingsStore>) -> SettingField<SharedString> {
    let (reader, dirty, reset) = (store.clone(), store.clone(), store.clone());
    SettingField::render(move |options, _, cx| {
        let chosen = reader.read(cx).settings().terminal_interaction.cursor_style;
        let writer = reader.clone();
        div().child(
            SegmentedControl::new("terminal-cursor-style")
                .compact()
                .with_size(options.size())
                .selected_index(
                    TerminalCursorStyle::ALL
                        .iter()
                        .position(|style| *style == chosen),
                )
                .segments(TerminalCursorStyle::ALL.iter().map(|&style| {
                    let color = if style == chosen {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    };
                    let shape = match style {
                        TerminalCursorStyle::Block => div().w_2().h_3(),
                        TerminalCursorStyle::Underline => div().w_2().h_0p5(),
                        TerminalCursorStyle::Beam => div().w_0p5().h_3(),
                    };
                    Segment::new(style.label())
                        .disabled(options.is_disabled())
                        .prefix(
                            div()
                                .w_3()
                                .h_4()
                                .flex_none()
                                .flex()
                                .items_end()
                                .justify_center()
                                .pb_0p5()
                                .child(shape.bg(color)),
                        )
                }))
                .on_change(move |ix, _, cx| {
                    if let Some(&style) = TerminalCursorStyle::ALL.get(*ix) {
                        writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.terminal_interaction.cursor_style = style,
                                cx,
                            )
                        });
                    }
                }),
        )
    })
    .on_reset(
        move |cx| {
            dirty.read(cx).settings().terminal_interaction.cursor_style
                != TerminalCursorStyle::default()
        },
        move |_, cx| {
            reset.update(cx, |store, cx| {
                store.update(
                    |settings| {
                        settings.terminal_interaction.cursor_style = TerminalCursorStyle::default()
                    },
                    cx,
                )
            });
        },
    )
}

/// 终端 → 通知: when the window is not in front, the system's notification;
/// when another tab is, one in the window.
fn notification_group(store: &Entity<SettingsStore>) -> SettingGroup {
    let switch = |read: fn(&NotificationSettings) -> bool,
                  write: fn(&mut NotificationSettings, bool)| {
        let (reader, writer) = (store.clone(), store.clone());
        SettingField::switch(
            move |cx| read(&reader.read(cx).settings().notifications),
            move |on, cx| {
                writer.update(cx, |store, cx| {
                    store.update(|settings| write(&mut settings.notifications, on), cx)
                });
            },
        )
        .default_value(true)
    };
    SettingGroup::new()
        .title(t!("settings.notifications.title"))
        .description(t!("settings.notifications.description"))
        .items([
            SettingItem::new(
                t!("settings.notifications.programs"),
                switch(
                    |settings| settings.programs,
                    |settings, on| settings.programs = on,
                ),
            )
            .description(t!("settings.notifications.programs_description")),
            SettingItem::new(
                t!("settings.notifications.bell"),
                switch(|settings| settings.bell, |settings, on| settings.bell = on),
            )
            .description(t!("settings.notifications.bell_description")),
            SettingItem::new(
                t!("settings.notifications.tab_output"),
                switch(
                    |settings| settings.tab_output,
                    |settings, on| settings.tab_output = on,
                ),
            )
            .description(t!("settings.notifications.tab_output_description")),
        ])
}

/// What the SFTP preview lists after a plain folder and a plain file: what a
/// server's home folder and a project deployed on it hold, each with a color
/// icon of its own, dot files lighter as when the lists show them.
const FILE_ICON_PREVIEW: &[(&str, FileIconKind)] = &[
    (".config", FileIconKind::Folder),
    ("logs", FileIconKind::Folder),
    ("scripts", FileIconKind::Folder),
    (".bashrc", FileIconKind::File),
    ("deploy.sh", FileIconKind::File),
    ("docker-compose.yml", FileIconKind::File),
    ("nginx.conf", FileIconKind::File),
    ("backup.tar.gz", FileIconKind::File),
];

/// SFTP: how many files move at once, the right sidebar's 文件, and the
/// file lists' icons and how they look.
fn sftp_groups(panel: &SettingsPanel, _: &App) -> Vec<SettingGroup> {
    let (follow_reader, follow_writer) = (panel.store.clone(), panel.store.clone());
    let (editor, reset, editor_store) = (
        panel.external_editor.clone(),
        panel.external_editor.clone(),
        panel.store.clone(),
    );
    vec![
        SettingGroup::new()
            .title(t!("settings.sftp.transfers"))
            .items([SettingItem::new(
                t!("settings.sftp.parallel"),
                parallel_transfers_field(&panel.store),
            )
            .description(t!("settings.sftp.parallel_description"))
            .keywords(keywords(t!("settings.sftp.parallel_keywords")))]),
        // The row stacks, so a path with its arguments has the page's width.
        SettingGroup::new()
            .title(t!("settings.sftp.open_files"))
            .items([SettingItem::new(
                t!("settings.external_editor.title"),
                SettingField::render(move |options, _, cx| {
                    external_editor_field(&editor, options, cx)
                })
                .on_reset(
                    move |cx| {
                        editor_store
                            .read(cx)
                            .settings()
                            .external_editor
                            .command
                            .is_some()
                    },
                    move |window, cx| {
                        reset.update(cx, |editor, cx| editor.choose(None, window, cx));
                    },
                ),
            )
            .description(t!("settings.external_editor.description"))
            .layout(Axis::Vertical)
            .keywords(keywords(t!("settings.external_editor.keywords")))]),
        SettingGroup::new()
            .title(t!("settings.sftp.file_sidebar"))
            .items([SettingItem::new(
                t!("settings.sftp.detect_follow"),
                SettingField::switch(
                    move |cx| {
                        follow_reader
                            .read(cx)
                            .settings()
                            .file_sidebar
                            .detect_directory_follow
                    },
                    move |on, cx| {
                        follow_writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.file_sidebar.detect_directory_follow = on,
                                cx,
                            )
                        });
                    },
                )
                .default_value(true),
            )
            .description(t!("settings.sftp.detect_follow_description"))
            .keywords(keywords(t!("settings.sftp.follow_keywords")))]),
        SettingGroup::new()
            .title(t!("settings.sftp.file_list"))
            .items([
                SettingItem::new(
                    t!("settings.sftp.pane_layout"),
                    choice_field(
                        &panel.store,
                        |settings| settings.sftp_pane_layout,
                        |settings, layout| settings.sftp_pane_layout = layout,
                    ),
                )
                .description(t!("settings.sftp.pane_layout_description"))
                .keywords(keywords(t!("settings.sftp.pane_layout_keywords"))),
                SettingItem::new(
                    t!("settings.sftp.icon_style"),
                    choice_field(
                        &panel.store,
                        |settings| settings.file_icon_style,
                        |settings, style| settings.file_icon_style = style,
                    ),
                )
                .description(t!("settings.sftp.icon_style_description")),
                SettingItem::render(|_, _, cx| {
                    let row = |id: &str, label: SharedString, icon: FileIcon, hidden: bool| {
                        h_flex()
                            .id(ElementId::Name(format!("preview:{id}").into()))
                            .min_w_0()
                            .gap_2()
                            .when(hidden, |row| row.text_color(cx.theme().muted_foreground))
                            .child(icon.dimmed(hidden))
                            .child(div().min_w_0().truncate().child(label))
                            .test_support()
                    };
                    // The plain ones first, side by side, called what they
                    // are. Named nothing, they get the plain icons whatever
                    // the label says.
                    let plain = [
                        (
                            "folder",
                            t!("settings.sftp.preview_folder"),
                            FileIconKind::Folder,
                        ),
                        ("file", t!("settings.sftp.preview_file"), FileIconKind::File),
                    ]
                    .into_iter()
                    .map(|(id, label, kind)| row(id, label, FileIcon::new("", kind), false));
                    let named = FILE_ICON_PREVIEW.iter().map(|&(name, kind)| {
                        row(
                            name,
                            name.into(),
                            FileIcon::new(name, kind),
                            name.starts_with('.'),
                        )
                    });
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(div().text_sm().child(t!("settings.preview")))
                        .child(
                            div()
                                .id("file-icon-preview")
                                .test_support()
                                .w_full()
                                .grid()
                                .grid_cols(2)
                                .gap_x_4()
                                .gap_y_1()
                                .p_3()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().tokens.table)
                                .text_sm()
                                .children(plain.chain(named)),
                        )
                })
                .keywords(keywords(t!("settings.sftp.keywords"))),
            ]),
    ]
}

/// What the 关键字高亮 preview shows: a service's log followed on a server,
/// with what the example rules color (levels and addresses) and lines they
/// leave alone.
const HIGHLIGHT_PREVIEW_LINES: &[&str] = &[
    "root@web-01:~# tail -f /var/log/orders/app.log",
    "09:12:03 INFO  orders listening on 0.0.0.0:8080",
    "09:12:41 WARN  slow query: 2.31s on table order_items",
    "09:13:07 ERROR upstream 10.20.3.15:5432 refused connection",
    "09:13:08 INFO  retrying in 5s (attempt 2/5)",
];

/// 关键字高亮: the switch, a preview of the rules in the terminal's font and
/// colors, and the rules.
fn highlight_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    let (reader, writer) = (panel.store.clone(), panel.store.clone());
    let count = panel
        .store
        .read(cx)
        .settings()
        .terminal_highlight
        .rules
        .len();
    let editor = panel.highlight_rules.clone();
    vec![
        SettingGroup::new()
            .title(t!("settings.highlight.options"))
            .items([SettingItem::new(
                t!("settings.highlight.enabled"),
                SettingField::switch(
                    move |cx| reader.read(cx).settings().terminal_highlight.enabled,
                    move |enabled, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.terminal_highlight.enabled = enabled,
                                cx,
                            )
                        });
                    },
                )
                .default_value(true),
            )
            .description(t!("settings.highlight.enabled_description"))]),
        SettingGroup::new()
            .title(t!("settings.preview"))
            .description(t!("settings.highlight.preview_description"))
            .items([highlight_preview_item()]),
        SettingGroup::new()
            .title(t!("settings.highlight.rules", count = count))
            .description(t!("settings.highlight.rules_description"))
            .items([SettingItem::render(move |_, _, _| editor.clone())
                .keywords(keywords(t!("settings.highlight.rules_keywords")))]),
    ]
}

/// The preview: sample output in the terminal's font and theme, colored by
/// the rules in effect, as a terminal would show it. The group's outline is
/// its frame; the theme's background is set in from it.
fn highlight_preview_item() -> SettingItem {
    SettingItem::render(|_, window, cx| {
        let rules = TerminalHighlights::current(cx);
        let font = TerminalFont::current(cx);
        let colors = TerminalColors::current(cx);
        div()
            .id("highlight-preview")
            .test_support()
            .w_full()
            .p_3()
            .rounded(cx.theme().radius)
            .bg(colors.background())
            .text_color(colors.foreground())
            .font_family(font.family(cx))
            .text_size(font.size)
            .line_height(font.row_height(window))
            .overflow_hidden()
            .children(HIGHLIGHT_PREVIEW_LINES.iter().map(|line| {
                let highlights = rules.spans(line).into_iter().map(|(range, color)| {
                    (
                        range,
                        HighlightStyle {
                            color: Some(color.hsla()),
                            ..HighlightStyle::default()
                        },
                    )
                });
                div()
                    .whitespace_nowrap()
                    .child(StyledText::new(*line).with_highlights(highlights))
            }))
    })
    .keywords(keywords(t!("settings.highlight.preview_keywords")))
}

/// 键盘快捷键.
fn shortcuts_groups(panel: &SettingsPanel, _: &App) -> Vec<SettingGroup> {
    shortcut_groups(&panel.shortcuts)
}

/// AI 助手.
fn assistant_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    let store = panel.store.clone();
    super::assistant_page::assistant_groups(
        &panel.store,
        &panel.hosts,
        |read, write| choice_field(&store, read, write),
        cx,
    )
}

/// 同步.
fn sync_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    super::sync_page::sync_groups(&panel.sync, cx)
}

fn translation_groups(panel: &SettingsPanel, _: &App) -> Vec<SettingGroup> {
    super::translation_page::groups(&panel.store)
}

/// 应用 → 窗口: what the next launch restores of the main window.
fn application_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    let store = &panel.store;
    let switch =
        |read: fn(&WindowSettings) -> bool, write: fn(&mut WindowSettings, bool), default| {
            let (reader, writer) = (store.clone(), store.clone());
            SettingField::switch(
                move |cx| read(&reader.read(cx).settings().window),
                move |on, cx| {
                    writer.update(cx, |store, cx| {
                        store.update(|settings| write(&mut settings.window, on), cx)
                    });
                },
            )
            .default_value(default)
        };
    let window_group = SettingGroup::new()
        .title(t!("settings.window.title"))
        .items([
            SettingItem::new(
                t!("settings.window.remember_size"),
                switch(
                    |window| window.remember_size,
                    |window, on| window.remember_size = on,
                    true,
                ),
            )
            .description(t!("settings.window.remember_size_description")),
            SettingItem::new(
                t!("settings.window.remember_position"),
                switch(
                    |window| window.remember_position,
                    |window, on| window.remember_position = on,
                    true,
                ),
            )
            .description(t!("settings.window.remember_position_description")),
            SettingItem::new(
                t!("settings.window.confirm_quit"),
                switch(
                    |window| window.confirm_quit,
                    |window, on| window.confirm_quit = on,
                    true,
                ),
            )
            .description(t!("settings.window.confirm_quit_description")),
        ]);
    let window_group = if cfg!(windows) {
        window_group.item(
            SettingItem::new(
                t!("settings.window.close_to_tray"),
                switch(
                    |window| window.close_to_tray,
                    |window, on| window.close_to_tray = on,
                    false,
                ),
            )
            .description(t!("settings.window.close_to_tray_description")),
        )
    } else {
        window_group
    };
    let mut groups = vec![window_group, app_lock_group(&panel.store, cx)];
    let store = panel.store.clone();
    groups.push(
        SettingGroup::new()
            .title(t!("serial.assistant.title"))
            .items([SettingItem::new(
                t!("serial.assistant.show_entry"),
                SettingField::render(move |options, _, cx| {
                    let enabled = store.read(cx).settings().window.show_serial_assistant;
                    let writer = store.clone();
                    Switch::new("show-serial-assistant")
                        .with_size(options.size())
                        .accessibility_label(t!("serial.assistant.show_entry"))
                        .checked(enabled)
                        .on_change(move |enabled, _, cx| {
                            writer.update(cx, |store, cx| {
                                store.update(
                                    |settings| settings.window.show_serial_assistant = *enabled,
                                    cx,
                                )
                            });
                        })
                }),
            )
            .description(t!("serial.assistant.show_entry_description"))
            .keywords(keywords(t!("serial.assistant.title")))]),
    );
    if cfg!(windows) {
        groups.push(
            SettingGroup::new()
                .title(t!("serial.maintenance.title"))
                .items([SettingItem::new(
                    t!("serial.maintenance.title"),
                    SettingField::render(|options, _, _| {
                        Button::new("open-serial-maintenance")
                            .outline()
                            .with_size(options.size())
                            .label(t!("serial.maintenance.open"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::app::SerialMaintenanceAction(
                                        crate::serial::maintenance::SerialMaintenanceCommand::Open,
                                    )),
                                    cx,
                                )
                            })
                    }),
                )
                .description(t!("serial.maintenance.settings_description"))
                .keywords(keywords(t!("serial.maintenance.keywords")))]),
        );
    }
    if cfg!(windows) {
        let store = panel.store.clone();
        let key_write_store = store.clone();
        let driver = panel.flashing_driver_check.read(cx);
        let checking = driver.is_checking();
        groups.push(
            SettingGroup::new().title(t!("flashing.title")).items([
                SettingItem::new(
                    t!("flashing.settings.enabled"),
                    SettingField::render(move |options, _, cx| {
                        let enabled = store.read(cx).settings().flashing_enabled;
                        let writer = store.clone();
                        Switch::new("flashing-enabled")
                            .with_size(options.size())
                            .accessibility_label(t!("flashing.settings.enabled"))
                            .checked(enabled)
                            .on_change(move |enabled, _, cx| {
                                writer.update(cx, |store, cx| {
                                    store
                                        .update(|settings| settings.flashing_enabled = *enabled, cx)
                                });
                            })
                    }),
                )
                .description(t!("flashing.settings.description"))
                .keywords(keywords(t!("flashing.title"))),
                SettingItem::new(
                    t!("flashing.settings.recent_limit"),
                    flashing_recent_limit_field(&panel.store),
                )
                .description(t!("flashing.settings.recent_limit_description"))
                .keywords(keywords(t!("flashing.title"))),
                SettingItem::new(
                    t!("flashing.settings.key_writing"),
                    SettingField::render(move |options, _, cx| {
                        let enabled = key_write_store.read(cx).key_write_access.enabled();
                        let settings = key_write_store.clone();
                        Switch::new("flashing-key-write-enabled")
                            .with_size(options.size())
                            .accessibility_label(t!("flashing.settings.key_writing"))
                            .checked(enabled)
                            .on_change(move |_, window, cx| {
                                crate::flashing::toggle_key_writing(settings.clone(), window, cx);
                            })
                    }),
                )
                .description(t!("flashing.settings.key_writing_description"))
                .keywords(keywords(t!("flashing.title"))),
                SettingItem::new(
                    t!("flashing.driver.title"),
                    SettingField::render(move |options, _, _| {
                        Button::new("flashing-driver-check")
                            .outline()
                            .with_size(options.size())
                            .label(if checking {
                                t!("flashing.driver.checking")
                            } else {
                                t!("flashing.driver.check")
                            })
                            .disabled(checking)
                            .on_click(|_, window, cx| {
                                window
                                    .dispatch_action(Box::new(crate::app::CheckFlashingDriver), cx)
                            })
                    }),
                )
                .description(driver.message())
                .keywords(keywords(t!("flashing.driver.title"))),
            ]),
        );
    }
    if cfg!(windows) {
        let store = panel.store.clone();
        let driver = panel.rk_flashing_driver_check.read(cx);
        let checking = driver.is_checking();
        groups.push(
            SettingGroup::new().title(t!("rk_flashing.title")).items([
                SettingItem::new(
                    t!("rk_flashing.settings.enabled"),
                    SettingField::render(move |options, _, cx| {
                        let enabled = store.read(cx).settings().rk_flashing_enabled;
                        let writer = store.clone();
                        Switch::new("rk-flashing-enabled")
                            .with_size(options.size())
                            .accessibility_label(t!("rk_flashing.settings.enabled"))
                            .checked(enabled)
                            .on_change(move |enabled, _, cx| {
                                writer.update(cx, |store, cx| {
                                    store.update(
                                        |settings| settings.rk_flashing_enabled = *enabled,
                                        cx,
                                    )
                                });
                            })
                    }),
                )
                .description(t!("rk_flashing.settings.description"))
                .keywords(keywords(t!("rk_flashing.title"))),
                SettingItem::new(
                    t!("rk_flashing.driver.title"),
                    SettingField::render(move |options, _, _| {
                        Button::new("rk-flashing-driver-check")
                            .outline()
                            .with_size(options.size())
                            .label(if checking {
                                t!("rk_flashing.driver.checking")
                            } else {
                                t!("rk_flashing.driver.check")
                            })
                            .disabled(checking)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(crate::app::CheckRkFlashingDriver),
                                    cx,
                                )
                            })
                    }),
                )
                .description(driver.message())
                .keywords(keywords(t!("rk_flashing.driver.title"))),
            ]),
        );
    }
    groups
}

fn app_lock_group(store: &Entity<SettingsStore>, cx: &App) -> SettingGroup {
    use crate::app::{ChangeAppLockPassword, DisableAppLock, EnableAppLock, LockApp};
    let lock = crate::app_lock::AppLock::global(cx);
    let enabled = lock.as_ref().is_some_and(|lock| lock.read(cx).is_enabled());
    let available = lock.is_some();
    let busy = lock.as_ref().is_some_and(|lock| lock.read(cx).is_busy());
    let mut items = vec![
        SettingItem::render(move |_, _, cx| {
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_3()
                .justify_between()
                .child(
                    v_flex()
                        .gap_1()
                        .min_w_0()
                        .child(div().text_sm().child(if enabled {
                            t!("app_lock.enabled")
                        } else {
                            t!("app_lock.disabled")
                        }))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("app_lock.description")),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .when(enabled, |row| {
                            row.child(
                                Button::new("app-lock-now")
                                    .label(t!("app_lock.lock_now"))
                                    .disabled(busy)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(LockApp), cx)
                                    }),
                            )
                            .child(
                                Button::new("app-lock-change")
                                    .label(t!("app_lock.change"))
                                    .disabled(busy)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(ChangeAppLockPassword), cx)
                                    }),
                            )
                            .child(
                                Button::new("app-lock-disable")
                                    .label(t!("app_lock.disable"))
                                    .disabled(busy)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(DisableAppLock), cx)
                                    }),
                            )
                        })
                        .when(!enabled, |row| {
                            row.child(
                                Button::new("app-lock-enable")
                                    .label(t!("app_lock.enable"))
                                    .disabled(!available || busy)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(EnableAppLock), cx)
                                    }),
                            )
                        }),
                )
        })
        .keywords(keywords(t!("app_lock.keywords"))),
    ];
    if enabled {
        let (reader, writer) = (store.clone(), store.clone());
        items.push(
            SettingItem::new(
                t!("app_lock.idle_title"),
                SettingField::number_input(
                    NumberFieldOptions {
                        min: 0.,
                        max: u32::MAX as f64,
                        step: 1.,
                    },
                    move |cx| reader.read(cx).settings().app_lock_idle_minutes as f64,
                    move |minutes: f64, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(
                                |settings| settings.app_lock_idle_minutes = minutes.round() as u32,
                                cx,
                            )
                        })
                    },
                )
                .default_value(0.),
            )
            .description(t!("app_lock.idle_description"))
            .disabled(busy)
            .keywords(keywords(t!("app_lock.keywords"))),
        );
        let (reader, writer) = (store.clone(), store.clone());
        items.push(
            SettingItem::new(
                t!("app_lock.allow_cli"),
                SettingField::switch(
                    move |cx| reader.read(cx).settings().app_lock_allow_cli,
                    move |allowed, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(|settings| settings.app_lock_allow_cli = allowed, cx)
                        })
                    },
                )
                .default_value(false),
            )
            .description(t!("app_lock.allow_cli_description"))
            .disabled(busy)
            .keywords(keywords(t!("app_lock.keywords"))),
        );
    }
    SettingGroup::new().title(t!("app_lock.title")).items(items)
}

/// 外部 CLI: whether the `shelllf-cli` command may use the saved hosts, the
/// command itself, and the skill that teaches agents to use it.
fn external_cli_groups(panel: &SettingsPanel, cx: &App) -> Vec<SettingGroup> {
    let (reader, writer) = (panel.store.clone(), panel.store.clone());
    let integration = panel.integration.read(cx);
    let installable = integration.paths().is_some();
    let status = integration.status().cloned();
    let paths = integration.paths().cloned();
    let (bin_link, skill_files) = match &paths {
        Some(paths) => (
            Some(paths.bin_link.display().to_string()),
            Some(AgentKind::ALL.map(|agent| paths.skill_file(agent).display().to_string())),
        ),
        None => (None, None),
    };
    vec![
        SettingGroup::new()
            .title(t!("settings.cli.access"))
            .items([SettingItem::new(
                t!("settings.cli.enabled"),
                SettingField::switch(
                    move |cx| reader.read(cx).settings().external_cli.enabled,
                    move |enabled, cx| {
                        writer.update(cx, |store, cx| {
                            store.update(|settings| settings.external_cli.enabled = enabled, cx)
                        });
                    },
                )
                .default_value(false),
            )
            .description(t!("settings.cli.enabled_description"))]),
        SettingGroup::new()
            .title(t!("settings.cli.binary"))
            .description(if crate::app::portable_root().is_some() {
                t!("settings.cli.binary_description_portable")
            } else if cfg!(windows) {
                t!("settings.cli.binary_description_windows")
            } else {
                t!("settings.cli.binary_description")
            })
            .items([binary_item(bin_link, status.clone())]),
        SettingGroup::new()
            .title("Agent Skills")
            .description(t!("settings.cli.skills_description"))
            .items([
                skill_actions_item(installable),
                skills_item(skill_files, status),
            ]),
    ]
}

/// 关于: the version only.
fn about_groups(_: &SettingsPanel, _: &App) -> Vec<SettingGroup> {
    vec![
        SettingGroup::new()
            .title(crate::app::APP_NAME)
            .items([SettingItem::render(|_, _, cx| {
                let version = SharedString::from(format!("v{}", build_info::DISPLAY_VERSION));
                let build = SharedString::from(build_description());
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_3()
                    .child(Label::new(t!("settings.about.version")).text_sm())
                    .child(
                        div()
                            .id("about-version")
                            .test_support()
                            .aria_label(version.clone())
                            .text_sm()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .tooltip(move |window, cx| {
                                Tooltip::new(build.clone()).build(window, cx)
                            })
                            .child(version),
                    )
            })
            .keywords(keywords(t!("settings.about.version_keywords")))]),
    ]
}

/// The version's tooltip: which build this is, and for which system.
fn build_description() -> String {
    let build = match (build_info::COMMIT, build_info::BUILD_DATE) {
        (Some(commit), Some(date)) => format!("{} · {date}", commit.get(..7).unwrap_or(commit)),
        (Some(commit), None) => commit.get(..7).unwrap_or(commit).to_string(),
        _ => t!("settings.about.local_build").to_string(),
    };
    let mut platform = platform::platform_label(crate::app::portable_root().is_some()).to_string();
    if crate::app::software_rendering() {
        platform = format!("{platform} · {}", t!("settings.about.software_rendering"));
    }
    t!("settings.about.build", build = build, platform = platform).to_string()
}

/// Where the `shelllf-cli` command stands, with the one thing to do about it.
fn binary_item(bin_link: Option<String>, status: Option<IntegrationStatus>) -> SettingItem {
    SettingItem::render(move |_, _, cx| {
        let binary = status.as_ref().map(|status| &status.binary);
        let (line, action) = match (&bin_link, binary) {
            (None, _) => (
                RowStatus::Plain(t!("settings.cli.binary_unsupported").into()),
                None,
            ),
            (Some(_), None) => (RowStatus::Plain(t!("settings.cli.checking").into()), None),
            (Some(path), Some(BinaryStatus::Installed)) => (
                RowStatus::Installed(path.clone()),
                Some((t!("settings.cli.remove"), false)),
            ),
            (Some(path), Some(BinaryStatus::Missing)) => (
                RowStatus::Plain(t!("settings.cli.missing", path = path).into()),
                Some((t!("settings.cli.install"), true)),
            ),
            (Some(path), Some(BinaryStatus::Stale { target })) => (
                RowStatus::Warning(
                    t!(
                        "settings.cli.binary_stale",
                        path = path,
                        target = target.display()
                    )
                    .into(),
                ),
                Some((t!("settings.cli.reinstall"), true)),
            ),
            (Some(path), Some(BinaryStatus::Occupied { target })) => (
                RowStatus::Warning(match target {
                    Some(target) => t!(
                        "settings.cli.binary_occupied_by",
                        path = path,
                        target = target.display()
                    )
                    .into(),
                    None => t!("settings.cli.binary_occupied", path = path).into(),
                }),
                None,
            ),
            (Some(path), Some(BinaryStatus::Outdated)) => (
                RowStatus::Warning(t!("settings.cli.outdated", path = path).into()),
                Some((t!("settings.cli.update"), true)),
            ),
            (Some(path), Some(BinaryStatus::NotOnPath)) => (
                RowStatus::Warning(t!("settings.cli.binary_not_on_path", path = path).into()),
                Some((t!("settings.cli.install"), true)),
            ),
            (Some(_), Some(BinaryStatus::Unavailable)) => (
                RowStatus::Warning(t!("settings.cli.binary_unavailable").into()),
                None,
            ),
        };
        h_flex()
            .w_full()
            .justify_between()
            .items_center()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .min_w_0()
                    .child(div().text_sm().child(t!("settings.cli.status")))
                    .child(line.render("cli-binary-status", cx)),
            )
            .children(action.map(|(label, install)| {
                row_button("cli-binary", label, install).on_click(move |_, window, cx| {
                    if install {
                        window.dispatch_action(Box::new(InstallCliCommand), cx);
                    } else {
                        window.dispatch_action(Box::new(RemoveCliCommand), cx);
                    }
                })
            }))
    })
    .keywords(keywords(t!("settings.cli.binary_keywords")))
}

/// 检查状态 and 复制 skills, above the agents.
fn skill_actions_item(installable: bool) -> SettingItem {
    SettingItem::render(move |_, _, _| {
        h_flex()
            .gap_2()
            .child(
                Button::new("check-cli-integration")
                    .outline()
                    .small()
                    .icon(Icon::new(CatalogIcon::RefreshCw))
                    .label(t!("settings.cli.check"))
                    .disabled(!installable)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(RefreshCliIntegration), cx)
                    }),
            )
            .child(
                Button::new("copy-agent-skill")
                    .outline()
                    .small()
                    .icon(Icon::new(IconName::Copy))
                    .label(t!("settings.cli.copy_skills"))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(CopyAgentSkill), cx)),
            )
    })
    .keywords(keywords(t!("settings.cli.skills_keywords")))
}

/// One row per agent, each with where its skill goes and whether it is
/// there.
fn skills_item(
    files: Option<[String; AgentKind::ALL.len()]>,
    status: Option<IntegrationStatus>,
) -> SettingItem {
    SettingItem::render(move |_, _, cx| {
        v_flex()
            .w_full()
            .gap_3()
            .children(AgentKind::ALL.iter().enumerate().map(|(ix, agent)| {
                let file = files.as_ref().map(|files| files[ix].clone());
                let skill = status.as_ref().map(|status| status.skill(*agent));
                v_flex()
                    .gap_3()
                    .when(ix > 0, |row| row.child(Separator::horizontal()))
                    .child(skill_row(*agent, file, skill, cx))
            }))
    })
    .keywords(["skill", "Agent", "Codex", "Claude", "OpenCode", "WorkBuddy"])
}

fn skill_row(
    agent: AgentKind,
    file: Option<String>,
    status: Option<SkillStatus>,
    cx: &App,
) -> impl IntoElement {
    let (line, action) = match (&file, status) {
        (None, _) => (
            RowStatus::Plain(t!("settings.cli.skill_unsupported").into()),
            None,
        ),
        (Some(_), None) => (RowStatus::Plain(t!("settings.cli.checking").into()), None),
        (Some(file), Some(SkillStatus::Installed)) => (
            RowStatus::Installed(file.clone()),
            Some((t!("settings.cli.remove"), false)),
        ),
        (Some(file), Some(SkillStatus::Missing)) => (
            RowStatus::Plain(t!("settings.cli.missing", path = file).into()),
            Some((t!("settings.cli.install"), true)),
        ),
        (Some(file), Some(SkillStatus::Outdated)) => (
            RowStatus::Warning(t!("settings.cli.outdated", path = file).into()),
            Some((t!("settings.cli.update"), true)),
        ),
    };
    h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .gap_3()
        .child(
            v_flex()
                .gap_1()
                .min_w_0()
                .child(div().text_sm().child(agent.label()))
                .children(agent.description().map(|description| {
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(description)
                }))
                .child(line.render(
                    SharedString::from(format!("skill-status-{}", agent.key())),
                    cx,
                )),
        )
        .children(action.map(|(label, install)| {
            row_button(
                SharedString::from(format!("skill-{}", agent.key())),
                label,
                install,
            )
            .on_click(move |_, window, cx| {
                if install {
                    window.dispatch_action(Box::new(InstallAgentSkill(agent)), cx);
                } else {
                    window.dispatch_action(Box::new(RemoveAgentSkill(agent)), cx);
                }
            })
        }))
}

/// Installing is the step the row asks for, so it is the primary button;
/// removing is not.
fn row_button(id: impl Into<ElementId>, label: SharedString, install: bool) -> Button {
    let button = Button::new(id).small().label(label);
    if install {
        button.primary()
    } else {
        button.outline()
    }
}

/// The line under a row's name that says where things stand.
enum RowStatus {
    /// ✓ 已安装于 the path, in the success colour.
    Installed(String),
    Plain(String),
    Warning(String),
}

impl RowStatus {
    /// With `id` and what it says as its label, for tests.
    fn render(self, id: impl Into<ElementId>, cx: &App) -> AnyElement {
        let line = div().id(id).test_support().text_sm();
        match self {
            RowStatus::Installed(path) => line
                .aria_label(t!("settings.cli.installed_at_path", path = path))
                .text_color(cx.theme().success)
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(IconName::Check).small())
                        .child(t!("settings.cli.installed_at"))
                        .child(
                            div()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(path),
                        ),
                ),
            RowStatus::Plain(text) => line
                .aria_label(text.clone())
                .text_color(cx.theme().muted_foreground)
                .child(text),
            RowStatus::Warning(text) => line
                .aria_label(text.clone())
                .text_color(cx.theme().warning)
                .child(text),
        }
        .into_any_element()
    }
}

/// The terminal font family: the monospace families found so far, with the
/// theme's own marked as the default. Choosing the default stores nothing,
/// so the file keeps following the platform's default.
fn font_family_field(panel: &SettingsPanel, cx: &App) -> SettingField<SharedString> {
    let default_family = cx.theme().mono_font_family.clone();
    let mut families = panel.font_families.to_vec();
    if !families.contains(&default_family) {
        families.insert(0, default_family.clone());
    }
    let options = families
        .into_iter()
        .map(|family| {
            let label = if family == default_family {
                t!("settings.default_option", value = family)
            } else {
                family.clone()
            };
            (family, label)
        })
        .collect();

    let (reader, writer) = (panel.store.clone(), panel.store.clone());
    let unset = default_family.clone();
    SettingField::scrollable_dropdown(
        options,
        move |cx| {
            // A family no longer installed shows as what the terminal uses.
            reader
                .read(cx)
                .settings()
                .terminal_font
                .family
                .filter(|family| is_font_installed(family, cx))
                .map(SharedString::from)
                .unwrap_or_else(|| cx.theme().mono_font_family.clone())
        },
        move |family: SharedString, cx| {
            let family = (family != unset).then(|| family.to_string());
            writer.update(cx, |store, cx| {
                store.update(|settings| settings.terminal_font.family = family, cx)
            });
        },
    )
    .default_value(default_family)
}

fn interface_font_family_field(panel: &SettingsPanel) -> SettingField<SharedString> {
    let default_family = SharedString::from(DEFAULT_INTERFACE_FONT_FAMILY);
    let mut families = vec![default_family.clone()];
    families.extend(
        panel
            .interface_font_families
            .iter()
            .filter(|family| *family != &default_family)
            .cloned(),
    );
    let options = families
        .into_iter()
        .map(|family| {
            let label = if family == default_family {
                t!("settings.appearance.font_family_default")
            } else {
                family.clone()
            };
            (family, label)
        })
        .collect();
    let (reader, writer) = (panel.store.clone(), panel.store.clone());
    let unset = default_family.clone();
    let reader_default = default_family.clone();
    SettingField::scrollable_dropdown(
        options,
        move |cx| {
            reader
                .read(cx)
                .settings()
                .interface
                .font_family
                .clone()
                .filter(|family| is_font_installed(family, cx))
                .unwrap_or_else(|| reader_default.clone())
        },
        move |family: SharedString, cx| {
            let family = (family != unset).then_some(family);
            writer.update(cx, |store, cx| {
                store.update(|settings| settings.interface.font_family = family, cx)
            });
        },
    )
    .default_value(default_family)
}

/// A font size, a dropdown of the whole pixels in `range`. Not a number
/// input: that clamps to its minimum as each digit is typed, so 「14」 would
/// turn into 10 at its 「1」.
fn font_size_field(
    store: &Entity<SettingsStore>,
    range: std::ops::RangeInclusive<f32>,
    read: fn(&AppSettings) -> f32,
    write: fn(&mut AppSettings, f32),
) -> SettingField<SharedString> {
    let default = read(&AppSettings::default());
    let (start, end) = (*range.start() as u32, *range.end() as u32);
    let options = (start..=end)
        .map(|size| {
            let key = SharedString::from(size.to_string());
            let label = if size as f32 == default {
                t!("settings.default_option", value = size)
            } else {
                key.clone()
            };
            (key, label)
        })
        .collect();
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::scrollable_dropdown(
        options,
        move |cx| read(&reader.read(cx).settings()).to_string().into(),
        move |size: SharedString, cx| {
            if let Ok(size) = size.parse::<f32>() {
                writer.update(cx, |store, cx| {
                    store.update(|settings| write(settings, size), cx)
                });
            }
        },
    )
    .default_value(default.to_string())
}

fn count_options(
    range: std::ops::RangeInclusive<usize>,
    default: usize,
) -> Vec<(SharedString, SharedString)> {
    range
        .map(|count| {
            let key = SharedString::from(count.to_string());
            let label = if count == default {
                t!("settings.default_option", value = count)
            } else {
                key.clone()
            };
            (key, label)
        })
        .collect()
}

fn flashing_recent_limit_field(store: &Entity<SettingsStore>) -> SettingField<SharedString> {
    let default = AppSettings::DEFAULT_FLASHING_RECENT_LIMIT;
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::scrollable_dropdown(
        count_options(0..=AppSettings::MAX_FLASHING_RECENT_LIMIT, default),
        move |cx| {
            reader
                .read(cx)
                .settings()
                .flashing_recent_limit()
                .to_string()
                .into()
        },
        move |count: SharedString, cx| {
            if let Ok(count) = count.parse::<usize>() {
                writer.update(cx, |store, cx| {
                    store.update(|settings| settings.flashing_recent_limit = Some(count), cx)
                });
            }
        },
    )
    .default_value(default.to_string())
}

fn parallel_transfers_field(store: &Entity<SettingsStore>) -> SettingField<SharedString> {
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::dropdown(
        count_options(PARALLEL_TRANSFERS_RANGE, DEFAULT_PARALLEL_TRANSFERS),
        move |cx| {
            reader
                .read(cx)
                .settings()
                .transfers
                .parallel
                .to_string()
                .into()
        },
        move |count: SharedString, cx| {
            if let Ok(count) = count.parse::<usize>() {
                writer.update(cx, |store, cx| {
                    store.update(|settings| settings.transfers.parallel = count, cx)
                });
            }
        },
    )
    .default_value(DEFAULT_PARALLEL_TRANSFERS.to_string())
}

/// A number input over one number of the settings. The store rounds what
/// is typed or stepped, and the input shows the rounded value back.
fn number_field(
    store: &Entity<SettingsStore>,
    options: NumberFieldOptions,
    read: fn(&AppSettings) -> f32,
    write: fn(&mut AppSettings, f32),
) -> SettingField<f64> {
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::number_input(
        options,
        // Through the decimal text, so 1.54 reads as 1.54 and not as the
        // double nearest to the float nearest to it.
        move |cx| {
            read(&reader.read(cx).settings())
                .to_string()
                .parse()
                .unwrap_or_default()
        },
        move |value, cx| {
            writer.update(cx, |store, cx| {
                store.update(|settings| write(settings, value as f32), cx)
            });
        },
    )
}

/// A row's search words, from a translation that lists them separated by
/// commas: they are in the interface language like everything the search
/// matches.
pub(super) fn keywords(words: SharedString) -> Vec<SharedString> {
    words
        .split(',')
        .map(|word| SharedString::from(word.trim().to_string()))
        .collect()
}

/// A dropdown over one `Choice` of the settings. Its reset goes back to the
/// default, which is what the page's 「重置全部」 uses.
fn choice_field<T: Choice>(
    store: &Entity<SettingsStore>,
    read: fn(&AppSettings) -> T,
    write: fn(&mut AppSettings, T),
) -> SettingField<SharedString> {
    let options = T::ALL
        .iter()
        .map(|choice| (choice.key().into(), choice.label()))
        .collect();
    let (reader, writer) = (store.clone(), store.clone());
    SettingField::dropdown(
        options,
        move |cx| read(&reader.read(cx).settings()).key().into(),
        move |key: SharedString, cx| {
            if let Some(choice) = T::from_key(&key) {
                writer.update(cx, |store, cx| {
                    store.update(|settings| write(settings, choice), cx)
                });
            }
        },
    )
    .default_value(read(&AppSettings::default()).key())
}

/// The settings tab's commands, shared by its context menu and the tab bar's
/// 「…」 menu: only the close family.
fn tab_menu(
    menu: PopupMenu,
    group: Option<WeakEntity<TabGroup>>,
    panel: EntityId,
    cx: &App,
) -> PopupMenu {
    close_tab_items(menu, CenterTab::Settings, group, panel, cx)
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;

    use super::CATEGORIES;
    use crate::app::AppAssets;

    #[test]
    fn every_category_has_its_icon_in_the_bundle() {
        for category in &CATEGORIES {
            let path = category.icon.path();
            let bytes = AppAssets.load(&path).unwrap();
            assert!(
                bytes.is_some_and(|bytes| bytes.starts_with(b"<svg")),
                "{}: {path}",
                category.title
            );
        }
    }
}
