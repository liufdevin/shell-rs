//! Native, non-elevated EasyTier port-forward runtime. No login token is written to disk.
use super::{
    api::{Account, Device},
    network::{
        Connected, NetworkMode, NetworkProgress, NetworkStage, Target, client_id_for_account,
        report_progress, validate_grant_mode, verify_backend_mode,
    },
};
use crate::shared::process::CommandGroup;
use anyhow::{Result, bail, ensure};
use serde_json::Value;
use std::{
    io::Read,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

const CLI_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_OUTPUT: u64 = 1024 * 1024;

struct State {
    group: Option<Arc<CommandGroup>>,
    cancelled: bool,
    info: Connected,
    error: String,
    alive: bool,
}
enum Request {
    Refresh(Vec<Device>, mpsc::SyncSender<Result<()>>),
    Stop,
}

pub(super) struct NativeRunning {
    state: Arc<Mutex<State>>,
    sender: mpsc::Sender<Request>,
    worker: Option<std::thread::JoinHandle<()>>,
    directory: PathBuf,
}
impl NativeRunning {
    pub(super) fn start(
        account: &Account,
        network: &str,
        root: &Path,
        progress: &Arc<Mutex<Option<NetworkProgress>>>,
    ) -> Result<Self> {
        ensure!(
            cfg!(all(windows, target_arch = "x86_64")),
            "unsupported_platform"
        );
        let selected = account
            .catalog
            .networks
            .iter()
            .find(|n| n.network_id == network && n.enabled)
            .ok_or_else(|| anyhow::anyhow!("network_disabled"))?;
        let mut info = Connected::new(
            account.server.id.clone(),
            network.into(),
            selected.name.clone(),
            Ipv4Addr::UNSPECIFIED,
            vec![],
        );
        info.mode = NetworkMode::PortForward;
        let state = Arc::new(Mutex::new(State {
            group: None,
            cancelled: false,
            info,
            error: String::new(),
            alive: false,
        }));
        std::fs::create_dir_all(root)?;
        let directory = root.join(format!("native-{}", uuid::Uuid::new_v4()));
        let (sender, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let account = account.clone();
        let network = network.to_owned();
        let root = root.to_owned();
        let worker_state = state.clone();
        let worker_directory = directory.clone();
        let progress = progress.clone();
        let worker = std::thread::Builder::new()
            .name("remote-native-lease".into())
            .spawn(move || {
                let result = run(
                    &account,
                    &network,
                    &root,
                    &worker_directory,
                    &worker_state,
                    &progress,
                    (receiver, &ready_tx),
                );
                if let Err(error) = result {
                    let code = error.to_string();
                    let mut state = worker_state.lock().unwrap();
                    state.error = code.clone();
                    state.alive = false;
                    let _ = ready_tx.try_send(Err(anyhow::anyhow!(code)));
                }
                let _ = std::fs::remove_dir_all(&worker_directory);
            })?;
        let mut runtime = Self {
            state,
            sender,
            worker: Some(worker),
            directory,
        };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(runtime),
            Ok(Err(error)) => {
                let _ = runtime.stop();
                Err(error)
            }
            Err(_) => {
                let _ = runtime.stop();
                bail!("core_start_failed")
            }
        }
    }
    pub(super) fn snapshot(&self) -> Connected {
        self.state.lock().unwrap().info.clone()
    }
    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }
    pub(super) fn refresh_devices(&self, devices: &[Device]) -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .send(Request::Refresh(devices.to_vec(), tx))
            .map_err(|_| anyhow::anyhow!("network_stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("network_stopped"))?
    }
    pub(super) fn resolve(&self, id: &str) -> Result<(String, u16)> {
        let state = self.state.lock().unwrap();
        ensure!(state.alive, "network_stopped");
        let target = state
            .info
            .devices
            .iter()
            .find(|d| d.device_id.eq_ignore_ascii_case(id))
            .ok_or_else(|| anyhow::anyhow!("device_not_authorized"))?;
        Ok((
            "127.0.0.1".into(),
            target
                .local_port
                .ok_or_else(|| anyhow::anyhow!("port_forward_failed"))?,
        ))
    }
    pub(super) fn status(&self) -> Result<Option<(bool, String)>> {
        let state = self.state.lock().unwrap();
        Ok(Some((state.alive, state.error.clone())))
    }
    pub(super) fn stop(&mut self) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            state.alive = false;
            state.cancelled = true;
            if let Some(group) = &state.group {
                group.terminate();
            }
        }
        let _ = self.sender.send(Request::Stop);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("network_stopped"))?;
        }
        Ok(())
    }
}
impl Drop for NativeRunning {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn watch_deadline(
    group: &CommandGroup,
    deadline: &Mutex<Instant>,
    receiver: mpsc::Receiver<()>,
) -> bool {
    loop {
        if Instant::now() >= *deadline.lock().unwrap() {
            group.terminate();
            return true;
        }
        match receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}
fn ensure_core_running(child: &mut std::process::Child) -> Result<()> {
    if let Some(status) = child.try_wait()? {
        if status.code().is_some_and(|code| code as u32 == 0xc0000135) {
            bail!("backend_dependency_missing");
        }
        bail!("core_exited");
    }
    Ok(())
}
fn retryable_renewal(code: &str) -> bool {
    ["server_unreachable", "busy", "request_failed"].contains(&code)
        || code
            .strip_prefix("http_")
            .and_then(|status| status.parse::<u16>().ok())
            .is_some_and(|status| status == 429 || (500..=599).contains(&status))
}
fn renew_deadline(deadline: &Mutex<Instant>, started: Instant, lifetime: Duration) -> Result<()> {
    let mut deadline = deadline.lock().unwrap();
    ensure!(Instant::now() < *deadline, "lease_expired");
    let renewed = started + lifetime;
    ensure!(Instant::now() < renewed, "lease_expired");
    *deadline = renewed;
    Ok(())
}
fn device_targets(
    devices: &[Device],
    network: &str,
    own: Ipv4Addr,
    prefix: u8,
) -> Result<Vec<Target>> {
    ensure!((1..=30).contains(&prefix), "invalid_profile");
    let mask = u32::MAX << (32 - prefix);
    let mut ids = std::collections::HashSet::new();
    let mut addresses = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for device in devices
        .iter()
        .filter(|device| device.network_id == network && device.lease_valid())
    {
        let ip = device.virtual_ip.unwrap();
        let id = device.device_id.to_ascii_lowercase();
        ensure!(
            !id.is_empty()
                && ids.insert(id.clone())
                && addresses.insert(ip)
                && ip != own
                && (u32::from(ip) & mask) == (u32::from(own) & mask),
            "invalid_profile"
        );
        targets.push(Target::new(id, device.label().into(), ip));
    }
    Ok(targets)
}
fn backend() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing_backend"))?
        .to_owned())
}
fn command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command
        .current_dir(path.parent().unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x08000000);
    }
    for (key, _) in std::env::vars_os() {
        let text = key.to_string_lossy().to_ascii_uppercase();
        if text.starts_with("ET_")
            || ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"].contains(&text.as_str())
        {
            command.env_remove(key);
        }
    }
    command
}
fn cli(root: &Path, rpc: u16, args: &[&str]) -> Result<Value> {
    let mut command = command(&root.join("easytier-cli.exe"));
    command
        .args(["-p", &format!("127.0.0.1:{rpc}")])
        .args(args)
        .stdout(Stdio::piped());
    let (mut child, group) = CommandGroup::spawn(&mut command)?;
    if let Err(error) = group.terminate_on_close() {
        group.terminate();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.into());
    }
    let output = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + CLI_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            group.terminate();
            let _ = child.wait();
            let _ = reader.join();
            bail!("core_rpc_timeout");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    group.terminate();
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("core_rpc_failed"))??;
    ensure!(
        status.success() && bytes.len() <= MAX_OUTPUT as usize,
        "core_rpc_failed"
    );
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    // Mutation commands may print a human-readable confirmation.
    if args.first() != Some(&"-o") {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("core_rpc_failed"))
}
pub(super) fn query_paths(rpc_port: u16) -> Result<(Value, Value)> {
    let root = backend()?;
    verify_backend_mode(&root, NetworkMode::PortForward)?;
    Ok((
        cli(&root, rpc_port, &["-o", "json", "route"])?,
        cli(&root, rpc_port, &["-o", "json", "peer"])?,
    ))
}
fn node_ready(value: &Value, expected: Ipv4Addr) -> bool {
    fn matches(value: &Value, expected: Ipv4Addr) -> bool {
        value.as_str().is_some_and(|s| {
            s.split('/')
                .next()
                .is_some_and(|s| s.parse::<Ipv4Addr>() == Ok(expected))
        }) || value
            .pointer("/address/addr")
            .and_then(Value::as_u64)
            .is_some_and(|packed| {
                packed <= u32::MAX as u64 && Ipv4Addr::from(packed as u32) == expected
            })
    }
    if let Some(rows) = value.as_array() {
        return rows.iter().any(|row| matches(&row["value"], expected));
    }
    [value, &value["my_node_info"]].iter().any(|node| {
        ["virtual_ipv4", "ipv4_addr", "ipv4", "Virtual IP"]
            .iter()
            .any(|key| matches(&node[key], expected))
    })
}
fn free_port(start: u16, end: u16) -> Result<u16> {
    (start..=end)
        .find(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).is_ok())
        .ok_or_else(|| anyhow::anyhow!("rpc_in_use"))
}
fn sync_forwards(
    root: &Path,
    rpc: u16,
    old: &[Target],
    desired: Vec<Target>,
    state: &Mutex<State>,
) -> Result<Vec<Target>> {
    let _allocation = NativeMutex::acquire("Local\\BaijieRemoteSsh-PortAlloc", 5000)?;
    apply_forwards(
        old,
        desired,
        |args| {
            ensure!(!state.lock().unwrap().cancelled, "network_stopped");
            cli(root, rpc, args).map(|_| ())
        },
        free_port,
    )
}
fn apply_forwards(
    old: &[Target],
    desired: Vec<Target>,
    mut invoke: impl FnMut(&[&str]) -> Result<()>,
    mut allocate: impl FnMut(u16, u16) -> Result<u16>,
) -> Result<Vec<Target>> {
    ensure!(desired.len() <= 999, "port_forward_limit");
    for target in old {
        if !desired
            .iter()
            .any(|next| next.device_id == target.device_id && next.virtual_ip == target.virtual_ip)
            && let Some(port) = target.local_port
        {
            invoke(&[
                "port-forward",
                "remove",
                "tcp",
                &format!("127.0.0.1:{port}"),
                &format!("{}:22", target.virtual_ip),
            ])?;
        }
    }
    let mut result = Vec::new();
    for mut target in desired {
        if let Some(previous) = old
            .iter()
            .find(|old| old.device_id == target.device_id && old.virtual_ip == target.virtual_ip)
        {
            target.local_port = previous.local_port;
        } else {
            let previous = old
                .iter()
                .find(|old| old.device_id == target.device_id)
                .and_then(|old| old.local_port);
            let mut bound = None;
            for attempt in 0..10 {
                let port = match previous.filter(|_| attempt == 0) {
                    Some(port) => port,
                    None => allocate(22001 + attempt, 22999)?,
                };
                if invoke(&[
                    "port-forward",
                    "add",
                    "tcp",
                    &format!("127.0.0.1:{port}"),
                    &format!("{}:22", target.virtual_ip),
                ])
                .is_ok()
                {
                    bound = Some(port);
                    break;
                }
            }
            target.local_port = Some(bound.ok_or_else(|| anyhow::anyhow!("port_forward_failed"))?);
        }
        result.push(target);
    }
    Ok(result)
}

