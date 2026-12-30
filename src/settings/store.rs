use std::{
    fs, io,
    path::{Path, PathBuf},
};

use gpui_kit::component::ThemeMode;
use gpui_kit::*;

use super::AppSettings;
use crate::i18n::t;

#[derive(Clone, Debug)]
pub enum SettingsStoreEvent {
    /// A change stayed in memory but could not be written.
    PersistFailed(SharedString),
}

/// Why the settings file is not in use. Told once the window is open, by
/// when the settings have chosen the interface language to tell it in.
#[derive(Clone, Debug)]
pub enum SettingsProblem {
    /// The file cannot be read: this run has the defaults.
    Unreadable(String),
    /// There is no data directory to keep the file in: changes last only
    /// this run.
    Unsaved(String),
}

impl SettingsProblem {
    pub fn message(&self) -> SharedString {
        match self {
            Self::Unreadable(error) => t!("settings.store.unreadable", error = error),
            Self::Unsaved(error) => t!("settings.store.unsaved", error = error),
        }
    }
}

/// The settings, shared by the settings page and the workspace that applies
/// them. Like `HostStore`, memory is the source of truth and every change
/// is written through to disk at once; a failed write keeps the change and
/// says so.
pub struct SettingsStore {
    pub(crate) key_write_access: crate::flashing::KeyWriteAccess,
    settings: AppSettings,
    /// `None` keeps everything in memory.
    path: Option<PathBuf>,
}

impl EventEmitter<SettingsStoreEvent> for SettingsStore {}

impl SettingsStore {
    /// Settings that are never written anywhere: for UI tests, and for a
    /// machine without a data directory.
    pub fn in_memory() -> Self {
        Self {
            key_write_access: Default::default(),
            settings: AppSettings::default(),
            path: None,
        }
    }

    /// Read the settings saved at `path`. A missing file means the defaults.
    /// An unreadable one also gives the defaults, together with the problem
    /// to tell; the file stays as it is until the next change replaces it.
    pub fn load(path: PathBuf) -> (Self, Option<SettingsProblem>) {
        let loaded = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AppSettings::default()),
            Err(error) => Err(error.to_string()),
        };
        let (settings, problem) = match loaded {
            Ok(settings) => (
                shortened(
                    AppSettings::normalized(settings),
                    Some(&backgrounds_dir(&path)),
                ),
                None,
            ),
            Err(error) => {
                tracing::warn!(%error, "Cannot read application settings; using defaults");
                (
                    AppSettings::default(),
                    Some(SettingsProblem::Unreadable(error)),
                )
            }
        };
        let key_write_access = crate::flashing::KeyWriteAccess::default();
        key_write_access.set_enabled(settings.flashing_key_writing_enabled);
        (
            Self {
                key_write_access,
                settings,
                path: Some(path),
            },
            problem,
        )
    }

    pub fn settings(&self) -> AppSettings {
        let mut settings = self.settings.clone();
        if let Some(dir) = self.backgrounds_dir() {
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                let background = settings.terminal_background.for_mode_mut(mode);
                background.image = background.image.take().map(|image| dir.join(image));
            }
        }
        settings
    }

    pub(crate) fn serial_assistant(&self) -> &crate::serial::SerialAssistantPreferences {
        &self.settings.serial_assistant
    }

    pub(crate) fn update_serial_assistant(
        &mut self,
        change: impl FnOnce(&mut crate::serial::SerialAssistantPreferences),
        cx: &mut Context<Self>,
    ) {
        let before = self.settings.serial_assistant.clone();
        change(&mut self.settings.serial_assistant);
        if self.settings.serial_assistant != before {
            Self::report_write(self.write(), cx);
        }
    }

    pub fn backgrounds_dir(&self) -> Option<PathBuf> {
        self.path.as_deref().map(backgrounds_dir)
    }

    /// Change the settings, write them and tell observers.
    pub fn update(&mut self, change: impl FnOnce(&mut AppSettings), cx: &mut Context<Self>) {
        let Some(written) = self.update_unnotified(change) else {
            return;
        };
        cx.notify();
        Self::report_write(written, cx);
    }

    fn report_write(result: io::Result<()>, cx: &mut Context<Self>) {
        if let Err(error) = result {
            tracing::error!(%error, "Cannot persist application settings");
            cx.emit(SettingsStoreEvent::PersistFailed(t!(
                "settings.store.save_failed",
                error = error
            )));
        }
    }

    /// The in-memory half of `update`: `None` when the change changed
    /// nothing, otherwise how writing it went. Memory keeps the change
    /// either way.
    pub fn update_unnotified(
        &mut self,
        change: impl FnOnce(&mut AppSettings),
    ) -> Option<io::Result<()>> {
        let before = self.settings.clone();
        change(&mut self.settings);
        self.settings = shortened(
            self.settings.clone().normalized(),
            self.backgrounds_dir().as_deref(),
        );
        if self.settings == before {
            return None;
        }
        if self.settings.flashing_key_writing_enabled != before.flashing_key_writing_enabled {
            self.key_write_access
                .set_enabled(self.settings.flashing_key_writing_enabled);
        }
        Some(self.write())
    }

    fn write(&self) -> io::Result<()> {
        match &self.path {
            Some(path) => write(path, &self.settings),
            None => Ok(()),
        }
    }
}

