use super::{
    AdbConnection,
    android::{MirrorProcess, clean_output},
    process::CommandGroup,
};
use crate::i18n::t;
use anyhow::{Result, anyhow, bail};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "scrcpy.exe"
    } else {
        "scrcpy"
    }
}

pub(super) fn validate_scrcpy(executable: &Path) -> Result<PathBuf> {
    if !executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(executable_name()))
    {
        bail!(t!("android.scrcpy_invalid"));
    }
    if !executable.is_absolute() || !executable.is_file() {
        bail!(t!("android.scrcpy_missing"));
    }
    let executable = dunce::canonicalize(executable)?;
    #[cfg(windows)]
    if !executable
        .parent()
        .is_some_and(|folder| folder.join("scrcpy-server").is_file())
    {
        bail!(t!("android.scrcpy_incomplete"));
    }
    Ok(executable)
}

pub(super) fn find_scrcpy() -> Option<PathBuf> {
    let mut locations = Vec::new();
    if let Some(base) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    {
        locations.extend([base.join("scrcpy"), base]);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        locations.extend(std::env::split_paths(&paths));
    }
    locations
        .into_iter()
        .filter(|path| path.is_absolute())
        .find_map(|path| validate_scrcpy(&path.join(executable_name())).ok())
}

pub(super) struct ScrcpyProcess {
    executable: PathBuf,
    child: Child,
    group: CommandGroup,
    log: File,
    ended: bool,
}

