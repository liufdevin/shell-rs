use super::{
    AdbConnection, AndroidTools, MirrorProcess, SystemAndroidTools, process::CommandGroup,
};
use crate::i18n::t;
use anyhow::{Result, anyhow, bail};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

const SOCKET: &str = "localabstract:gnirehtet";
const START: &str =
    "am start -a com.genymobile.gnirehtet.START -n com.genymobile.gnirehtet/.GnirehtetActivity";
const STOP: &str =
    "am start -a com.genymobile.gnirehtet.STOP -n com.genymobile.gnirehtet/.GnirehtetActivity";

fn bundle() -> Result<(PathBuf, PathBuf)> {
    let name = if cfg!(windows) {
        "gnirehtet.exe"
    } else {
        "gnirehtet"
    };
    let mut folders = Vec::new();
    if let Some(base) = std::env::current_exe()?.parent() {
        folders.extend([base.join("gnirehtet"), base.to_owned()]);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        folders.extend(std::env::split_paths(&paths).filter(|path| path.is_absolute()));
    }
    for folder in folders {
        let program = folder.join(name);
        let apk = folder.join("gnirehtet.apk");
        if program.is_file() && apk.is_file() {
            return Ok((program, apk));
        }
    }
    bail!(t!("android.tether_missing"))
}

#[derive(Debug, PartialEq, Eq)]
enum RelayEvent {
    Listening,
    Connected,
    Disconnected,
}

fn relay_event(line: &str) -> Option<RelayEvent> {
    if line.ends_with("Relay: Relay server started") {
        return Some(RelayEvent::Listening);
    }
    let (_, client) = line.split_once("TunnelServer: Client #")?;
    match client.split_once(' ')?.1 {
        "connected" => Some(RelayEvent::Connected),
        "disconnected" => Some(RelayEvent::Disconnected),
        _ => None,
    }
}

fn reverse(device: &AdbConnection, args: &[&str], cancel: &AtomicBool) -> Result<String> {
    let mut command = vec![OsStr::new("reverse")];
    command.extend(args.iter().map(OsStr::new));
    let output = device.run(&command, Duration::from_secs(5), &mut || {
        cancel.load(Ordering::Acquire)
    })?;
    Ok(String::from_utf8(output)?)
}

fn owns_tunnel(list: &str, target: &str) -> bool {
    list.lines().any(|line| {
        let mut fields = line.split_whitespace().rev();
        fields.next() == Some(target) && fields.next() == Some(SOCKET)
    })
}

pub(super) struct Tether {
    device: AdbConnection,
    child: Child,
    group: CommandGroup,
    events: Receiver<RelayEvent>,
    target: String,
    mapped: bool,
    connected: bool,
    stopped: bool,
}

impl Tether {
    pub(super) fn start(device: &AdbConnection, cancel: &AtomicBool) -> Result<Self> {
        if device.server_socket().is_some() {
            bail!(t!("adb.unavailable"));
        }
        let (program, apk) = bundle()?;
        let installed = device.shell(
            "pm path com.genymobile.gnirehtet 2>/dev/null || :",
            &mut || cancel.load(Ordering::Acquire),
        )?;
        if !installed.starts_with(b"package:") {
            SystemAndroidTools.install(device, &apk, cancel)?;
        }
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port();
        let mut command = Command::new(program);
        command
            .args(["relay", "-p", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000);
        }
        let (child, group) = CommandGroup::spawn(&mut command)?;
        let (sender, events) = mpsc::channel();
        let mut relay = Self {
            device: device.clone(),
            child,
            group,
            events,
            target: format!("tcp:{port}"),
            mapped: false,
            connected: false,
            stopped: false,
        };
        relay.group.terminate_on_close()?;
        let output = relay.child.stdout.take().unwrap();
        std::thread::Builder::new()
            .name("shelllf-gnirehtet".into())
            .spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    if let Some(event) = relay_event(&line)
                        && sender.send(event).is_err()
                    {
                        break;
                    }
                }
            })?;
        let started = Instant::now();
        loop {
            if cancel.load(Ordering::Acquire) {
                bail!(t!("adb.interrupted"));
            }
            match relay.events.recv_timeout(Duration::from_millis(50)) {
                Ok(RelayEvent::Listening) => break,
                Err(mpsc::RecvTimeoutError::Timeout)
                    if started.elapsed() < Duration::from_secs(5) => {}
                _ => bail!(t!("android.tether_relay_failed")),
            }
        }
        device.verify(&mut || cancel.load(Ordering::Acquire))?;
        reverse(device, &["--no-rebind", SOCKET, &relay.target], cancel)?;
        relay.mapped = true;
        let output = device.shell(START, &mut || cancel.load(Ordering::Acquire))?;
        let output = String::from_utf8_lossy(&output);
        if output.contains("Error:")
            || output.contains("Exception")
            || output.contains("Permission Denial")
        {
            bail!(t!(
                "android.failed",
                error = super::android::clean_output(&output)
            ));
        }
        Ok(relay)
    }

    fn disconnect(&self) -> Result<()> {
        let cancel = AtomicBool::new(false);
        let mappings = reverse(&self.device, &["--list"], &cancel)?;
        if owns_tunnel(&mappings, &self.target) {
            let stopped = self.device.shell(STOP, &mut || false);
            reverse(&self.device, &["--remove", SOCKET], &cancel)?;
            stopped?;
        }
        Ok(())
    }
}

impl MirrorProcess for Tether {
    fn poll(&mut self) -> Result<bool> {
        if self.child.try_wait()?.is_some() {
            return Err(anyhow!(t!("android.tether_relay_failed")));
        }
        for event in self.events.try_iter() {
            match event {
                RelayEvent::Listening => {}
                RelayEvent::Connected => self.connected = true,
                RelayEvent::Disconnected => return Ok(false),
            }
        }
        Ok(true)
    }

    fn is_ready(&mut self) -> Result<bool> {
        Ok(self.connected)
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if self.mapped
            && let Err(error) = self.disconnect()
        {
            tracing::warn!(%error, "Could not remove Android reverse tunnel");
        }
        self.group.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Tether {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_client_connection_indicates_vpn_readiness() {
        assert_eq!(
            relay_event("INFO Relay: Relay server started"),
            Some(RelayEvent::Listening)
        );
        assert_eq!(
            relay_event("INFO TunnelServer: Client #0 connected"),
            Some(RelayEvent::Connected)
        );
        assert_eq!(
            relay_event("INFO TunnelServer: Client #1 disconnected"),
            Some(RelayEvent::Disconnected)
        );
        assert_eq!(relay_event("INFO TcpConnection: connected"), None);
    }

    #[test]
    fn cleanup_only_removes_our_own_mapping() {
        let list =
            "UsbFfs localabstract:gnirehtet tcp:1234\r\nUsbFfs localabstract:other tcp:123\n";
        assert!(owns_tunnel(list, "tcp:1234"));
        assert!(!owns_tunnel(list, "tcp:123"));
        assert!(!owns_tunnel("", "tcp:1234"));
    }
}
