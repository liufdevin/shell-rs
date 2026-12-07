use std::{
    collections::HashSet,
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use super::{
    model::{self, Device},
    package::{self, Partition},
};
use crate::{i18n::t, shared::process::CommandGroup};

static RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RunEvent {
    Waiting(usize),
    Preparing,
    Writing(Device),
    Partition {
        name: String,
        number: usize,
        total: usize,
    },
    Line(String),
    Completed(bool),
    Failed(String),
    Exited,
}

pub(super) struct Run {
    stop: Arc<AtomicBool>,
    writing: Arc<AtomicBool>,
}

impl Run {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn is_writing(&self) -> bool {
        self.writing.load(Ordering::Acquire)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Lease;

impl Drop for Lease {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

pub(super) fn tool_path(preferred: Option<&Path>) -> Option<PathBuf> {
    let executable = |directory: &Path| {
        [
            directory.join("upgrade_tool.exe"),
            directory.join("upgrade_tool_v2.46_for_window/upgrade_tool.exe"),
        ]
        .into_iter()
        .find(|path| path.is_absolute() && path.is_file())
    };
    if let Some(directory) = preferred {
        return executable(directory);
    }
    let mut roots = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        roots.push(directory.to_path_buf());
    }
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dist"));
    roots.into_iter().find_map(|root| {
        executable(&root.join("upgrade_tool_window"))
            .or_else(|| executable(&root.join("upgrade_tool_v2.46")))
            .or_else(|| executable(&root))
    })
}

#[derive(Clone, Debug)]
pub(super) enum Job {
    Full,
    Partitions(Vec<Partition>),
}

pub(super) fn start(program: PathBuf, firmware: PathBuf, job: Job) -> (Run, Receiver<RunEvent>) {
    let stop = Arc::new(AtomicBool::new(false));
    let writing = Arc::new(AtomicBool::new(false));
    let run = Run {
        stop: stop.clone(),
        writing: writing.clone(),
    };
    let (sender, receiver) = mpsc::sync_channel(256);
    std::thread::spawn(move || {
        if RUNNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let _ = sender.send(RunEvent::Failed(t!("rk_flashing.busy").to_string()));
        } else {
            let _lease = Lease;
            let result = listen(&program, &firmware, &job, &stop, &writing, &sender);
            writing.store(false, Ordering::Release);
            if let Err(error) = result
                && !stop.load(Ordering::Acquire)
            {
                let _ = sender.send(RunEvent::Failed(error));
            }
        }
        let _ = sender.send(RunEvent::Exited);
    });
    (run, receiver)
}

#[derive(Default)]
struct DeviceGate {
    attempted: HashSet<String>,
}

impl DeviceGate {
    fn next(&mut self, devices: &[Device]) -> Option<Device> {
        self.attempted
            .retain(|location| devices.iter().any(|device| &device.location == location));
        if devices.len() != 1 {
            return None;
        }
        let device = &devices[0];
        self.attempted
            .insert(device.location.clone())
            .then(|| device.clone())
    }
}

fn listen(
    program: &Path,
    firmware: &Path,
    job: &Job,
    stop: &AtomicBool,
    writing: &AtomicBool,
    sender: &SyncSender<RunEvent>,
) -> Result<(), String> {
    let stamp = model::inspect_firmware(firmware)?;
    if let Job::Partitions(selected) = job {
        let package = package::inspect(firmware)?;
        if selected.is_empty()
            || selected
                .iter()
                .any(|part| !package.partitions.contains(part))
        {
            return Err(t!("rk_flashing.source_changed").to_string());
        }
    }
    let mut gate = DeviceGate::default();
    let mut previous_count = None;
    while !stop.load(Ordering::Acquire) {
        let output = execute(
            program,
            &["LD".into()],
            stop,
            Duration::from_secs(15),
            |_| {},
        )?;
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !output.success {
            return Err(t!("rk_flashing.list_failed", details = output.text.trim()).to_string());
        }
        let devices = model::devices(&output.text)?;
        if previous_count != Some(devices.len()) {
            previous_count = Some(devices.len());
            if sender.send(RunEvent::Waiting(devices.len())).is_err() {
                break;
            }
        }
        if let Some(device) = gate.next(&devices) {
            if model::inspect_firmware(firmware)? != stamp {
                return Err(t!("rk_flashing.source_changed").to_string());
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            writing.store(true, Ordering::Release);
            let event = match job {
                Job::Full => RunEvent::Writing(device.clone()),
                Job::Partitions(_) => RunEvent::Preparing,
            };
            if sender.send(event).is_err() {
                break;
            }
            let success = match job {
                Job::Full => {
                    let output = execute(
                        program,
                        &firmware_arguments(&device, firmware),
                        stop,
                        Duration::from_secs(1800),
                        |line| {
                            let _ = sender.send(RunEvent::Line(line));
                        },
                    )?;
                    output.success && firmware_succeeded(&output.text)
                }
                Job::Partitions(selected) => {
                    let outcome =
                        write_partitions(program, firmware, &device, selected, stop, sender);
                    writing.store(false, Ordering::Release);
                    let success = outcome?;
                    if sender.send(RunEvent::Completed(success)).is_err() {
                        break;
                    }
                    continue;
                }
            };
            writing.store(false, Ordering::Release);
            if stop.load(Ordering::Acquire) {
                break;
            }
            if sender.send(RunEvent::Completed(success)).is_err() {
                break;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

fn write_partitions(
    program: &Path,
    firmware: &Path,
    device: &Device,
    selected: &[Partition],
    stop: &AtomicBool,
    sender: &SyncSender<RunEvent>,
) -> Result<bool, String> {
    let _ = sender.send(RunEvent::Line(
        t!("rk_flashing.partitions.preparing").to_string(),
    ));
    let before = model::inspect_firmware(firmware)?;
    let prepared = package::prepare(firmware, selected, stop)?;
    if model::inspect_firmware(firmware)? != before {
        return Err(t!("rk_flashing.source_changed").to_string());
    }
    write_prepared(&prepared, device, stop, sender, |args, timeout, on_line| {
        execute(program, args, stop, timeout, on_line)
    })
}

fn write_prepared(
    prepared: &package::Prepared,
    device: &Device,
    stop: &AtomicBool,
    sender: &SyncSender<RunEvent>,
    mut run: impl FnMut(&[OsString], Duration, &mut dyn FnMut(String)) -> Result<Output, String>,
) -> Result<bool, String> {
    if stop.load(Ordering::Acquire) {
        return Err(t!("rk_flashing.command_interrupted").to_string());
    }
    let location = &device.location;
    let mut on_line = |line| {
        let _ = sender.send(RunEvent::Line(line));
    };
    if device.mode.eq_ignore_ascii_case("maskrom") {
        let Some(boot) = &prepared.boot else {
            return Err(t!("rk_flashing.partitions.loader_missing").to_string());
        };
        let output = run(
            &location_arguments(location, "DB", Some(boot)),
            Duration::from_secs(300),
            &mut on_line,
        )?;
        if !output.success {
            return Err(t!(
                "rk_flashing.partitions.loader_failed",
                details = output.text.trim()
            )
            .to_string());
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(t!("rk_flashing.command_interrupted").to_string());
            }
            let listed = run(&["LD".into()], Duration::from_secs(15), &mut |_| {})?;
            if !listed.success {
                return Err(t!("rk_flashing.list_failed", details = listed.text.trim()).to_string());
            }
            let devices = model::devices(&listed.text)?;
            if devices.len() > 1 {
                return Err(t!("rk_flashing.multiple_devices", count = devices.len()).to_string());
            }
            if devices
                .iter()
                .any(|candidate| candidate.location != *location)
            {
                return Err(t!("rk_flashing.partitions.loader_wait").to_string());
            }
            if devices.first().is_some_and(|candidate| {
                candidate.location == *location && candidate.mode.eq_ignore_ascii_case("loader")
            }) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(t!("rk_flashing.partitions.loader_wait").to_string());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let table = run(
        &location_arguments(location, "PL", None),
        Duration::from_secs(60),
        &mut on_line,
    )?;
    if !table.success {
        return Err(t!(
            "rk_flashing.partitions.device_table_failed",
            details = table.text.trim()
        )
        .to_string());
    }
    let targets = package::target_partitions(&table.text)?;
    package::validate_targets(&prepared.images, &targets)?;
    if sender.send(RunEvent::Writing(device.clone())).is_err() {
        return Err(t!("rk_flashing.command_interrupted").to_string());
    }
    let mut success = true;
    for (index, (part, image, _)) in prepared.images.iter().enumerate() {
        if stop.load(Ordering::Acquire) {
            return Err(t!("rk_flashing.command_interrupted").to_string());
        }
        let _ = sender.send(RunEvent::Partition {
            name: part.name.clone(),
            number: index + 1,
            total: prepared.images.len(),
        });
        let arguments = partition_arguments(location, part, image);
        let output = run(&arguments, Duration::from_secs(1800), &mut on_line)?;
        success &= output.success
            && output
                .text
                .lines()
                .any(|line| line.trim() == "Download image ok.");
        if !success {
            break;
        }
    }
    Ok(success)
}

fn partition_arguments(location: &str, part: &Partition, image: &Path) -> Vec<OsString> {
    vec![
        "-s".into(),
        location.into(),
        "DI".into(),
        format!("-{}", part.name).into(),
        image.as_os_str().to_owned(),
    ]
}

fn location_arguments(location: &str, command: &str, file: Option<&Path>) -> Vec<OsString> {
    let mut arguments = vec!["-s".into(), location.into(), command.into()];
    if let Some(file) = file {
        arguments.push(file.as_os_str().to_owned());
    }
    arguments
}

fn firmware_arguments(device: &Device, firmware: &Path) -> Vec<OsString> {
    vec![
        "-s".into(),
        device.location.clone().into(),
        "UF".into(),
        firmware.as_os_str().to_owned(),
    ]
}

fn firmware_succeeded(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim() == "Upgrade firmware ok.")
        && !output.contains("Download Firmware Fail")
}

struct Output {
    success: bool,
    text: String,
}

fn read_lines(mut stream: impl Read, sender: mpsc::Sender<String>) {
    let mut pending = Vec::new();
    let mut buffer = [0; 4096];
    let decode = |bytes: &[u8]| match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    };
    while let Ok(count) = stream.read(&mut buffer) {
        if count == 0 {
            break;
        }
        for byte in &buffer[..count] {
            if *byte == b'\r' || *byte == b'\n' || pending.len() >= 16384 {
                if !pending.is_empty() {
                    let text = decode(&pending);
                    if sender.send(text).is_err() {
                        return;
                    }
                    pending.clear();
                }
            } else {
                pending.push(*byte);
            }
        }
    }
    if !pending.is_empty() {
        let _ = sender.send(decode(&pending));
    }
}

fn execute(
    program: &Path,
    arguments: &[OsString],
    stop: &AtomicBool,
    timeout: Duration,
    mut on_line: impl FnMut(String),
) -> Result<Output, String> {
    if stop.load(Ordering::Acquire) {
        return Err(t!("rk_flashing.command_interrupted").to_string());
    }
    let mut command = Command::new(program);
    command
        .args(arguments)
        .current_dir(
            program
                .parent()
                .ok_or_else(|| t!("rk_flashing.tool_missing").to_string())?,
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let (mut child, group) =
        CommandGroup::spawn(&mut command).map_err(|error| error.to_string())?;
    if let Err(error) = group.terminate_on_close() {
        group.terminate();
        let _ = child.wait();
        return Err(error.to_string());
    }
    let (sender, receiver) = mpsc::channel();
    let stdout = child.stdout.take().map(|stream| {
        let sender = sender.clone();
        std::thread::spawn(move || read_lines(stream, sender))
    });
    let stderr = child
        .stderr
        .take()
        .map(|stream| std::thread::spawn(move || read_lines(stream, sender)));
    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut collect = |line: String| {
        if text.len() + line.len() > 1024 * 1024 {
            text.clear();
        }
        text.push_str(&line);
        text.push('\n');
        on_line(line);
    };
    let status = loop {
        for line in receiver.try_iter().take(256) {
            collect(line);
        }
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            group.terminate();
            let _ = child.wait();
            if let Some(thread) = stdout {
                let _ = thread.join();
            }
            if let Some(thread) = stderr {
                let _ = thread.join();
            }
            return Err(t!("rk_flashing.command_interrupted").to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                group.terminate();
                let _ = child.wait();
                return Err(error.to_string());
            }
        }
    };
    if let Some(thread) = stdout {
        let _ = thread.join();
    }
    if let Some(thread) = stderr {
        let _ = thread.join();
    }
    for line in receiver.try_iter() {
        collect(line);
    }
    Ok(Output {
        success: status.success(),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DeviceGate, firmware_arguments, firmware_succeeded, partition_arguments, read_lines,
    };
    use crate::rk_flashing::{model::Device, package::Partition};
    use std::{io::Cursor, path::Path, sync::mpsc};

    #[test]
    fn partial_flashing_preflights_every_image_before_any_di_command() {
        use crate::rk_flashing::package;
        use std::sync::atomic::AtomicBool;
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        std::fs::write(&image, package::tests::package_bytes()).unwrap();
        let parts = package::inspect(&image).unwrap().partitions;
        let stop = AtomicBool::new(false);
        let prepared = package::prepare(&image, &parts, &stop).unwrap();
        let (sender, _receiver) = mpsc::sync_channel(256);
        let mut calls = Vec::new();
        let result = super::write_prepared(
            &prepared,
            &device("100"),
            &stop,
            &sender,
            |arguments, _, _| {
                calls.push(arguments.to_vec());
                assert_eq!(arguments[2], "PL");
                Ok(super::Output {
                    success: true,
                    text: "Partition Info(gpt):\n00 0x00000000 0x00004000 boot".into(),
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(calls.len(), 1);
        calls.clear();
        let success = super::write_prepared(
            &prepared,
            &device("100"),
            &stop,
            &sender,
            |arguments, _, _| {
                calls.push(arguments.to_vec());
                Ok(super::Output {
                    success: true,
                    text: if arguments[2] == "PL" {
                        "Partition Info(gpt):\n00 0x00000000 0x00004000 boot\n01 0x00004000 0x00008000 rootfs".into()
                    } else {
                        "Download image ok.\n".into()
                    },
                })
            },
        ).unwrap();
        assert!(success);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1][2], "DI");
        assert_eq!(calls[1][3], "-boot");
        assert_eq!(calls[2][3], "-rootfs");
        assert!(
            calls
                .iter()
                .all(|args| !args.iter().any(|arg| arg == "UF" || arg == "EF"))
        );
    }

    #[test]
    fn maskrom_never_switches_to_another_usb_target_after_download_boot() {
        use crate::rk_flashing::package;
        use std::sync::atomic::AtomicBool;
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("update.img");
        let mut bytes = package::tests::package_bytes();
        bytes[0x19..0x1d].copy_from_slice(&102u32.to_le_bytes());
        bytes[0x1d..0x21].copy_from_slice(&4u32.to_le_bytes());
        bytes[102..106].copy_from_slice(b"BOOT");
        std::fs::write(&image, bytes).unwrap();
        let parts = package::inspect(&image).unwrap().partitions;
        let stop = AtomicBool::new(false);
        let prepared = package::prepare(&image, &parts, &stop).unwrap();
        let mut maskrom = device("100");
        maskrom.mode = "Maskrom".into();
        let (sender, _receiver) = mpsc::sync_channel(256);
        let mut calls = Vec::new();
        let result =
            super::write_prepared(&prepared, &maskrom, &stop, &sender, |arguments, _, _| {
                calls.push(arguments.to_vec());
                Ok(super::Output {
                    success: true,
                    text: if arguments[0] == "LD" {
                        "List of rockusb connected(1)\nLocationID=200 Mode=Loader".into()
                    } else {
                        "Download boot ok.".into()
                    },
                })
            });
        assert!(result.is_err());
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0][2], "DB");
        assert_eq!(calls[1][0], "LD");
    }

    fn device(location: &str) -> Device {
        Device {
            location: location.into(),
            mode: "Loader".into(),
            serial: String::new(),
        }
    }

    #[test]
    fn one_attempt_per_attachment_and_multiple_boards_never_pick_a_target() {
        let mut gate = DeviceGate::default();
        assert!(gate.next(&[]).is_none());
        assert!(gate.next(&[device("100"), device("200")]).is_none());
        assert_eq!(gate.next(&[device("100")]), Some(device("100")));
        assert!(gate.next(&[device("100")]).is_none());
        assert!(gate.next(&[]).is_none());
        assert_eq!(gate.next(&[device("100")]), Some(device("100")));
    }

    #[test]
    fn whole_package_is_bound_to_a_usb_location_and_keeps_path_as_one_argument() {
        let image = Path::new("C:/firmware files/板卡 update.img");
        let arguments = firmware_arguments(&device("20a"), image);
        assert_eq!(arguments.len(), 4);
        assert_eq!(arguments[0], "-s");
        assert_eq!(arguments[1], "20a");
        assert_eq!(arguments[2], "UF");
        assert_eq!(arguments[3], image.as_os_str());
    }

    #[test]
    fn partition_writes_name_the_partition_and_keep_the_image_as_one_argument() {
        let part = Partition {
            index: 1,
            name: "rootfs".into(),
            size: 10,
            offset: 4096,
            flash_offset: 0,
        };
        let image = Path::new("C:/temp/partition 1.img");
        let arguments = partition_arguments("20a", &part, image);
        assert_eq!(arguments[0], "-s");
        assert_eq!(arguments[1], "20a");
        assert_eq!(arguments[2], "DI");
        assert_eq!(arguments[3], "-rootfs");
        assert_eq!(arguments[4], image.as_os_str());
    }

    #[test]
    fn progress_or_substep_success_is_not_firmware_success() {
        assert!(firmware_succeeded(
            "Check Image... (100%)\nUpgrade firmware ok.\n"
        ));
        assert!(!firmware_succeeded("Download image ok.\n"));
        assert!(!firmware_succeeded("Check Image... (100%)\n"));
        assert!(!firmware_succeeded(
            "Upgrade firmware ok.\nDownload Firmware Fail"
        ));
    }

    #[test]
    fn progress_stream_splits_carriage_returns_and_decodes_gbk() {
        let text = "Download Image... (1%)\rDownload Image... (2%)\r\n完成";
        let encoded = encoding_rs::GBK.encode(text).0.into_owned();
        let (sender, receiver) = mpsc::channel();
        read_lines(Cursor::new(encoded), sender);
        assert_eq!(
            receiver.into_iter().collect::<Vec<_>>(),
            ["Download Image... (1%)", "Download Image... (2%)", "完成"]
        );
    }

    #[test]
    fn cancelled_commands_never_spawn_a_process() {
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(
            super::execute(
                Path::new("missing-upgrade-tool.exe"),
                &[],
                &cancelled,
                std::time::Duration::from_secs(1),
                |_| {},
            )
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_streams_output_and_reaps_timeout_without_hardware() {
        let program =
            std::env::var_os("COMSPEC").unwrap_or_else(|| "C:/Windows/System32/cmd.exe".into());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let mut lines = Vec::new();
        let output = super::execute(
            Path::new(&program),
            &["/D".into(), "/C".into(), "echo Upgrade firmware ok.".into()],
            &cancelled,
            std::time::Duration::from_secs(5),
            |line| lines.push(line),
        )
        .unwrap();
        assert!(output.success);
        assert!(firmware_succeeded(&output.text));
        assert_eq!(lines, ["Upgrade firmware ok."]);
        let started = std::time::Instant::now();
        assert!(
            super::execute(
                Path::new(&program),
                &[
                    "/D".into(),
                    "/C".into(),
                    "for /L %G in (0,0,1) do @rem".into()
                ],
                &cancelled,
                std::time::Duration::from_millis(100),
                |_| {},
            )
            .is_err()
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
