//! ZMODEM in a terminal: `rz` on the other end asks for the files to
//! upload, and files dropped on a remote terminal go to the `rz` typed
//! for them.

use crate::support::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use shellrs::analytics::{Analytics, Counter, Signal};

const TERMINAL: RemoteTerminalId = RemoteTerminalId(INITIAL_WEB_TERMINAL);

/// The seeded workspace, its web-01 terminal running `rz` when it is typed.
fn open(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Arc<FakeTerminalFactory>,
    mpsc::Receiver<Signal>,
) {
    let factory = Arc::new(FakeTerminalFactory::rz());
    let (handle, workspace) =
        open_workspace_with_remote_factory(cx, HostStore::seed(), factory.clone());
    let (sender, signals) = mpsc::channel();
    cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.set_analytics(Analytics::new(sender, true), window, cx)
        });
    })
    .unwrap();
    (handle, workspace, factory, signals)
}

fn screen(workspace: &Entity<Workspace>, cx: &App) -> String {
    workspace
        .read(cx)
        .remote_terminal(TERMINAL)
        .expect("web-01's terminal")
        .read(cx)
        .terminal()
        .read(cx)
        .screen_text(cx)
}

/// ZMODEM counted, the seeded terminals' connections aside.
fn counted(signals: &mpsc::Receiver<Signal>) -> Vec<Counter> {
    signals
        .try_iter()
        .filter_map(|signal| match signal {
            Signal::Count(counter @ (Counter::ZmodemUpload | Counter::ZmodemDownload)) => {
                Some(counter)
            }
            _ => None,
        })
        .collect()
}

async fn running(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    workspace: &Entity<Workspace>,
) {
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        remote_lifecycle(workspace, TERMINAL, cx) == TerminalLifecycle::Running
    })
    .await;
}

/// Type `rz` and Enter in web-01's terminal, and wait for `rz` to start.
async fn start_rz(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    workspace: &Entity<Workspace>,
) {
    running(cx, handle, workspace).await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(("terminal", TERMINAL.0), cx);
        for key in ["r", "z", "enter"] {
            window.press(key, cx);
        }
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        screen(workspace, cx).contains("rz waiting to receive")
    })
    .await;
    // The screen is the emulator's own; the question comes through the
    // terminal's events, a moment later.
    for _ in 0..200 {
        if cx.did_prompt_for_paths() {
            return;
        }
        cx.executor().timer(Duration::from_millis(10)).await;
        cx.run_until_parked();
    }
    panic!("rz asked for no files");
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[gpui_kit::test]
async fn rz_asks_for_the_files_to_upload_and_takes_only_ctrl_c(cx: &mut TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("notes.txt");
    std::fs::write(&file, b"hello").unwrap();
    let (handle, workspace, factory, signals) = open(cx);
    start_rz(cx, handle, &workspace).await;
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple && !options.directories);
        Some(vec![file.clone()])
    });
    // The file offered (ZFILE), and the line saying so.
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        contains(&factory.data(), b"notes.txt")
            && screen(&workspace, cx).contains("正在用 ZMODEM 上传，按 Ctrl+C 取消")
    })
    .await;
    assert_eq!(counted(&signals), [Counter::ZmodemUpload]);

    // Keys would land in the transfer: only Ctrl+C means anything.
    let typed = factory.written_text();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("l", cx);
        window.press("ctrl-c", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        screen(&workspace, cx).contains("已取消")
    })
    .await;
    assert_eq!(factory.written_text(), typed);
    assert!(contains(&factory.data(), &[0x18; 10]), "the cancel");
}

#[gpui_kit::test]
async fn choosing_nothing_cancels_rz(cx: &mut TestAppContext) {
    let (handle, workspace, factory, signals) = open(cx);
    start_rz(cx, handle, &workspace).await;
    cx.simulate_path_prompt_response(|_| None);
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        screen(&workspace, cx).contains("已取消")
    })
    .await;
    assert!(factory.data().starts_with(&[0x18; 10]));
    assert!(counted(&signals).is_empty());
}

