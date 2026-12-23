//! Direct Allwinner eMMC Secure Storage (`szbaijie_key`) inspection and writing
//! over ADB, Serial, and SSH without requiring a preinstalled board binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use shellrs_aw::secure_storage::{
    AUTH_KEY_LEN, DEFAULT_KEY_NAME, EmmcPartition, MAX_STORE_LEN, SECURE_STORAGE_BLOCK_SIZE,
    SECURE_STORAGE_START_BLOCK, STORE_OBJECT_SIZE, SecureStorageMap, SunxiSysInfo, chipid_to_uid,
    decode_store_object_block, decode_store_object_pair, encode_store_object_block,
    is_allwinner_device, is_invalid_key_placeholder, item_block_offset, normalize_platform,
    parse_sys_info, suggest_platform_from_model, verify_emmc_layout,
};
use subtle::ConstantTimeEq as _;
use zeroize::{Zeroize, Zeroizing};

use crate::host::{HostId, HostLogin};
use crate::ssh::{SshConnectionConfig, SshConnector, SshPrompts, hang_up, run_exec};

const AUTH_KEY_API_HTTPS: &str = "https://v.szbaijie.com/verification.php?pid=0000&vid=0000";
const AUTH_KEY_API_HTTP: &str = "http://v.szbaijie.com/verification.php?pid=0000&vid=0000";
const AUTH_KEY_API_TOKEN: &str = "2c93837d4970d01c921bfdc7ef316097";

const WRITE_PASSWORD_SALT: &[u8] = b"shelllf-aw-key-write-v1:";
/// Salted SHA-256 digest of the write authorization password.
const WRITE_PASSWORD_HASH: [u8; 32] = [
    0x70, 0x18, 0xfc, 0x01, 0x46, 0xa5, 0x92, 0x2f, 0x3a, 0x88, 0xe2, 0x4d, 0x7a, 0xff, 0x75, 0x5b,
    0x9a, 0xa8, 0x75, 0x36, 0xbd, 0xbf, 0x0e, 0x98, 0x8c, 0x12, 0x85, 0x6f, 0xf4, 0x5e, 0x17, 0xf2,
];

const ENABLE_PASSWORD_HASH: [u8; 32] = [
    0x4b, 0x33, 0x01, 0xd7, 0x8f, 0xa5, 0xee, 0xf2, 0x39, 0xec, 0xb6, 0x13, 0x64, 0x18, 0x34, 0xc9,
    0xdb, 0x3f, 0xa2, 0x10, 0x0c, 0xba, 0xa4, 0x21, 0x10, 0xaf, 0x44, 0x91, 0x57, 0x51, 0x43, 0x08,
];

/// Common UART baud rates offered when probing over a serial console.
pub const SERIAL_BAUD_RATES: &[u32] = &[115_200, 1_500_000, 921_600, 57_600, 9_600];

/// Common Allwinner platform presets offered as quick-fill chips in the UI.
/// Users can always type any custom `a...` / `t...` platform name freely.
pub const COMMON_PLATFORMS: &[&str] = &["a133", "a527", "t113", "t527"];

/// How a suggested auth-request platform name was obtained from a probe report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformOrigin {
    /// Directly reported as a valid `a...` / `t...` platform by `sys_info`.
    SysInfo,
    /// Conservatively guessed from the device model name; must be confirmed by user.
    ModelHint,
}

#[derive(Clone, Default)]
pub(crate) struct KeyWriteAccess(Arc<AtomicU8>);

impl KeyWriteAccess {
    const HIDDEN: u8 = 0;
    const LOCKED: u8 = 1;
    const UNLOCKED: u8 = 2;

    pub(crate) fn enabled(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::HIDDEN
    }

    pub(super) fn unlocked(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::UNLOCKED
    }

    pub(super) fn verify_enable_password(password: &str) -> bool {
        password_matches(
            password,
            b"shelllf-aw-key-enable-v1:",
            &ENABLE_PASSWORD_HASH,
        )
    }

    pub(super) fn unlock(&self, password: &str) -> bool {
        password_matches(password, WRITE_PASSWORD_SALT, &WRITE_PASSWORD_HASH)
            && self.transition(Self::LOCKED, Self::UNLOCKED)
    }

    fn transition(&self, from: u8, to: u8) -> bool {
        self.0
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.0.store(
            if enabled { Self::LOCKED } else { Self::HIDDEN },
            Ordering::Release,
        );
    }
}

fn password_matches(password: &str, salt: &[u8], expected: &[u8; 32]) -> bool {
    let digest: [u8; 32] = Sha256::new()
        .chain_update(salt)
        .chain_update(password.as_bytes())
        .finalize()
        .into();
    bool::from(digest.ct_eq(expected))
}

/// Connection channel used to reach a target board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyChannel {
    Adb,
    Serial,
    Ssh,
}

/// Saved SSH host summary passed into target discovery from `HostStore`.
#[derive(Clone, Debug)]
pub struct SshHostCandidate {
    pub id: HostId,
    pub name: String,
    pub endpoint: String,
    pub login: HostLogin,
}

/// Saved Serial host summary used to enrich detected COM/tty ports with their
/// configured name and baud rate.
#[derive(Clone, Debug)]
pub struct SerialHostHint {
    pub name: String,
    pub device: String,
    pub baud: u32,
}

/// Transport-specific connection target.
#[derive(Clone, Debug)]
pub enum TargetSpec {
    Adb {
        serial: String,
    },
    Serial {
        port: String,
        baud: u32,
    },
    Ssh {
        host_id: HostId,
        login: Box<HostLogin>,
    },
}

/// One selectable device in the Key Manager dialog.
#[derive(Clone, Debug)]
pub struct KeyTarget {
    pub id: String,
    pub channel: KeyChannel,
    pub label: String,
    pub detail: String,
    /// Quick pre-probe Allwinner hint (populated for ADB devices).
    pub allwinner_hint: Option<bool>,
    pub spec: TargetSpec,
}

/// Status of `szbaijie_key` inside eMMC Secure Storage.
#[derive(Clone, PartialEq, Eq)]
pub enum KeyStatus {
    Present {
        key: String,
        slot_index: usize,
        write_protected: bool,
    },
    /// An entry exists under `szbaijie_key`, but its payload is a known failure
    /// marker (such as `"faile"`), meaning no valid key has been burned.
    Invalid {
        value: String,
        slot_index: usize,
        write_protected: bool,
    },
    Absent,
    Unavailable(String),
}

impl std::fmt::Debug for KeyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Present { .. } => "Present",
            Self::Invalid { .. } => "Invalid",
            Self::Absent => "Absent",
            Self::Unavailable(_) => "Unavailable",
        })
    }
}

impl Drop for KeyStatus {
    fn drop(&mut self) {
        match self {
            Self::Present { key, .. } => key.zeroize(),
            Self::Invalid { value, .. } | Self::Unavailable(value) => value.zeroize(),
            Self::Absent => {}
        }
    }
}

/// Full result of probing a target device (requires no password).
#[derive(Clone, PartialEq, Eq)]
pub struct KeyProbeReport {
    pub target_label: String,
    pub channel: KeyChannel,
    pub is_allwinner: bool,
    pub model: Option<String>,
    pub hardware: Option<String>,
    pub board_platform: Option<String>,
    pub compatible: Option<String>,
    pub sys_info: SunxiSysInfo,
    pub emmc_device: Option<String>,
    pub emmc_layout_ok: bool,
    pub emmc_error: Option<String>,
    pub existing_items: Vec<String>,
    pub key_status: KeyStatus,
}

impl std::fmt::Debug for KeyProbeReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyProbeReport")
            .field("channel", &self.channel)
            .field("key_status", &self.key_status)
            .finish_non_exhaustive()
    }
}

impl KeyProbeReport {
    /// Whether this probed target is safe and eligible for writing `szbaijie_key`.
    pub fn can_write(&self) -> bool {
        self.is_allwinner
            && self.bound_uid().is_some()
            && self.emmc_device.is_some()
            && self.emmc_layout_ok
            && self.emmc_error.is_none()
            && !matches!(
                self.key_status,
                KeyStatus::Present {
                    write_protected: true,
                    ..
                } | KeyStatus::Invalid {
                    write_protected: true,
                    ..
                } | KeyStatus::Unavailable(_)
            )
    }

    pub(super) fn bound_uid(&self) -> Option<&str> {
        let chip = self.sys_info.chipid.as_deref()?;
        let uid = self.sys_info.uid.as_deref()?;
        (chipid_to_uid(chip)? == uid
            && !uid.bytes().all(|b| b == b'0')
            && !uid.bytes().all(|b| b.eq_ignore_ascii_case(&b'f')))
        .then_some(uid)
    }

    pub(super) fn same_device(&self, other: &Self) -> bool {
        self.bound_uid().is_some()
            && self.sys_info == other.sys_info
            && self.channel == other.channel
            && self.target_label == other.target_label
            && self.emmc_device == other.emmc_device
            && self.is_allwinner
            && other.is_allwinner
            && other.emmc_layout_ok
    }

    pub(super) fn matches_snapshot(&self, current: &Self) -> bool {
        self.can_write() && self == current
    }

    /// Best-effort candidate platform for pre-filling the editable UI field.
    pub fn suggested_platform(&self) -> Option<(String, PlatformOrigin)> {
        if let Some(norm) = &self.sys_info.platform_normalized {
            return Some((norm.clone(), PlatformOrigin::SysInfo));
        }
        for candidate in [
            self.model.as_deref(),
            self.board_platform.as_deref(),
            Some(self.target_label.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(suggested) = suggest_platform_from_model(candidate) {
                return Some((suggested, PlatformOrigin::ModelHint));
            }
        }
        None
    }
}

/// Where the key payload comes from during a write operation.
#[derive(Clone, PartialEq, Eq)]
pub enum KeyWriteSource {
    /// Fetch the 136-byte key from `v.szbaijie.com` on the PC using detected
    /// `sunxi_chipid` (UID) and platform (with optional user override).
    AutoFetch { platform_override: Option<String> },
    /// Write a manually supplied key string.
    Manual(String),
}

/// Result returned after writing and reading back `szbaijie_key`.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyWriteResult {
    pub written_key: String,
    pub report: KeyProbeReport,
}

impl std::fmt::Debug for KeyWriteResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyWriteResult")
            .field("report", &self.report)
            .finish_non_exhaustive()
    }
}

impl Drop for KeyWriteSource {
    fn drop(&mut self) {
        if let Self::Manual(key) = self {
            key.zeroize();
        }
    }
}

pub(super) fn valid_manual_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_STORE_LEN
        && !key.contains('\0')
        && !is_invalid_key_placeholder(key)
}

/// Backend abstraction for device discovery, probing, and writing so UI tests
/// can inject deterministic fakes.
pub trait KeyService: Send + Sync {
    fn discover(
        &self,
        channel: KeyChannel,
        ssh_hosts: &[SshHostCandidate],
        serial_hints: &[SerialHostHint],
    ) -> Result<Vec<KeyTarget>, String>;

