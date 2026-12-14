use super::{
    AdbConnection, android::MirrorProcess, client::quote, mirror::ScrcpyProcess,
    process::CommandGroup,
};
use crate::i18n::t;
use anyhow::{Result, anyhow, bail};
use std::{
    collections::HashSet,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const START_ACTION: &str = "android.intent.action.MAIN";
const LAUNCHER_CATEGORY: &str = "android.intent.category.LAUNCHER";
const NEW_TASK_FLAGS: &str = "0x18000000";

pub(super) struct AppWindow {
    child: Child,
    group: CommandGroup,
    ended: bool,
}

fn virtual_display(log: &str) -> Option<u32> {
    log.lines().rev().find_map(|line| {
        line.contains("New display:")
            .then(|| line.rsplit_once("(id="))
            .flatten()
            .and_then(|(_, rest)| rest.split_once(')'))
            .and_then(|(id, _)| id.parse().ok())
            .filter(|id| *id > 0)
    })
}

fn wait_for_display(process: &mut ScrcpyProcess, cancel: &AtomicBool) -> Option<u32> {
    let started = Instant::now();
    while !cancel.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(20) {
        if let Ok(Some(log)) = process.diagnostics()
            && let Some(display) = virtual_display(&log)
        {
            return Some(display);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TaskInfo {
    id: u64,
    stack: Option<u64>,
    display: Option<u32>,
    package: Option<String>,
}

fn field<'a>(line: &'a str, field: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(field))?
        .split([' ', '}', ']', '/'])
        .next()
}

fn tasks(output: &str) -> Vec<TaskInfo> {
    let mut tasks = Vec::<TaskInfo>::new();
    let mut current_stack = None;
    let mut current_display = None;
    for line in output.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("Stack id=")
            .or_else(|| trimmed.strip_prefix("RootTask id="))
        {
            current_stack = rest
                .split_whitespace()
                .next()
                .and_then(|id| id.parse().ok());
            current_display = field(rest, "displayId=").and_then(|id| id.parse().ok());
            continue;
        }
        if let Some((_, rest)) = trimmed
            .split_once("TaskRecord{")
            .or_else(|| trimmed.split_once("Task{"))
        {
            let id = rest
                .split_once('#')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|id| id.parse().ok());
            if let Some(id) = id {
                let stack = field(rest, "StackId=")
                    .and_then(|stack| stack.parse().ok())
                    .or(current_stack);
                let package = field(rest, "A=").map(str::to_owned);
                if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                    task.stack = stack;
                    task.display = current_display;
                    if let Some(package) = package {
                        task.package = Some(package);
                    }
                } else {
                    tasks.push(TaskInfo {
                        id,
                        stack,
                        display: current_display,
                        package,
                    });
                }
            }
            continue;
        }
        if let Some((_, rest)) = trimmed.split_once("taskId=")
            && let Some((id, rest)) = rest.split_once(':')
            && let Ok(id) = id.trim().parse::<u64>()
            && let Some(package) = rest.trim().split_once('/').map(|(package, _)| package)
        {
            let stack = field(rest, "StackId=")
                .and_then(|stack| stack.parse().ok())
                .or(current_stack);
            let package = package.trim().to_owned();
            if let Some(task) = tasks.iter_mut().find(|task| task.id == id) {
                task.stack = stack;
                task.display = current_display;
                task.package = Some(package);
            } else {
                tasks.push(TaskInfo {
                    id,
                    stack,
                    display: current_display,
                    package: Some(package),
                });
            }
        }
    }
    tasks
}

fn task_ids(output: &str, package: &str) -> HashSet<u64> {
    tasks(output)
        .into_iter()
        .filter(|task| task.package.as_deref() == Some(package))
        .map(|task| task.id)
        .collect()
}

fn task_stack(output: &str, task: u64) -> Option<TaskInfo> {
    tasks(output)
        .into_iter()
        .find(|candidate| candidate.id == task)
}

fn stack_bounds(output: &str, stack: u64) -> Vec<u64> {
    let mut current = None;
    let mut tasks = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("Stack id=")
            .or_else(|| trimmed.strip_prefix("RootTask id="))
        {
            current = rest
                .split_whitespace()
                .next()
                .and_then(|id| id.parse::<u64>().ok());
            continue;
        }
        if current == Some(stack)
            && let Some((_, rest)) = trimmed.split_once("taskId=")
            && let Some((id, _)) = rest.split_once(':')
            && let Ok(id) = id.trim().parse()
        {
            tasks.push(id);
        }
    }
    tasks
}

fn shell(device: &AdbConnection, script: &str, cancel: &AtomicBool) -> Result<String> {
    let output = device.shell(script, &mut || cancel.load(Ordering::Acquire))?;
    Ok(String::from_utf8(output)?)
}