/// Drop `paths` on web-01's terminal.
fn drop_on_terminal(cx: &mut TestAppContext, handle: WindowHandle<Root>, paths: Vec<PathBuf>) {
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let position = window.find(("terminal", TERMINAL.0)).bounds().center();
        let paths = gpui_kit::ExternalPaths(paths.into());
        window.dispatch_event(
            gpui_kit::FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui_kit::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
    })
    .unwrap();
}

async fn dropped_files_use_rz(cx: &mut TestAppContext, serial: bool) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("dropped.txt");
    std::fs::write(&file, b"dropped").unwrap();
    let factory = Arc::new(FakeTerminalFactory::rz());
    let mut store = HostStore::empty();
    let draft = if serial {
        HostDraft::serial("console", "COM3", Default::default(), None)
    } else {
        HostDraft::telnet("switch", "example.test", 23, None)
    };
    let host = store.insert_unnotified(draft);
    let (handle, workspace) = open_workspace_with_protocols(
        cx,
        store,
        factory.clone(),
        Arc::new(FixedTelnetTerminalTransportProvider::new(factory.clone())),
        Arc::new(FixedSerialTerminalTransportProvider::new(factory.clone())),
    );
    let (sender, signals) = mpsc::channel();
    cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.set_analytics(Analytics::new(sender, true), window, cx)
        });
        window.dispatch_action(Box::new(ConnectHost(host)), cx);
    })
    .unwrap();
    cx.run_until_parked();
    running(cx, handle, &workspace).await;

    // A folder alone is refused: ZMODEM sends files.
    drop_on_terminal(cx, handle, vec![folder.path().to_path_buf()]);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
    assert_eq!(factory.written_text(), "");

    drop_on_terminal(cx, handle, vec![file, folder.path().to_path_buf()]);
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        contains(&factory.data(), b"dropped.txt")
    })
    .await;
    assert_eq!(factory.written_text(), "rz\r");
    assert!(!cx.did_prompt_for_paths());
    assert_eq!(counted(&signals), [Counter::ZmodemUpload]);
}

#[gpui_kit::test]
async fn files_dropped_on_a_telnet_terminal_use_rz(cx: &mut TestAppContext) {
    dropped_files_use_rz(cx, false).await;
}

#[gpui_kit::test]
async fn files_dropped_on_a_serial_terminal_use_rz(cx: &mut TestAppContext) {
    dropped_files_use_rz(cx, true).await;
}