    fn probe(&self, target: &KeyTarget) -> Result<KeyProbeReport, String>;

    /// Resolve the exact bytes for review without writing anything to the board.
    fn fetch_key(&self, _platform: &str, _uid: &str) -> Result<String, String> {
        Err(crate::i18n::t!("flash_keys.fetch_failed").to_string())
    }

    /// Commit only the reviewed bytes to the board whose state was reviewed.
    fn write_checked(
        &self,
        target: &KeyTarget,
        expected: &KeyProbeReport,
        key: &str,
    ) -> Result<KeyWriteResult, String> {
        if !expected.matches_snapshot(&self.probe(target)?) {
            return Err(crate::i18n::t!("flash_keys.changed").to_string());
        }
        self.write(target, &KeyWriteSource::Manual(key.to_owned()))
    }

    fn write(&self, target: &KeyTarget, source: &KeyWriteSource) -> Result<KeyWriteResult, String>;
}

/// Production [`KeyService`] backed by real ADB, Serial, SSH, and HTTP.
pub struct SystemKeyService {
    ssh_connector: Option<SshConnector>,
    access: KeyWriteAccess,
}

impl SystemKeyService {
    pub(crate) fn new(ssh_connector: Option<SshConnector>, access: KeyWriteAccess) -> Self {
        Self {
            ssh_connector,
            access,
        }
    }
}

impl KeyService for SystemKeyService {
    fn discover(
        &self,
        channel: KeyChannel,
        ssh_hosts: &[SshHostCandidate],
        serial_hints: &[SerialHostHint],
    ) -> Result<Vec<KeyTarget>, String> {
        match channel {
            KeyChannel::Adb => discover_adb_targets(),
            KeyChannel::Serial => Ok(discover_serial_targets(serial_hints)),
            KeyChannel::Ssh => Ok(discover_ssh_targets(ssh_hosts)),
        }
    }

    fn probe(&self, target: &KeyTarget) -> Result<KeyProbeReport, String> {
        let mut session = open_session(target, self.ssh_connector.as_ref())?;
        probe_with_session(target, session.as_mut())
    }

    fn fetch_key(&self, platform: &str, uid: &str) -> Result<String, String> {
        if !self.access.unlocked() {
            return Err(crate::i18n::t!("flashing.key.unlock_required").to_string());
        }
        fetch_auth_key_from_server(platform, uid)
    }

    fn write_checked(
        &self,
        target: &KeyTarget,
        expected: &KeyProbeReport,
        key: &str,
    ) -> Result<KeyWriteResult, String> {
        if !self.access.unlocked() {
            return Err(crate::i18n::t!("flashing.key.unlock_required").to_string());
        }
        let mut session = open_session(target, self.ssh_connector.as_ref())?;
        write_with_session(
            target,
            &KeyWriteSource::Manual(key.to_owned()),
            session.as_mut(),
            Some(expected),
            fetch_auth_key_from_server,
        )
    }

    fn write(&self, target: &KeyTarget, source: &KeyWriteSource) -> Result<KeyWriteResult, String> {
        if !self.access.unlocked() {
            return Err(crate::i18n::t!("flashing.key.unlock_required").to_string());
        }
        let mut session = open_session(target, self.ssh_connector.as_ref())?;
        write_with_session(
            target,
            source,
            session.as_mut(),
            None,
            fetch_auth_key_from_server,
        )
    }
}

/// Shared handle used by UI dialogs.
pub type SharedKeyService = Arc<dyn KeyService>;

// ---------------------------------------------------------------------------
// Target discovery
// ---------------------------------------------------------------------------

fn discover_adb_targets() -> Result<Vec<KeyTarget>, String> {
    let program =
        crate::adb::find_adb().ok_or_else(|| crate::i18n::t!("adb.missing").to_string())?;
    let raw = crate::adb::run_usb_adb(program.clone(), &["devices", "-l"], &mut || false)
        .map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&raw);
    let mut targets = parse_adb_devices_list(&text);
    // Quick Allwinner pre-check per connected ADB device so multiple devices are
    // clearly distinguished before the user even clicks Probe.
    for target in &mut targets {
        if let TargetSpec::Adb { serial } = &target.spec {
            let hint = quick_probe_adb_allwinner(&program, serial);
            target.allwinner_hint = hint.0;
            if let Some(extra) = hint.1
                && !extra.is_empty()
            {
                if target.detail.is_empty() {
                    target.detail = extra;
                } else {
                    target.detail = format!("{} · {}", target.detail, extra);
                }
            }
        }
    }
    Ok(targets)
}

fn parse_adb_devices_list(output: &str) -> Vec<KeyTarget> {
    let mut targets = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state != "device" {
            continue;
        }
        let mut model = None;
        let mut device_name = None;
        let mut product = None;
        for field in parts {
            if let Some(value) = field.strip_prefix("model:") {
                model = Some(value.replace('_', " "));
            } else if let Some(value) = field.strip_prefix("device:") {
                device_name = Some(value.to_owned());
            } else if let Some(value) = field.strip_prefix("product:") {
                product = Some(value.to_owned());
            }
        }
        let title = model.or(device_name).or(product).filter(|v| !v.is_empty());
        let label = match title {
            Some(name) => format!("{name} ({serial})"),
            None => serial.to_owned(),
        };
        let detail = if serial.contains(':') {
            "网络 ADB".to_owned()
        } else {
            "USB ADB".to_owned()
        };
        targets.push(KeyTarget {
            id: format!("adb:{serial}"),
            channel: KeyChannel::Adb,
            label,
            detail,
            allwinner_hint: None,
            spec: TargetSpec::Adb {
                serial: serial.to_owned(),
            },
        });
    }
    targets
}

fn quick_probe_adb_allwinner(program: &Path, serial: &str) -> (Option<bool>, Option<String>) {
    let script = "hw=$(getprop ro.hardware 2>/dev/null); pl=$(getprop ro.board.platform 2>/dev/null); si=0; [ -e /sys/class/sunxi_info/sys_info ] && si=1; printf '%s|%s|%s\\n' \"$hw\" \"$pl\" \"$si\"";
    let Ok(out) = crate::adb::run_usb_adb(
        program.to_path_buf(),
        &["-s", serial, "shell", script],
        &mut || false,
    ) else {
        return (None, None);
    };
    let line = String::from_utf8_lossy(&out);
    let line = line.lines().rev().find(|l| l.contains('|')).unwrap_or("");
    let mut cols = line.split('|');
    let hw = cols.next().unwrap_or("").trim();
    let pl = cols.next().unwrap_or("").trim();
    let has_sys_info = cols.next().unwrap_or("").trim() == "1";
    let info = if has_sys_info {
        SunxiSysInfo {
            platform_raw: Some("sunxi".into()),
            ..SunxiSysInfo::default()
        }
    } else {
        SunxiSysInfo::default()
    };
    let is_aw = is_allwinner_device(&info, "", hw, pl);
    let tag = if !pl.is_empty() {
        Some(pl.to_owned())
    } else if !hw.is_empty() {
        Some(hw.to_owned())
    } else {
        None
    };
    (Some(is_aw), tag)
}

fn discover_serial_targets(hints: &[SerialHostHint]) -> Vec<KeyTarget> {
    let ports = crate::serial::available_ports();
    ports
        .into_iter()
        .map(|port| {
            let hint = hints
                .iter()
                .find(|candidate| candidate.device.eq_ignore_ascii_case(&port));
            let baud = hint.map_or(115_200, |h| h.baud);
            let label = match hint {
                Some(h) if !h.name.is_empty() => format!("{} ({})", h.name, port),
                _ => port.clone(),
            };
            KeyTarget {
                id: format!("serial:{port}"),
                channel: KeyChannel::Serial,
                label,
                detail: format!("串口 · {baud} bps"),
                allwinner_hint: None,
                spec: TargetSpec::Serial { port, baud },
            }
        })
        .collect()
}

fn discover_ssh_targets(hosts: &[SshHostCandidate]) -> Vec<KeyTarget> {
    hosts
        .iter()
        .map(|host| KeyTarget {
            id: format!("ssh:{}", host.id.0),
            channel: KeyChannel::Ssh,
            label: format!("{} ({})", host.name, host.endpoint),
            detail: "SSH 主机".to_owned(),
            allwinner_hint: None,
            spec: TargetSpec::Ssh {
                host_id: host.id,
                login: Box::new(host.login.clone()),
            },
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Remote shell transport abstraction (ADB / Serial / SSH)
// ---------------------------------------------------------------------------

trait ShellSession {
    fn run_privileged(&mut self, script: &str, timeout: Duration) -> Result<String, String>;
    fn write_base64_file(
        &mut self,
        remote_path: &str,
        b64: &str,
        timeout: Duration,
    ) -> Result<(), String>;
}

fn open_session(
    target: &KeyTarget,
    ssh_connector: Option<&SshConnector>,
) -> Result<Box<dyn ShellSession>, String> {
    match &target.spec {
        TargetSpec::Adb { serial } => {
            let program =
                crate::adb::find_adb().ok_or_else(|| crate::i18n::t!("adb.missing").to_string())?;
            Ok(Box::new(AdbShellSession {
                program,
                serial: serial.clone(),
            }))
        }
        TargetSpec::Serial { port, baud } => Ok(Box::new(SerialShellSession::open(port, *baud)?)),
        TargetSpec::Ssh { login, .. } => {
            let connector =
                ssh_connector.ok_or_else(|| "当前环境未初始化 SSH 连接器。".to_string())?;
            Ok(Box::new(SshShellSession::connect(connector, login)?))
        }
    }
}

fn shell_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn wrap_privileged(script: &str) -> String {
    let inner = shell_quote(script);
    format!(
        "shelllf_script={inner}; if [ \"$(id -u)\" = \"0\" ]; then sh -c \"$shelllf_script\"; elif su 0 id >/dev/null 2>&1; then su 0 sh -c \"$shelllf_script\"; else su -c \"$shelllf_script\"; fi"
    )
}

fn create_secure_temp_script(quoted_path: &str) -> String {
    format!("umask 077; rm -f {quoted_path} && : > {quoted_path} && chmod 600 {quoted_path}")
}

struct AdbShellSession {
    program: PathBuf,
    serial: String,
}

impl ShellSession for AdbShellSession {
    fn run_privileged(&mut self, script: &str, _timeout: Duration) -> Result<String, String> {
        let wrapped = wrap_privileged(script);
        let output = crate::adb::run_usb_adb(
            self.program.clone(),
            &["-s", &self.serial, "shell", &wrapped],
            &mut || false,
        )
        .map_err(|error| format!("ADB 命令执行失败: {error}"))?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn write_base64_file(
        &mut self,
        remote_path: &str,
        b64: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let quoted_path = shell_quote(remote_path);
        self.run_privileged(&create_secure_temp_script(&quoted_path), timeout)?;
        for chunk in b64.as_bytes().chunks(1024) {
            let text = std::str::from_utf8(chunk).unwrap_or("");
            let cmd = format!("printf '%s' {} >> {quoted_path}", shell_quote(text));
            self.run_privileged(&cmd, timeout)?;
        }
        Ok(())
    }
}

struct SshShellSession {
    runtime: tokio::runtime::Runtime,
    handle: Option<crate::ssh::SshHandle>,
    _shutdown: tokio::sync::watch::Sender<bool>,
}

impl SshShellSession {
    fn connect(connector: &SshConnector, login: &HostLogin) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("无法初始化 SSH 运行时: {error}"))?;
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let prompts = Arc::new(SshPrompts::new(Arc::new(|_| false), receiver).non_interactive());
        let config = SshConnectionConfig::from(login);
        let (handle, _) = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(8), connector.connect(&config, prompts))
                .await
                .map_err(|_| {
                    "SSH 连接超时（请先确认主机可达，或先在终端中信任主机密钥并保存凭据）。"
                        .to_string()
                })?
                .map_err(|error| crate::ssh::describe_login_error(&error))
        })?;
        Ok(Self {
            runtime,
            handle: Some(handle),
            _shutdown: shutdown,
        })
    }
}