fn wait_for_task(
    device: &AdbConnection,
    package: &str,
    before: &HashSet<u64>,
    cancel: &AtomicBool,
) -> Result<u64> {
    let started = Instant::now();
    while !cancel.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(5) {
        let output = shell(device, "dumpsys activity activities", cancel)?;
        if let Some(task) = task_ids(&output, package)
            .into_iter()
            .find(|task| !before.contains(task))
        {
            return Ok(task);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(t!("android.app_window_not_found"))
}

fn wait_for_display_task(
    device: &AdbConnection,
    package: &str,
    task: u64,
    display: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let started = Instant::now();
    while !cancel.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(4) {
        let output = shell(device, "am stack list", cancel)?;
        if task_stack(&output, task).is_some_and(|task| {
            task.display == Some(display) && task.package.as_deref() == Some(package)
        }) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(t!("android.app_window_not_on_display", display = display))
}

fn move_existing_task(
    device: &AdbConnection,
    package: &str,
    task: u64,
    display: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let output = shell(device, "am stack list", cancel)?;
    let Some(info) = task_stack(&output, task) else {
        bail!(t!("android.app_window_not_found"));
    };
    if info.display == Some(display) {
        return Ok(());
    }
    let Some(stack) = info.stack else {
        bail!(t!("android.app_window_not_found"));
    };
    if stack_bounds(&output, stack) != [task] {
        bail!(t!("android.app_window_shared_task"));
    }
    shell(
        device,
        &format!("am display move-stack {stack} {display}"),
        cancel,
    )?;
    wait_for_display_task(device, package, task, display, cancel)
}

fn launch_on_main(
    device: &AdbConnection,
    component: &str,
    package: &str,
    display: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let before = task_ids(
        &shell(device, "dumpsys activity activities", cancel)?,
        package,
    );
    shell(
        device,
        &format!(
            "am start --display {display} -f {NEW_TASK_FLAGS} -a {START_ACTION} -c {LAUNCHER_CATEGORY} -n {}",
            quote(component)?
        ),
        cancel,
    )?;
    let task = wait_for_task(device, package, &before, cancel)?;
    move_existing_task(device, package, task, display, cancel)
}

fn open(
    device: &AdbConnection,
    program: &Path,
    package: &str,
    display: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let before = task_ids(
        &shell(device, "dumpsys activity activities", cancel)?,
        package,
    );
    let mut command = Command::new(program);
    command
        .args(["--serial", device.serial()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(adb) = device.program() {
        command.env("ADB", adb);
    }
    if let Some(server) = device.server_socket() {
        command
            .env("ADB_SERVER_SOCKET", server)
            .arg("--force-adb-forward");
    }
    command
        .args([
            "--no-window",
            "--no-audio",
            "--no-video",
            &format!("--display-id={display}"),
        ])
        .arg(format!("--start-app={package}"));
    let (child, group) = CommandGroup::spawn(&mut command)?;
    group.terminate_on_close()?;
    let mut window = AppWindow {
        child,
        group,
        ended: false,
    };
    let result = (|| {
        let task = wait_for_task(device, package, &before, cancel)?;
        wait_for_display_task(device, package, task, display, cancel)
    })();
    window.stop();
    result
}

pub(super) fn launch(
    device: &AdbConnection,
    process: &mut ScrcpyProcess,
    component: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let Some(display) = wait_for_display(process, cancel) else {
        bail!(t!("android.app_window_display_missing"));
    };
    let package = component
        .split_once('/')
        .map(|(package, _)| package)
        .ok_or_else(|| anyhow!(t!("android.invalid_package")))?;
    if let Err(error) = launch_on_main(device, component, package, display, cancel) {
        tracing::warn!(
            %error,
            "Direct app window launch failed; retrying through scrcpy"
        );
        if let Err(error) = open(device, process.executable(), package, display, cancel) {
            bail!(t!("android.failed", error = error));
        }
    }
    Ok(())
}

impl MirrorProcess for AppWindow {
    fn poll(&mut self) -> Result<bool> {
        if self.ended {
            return Ok(false);
        }
        if self.child.try_wait()?.is_some() {
            self.ended = true;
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

impl Drop for AppWindow {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STACKS: &str = "Stack id=1 bounds=[0,0][480,800] displayId=0 userId=0\n  taskId=6: com.example.app/com.example.app.Main bounds=[0,0][480,800] userId=0 visible=true\nStack id=0 bounds=[0,0][480,800] displayId=0 userId=0\n  taskId=5: com.other.app/com.other.app.Main bounds=[0,0][480,800] userId=0\n";

    #[test]
    fn only_a_task_that_contains_just_the_app_may_move() {
        assert_eq!(stack_bounds(STACKS, 1), [6]);
        assert_eq!(stack_bounds(STACKS, 0), [5]);
        assert_eq!(stack_bounds(STACKS, 9), Vec::<u64>::new());
        let info = task_stack(STACKS, 6).unwrap();
        assert_eq!(info.stack, Some(1));
        assert_eq!(info.display, Some(0));
        assert_eq!(info.package.as_deref(), Some("com.example.app"));
    }

    #[test]
    fn tasks_found_on_the_main_screen_are_distinguished_from_new_ones() {
        let before = task_ids(STACKS, "com.example.app");
        assert_eq!(before, HashSet::from([6]));
        let after = STACKS.replace(
            "Stack id=1 bounds=[0,0][480,800] displayId=0",
            "Stack id=1 bounds=[0,0][480,800] displayId=1",
        ) + "Stack id=2 bounds=[0,0][480,800] displayId=0 userId=0\n  taskId=7: com.example.app/com.example.app.Main\n";
        assert_eq!(task_ids(&after, "com.example.app"), HashSet::from([6, 7]));
        assert_eq!(
            task_stack(&after, 7).unwrap().package.as_deref(),
            Some("com.example.app")
        );
    }

    #[test]
    fn scrcpy_reports_the_new_virtual_display_even_after_other_lines() {
        let log = "[server] INFO: New display: 480x800/180 (id=1)\nINFO: Texture: 480x800\n";
        assert_eq!(virtual_display(log), Some(1));
        assert_eq!(virtual_display("INFO: Texture: 480x800"), None);
    }
}