fn backgrounds_dir(path: &Path) -> PathBuf {
    path.parent().unwrap_or(Path::new("")).join("backgrounds")
}

fn shortened(mut settings: AppSettings, dir: Option<&Path>) -> AppSettings {
    let Some(dir) = dir else { return settings };
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        let background = settings.terminal_background.for_mode_mut(mode);
        if let Some(name) = background
            .image
            .as_deref()
            .and_then(|image| image.strip_prefix(dir).ok())
            .filter(|name| !name.as_os_str().is_empty())
        {
            background.image = Some(name.to_path_buf());
        }
    }
    settings
}

/// Replace the file in one step, so a crash mid-write cannot leave half a
/// file behind.
fn write(path: &Path, settings: &AppSettings) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, json)?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: it brings in `gpui_kit::*`, whose `test` shadows `#[test]`.
    use std::{fs, path::PathBuf};

    use super::{SettingsProblem, SettingsStore};
    use crate::settings::{AppSettings, Appearance, InterfaceLanguage};

    #[test]
    fn old_phoenix_settings_keys_are_ignored_on_load() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        fs::write(
            &path,
            serde_json::json!({
                "flashing_tool_directory": directory.path(),
                "flashing_phoenix_console": true,
                "flashing_native_engine": false,
                "flashing_enabled": true
            })
            .to_string(),
        )
        .unwrap();
        let (store, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert!(store.settings().flashing_enabled);
    }

    #[test]
    fn rk_flashing_preferences_are_independent_and_persist_across_reloads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let tools = directory.path().join("RKTools");
        let firmware = directory.path().join("update.img");
        let (mut store, _) = super::SettingsStore::load(path.clone());
        assert!(!store.settings().rk_flashing_enabled);
        store
            .update_unnotified(|settings| {
                settings.rk_flashing_enabled = true;
                settings.rk_flashing_tool_directory = Some(tools.clone());
                settings.rk_flashing_firmware_path = Some(firmware.clone());
                settings.rk_flashing_partition_mode = true;
                settings.rk_flashing_selected_partitions = vec!["boot".into(), "rootfs".into()];
            })
            .unwrap()
            .unwrap();
        let (store, problem) = super::SettingsStore::load(path);
        assert!(problem.is_none());
        assert!(store.settings().rk_flashing_enabled);
        assert_eq!(store.settings().rk_flashing_tool_directory, Some(tools));
        assert_eq!(store.settings().rk_flashing_firmware_path, Some(firmware));
        assert!(store.settings().rk_flashing_partition_mode);
        assert_eq!(
            store.settings().rk_flashing_selected_partitions,
            ["boot", "rootfs"]
        );
        assert!(!store.settings().flashing_enabled);
        assert!(store.settings().flashing_firmware_path.is_none());
    }

    #[test]
    fn flashing_is_opt_in_and_survives_reloading() {
        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!defaults.flashing_enabled);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| {
                settings.flashing_enabled = true;
            })
            .unwrap()
            .unwrap();
        let (mut reloaded, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        assert!(reloaded.settings().flashing_enabled);
        reloaded
            .update_unnotified(|settings| settings.flashing_enabled = false)
            .unwrap()
            .unwrap();
        let (reloaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert!(!reloaded.settings().flashing_enabled);
    }

    #[test]
    fn flashing_erase_modes_survive_reloading_and_old_settings_keep_data() {
        use crate::flashing::EraseMode;

        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.flashing_erase_mode, EraseMode::KeepData);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        for mode in [
            EraseMode::EraseLogical,
            EraseMode::EraseAll,
            EraseMode::KeepData,
        ] {
            let (mut store, problem) = SettingsStore::load(path.clone());
            assert!(problem.is_none());
            store
                .update_unnotified(|settings| settings.flashing_erase_mode = mode)
                .unwrap()
                .unwrap();
            let (reloaded, problem) = SettingsStore::load(path.clone());
            assert!(problem.is_none());
            assert_eq!(reloaded.settings().flashing_erase_mode, mode);
        }
    }

    #[test]
    fn flashing_recent_limit_survives_reload_and_trims_oldest_entries_immediately() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");
        let images: Vec<_> = (0..12)
            .map(|index| folder.path().join(format!("{index}.img")))
            .collect();
        let legacy = serde_json::json!({ "flashing_recent_firmwares": images });
        fs::write(&path, legacy.to_string()).unwrap();
        let (mut store, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        assert_eq!(store.settings().flashing_recent_limit(), 8);
        assert_eq!(store.settings().flashing_recent_firmwares, images[..8]);

        store
            .update_unnotified(|settings| {
                settings.flashing_recent_limit = Some(11);
                settings.flashing_recent_firmwares = images.clone();
            })
            .unwrap()
            .unwrap();
        let (mut store, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert_eq!(store.settings().flashing_recent_limit(), 11);
        assert_eq!(store.settings().flashing_recent_firmwares, images[..11]);
        store
            .update_unnotified(|settings| settings.flashing_recent_limit = Some(3))
            .unwrap()
            .unwrap();
        assert_eq!(store.settings().flashing_recent_firmwares, images[..3]);
        store
            .update_unnotified(|settings| settings.flashing_recent_limit = Some(999))
            .unwrap()
            .unwrap();
        assert_eq!(store.settings().flashing_recent_limit(), 50);
        assert_eq!(store.settings().flashing_recent_firmwares, images[..3]);
    }

    #[test]
    fn flashing_firmware_path_survives_reloading_without_requiring_the_file_to_be_online() {
        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(defaults.flashing_firmware_path.is_none());
        let folder = tempfile::tempdir().unwrap();
        let settings_path = folder.path().join("settings.json");
        let mut images = vec![folder.path().join("offline.img")];
        if cfg!(windows) {
            images.push(PathBuf::from(r"\\192.0.2.10\firmware\开发板.IMG"));
        }
        for image in images {
            let (mut store, problem) = SettingsStore::load(settings_path.clone());
            assert!(problem.is_none());
            store
                .update_unnotified(|settings| settings.flashing_firmware_path = Some(image.clone()))
                .unwrap()
                .unwrap();
            let (restored, problem) = SettingsStore::load(settings_path.clone());
            assert!(problem.is_none());
            assert_eq!(restored.settings().flashing_firmware_path, Some(image));
        }
        for invalid in [
            PathBuf::from("relative.img"),
            folder.path().join("wrong.zip"),
        ] {
            let settings = AppSettings {
                flashing_firmware_path: Some(invalid),
                ..AppSettings::default()
            };
            assert!(settings.normalized().flashing_firmware_path.is_none());
        }
    }

    #[test]
    fn background_images_and_host_details_survive_relocation_and_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        let backgrounds = store.backgrounds_dir().unwrap();
        let external = directory.path().join("external.png");
        store
            .update_unnotified(|settings| {
                settings.host_details = true;
                settings.terminal_background.dark.image = Some(backgrounds.join("dark.png"));
                settings.terminal_background.dark.enabled = true;
                settings.terminal_background.dark.opacity = 0.6;
                settings.terminal_background.light.image = Some(external.clone());
            })
            .unwrap()
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["terminal_background"]["dark"]["image"], "dark.png");
        let moved = tempfile::tempdir().unwrap();
        let moved_path = moved.path().join("settings.json");
        std::fs::copy(path, &moved_path).unwrap();
        let (mut reloaded, _) = SettingsStore::load(moved_path);
        let settings = reloaded.settings();
        assert!(settings.host_details);
        assert_eq!(
            settings.terminal_background.dark.image,
            Some(moved.path().join("backgrounds/dark.png"))
        );
        assert_eq!(settings.terminal_background.dark.opacity, 0.6);
        assert_eq!(settings.terminal_background.light.image, Some(external));
        assert!(
            reloaded
                .update_unnotified(|current| *current = settings.clone())
                .is_none()
        );
    }

    #[test]
    fn remote_server_accounts_persist_without_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let server = crate::remote::Server::new(
            "Customer".into(),
            "https://example.test:8180".into(),
            "operator".into(),
        );
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| settings.remote_servers.push(server.clone()))
            .unwrap()
            .unwrap();
        let (reloaded, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        assert_eq!(reloaded.settings().remote_servers, vec![server]);
        let json = fs::read_to_string(path).unwrap();
        let data: serde_json::Value = serde_json::from_str(&json).unwrap();
        let remote = &data["remote_servers"][0];
        assert!(remote.get("password").is_none() && remote.get("token").is_none());
        assert_eq!(remote["auto_login"], serde_json::json!(true));
        let legacy: crate::remote::Server = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-4000-8000-000000000001",
            "name": "Legacy",
            "url": "https://example.test:8180",
            "username": "operator"
        }))
        .unwrap();
        assert!(legacy.auto_login);
    }

    #[test]
    fn sidebar_download_directory_is_optional_persistent_and_rejects_relative_paths() {
        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(defaults.sidebar_download_directory.is_none());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let target = directory.path().join("downloads");
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| {
                settings.sidebar_download_directory = Some(target.clone());
            })
            .unwrap()
            .unwrap();
        let (reloaded, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        assert_eq!(reloaded.settings().sidebar_download_directory, Some(target));
        fs::write(
            path.clone(),
            r#"{"sidebar_download_directory":"relative/folder"}"#,
        )
        .unwrap();
        let (reloaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert!(reloaded.settings().sidebar_download_directory.is_none());
    }

    #[test]
    fn wide_terminal_defaults_and_saved_preferences() {
        use crate::terminal::{WideColumns, WideScope, WideTerminalSettings};

        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.wide_terminal, WideTerminalSettings::default());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        let mut wide = WideTerminalSettings {
            enabled: true,
            scope: WideScope::Serial,
            columns: WideColumns::Custom,
            custom_columns: 180,
            auto_fit: true,
        };
        for (written, kept) in [(180, 180), (0, 80), (9999, 512)] {
            wide.custom_columns = written;
            store
                .update_unnotified(|settings| settings.wide_terminal = wide)
                .unwrap()
                .unwrap();
            let (reloaded, error) = SettingsStore::load(path.clone());
            assert!(error.is_none());
            wide.custom_columns = kept;
            assert_eq!(reloaded.settings().wide_terminal, wide);
        }
    }

    #[test]
    fn device_log_font_defaults_are_bounded_and_survive_reloading() {
        let defaults: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(defaults.device_logs.font_size, 14);
        for (written, kept) in [(0, 12), (18, 18), (255, 24)] {
            let settings: AppSettings =
                serde_json::from_str(&format!(r#"{{"device_logs":{{"font_size":{written}}}}}"#))
                    .unwrap();
            assert_eq!(settings.normalized().device_logs.font_size, kept);
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| settings.device_logs.font_size = 20)
            .unwrap()
            .unwrap();
        let (reloaded, error) = SettingsStore::load(path.clone());
        assert!(error.is_none());
        assert_eq!(reloaded.settings().device_logs.font_size, 20);
        assert!(!fs::read_to_string(path).unwrap().contains("log_split"));
    }

    #[test]
    fn a_first_start_has_the_defaults_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let (mut store, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        assert_eq!(store.settings(), AppSettings::default());

        // Choosing what is already chosen is not a change.
        let default = AppSettings::default().appearance;
        assert!(
            store
                .update_unnotified(|settings| settings.appearance = default)
                .is_none()
        );
        assert!(!path.exists());
    }

    #[test]
    fn terminal_start_folders_survive_reload_and_reset_independently() {
        use crate::terminal::LocalTerminalKind::{Cmder, Shell};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        let shell = root.path().join("PowerShell 项目");
        let cmder = root.path().join("Cmder project");
        store
            .update_unnotified(|settings| {
                let local = &mut settings.local_terminal;
                local.start_directory = Some(root.path().to_path_buf());
                local.remember_start_folder(Shell, shell.clone());
                local.remember_start_folder(Cmder, cmder.clone());
            })
            .unwrap()
            .unwrap();
        let (reloaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        let mut local = reloaded.settings().local_terminal;
        assert_eq!(local.start_folder(Shell), Some(shell));
        local.remember_start_folder(Shell, root.path().to_path_buf());
        local.start_directory = None;
        assert_eq!(local.start_folder(Shell), None);
        assert_eq!(local.start_folder(Cmder), Some(cmder));
    }

    #[test]
    fn a_change_is_written_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        // The data directory may not exist yet.
        let path = dir.path().join("shellrs").join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        let written = store.update_unnotified(|settings| {
            settings.appearance = Appearance::Dark;
            settings.app_lock_idle_minutes = 15;
            settings.app_lock_allow_cli = true;
            settings.window.close_to_tray = true;
            settings.status_system_info = true;
            settings.sidebar_width = Some(196.);
            settings.language = InterfaceLanguage::English;
            settings.terminal_interaction.cursor_style = crate::terminal::TerminalCursorStyle::Beam;
            settings.terminal_interaction.cursor_blinking = false;
            settings.terminal_interaction.hide_ai_citations = true;
            settings.notifications.tab_output = false;
            settings.local_terminal.cmder_directory = Some(PathBuf::from("D:/Cmder installation"));
            settings.terminal_interaction.right_click = crate::terminal::RightClick::Enter;
            settings.terminal_interaction.middle_click = crate::terminal::MiddleClick::Paste;
            settings.snippet_shortcuts.set(
                "stable-snippet-id".into(),
                Some(crate::app::SnippetShortcut::new("ctrl-1".into(), true)),
            );
            settings
                .sidebar_tools
                .set(crate::app::ToolKind::Kubernetes, true);
        });
        assert!(matches!(written, Some(Ok(()))));

        let (reloaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert_eq!(reloaded.settings().appearance, Appearance::Dark);
        assert_eq!(reloaded.settings().app_lock_idle_minutes, 15);
        assert!(reloaded.settings().app_lock_allow_cli);
        assert!(reloaded.settings().window.close_to_tray);
        assert!(reloaded.settings().status_system_info);
        assert_eq!(reloaded.settings().sidebar_width, Some(196.));
        assert_eq!(reloaded.settings().language, InterfaceLanguage::English);
        assert_eq!(
            reloaded.settings().terminal_interaction.cursor_style,
            crate::terminal::TerminalCursorStyle::Beam
        );
        assert!(!reloaded.settings().terminal_interaction.cursor_blinking);
        assert!(reloaded.settings().terminal_interaction.hide_ai_citations);
        assert!(!reloaded.settings().notifications.tab_output);
        assert_eq!(
            reloaded.settings().local_terminal.cmder_directory,
            Some(PathBuf::from("D:/Cmder installation"))
        );
        assert_eq!(
            reloaded.settings().terminal_interaction.right_click,
            crate::terminal::RightClick::Enter
        );
        assert_eq!(
            reloaded.settings().terminal_interaction.middle_click,
            crate::terminal::MiddleClick::Paste
        );
        let shortcut = reloaded
            .settings()
            .snippet_shortcuts
            .get("stable-snippet-id")
            .cloned()
            .unwrap();
        assert_eq!(shortcut.keys(), "ctrl-1");
        assert!(shortcut.runs());
        assert!(
            reloaded
                .settings()
                .sidebar_tools
                .shows(crate::app::ToolKind::Kubernetes)
        );
    }

    #[test]
    fn imported_xshell_palette_and_selection_survive_a_settings_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        let theme = crate::terminal::import_xshell_schemes(include_bytes!(
            "../../tests/fixtures/xshell/3024 Day.xcs"
        ))
        .unwrap()
        .remove(0);
        let saved = store.update_unnotified(|settings| {
            settings.terminal_theme.import(vec![theme.clone()]);
            settings.terminal_theme.choose(&theme);
        });
        assert!(matches!(saved, Some(Ok(()))));
        let (loaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert_eq!(
            loaded
                .settings()
                .terminal_theme
                .theme(gpui_kit::component::ThemeMode::Light),
            &theme
        );
    }

    #[test]
    fn kubernetes_is_hidden_until_turned_on() {
        for json in [r#"{}"#, r#"{"sidebar_tools":{}}"#] {
            let settings: AppSettings = serde_json::from_str(json).unwrap();
            assert!(
                !settings
                    .sidebar_tools
                    .shows(crate::app::ToolKind::Kubernetes)
            );
        }
    }

    #[test]
    fn serial_preferences_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let (mut store, _) = SettingsStore::load(path.clone());
        store
            .update_unnotified(|settings| {
                let modes = crate::terminal::SerialDataModes {
                    receive_hex: true,
                    ..Default::default()
                };
                settings
                    .serial_preferences
                    .set("serial-host-1".into(), modes);
            })
            .unwrap()
            .unwrap();
        let (reloaded, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert_eq!(
            reloaded.settings().serial_preferences,
            store.settings().serial_preferences
        );
        assert!(
            reloaded
                .settings()
                .serial_preferences
                .get("serial-host-1")
                .receive_hex
        );
        assert_eq!(
            reloaded.settings().serial_preferences.get("serial-host-2"),
            crate::terminal::SerialDataModes::default()
        );
    }

    #[test]
    fn an_unreadable_file_falls_back_to_the_defaults_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ not json").unwrap();
        let (store, problem) = SettingsStore::load(path.clone());
        assert_eq!(store.settings(), AppSettings::default());
        assert!(matches!(problem, Some(SettingsProblem::Unreadable(_))));
        assert!(problem.unwrap().message().starts_with("无法读取设置"));
        // Left alone until the user changes something.
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn a_failed_write_keeps_the_change_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be cannot be replaced by it.
        let path = dir.path().join("settings.json");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), "").unwrap();
        let mut store = SettingsStore {
            key_write_access: Default::default(),
            settings: AppSettings::default(),
            path: Some(path),
        };
        let written = store.update_unnotified(|settings| settings.appearance = Appearance::Light);
        assert!(matches!(written, Some(Err(_))));
        assert_eq!(store.settings().appearance, Appearance::Light);
    }

    #[test]
    fn in_memory_settings_touch_no_file() {
        let mut store = SettingsStore::in_memory();
        let written = store.update_unnotified(|settings| settings.appearance = Appearance::Dark);
        assert!(matches!(written, Some(Ok(()))));
        assert_eq!(store.settings().appearance, Appearance::Dark);
    }

    #[test]
    fn sidebar_width_rejects_invalid_numbers_but_keeps_other_settings() {
        for width in [0., -1., f32::NAN, f32::INFINITY] {
            let mut store = SettingsStore::in_memory();
            store.update_unnotified(|settings| {
                settings.sidebar_width = Some(width);
                settings.appearance = Appearance::Dark;
            });
            assert_eq!(store.settings().sidebar_width, None);
            assert_eq!(store.settings().appearance, Appearance::Dark);
        }
        let settings: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.sidebar_width, None);
    }
}