impl Drop for SshShellSession {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.runtime.block_on(hang_up(handle, "aw-key-manager"));
        }
    }
}

impl ShellSession for SshShellSession {
    fn run_privileged(&mut self, script: &str, timeout: Duration) -> Result<String, String> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| "SSH 会话已关闭".to_string())?;
        let wrapped = wrap_privileged(script);
        let output = self
            .runtime
            .block_on(run_exec(handle, &wrapped, 1024 * 1024, timeout))
            .map_err(|error| format!("SSH 执行失败: {error}"))?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn write_base64_file(
        &mut self,
        remote_path: &str,
        b64: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let quoted_path = shell_quote(remote_path);
        self.run_privileged(&create_secure_temp_script(&quoted_path), timeout)?;
        for chunk in b64.as_bytes().chunks(1536) {
            let text = std::str::from_utf8(chunk).unwrap_or("");
            let cmd = format!("printf '%s' {} >> {quoted_path}", shell_quote(text));
            self.run_privileged(&cmd, timeout)?;
        }
        Ok(())
    }
}

struct SerialShellSession {
    port: serial2::SerialPort,
}

impl SerialShellSession {
    fn open(device: &str, baud: u32) -> Result<Self, String> {
        let mut port = serial2::SerialPort::open(device, baud).map_err(|error| {
            format!("无法打开串口 {device} ({baud} bps): {error}（如终端正在占用该串口，请先断开）")
        })?;
        let _ = port.set_read_timeout(Duration::from_millis(120));
        let _ = port.set_write_timeout(Duration::from_secs(5));
        let mut session = Self { port };
        // Wake console and drain any pending boot/dmesg output.
        let _ = session.port.write_all(b"\r\n");
        let _ = session.port.flush();
        let initial = session.drain_for(Duration::from_millis(260));
        let trimmed = initial.trim_end();
        if trimmed.ends_with("login:") || trimmed.ends_with("Password:") {
            return Err(
                "串口当前停留在系统登录提示（login/Password），请先在串口终端登录后关闭终端再试，或改用 ADB / SSH。"
                    .into(),
            );
        }
        Ok(session)
    }

    fn drain_for(&mut self, duration: Duration) -> String {
        let deadline = Instant::now() + duration;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while Instant::now() < deadline {
            match self.port.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if !buf.is_empty() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn exec_raw(&mut self, command: &str, timeout: Duration) -> Result<String, String> {
        let token = format!("{:08x}", rand::random::<u32>());
        let begin = format!("__SLF_B_{token}__");
        let end = format!("__SLF_E_{token}__");
        // Split markers with empty single-quotes so the echoed input line never
        // matches the actual output markers.
        let line = format!(
            "printf '\\n__SLF_B_''{token}''__\\n'; ( {command} ); printf '\\n__SLF_E_''{token}''__\\n'\n"
        );
        self.port
            .write_all(line.as_bytes())
            .map_err(|error| format!("串口写入失败: {error}"))?;
        let _ = self.port.flush();

        let deadline = Instant::now() + timeout;
        let mut captured = String::new();
        let mut buf = [0u8; 2048];
        while Instant::now() < deadline {
            match self.port.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    captured.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if let Some(body) = extract_between_markers(&captured, &begin, &end) {
                        return Ok(body);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(format!("串口读取失败: {error}")),
            }
        }
        if captured.contains("login:") || captured.contains("Password:") {
            return Err("串口等待登录认证，请先登录后再试，或改用 ADB / SSH。".into());
        }
        Err("串口等待命令响应超时（请确认波特率正确且板子已进入 shell 提示符）。".into())
    }
}

impl ShellSession for SerialShellSession {
    fn run_privileged(&mut self, script: &str, timeout: Duration) -> Result<String, String> {
        let wrapped = wrap_privileged(script);
        self.exec_raw(&wrapped, timeout)
    }

    fn write_base64_file(
        &mut self,
        remote_path: &str,
        b64: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let quoted_path = shell_quote(remote_path);
        self.run_privileged(&create_secure_temp_script(&quoted_path), timeout)?;
        // Small paced chunks avoid UART RX FIFO overflow at 115200 bps.
        for chunk in b64.as_bytes().chunks(96) {
            let text = std::str::from_utf8(chunk).unwrap_or("");
            let cmd = format!("printf '%s' {} >> {quoted_path}", shell_quote(text));
            self.run_privileged(&cmd, timeout)?;
        }
        Ok(())
    }
}

fn extract_between_markers(text: &str, begin: &str, end: &str) -> Option<String> {
    let start = text.find(begin)?;
    let rest = &text[start + begin.len()..];
    let stop = rest.find(end)?;
    Some(rest[..stop].trim_matches(['\r', '\n']).to_owned())
}

// ---------------------------------------------------------------------------
// Core Secure Storage probe / fetch / write workflow
// ---------------------------------------------------------------------------

const PROBE_SCRIPT: &str = r#"
printf '==ID==\n'; id -u 2>/dev/null
printf '==SYSINFO==\n'; cat /sys/class/sunxi_info/sys_info 2>/dev/null
printf '==COMPAT==\n'; tr '\0' ' ' < /proc/device-tree/compatible 2>/dev/null; printf '\n'
printf '==PROPS==\n'
printf 'hw=%s\n' "$(getprop ro.hardware 2>/dev/null)"
printf 'pl=%s\n' "$(getprop ro.board.platform 2>/dev/null)"
printf 'model=%s\n' "$(getprop ro.product.model 2>/dev/null)"
printf '==EMMC==\n'
emmc_dev=""
emmc_count=0
ufs_dev=""
case " $(tr '\0' ' ' < /proc/cmdline 2>/dev/null) " in
  *" boot_type=8 "*|*" root=/dev/sda"*|*" root=/dev/block/sda"*)
    if [ -b /dev/block/sda ]; then
      ufs_dev="/dev/block/sda"
    elif [ -b /dev/sda ]; then
      ufs_dev="/dev/sda"
    fi
    ;;
esac
for d in /sys/block/mmcblk*; do
  [ -d "$d" ] || continue
  b="${d##*/}"
  case "$b" in
    *boot*|*rpmb*|*p*) continue ;;
  esac
  t="$(cat "$d/device/type" 2>/dev/null)"
  [ "$t" = "MMC" ] || continue
  emmc_count=$((emmc_count + 1))
  dev=""
  if [ -b "/dev/$b" ]; then
    dev="/dev/$b"
  elif [ -b "/dev/block/$b" ]; then
    dev="/dev/block/$b"
  fi
  printf 'DISK:%s:%s\n' "$b" "$dev"
  emmc_dev="$dev"
  for p in "$d/${b}p"*; do
    [ -d "$p" ] || continue
    pn="${p##*/}"
    st="$(cat "$p/start" 2>/dev/null)"
    sz="$(cat "$p/size" 2>/dev/null)"
    printf 'PART:%s:%s:%s\n' "$pn" "$st" "$sz"
  done
done
printf 'COUNT:%d\n' "$emmc_count"
[ -n "$ufs_dev" ] && printf 'UFS:%s\n' "$ufs_dev"
read_dev=""
if [ "$emmc_count" = "1" ] && [ -n "$emmc_dev" ]; then
  read_dev="$emmc_dev"
elif [ "$emmc_count" = "0" ] && [ -n "$ufs_dev" ]; then
  read_dev="$ufs_dev"
fi
if [ -n "$read_dev" ]; then
  if command -v base64 >/dev/null 2>&1; then
    printf '==MAP_B64==\n'
    dd if="$read_dev" bs=4096 skip=1536 count=2 2>/dev/null | base64
  else
    printf '==MAP_HEX==\n'
    dd if="$read_dev" bs=4096 skip=1536 count=2 2>/dev/null | od -An -tx1
  fi
fi
printf '==END==\n'
"#;

fn read_item_script(emmc_dev: &str, block_offset: u64) -> String {
    let quoted = shell_quote(emmc_dev);
    format!(
        "if command -v base64 >/dev/null 2>&1; then printf '==OBJ_B64==\\n'; dd if={quoted} bs=4096 skip={block_offset} count=2 2>/dev/null | base64; else printf '==OBJ_HEX==\\n'; dd if={quoted} bs=4096 skip={block_offset} count=2 2>/dev/null | od -An -tx1; fi; printf '==END==\\n'"
    )
}

const NAND_READER: &str = include_str!("nand_key_reader.py");

fn read_nand_key_script() -> String {
    format!(
        concat!(
            "command -v python3 >/dev/null 2>&1 || {{ echo 'NAND_ERR:no_python'; echo '==NAND_END=='; exit 0; }}; ",
            "python3 - <<'__SHELLLF_NAND__'\n{}\n__SHELLLF_NAND__\n"
        ),
        NAND_READER
    )
}

#[derive(Default)]
struct ParsedNand {
    device: Option<String>,
    map_bytes: Option<Vec<u8>>,
    object_bytes: Option<Vec<u8>>,
    error: Option<String>,
}

fn parse_nand_output(raw: &str) -> Result<ParsedNand, String> {
    let mut parsed = ParsedNand::default();
    let mut section = "";
    let mut map_b64 = String::new();
    let mut object_b64 = String::new();
    for line in raw.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("NAND_DEV:") {
            parsed.device = non_empty(value);
            continue;
        }
        if let Some(value) = line.strip_prefix("NAND_ERR:") {
            parsed.error = non_empty(value);
            continue;
        }
        match line {
            "==NMAP_B64==" => {
                section = "map";
                continue;
            }
            "==NOBJ_B64==" => {
                section = "object";
                continue;
            }
            "==NAND_END==" => {
                section = "";
                continue;
            }
            _ => {}
        }
        match section {
            "map" => map_b64.push_str(line),
            "object" => object_b64.push_str(line),
            _ => {}
        }
    }
    if !map_b64.is_empty() {
        parsed.map_bytes = Some(decode_clean_base64(&map_b64)?);
    }
    if !object_b64.is_empty() {
        parsed.object_bytes = Some(decode_clean_base64(&object_b64)?);
    }
    Ok(parsed)
}

