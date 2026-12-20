//! Deploy one program through a Linux serial terminal's command channel.
//! A dropped file or a completed transfer queue never authorizes execution.

use std::{fs::File, io::Read as _, path::PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::{DialogAction, DialogClose, DialogFooter},
    form::{field, v_form},
    input::{Input, InputState},
    notification::Notification,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use sha2::{Digest as _, Sha256};

use super::Workspace;
use crate::app::DeploySerialProgram;
use crate::i18n::t;
use crate::serial::files::quote_path;
use crate::terminal::{TerminalLifecycle, TerminalView, exec_answer};

#[derive(Clone)]
struct Board {
    view: WeakEntity<TerminalView>,
    generation: u64,
    label: String,
    block_size: usize,
}

impl Board {
    fn current(&self, cx: &App) -> Option<Entity<TerminalView>> {
        let view = self.view.upgrade()?;
        let terminal = view.read(cx);
        (terminal.lifecycle(cx) == TerminalLifecycle::Running
            && terminal.generation(cx) == self.generation
            && terminal.serial_drop_ready(cx))
        .then_some(view)
    }

    async fn execute(&self, script: String, cx: &mut AsyncApp) -> Result<String, SharedString> {
        let reply = cx
            .update(|cx| self.current(cx)?.read(cx).exec(script, cx))
            .ok_or_else(|| t!("serial.files.connection_changed"))?;
        exec_answer(reply, cx)
            .await
            .ok_or_else(|| t!("serial.files.connection_changed"))?
            .map_err(SharedString::from)
    }

    // Always ask the serial console itself. A cached SSH or ADB link could
    // still reach the previous board after a cable is moved.
    async fn boot_id(&self, cx: &mut AsyncApp) -> Result<String, SharedString> {
        let reply = cx
            .update(|cx| {
                self.current(cx)?
                    .read(cx)
                    .serial_board_probe(false, false, cx)
            })
            .ok_or_else(|| t!("serial.files.connection_changed"))?;
        let output = exec_answer(reply, cx)
            .await
            .ok_or_else(|| t!("serial.files.connection_changed"))?
            .map_err(SharedString::from)?;
        crate::adb::BoardIdentity::parse(&output)
            .boot_id
            .ok_or_else(|| t!("deploy.identity"))
    }
}

impl Workspace {
    pub(super) fn on_deploy_serial_program(
        &mut self,
        action: &DeploySerialProgram,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.terminals.get(&action.0).map(|panel| panel.read(cx)) else {
            return;
        };
        if panel.is_external() {
            return;
        }
        let host = panel.host();
        let Some(settings) = host.protocol.serial().filter(|s| s.linux_shell) else {
            return;
        };
        let view = panel.terminal();
        let board = Board {
            view: view.downgrade(),
            generation: view.read(cx).generation(cx),
            label: format!("{} · {}", host.name, host.address),
            // Leave room for the serial query's own encoding, pacing and timeout.
            block_size: (settings.baud as usize / 4).clamp(256, 12 * 1024),
        };
        if board.current(cx).is_none() {
            window.push_notification(Notification::warning(t!("serial.shell.busy")), cx);
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("deploy.choose")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Ok([path]) = <[PathBuf; 1]>::try_from(paths) else {
                return;
            };
            let source = cx
                .background_spawn(async move { Program::open(path) })
                .await;
            this.update_in(cx, |_, window, cx| {
                if board.current(cx).is_none() {
                    window.push_notification(
                        Notification::warning(t!("serial.files.connection_changed")),
                        cx,
                    );
                } else if let Ok(program) = source {
                    DeployForm::open(board, program, window, cx);
                } else {
                    window.push_notification(Notification::error(t!("deploy.invalid_source")), cx);
                }
            })
            .ok();
        })
        .detach();
    }
}