fn run(
    account: &Account,
    network: &str,
    root: &Path,
    directory: &Path,
    state: &Arc<Mutex<State>>,
    progress: &Arc<Mutex<Option<NetworkProgress>>>,
    channels: (mpsc::Receiver<Request>, &mpsc::SyncSender<Result<()>>),
) -> Result<()> {
    let (receiver, ready) = channels;
    let sid = current_sid()?;
    use sha2::{Digest as _, Sha256};
    let key = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{}\n{}",
                super::api::server_url(&account.server.url)?,
                account.server.username
            )
            .as_bytes()
        )
    );
    let _exclusive = NativeMutex::acquire(
        &format!("Local\\BaijieRemoteSsh-PF-{sid}-{}-{network}", &key[..16]),
        0,
    )?;
    report_progress(progress, NetworkStage::CheckingBackend);
    let backend = backend()?;
    verify_backend_mode(&backend, NetworkMode::PortForward)?;
    let client = client_id_for_account(root, account)?;
    std::fs::create_dir(directory)?;
    protect_directory(directory, &sid)?;
    let body = serde_json::json!({"clientId":client,"networkId":network,"mode":"port_forward"});
    report_progress(progress, NetworkStage::RequestingLease);
    let initial_started = Instant::now();
    let grant = account.request_timeout(
        "/api/client/ssh/session",
        Some(body.clone()),
        Duration::from_secs(10),
    )?;
    let result = (|| -> Result<()> {
        let targets = validate_grant_mode(&grant, &client, network, NetworkMode::PortForward)?;
        ensure!(!targets.is_empty(), "no_authorized_devices");
        let ip: Ipv4Addr = grant["virtualIp"].as_str().unwrap().parse()?;
        let deadline = Arc::new(Mutex::new(
            initial_started + Duration::from_secs(grant["expiresIn"].as_u64().unwrap()),
        ));
        ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
        std::fs::write(
            directory.join("client.toml"),
            grant["files"]["client.toml"].as_str().unwrap(),
        )?;
        let allocation = NativeMutex::acquire("Local\\BaijieRemoteSsh-PortAlloc", 5000)?;
        let rpc = free_port(15890, 16890)?;
        report_progress(progress, NetworkStage::StartingCore);
        let mut core = command(&backend.join("easytier-core.exe"));
        core.arg("-c").arg(directory.join("client.toml")).args([
            "--rpc-portal",
            &format!("127.0.0.1:{rpc}"),
            "--disable-env-parsing",
            "--no-tun",
            "true",
        ]);
        let (mut child, group) = CommandGroup::spawn(&mut core)?;
        if let Err(error) = group.terminate_on_close() {
            group.terminate();
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        let group = Arc::new(group);
        state.lock().unwrap().group = Some(group.clone());
        // An independent watchdog enforces expiry even while renewal HTTP or CLI work blocks.
        let (watch_tx, watch_rx) = mpsc::channel();
        let watchdog_group = group.clone();
        let watchdog_deadline = deadline.clone();
        let watchdog_state = state.clone();
        let watchdog = std::thread::spawn(move || {
            if watch_deadline(&watchdog_group, &watchdog_deadline, watch_rx) {
                let mut state = watchdog_state.lock().unwrap();
                state.alive = false;
                state.error = "lease_expired".into();
            }
        });
        let running_result = (|| -> Result<()> {
            report_progress(progress, NetworkStage::WaitingForCore);
            let startup_deadline = Instant::now() + Duration::from_secs(35);
            loop {
                ensure_core_running(&mut child)?;
                ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
                if matches!(
                    receiver.try_recv(),
                    Ok(Request::Stop) | Err(mpsc::TryRecvError::Disconnected)
                ) {
                    bail!("network_stopped");
                }
                if cli(&backend, rpc, &["-o", "json", "node", "info"])
                    .is_ok_and(|value| node_ready(&value, ip))
                {
                    break;
                }
                ensure!(Instant::now() < startup_deadline, "core_timeout");
                std::thread::sleep(Duration::from_millis(100));
            }
            drop(allocation);
            report_progress(progress, NetworkStage::SettingUpPortForwards);
            let mut targets = sync_forwards(&backend, rpc, &[], targets, state)?;
            ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
            {
                let deadline = deadline.lock().unwrap();
                ensure!(Instant::now() < *deadline, "lease_expired");
                let mut state = state.lock().unwrap();
                state.info.virtual_ip = ip;
                state.info.rpc_port = rpc;
                state.info.devices = targets.clone();
                state.alive = true;
            }
            ready
                .send(Ok(()))
                .map_err(|_| anyhow::anyhow!("network_stopped"))?;
            report_progress(progress, NetworkStage::Connected);
            let mut next_renewal = Instant::now()
                + Duration::from_secs(grant["expiresIn"].as_u64().unwrap().div_ceil(3).min(60));
            loop {
                ensure_core_running(&mut child)?;
                ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(Request::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(Request::Refresh(devices, reply)) => {
                        let config: Value =
                            serde_json::from_str(grant["files"]["network.json"].as_str().unwrap())?;
                        let cidr = config["virtual_ip"].as_str().unwrap();
                        let prefix: u8 = cidr.split_once('/').unwrap().1.parse()?;
                        let desired = device_targets(&devices, network, ip, prefix)?;
                        state.lock().unwrap().info.devices.clear();
                        report_progress(progress, NetworkStage::SettingUpPortForwards);
                        let result = sync_forwards(&backend, rpc, &targets, desired, state);
                        match result {
                            Ok(updated) => {
                                targets = updated;
                                state.lock().unwrap().info.devices = targets.clone();
                                let _ = reply.send(Ok(()));
                            }
                            Err(error) => {
                                let _ = reply.send(Err(anyhow::anyhow!(error.to_string())));
                                return Err(error);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if Instant::now() >= next_renewal {
                    report_progress(progress, NetworkStage::RenewingLease);
                    let started = Instant::now();
                    let remaining = deadline.lock().unwrap().saturating_duration_since(started);
                    ensure!(!remaining.is_zero(), "lease_expired");
                    match account.request_timeout(
                        "/api/client/ssh/session",
                        Some(body.clone()),
                        remaining.min(Duration::from_secs(5)),
                    ) {
                        Ok(renewed) => {
                            let desired = validate_grant_mode(
                                &renewed,
                                &client,
                                network,
                                NetworkMode::PortForward,
                            )?;
                            ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
                            ensure!(
                                renewed["profileHash"] == grant["profileHash"]
                                    && renewed["virtualIp"] == grant["virtualIp"],
                                "profile_changed_reconnect"
                            );
                            renew_deadline(
                                &deadline,
                                started,
                                Duration::from_secs(renewed["expiresIn"].as_u64().unwrap()),
                            )?;
                            state.lock().unwrap().info.devices.clear();
                            report_progress(progress, NetworkStage::SettingUpPortForwards);
                            targets = sync_forwards(&backend, rpc, &targets, desired, state)?;
                            ensure!(Instant::now() < *deadline.lock().unwrap(), "lease_expired");
                            state.lock().unwrap().info.devices = targets.clone();
                            next_renewal = Instant::now()
                                + Duration::from_secs(
                                    renewed["expiresIn"].as_u64().unwrap().div_ceil(3).min(60),
                                );
                        }
                        Err(error) => {
                            let code = error.to_string();
                            ensure!(retryable_renewal(&code), "renewal_failed");
                            next_renewal = Instant::now() + Duration::from_secs(2);
                        }
                    }
                    report_progress(progress, NetworkStage::Connected);
                }
            }
            Ok(())
        })();
        group.terminate();
        let _ = child.wait();
        let _ = watch_tx.send(());
        let _ = watchdog.join();
        {
            let mut state = state.lock().unwrap();
            state.alive = false;
            state.group = None;
        }
        running_result
    })();
    // Local process teardown precedes this best-effort, bounded server release.
    let _ = account.request_timeout(
        "/api/client/ssh/disconnect",
        Some(body),
        Duration::from_secs(3),
    );
    result
}

#[cfg(windows)]
struct NativeMutex(std::os::windows::io::OwnedHandle);
#[cfg(windows)]
impl NativeMutex {
    fn acquire(name: &str, timeout: u32) -> Result<Self> {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
        use windows_sys::Win32::{
            Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0},
            System::Threading::{CreateMutexW, WaitForSingleObject},
        };
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let raw = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        ensure!(!raw.is_null(), "network_in_use");
        let mutex = Self(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw) });
        let status = unsafe { WaitForSingleObject(mutex.0.as_raw_handle(), timeout) };
        ensure!(
            status == WAIT_OBJECT_0 || status == WAIT_ABANDONED,
            "network_in_use"
        );
        Ok(mutex)
    }
}
#[cfg(windows)]
impl Drop for NativeMutex {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle as _;
        unsafe {
            windows_sys::Win32::System::Threading::ReleaseMutex(self.0.as_raw_handle());
        }
    }
}
#[cfg(not(windows))]
struct NativeMutex;
#[cfg(not(windows))]
impl NativeMutex {
    fn acquire(_: &str, _: u32) -> Result<Self> {
        bail!("unsupported_platform")
    }
}