fn classify_store_object(
    obj: &shellrs_aw::secure_storage::StoreObject,
    slot_index: usize,
) -> KeyStatus {
    match obj.text() {
        Some(text) if !text.trim().is_empty() => {
            let trimmed = text.trim();
            if is_invalid_key_placeholder(trimmed) {
                KeyStatus::Invalid {
                    value: trimmed.to_owned(),
                    slot_index,
                    write_protected: obj.is_write_protected(),
                }
            } else {
                KeyStatus::Present {
                    key: text,
                    slot_index,
                    write_protected: obj.is_write_protected(),
                }
            }
        }
        _ => KeyStatus::Unavailable("秘钥项存在但内容为空或非 UTF-8。".into()),
    }
}

fn classify_nand_read(parsed: ParsedNand) -> (Vec<String>, KeyStatus) {
    let Some(map_bytes) = parsed.map_bytes else {
        let reason = parsed.error.unwrap_or_else(|| "no_output".into());
        let message = if reason == "no_python" {
            "目标机缺少 python3，无法通过厂商接口读取 NAND 秘钥。".to_string()
        } else if reason == "no_device" {
            "未找到支持厂商安全存储接口的 NAND 设备。".to_string()
        } else {
            format!("NAND 安全存储读取失败（{reason}）。")
        };
        return (Vec::new(), KeyStatus::Unavailable(message));
    };
    let map = match SecureStorageMap::decode_nand(&map_bytes) {
        Ok(map) => map,
        Err(error) => {
            return (
                Vec::new(),
                KeyStatus::Unavailable(format!("NAND Secure Storage 索引表解析失败: {error}")),
            );
        }
    };
    let items: Vec<String> = map
        .entries()
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    let Some(entry) = map.find(DEFAULT_KEY_NAME) else {
        return (items, KeyStatus::Absent);
    };
    if item_block_offset(entry.index).is_err() {
        return (
            items,
            KeyStatus::Unavailable("NAND 秘钥槽位索引超出范围。".into()),
        );
    }
    if let Some(error) = parsed.error {
        return (
            items,
            KeyStatus::Unavailable(format!("NAND 秘钥对象读取失败（{error}）。")),
        );
    }
    let Some(object_bytes) = parsed.object_bytes else {
        return (
            items,
            KeyStatus::Unavailable("未能读取 NAND 秘钥块。".into()),
        );
    };
    if object_bytes.len() != SECURE_STORAGE_BLOCK_SIZE {
        return (
            items,
            KeyStatus::Unavailable("读取 NAND 秘钥块长度不足 4 KiB。".into()),
        );
    }
    match decode_store_object_block(&object_bytes) {
        Ok(obj) if obj.name != DEFAULT_KEY_NAME => (
            items,
            KeyStatus::Unavailable(crate::i18n::t!("flash_keys.changed").to_string()),
        ),
        Ok(obj) => (items, classify_store_object(&obj, entry.index)),
        Err(error) => (
            items,
            KeyStatus::Unavailable(format!("NAND 秘钥项校验失败: {error}")),
        ),
    }
}

fn probe_with_session(
    target: &KeyTarget,
    session: &mut dyn ShellSession,
) -> Result<KeyProbeReport, String> {
    let raw = session.run_privileged(PROBE_SCRIPT, Duration::from_secs(12))?;
    let parsed = parse_probe_output(&raw)?;

    let sys_info = parse_sys_info(&parsed.sys_info);
    let is_allwinner = is_allwinner_device(
        &sys_info,
        &parsed.compat,
        &parsed.hardware,
        &parsed.board_platform,
    );

    if !is_allwinner {
        return Ok(KeyProbeReport {
            target_label: target.label.clone(),
            channel: target.channel,
            is_allwinner: false,
            model: non_empty(&parsed.model),
            hardware: non_empty(&parsed.hardware),
            board_platform: non_empty(&parsed.board_platform),
            compatible: non_empty(&parsed.compat),
            sys_info,
            emmc_device: parsed.emmc_device,
            emmc_layout_ok: false,
            emmc_error: Some("目标设备不是全志平台，已禁止秘钥写入。".into()),
            existing_items: Vec::new(),
            key_status: KeyStatus::Unavailable("非全志设备，不读取全志 Secure Storage。".into()),
        });
    }

    if parsed.uid_num.as_deref() != Some("0") {
        return Ok(KeyProbeReport {
            target_label: target.label.clone(),
            channel: target.channel,
            is_allwinner: true,
            model: non_empty(&parsed.model),
            hardware: non_empty(&parsed.hardware),
            board_platform: non_empty(&parsed.board_platform),
            compatible: non_empty(&parsed.compat),
            sys_info,
            emmc_device: parsed.emmc_device,
            emmc_layout_ok: false,
            emmc_error: Some("未能获取 root/su 权限，无法直接读取存储设备。".into()),
            existing_items: Vec::new(),
            key_status: KeyStatus::Unavailable("需要 root 或 su 权限读取 Secure Storage。".into()),
        });
    }

    let (emmc_device, emmc_layout_ok, mut emmc_error) = if parsed.emmc_count == 0 {
        (
            None,
            false,
            Some("未检测到 eMMC 存储设备（仅支持 eMMC，不支持 SD 卡回退）。".into()),
        )
    } else if parsed.emmc_count > 1 {
        (
            None,
            false,
            Some(format!(
                "检测到 {} 个 eMMC 设备，无法唯一确定写入目标。",
                parsed.emmc_count
            )),
        )
    } else if parsed.emmc_device.is_none() {
        (
            None,
            false,
            Some("检测到 eMMC 但未找到对应的 /dev/mmcblk* 块设备节点。".into()),
        )
    } else {
        match verify_emmc_layout(&parsed.partitions) {
            Ok(()) => (parsed.emmc_device.clone(), true, None),
            Err(error) => (parsed.emmc_device.clone(), false, Some(error)),
        }
    };
    let ufs_device = if parsed.emmc_count == 0 {
        parsed.ufs_device.clone()
    } else {
        None
    };
    if let Some(dev) = &ufs_device {
        emmc_error = Some(format!(
            "检测到 UFS 存储（{dev}），当前仅支持读取秘钥，不支持写入。"
        ));
    }
    let storage_device = emmc_device.as_deref().or(ufs_device.as_deref());
    let (existing_items, key_status) = if let Some(dev) = storage_device {
        match &parsed.map_bytes {
            Some(map_bytes) if map_bytes.len() == SECURE_STORAGE_BLOCK_SIZE * 2 => {
                match SecureStorageMap::decode_pair(
                    &map_bytes[..SECURE_STORAGE_BLOCK_SIZE],
                    &map_bytes[SECURE_STORAGE_BLOCK_SIZE..],
                ) {
                    Ok(map) => {
                        let items: Vec<String> =
                            map.entries().iter().map(|e| e.name.clone()).collect();
                        if let Some(entry) = map.find(DEFAULT_KEY_NAME) {
                            let block_off = item_block_offset(entry.index)?;
                            let obj_raw = session.run_privileged(
                                &read_item_script(dev, block_off),
                                Duration::from_secs(12),
                            )?;
                            let obj_bytes = parse_object_bytes(&obj_raw)?;
                            if obj_bytes.len() != SECURE_STORAGE_BLOCK_SIZE * 2 {
                                (
                                    items,
                                    KeyStatus::Unavailable("读取秘钥块长度不足 8 KiB。".into()),
                                )
                            } else {
                                match decode_store_object_pair(
                                    &obj_bytes[..SECURE_STORAGE_BLOCK_SIZE],
                                    &obj_bytes[SECURE_STORAGE_BLOCK_SIZE..],
                                ) {
                                    Ok(obj) if obj.name != DEFAULT_KEY_NAME => (
                                        items,
                                        KeyStatus::Unavailable(
                                            crate::i18n::t!("flash_keys.changed").to_string(),
                                        ),
                                    ),
                                    Ok(obj) => (items, classify_store_object(&obj, entry.index)),
                                    Err(error) => (
                                        items,
                                        KeyStatus::Unavailable(format!("秘钥项校验失败: {error}")),
                                    ),
                                }
                            }
                        } else {
                            (items, KeyStatus::Absent)
                        }
                    }
                    Err(error) => (
                        Vec::new(),
                        KeyStatus::Unavailable(format!("Secure Storage 索引表解析失败: {error}")),
                    ),
                }
            }
            _ => (
                Vec::new(),
                KeyStatus::Unavailable(
                    "未能读取 6 MiB Secure Storage 区域（请确认 root 权限和存储类型）。".into(),
                ),
            ),
        }
    } else if parsed.emmc_count == 0 {
        let (items, status) = match session
            .run_privileged(&read_nand_key_script(), Duration::from_secs(12))
            .and_then(|raw| parse_nand_output(&raw))
        {
            Ok(nand) => classify_nand_read(nand),
            Err(error) => (
                Vec::new(),
                KeyStatus::Unavailable(format!("NAND Secure Storage 读取失败: {error}")),
            ),
        };
        emmc_error = Some("当前仅支持写入 eMMC；UFS 和 NAND 仅支持读取秘钥。".into());
        (items, status)
    } else {
        (
            Vec::new(),
            KeyStatus::Unavailable(
                emmc_error
                    .clone()
                    .unwrap_or_else(|| "未找到可用于读取的存储设备。".into()),
            ),
        )
    };

    Ok(KeyProbeReport {
        target_label: target.label.clone(),
        channel: target.channel,
        is_allwinner: true,
        model: non_empty(&parsed.model),
        hardware: non_empty(&parsed.hardware),
        board_platform: non_empty(&parsed.board_platform),
        compatible: non_empty(&parsed.compat),
        sys_info,
        emmc_device,
        emmc_layout_ok,
        emmc_error,
        existing_items,
        key_status,
    })
}