pub(super) fn mirror_command(
    device: &AdbConnection,
    executable: &Path,
    adb: &Path,
    audio: bool,
    package: Option<&str>,
) -> Command {
    let mut command = Command::new(executable);
    let title = package.unwrap_or(device.display_name());
    command
        .args(["--serial", device.serial(), "--window-title"])
        .arg(format!("ShellLF · {title} ({})", device.serial()))
        .env("ADB", adb)
        .stdin(Stdio::null());
    if package.is_some() {
        command.args(["--new-display", "--no-vd-system-decorations"]);
    }
    if let Some(server) = device.server_socket() {
        command
            .env("ADB_SERVER_SOCKET", server)
            .arg("--force-adb-forward");
    }
    if !audio {
        command.arg("--no-audio");
    }
    if let Some(folder) = executable.parent() {
        command.current_dir(folder);
        let server = folder.join("scrcpy-server");
        if server.is_file() {
            command.env("SCRCPY_SERVER_PATH", server);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    command
}

fn command_for_device(
    device: &AdbConnection,
    executable: &Path,
    audio: bool,
    package: Option<&str>,
) -> Result<Command> {
    let executable = validate_scrcpy(executable)?;
    let adb = device
        .program()
        .and_then(|path| dunce::canonicalize(path).ok())
        .ok_or_else(|| anyhow!(t!("adb.missing")))?;
    Ok(mirror_command(device, &executable, &adb, audio, package))
}

pub(super) fn list_apps(
    device: &AdbConnection,
    executable: &Path,
    cancel: &AtomicBool,
) -> Result<String> {
    let mut command = command_for_device(device, executable, false, None)?;
    command.arg("--list-apps");
    let bytes = super::client::run_tool(command, Duration::from_secs(45), &mut || {
        cancel.load(Ordering::Acquire) || device.remote_cancelled()
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl ScrcpyProcess {
    pub(super) fn start(
        device: &AdbConnection,
        executable: &Path,
        audio: bool,
        package: Option<&str>,
    ) -> Result<Self> {
        let log = tempfile::tempfile()?;
        let mut command = command_for_device(device, executable, audio, package)?;
        command
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log.try_clone()?));
        let (mut child, group) = CommandGroup::spawn(&mut command)?;
        if let Err(error) = group.terminate_on_close() {
            group.terminate();
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        tracing::info!(
            pid = child.id(),
            remote = device.server_socket().is_some(),
            "scrcpy started; waiting for mirroring window"
        );
        Ok(Self {
            executable: executable.to_path_buf(),
            child,
            group,
            log,
            ended: false,
        })
    }
}
impl MirrorProcess for ScrcpyProcess {
    fn diagnostics(&mut self) -> Result<Option<String>> {
        let size = self.log.metadata()?.len();
        let mut bytes = vec![0; size.min(8192) as usize];
        let offset = size.saturating_sub(8192);
        #[cfg(windows)]
        let count = {
            use std::os::windows::fs::FileExt as _;
            self.log.seek_read(&mut bytes, offset)?
        };
        #[cfg(unix)]
        let count = {
            use std::os::unix::fs::FileExt as _;
            self.log.read_at(&mut bytes, offset)?
        };
        let output = clean_output(&String::from_utf8_lossy(&bytes[..count]));
        Ok((!output.trim().is_empty()).then_some(output))
    }
    fn is_ready(&mut self) -> Result<bool> {
        #[cfg(windows)]
        {
            Ok(has_visible_window(self.child.id()))
        }
        #[cfg(not(windows))]
        {
            Ok(true)
        }
    }
    fn poll(&mut self) -> Result<bool> {
        if self.ended {
            return Ok(false);
        }
        if let Some(status) = self.child.try_wait()? {
            self.ended = true;
            if !status.success() {
                let size = self.log.metadata()?.len();
                self.log.seek(SeekFrom::Start(size.saturating_sub(8192)))?;
                let mut bytes = Vec::new();
                (&self.log).take(8192).read_to_end(&mut bytes)?;
                let output = clean_output(&String::from_utf8_lossy(&bytes));
                let error = if output.trim().is_empty() {
                    status.to_string()
                } else {
                    output
                };
                bail!(t!("android.failed", error = error));
            }
            return Ok(false);
        }
        Ok(true)
    }
    fn stop(&mut self) {
        if !self.ended {
            self.group.terminate();
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.ended = true;
        }
    }
}
impl ScrcpyProcess {
    pub(super) fn executable(&self) -> &Path {
        &self.executable
    }
}

#[cfg(windows)]
fn has_visible_window(process: u32) -> bool {
    use windows_sys::{
        Win32::{
            Foundation::{HWND, LPARAM},
            UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
        },
        core::BOOL,
    };
    struct Search {
        process: u32,
        found: bool,
    }
    unsafe extern "system" fn visit(window: HWND, parameter: LPARAM) -> BOOL {
        let search = unsafe { &mut *(parameter as *mut Search) };
        let mut process = 0;
        unsafe {
            GetWindowThreadProcessId(window, &mut process);
        }
        if process == search.process && unsafe { IsWindowVisible(window) } != 0 {
            search.found = true;
            return 0;
        }
        1
    }
    let mut search = Search {
        process,
        found: false,
    };
    unsafe {
        EnumWindows(Some(visit), (&mut search as *mut Search) as LPARAM);
    }
    search.found
}
impl Drop for ScrcpyProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn mirroring_selects_one_device_and_enables_control_with_audio_off_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("scrcpy.exe");
        let server = dir.path().join("scrcpy-server");
        std::fs::write(&server, b"server").unwrap();
        let adb = dir.path().join("platform tools").join("adb.exe");
        let device = AdbConnection::new(adb.clone(), "192.0.2.1:5555".into())
            .unwrap()
            .with_name("Helper A133");
        let command = mirror_command(&device, &executable, &adb, false, None);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "--serial",
                "192.0.2.1:5555",
                "--window-title",
                "ShellLF · Helper A133 (192.0.2.1:5555)",
                "--no-audio",
            ]
        );
        assert_eq!(command.get_program(), executable.as_os_str());
        assert_eq!(command.get_current_dir(), Some(dir.path()));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == OsStr::new("ADB") && value == Some(adb.as_os_str()))
        );
        assert!(command.get_envs().any(|(key, value)| {
            key == OsStr::new("SCRCPY_SERVER_PATH") && value == Some(server.as_os_str())
        }));
    }

    #[test]
    fn audio_option_enables_forwarding_without_disabling_device_control() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join(executable_name());
        let adb = dir.path().join("adb");
        let device = AdbConnection::new(adb.clone(), "board".into()).unwrap();
        let command = mirror_command(&device, &executable, &adb, true, None);
        assert!(
            !command
                .get_args()
                .any(|arg| arg == "--no-audio" || arg == "--no-control")
        );
        assert!(command.get_args().any(|arg| arg == "board"));
    }

    #[test]
    fn app_windows_target_a_new_display_without_forcing_an_app_restart() {
        let adb = Path::new("adb");
        let device = AdbConnection::new(adb.into(), "board".into()).unwrap();
        let command = mirror_command(
            &device,
            Path::new("scrcpy"),
            adb,
            false,
            Some("com.example.app"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert!(args.contains(&"--new-display"));
        assert!(!args.iter().any(|arg| arg.starts_with("--start-app")));
        assert!(args.contains(&"ShellLF · com.example.app (board)"));
        assert!(args.contains(&"--no-vd-system-decorations"));
        assert!(!args.contains(&"--no-vd-destroy-content"));
    }

    #[test]
    fn selecting_a_gui_or_script_is_rejected_before_spawning_any_process() {
        let dir = tempfile::tempdir().unwrap();
        let device = AdbConnection::new(dir.path().join("unused-adb"), "board".into()).unwrap();
        for name in [
            "Escrcpy.exe",
            "escrcpy",
            "scrcpy.bat",
            "scrcpy-noconsole.vbs",
            "scrcpy.lnk",
        ] {
            let executable = dir.path().join(name);
            std::fs::write(&executable, b"not a native scrcpy executable").unwrap();
            let error = match ScrcpyProcess::start(&device, &executable, false, None) {
                Ok(_) => panic!("a GUI or script was started instead of native scrcpy"),
                Err(error) => error,
            };
            assert_eq!(error.to_string(), t!("android.scrcpy_invalid").as_ref());
        }
    }

    #[test]
    fn native_scrcpy_uses_an_absolute_path_from_a_complete_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join(executable_name());
        std::fs::write(&executable, b"native scrcpy").unwrap();
        std::fs::write(dir.path().join("scrcpy-server"), b"server").unwrap();
        assert_eq!(
            validate_scrcpy(&executable).unwrap(),
            dunce::canonicalize(&executable).unwrap()
        );
        assert!(validate_scrcpy(Path::new(executable_name())).is_err());
        assert!(validate_scrcpy(&dir.path().join("missing").join(executable_name())).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_bundle_without_its_server_is_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("scrcpy.exe");
        std::fs::write(&executable, b"native scrcpy").unwrap();
        assert_eq!(
            validate_scrcpy(&executable).unwrap_err().to_string(),
            t!("android.scrcpy_incomplete").as_ref()
        );
    }
}