#[cfg(windows)]
fn current_sid() -> Result<String> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut raw = std::ptr::null_mut();
    ensure!(
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } != 0,
        "private_directory_failed"
    );
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut needed = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    let mut storage = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    ensure!(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } != 0,
        "private_directory_failed"
    );
    let user = unsafe { &*(storage.as_ptr().cast::<TOKEN_USER>()) };
    let mut text = std::ptr::null_mut();
    ensure!(
        unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } != 0,
        "private_directory_failed"
    );
    let mut length = 0;
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
    }
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) });
    unsafe {
        LocalFree(text.cast());
    }
    Ok(result?)
}
#[cfg(windows)]
fn protect_directory(path: &Path, sid: &str) -> Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SE_FILE_OBJECT,
                SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
            PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    let sddl: Vec<u16> = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = std::ptr::null_mut();
    ensure!(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } != 0,
        "private_directory_failed"
    );
    let mut present = 0;
    let mut defaulted = 0;
    let mut acl = std::ptr::null_mut();
    let valid =
        unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }
            != 0;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let code = if valid && present != 0 {
        unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null_mut(),
            )
        }
    } else {
        1
    };
    unsafe {
        LocalFree(descriptor);
    }
    ensure!(code == 0, "private_directory_failed");
    Ok(())
}
#[cfg(not(windows))]
fn current_sid() -> Result<String> {
    bail!("unsupported_platform")
}
#[cfg(not(windows))]
fn protect_directory(_: &Path, _: &str) -> Result<()> {
    bail!("unsupported_platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn node_readiness_requires_exact_virtual_address() {
        let ip = "10.215.0.2".parse().unwrap();
        for value in [
            serde_json::json!({"ipv4":"10.215.0.2/24"}),
            serde_json::json!({"my_node_info":{"virtual_ipv4":{"address":{"addr":u32::from(ip)}}}}),
            serde_json::json!([{"name":"Virtual IP","value":"10.215.0.2"}]),
        ] {
            assert!(node_ready(&value, ip));
        }
        assert!(!node_ready(&serde_json::json!({"ipv4":"10.215.0.20"}), ip));
        assert!(!node_ready(&serde_json::json!({"status":"running"}), ip));
        assert!(!node_ready(
            &serde_json::json!({"ipv4":{"address":{"addr":u64::MAX}}}),
            ip
        ));
    }
    #[test]
    fn changed_device_address_removes_before_rebind_and_preserves_port() {
        let mut old = Target::new(
            "board-a".into(),
            "board".into(),
            "10.215.0.11".parse().unwrap(),
        );
        old.local_port = Some(22005);
        let mut changed = old.clone();
        changed.virtual_ip = "10.215.0.12".parse().unwrap();
        changed.local_port = Some(1); // Never trust a server-provided mapping.
        let mut commands = Vec::new();
        let result = apply_forwards(
            &[old],
            vec![changed],
            |args| {
                commands.push(args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
                Ok(())
            },
            |_, _| Ok(22008),
        )
        .unwrap();
        assert_eq!(commands[0][1], "remove");
        assert_eq!(commands[0][4], "10.215.0.11:22");
        assert_eq!(commands[1][1], "add");
        assert_eq!(commands[1][4], "10.215.0.12:22");
        assert_eq!(result[0].local_port, Some(22005));
    }
    #[test]
    fn failed_removal_never_reassigns_a_port() {
        let mut old = Target::new(
            "old-board".into(),
            "old".into(),
            "10.215.0.11".parse().unwrap(),
        );
        old.local_port = Some(22001);
        let new = Target::new("new-board".into(), "new".into(), old.virtual_ip);
        let mut calls = 0;
        assert!(
            apply_forwards(
                &[old],
                vec![new],
                |args| {
                    calls += 1;
                    assert_eq!(args[1], "remove");
                    bail!("fixture_remove_failed")
                },
                |_, _| panic!("must not allocate after failed removal")
            )
            .is_err()
        );
        assert_eq!(calls, 1);
    }
    #[test]
    fn refresh_includes_new_identity_and_rejects_address_reuse_ambiguity() {
        let device: Device = serde_json::from_value(serde_json::json!({"deviceId":"NEW-BOARD", "virtualIp":"10.215.0.12", "networkId":"network", "expiresAt":u64::MAX,"enabled":true})).unwrap();
        let own = "10.215.0.2".parse().unwrap();
        let targets = device_targets(std::slice::from_ref(&device), "network", own, 24).unwrap();
        assert_eq!(targets[0].device_id, "new-board");
        assert_eq!(targets[0].local_port, None);
        let mut duplicate = device.clone();
        duplicate.device_id = "different-board".into();
        assert!(device_targets(&[device.clone(), duplicate], "network", own, 24).is_err());
        let mut outside = device;
        outside.virtual_ip = Some("192.168.1.11".parse().unwrap());
        assert!(device_targets(&[outside], "network", own, 24).is_err());
    }
    #[test]
    fn transient_bind_failure_retries_but_exhaustion_publishes_no_mapping() {
        let target = Target::new(
            "board".into(),
            "board".into(),
            "10.215.0.11".parse().unwrap(),
        );
        let mut calls = 0;
        let result = apply_forwards(
            &[],
            vec![target.clone()],
            |_| {
                calls += 1;
                if calls == 1 {
                    bail!("fixture_collision");
                }
                Ok(())
            },
            |start, _| Ok(start),
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(result[0].local_port, Some(22002));
        let mut failures = 0;
        assert!(
            apply_forwards(
                &[],
                vec![target],
                |_| {
                    failures += 1;
                    bail!("fixture_collision")
                },
                |start, _| Ok(start)
            )
            .is_err()
        );
        assert_eq!(failures, 10);
    }
    #[test]
    fn renewal_retries_only_transient_http_failures() {
        for code in [
            "http_429",
            "http_500",
            "http_503",
            "http_599",
            "server_unreachable",
        ] {
            assert!(retryable_renewal(code), "{code}");
        }
        for code in [
            "http_400",
            "http_401",
            "http_403",
            "http_404",
            "http_409",
            "http_600",
            "invalid_lease",
            "profile_changed_reconnect",
            "http_nonsense",
        ] {
            assert!(!retryable_renewal(code), "{code}");
        }
    }
    #[test]
    fn renewal_with_already_elapsed_new_lifetime_keeps_live_deadline() {
        let old = Instant::now() + Duration::from_secs(300);
        let deadline = Mutex::new(old);
        assert!(
            renew_deadline(
                &deadline,
                Instant::now() - Duration::from_secs(10),
                Duration::from_secs(1)
            )
            .is_err()
        );
        assert_eq!(*deadline.lock().unwrap(), old);
    }
    #[test]
    fn expiry_cannot_be_revived_by_a_late_renewal() {
        let expired = Instant::now() - Duration::from_secs(1);
        let deadline = Mutex::new(expired);
        assert!(renew_deadline(&deadline, Instant::now(), Duration::from_secs(300)).is_err());
        assert_eq!(*deadline.lock().unwrap(), expired);
    }
    #[cfg(windows)]
    #[test]
    fn explicit_stop_terminates_the_job_without_waiting_for_lease_worker() {
        let mut command =
            Command::new(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
        command
            .args(["/D", "/C", "for /L %G in (0,0,1) do @rem"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, group) = CommandGroup::spawn(&mut command).unwrap();
        group.terminate_on_close().unwrap();
        let info = Connected::new(
            "server".into(),
            "network".into(),
            "network".into(),
            "10.215.0.2".parse().unwrap(),
            vec![],
        );
        let (sender, _receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(State {
            group: Some(Arc::new(group)),
            cancelled: false,
            info,
            alive: true,
            error: String::new(),
        }));
        let worker = std::thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(3);
            loop {
                if child.try_wait().unwrap().is_some() {
                    return;
                }
                if Instant::now() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("stop joined the worker before terminating the core job");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let mut runtime = NativeRunning {
            state: state.clone(),
            sender,
            worker: Some(worker),
            directory: PathBuf::new(),
        };
        runtime.stop().unwrap();
        assert!(state.lock().unwrap().cancelled);
        assert!(!state.lock().unwrap().alive);
        assert!(state.lock().unwrap().group.is_some());
    }
    #[cfg(windows)]
    #[test]
    fn lease_watchdog_kills_core_independently_of_the_renewal_thread() {
        let mut command =
            Command::new(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
        command
            .args(["/D", "/C", "for /L %G in (0,0,1) do @rem"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, group) = CommandGroup::spawn(&mut command).unwrap();
        group.terminate_on_close().unwrap();
        let (_sender, receiver) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            watch_deadline(
                &group,
                &Mutex::new(Instant::now() + Duration::from_millis(75)),
                receiver,
            )
        });
        assert!(watchdog.join().unwrap());
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn allocated_ports_skip_live_listeners() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(free_port(port, port).is_err());
        drop(listener);
        assert_eq!(free_port(port, port).unwrap(), port);
    }
}