fn write_with_session<F>(
    target: &KeyTarget,
    source: &KeyWriteSource,
    session: &mut dyn ShellSession,
    expected: Option<&KeyProbeReport>,
    fetch_key: F,
) -> Result<KeyWriteResult, String>
where
    F: Fn(&str, &str) -> Result<String, String>,
{
    let initial = probe_with_session(target, session)?;
    if !initial.is_allwinner {
        return Err("目标设备不是全志设备，已拒绝写入。".into());
    }
    if !initial.emmc_layout_ok {
        return Err(initial.emmc_error.unwrap_or_else(|| {
            "eMMC 分区布局与 6 MiB Secure Storage 存在冲突，已拒绝写入。".into()
        }));
    }
    if matches!(
        initial.key_status,
        KeyStatus::Present {
            write_protected: true,
            ..
        } | KeyStatus::Invalid {
            write_protected: true,
            ..
        }
    ) {
        return Err("当前设备中的 szbaijie_key 已设置写保护，拒绝覆盖。".into());
    }
    if !initial.can_write() || expected.is_some_and(|previous| !previous.matches_snapshot(&initial))
    {
        return Err(crate::i18n::t!("flash_keys.changed").to_string());
    }
    let chip = initial.sys_info.chipid.as_deref().expect("checked chip ID");
    let emmc_dev = initial
        .emmc_device
        .as_deref()
        .ok_or_else(|| "未检测到可用的 eMMC 设备节点。".to_string())?;

    let key_text = match source {
        KeyWriteSource::Manual(raw) => {
            let trimmed = raw.trim();
            if !valid_manual_key(trimmed) {
                return Err(
                    crate::i18n::t!("flash_keys.invalid_manual", max = MAX_STORE_LEN).to_string(),
                );
            }
            trimmed.to_owned()
        }
        KeyWriteSource::AutoFetch { platform_override } => {
            let uid = initial.sys_info.uid.as_deref().ok_or_else(|| {
                "未从 /sys/class/sunxi_info/sys_info 读到有效的 sunxi_chipid。".to_string()
            })?;
            let platform = match platform_override
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                Some(override_val) => normalize_platform(override_val).ok_or_else(|| {
                    "平台名称必须以 A 或 T 开头，且仅包含字母、数字、'-' 或 '_'（例如 a133 / a527）。"
                        .to_string()
                })?,
                None => initial.sys_info.platform_normalized.clone().ok_or_else(|| {
                    format!(
                        "未能自动识别以 A/T 开头的平台名（当前读取值: {}），请在「请求平台」中手动填写自定义平台名（如 a133 / a527）。",
                        initial.sys_info.platform_raw.as_deref().unwrap_or("空")
                    )
                })?,
            };
            let fetched = fetch_key(&platform, uid)?;
            if is_invalid_key_placeholder(&fetched)
                || fetched.len() != AUTH_KEY_LEN
                || fetched.contains('\0')
            {
                return Err(format!(
                    "授权接口返回无效内容（长度 {}），已中止写入。",
                    fetched.len()
                ));
            }
            if !initial.matches_snapshot(&probe_with_session(target, session)?) {
                return Err(crate::i18n::t!("flash_keys.changed").to_string());
            }
            fetched
        }
    };
    if matches!(&initial.key_status, KeyStatus::Present { key, .. } if key == &key_text) {
        return Ok(KeyWriteResult {
            written_key: key_text,
            report: initial,
        });
    }

    // Re-read raw map directly so we preserve every other existing Secure Storage key.
    let map_raw = session.run_privileged(
        &read_item_script(emmc_dev, SECURE_STORAGE_START_BLOCK),
        Duration::from_secs(12),
    )?;
    let map_bytes = parse_object_bytes(&map_raw)?;
    if map_bytes.len() != SECURE_STORAGE_BLOCK_SIZE * 2 {
        return Err("重新读取 Secure Storage 索引表失败。".into());
    }
    let mut map = SecureStorageMap::decode_pair(
        &map_bytes[..SECURE_STORAGE_BLOCK_SIZE],
        &map_bytes[SECURE_STORAGE_BLOCK_SIZE..],
    )?;

    if !map
        .entries()
        .iter()
        .map(|entry| &entry.name)
        .eq(initial.existing_items.iter())
    {
        return Err(crate::i18n::t!("flash_keys.changed").to_string());
    }
    let slot_index = map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE)?;
    let obj_block = Zeroizing::new(encode_store_object_block(
        DEFAULT_KEY_NAME,
        key_text.as_bytes(),
    )?);
    let map_block = map.encode()?;

    // Pick a writable temporary directory on the board (Android vs Linux).
    let tmp_dir_out = session.run_privileged(
        "if [ -d /data/local/tmp ] && [ -w /data/local/tmp ]; then echo /data/local/tmp; else echo /tmp; fi",
        Duration::from_secs(5),
    )?;
    let tmp_dir = tmp_dir_out
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| matches!(*line, "/tmp" | "/data/local/tmp"))
        .unwrap_or("/tmp");
    let tag = format!("{:08x}", rand::random::<u32>());
    let b64_path = format!("{tmp_dir}/.shelllf_ss_{tag}.b64");
    let bin_path = format!("{tmp_dir}/.shelllf_ss_{tag}.bin");

    // 1. Write the key object block (primary + backup) FIRST — matches secure_storage.c crash safety.
    let obj_offset = item_block_offset(slot_index)?;
    write_dual_block(
        session, emmc_dev, chip, obj_offset, &obj_block, &b64_path, &bin_path,
    )?;

    // 2. Write the updated map block (primary + backup) SECOND.
    write_dual_block(
        session,
        emmc_dev,
        chip,
        SECURE_STORAGE_START_BLOCK,
        &map_block,
        &b64_path,
        &bin_path,
    )?;

    // 3. Read back and verify exact match!
    let verified = probe_with_session(target, session)?;
    if !initial.same_device(&verified) {
        return Err(crate::i18n::t!("flash_keys.changed").to_string());
    }
    match &verified.key_status {
        KeyStatus::Present {
            key,
            slot_index: actual,
            ..
        } if *actual == slot_index && key == &key_text => Ok(KeyWriteResult {
            written_key: key_text,
            report: verified,
        }),
        KeyStatus::Present { .. } => Err("写入完成但回读校验不一致，请重新检查设备状态。".into()),
        _ => Err(crate::i18n::t!("flash_keys.write_failed").to_string()),
    }
}

fn write_dual_block(
    session: &mut dyn ShellSession,
    emmc_dev: &str,
    chip: &str,
    block_offset: u64,
    block: &[u8; SECURE_STORAGE_BLOCK_SIZE],
    b64_path: &str,
    bin_path: &str,
) -> Result<(), String> {
    let encoded = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(block));
    let q_b64 = shell_quote(b64_path);
    let q_bin = shell_quote(bin_path);
    let result = (|| -> Result<(), String> {
        session.write_base64_file(b64_path, &encoded, Duration::from_secs(30))?;
        let q_dev = shell_quote(emmc_dev);
        let copy1_offset = block_offset + 1;
        let commit_script = format!(
            "set -e; \
         trap 'rm -f {q_b64} {q_bin}' EXIT INT TERM HUP; \
         umask 077; \
         if command -v base64 >/dev/null 2>&1; then base64 -d < {q_b64} > {q_bin}; \
         elif command -v toybox >/dev/null 2>&1; then toybox base64 -d < {q_b64} > {q_bin}; \
         elif command -v busybox >/dev/null 2>&1; then busybox base64 -d < {q_b64} > {q_bin}; \
         else echo '__SLF_ERR_NO_B64__'; rm -f {q_b64} {q_bin}; exit 2; fi; \
         sz=$(wc -c < {q_bin} | tr -d ' \\r\\n'); \
         if [ \"$sz\" != \"{SECURE_STORAGE_BLOCK_SIZE}\" ]; then echo \"__SLF_ERR_SIZE_$sz\"; rm -f {q_b64} {q_bin}; exit 3; fi; \
         grep -Eq '^[[:space:]]*sunxi_chipid[[:space:]]*:[[:space:]]*{chip}[[:space:]]*$' /sys/class/sunxi_info/sys_info || exit 4; \
         dd if={q_bin} of={q_dev} bs=4096 seek={block_offset} count=1 conv=notrunc 2>/dev/null; \
         dd if={q_bin} of={q_dev} bs=4096 seek={copy1_offset} count=1 conv=notrunc 2>/dev/null; \
         sync; \
         rm -f {q_b64} {q_bin}; \
         echo '__SLF_WRITE_OK__'"
        );
        let out = session.run_privileged(&commit_script, Duration::from_secs(15))?;
        if out.contains("__SLF_ERR_NO_B64__") {
            return Err("目标系统缺少 base64 解码命令，无法写入 4 KiB 块。".into());
        }
        if out.contains("__SLF_ERR_SIZE_") {
            return Err(
                "传输校验失败：解码后的块大小不等于 4096 字节，已中止写入以保护 eMMC。".into(),
            );
        }
        if !out.contains("__SLF_WRITE_OK__") {
            return Err(crate::i18n::t!("flash_keys.write_failed").to_string());
        }
        Ok(())
    })();
    let _ = session.run_privileged(&format!("rm -f {q_b64} {q_bin}"), Duration::from_secs(5));
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchFailure {
    Timeout,
    Connect,
    Network,
    Status(u16),
    InvalidBody,
}

impl FetchFailure {
    fn message(self) -> String {
        match self {
            Self::Timeout => crate::i18n::t!("flash_keys.fetch_timeout").to_string(),
            Self::Connect => crate::i18n::t!("flash_keys.fetch_connect").to_string(),
            Self::Network => crate::i18n::t!("flash_keys.fetch_network").to_string(),
            Self::Status(status) => {
                crate::i18n::t!("flash_keys.fetch_server_rejected", status = status).to_string()
            }
            Self::InvalidBody => crate::i18n::t!("flash_keys.fetch_failed").to_string(),
        }
    }
}

fn auth_fetch_urls(platform: &str, uid: &str) -> Result<[String; 2], String> {
    let platform = normalize_platform(platform)
        .ok_or_else(|| crate::i18n::t!("flash_keys.fetch_invalid_platform").to_string())?;
    if uid.len() != 32 || !uid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::i18n::t!("flash_keys.fetch_invalid_uid").to_string());
    }
    Ok([
        format!("{AUTH_KEY_API_HTTPS}&platform={platform}&uid={uid}&key={AUTH_KEY_API_TOKEN}"),
        format!("{AUTH_KEY_API_HTTP}&platform={platform}&uid={uid}&key={AUTH_KEY_API_TOKEN}"),
    ])
}

fn fetch_key_with_fallback<F>(urls: &[String; 2], mut fetch: F) -> Result<String, String>
where
    F: FnMut(&str) -> Result<String, FetchFailure>,
{
    let mut last_error = FetchFailure::Network;
    for (index, url) in urls.iter().enumerate() {
        let result = fetch(url)
            .and_then(|body| parse_issued_key(&body).map_err(|_| FetchFailure::InvalidBody));
        match result {
            Ok(key) => return Ok(key),
            Err(error) => {
                if index == 0 {
                    tracing::warn!(?error, "HTTPS key retrieval failed; trying HTTP fallback");
                }
                last_error = error;
            }
        }
    }
    Err(last_error.message())
}