#[gpui_kit::test]
async fn external_files_switch_tabs_and_upload_only_to_the_drop_target(cx: &mut TestAppContext) {
    let telnet = Arc::new(FakeTerminalFactory::rz());
    let serial = Arc::new(FakeTerminalFactory::rz());
    let mut store = HostStore::empty();
    let console =
        store.insert_unnotified(HostDraft::serial("COM1", "COM1", Default::default(), None));
    let switch = store.insert_unnotified(HostDraft::telnet("switch", "example.test", 23, None));
    let (handle, workspace) = open_workspace_with_protocols(
        cx,
        store,
        Arc::new(FakeTerminalFactory::default()),
        Arc::new(FixedTelnetTerminalTransportProvider::new(telnet.clone())),
        Arc::new(FixedSerialTerminalTransportProvider::new(serial.clone())),
    );
    for (host, id) in [(switch, 1), (console, 2)] {
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(ConnectHost(host)), cx);
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
            remote_lifecycle(&workspace, RemoteTerminalId(id), cx) == TerminalLifecycle::Running
        })
        .await;
    }
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", 2u64), cx);
    });
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("cross-tab.txt");
    std::fs::write(&file, b"target only").unwrap();
    in_frame(cx, handle, |window, cx| {
        let position = window.find(("terminal", 2u64)).bounds().center();
        let paths = gpui_kit::ExternalPaths(vec![file].into());
        window.dispatch_event(
            gpui_kit::FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
        let position = window.find(("terminal-tab", 1u64)).bounds().center();
        window.dispatch_event(
            gpui_kit::FileDropEvent::Pending { position }.to_platform_input(),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find(("terminal", 1u64)).visible());
        assert_eq!(telnet.written_text(), "");
        assert_eq!(serial.written_text(), "");
        let position = window.find(("terminal-tab", 1u64)).bounds().center();
        window.dispatch_event(
            gpui_kit::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        contains(&telnet.data(), b"cross-tab.txt")
    })
    .await;
    assert_eq!(telnet.written_text(), "rz\r");
    assert_eq!(serial.written_text(), "");
    assert!(serial.data().is_empty());
}

struct DropLink {
    ssh: bool,
}

impl shellrs::monitor::MonitorLink for DropLink {
    fn label(&self) -> String {
        "SSH · root@192.0.2.3:22".into()
    }
    fn sample(&mut self, _: &str, _: &std::sync::atomic::AtomicBool) -> Result<String, String> {
        Ok(String::new())
    }
    fn ssh_login(&self) -> Option<HostLogin> {
        self.ssh.then(|| {
            HostLogin::new(
                "192.0.2.3",
                22,
                "root",
                shellrs::host::LoginMethod::NoPassword,
            )
        })
    }
}

struct DropConnector {
    matched: bool,
    calls: AtomicUsize,
}

impl shellrs::monitor::MonitorConnector for DropConnector {
    fn connect(
        &self,
        identity: &str,
        _: &shellrs::host::MonitorSettings,
        _: &[(String, HostLogin)],
        _: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Box<dyn shellrs::monitor::MonitorLink>>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(identity.contains("@@boot_id"), "{identity}");
        if self.matched {
            Ok(Some(Box::new(DropLink { ssh: true })))
        } else {
            Err("no fast route".into())
        }
    }
}

const BOARD: &str = "@@boot_id\n00000000-0000-4000-8000-000000000001\n@@user\nroot\n@@addresses\n192.0.2.3\n@@shelllf_drop_dir\n/home/tester\n@@end_dir\n";

struct SerialFixture {
    handle: WindowHandle<Root>,
    workspace: Entity<Workspace>,
    connector: Arc<DropConnector>,
    line: Arc<FakeTerminalFactory>,
    files: Arc<FakeSftpProvider>,
}

async fn linux_console(cx: &mut TestAppContext, matched: bool, answers: &[&str]) -> SerialFixture {
    let line = Arc::new(FakeTerminalFactory::answering(answers));
    let mut store = HostStore::empty();
    let id = store.insert_unnotified(HostDraft::serial(
        "console",
        "COM3",
        shellrs::host::SerialSettings {
            linux_shell: true,
            ..Default::default()
        },
        None,
    ));
    let files = Arc::new(FakeSftpProvider::default());
    let (handle, workspace) = open_workspace_with_file_transfers(
        cx,
        store,
        Arc::new(FakeTerminalFactory::default()),
        fake_telnet_terminals(),
        Arc::new(FixedSerialTerminalTransportProvider::new(line.clone())),
        files.clone(),
    );
    let connector = Arc::new(DropConnector {
        matched,
        calls: AtomicUsize::new(0),
    });
    cx.update(|cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.set_monitor_connector(connector.clone(), cx)
        })
    });
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(ConnectHost(id)), cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    SerialFixture {
        handle,
        workspace,
        connector,
        line,
        files,
    }
}

async fn dropped_on_linux_serial_uses_verified_route(cx: &mut TestAppContext, matched: bool) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("dropped.txt");
    std::fs::write(&file, b"dropped").unwrap();
    let SerialFixture {
        handle,
        workspace,
        connector,
        line,
        files,
    } = linux_console(cx, matched, &[BOARD]).await;
    drop_on_terminal(cx, handle, vec![file]);
    if matched {
        cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
            !files.requests.lock().unwrap().is_empty()
                && workspace
                    .read(cx)
                    .file_sidebar(RemoteTerminalId(1))
                    .is_some_and(|panel| {
                        panel.read(cx).connection_state() == ConnectionState::Connected
                    })
        })
        .await;
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
        assert_eq!(line.exec_count(), 1);
        assert!(!line.written_text().contains("rz"));
        assert!(!cx.did_prompt_for_paths());
    } else {
        cx.wait_for(handle.into(), Duration::from_secs(8), |_, _| {
            line.written_text().contains("rz")
        })
        .await;
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
        assert!(cx.update(|cx| {
            workspace
                .read(cx)
                .file_sidebar(RemoteTerminalId(1))
                .is_none()
        }));
    }
}