struct Program {
    path: PathBuf,
    file: File,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

impl Program {
    fn open(path: PathBuf) -> std::io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file()
            || metadata.len() == 0
            || path.file_name().and_then(|s| s.to_str()).is_none()
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let file = File::open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            path,
            file,
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

enum Phase {
    Ready,
    Uploading(u64),
    Installing,
    Finished(Result<SharedString, SharedString>),
}

struct DeployForm {
    board: Board,
    source: String,
    program: Option<Program>,
    target: Entity<InputState>,
    command: Entity<InputState>,
    run: bool,
    replace: bool,
    phase: Phase,
    error: Option<SharedString>,
    cancelled: bool,
}

impl DeployForm {
    fn open(board: Board, program: Program, window: &mut Window, cx: &mut App) {
        let name = program.path.file_name().unwrap().to_string_lossy();
        let default = format!("/tmp/{name}");
        let form = cx.new(|cx| Self {
            board,
            source: program.path.display().to_string(),
            program: Some(program),
            target: cx.new(|cx| InputState::new(window, cx).default_value(default)),
            command: cx.new(|cx| InputState::new(window, cx)),
            run: false,
            replace: false,
            phase: Phase::Ready,
            error: None,
            cancelled: false,
        });
        window.open_dialog(cx, move |dialog, window, _| {
            let submit = form.clone();
            let cancel = form.clone();
            dialog
                .title(t!("deploy.title"))
                .w(rems(32.).to_pixels(window.rem_size()))
                .max_h(window.viewport_size().height * 0.9)
                .overlay_closable(false)
                .child(form.clone())
                .on_ok(move |_, _, cx| submit.update(cx, |form, cx| form.submit(cx)))
                .on_cancel(move |_, _, cx| {
                    cancel.update(cx, |form, _| {
                        if matches!(form.phase, Phase::Installing) {
                            return false;
                        }
                        form.cancelled = true;
                        true
                    })
                })
        });
    }

    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(self.phase, Phase::Ready) {
            return matches!(self.phase, Phase::Finished(_));
        }
        let path = self.target.read(cx).value();
        let command = self.command.read(cx).value();
        let plan = match Plan::new(&path, self.replace, self.run.then_some(command.as_ref())) {
            Ok(plan) => plan,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return false;
            }
        };
        let Some(program) = self.program.take() else {
            return false;
        };
        self.phase = Phase::Uploading(0);
        self.error = None;
        cx.notify();
        let board = self.board.clone();
        cx.spawn(async move |this, cx| {
            let result = plan.upload(&board, program, &this, cx).await;
            this.update(cx, |form, cx| {
                form.phase = Phase::Finished(result);
                cx.notify();
            })
            .ok();
        })
        .detach();
        false
    }
}

impl Render for DeployForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = matches!(self.phase, Phase::Ready);
        let finished = matches!(self.phase, Phase::Finished(_));
        let mut body = v_flex()
            .gap_3()
            .text_sm()
            .child(self.board.label.clone())
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.source.clone()),
            )
            .child(
                v_form().child(
                    field()
                        .label(t!("deploy.target"))
                        .description(t!("deploy.hint"))
                        .child(
                            Input::new(&self.target)
                                .id("deploy-target")
                                .aria_label(t!("deploy.target"))
                                .disabled(!ready),
                        ),
                ),
            );
        if ready {
            body = body
                .child(
                    Checkbox::new("deploy-replace")
                        .checked(self.replace)
                        .label(t!("deploy.replace"))
                        .on_change(cx.listener(|this, checked, _, cx| {
                            this.replace = *checked;
                            cx.notify();
                        })),
                )
                .child(
                    Checkbox::new("deploy-run")
                        .checked(self.run)
                        .label(t!("deploy.run"))
                        .on_change(cx.listener(|this, checked, _, cx| {
                            this.run = *checked;
                            cx.notify();
                        })),
                )
                .when(self.run, |body| {
                    body.child(
                        v_form().child(
                            field()
                                .label(t!("deploy.command"))
                                .description(t!("deploy.command_hint"))
                                .child(
                                    Input::new(&self.command)
                                        .id("deploy-command")
                                        .aria_label(t!("deploy.command")),
                                ),
                        ),
                    )
                });
        }
        let status = match &self.phase {
            Phase::Ready => self.error.clone().map(Err),
            Phase::Uploading(percent) => Some(Ok(t!("deploy.uploading", percent = percent))),
            Phase::Installing => Some(Ok(t!("deploy.installing"))),
            Phase::Finished(result) => Some(result.clone()),
        };
        let label = if finished {
            t!("deploy.close")
        } else if self.run {
            t!("deploy.commit_run")
        } else {
            t!("deploy.commit")
        };
        body.when_some(status, |body, result| {
            let color = if result.is_err() {
                cx.theme().danger
            } else {
                cx.theme().foreground
            };
            body.child(
                div()
                    .id("deploy-status")
                    .test_support()
                    .role(Role::Status)
                    .text_color(color)
                    .child(result.unwrap_or_else(|message| message)),
            )
        })
        .child(
            DialogFooter::new()
                .when(
                    !finished && !matches!(self.phase, Phase::Installing),
                    |footer| {
                        footer.child(
                            DialogClose::new().trigger(|button| button.label(t!("common.cancel"))),
                        )
                    },
                )
                .child(
                    DialogAction::new().child(
                        Button::new("deploy-commit")
                            .primary()
                            .disabled(!ready && !finished)
                            .label(label),
                    ),
                ),
        )
    }
}