/// Fetch the 136-byte auth key from `v.szbaijie.com`, preferring HTTPS and
/// falling back to the vendor's HTTP endpoint when HTTPS cannot complete.
pub fn fetch_auth_key_from_server(platform: &str, uid: &str) -> Result<String, String> {
    let urls = auth_fetch_urls(platform, uid)?;
    // Redirects stay disabled so neither the token nor UID is forwarded elsewhere.
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| FetchFailure::Connect.message())?;
    fetch_key_with_fallback(&urls, |url| {
        let response = client.get(url).send().map_err(|error| {
            if error.is_timeout() {
                FetchFailure::Timeout
            } else if error.is_connect() {
                FetchFailure::Connect
            } else {
                FetchFailure::Network
            }
        })?;
        if !response.status().is_success() {
            return Err(FetchFailure::Status(response.status().as_u16()));
        }
        response.text().map_err(|_| FetchFailure::Network)
    })
}

fn parse_issued_key(body: &str) -> Result<String, String> {
    let key = body.trim_end_matches(['\r', '\n']);
    if key.len() != AUTH_KEY_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(crate::i18n::t!("flash_keys.fetch_failed").to_string());
    }
    Ok(key.to_owned())
}

// ---------------------------------------------------------------------------
// Output parsers
// ---------------------------------------------------------------------------

struct ParsedProbe {
    uid_num: Option<String>,
    sys_info: String,
    compat: String,
    hardware: String,
    board_platform: String,
    model: String,
    emmc_count: usize,
    emmc_device: Option<String>,
    ufs_device: Option<String>,
    partitions: Vec<EmmcPartition>,
    map_bytes: Option<Vec<u8>>,
}

fn parse_probe_output(raw: &str) -> Result<ParsedProbe, String> {
    let mut section = "";
    let mut uid_num = None;
    let mut sys_info = String::new();
    let mut compat = String::new();
    let mut hardware = String::new();
    let mut board_platform = String::new();
    let mut model = String::new();
    let mut emmc_count = 0usize;
    let mut emmc_device = None;
    let mut ufs_device = None;
    let mut partitions = Vec::new();
    let mut map_b64 = String::new();
    let mut map_hex = String::new();

    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        match line {
            "==ID==" | "==SYSINFO==" | "==COMPAT==" | "==PROPS==" | "==EMMC==" | "==MAP_B64=="
            | "==MAP_HEX==" | "==END==" => {
                section = line;
                continue;
            }
            _ => {}
        }
        match section {
            "==ID==" => {
                let t = line.trim();
                if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                    uid_num = Some(t.to_owned());
                }
            }
            "==SYSINFO==" => {
                sys_info.push_str(line);
                sys_info.push('\n');
            }
            "==COMPAT==" => {
                if !line.trim().is_empty() {
                    if !compat.is_empty() {
                        compat.push(' ');
                    }
                    compat.push_str(line.trim());
                }
            }
            "==PROPS==" => {
                if let Some(v) = line.strip_prefix("hw=") {
                    hardware = v.trim().to_owned();
                } else if let Some(v) = line.strip_prefix("pl=") {
                    board_platform = v.trim().to_owned();
                } else if let Some(v) = line.strip_prefix("model=") {
                    model = v.trim().to_owned();
                }
            }
            "==EMMC==" => {
                if let Some(rest) = line.strip_prefix("DISK:") {
                    let mut parts = rest.splitn(2, ':');
                    let _name = parts.next();
                    if let Some(dev) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
                        emmc_device = Some(dev.to_owned());
                    }
                } else if let Some(dev) = line.strip_prefix("UFS:").map(str::trim) {
                    if matches!(dev, "/dev/sda" | "/dev/block/sda") {
                        ufs_device = Some(dev.to_owned());
                    }
                } else if let Some(rest) = line.strip_prefix("PART:") {
                    let mut parts = rest.splitn(3, ':');
                    if let (Some(name), Some(start), Some(sectors)) =
                        (parts.next(), parts.next(), parts.next())
                        && let (Ok(start), Ok(sectors)) =
                            (start.trim().parse::<u64>(), sectors.trim().parse::<u64>())
                    {
                        partitions.push(EmmcPartition {
                            name: name.trim().to_owned(),
                            start,
                            sectors,
                        });
                    }
                } else if let Some(rest) = line.strip_prefix("COUNT:")
                    && let Ok(count) = rest.trim().parse::<usize>()
                {
                    emmc_count = count;
                }
            }
            "==MAP_B64==" => map_b64.push_str(line.trim()),
            "==MAP_HEX==" => {
                map_hex.push_str(line);
                map_hex.push(' ');
            }
            _ => {}
        }
    }

    let map_bytes = if !map_b64.is_empty() {
        Some(decode_clean_base64(&map_b64)?)
    } else if !map_hex.is_empty() {
        Some(decode_hex_dump(&map_hex)?)
    } else {
        None
    };

    Ok(ParsedProbe {
        uid_num,
        sys_info,
        compat,
        hardware,
        board_platform,
        model,
        emmc_count,
        emmc_device,
        ufs_device,
        partitions,
        map_bytes,
    })
}

fn parse_object_bytes(raw: &str) -> Result<Vec<u8>, String> {
    let mut section = "";
    let mut b64 = String::new();
    let mut hex = String::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        match line {
            "==OBJ_B64==" | "==OBJ_HEX==" | "==END==" => {
                section = line;
                continue;
            }
            _ => {}
        }
        match section {
            "==OBJ_B64==" => b64.push_str(line.trim()),
            "==OBJ_HEX==" => {
                hex.push_str(line);
                hex.push(' ');
            }
            _ => {}
        }
    }
    if !b64.is_empty() {
        decode_clean_base64(&b64)
    } else if !hex.is_empty() {
        decode_hex_dump(&hex)
    } else {
        Err("未收到 Secure Storage 块数据。".into())
    }
}

fn decode_clean_base64(input: &str) -> Result<Vec<u8>, String> {
    let clean: String = input.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .map_err(|error| format!("base64 解码失败: {error}"))
}