#[gpui_kit::test]
async fn dropped_files_prefer_the_verified_ssh_route_on_a_linux_serial_board(
    cx: &mut TestAppContext,
) {
    dropped_on_linux_serial_uses_verified_route(cx, true).await;
}

#[gpui_kit::test]
async fn dropped_files_fall_back_to_rz_when_no_fast_route_matches(cx: &mut TestAppContext) {
    dropped_on_linux_serial_uses_verified_route(cx, false).await;
}

#[gpui_kit::test]
async fn serial_folder_and_following_drops_share_the_verified_connection(cx: &mut TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("program");
    std::fs::write(&file, b"program").unwrap();
    let next = BOARD.replace("/home/tester", "/mnt/next path");
    let fixture = linux_console(cx, true, &[BOARD, &next]).await;
    let files = &fixture.files;
    let (release, hold) = mpsc::channel();
    *files.hold_connection.lock().unwrap() = Some(hold);
    drop_on_terminal(cx, fixture.handle, vec![folder.path().to_owned()]);
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        !files.events.lock().unwrap().is_empty()
    })
    .await;
    drop_on_terminal(cx, fixture.handle, vec![file.clone()]);
    release.send(()).unwrap();
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        !files.requests.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(fixture.line.exec_count(), 1);
    assert_eq!(
        files.requests.lock().unwrap()[0].sources(),
        &[folder.path().to_owned()]
    );
    let events = files.events.lock().unwrap()[0].clone();
    let finish = || {
        events
            .try_send(SftpEvent::Progress(shellrs::sftp::TransferProgress::new(
                shellrs::sftp::TransferPhase::Completed,
            )))
            .unwrap();
        events.try_send(SftpEvent::Idle).unwrap();
    };
    finish();
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        files.requests.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(
        files.requests.lock().unwrap()[1].destination().as_str(),
        "/home/tester"
    );
    finish();
    drop_on_terminal(cx, fixture.handle, vec![file]);
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        files.requests.lock().unwrap().len() == 3
    })
    .await;
    assert_eq!(
        files.requests.lock().unwrap()[2].destination().as_str(),
        "/mnt/next path"
    );
    assert_eq!(fixture.connector.calls.load(Ordering::SeqCst), 1);
    assert!(!fixture.line.exec_commands()[1].contains("ip -o"));
    assert_eq!(files.events.lock().unwrap().len(), 1);
    assert!(fixture.line.written_text().is_empty());
}

#[gpui_kit::test]
async fn serial_fallback_never_silently_omits_folders_or_sends_large_files(
    cx: &mut TestAppContext,
) {
    let fixture = linux_console(cx, false, &[BOARD]).await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("firmware.img");
    std::fs::File::create(&file)
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    drop_on_terminal(
        cx,
        fixture.handle,
        vec![file.clone(), folder.path().to_owned()],
    );
    cx.wait_for(
        fixture.handle.into(),
        Duration::from_secs(4),
        |window, cx| !window.notifications(cx).is_empty(),
    )
    .await;
    assert!(fixture.line.written_text().is_empty());
    drop_on_terminal(cx, fixture.handle, vec![file]);
    cx.wait_for(
        fixture.handle.into(),
        Duration::from_secs(4),
        |window, cx| {
            window.render_frame(cx);
            window.try_find("ok").is_some()
        },
    )
    .await;
    in_frame(cx, fixture.handle, |window, cx| window.press("escape", cx));
    assert!(fixture.line.written_text().is_empty());
    assert!(fixture.files.requests.lock().unwrap().is_empty());
}