struct Plan {
    parent: String,
    target: String,
    replace: bool,
    command: Option<String>,
    nonce: String,
}

impl Plan {
    fn new(path: &str, replace: bool, command: Option<&str>) -> Result<Self, SharedString> {
        let (parent, _) = path
            .rsplit_once('/')
            .ok_or_else(|| t!("deploy.invalid_target"))?;
        if !path.starts_with('/')
            || parent.is_empty()
            || path.len() > 1024
            || path.contains('\\')
            || path.chars().any(char::is_control)
            || path[1..]
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.') || part.trim() != part)
            || matches!(
                path.split('/').nth(1),
                Some(
                    "bin"
                        | "boot"
                        | "dev"
                        | "etc"
                        | "lib"
                        | "lib64"
                        | "proc"
                        | "sbin"
                        | "sys"
                        | "run"
                )
            )
            || (path.starts_with("/usr/") && !path.starts_with("/usr/local/"))
        {
            return Err(t!("deploy.invalid_target"));
        }
        let command = command
            .map(|text| {
                if text.trim().is_empty() || text.len() > 2048 || text.chars().any(char::is_control)
                {
                    return Err(t!("deploy.invalid_command"));
                }
                Ok(quote_path(text).unwrap())
            })
            .transpose()?;
        Ok(Self {
            parent: quote_path(parent).unwrap(),
            target: quote_path(path).unwrap(),
            replace,
            command,
            nonce: uuid::Uuid::new_v4().simple().to_string(),
        })
    }

    // The command service may choose SSH, ADB or the serial shell. Match the
    // boot ID read directly over serial inside every operation, including commit.
    fn guard(&self, boot: &str) -> String {
        format!(
            r#"umask 077; p={}; t={}; d=./.shelllf-{}; f="$d/program"; [ "$(cat /proc/sys/kernel/random/boot_id)" = '{boot}' ] && cd -P "$p" && [ "$(pwd -P)" = "$p" ]"#,
            self.parent, self.target, self.nonce
        )
    }

