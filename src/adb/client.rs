use crate::i18n::t;
use crate::sftp::{DirectoryEntry, DirectoryListing, EntryKind, FileMetadata};
use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use std::{
    ffi::{OsStr, OsString},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const LIMIT: usize = 8 * 1024 * 1024;

pub(crate) struct AdbCommandOutcome {
    pub output: Vec<u8>,
    pub exit: Option<i32>,
}

#[derive(Debug)]
pub(super) struct PtyRequired;

impl std::fmt::Display for PtyRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("device only supports allocating a pty")
    }
}

impl std::error::Error for PtyRequired {}

fn requires_pty(message: &str) -> bool {
    let message = message.trim().to_ascii_lowercase();
    message
        .strip_prefix("error: ")
        .unwrap_or(&message)
        .trim_end_matches('.')
        == "device only supports allocating a pty"
}

pub trait AdbDetector: Send + Sync + 'static {
    fn detect(&self, boot_id: Option<&str>) -> AdbDetection;

    fn detect_identity(&self, identity: &super::BoardIdentity) -> AdbDetection {
        self.detect(identity.boot_id.as_deref())
    }
}

pub enum AdbDetection {
    Matched(AdbConnection),
    Choose(Vec<AdbConnection>),
    Unavailable(String),
}

pub struct NoAdbDetector;
impl AdbDetector for NoAdbDetector {
    fn detect(&self, _: Option<&str>) -> AdbDetection {
        AdbDetection::Unavailable(String::new())
    }
}

pub struct SystemAdbDetector;
impl AdbDetector for SystemAdbDetector {
    fn detect(&self, boot_id: Option<&str>) -> AdbDetection {
        self.detect_identity(&super::BoardIdentity::from_boot_id(boot_id))
    }

    fn detect_identity(&self, identity: &super::BoardIdentity) -> AdbDetection {
        let detect = || -> Result<AdbDetection> {
            let runner: Arc<dyn Runner> = Arc::new(SystemRunner(
                find_adb().ok_or_else(|| anyhow!(t!("adb.missing")))?,
            ));
            discover_with_identity(runner, identity)
        };
        detect().unwrap_or_else(|error| AdbDetection::Unavailable(error.to_string()))
    }
}

pub(super) trait Runner: Send + Sync {
    fn program(&self) -> Option<PathBuf> {
        None
    }
    fn run(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<u8>>;
}

#[derive(Clone)]
pub struct AdbConnection {
    runner: Arc<dyn Runner>,
    serial: String,
    name: Option<String>,
    boot_id: Option<String>,
    board_identity: super::BoardIdentity,
    transport_id: Option<u64>,
    pty_required: Arc<AtomicBool>,
    server: Option<Arc<super::lan_proxy::AdbProxy>>,
}

impl AdbConnection {
    /// A scan may construct a new runner for the same live transport.
    pub(crate) fn same_assistant_target(&self, other: &Self) -> bool {
        self.serial == other.serial
            && self.boot_id == other.boot_id
            && self.transport_id == other.transport_id
            && self.server.as_ref().map(Arc::as_ptr) == other.server.as_ref().map(Arc::as_ptr)
            && (self.boot_id.is_some() || self.transport_id.is_some() || self == other)
    }

    pub(crate) fn lan_identity(&self) -> String {
        format!("{}:{:?}:{:?}", self.serial, self.transport_id, self.boot_id)
    }

    pub(crate) fn remote(
        serial: String,
        name: String,
        proxy: Arc<super::lan_proxy::AdbProxy>,
    ) -> Result<Self> {
        let mut device = Self::new(
            find_adb().ok_or_else(|| anyhow!(t!("adb.missing")))?,
            serial,
        )?;
        device.name = Some(name);
        device.server = Some(proxy);
        Ok(device)
    }

    pub(crate) fn server_socket(&self) -> Option<String> {
        self.server.as_ref().map(|server| server.socket())
    }

    pub(crate) fn remote_cancelled(&self) -> bool {
        self.server
            .as_ref()
            .is_some_and(|server| server.is_stopped())
    }