#[gpui_kit::test]
async fn serial_status_follows_cd_and_recovers_files_without_replaying_uploads(
    cx: &mut TestAppContext,
) {
    let changed = BOARD.replace("/home/tester", "/mnt/new");
    let fixture = linux_console(cx, true, &[BOARD, &changed]).await;
    let file = tempfile::NamedTempFile::new().unwrap();
    drop_on_terminal(cx, fixture.handle, vec![file.path().to_owned()]);
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        !fixture.files.requests.lock().unwrap().is_empty()
    })
    .await;
    let events = fixture.files.events.lock().unwrap()[0].clone();
    events
        .try_send(SftpEvent::Progress(
            shellrs::sftp::TransferProgress::new(shellrs::sftp::TransferPhase::Transferring)
                .with_bytes(1024, 4096)
                .with_bytes_per_second(1024),
        ))
        .unwrap();
    cx.wait_for(
        fixture.handle.into(),
        Duration::from_secs(4),
        |window, cx| {
            window.render_frame(cx);
            window.try_find("board-detail").is_some_and(|item| {
                item.label()
                    .is_some_and(|label| label.contains("25%") && label.contains("剩余 3 秒"))
            })
        },
    )
    .await;
    events
        .try_send(SftpEvent::Progress(shellrs::sftp::TransferProgress::new(
            shellrs::sftp::TransferPhase::Completed,
        )))
        .unwrap();
    events.try_send(SftpEvent::Idle).unwrap();
    in_frame(cx, fixture.handle, |window, cx| {
        window.click(("terminal", 1u64), cx);
        window.input("cd /mnt/new", cx);
        window.press("enter", cx);
    });
    cx.wait_for(fixture.handle.into(), Duration::from_secs(6), |_, cx| {
        fixture
            .workspace
            .read(cx)
            .file_sidebar(RemoteTerminalId(1))
            .is_some_and(|panel| panel.read(cx).remote().read(cx).path() == "/mnt/new")
    })
    .await;
    events
        .try_send(SftpEvent::Disconnected("offline".into()))
        .unwrap();
    cx.wait_for(fixture.handle.into(), Duration::from_secs(8), |_, cx| {
        fixture.files.events.lock().unwrap().len() == 2
            && fixture
                .workspace
                .read(cx)
                .file_sidebar(RemoteTerminalId(1))
                .is_some_and(|panel| {
                    panel.read(cx).connection_state() == ConnectionState::Connected
                })
    })
    .await;
    assert_eq!(fixture.files.requests.lock().unwrap().len(), 1);
}

#[gpui_kit::test]
async fn reboot_after_a_fast_drop_never_replays_the_next_file(cx: &mut TestAppContext) {
    let changed = BOARD.replace("000000000001", "000000000002");
    let fixture = linux_console(cx, true, &[BOARD, &changed]).await;
    let file = tempfile::NamedTempFile::new().unwrap();
    drop_on_terminal(cx, fixture.handle, vec![file.path().to_owned()]);
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        !fixture.files.requests.lock().unwrap().is_empty()
    })
    .await;
    let events = fixture.files.events.lock().unwrap()[0].clone();
    events
        .try_send(SftpEvent::Progress(shellrs::sftp::TransferProgress::new(
            shellrs::sftp::TransferPhase::Completed,
        )))
        .unwrap();
    events.try_send(SftpEvent::Idle).unwrap();
    drop_on_terminal(cx, fixture.handle, vec![file.path().to_owned()]);
    cx.wait_for(
        fixture.handle.into(),
        Duration::from_secs(4),
        |window, cx| fixture.line.exec_count() >= 2 && !window.notifications(cx).is_empty(),
    )
    .await;
    assert_eq!(fixture.files.requests.lock().unwrap().len(), 1);
    assert!(fixture.line.written_text().is_empty());
}

#[gpui_kit::test]
async fn input_while_opening_a_serial_file_connection_cancels_the_drop(cx: &mut TestAppContext) {
    let fixture = linux_console(cx, true, &[BOARD]).await;
    let file = tempfile::NamedTempFile::new().unwrap();
    let (release, hold) = mpsc::channel();
    *fixture.files.hold_connection.lock().unwrap() = Some(hold);
    drop_on_terminal(cx, fixture.handle, vec![file.path().to_owned()]);
    cx.wait_for(fixture.handle.into(), Duration::from_secs(4), |_, _| {
        !fixture.files.events.lock().unwrap().is_empty()
    })
    .await;
    in_frame(cx, fixture.handle, |window, cx| {
        window.click(("terminal", 1u64), cx);
        window.input("cd /new", cx);
    });
    release.send(()).unwrap();
    cx.wait_for(
        fixture.handle.into(),
        Duration::from_secs(4),
        |window, cx| !window.notifications(cx).is_empty(),
    )
    .await;
    assert!(fixture.files.requests.lock().unwrap().is_empty());
    assert!(!fixture.line.written_text().contains("rz"));
}