    fn available(&self) -> &'static str {
        if self.replace {
            r#"[ ! -L "$t" ] && { [ ! -e "$t" ] || [ -f "$t" ]; }"#
        } else {
            r#"[ ! -L "$t" ] && [ ! -e "$t" ]"#
        }
    }

    fn prepare(&self, boot: &str) -> String {
        format!(
            r#"{} && command -v base64 >/dev/null && command -v sha256sum >/dev/null && if {}; then mkdir "$d" && : > "$f" && printf '{}'; else printf 'skip'; fi"#,
            self.guard(boot),
            self.available(),
            self.nonce
        )
    }

    fn append(&self, boot: &str, data: &str) -> String {
        format!(
            r#"{} && {} && printf '%s' '{data}' | base64 -d >> "$f" && printf '{}'"#,
            self.guard(boot),
            STAGED,
            self.nonce
        )
    }

    fn install(&self, boot: &str, hash: &str) -> String {
        // mv -n may report success after skipping. The staging file must
        // actually have disappeared before any user command is allowed.
        let mode = if self.replace { "-fT" } else { "-nT" };
        let after = match &self.command {
            Some(command) => format!(
                r#"sh -c {command} shelllf "$t" </dev/null; printf '\n{}:%s\n' "$?""#,
                self.nonce
            ),
            None => format!("printf '{}:0'", self.nonce),
        };
        format!(
            r#"{} && {} && {} && sum=$(sha256sum < "$f") && [ "${{sum%% *}}" = '{hash}' ] && chmod +x "$f" && [ -x "$f" ] && mv {mode} "$f" "$t" && [ ! -e "$f" ] && [ ! -L "$t" ] && [ -f "$t" ] && [ -x "$t" ] && rmdir "$d" && {{ {after}; }}"#,
            self.guard(boot),
            STAGED,
            self.available()
        )
    }

    async fn upload(
        &self,
        board: &Board,
        program: Program,
        form: &WeakEntity<DeployForm>,
        cx: &mut AsyncApp,
    ) -> Result<SharedString, SharedString> {
        let boot = board.boot_id(cx).await?;
        update_progress(form, Phase::Uploading(0), cx)?;
        let ready = board.execute(self.prepare(&boot), cx).await?;
        if ready.trim() == "skip" {
            return Err(t!("deploy.skipped"));
        }
        if ready.trim() != self.nonce {
            return Err(t!("deploy.prepare_failed"));
        }
        let result = self.transfer(board, program, &boot, form, cx).await;
        if result.is_err() {
            // Never remove the destination. A lost reply may mean that the
            // install already happened. Cleanup is confined to our own stage.
            let cleanup = format!(
                r#"{} && {} && rm -f "$f" && rmdir "$d""#,
                self.guard(&boot),
                STAGED
            );
            let _ = board.execute(cleanup, cx).await;
        }
        result
    }

    async fn transfer(
        &self,
        board: &Board,
        program: Program,
        boot: &str,
        form: &WeakEntity<DeployForm>,
        cx: &mut AsyncApp,
    ) -> Result<SharedString, SharedString> {
        let mut file = program.file;
        let mut hash = Sha256::new();
        let mut sent = 0;
        while sent < program.size {
            let count = (program.size - sent).min(board.block_size as u64) as usize;
            let data;
            (file, hash, data) = cx
                .background_spawn(async move {
                    let mut bytes = vec![0; count];
                    file.read_exact(&mut bytes)?;
                    if sent + count as u64 == program.size {
                        let metadata = file.metadata()?;
                        if metadata.len() != program.size
                            || metadata.modified().ok() != program.modified
                        {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                    }
                    hash.update(&bytes);
                    std::io::Result::Ok((file, hash, STANDARD.encode(bytes)))
                })
                .await
                .map_err(|_| t!("deploy.invalid_source"))?;
            update_progress(
                form,
                Phase::Uploading(sent.saturating_mul(100) / program.size),
                cx,
            )?;
            let reply = board.execute(self.append(boot, &data), cx).await?;
            if reply.trim() != self.nonce {
                return Err(t!("deploy.upload_failed"));
            }
            sent += count as u64;
        }
        let hash = format!("{:x}", hash.finalize());
        update_progress(form, Phase::Uploading(100), cx)?;
        if board.boot_id(cx).await? != boot {
            return Err(t!("deploy.changed"));
        }
        update_progress(form, Phase::Installing, cx)?;
        let output = board
            .execute(self.install(boot, &hash), cx)
            .await
            .map_err(|error| t!("deploy.unconfirmed", error = error))?;
        self.outcome(&output)
    }

    fn outcome(&self, output: &str) -> Result<SharedString, SharedString> {
        let code = output
            .trim_end()
            .lines()
            .next_back()
            .and_then(|line| line.strip_prefix(&self.nonce))
            .and_then(|value| value.strip_prefix(':'))
            .and_then(|value| value.parse::<u8>().ok());
        match code {
            Some(0) if self.command.is_some() => Ok(t!("deploy.ran")),
            Some(0) => Ok(t!("deploy.done")),
            Some(status) => Err(t!("deploy.command_failed", status = status)),
            None => Err(t!("deploy.install_failed")),
        }
    }
}

const STAGED: &str = r#"[ -d "$d" ] && [ ! -L "$d" ] && [ -f "$f" ] && [ ! -L "$f" ]"#;

fn update_progress(
    form: &WeakEntity<DeployForm>,
    phase: Phase,
    cx: &mut AsyncApp,
) -> Result<(), SharedString> {
    form.update(cx, |form, cx| {
        if form.cancelled {
            return false;
        }
        form.phase = phase;
        cx.notify();
        true
    })
    .unwrap_or(false)
    .then_some(())
    .ok_or_else(|| t!("common.cancel"))
}

#[cfg(test)]
mod tests {
    use super::{Plan, Program};