    pub(crate) fn open_lan_service(
        &self,
        service: &str,
        cancel: &AtomicBool,
    ) -> Result<std::net::TcpStream> {
        shellrs_lan::validate_adb_service(service)?;
        for (variable, allowed) in [
            (
                "ADB_SERVER_SOCKET",
                &["tcp:127.0.0.1:5037", "tcp:localhost:5037"][..],
            ),
            (
                "ANDROID_ADB_SERVER_ADDRESS",
                &["127.0.0.1", "localhost"][..],
            ),
            ("ANDROID_ADB_SERVER_PORT", &["5037"][..]),
        ] {
            if std::env::var_os(variable)
                .is_some_and(|value| !allowed.iter().any(|allowed| value == *allowed))
            {
                bail!(t!("lan.devices.adb_local_server_required"));
            }
        }
        self.verify(&mut || cancel.load(Ordering::Acquire))?;
        if cancel.load(Ordering::Acquire) {
            bail!(t!("adb.interrupted"));
        }
        let mut stream = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], 5037)),
            Duration::from_secs(3),
        )?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let transport = self
            .transport_id
            .map(|id| format!("host:transport-id:{id}"))
            .unwrap_or_else(|| format!("host:transport:{}", self.serial));
        for request in [&transport, service] {
            use std::io::Write as _;
            if cancel.load(Ordering::Acquire) {
                bail!(t!("adb.interrupted"));
            }
            stream.write_all(format!("{:04x}{request}", request.len()).as_bytes())?;
            let mut status = [0; 4];
            stream.read_exact(&mut status)?;
            if &status != b"OKAY" {
                bail!(t!("adb.invalid_response"));
            }
        }
        stream.set_nonblocking(true)?;
        Ok(stream)
    }

    pub(crate) fn lan_terminal_command(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<portable_pty::CommandBuilder> {
        self.verify(&mut || cancelled.load(Ordering::Acquire))?;
        let mut command = portable_pty::CommandBuilder::new(
            self.program().ok_or_else(|| anyhow!(t!("adb.missing")))?,
        );
        if let Some(id) = self.transport_id {
            command.args(["-t", &id.to_string()]);
        } else {
            command.args(["-s", &self.serial]);
        }
        command.args(["shell", "-tt"]);
        Ok(command)
    }
    pub(super) fn program(&self) -> Option<PathBuf> {
        self.runner.program()
    }
    pub fn new(program: PathBuf, serial: String) -> Result<Self> {
        if serial.is_empty()
            || serial.starts_with('-')
            || serial
                .chars()
                .any(|value| value.is_whitespace() || value.is_control())
        {
            bail!(t!("adb.invalid_response"));
        }
        Ok(Self {
            runner: Arc::new(SystemRunner(program)),
            serial,
            name: None,
            boot_id: None,
            board_identity: super::BoardIdentity::default(),
            transport_id: None,
            pty_required: Arc::new(AtomicBool::new(false)),
            server: None,
        })
    }

    pub fn with_name(mut self, name: impl AsRef<str>) -> Self {
        self.name = clean_device_name(name.as_ref());
        self
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn board_identity(&self) -> &super::BoardIdentity {
        &self.board_identity
    }

    pub fn boot_id(&self) -> Option<&str> {
        self.boot_id.as_deref()
    }

    pub fn monitor_command(&self, command: &str, cancel: &AtomicBool) -> Result<String> {
        if cancel.load(Ordering::Acquire) {
            bail!(t!("adb.interrupted"));
        }
        let mut cancelled = || cancel.load(Ordering::Acquire);
        self.verify(&mut cancelled)?;
        Ok(String::from_utf8(self.shell(command, &mut cancelled)?)?)
    }

    pub(crate) fn assistant_command(
        &self,
        command: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<AdbCommandOutcome> {
        let mut cancelled = || cancel.load(Ordering::Acquire);
        let target_check = match self.boot_id() {
            Some(expected) => format!(
                "[ \"$(cat /proc/sys/kernel/random/boot_id)\" = {} ]",
                quote(expected)?
            ),
            // ADB targets -t by transport ID, and each LAN proxy serves a
            // single shared device. Android can deny access to boot_id.
            None if self.transport_id.is_some() || self.server.is_some() => "true".into(),
            None => bail!(t!("adb.identity_unavailable")),
        };
        let marker = format!(
            "__shelllf_adb_assistant_{}__",
            uuid::Uuid::new_v4().simple()
        );
        // Verify in the shell that will execute the command. With -s an
        // intervening reboot could redirect a second adb invocation.
        let wrapped = format!(
            "if {target_check}; then ( {command}\n) 2>&1; result=$?; else result=changed; fi; printf '\\000{marker}%s\\n' \"$result\""
        );
        let output = self.shell_output(&wrapped, timeout, &mut cancelled)?;
        let marker = format!("\0{marker}");
        let offset = output
            .windows(marker.len())
            .rposition(|value| value == marker.as_bytes())
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?;
        let status = std::str::from_utf8(&output[offset + marker.len()..])?.trim();
        if status == "changed" {
            bail!(t!("adb.device_changed"));
        }
        Ok(AdbCommandOutcome {
            output: output[..offset].to_vec(),
            exit: Some(
                status
                    .parse()
                    .map_err(|_| anyhow!(t!("adb.invalid_response")))?,
            ),
        })
    }

    /// Discovery on a LAN proxy starts with just a serial number. Pin the
    /// boot for assistant operations while the manager scans off the UI thread.
    pub(crate) fn probe_remote_boot(mut self) -> Self {
        if self.server.is_some() && self.boot_id.is_none() {
            self.boot_id = self.identity(&mut || false).ok().flatten();
        }
        self
    }

    /// Recover only the already selected device for service reads. A reboot
    /// invalidates both the boot identity and ADB transport id. Resolve the
    /// same serial on the same ADB server, then pin its current boot again.
    /// Existing file/transfer connections keep their original identity checks.
    pub(crate) fn reconnect_monitor(&self, cancel: &AtomicBool) -> Result<Self> {
        let mut device = self.clone();
        device.transport_id = None;
        device.boot_id = None;
        device.pty_required = Arc::new(AtomicBool::new(false));
        let mut cancelled = || cancel.load(Ordering::Acquire);
        if cancelled() {
            bail!(t!("adb.interrupted"));
        }
        device.verify(&mut cancelled)?;
        // Wait for a readable identity as well as an online transport; a
        // just-starting adbd is not yet proof that the shell is ready.
        device.boot_id = Some(
            device
                .identity(&mut cancelled)?
                .ok_or_else(|| anyhow!(t!("adb.unavailable")))?,
        );
        device.monitor_command(":", cancel)?;
        Ok(device)
    }

    pub fn collect_bugreport(&self, destination: &Path, cancel: &AtomicBool) -> Result<()> {
        let mut cancelled = || cancel.load(Ordering::Acquire);
        self.verify(&mut cancelled)?;
        self.run(
            &[OsStr::new("bugreport"), destination.as_os_str()],
            Duration::from_secs(300),
            &mut cancelled,
        )?;
        if cancelled() {
            bail!(t!("adb.interrupted"));
        }
        self.verify(&mut cancelled)?;
        if !destination.is_file() {
            bail!(t!("adb.invalid_response"));
        }
        Ok(())
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.serial)
    }

    pub(super) fn run(
        &self,
        args: &[&OsStr],
        timeout: Duration,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<u8>> {
        let mut command = match self.transport_id {
            Some(id) => vec![OsString::from("-t"), OsString::from(id.to_string())],
            None => vec![OsString::from("-s"), OsString::from(&self.serial)],
        };
        command.extend(args.iter().map(|value| value.to_os_string()));
        if let Some(server) = &self.server {
            let runner = SystemRunner(self.program().ok_or_else(|| anyhow!(t!("adb.missing")))?);
            runner.run_at(
                &command,
                timeout,
                &mut || cancel() || server.is_stopped(),
                Some(&server.socket()),
            )
        } else {
            self.runner.run(&command, timeout, cancel)
        }
    }

    pub(super) fn shell(&self, script: &str, cancel: &mut dyn FnMut() -> bool) -> Result<Vec<u8>> {
        let marker = format!("__shelllf_adb_{}__", uuid::Uuid::new_v4().simple());
        let wrapped =
            format!("( {script}\n) 2>&1; result=$?; printf '\\000{marker}%s\\n' \"$result\"");
        let output = self.shell_output(&wrapped, Duration::from_secs(15), cancel)?;
        let marker = format!("\0{marker}");
        let offset = output
            .windows(marker.len())
            .rposition(|value| value == marker.as_bytes())
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?;
        let status = std::str::from_utf8(&output[offset + marker.len()..])?.trim();
        if status != "0" {
            let message: String = String::from_utf8_lossy(&output[..offset])
                .chars()
                .filter(|value| !value.is_control() || *value == '\n')
                .take(2000)
                .collect();
            if message.trim().is_empty() {
                bail!(t!("adb.command_failed", status = status));
            }
            bail!("{}", message.trim());
        }
        Ok(output[..offset].to_vec())
    }

    fn shell_output(
        &self,
        script: &str,
        timeout: Duration,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<u8>> {
        if cancel() {
            bail!(t!("adb.interrupted"));
        }
        if !self.pty_required.load(Ordering::Acquire) {
            match self.run(
                &[OsStr::new("shell"), OsStr::new("-T"), OsStr::new(script)],
                timeout,
                cancel,
            ) {
                Err(error) if error.is::<PtyRequired>() => {
                    self.pty_required.store(true, Ordering::Release)
                }
                result => return result,
            }
        }
        if cancel() {
            bail!(t!("adb.interrupted"));
        }
        let marker = format!("__shelllf_pty_{}__", uuid::Uuid::new_v4().simple());
        let wrapped = format!(
            "if ! command -v base64 >/dev/null 2>&1; then printf '{marker}N\\n'; else printf '{marker}B\\n'; {{ {script}\n}} 2>&1 | base64; printf '\\n{marker}E\\n'; fi"
        );
        let output = self.run(
            &[OsStr::new("shell"), OsStr::new("-tt"), OsStr::new(&wrapped)],
            timeout,
            cancel,
        )?;
        let missing = format!("{marker}N");
        if output
            .windows(missing.len())
            .any(|bytes| bytes == missing.as_bytes())
        {
            bail!(t!("adb.pty_base64_missing"));
        }
        let begin = format!("{marker}B");
        let end = format!("{marker}E");
        let start = output
            .windows(begin.len())
            .position(|bytes| bytes == begin.as_bytes())
            .map(|offset| offset + begin.len())
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?;
        let finish = output[start..]
            .windows(end.len())
            .position(|bytes| bytes == end.as_bytes())
            .map(|offset| start + offset)
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?;
        let encoded: Vec<_> = output[start..finish]
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| anyhow!(t!("adb.invalid_response")))
    }

    pub(super) fn verify(&self, cancel: &mut dyn FnMut() -> bool) -> Result<()> {
        if let Some(expected) = &self.boot_id {
            if self.identity(cancel)?.as_ref() != Some(expected) {
                bail!(t!("adb.device_changed"));
            }
        } else {
            let state = self.run(&[OsStr::new("get-state")], Duration::from_secs(5), cancel)?;
            if state != b"device\n" && state != b"device\r\n" {
                bail!(t!("adb.unavailable"));
            }
        }
        Ok(())
    }

    fn identity(&self, cancel: &mut dyn FnMut() -> bool) -> Result<Option<String>> {
        let output = self.shell_output(
            "cat /proc/sys/kernel/random/boot_id",
            Duration::from_secs(2),
            cancel,
        )?;
        Ok(std::str::from_utf8(&output)
            .ok()
            .and_then(canonical_boot_id))
    }

    fn probe_identity(&self, cancel: &mut dyn FnMut() -> bool) -> super::BoardIdentity {
        let output = self.shell_output(
            super::identity::ADB_IDENTITY_COMMAND,
            Duration::from_secs(3),
            cancel,
        );
        match output {
            Ok(bytes) => std::str::from_utf8(&bytes)
                .map(super::BoardIdentity::parse)
                .unwrap_or_default(),
            Err(_) => super::BoardIdentity::default(),
        }
    }

    /// Concurrently check candidate ADB devices for a temporary nonce written
    /// through the serial console, cleaning up the probe file on match.
    pub(crate) fn match_nonce(
        devices: Vec<AdbConnection>,
        nonce: &str,
        cancel: &AtomicBool,
    ) -> Option<AdbConnection> {
        if devices.is_empty() || nonce.is_empty() || cancel.load(Ordering::Acquire) {
            return None;
        }
        let matched: Vec<AdbConnection> = std::thread::scope(|scope| {
            let handles: Vec<_> = devices
                .into_iter()
                .map(|device| {
                    scope.spawn(move || {
                        let mut cancelled = || cancel.load(Ordering::Acquire);
                        let output = device
                            .shell_output(
                                super::identity::NONCE_READ_COMMAND,
                                Duration::from_secs(3),
                                &mut cancelled,
                            )
                            .ok()?;
                        let text = std::str::from_utf8(&output).ok()?;
                        text.lines()
                            .any(|line| line.trim() == nonce)
                            .then_some(device)
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok().flatten())
                .collect()
        });
        let picked = super::pick_preferred_match(
            matched,
            |device| super::is_network_adb_serial(device.serial()),
            |left, right| left.board_identity.same_board(&right.board_identity),
        );
        if let Some(device) = &picked {
            let mut cancelled = || cancel.load(Ordering::Acquire);
            let _ = device.shell_output(
                super::identity::NONCE_CLEAN_COMMAND,
                Duration::from_secs(2),
                &mut cancelled,
            );
        }
        picked
    }

    #[cfg(test)]
    pub(super) fn test_connection(runner: Arc<dyn Runner>) -> Self {
        let boot = "00000000-0000-4000-8000-000000000001".to_owned();
        Self {
            runner,
            serial: "board".into(),
            name: None,
            boot_id: Some(boot.clone()),
            board_identity: super::BoardIdentity::from_boot_id(Some(&boot)),
            transport_id: None,
            pty_required: Arc::new(AtomicBool::new(false)),
            server: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn monitor_test_connection(serial: &str, boot: Option<&str>) -> Self {
        let mut device = Self::new(PathBuf::from("unused-adb"), serial.to_owned()).unwrap();
        device.boot_id = boot.map(str::to_owned);
        device.board_identity = super::BoardIdentity::from_boot_id(boot);
        device
    }

    pub(super) fn list(
        &self,
        path: &str,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<DirectoryListing> {
        let path = if path.starts_with('-') {
            format!("./{path}")
        } else {
            path.to_owned()
        };
        let script = format!(
            "cd {} || exit 1; printf 'SHELLLF_ADB_LIST\\000%s\\000' \"$PWD\"; count=0; for entry in ./* ./.[!.]* ./..?*; do if [ ! -e \"$entry\" ] && [ ! -L \"$entry\" ]; then continue; fi; count=$((count+1)); [ \"$count\" -le 10000 ] || exit 1; info=$(stat -c '%f %s %Y' -- \"$entry\") || exit 1; target=-; if [ -L \"$entry\" ]; then if [ -d \"$entry\" ]; then target=d; elif [ -f \"$entry\" ]; then target=f; fi; fi; printf '%s %s\\000%s\\000' \"$info\" \"$target\" \"${{entry#./}}\"; done; printf 'END\\000'",
            quote(&path)?
        );
        parse_listing(&self.shell(&script, cancel)?)
    }

    pub(super) fn metadata(
        &self,
        path: &str,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Option<FileMetadata>> {
        let path = quote(path)?;
        let output = self.shell(
            &format!("if [ -e {path} ] || [ -L {path} ]; then stat -c '%f %s %Y' -- {path}; fi"),
            cancel,
        )?;
        if output.is_empty() {
            return Ok(None);
        }
        Ok(Some(parse_metadata(std::str::from_utf8(&output)?.trim())?))
    }
}

impl PartialEq for AdbConnection {
    fn eq(&self, other: &Self) -> bool {
        self.serial == other.serial
            && self.boot_id == other.boot_id
            && self.transport_id == other.transport_id
            && Arc::ptr_eq(&self.runner, &other.runner)
    }
}
impl Eq for AdbConnection {}

pub(super) fn quote(value: &str) -> Result<String> {
    if value.is_empty() || value.contains('\0') {
        bail!(t!("adb.invalid_path"));
    }
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

pub fn canonical_boot_id(value: &str) -> Option<String> {
    uuid::Uuid::parse_str(value.trim())
        .ok()
        .filter(|value| !value.is_nil())
        .map(|value| value.to_string())
}

#[cfg(test)]
fn discover(runner: Arc<dyn Runner>, boot_id: Option<&str>) -> Result<AdbDetection> {
    discover_with_identity(runner, &super::BoardIdentity::from_boot_id(boot_id))
}

fn discover_with_identity(
    runner: Arc<dyn Runner>,
    expected: &super::BoardIdentity,
) -> Result<AdbDetection> {
    let output = runner.run(
        &["devices".into(), "-l".into()],
        Duration::from_secs(10),
        &mut || false,
    )?;
    let mut devices = Vec::new();
    for line in std::str::from_utf8(&output)?.lines() {
        let mut words = line.split_whitespace();
        let Some(serial) = words.next() else { continue };
        if words.next() != Some("device")
            || devices.len() >= 16
            || serial.starts_with('-')
            || serial.chars().any(char::is_control)
        {
            continue;
        }
        let mut transport_id = None;
        let mut model = None;
        let mut product = None;
        let mut device_name = None;
        for attribute in words {
            let Some((key, value)) = attribute.split_once(':') else {
                continue;
            };
            match key {
                "transport_id" => {
                    transport_id = value.parse::<u64>().ok().filter(|value| *value > 0);
                }
                "model" => model = model.or_else(|| clean_device_name(value)),
                "product" => product = product.or_else(|| clean_device_name(value)),
                "device" => device_name = device_name.or_else(|| clean_device_name(value)),
                _ => {}
            }
        }
        devices.push(AdbConnection {
            runner: runner.clone(),
            serial: serial.to_owned(),
            name: model.or(product).or(device_name),
            boot_id: None,
            board_identity: super::BoardIdentity::default(),
            transport_id,
            pty_required: Arc::new(AtomicBool::new(false)),
            server: None,
        });
    }
    // Probe all discovered ADB devices concurrently so one slow/offline board
    // does not stall discovery for other boards.
    let probed: Vec<super::BoardIdentity> = std::thread::scope(|scope| {
        let handles: Vec<_> = devices
            .iter()
            .map(|device| scope.spawn(move || device.probe_identity(&mut || false)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    for (device, identity) in devices.iter_mut().zip(probed) {
        device.boot_id = identity.boot_id.clone();
        device.board_identity = identity;
    }
    let mut serial_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for device in &devices {
        *serial_counts.entry(device.serial.clone()).or_insert(0) += 1;
    }
    if !expected.is_empty() {
        let matched_indices: Vec<usize> = devices
            .iter()
            .enumerate()
            .filter(|(_, device)| {
                let unique_serial = serial_counts.get(&device.serial).copied().unwrap_or(0) == 1;
                expected.matches(&device.serial, &device.board_identity, unique_serial)
            })
            .map(|(index, _)| index)
            .collect();
        if let Some(chosen_index) = super::pick_preferred_match(
            matched_indices,
            |&index| super::is_network_adb_serial(devices[index].serial()),
            |&left, &right| {
                devices[left]
                    .board_identity
                    .same_board(&devices[right].board_identity)
            },
        ) {
            return Ok(AdbDetection::Matched(devices.remove(chosen_index)));
        }
    }
    if devices.is_empty() {
        Ok(AdbDetection::Unavailable(t!("adb.unavailable").to_string()))
    } else {
        Ok(AdbDetection::Choose(devices))
    }
}

fn clean_device_name(raw: &str) -> Option<String> {
    let name = raw.trim().trim_matches('"').replace('_', " ");
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!name.is_empty()
        && name.len() <= 100
        && !name.eq_ignore_ascii_case("unknown")
        && !name.chars().any(char::is_control))
    .then_some(name)
}

fn parse_metadata(raw: &str) -> Result<FileMetadata> {
    let mut values = raw.split_whitespace();
    let mode = u32::from_str_radix(
        values
            .next()
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?,
        16,
    )?;
    let size = values
        .next()
        .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?
        .parse()?;
    let modified = values.next().and_then(|value| value.parse().ok());
    let kind = match mode & 0o170000 {
        0o040000 => EntryKind::Directory,
        0o100000 => EntryKind::File,
        0o120000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    };
    Ok(FileMetadata::new(kind, size, modified, Some(mode & 0o7777)))
}

fn parse_listing(output: &[u8]) -> Result<DirectoryListing> {
    let mut fields = output.split(|byte| *byte == 0);
    if fields.next() != Some(b"SHELLLF_ADB_LIST".as_slice()) {
        bail!(t!("adb.invalid_response"));
    }
    let path = std::str::from_utf8(
        fields
            .next()
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?,
    )?;
    if !path.starts_with('/') {
        bail!(t!("adb.invalid_path"));
    }
    let mut entries = Vec::new();
    loop {
        let field = fields
            .next()
            .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?;
        if field == b"END" {
            break;
        }
        let metadata = parse_metadata(std::str::from_utf8(field)?)?;
        let name = std::str::from_utf8(
            fields
                .next()
                .ok_or_else(|| anyhow!(t!("adb.invalid_response")))?,
        )?;
        if name.is_empty()
            || name.contains('/')
            || matches!(name, "." | "..")
            || entries.len() >= 10000
        {
            bail!(t!("adb.invalid_path"));
        }
        let target_kind = match std::str::from_utf8(field)?.split_whitespace().nth(3) {
            Some("d") => Some(EntryKind::Directory),
            Some("f") => Some(EntryKind::File),
            _ => None,
        };
        entries.push(DirectoryEntry::new(name, metadata).with_target_kind(target_kind));
    }
    if fields.any(|field| !field.is_empty()) {
        bail!(t!("adb.invalid_response"));
    }
    Ok(DirectoryListing::new(path, entries))
}

pub(crate) fn find_adb() -> Option<PathBuf> {
    let executable = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut directories = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    for variable in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(path) = std::env::var_os(variable) {
            directories.push(PathBuf::from(path).join("platform-tools"));
        }
    }
    directories
        .into_iter()
        .filter(|path| path.is_absolute())
        .map(|path| path.join(executable))
        .find(|path| path.is_file())
}

struct SystemRunner(PathBuf);

pub(super) fn run_local_adb(
    program: PathBuf,
    args: &[&str],
    cancel: &mut dyn FnMut() -> bool,
) -> Result<Vec<u8>> {
    if cancel() {
        bail!(t!("adb.interrupted"));
    }
    SystemRunner(program).run(
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
        Duration::from_secs(10),
        cancel,
    )
}
impl Runner for SystemRunner {
    fn program(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
    fn run(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<u8>> {
        self.run_at(args, timeout, cancel, None)
    }
}

impl SystemRunner {
    fn run_at(
        &self,
        args: &[OsString],
        timeout: Duration,
        cancel: &mut dyn FnMut() -> bool,
        server: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut command = Command::new(&self.0);
        if let Some(server) = server {
            command.env("ADB_SERVER_SOCKET", server);
        }
        command.args(args);
        run_tool(command, timeout, cancel)
    }
}

pub(super) fn run_tool(
    mut command: Command,
    timeout: Duration,
    cancel: &mut dyn FnMut() -> bool,
) -> Result<Vec<u8>> {
    if cancel() {
        bail!(t!("adb.interrupted"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    let (mut child, group) =
        super::process::CommandGroup::spawn(&mut command).context(t!("adb.start_failed"))?;
    let overflow = Arc::new(AtomicBool::new(false));
    let stdout = read_pipe(child.stdout.take().unwrap(), overflow.clone());
    let stderr = read_pipe(child.stderr.take().unwrap(), overflow.clone());
    let start = Instant::now();
    let mut interrupted = false;
    let status = loop {
        if cancel() || start.elapsed() >= timeout || overflow.load(Ordering::Relaxed) {
            interrupted = true;
            group.terminate();
            let _ = child.kill();
            break child.wait();
        }
        match child.try_wait() {
            Ok(Some(status)) if stdout.is_finished() && stderr.is_finished() => {
                break Ok(status);
            }
            Ok(Some(_)) | Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                group.terminate();
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
        }
    };
    let output = stdout
        .join()
        .map_err(|_| anyhow!(t!("adb.invalid_response")))??;
    let error = stderr
        .join()
        .map_err(|_| anyhow!(t!("adb.invalid_response")))??;
    if interrupted || overflow.load(Ordering::Relaxed) {
        bail!(t!("adb.interrupted"));
    }
    let status = status?;
    if !status.success() {
        let message = String::from_utf8_lossy(&error);
        if requires_pty(&message) {
            return Err(PtyRequired.into());
        }
        if message.trim().is_empty() {
            bail!(t!("adb.command_failed", status = status));
        }
        bail!("{}", message.trim());
    }
    Ok(output)
}

fn read_pipe(
    pipe: impl Read + Send + 'static,
    overflow: Arc<AtomicBool>,
) -> std::thread::JoinHandle<std::io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut output = Vec::new();
        pipe.take((LIMIT + 1) as u64).read_to_end(&mut output)?;
        if output.len() > LIMIT {
            overflow.store(true, Ordering::Relaxed);
        }
        Ok(output)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::test_support::{BOARD_BOOT, FakeAdb, OTHER_BOOT};

    struct BugreportAdb {
        inner: FakeAdb,
        changed: bool,
    }

    impl Runner for BugreportAdb {
        fn run(
            &self,
            args: &[OsString],
            timeout: Duration,
            cancel: &mut dyn FnMut() -> bool,
        ) -> Result<Vec<u8>> {
            if args.get(2).is_some_and(|argument| argument == "bugreport") {
                assert_eq!(timeout, Duration::from_secs(300));
                assert_eq!(args[0], "-s");
                assert_eq!(args[1], "board");
                std::fs::write(PathBuf::from(&args[3]), "bugreport archive")?;
                if self.changed {
                    self.inner
                        .identities
                        .lock()
                        .unwrap()
                        .insert("board".into(), OTHER_BOOT.into());
                }
                return Ok(Vec::new());
            }
            self.inner.run(args, timeout, cancel)
        }
    }

    #[test]
    fn bugreport_is_bound_to_the_device_and_rechecks_identity_after_collection() {
        for changed in [false, true] {
            let runner = Arc::new(BugreportAdb {
                inner: FakeAdb::default(),
                changed,
            });
            let device = AdbConnection::test_connection(runner);
            let directory = tempfile::tempdir().unwrap();
            let output = directory.path().join("bugreport.zip");
            let result = device.collect_bugreport(&output, &AtomicBool::new(false));
            assert_eq!(result.is_ok(), !changed);
        }
    }

    #[test]
    fn cancelled_bugreport_never_starts_collection() {
        let runner = Arc::new(BugreportAdb {
            inner: FakeAdb::default(),
            changed: false,
        });
        let device = AdbConnection::test_connection(runner);
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("bugreport.zip");
        assert!(
            device
                .collect_bugreport(&output, &AtomicBool::new(true))
                .is_err()
        );
        assert!(!output.exists());
    }

    #[test]
    fn assistant_commands_are_pinned_to_the_verified_boot() {
        let fake = Arc::new(FakeAdb::default());
        let AdbDetection::Matched(device) = discover(fake.clone(), Some(BOARD_BOOT)).unwrap()
        else {
            panic!("the board must match");
        };
        let outcome = device
            .assistant_command(
                "getprop ro.product.model",
                Duration::from_secs(2),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(outcome.output, b"ShellLF-Board\n");
        assert_eq!(outcome.exit, Some(0));

        fake.identities
            .lock()
            .unwrap()
            .insert("board".into(), OTHER_BOOT.into());
        assert!(
            device
                .assistant_command(
                    "getprop ro.product.model",
                    Duration::from_secs(2),
                    &AtomicBool::new(false),
                )
                .is_err()
        );
    }

    #[test]
    #[ignore = "reads directories from an explicitly selected connected ADB device"]
    fn connected_device_directory_listing_is_readable() {
        let program = std::env::var_os("SHELLRS_TEST_ADB").expect("SHELLRS_TEST_ADB is required");
        let serial =
            std::env::var("SHELLRS_TEST_ADB_SERIAL").expect("SHELLRS_TEST_ADB_SERIAL is required");
        let runner = Arc::new(SystemRunner(PathBuf::from(program)));
        let AdbDetection::Choose(devices) = discover(runner, None).unwrap() else {
            panic!("expected connected ADB devices");
        };
        let device = devices
            .into_iter()
            .find(|device| device.serial() == serial)
            .expect("selected device is connected");
        let paths = std::env::var("SHELLRS_TEST_ADB_PATHS")
            .unwrap_or_else(|_| "/;/sdcard;/storage/emulated/0;/system".into());
        for path in paths.split(';') {
            device.verify(&mut || false).unwrap();
            let listing = device
                .list(path, &mut || false)
                .unwrap_or_else(|error| panic!("{path}: {error:#}"));
            assert_eq!(listing.path(), path);
            assert!(!listing.entries().is_empty());
            assert!(matches!(
                device
                    .metadata(path, &mut || false)
                    .unwrap()
                    .unwrap()
                    .kind(),
                EntryKind::Directory | EntryKind::Symlink
            ));
            println!("{}: {} entries", listing.path(), listing.entries().len());
        }
    }

    #[test]
    fn adb_matches_the_current_board_without_assuming_android() {
        let fake = FakeAdb {
            devices: vec![
                ("phone".into(), "device".into()),
                ("board".into(), "device".into()),
            ],
            ..Default::default()
        };
        fake.identities
            .lock()
            .unwrap()
            .insert("phone".into(), OTHER_BOOT.into());
        let fake = Arc::new(fake);
        let AdbDetection::Matched(device) = discover(fake.clone(), Some(BOARD_BOOT)).unwrap()
        else {
            panic!("board must match")
        };
        assert_eq!(device.serial(), "board");
        assert!(
            !fake
                .requests
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .any(|arg| arg.contains("getprop"))
        );
    }

    #[test]
    fn one_unrelated_device_is_never_silently_used() {
        let fake = Arc::new(FakeAdb::default());
        assert!(matches!(
            discover(fake.clone(), Some(OTHER_BOOT)).unwrap(),
            AdbDetection::Choose(_)
        ));
        assert!(matches!(
            discover(fake, None).unwrap(),
            AdbDetection::Choose(_)
        ));
    }

    #[test]
    fn device_names_come_from_the_model_and_fall_back_to_the_serial() {
        let fake = FakeAdb {
            devices: vec![
                ("board".into(), "device".into()),
                ("phone".into(), "device".into()),
                ("bare".into(), "device".into()),
            ],
            ..Default::default()
        };
        fake.models
            .lock()
            .unwrap()
            .insert("board".into(), "Helper_A133".into());
        fake.models
            .lock()
            .unwrap()
            .insert("phone".into(), "Pixel_7_Pro".into());
        let AdbDetection::Choose(devices) = discover(Arc::new(fake), None).unwrap() else {
            panic!("three devices require a choice")
        };
        assert_eq!(devices[0].display_name(), "Helper A133");
        assert_eq!(devices[1].display_name(), "Pixel 7 Pro");
        assert_eq!(devices[2].display_name(), "bare");
        assert_eq!(
            AdbConnection::new(PathBuf::from("adb"), "serial".into())
                .unwrap()
                .with_name("unknown")
                .display_name(),
            "serial"
        );
    }

    #[test]
    fn offline_and_unauthorized_devices_are_not_file_targets() {
        let fake = Arc::new(FakeAdb {
            devices: vec![
                ("board".into(), "unauthorized".into()),
                ("phone".into(), "offline".into()),
            ],
            ..Default::default()
        });
        assert!(matches!(
            discover(fake.clone(), Some(BOARD_BOOT)).unwrap(),
            AdbDetection::Unavailable(_)
        ));
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn duplicated_boot_ids_require_explicit_device_selection() {
        let fake = FakeAdb {
            devices: vec![
                ("board".into(), "device".into()),
                ("clone".into(), "device".into()),
            ],
            ..Default::default()
        };
        fake.identities
            .lock()
            .unwrap()
            .insert("clone".into(), BOARD_BOOT.into());
        assert!(matches!(
            discover(Arc::new(fake), Some(BOARD_BOOT)).unwrap(),
            AdbDetection::Choose(_)
        ));
    }

    #[test]
    fn discovered_devices_pin_the_adb_transport_id_when_available() {
        let fake = FakeAdb {
            devices: vec![("board".into(), "device transport_id:7".into())],
            ..Default::default()
        };
        fake.identities
            .lock()
            .unwrap()
            .insert("7".into(), BOARD_BOOT.into());
        let fake = Arc::new(fake);
        let AdbDetection::Matched(device) = discover(fake.clone(), Some(BOARD_BOOT)).unwrap()
        else {
            panic!("matching board required")
        };
        assert_eq!(device.serial(), "board");
        assert_eq!(device.transport_id, Some(7));
        assert!(
            fake.requests
                .lock()
                .unwrap()
                .iter()
                .skip(1)
                .all(|args| args[0] == "-t" && args[1] == "7")
        );
    }

    #[test]
    fn a_restarted_or_replaced_device_is_rejected() {
        let fake = Arc::new(FakeAdb::default());
        let connection = fake.connection();
        assert!(connection.verify(&mut || false).is_ok());
        fake.identities
            .lock()
            .unwrap()
            .insert("board".into(), OTHER_BOOT.into());
        assert!(connection.verify(&mut || false).is_err());
    }

    #[test]
    fn monitor_recovery_rebinds_the_same_serial_after_boot_and_transport_change() {
        let fake = Arc::new(FakeAdb::default());
        let mut connection = fake.connection();
        connection.transport_id = Some(7);
        fake.identities
            .lock()
            .unwrap()
            .insert("board".into(), OTHER_BOOT.into());
        fake.requests.lock().unwrap().clear();
        let recovered = connection
            .reconnect_monitor(&AtomicBool::new(false))
            .unwrap();
        assert_eq!(recovered.serial(), "board");
        assert_eq!(recovered.boot_id(), Some(OTHER_BOOT));
        assert_eq!(recovered.transport_id, None);
        assert!(
            fake.requests
                .lock()
                .unwrap()
                .iter()
                .all(|args| args[0] == "-s" && args[1] == "board")
        );
        recovered
            .monitor_command(":", &AtomicBool::new(false))
            .unwrap();
        // A transfer that began before the reboot must still fail closed.
        assert_eq!(connection.boot_id(), Some(BOARD_BOOT));
        assert!(connection.verify(&mut || false).is_err());
    }

    #[test]
    fn cancelled_monitor_recovery_never_contacts_adb() {
        let fake = Arc::new(FakeAdb::default());
        assert!(
            fake.connection()
                .reconnect_monitor(&AtomicBool::new(true))
                .is_err()
        );
        assert!(fake.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn pty_only_boards_are_discovered_and_directory_bytes_survive_terminal_newlines() {
        use super::super::test_support::PtyOnlyAdb;
        let fake = Arc::new(PtyOnlyAdb::default());
        fake.inner.file("/设备\r\nname.txt", b"data");
        let AdbDetection::Matched(device) = discover(fake.clone(), Some(BOARD_BOOT)).unwrap()
        else {
            panic!("PTY board identity should match");
        };
        assert_eq!(device.boot_id(), Some(BOARD_BOOT));
        device.clone().verify(&mut || false).unwrap();
        let listing = device.list("/", &mut || false).unwrap();
        assert_eq!(listing.entries()[0].name(), "设备\r\nname.txt");
        assert_eq!(fake.rejected.load(Ordering::SeqCst), 1);
        assert_eq!(fake.allocated.load(Ordering::SeqCst), 3);
        fake.inner
            .identities
            .lock()
            .unwrap()
            .insert("board".into(), OTHER_BOOT.into());
        assert!(device.verify(&mut || false).is_err());
    }

    #[test]
    fn pty_compatibility_reports_missing_tools_and_never_replays_truncated_commands() {
        use super::super::test_support::PtyOnlyAdb;
        let missing = Arc::new(PtyOnlyAdb {
            missing_base64: true,
            ..Default::default()
        });
        assert!(
            missing
                .connection()
                .shell("cd /", &mut || false)
                .unwrap_err()
                .to_string()
                .contains("base64")
        );
        assert!(missing.inner.requests.lock().unwrap().is_empty());
        let corrupt = Arc::new(PtyOnlyAdb {
            truncated: true,
            ..Default::default()
        });
        assert!(corrupt.connection().shell("cd /", &mut || false).is_err());
        assert_eq!(corrupt.allocated.load(Ordering::SeqCst), 1);
        assert_eq!(corrupt.inner.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn unrelated_adb_failures_do_not_trigger_a_pty_retry() {
        use std::sync::atomic::AtomicUsize;
        struct Failed(AtomicUsize);
        impl Runner for Failed {
            fn run(
                &self,
                _: &[OsString],
                _: Duration,
                _: &mut dyn FnMut() -> bool,
            ) -> Result<Vec<u8>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                bail!("permission denied");
            }
        }
        let runner = Arc::new(Failed(AtomicUsize::new(0)));
        assert!(
            AdbConnection::test_connection(runner.clone())
                .shell("mkdir /test", &mut || false)
                .is_err()
        );
        assert_eq!(runner.0.load(Ordering::SeqCst), 1);
        assert!(requires_pty(
            "error: device only supports allocating a pty\r\n"
        ));
        assert!(!requires_pty("error: device offline"));
        assert!(!requires_pty(
            "permission denied: device only supports allocating a pty"
        ));
    }

    #[test]
    fn listing_preserves_literal_names_and_rejects_truncated_records() {
        let listing = parse_listing(
            b"SHELLLF_ADB_LIST\0/tmp\x0041ed 0 1\0folder\x0081a4 4 2\0a'b $HOME.txt\0END\0",
        )
        .unwrap();
        assert_eq!(listing.entries()[0].metadata().kind(), EntryKind::Directory);
        assert_eq!(listing.entries()[1].name(), "a'b $HOME.txt");
        assert!(parse_listing(b"SHELLLF_ADB_LIST\0/tmp\x0081a4 4 2\0file").is_err());
        assert!(parse_listing(b"SHELLLF_ADB_LIST\0/tmp\x0081a4 4 2\0../bad\0END\0").is_err());
        assert!(quote("bad\0path").is_err());
        assert_eq!(quote("a'b;$HOME").unwrap(), "'a'\\''b;$HOME'");
        let listing = parse_listing(b"SHELLLF_ADB_LIST\0/\0a1ff 0 1 d\0sdcard\0END\0").unwrap();
        assert_eq!(listing.entries()[0].metadata().kind(), EntryKind::Symlink);
        assert_eq!(
            listing.entries()[0].target_kind(),
            Some(EntryKind::Directory)
        );
    }

    #[test]
    fn shell_status_framing_does_not_depend_on_android_line_endings() {
        struct AndroidReplies {
            payload: Vec<u8>,
            status: u32,
        }
        impl Runner for AndroidReplies {
            fn run(
                &self,
                args: &[OsString],
                _: Duration,
                _: &mut dyn FnMut() -> bool,
            ) -> Result<Vec<u8>> {
                let script = args.last().unwrap().to_str().unwrap();
                let marker = script
                    .rsplit_once("printf '\\000")
                    .expect("binary status separator")
                    .1
                    .split("%s")
                    .next()
                    .unwrap();
                let mut output = self.payload.clone();
                output.extend_from_slice(format!("\0{marker}{}\r\n", self.status).as_bytes());
                Ok(output)
            }
        }
        let payload = b"SHELLLF_ADB_LIST\0/sdcard\0\x38\x31a4 4 2 -\0\xe6\x96\x87\xe4\xbb\xb6\r\nname.txt\0END\0";
        let device = AdbConnection::test_connection(Arc::new(AndroidReplies {
            payload: payload.to_vec(),
            status: 0,
        }));
        let output = device.shell("read-only command", &mut || false).unwrap();
        assert_eq!(output, payload);
        let listing = parse_listing(&output).unwrap();
        assert_eq!(listing.entries()[0].name(), "文件\r\nname.txt");
        let device = AdbConnection::test_connection(Arc::new(AndroidReplies {
            payload: b"Permission denied\r\n".to_vec(),
            status: 1,
        }));
        assert!(
            device
                .shell("read-only command", &mut || false)
                .unwrap_err()
                .to_string()
                .contains("Permission denied")
        );
    }

    #[test]
    fn subprocess_timeout_does_not_leave_a_background_command_running() {
        #[cfg(windows)]
        let (program, hello, endless, expected) = (
            PathBuf::from(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into())),
            vec!["/D".into(), "/C".into(), "echo hello".into()],
            vec![
                "/D".into(),
                "/C".into(),
                "for /L %G in (0,0,1) do @rem".into(),
            ],
            b"hello\r\n".as_slice(),
        );
        #[cfg(unix)]
        let (program, hello, endless, expected) = (
            PathBuf::from("sh"),
            vec!["-c".into(), "printf hello".into()],
            vec!["-c".into(), "while :; do :; done".into()],
            b"hello".as_slice(),
        );
        let runner = SystemRunner(program);
        assert_eq!(
            runner
                .run(&hello, Duration::from_secs(3), &mut || false)
                .unwrap(),
            expected
        );
        let started = Instant::now();
        assert!(
            runner
                .run(&endless, Duration::from_millis(50), &mut || false)
                .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cancelling_a_local_command_terminates_it_without_waiting_for_the_timeout() {
        #[cfg(windows)]
        let (program, args) = (
            PathBuf::from(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into())),
            vec!["/D", "/C", "for /L %G in (0,0,1) do @rem"],
        );
        #[cfg(unix)]
        let (program, args) = (PathBuf::from("sh"), vec!["-c", "while :; do :; done"]);
        let started = Instant::now();
        assert!(
            run_local_adb(program, &args, &mut || {
                started.elapsed() >= Duration::from_millis(100)
            })
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(run_local_adb(PathBuf::from("nonexistent-program"), &[], &mut || true).is_err());
    }

    struct MultiBoardRunner {
        devices_output: String,
        responses: std::collections::HashMap<String, String>,
        nonce_target: Option<(String, String)>,
        cleaned: std::sync::Mutex<Vec<String>>,
    }

    impl Runner for MultiBoardRunner {
        fn run(
            &self,
            args: &[OsString],
            _: Duration,
            _: &mut dyn FnMut() -> bool,
        ) -> Result<Vec<u8>> {
            if args.first().is_some_and(|a| a == "devices") {
                return Ok(self.devices_output.as_bytes().to_vec());
            }
            let target = args
                .get(1)
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            let script = args.last().and_then(|s| s.to_str()).unwrap_or_default();
            if script.contains(".shelllf_probe") && script.contains("rm -f") {
                self.cleaned.lock().unwrap().push(target);
                return Ok(Vec::new());
            }
            if script.contains(".shelllf_probe") {
                if let Some((expected_target, nonce)) = &self.nonce_target
                    && expected_target == &target
                {
                    return Ok(format!("{nonce}\n").into_bytes());
                }
                return Ok(Vec::new());
            }
            Ok(self
                .responses
                .get(&target)
                .cloned()
                .unwrap_or_default()
                .into_bytes())
        }
    }

    #[test]
    fn ubuntu_duplicate_default_serials_disambiguate_by_machine_and_hw_id_and_prefer_usb() {
        // Two Ubuntu boards sharing the same hardcoded USB gadget serial `20080411`
        // (addressed by transport_id 1 and 2) plus a TCP ADB alias for board 1.
        let runner = Arc::new(MultiBoardRunner {
            devices_output: concat!(
                "List of devices attached\n",
                "20080411 device transport_id:1 model:Ubuntu_A\n",
                "192.168.1.50:5555 device transport_id:2 model:Ubuntu_A\n",
                "20080411 device transport_id:3 model:Ubuntu_B\n",
            )
            .into(),
            responses: std::collections::HashMap::from([
                (
                    "1".into(),
                    format!(
                        "@@boot_id\n{BOARD_BOOT}\n@@machine_id\n11111111111111111111111111111111\n@@hw_serial\nsunxi_chipid : aabbccdd00112233\n"
                    ),
                ),
                (
                    "2".into(),
                    format!(
                        "@@boot_id\n{BOARD_BOOT}\n@@machine_id\n11111111111111111111111111111111\n@@hw_serial\nsunxi_chipid : aabbccdd00112233\n"
                    ),
                ),
                (
                    "3".into(),
                    format!(
                        "@@boot_id\n{OTHER_BOOT}\n@@machine_id\n22222222222222222222222222222222\n@@hw_serial\nsunxi_chipid : 9988776655443322\n"
                    ),
                ),
            ]),
            nonce_target: None,
            cleaned: std::sync::Mutex::default(),
        });

        // Board A has both USB (transport_id 1) and TCP (transport_id 2) -> auto-picks USB!
        let board_a = super::super::BoardIdentity {
            boot_id: None,
            machine_id: Some("11111111111111111111111111111111".into()),
            hardware_serial: Some("aabbccdd00112233".into()),
            adb_serial: Some("20080411".into()),
        };
        let AdbDetection::Matched(matched_a) =
            discover_with_identity(runner.clone(), &board_a).unwrap()
        else {
            panic!("expected USB match for board A");
        };
        assert_eq!(matched_a.serial(), "20080411");
        assert_eq!(matched_a.transport_id, Some(1));

        // Duplicate serial alone (without boot/machine/hw) must NOT falsely match!
        let serial_only = super::super::BoardIdentity {
            adb_serial: Some("20080411".into()),
            ..Default::default()
        };
        assert!(matches!(
            discover_with_identity(runner, &serial_only).unwrap(),
            AdbDetection::Choose(_)
        ));
    }

    #[test]
    fn android_without_boot_id_matches_unique_serialno_and_nonce_fallback_works() {
        let runner = Arc::new(MultiBoardRunner {
            devices_output: concat!(
                "List of devices attached\n",
                "R5CN90AAA device transport_id:10\n",
                "R5CN90BBB device transport_id:11\n",
            )
            .into(),
            responses: std::collections::HashMap::new(),
            nonce_target: Some(("11".into(), "shelllf-nonce-test".into())),
            cleaned: std::sync::Mutex::default(),
        });
        let android_serial = super::super::BoardIdentity {
            adb_serial: Some("R5CN90AAA".into()),
            ..Default::default()
        };
        let AdbDetection::Matched(matched) =
            discover_with_identity(runner.clone(), &android_serial).unwrap()
        else {
            panic!("expected Android ro.serialno match");
        };
        assert_eq!(matched.serial(), "R5CN90AAA");

        // When no identity factor is available, nonce challenge-response finds board 11 and cleans up.
        let AdbDetection::Choose(candidates) =
            discover_with_identity(runner.clone(), &super::super::BoardIdentity::default())
                .unwrap()
        else {
            panic!("expected candidate list");
        };
        let picked =
            AdbConnection::match_nonce(candidates, "shelllf-nonce-test", &AtomicBool::new(false))
                .expect("nonce should match transport_id 11");
        assert_eq!(picked.serial(), "R5CN90BBB");
        assert_eq!(runner.cleaned.lock().unwrap().as_slice(), ["11"]);
    }
}