fn decode_hex_dump(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for token in input.split_whitespace() {
        let byte =
            u8::from_str_radix(token, 16).map_err(|error| format!("十六进制解码失败: {error}"))?;
        out.push(byte);
    }
    Ok(out)
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSession {
        emmc: Vec<u8>,
        is_allwinner: bool,
        ufs: bool,
        nand: bool,
        nand_error: Option<String>,
        files: std::collections::HashMap<String, String>,
        scripts: Vec<String>,
    }

    impl FakeSession {
        fn new_allwinner() -> Self {
            // 256 KiB covering blocks 1536..1600
            Self {
                emmc: vec![0u8; 64 * SECURE_STORAGE_BLOCK_SIZE],
                is_allwinner: true,
                ufs: false,
                nand: false,
                nand_error: None,
                files: std::collections::HashMap::new(),
                scripts: Vec::new(),
            }
        }

        fn read_blocks(&self, block_offset: u64, count: usize) -> Vec<u8> {
            let rel = (block_offset - SECURE_STORAGE_START_BLOCK) as usize;
            let start = rel * SECURE_STORAGE_BLOCK_SIZE;
            let end = start + count * SECURE_STORAGE_BLOCK_SIZE;
            self.emmc[start..end].to_vec()
        }

        fn write_block(&mut self, block_offset: u64, data: &[u8]) {
            let rel = (block_offset - SECURE_STORAGE_START_BLOCK) as usize;
            let start = rel * SECURE_STORAGE_BLOCK_SIZE;
            self.emmc[start..start + SECURE_STORAGE_BLOCK_SIZE].copy_from_slice(data);
        }
    }

    impl ShellSession for FakeSession {
        fn run_privileged(&mut self, script: &str, _timeout: Duration) -> Result<String, String> {
            self.scripts.push(script.to_owned());
            if script.contains("==SYSINFO==") {
                if !self.is_allwinner {
                    return Ok(
                        "==ID==\n0\n==SYSINFO==\n==COMPAT==\nrockchip,rk3588\n==PROPS==\nhw=rk30board\npl=rk3588\nmodel=RK3588\n==EMMC==\nCOUNT:0\n==END==\n"
                            .into(),
                    );
                }
                let map_b64 = base64::engine::general_purpose::STANDARD
                    .encode(self.read_blocks(SECURE_STORAGE_START_BLOCK, 2));
                if self.ufs {
                    return Ok(format!(
                        "==ID==\n0\n==SYSINFO==\nsunxi_platform : A733\nsunxi_chipid : 0102030405060708a1b2c3d411223344\nsunxi_secure : normal\n==COMPAT==\nallwinner,sun50i-a523\n==PROPS==\nhw=sun55iw6\npl=a733\nmodel=A733-Board\n==EMMC==\nCOUNT:0\nUFS:/dev/block/sda\n==MAP_B64==\n{map_b64}\n==END==\n"
                    ));
                }
                if self.nand {
                    return Ok(
                        "==ID==\n0\n==SYSINFO==\nsunxi_platform : A133\nsunxi_chipid : 0102030405060708a1b2c3d411223344\nsunxi_secure : normal\n==COMPAT==\nallwinner,sun50i-a133\n==PROPS==\nhw=sun50iw10p1\npl=ceres\nmodel=A133-Board\n==EMMC==\nCOUNT:0\n==END==\n".into(),
                    );
                }
                return Ok(format!(
                    "==ID==\n0\n==SYSINFO==\nsunxi_platform : A133\nsunxi_chipid : 0102030405060708a1b2c3d411223344\nsunxi_secure : normal\n==COMPAT==\nallwinner,sun50i-a133\n==PROPS==\nhw=sun50iw10p1\npl=ceres\nmodel=A133-Board\n==EMMC==\nDISK:mmcblk0:/dev/block/mmcblk0\nPART:mmcblk0p1:40960:32768\nCOUNT:1\n==MAP_B64==\n{map_b64}\n==END==\n"
                ));
            }
            if script.contains("==NMAP_B64==") {
                if let Some(error) = &self.nand_error {
                    return Ok(format!("NAND_ERR:{error}\n==NAND_END==\n"));
                }
                let map = self.read_blocks(SECURE_STORAGE_START_BLOCK, 1);
                let map_b64 = base64::engine::general_purpose::STANDARD.encode(&map);
                let mut out = format!("NAND_DEV:/dev/mtd2\n==NMAP_B64==\n{map_b64}\n");
                if let Some(entry) = SecureStorageMap::decode_nand(&map)
                    .ok()
                    .and_then(|decoded| decoded.find(DEFAULT_KEY_NAME).map(|entry| entry.index))
                {
                    let offset = item_block_offset(entry).unwrap();
                    let object = self.read_blocks(offset, 1);
                    let object_b64 = base64::engine::general_purpose::STANDARD.encode(object);
                    out.push_str(&format!("==NOBJ_B64==\n{object_b64}\n"));
                }
                out.push_str("==NAND_END==\n");
                return Ok(out);
            }
            if script.contains("==OBJ_B64==") {
                let skip = script
                    .split("skip=")
                    .nth(1)
                    .and_then(|s| s.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
                    .unwrap();
                let b64 =
                    base64::engine::general_purpose::STANDARD.encode(self.read_blocks(skip, 2));
                return Ok(format!("==OBJ_B64==\n{b64}\n==END==\n"));
            }
            if script.contains("/data/local/tmp") {
                return Ok("/tmp\n".into());
            }
            if script.contains("__SLF_WRITE_OK__") {
                let b64_path = script
                    .split("base64 -d < '")
                    .nth(1)
                    .unwrap()
                    .split('\'')
                    .next()
                    .unwrap();
                let encoded = self.files.get(b64_path).unwrap();
                let decoded = decode_clean_base64(encoded).unwrap();
                assert_eq!(decoded.len(), SECURE_STORAGE_BLOCK_SIZE);
                for seek_part in script.split("seek=").skip(1) {
                    let seek = seek_part
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .parse::<u64>()
                        .unwrap();
                    self.write_block(seek, &decoded);
                }
                return Ok("__SLF_WRITE_OK__\n".into());
            }
            Ok(String::new())
        }

        fn write_base64_file(
            &mut self,
            remote_path: &str,
            b64: &str,
            _timeout: Duration,
        ) -> Result<(), String> {
            self.files.insert(remote_path.to_owned(), b64.to_owned());
            Ok(())
        }
    }

    #[test]
    fn write_password_cannot_unlock_hidden_or_revoked_access() {
        let access = KeyWriteAccess::default();
        let service = SystemKeyService::new(None, access.clone());
        assert!(!access.enabled());
        assert!(!KeyWriteAccess::verify_enable_password("wrong-password"));
        assert!(!access.transition(KeyWriteAccess::LOCKED, KeyWriteAccess::UNLOCKED));
        assert!(service.fetch_key("a133", "uid").is_err());
        assert!(access.transition(KeyWriteAccess::HIDDEN, KeyWriteAccess::LOCKED));
        assert!(service.access.enabled());
        assert!(!service.access.unlocked());
        assert!(service.fetch_key("a133", "uid").is_err());
        assert!(!access.unlock("wrong-password"));
        assert!(!access.unlocked());
        assert!(access.transition(KeyWriteAccess::LOCKED, KeyWriteAccess::UNLOCKED));
        assert!(service.access.unlocked());
        access.set_enabled(false);
        assert!(!service.access.enabled());
        assert!(!access.transition(KeyWriteAccess::LOCKED, KeyWriteAccess::UNLOCKED));
        assert!(!service.access.unlocked());
    }

    #[test]
    fn key_writing_preference_survives_restart_but_unlock_does_not() {
        use crate::settings::SettingsStore;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        let (mut store, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        let access = store.key_write_access.clone();
        assert!(!access.enabled());
        store
            .update_unnotified(|settings| settings.flashing_key_writing_enabled = true)
            .unwrap()
            .unwrap();
        assert!(access.transition(KeyWriteAccess::LOCKED, KeyWriteAccess::UNLOCKED));
        store
            .update_unnotified(|settings| settings.flashing_enabled = true)
            .unwrap()
            .unwrap();
        assert!(access.unlocked());

        let (mut restarted, problem) = SettingsStore::load(path.clone());
        assert!(problem.is_none());
        let access = restarted.key_write_access.clone();
        assert!(access.enabled());
        assert!(!access.unlocked());
        assert!(access.transition(KeyWriteAccess::LOCKED, KeyWriteAccess::UNLOCKED));
        restarted
            .update_unnotified(|settings| settings.flashing_key_writing_enabled = false)
            .unwrap()
            .unwrap();
        assert!(!access.enabled());
        assert!(!access.unlocked());
        let (closed, problem) = SettingsStore::load(path);
        assert!(problem.is_none());
        assert!(!closed.key_write_access.enabled());
    }

    #[test]
    fn verified_snapshot_rejects_replaced_devices_and_changed_storage_before_upload() {
        let mut session = FakeSession::new_allwinner();
        let target = parse_adb_devices_list("fixture device").remove(0);
        let snapshot = probe_with_session(&target, &mut session).unwrap();
        let mut different_device = snapshot.clone();
        different_device.sys_info = parse_sys_info(
            "sunxi_platform : A133\nsunxi_chipid : 123456780102030405060708fffedcba\nsunxi_secure : normal",
        );
        assert!(different_device.can_write());
        assert!(!snapshot.same_device(&different_device));
        let mut stale_key = snapshot.clone();
        stale_key.key_status = KeyStatus::Present {
            key: "old-test-key".into(),
            slot_index: 1,
            write_protected: false,
        };
        let mut changed_disk = snapshot.clone();
        changed_disk.emmc_device = Some("/dev/block/mmcblk1".into());
        for expected in [different_device, stale_key, changed_disk] {
            assert!(
                write_with_session(
                    &target,
                    &KeyWriteSource::Manual("new-test-key".into()),
                    &mut session,
                    Some(&expected),
                    |_, _| unreachable!(),
                )
                .is_err()
            );
        }
        assert!(session.files.is_empty());
        assert!(
            !session
                .scripts
                .iter()
                .any(|s| s.contains("__SLF_WRITE_OK__"))
        );
    }

    #[test]
    fn missing_identity_and_unreadable_or_protected_keys_block_writes() {
        let target = parse_adb_devices_list("fixture device").remove(0);
        let mut report = probe_with_session(&target, &mut FakeSession::new_allwinner()).unwrap();
        let info = report.sys_info.clone();
        report.sys_info.uid = None;
        assert!(!report.can_write());
        report.sys_info.uid = Some("f".repeat(32));
        assert!(!report.can_write());
        report.sys_info = parse_sys_info(&format!("sunxi_chipid : {}", "0".repeat(32)));
        assert!(!report.can_write());
        report.sys_info = info;
        for state in [
            KeyStatus::Unavailable("unreadable".into()),
            KeyStatus::Present {
                key: "protected".into(),
                slot_index: 1,
                write_protected: true,
            },
            KeyStatus::Invalid {
                value: "fail".into(),
                slot_index: 1,
                write_protected: true,
            },
        ] {
            report.key_status = state;
            assert!(!report.can_write());
        }
    }

    #[test]
    fn repeated_key_skips_all_writes_and_diagnostics_redact_values() {
        let mut session = FakeSession::new_allwinner();
        let target = parse_adb_devices_list("private-label device").remove(0);
        let source = KeyWriteSource::Manual("short-value".into());
        let done = write_with_session(&target, &source, &mut session, None, |_, _| unreachable!())
            .unwrap();
        let debug = format!("{done:?}");
        assert!(!debug.contains("short-value"));
        assert!(!debug.contains("private-label"));
        assert!(!debug.contains(done.report.bound_uid().unwrap()));
        let commits: Vec<_> = session
            .scripts
            .iter()
            .filter(|s| s.contains("__SLF_WRITE_OK__"))
            .collect();
        assert_eq!(commits.len(), 2);
        for script in commits {
            assert!(script.find("sunxi_chipid").unwrap() < script.find("dd if=").unwrap());
            assert!(script.contains(done.report.sys_info.chipid.as_deref().unwrap()));
        }
        session.scripts.clear();
        session.files.clear();
        let again = write_with_session(
            &target,
            &source,
            &mut session,
            Some(&done.report),
            |_, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(again.report, done.report);
        assert!(session.files.is_empty());
        assert!(
            !session
                .scripts
                .iter()
                .any(|s| s.contains("__SLF_WRITE_OK__"))
        );
    }

    #[test]
    fn invalid_issued_key_never_appears_in_errors() {
        let key = "k".repeat(AUTH_KEY_LEN);
        assert!(parse_issued_key(&format!("{key}\r\n")).is_ok());
        for response in ["partial-secret", "faile", &format!("partial-secret\n{key}")] {
            let error = parse_issued_key(response).unwrap_err();
            assert!(!error.contains("partial-secret"));
            assert!(!error.contains(AUTH_KEY_API_TOKEN));
        }
        assert!(!valid_manual_key("faile"));
        assert!(!valid_manual_key("x\0y"));
        assert!(!valid_manual_key(&"x".repeat(MAX_STORE_LEN + 1)));
    }

    #[test]
    fn probe_and_write_round_trip_on_fake_allwinner_emmc() {
        let mut session = FakeSession::new_allwinner();
        let target = KeyTarget {
            id: "adb:test-01".into(),
            channel: KeyChannel::Adb,
            label: "A133-Board (test-01)".into(),
            detail: "USB ADB".into(),
            allwinner_hint: Some(true),
            spec: TargetSpec::Adb {
                serial: "test-01".into(),
            },
        };

        let before = probe_with_session(&target, &mut session).unwrap();
        assert!(before.is_allwinner);
        assert!(before.can_write());
        assert_eq!(before.key_status, KeyStatus::Absent);
        assert_eq!(before.sys_info.platform_normalized.as_deref(), Some("a133"));

        let expected_key = "k".repeat(AUTH_KEY_LEN);
        let result = write_with_session(
            &target,
            &KeyWriteSource::AutoFetch {
                platform_override: None,
            },
            &mut session,
            None,
            |platform, uid| {
                assert_eq!(platform, "a133");
                assert_eq!(uid, "0403020108070605d4c3b2a144332211");
                Ok(expected_key.clone())
            },
        )
        .unwrap();
        assert_eq!(result.written_key, expected_key);
        assert_eq!(
            result.report.key_status,
            KeyStatus::Present {
                key: expected_key,
                slot_index: 1,
                write_protected: false,
            }
        );
        assert!(
            session
                .scripts
                .iter()
                .any(|script| script.contains("trap 'rm -f"))
        );
        let create = create_secure_temp_script("'/tmp/key.b64'");
        assert!(create.contains("umask 077"));
        assert!(create.contains("chmod 600 '/tmp/key.b64'"));
        assert!(
            session
                .scripts
                .iter()
                .any(|script| script.starts_with("rm -f ") && script.contains(".b64"))
        );
    }

    fn seed_key(session: &mut FakeSession, value: &str) {
        let mut map = SecureStorageMap::empty();
        let slot = map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE).unwrap();
        let object = encode_store_object_block(DEFAULT_KEY_NAME, value.as_bytes()).unwrap();
        let offset = item_block_offset(slot).unwrap();
        let map_block = map.encode().unwrap();
        session.write_block(offset, &object);
        session.write_block(offset + 1, &object);
        session.write_block(SECURE_STORAGE_START_BLOCK, &map_block);
        session.write_block(SECURE_STORAGE_START_BLOCK + 1, &map_block);
    }

    #[test]
    fn probing_reads_a733_ufs_keys_without_enabling_writes() {
        let mut session = FakeSession::new_allwinner();
        session.ufs = true;
        let key = "u".repeat(AUTH_KEY_LEN);
        seed_key(&mut session, &key);
        let target = parse_adb_devices_list("fixture device").remove(0);
        let report = probe_with_session(&target, &mut session).unwrap();
        assert!(report.is_allwinner);
        assert_eq!(
            report.key_status,
            KeyStatus::Present {
                key: key.clone(),
                slot_index: 1,
                write_protected: false,
            }
        );
        assert!(report.emmc_device.is_none());
        assert!(!report.can_write());
        assert!(
            report
                .emmc_error
                .as_deref()
                .is_some_and(|error| error.contains("UFS") && error.contains("不支持写入"))
        );
        session.scripts.clear();
        session.files.clear();
        let error = write_with_session(
            &target,
            &KeyWriteSource::Manual(key),
            &mut session,
            Some(&report),
            |_, _| unreachable!(),
        )
        .unwrap_err();
        assert!(error.contains("UFS") && error.contains("不支持写入"));
        assert!(session.files.is_empty());
        assert!(
            !session
                .scripts
                .iter()
                .any(|script| script.contains("__SLF_WRITE_OK__"))
        );
    }

    #[test]
    fn probing_reads_nand_through_secure_block_ioctl_without_enabling_writes() {
        let mut session = FakeSession::new_allwinner();
        session.nand = true;
        let key = "n".repeat(AUTH_KEY_LEN);
        seed_key(&mut session, &key);
        let target = parse_adb_devices_list("fixture device").remove(0);
        let report = probe_with_session(&target, &mut session).unwrap();
        assert_eq!(
            report.key_status,
            KeyStatus::Present {
                key: key.clone(),
                slot_index: 1,
                write_protected: false,
            }
        );
        assert!(report.emmc_device.is_none());
        assert!(!report.can_write());
        session.scripts.clear();
        session.files.clear();
        assert!(
            write_with_session(
                &target,
                &KeyWriteSource::Manual(key),
                &mut session,
                Some(&report),
                |_, _| unreachable!(),
            )
            .is_err()
        );
        assert!(session.files.is_empty());
    }

    #[test]
    fn nand_ioctl_or_runtime_failures_are_unavailable_not_absent() {
        let target = parse_adb_devices_list("fixture device").remove(0);
        let mut session = FakeSession::new_allwinner();
        session.nand = true;
        let report = probe_with_session(&target, &mut session).unwrap();
        assert_eq!(report.key_status, KeyStatus::Absent);
        assert!(!report.can_write());
        for error in ["ioctl:25", "no_python"] {
            session.nand_error = Some(error.into());
            let report = probe_with_session(&target, &mut session).unwrap();
            assert!(
                matches!(report.key_status, KeyStatus::Unavailable(_)),
                "{error}: {:?}",
                report.key_status
            );
        }
    }

    #[test]
    fn invalid_fetch_identity_fails_before_any_request() {
        let uid = "0".repeat(32);
        for (platform, invalid_uid) in [("bad-platform", uid.clone()), ("a523", "short".into())] {
            let error = fetch_auth_key_from_server(platform, &invalid_uid).unwrap_err();
            assert!(!error.contains(AUTH_KEY_API_TOKEN));
            assert!(!error.contains("short"));
        }
    }

    #[test]
    fn https_key_fetch_wins_without_contacting_http() {
        let urls = auth_fetch_urls("a523", &"0".repeat(32)).unwrap();
        let mut calls = Vec::new();
        let key = fetch_key_with_fallback(&urls, |url| {
            calls.push(url.to_owned());
            Ok("k".repeat(AUTH_KEY_LEN))
        })
        .unwrap();
        assert_eq!(key, "k".repeat(AUTH_KEY_LEN));
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with("https://v.szbaijie.com/verification.php?"));
    }

    #[test]
    fn https_failure_falls_back_to_http_and_still_validates_the_key() {
        let urls = auth_fetch_urls("a523", &"0".repeat(32)).unwrap();
        let mut calls = Vec::new();
        let key = fetch_key_with_fallback(&urls, |url| {
            calls.push(url.to_owned());
            if url.starts_with("https://") {
                Err(FetchFailure::Connect)
            } else {
                Ok("h".repeat(AUTH_KEY_LEN))
            }
        })
        .unwrap();
        assert_eq!(key, "h".repeat(AUTH_KEY_LEN));
        assert_eq!(calls.len(), 2);
        assert!(calls[0].starts_with("https://v.szbaijie.com/verification.php?"));
        assert!(calls[1].starts_with("http://v.szbaijie.com/verification.php?"));
        assert!(calls[0].contains("platform=a523&uid=00000000000000000000000000000000"));

        let invalid = fetch_key_with_fallback(&urls, |url| {
            if url.starts_with("https://") {
                Err(FetchFailure::Connect)
            } else {
                Ok("faile".into())
            }
        })
        .unwrap_err();
        assert!(!invalid.contains(AUTH_KEY_API_TOKEN));
        assert!(!invalid.contains("00000000000000000000000000000000"));
    }

    #[test]
    fn failed_http_fallback_reports_error_without_leaking_request_data() {
        let urls = auth_fetch_urls("a523", &"a".repeat(32)).unwrap();
        for failure in [
            FetchFailure::Timeout,
            FetchFailure::Connect,
            FetchFailure::Network,
            FetchFailure::Status(503),
            FetchFailure::InvalidBody,
        ] {
            let error = fetch_key_with_fallback(&urls, |_| Err(failure)).unwrap_err();
            assert!(!error.is_empty());
            assert!(!error.contains(AUTH_KEY_API_TOKEN));
            assert!(!error.contains(&"a".repeat(32)));
        }
    }

    #[test]
    fn probe_and_write_reject_non_allwinner_device() {
        let mut session = FakeSession::new_allwinner();
        session.is_allwinner = false;
        let target = KeyTarget {
            id: "adb:rk-01".into(),
            channel: KeyChannel::Adb,
            label: "RK3588 (rk-01)".into(),
            detail: "USB ADB".into(),
            allwinner_hint: Some(false),
            spec: TargetSpec::Adb {
                serial: "rk-01".into(),
            },
        };
        let report = probe_with_session(&target, &mut session).unwrap();
        assert!(!report.is_allwinner);
        assert!(!report.can_write());
        let err = write_with_session(
            &target,
            &KeyWriteSource::Manual("abc".into()),
            &mut session,
            None,
            |_, _| unreachable!(),
        )
        .unwrap_err();
        assert!(err.contains("全志"));
    }

    #[test]
    fn key_queries_fit_legacy_adb_shell_requests() {
        for script in [
            PROBE_SCRIPT.to_owned(),
            read_item_script("/dev/block/mmcblk0", 1538),
            read_item_script("/dev/block/sda", 1538),
            read_nand_key_script(),
        ] {
            let command = wrap_privileged(&script);
            assert!("shell:".len() + command.len() < 4096);
            if script.contains("==NAND_END==") {
                assert!(command.contains("==NAND_END=="));
            } else {
                assert_eq!(command.matches("==END==").count(), 1);
            }
        }
    }

    #[test]
    #[ignore = "requires a connected test board selected by SHELLLF_AW_TEST_SERIAL"]
    fn adb_query_works_with_writing_disabled() {
        let serial = std::env::var("SHELLLF_AW_TEST_SERIAL").unwrap();
        let service = SystemKeyService::new(None, KeyWriteAccess::default());
        let target = service
            .discover(KeyChannel::Adb, &[], &[])
            .expect("ADB discovery failed")
            .into_iter()
            .find(|target| matches!(&target.spec, TargetSpec::Adb { serial: id } if id == &serial))
            .expect("selected test board is not connected");
        let Ok(report) = service.probe(&target) else {
            panic!("ADB query failed");
        };
        assert!(report.is_allwinner);
        assert!(!matches!(report.key_status, KeyStatus::Unavailable(_)));
        assert!(!service.access.enabled());
    }

    #[test]
    fn adb_device_list_parses_usb_and_network_devices() {
        let output = "\
List of devices attached
12345678               device product:ceres model:A133_Board device:ceres_c4 transport_id:1
192.168.1.55:5555      device product:a527 model:A527_Dev device:a527 transport_id:2
deadbeef               unauthorized
";
        let targets = parse_adb_devices_list(output);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id, "adb:12345678");
        assert_eq!(targets[0].label, "A133 Board (12345678)");
        assert_eq!(targets[1].id, "adb:192.168.1.55:5555");
        assert_eq!(targets[1].detail, "网络 ADB");
    }

    #[test]
    fn serial_marker_extraction_ignores_echoed_command() {
        let output = "printf '\\n__SLF_B_''deadbeef''__\\n'; ( id ); printf '\\n__SLF_E_''deadbeef''__\\n'\r\n\r\n__SLF_B_deadbeef__\r\nuid=0(root)\r\n__SLF_E_deadbeef__\r\n# ";
        let extracted = extract_between_markers(output, "__SLF_B_deadbeef__", "__SLF_E_deadbeef__");
        assert_eq!(extracted.as_deref(), Some("uid=0(root)"));
    }

    #[test]
    fn stored_faile_is_treated_as_invalid_unburned_and_can_be_replaced() {
        let mut session = FakeSession::new_allwinner();
        // Pre-populate eMMC Secure Storage with literal "faile" as seen on real boards.
        let mut map = SecureStorageMap::empty();
        let slot = map.upsert(DEFAULT_KEY_NAME, STORE_OBJECT_SIZE).unwrap();
        let obj = encode_store_object_block(DEFAULT_KEY_NAME, b"faile").unwrap();
        let map_blk = map.encode().unwrap();
        let obj_off = item_block_offset(slot).unwrap();
        session.write_block(obj_off, &obj);
        session.write_block(obj_off + 1, &obj);
        session.write_block(SECURE_STORAGE_START_BLOCK, &map_blk);
        session.write_block(SECURE_STORAGE_START_BLOCK + 1, &map_blk);

        let target = KeyTarget {
            id: "adb:faile-01".into(),
            channel: KeyChannel::Adb,
            label: "QUAD CORE A133 c4 (faile-01)".into(),
            detail: "USB ADB".into(),
            allwinner_hint: Some(true),
            spec: TargetSpec::Adb {
                serial: "faile-01".into(),
            },
        };
        let report = probe_with_session(&target, &mut session).unwrap();
        assert!(report.can_write());
        assert_eq!(
            report.key_status,
            KeyStatus::Invalid {
                value: "faile".into(),
                slot_index: 1,
                write_protected: false,
            }
        );

        // Refuses writing "faile" manually.
        let err = write_with_session(
            &target,
            &KeyWriteSource::Manual("faile".into()),
            &mut session,
            None,
            |_, _| unreachable!(),
        )
        .unwrap_err();
        assert!(err.contains("无效"));

        // Overwrites "faile" with a real 136-byte key and verifies read-back.
        let valid_key = "v".repeat(AUTH_KEY_LEN);
        let done = write_with_session(
            &target,
            &KeyWriteSource::AutoFetch {
                platform_override: Some("a133".into()),
            },
            &mut session,
            None,
            |platform, _| {
                assert_eq!(platform, "a133");
                Ok(valid_key.clone())
            },
        )
        .unwrap();
        assert_eq!(
            done.report.key_status,
            KeyStatus::Present {
                key: valid_key,
                slot_index: 1,
                write_protected: false,
            }
        );
    }
}