    const BOOT: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn deployment_rejects_ambiguous_or_protected_paths_and_multiline_commands() {
        for path in [
            "",
            "/",
            "/app",
            "tmp/app",
            "/tmp/",
            "/tmp//app",
            "/tmp/../app",
            "/tmp/./app",
            "/tmp/a\nb",
            "/tmp/a\0b",
            "/root/.ssh/config",
            "/etc/passwd",
            "/proc/self/exe",
            "/usr/bin/sh",
            "/dev/sda",
        ] {
            assert!(Plan::new(path, true, None).is_err(), "{path:?}");
        }
        for command in ["", " ", "echo ok\nexit", "echo \0"] {
            assert!(Plan::new("/tmp/app", false, Some(command)).is_err());
        }
        assert!(Plan::new("/usr/local/bin/app", false, None).is_ok());
    }

    #[test]
    fn only_readable_nonempty_regular_files_can_be_selected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Program::open(dir.path().to_owned()).is_err());
        let path = dir.path().join("app");
        std::fs::write(&path, []).unwrap();
        assert!(Program::open(path.clone()).is_err());
        std::fs::write(&path, [1, 2, 3]).unwrap();
        assert_eq!(Program::open(path).unwrap().size, 3);
    }

    #[test]
    fn deploy_only_never_builds_a_user_command_and_requires_its_own_receipt() {
        let plan = Plan::new("/tmp/a'b $(touch injected)", false, None).unwrap();
        let install = plan.install(BOOT, "digest");
        assert!(install.contains(r#"t='/tmp/a'\''b $(touch injected)'"#));
        assert!(!install.contains("sh -c"));
        assert!(install.contains("chmod +x"));
        assert!(install.contains("mv -nT"));
        for script in [plan.prepare(BOOT), plan.append(BOOT, "YWJj"), install] {
            assert!(script.contains(BOOT));
            assert!(script.contains("/proc/sys/kernel/random/boot_id"));
        }
        assert!(plan.outcome("").is_err());
        assert!(plan.outcome("other:0").is_err());
        assert!(plan.outcome(&format!("{}:1", plan.nonce)).is_err());
        assert!(plan.outcome(&format!("{}:0\n", plan.nonce)).is_ok());
    }

    // Run the exact generated shell fragments inside a private directory.
    // A fixture supplies the boot ID. No serial, ADB or SSH device is used.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_verified_upload_on_the_same_boot_may_run_the_command() {
        use std::{fs, process::Command};
        let temp = tempfile::Builder::new()
            .prefix("shelllf-deploy-")
            .tempdir()
            .unwrap();
        let root = temp.path().canonicalize().unwrap();
        let name = "a'b $(touch injected)";
        let target = root.join(name);
        let ran = root.join("ran");
        let path = target.to_str().unwrap();
        let command = r#"printf '%s' "$1" > ran"#;
        let plan = Plan::new(path, false, Some(command)).unwrap();
        let run = |script: String| {
            let output = Command::new("sh")
                .current_dir(&root)
                .args([
                    "-c",
                    &script.replace("/proc/sys/kernel/random/boot_id", "./boot-id"),
                ])
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        fs::write(root.join("boot-id"), BOOT).unwrap();
        assert_eq!(run(plan.prepare(BOOT)), plan.nonce);
        assert_eq!(
            run(plan.append(BOOT, "IyEvYmluL3NoCmV4aXQgMAo=")),
            plan.nonce
        );
        let digest = "306c6ca7407560340797866e077e053627ad409277d1b9da58106fce4cf717cb";
        assert!(plan.outcome(&run(plan.install(BOOT, "bad"))).is_err());
        fs::write(root.join("boot-id"), "different").unwrap();
        assert!(plan.outcome(&run(plan.install(BOOT, digest))).is_err());
        assert!(!target.exists() && !ran.exists());
        fs::write(root.join("boot-id"), BOOT).unwrap();
        fs::write(&target, "existing").unwrap();
        assert_eq!(run(plan.prepare(BOOT)), "skip");
        assert!(plan.outcome(&run(plan.install(BOOT, digest))).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        assert!(!ran.exists());
        let mut plan = plan;
        plan.replace = true;
        let skipped_move = format!("mv() {{ return 0; }}; {}", plan.install(BOOT, digest));
        assert!(plan.outcome(&run(skipped_move)).is_err());
        assert!(!ran.exists());
        assert_eq!(fs::read(&target).unwrap(), b"existing");
        assert!(plan.outcome(&run(plan.install(BOOT, digest))).is_ok());
        assert_eq!(fs::read(&target).unwrap(), b"#!/bin/sh\nexit 0\n");
        assert_eq!(fs::read_to_string(ran).unwrap(), path);
        assert!(!root.join("injected").exists());
    }
}
