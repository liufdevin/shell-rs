use crate::support::*;
use gpui_kit::Focusable as _;
use shellrs::{
    app::RemoteAction,
    cli::Secret,
    remote::{
        Backend, Catalog, Command, Connected, Device, Network, NetworkMode, NetworkProgress,
        NetworkStage, Operation, Reply, Server, Target,
    },
    secrets::{InMemorySecretStore, SecretRef, SecretStore},
};
use std::sync::atomic::{AtomicBool, AtomicUsize};

#[gpui_kit::test]
async fn remote_login_edit_prefills_saved_password_and_opt_out_removes_it(cx: &mut TestAppContext) {
    let secrets = Arc::new(InMemorySecretStore::default());
    let (handle, workspace) =
        open_workspace_with_store(cx, HostStore::empty().with_secrets(secrets.clone()));
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx))
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), true),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(format!("remote-server-row-{}", server.id), cx)
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window.try_find("remote-password").is_none()
                && window.try_find("remote-catalog-dialog").is_none()
        )
    });
    dispatch(cx, handle, Command::Edit(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-loading-password").is_none()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("remote-password").value(), None);
        window.click("remote-remember-password", cx);
    });
    in_frame(cx, handle, |window, cx| window.click("remote-login", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace.read(cx).remote_management().read(cx).is_busy()
            && secrets
                .get(&SecretRef::credential(format!(
                    "remote-management:{}",
                    server.id
                )))
                .unwrap()
                .is_none()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-password").is_none())
    });
}

#[gpui_kit::test]
fn remote_login_without_a_keychain_shows_validation_and_disables_saving(cx: &mut TestAppContext) {
    let (handle, _) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    in_frame(cx, handle, |window, cx| window.click("remote-add", cx));
    in_frame(cx, handle, |window, cx| {
        assert!(!enabled(&window.find("remote-remember-password")));
        assert_eq!(
            window.find("remote-remember-password").checked(),
            Some(false)
        );
        assert_eq!(window.find("remote-server-url").value(), Some(""));
        window.click("remote-login", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("remote-form-error").visible());
        assert!(window.find("remote-login").bounds().bottom() <= px(750.));
        window.press("escape", cx);
    });
}

#[derive(Default)]
struct FakeRemote {
    active: Mutex<Option<Connected>>,
    requested_modes: Mutex<Vec<NetworkMode>>,
    calls: Mutex<Vec<String>>,
    fail: AtomicBool,
    fail_login: AtomicBool,
    fail_logout: AtomicBool,
    moved: AtomicBool,
    offline: AtomicBool,
    slow_connect: AtomicBool,
    connect_progress: Mutex<Option<NetworkProgress>>,
    fail_diagnostic: AtomicBool,
    diagnostic_transport: Mutex<Option<shellrs::remote::Transport>>,
    stale_diagnostic: AtomicBool,
    hold_paths: AtomicBool,
    fail_paths: AtomicBool,
    path_calls: AtomicUsize,
    hold_poll: AtomicBool,
    poll_calls: AtomicUsize,
}

impl Backend for FakeRemote {
    fn paths(&self, connection: &Connected) -> anyhow::Result<shellrs::remote::PathSnapshot> {
        let transport = self
            .diagnostic_transport
            .lock()
            .unwrap()
            .unwrap_or(shellrs::remote::Transport::Direct);
        let routes: Vec<_> = connection
            .devices
            .iter()
            .map(|target| {
                serde_json::json!({
                    "ipv4":target.virtual_ip,
                    "path_len":match transport {
                        shellrs::remote::Transport::Direct => Some(1),
                        shellrs::remote::Transport::Relay => Some(2),
                        shellrs::remote::Transport::Unknown => None,
                    }
                })
            })
            .collect();
        let snapshot = shellrs::remote::PathSnapshot::from_core(connection, &routes, &[]);
        self.path_calls.fetch_add(1, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while self.hold_paths.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        anyhow::ensure!(
            !self.fail_paths.load(Ordering::SeqCst),
            "fixture_rpc_unavailable"
        );
        Ok(snapshot)
    }

    fn perform(&self, operation: Operation) -> Reply {
        let mut reply = Reply::default();
        match operation {
            Operation::Login(server, password) => {
                assert_eq!(password.expose(), "test password");
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("login:{}", server.id));
                if self.fail_login.load(Ordering::SeqCst) {
                    reply.error = Some("http_401".into());
                    reply.logged_out = Some(server.id);
                } else {
                    let mut catalog = Catalog::default();
                    catalog.name = "测试客户".into();
                    for (id, name) in [("one", "客户一"), ("two", "客户二")] {
                        let mut network = Network::default();
                        network.network_id = id.into();
                        network.name = name.into();
                        network.enabled = true;
                        network.subnet = "10.215.0.0/24".into();
                        network.device_count = 25;
                        catalog.networks.push(network);
                    }
                    for index in 0..25 {
                        let mut device = Device::default();
                        device.device_id = format!("board-{index:02}");
                        device.display_name = format!("开发板-{index:02}");
                        device.customer_name = "测试客户".into();
                        device.virtual_ip =
                            Some(format!("10.215.0.{}", index + 11).parse().unwrap());
                        device.network_id = if index == 0 { "one" } else { "two" }.into();
                        if index == 0 {
                            device.status = "online".into();
                        }
                        device.enabled = true;
                        device.expires_at = 4102444800000;
                        catalog.devices.push(device);
                    }
                    reply.catalog = Some((server.id, catalog));
                }
            }
            Operation::ConnectMode(server, network, mode) => {
                self.requested_modes.lock().unwrap().push(mode);
                let mut reply = self.perform(Operation::Connect(server, network));
                if let Some(connection) = self.active.lock().unwrap().as_mut() {
                    connection.mode = mode;
                }
                reply.connection = self.active.lock().unwrap().clone();
                return reply;
            }
            Operation::Connect(server, network) => {
                let mut active = self.active.lock().unwrap();
                if let Some(old) = active.take() {
                    self.calls
                        .lock()
                        .unwrap()
                        .push(format!("stop:{}", old.network));
                }
                if self.fail.load(Ordering::SeqCst) {
                    reply.error = Some("network_launch_cancelled".into());
                } else {
                    if self.slow_connect.load(Ordering::SeqCst) {
                        *self.connect_progress.lock().unwrap() =
                            Some(NetworkProgress::new(NetworkStage::StartingCore));
                        let deadline = std::time::Instant::now() + Duration::from_secs(10);
                        while self.slow_connect.load(Ordering::SeqCst)
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::yield_now();
                        }
                    }
                    self.calls.lock().unwrap().push(format!("start:{network}"));
                    *active = Some(Connected::new(
                        server,
                        network.clone(),
                        network,
                        "10.215.0.2".parse().unwrap(),
                        vec![Target::new(
                            "board-00".into(),
                            "开发板-00".into(),
                            "10.215.0.11".parse().unwrap(),
                        )],
                    ));
                    *self.connect_progress.lock().unwrap() = None;
                }
            }
            Operation::Logout(id) => {
                if self.fail_logout.load(Ordering::SeqCst) {
                    reply.error = Some("network_stop_timeout".into());
                } else {
                    let mut active = self.active.lock().unwrap();
                    if active.as_ref().is_some_and(|active| active.server == id) {
                        *active = None;
                    }
                    self.calls.lock().unwrap().push(format!("logout:{id}"));
                    reply.logged_out = Some(id);
                }
            }
            Operation::OpenScreen(server, device) => {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("screen:{server}:{device}"));
                if self.offline.load(Ordering::SeqCst) {
                    reply.error = Some("not_ready".into());
                } else {
                    reply.screen = Some(shellrs::remote::RemoteScreenSession {
                        server_id: server,
                        device_id: device.clone(),
                        device_name: format!("开发板 ({device})"),
                        url: format!("https://example.test/#device={device}&access=testtoken"),
                        fallback_bearer: None,
                    });
                }
            }
            Operation::OpenDebugScreen { url, device_id, .. } => {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("debug:{url}:{device_id}"));
                if self.offline.load(Ordering::SeqCst) {
                    reply.error = Some("debug_unavailable".into());
                } else {
                    reply.screen = Some(shellrs::remote::RemoteScreenSession {
                        server_id: format!("debug:{url}"),
                        device_id: "0123456789abcdef0123456789abcdef".into(),
                        device_name: device_id,
                        url: format!("{url}/#device=0123456789abcdef0123456789abcdef&access=dbg"),
                        fallback_bearer: None,
                    });
                }
            }
            Operation::Register { url, username, .. } => {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("register:{url}:{username}"));
                if self.fail.load(Ordering::SeqCst) {
                    reply.error = Some("conflict".into());
                } else {
                    reply.registered = Some(username);
                }
            }
            Operation::Refresh(server) => {
                let mut active = self.active.lock().unwrap();
                if let Some(active) = active.as_mut().filter(|active| active.server == server) {
                    let mut catalog = Catalog::default();
                    if self.offline.load(Ordering::SeqCst) {
                        active.devices.clear();
                    } else {
                        let ip = if self.moved.load(Ordering::SeqCst) {
                            "10.215.0.99"
                        } else {
                            "10.215.0.11"
                        };
                        let mut device = Device::default();
                        device.device_id = "board-00".into();
                        device.display_name = "Renamed".into();
                        device.virtual_ip = Some(ip.parse().unwrap());
                        device.network_id = active.network.clone();
                        device.enabled = true;
                        device.expires_at = 4102444800000;
                        catalog.devices.push(device);
                        active.devices = vec![Target::new(
                            "board-00".into(),
                            "Renamed".into(),
                            ip.parse().unwrap(),
                        )];
                    }
                    reply.catalog = Some((server, catalog));
                }
            }
            Operation::Resolve(server, device, user, terminal) => {
                self.calls.lock().unwrap().push(format!("resolve:{device}"));
                let active = self.active.lock().unwrap();
                if let Some(active) = active.as_ref().filter(|active| active.server == server)
                    && let Some(target) = active
                        .devices
                        .iter()
                        .find(|target| target.device_id == device)
                {
                    reply.resolved = Some(shellrs::remote::ResolvedSsh {
                        alias: shellrs::remote::device_alias(
                            "https://example.test",
                            &active.network,
                            &device,
                        ),
                        server,
                        network: active.network.clone(),
                        device,
                        user,
                        terminal,
                        address: target.virtual_ip.to_string(),
                        name: target.display_name.clone(),
                    });
                } else {
                    reply.error = Some("device_unavailable".into());
                }
            }
            Operation::Disconnect | Operation::Shutdown => *self.active.lock().unwrap() = None,
            Operation::Poll => {
                self.poll_calls.fetch_add(1, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while self.hold_poll.load(Ordering::SeqCst) && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Operation::Diagnose(server, selected) => {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("diagnose:{server}:{}", selected.join(",")));
                if self.fail_diagnostic.load(Ordering::SeqCst) {
                    reply.error = Some("diagnostic_failed".into());
                } else if let Some(active) = self
                    .active
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|active| active.server == server)
                {
                    let mut local = shellrs::remote::LocalDiagnostic::default();
                    local.adapter_ready = true;
                    local.core_running = true;
                    local.rpc_ready = true;
                    let mut devices: Vec<shellrs::remote::DeviceDiagnostic> = active.devices.iter().filter(|target| selected.is_empty() || selected.contains(&target.device_id)).map(|target| {
                        serde_json::from_value(serde_json::json!({
                            "deviceId": target.device_id, "virtualIp": target.virtual_ip,
                            "tcp22": {"status":"open", "latencyMs":12.4},
                            "icmp": {"status":"timeout", "latencyMs":null},
                            "path": {"transport":"direct", "hops":1, "routeLatencyMs":11.0, "tunnelProtocol":"udp"}
                        })).unwrap()
                    }).collect();
                    if let Some(transport) = *self.diagnostic_transport.lock().unwrap() {
                        for device in &mut devices {
                            device.path.transport = transport;
                            device.path.hops = match transport {
                                shellrs::remote::Transport::Direct => Some(1),
                                shellrs::remote::Transport::Relay => Some(2),
                                shellrs::remote::Transport::Unknown => None,
                            };
                        }
                    }
                    if active.mode == NetworkMode::PortForward {
                        local.adapter_ready = false;
                        for device in &mut devices {
                            device.icmp = shellrs::remote::Measurement::default();
                        }
                    }
                    let mut report = shellrs::remote::DiagnosticReport::new(active, local, devices);
                    if self.stale_diagnostic.load(Ordering::SeqCst) {
                        report.checked_at = 0;
                    }
                    reply.diagnostics = Some(report);
                }
            }
            _ => panic!("credential operations must not reach the network backend"),
        }
        reply.connection = self.active.lock().unwrap().clone();
        reply
    }

    fn progress(&self) -> Option<NetworkProgress> {
        self.connect_progress.lock().unwrap().clone()
    }
}

fn dispatch(cx: &mut TestAppContext, handle: WindowHandle<Root>, command: Command) {
    in_frame(cx, handle, |window, cx| {
        window.click("remote-search", cx);
        window.dispatch_action(Box::new(RemoteAction(command)), cx);
    });
}

async fn open_connected_remote(
    cx: &mut TestAppContext,
    factory: Arc<dyn TerminalTransportFactory>,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Arc<FakeRemote>,
    Server,
) {
    let (handle, workspace) = open_workspace_with_remote_factory(cx, HostStore::empty(), factory);
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    let service = cx.update(|cx| workspace.read(cx).remote_management().clone());
    cx.update(|cx| service.update(cx, |service, cx| service.set_backend(backend.clone(), cx)));
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).is_logged_in(&server.id)
    })
    .await;
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_some() && !service.read(cx).is_busy()
    })
    .await;
    (handle, workspace, backend, server)
}

async fn hold_network_poll(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    workspace: &Entity<Workspace>,
    backend: &Arc<FakeRemote>,
) {
    let count = backend.poll_calls.load(Ordering::SeqCst);
    backend.hold_poll.store(true, Ordering::SeqCst);
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.run(Operation::Poll, cx));
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        backend.poll_calls.load(Ordering::SeqCst) > count
    })
    .await;
}

#[gpui_kit::test]
async fn background_network_polls_leave_dialog_buttons_enabled_and_queue_disconnect(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, backend, server) =
        open_connected_remote(cx, Arc::new(FakeTerminalFactory::default())).await;
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    hold_network_poll(cx, handle, &workspace, &backend).await;
    for _ in 0..3 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        in_frame(cx, handle, |window, cx| {
            for id in [
                "remote-view-device-paths",
                "remote-diagnose",
                "remote-refresh",
                "remote-disconnect",
            ] {
                assert!(
                    enabled(&window.find(id)),
                    "{id} must stay enabled during a background poll"
                );
            }
            assert!(!workspace.read(cx).remote_management().read(cx).is_busy());
        });
    }
    in_frame(cx, handle, |window, cx| {
        window.click("remote-disconnect", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(workspace.read(cx).remote_management().read(cx).is_busy());
        assert!(!enabled(&window.find("remote-disconnect")));
        window.within("dialog-close").click("close", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-catalog-dialog").is_none())
    });
    backend.hold_poll.store(false, Ordering::SeqCst);
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        let service = workspace.read(cx).remote_management().read(cx);
        service.connection().is_none() && !service.is_busy()
    })
    .await;
}

#[gpui_kit::test]
async fn device_paths_can_open_and_close_during_a_background_poll(cx: &mut TestAppContext) {
    let (handle, workspace, backend, server) =
        open_connected_remote(cx, Arc::new(FakeTerminalFactory::default())).await;
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    hold_network_poll(cx, handle, &workspace, &backend).await;
    in_frame(cx, handle, |window, cx| {
        window.click("remote-view-device-paths", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("remote-device-count").visible());
        assert!(enabled(&window.find("remote-ssh-board-00")));
        window.within("dialog-close").click("close", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-catalog-dialog").is_none())
    });
    backend.hold_poll.store(false, Ordering::SeqCst);
}

struct DelayedSsh {
    ready: Arc<AtomicBool>,
}

impl TerminalTransportFactory for DelayedSsh {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(Self {
            ready: self.ready.clone(),
        })
    }
}

impl TerminalTransport for DelayedSsh {
    fn run(
        self: Box<Self>,
        _: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: async_channel::Sender<TerminalTransportEvent>,
    ) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !self.ready.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            if matches!(
                commands.recv_timeout(Duration::from_millis(1)),
                Ok(TerminalTransportCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                return Ok(());
            }
        }
        events.send_blocking(TerminalTransportEvent::Started)?;
        while let Ok(command) = commands.recv() {
            if matches!(command, TerminalTransportCommand::Shutdown) {
                break;
            }
        }
        Ok(())
    }
}

#[gpui_kit::test]
async fn ssh_start_and_reconnect_do_not_steal_catalog_focus_or_block_close(
    cx: &mut TestAppContext,
) {
    let ready = Arc::new(AtomicBool::new(false));
    let (handle, workspace, _, server) = open_connected_remote(
        cx,
        Arc::new(DelayedSsh {
            ready: ready.clone(),
        }),
    )
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| {
                service.run(
                    Operation::Resolve(server.id.clone(), "board-00".into(), "root".into(), None),
                    cx,
                )
            });
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            remote_lifecycle(&workspace, RemoteTerminalId(1), cx),
            TerminalLifecycle::Starting
        );
        assert!(window.find("remote-catalog-dialog").visible());
        assert_ne!(window.find(("terminal", 1u64)).focused(), Some(true));
        window.within("dialog-close").click("close", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-catalog-dialog").is_none())
    });
    ready.store(true, Ordering::SeqCst);
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(1), cx) == TerminalLifecycle::Running
    })
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        let panel = workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .clone();
        panel.update(cx, |panel, cx| panel.reconnect(window, cx));
    })
    .unwrap();
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("remote-catalog-dialog").visible());
        assert_ne!(window.find(("terminal", 1u64)).focused(), Some(true));
        window.press("escape", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-catalog-dialog").is_none())
    });
}

#[gpui_kit::test]
async fn invalidated_remote_terminals_are_not_stopped_repeatedly_and_error_dialogs_close(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, backend, server) =
        open_connected_remote(cx, Arc::new(FakeTerminalFactory::default())).await;
    dispatch(
        cx,
        handle,
        Command::Ssh {
            server: server.id.clone(),
            device: "board-00".into(),
            user: "root".into(),
        },
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(1), cx) == TerminalLifecycle::Running
    })
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        window.click("remote-disconnect", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_none()
            && remote_lifecycle(&workspace, RemoteTerminalId(1), cx) != TerminalLifecycle::Running
    })
    .await;
    let terminal = cx.update(|cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .clone()
    });
    let generation = cx.update(|cx| terminal.read(cx).generation(cx));
    for _ in 0..3 {
        let count = backend.poll_calls.load(Ordering::SeqCst);
        cx.update(|cx| {
            workspace
                .read(cx)
                .remote_management()
                .clone()
                .update(cx, |service, cx| service.run(Operation::Poll, cx))
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
            backend.poll_calls.load(Ordering::SeqCst) > count
        })
        .await;
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
    }
    in_frame(cx, handle, |window, cx| {
        assert_eq!(terminal.read(cx).generation(cx), generation);
        assert_eq!(
            terminal
                .read(cx)
                .screen_text(cx)
                .matches("[已断开连接]")
                .count(),
            1
        );
        window.within("dialog-close").click("close", cx);
    });
    backend.fail.store(true, Ordering::SeqCst);
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        window.click("remote-connect-one", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !workspace.read(cx).remote_management().read(cx).is_busy()
            && window
                .find("remote-status")
                .label()
                .is_some_and(|label| label.contains("取消"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.within("dialog-close").click("close", cx)
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-catalog-dialog").is_none())
    });
}

#[gpui_kit::test]
async fn remote_paths_load_on_connect_refresh_without_diagnostics_and_discard_old_connections(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1100.), px(850.)));
    let backend = Arc::new(FakeRemote::default());
    backend.hold_paths.store(true, Ordering::SeqCst);
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    let service = cx.update(|cx| workspace.read(cx).remote_management().clone());
    cx.update(|cx| service.update(cx, |service, cx| service.set_backend(backend.clone(), cx)));
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).is_logged_in(&server.id)
    })
    .await;
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !service.read(cx).is_busy() && backend.path_calls.load(Ordering::SeqCst) > 0
    })
    .await;
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find("remote-current-paths")
                .label()
                .unwrap()
                .contains("正在查询")
        );
        assert!(enabled(&window.find("remote-disconnect")));
    });
    backend.hold_paths.store(false, Ordering::SeqCst);
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .find("remote-current-paths")
            .label()
            .is_some_and(|label| label.contains("P2P 直连 1 台"))
    })
    .await;
    let count = backend.path_calls.load(Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(backend.path_calls.load(Ordering::SeqCst), count);
    *backend.diagnostic_transport.lock().unwrap() = Some(shellrs::remote::Transport::Relay);
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !service.read(cx).is_busy()
            && window
                .find("remote-current-paths")
                .label()
                .is_some_and(|label| label.contains("P2P 直连 0 台 · 中继 1 台"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("remote-view-device-paths", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-device-path-board-00").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find("remote-device-path-board-00")
                .label()
                .unwrap()
                .contains("中继（2 跳）")
        );
        assert!(window.try_find("remote-network-diagnostic").is_none());
    });
    backend.fail_paths.store(true, Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .find("remote-current-paths")
            .label()
            .is_some_and(|label| label.contains("中继 0 台 · 未确定 1 台"))
    })
    .await;
    backend.fail_paths.store(false, Ordering::SeqCst);
    backend.hold_paths.store(true, Ordering::SeqCst);
    let count = backend.path_calls.load(Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        backend.path_calls.load(Ordering::SeqCst) > count && !service.read(cx).is_busy()
    })
    .await;
    // A connection may stop externally while its details modal owns focus.
    in_frame(cx, handle, |window, cx| {
        workspace.read(cx).focus_handle(cx).dispatch_action(
            &RemoteAction(Command::DisconnectServer(server.id.clone())),
            window,
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_none()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-current-paths").is_none())
    });
    // Close details before the user reconnects from the underlying server list.
    for _ in 0..2 {
        in_frame(cx, handle, |window, cx| window.press("escape", cx));
    }
    *backend.diagnostic_transport.lock().unwrap() = Some(shellrs::remote::Transport::Direct);
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_some() && !service.read(cx).is_busy()
    })
    .await;
    assert!(service.read_with(cx, |service, _| service.paths(&server.id).is_none()));
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    backend.hold_paths.store(false, Ordering::SeqCst);
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !service.read(cx).is_busy()
            && window
                .find("remote-current-paths")
                .label()
                .is_some_and(|label| label.contains("P2P 直连 1 台 · 中继 0 台"))
    })
    .await;
    assert!(
        !backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("diagnose:"))
    );
    // A connection may stop externally while its details modal owns focus.
    in_frame(cx, handle, |window, cx| {
        workspace.read(cx).focus_handle(cx).dispatch_action(
            &RemoteAction(Command::DisconnectServer(server.id.clone())),
            window,
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_none()
    })
    .await;
    let count = backend.path_calls.load(Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(backend.path_calls.load(Ordering::SeqCst), count);
}

#[gpui_kit::test]
async fn remote_diagnostics_show_tcp_path_and_separate_latencies_and_clear_on_network_change(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1100.), px(850.)));
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    let service = cx.update(|cx| workspace.read(cx).remote_management().clone());
    cx.update(|cx| service.update(cx, |service, cx| service.set_backend(backend.clone(), cx)));
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).is_logged_in(&server.id)
    })
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        assert!(!enabled(&window.find("remote-diagnose")));
        assert!(!enabled(&window.find("remote-diagnose-board-00")));
        window.press("escape", cx);
    });
    dispatch(
        cx,
        handle,
        Command::ConnectServerMode(server.id.clone(), "one".into(), NetworkMode::Tun),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_some() && !service.read(cx).is_busy()
    })
    .await;
    assert!(
        !backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("diagnose:"))
    );
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-network-paths").is_none());
    });
    for (transport, expected) in [
        (
            shellrs::remote::Transport::Relay,
            "P2P 直连 0 台 · 中继 1 台 · 未确定 0 台",
        ),
        (
            shellrs::remote::Transport::Unknown,
            "P2P 直连 0 台 · 中继 0 台 · 未确定 1 台",
        ),
        (
            shellrs::remote::Transport::Direct,
            "P2P 直连 1 台 · 中继 0 台 · 未确定 0 台",
        ),
    ] {
        *backend.diagnostic_transport.lock().unwrap() = Some(transport);
        in_frame(cx, handle, |window, cx| window.click("remote-diagnose", cx));
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
            !service.read(cx).is_busy()
                && window
                    .try_find("remote-network-paths")
                    .is_some_and(|paths| {
                        paths.label().is_some_and(|label| label.contains(expected))
                    })
        })
        .await;
        in_frame(cx, handle, |window, _| {
            let paths = window.find("remote-network-paths");
            assert!(paths.visible());
            assert!(paths.bounds().bottom() <= window.find("remote-catalog-search").bounds().top());
            assert!(paths.bounds().left() >= window.find("remote-catalog-dialog").bounds().left());
        });
    }
    backend.stale_diagnostic.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| window.click("remote-diagnose", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !service.read(cx).is_busy()
            && window
                .find("remote-network-paths")
                .label()
                .is_some_and(|label| label.contains("过期") && !label.contains("P2P 直连 1"))
    })
    .await;
    backend.stale_diagnostic.store(false, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.click("remote-view-device-paths", cx)
    });
    in_frame(cx, handle, |window, cx| window.click("remote-diagnose", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).diagnostics(&server.id).is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let local = window.find("remote-network-diagnostic");
        assert!(local.label().unwrap().contains("虚拟网卡：就绪"));
        assert!(local.label().unwrap().contains("组网核心：就绪"));
        let result = window.find("remote-device-diagnostic-board-00");
        let label = result.label().unwrap();
        assert!(label.contains("TCP 22：可达"), "{label}");
        assert!(
            label.contains("直连") && label.contains("ICMP RTT：超时"),
            "{label}"
        );
        assert!(
            label.contains("TCP 建立：12.4 ms") && label.contains("路由估算：11.0 ms"),
            "{label}"
        );
        assert!(enabled(&window.find("remote-ssh-board-00")));
        assert!(result.bounds().left() >= window.find("remote-catalog-dialog").bounds().left());
        assert!(window.find("remote-page-next").bounds().bottom() <= px(850.));
    });
    backend.fail_diagnostic.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.click("remote-diagnose-board-00", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !service.read(cx).is_busy()
            && window
                .find("remote-status")
                .label()
                .is_some_and(|label| label.contains("网络检测未完成"))
    })
    .await;
    assert!(service.read_with(cx, |service, _| service.connection().is_some()));
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .try_find("remote-device-diagnostic-board-00")
                .is_none()
        )
    });
    backend.fail_diagnostic.store(false, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.click("remote-diagnose-board-00", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).diagnostics(&server.id).is_some()
    })
    .await;
    backend.moved.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| window.click("remote-refresh", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .find("remote-device-diagnostic-board-00")
            .label()
            .is_some_and(|label| label.contains("地址已变化"))
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let label = window
            .find("remote-network-paths")
            .label()
            .unwrap()
            .to_owned();
        assert!(
            label.contains("P2P 直连 0 台") && label.contains("已失效 1 台"),
            "{label}"
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-disconnect", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        service.read(cx).connection().is_none()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-network-diagnostic").is_none());
        assert!(!enabled(&window.find("remote-diagnose")));
    });
}

#[gpui_kit::test]
async fn remote_device_metadata_changes_preserve_network_but_address_reuse_disconnects_old_ssh(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx))
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some()
    })
    .await;
    let connect = || Command::Ssh {
        server: server.id.clone(),
        device: "board-00".into(),
        user: "root".into(),
    };
    dispatch(cx, handle, connect());
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    dispatch(cx, handle, Command::RefreshServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace.read(cx).remote_management().read(cx).is_busy()
    })
    .await;
    cx.update(|cx| {
        assert_eq!(
            remote_lifecycle(&workspace, RemoteTerminalId(1), cx),
            TerminalLifecycle::Running
        )
    });
    backend.moved.store(true, Ordering::SeqCst);
    dispatch(cx, handle, Command::RefreshServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(1), cx) != TerminalLifecycle::Running
    })
    .await;
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .remote_management()
                .read(cx)
                .connection()
                .is_some()
        )
    });
    dispatch(cx, handle, connect());
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(2))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    cx.update(|cx| {
        let workspace = workspace.read(cx);
        let first = workspace
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx);
        let second = workspace
            .remote_terminal(RemoteTerminalId(2))
            .unwrap()
            .read(cx);
        assert_eq!(second.host().address.as_ref(), "10.215.0.99");
        let store = workspace.store().read(cx);
        assert_eq!(
            store.login_of(first.host()).host_key_alias,
            store.login_of(second.host()).host_key_alias
        );
    });
    backend.offline.store(true, Ordering::SeqCst);
    dispatch(cx, handle, Command::RefreshServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(2), cx) != TerminalLifecycle::Running
    })
    .await;
    cx.update(|cx| {
        let service = workspace.read(cx).remote_management().read(cx);
        assert!(service.connection().is_some());
        assert!(service.ssh_target(&server.id, "board-00").is_none());
    });
}

#[gpui_kit::test]
async fn remote_sidebar_is_server_only_and_dialogs_search_page_filter_and_gate_ssh(
    cx: &mut TestAppContext,
) {
    let secrets = Arc::new(InMemorySecretStore::default());
    let (handle, workspace) =
        open_workspace_with_store(cx, HostStore::empty().with_secrets(secrets.clone()));
    cx.simulate_window_resize(handle.into(), size(px(1150.), px(820.)));
    let backend = Arc::new(FakeRemote::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx))
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    in_frame(cx, handle, |window, cx| window.click("remote-add", cx));
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("remote-server-url").value(), Some(""));
        assert_eq!(
            window.find("remote-remember-password").checked(),
            Some(true)
        );
        let cancel = window
            .within("gpui_component::dialog::footer::DialogFooter")
            .find("close")
            .bounds();
        let login = window.find("remote-login").bounds();
        assert!((cancel.size.width - login.size.width).abs() <= px(1.));
        window.click("remote-server-name", cx);
        window.input("测试服务器", cx);
        window.click("remote-server-url", cx);
        window.input("https://example.test", cx);
        window.click("remote-username", cx);
        window.input("operator", cx);
        window.click("remote-password", cx);
        window.input("test password", cx);
        assert_eq!(window.find("remote-password").value(), None);
    });
    in_frame(cx, handle, |window, cx| window.click("remote-login", cx));
    let server = cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_servers[0]
            .clone()
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-device-count").is_none());
        assert!(window.try_find("remote-ssh-user").is_none());
        assert!(window.try_find("remote-connect-one").is_none());
    });
    assert!(
        secrets
            .get(&SecretRef::credential(format!(
                "remote-management:{}",
                server.id
            )))
            .unwrap()
            .is_some()
    );
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("remote-device-count").label(),
            Some("25 台设备")
        );
        assert!(!enabled(&window.find("remote-ssh-board-00")));
        let dialog = window.find("remote-catalog-dialog").bounds();
        assert!(dialog.size.width > px(700.));
        assert!(dialog.bottom() < px(820.));
        window.click("remote-page-next", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("remote-device-board-24").is_some());
        window.click("remote-catalog-search", cx);
        window.input("BOARD-00", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("remote-device-board-00").is_some());
        assert!(window.try_find("remote-device-board-24").is_none());
        window.press("escape", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-choose-network", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-connect-one", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, cx| {
        window.double_click(format!("remote-server-row-{}", server.id), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-current-only", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("remote-device-count").label(), Some("1 台设备"));
        assert!(enabled(&window.find("remote-ssh-board-00")));
        window.click("remote-ssh-board-00", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(1), cx) == TerminalLifecycle::Running
    })
    .await;
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "two".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some_and(|active| active.network == "two")
    })
    .await;
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, RemoteTerminalId(1), cx) != TerminalLifecycle::Running
    })
    .await;
    backend.fail.store(true, Ordering::SeqCst);
    dispatch(
        cx,
        handle,
        Command::ConnectServer(server.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find(format!("remote-status-{}", server.id))
            .is_some()
    })
    .await;
    dispatch(cx, handle, Command::RefreshServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        !workspace.read(cx).remote_management().read(cx).is_busy()
            && window
                .try_find(format!("remote-status-{}", server.id))
                .is_none()
    })
    .await;
    backend.fail.store(false, Ordering::SeqCst);
    dispatch(cx, handle, Command::LogoutServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    dispatch(cx, handle, Command::SignIn(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("remote-password").is_none())
    });
    cx.update(|cx| {
        assert!(
            !serde_json::to_string(&workspace.read(cx).settings().read(cx).settings())
                .unwrap()
                .contains("test password")
        )
    });
}

#[gpui_kit::test]
async fn connecting_network_shows_the_current_stage_and_elapsed_time(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx))
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    backend.slow_connect.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.click("remote-connect-one", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-status").is_some_and(|status| {
            status
                .label()
                .is_some_and(|label| label.contains("启动组网核心") && label.contains("已用时"))
        })
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let status = window.find("remote-status");
        assert!(status.label().is_some_and(|label| label.contains("已用时")));
        assert!(!enabled(&window.find("remote-connect-one")));
    });
    *backend.connect_progress.lock().unwrap() =
        Some(NetworkProgress::new(NetworkStage::WaitingForInterface));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-status").is_some_and(|status| {
            status
                .label()
                .is_some_and(|label| label.contains("等待虚拟网卡就绪"))
        })
    })
    .await;
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find(format!("remote-status-{}", server.id))
                .label()
                .is_some_and(|label| label.contains("等待虚拟网卡就绪"))
        );
    });
    backend.slow_connect.store(false, Ordering::SeqCst);
    cx.wait_for(handle.into(), Duration::from_secs(4), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .try_find(format!("remote-status-{}", server.id))
                .is_none()
        );
    });
}

#[gpui_kit::test]
async fn deleting_server_cleans_password_and_never_stops_another_servers_network(
    cx: &mut TestAppContext,
) {
    let secrets = Arc::new(InMemorySecretStore::default());
    let (handle, workspace) =
        open_workspace_with_store(cx, HostStore::empty().with_secrets(secrets.clone()));
    let backend = Arc::new(FakeRemote::default());
    let first = Server::new(
        "First".into(),
        "https://first.test".into(),
        "operator".into(),
    );
    let second = Server::new(
        "Second".into(),
        "https://second.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx));
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(
                    |settings| settings.remote_servers = vec![first.clone(), second.clone()],
                    cx,
                )
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(first.clone(), Secret::new("test password"), true),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&first.id)
    })
    .await;
    dispatch(
        cx,
        handle,
        Command::ConnectServer(first.id.clone(), "one".into()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some()
    })
    .await;
    dispatch(cx, handle, Command::SignIn(second.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-password").is_some()
    })
    .await;
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .remote_management()
                .read(cx)
                .connection()
                .is_some_and(|active| active.server == first.id)
        )
    });
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    dispatch(cx, handle, Command::DisconnectServer(second.id.clone()));
    dispatch(cx, handle, Command::Delete(second.id.clone()));
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_servers
            .len()
            == 1
    })
    .await;
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .remote_management()
                .read(cx)
                .connection()
                .is_some()
        )
    });
    dispatch(cx, handle, Command::Delete(first.id.clone()));
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    backend.fail_logout.store(true, Ordering::SeqCst);
    dispatch(cx, handle, Command::Delete(first.id.clone()));
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace.read(cx).remote_management().read(cx).is_busy()
    })
    .await;
    cx.update(|cx| {
        assert_eq!(
            workspace
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .remote_servers
                .len(),
            1
        )
    });
    assert!(
        secrets
            .get(&SecretRef::credential(format!(
                "remote-management:{}",
                first.id
            )))
            .unwrap()
            .is_some()
    );
    backend.fail_logout.store(false, Ordering::SeqCst);
    dispatch(cx, handle, Command::Delete(first.id.clone()));
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_servers
            .is_empty()
    })
    .await;
    assert!(
        secrets
            .get(&SecretRef::credential(format!(
                "remote-management:{}",
                first.id
            )))
            .unwrap()
            .is_none()
    );
}

#[gpui_kit::test]
async fn rejected_saved_login_opens_masked_retry_and_does_not_delete_password(
    cx: &mut TestAppContext,
) {
    let secrets = Arc::new(InMemorySecretStore::default());
    let (handle, workspace) =
        open_workspace_with_store(cx, HostStore::empty().with_secrets(secrets.clone()));
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx))
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), true),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    dispatch(cx, handle, Command::LogoutServer(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        !workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    backend.fail_login.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.double_click(format!("remote-server-row-{}", server.id), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-password").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("remote-password").value(), None);
        assert!(window.find("remote-form-error").visible());
        window.press("escape", cx);
    });
    assert!(
        secrets
            .get(&SecretRef::credential(format!(
                "remote-management:{}",
                server.id
            )))
            .unwrap()
            .is_some()
    );
    backend.fail_login.store(false, Ordering::SeqCst);
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    assert!(
        secrets
            .get(&SecretRef::credential(format!(
                "remote-management:{}",
                server.id
            )))
            .unwrap()
            .is_none()
    );
}

#[derive(Default)]
struct FakeScreenViewer {
    opened: Mutex<Vec<shellrs::remote::RemoteScreenSession>>,
}

impl shellrs::remote::ScreenViewer for FakeScreenViewer {
    fn open(&self, session: shellrs::remote::RemoteScreenSession) -> anyhow::Result<()> {
        self.opened.lock().unwrap().push(session);
        Ok(())
    }
}

#[gpui_kit::test]
async fn remote_screen_opens_standalone_viewer_without_requiring_vpn(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let viewer = Arc::new(FakeScreenViewer::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| {
                service.set_backend(backend.clone(), cx);
                service.set_screen_viewer(viewer.clone(), cx);
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-screen-board-00").is_some()
    })
    .await;
    // Screen mirroring button is enabled even though no SSH VPN network is connected.
    in_frame(cx, handle, |window, cx| {
        assert!(enabled(&window.find("remote-screen-board-00")));
        assert!(!enabled(&window.find("remote-ssh-board-00")));
        window.click("remote-screen-board-00", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        viewer.opened.lock().unwrap().len() == 1
    })
    .await;
    {
        let opened = viewer.opened.lock().unwrap();
        assert_eq!(opened[0].device_id, "board-00");
        assert_eq!(
            opened[0].url,
            "https://example.test/#device=board-00&access=testtoken"
        );
    }
    // When the device is offline for screen mirroring, status reports the error clearly.
    backend.offline.store(true, Ordering::SeqCst);
    in_frame(cx, handle, |window, cx| {
        window.click("remote-screen-board-00", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-status").is_some_and(|status| {
            status
                .label()
                .is_some_and(|text| text.contains("未开启远程投屏"))
        })
    })
    .await;
}

#[gpui_kit::test]
async fn remote_debug_device_and_account_registration_work_without_signing_in(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let viewer = Arc::new(FakeScreenViewer::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| {
                service.set_backend(backend.clone(), cx);
                service.set_screen_viewer(viewer.clone(), cx);
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    // 1. Temporary debug device dialog opens standalone WebView without login.
    in_frame(cx, handle, |window, cx| {
        window.click("remote-debug-open", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-debug-url", cx);
        window.input("https://remote.example.test:8180", cx);
        window.click("remote-debug-device-id", cx);
        window.input("7K9M-2R8X", cx);
        window.click("remote-debug-key", cx);
        window.input("5W3P-6T4H", cx);
        window.click("remote-debug-connect", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        viewer.opened.lock().unwrap().len() == 1
    })
    .await;
    assert_eq!(viewer.opened.lock().unwrap()[0].device_name, "7K9M-2R8X");
    // 2. Account registration dialog validates password match and submits pending request.
    in_frame(cx, handle, |window, cx| {
        window.click("remote-register-open", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-register-url", cx);
        window.input("https://remote.example.test:8180", cx);
        window.click("remote-register-name", cx);
        window.input("测试团队", cx);
        window.click("remote-register-username", cx);
        window.input("team_demo", cx);
        window.click("remote-register-password", cx);
        window.input("password123", cx);
        window.click("remote-register-confirm", cx);
        window.input("mismatch123", cx);
        window.click("remote-register-submit", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("remote-register-error").visible());
        window.click("remote-register-confirm", cx);
        window.press("secondary-a", cx);
        window.input("password123", cx);
        window.click("remote-register-submit", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("remote-global-status")
            .is_some_and(|status| {
                status
                    .label()
                    .is_some_and(|text| text.contains("team_demo") && text.contains("审核"))
            })
    })
    .await;
}

#[gpui_kit::test]
async fn screen_only_online_device_and_saved_debug_device_persist_in_sidebar(
    cx: &mut TestAppContext,
) {
    let secrets = Arc::new(InMemorySecretStore::default());
    let (handle, workspace) =
        open_workspace_with_store(cx, HostStore::empty().with_secrets(secrets.clone()));
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let viewer = Arc::new(FakeScreenViewer::default());
    let server = Server::new(
        "ScreenOnlyServer".into(),
        "https://remote.example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        let remote = workspace.read(cx).remote_management().clone();
        remote.update(cx, |service, cx| {
            service.set_backend(backend.clone(), cx);
            service.set_screen_viewer(viewer.clone(), cx);
        });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });

    // Save a debug screen device via the dialog; it should persist in settings
    // and store its debug key only in the keychain.
    in_frame(cx, handle, |window, cx| {
        window.click("remote-debug-open", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("remote-debug-name", cx);
        window.input("板子A133", cx);
        window.click("remote-debug-url", cx);
        window.input("https://remote.example.test:8180", cx);
        window.click("remote-debug-device-id", cx);
        window.input("7K9M-2R8X", cx);
        window.click("remote-debug-key", cx);
        window.input("5W3P-6T4H", cx);
        window.click("remote-debug-connect", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_debug_devices
            .len()
            == 1
    })
    .await;
    let saved_id = cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_debug_devices[0]
            .id
            .clone()
    });
    assert!(
        secrets
            .get(&SecretRef::credential(format!("remote-debug:{saved_id}")))
            .unwrap()
            .is_some()
    );
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .try_find(format!("remote-debug-device-row-{saved_id}"))
                .is_some()
        );
    });

    // Click the saved debug device's quick screen button to reconnect without re-entering the key.
    in_frame(cx, handle, |window, cx| {
        window.click(format!("remote-debug-screen-open-{saved_id}"), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        viewer.opened.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(viewer.opened.lock().unwrap()[1].device_name, "板子A133");

    // Delete the saved debug device and confirm it is removed from both settings and keychain.
    dispatch(
        cx,
        handle,
        Command::ConfirmDeleteDebugDevice(saved_id.clone()),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .settings()
            .read(cx)
            .settings()
            .remote_debug_devices
            .is_empty()
    })
    .await;
    assert!(
        secrets
            .get(&SecretRef::credential(format!("remote-debug:{saved_id}")))
            .unwrap()
            .is_none()
    );

    // Log in to the server and verify its online device appears directly in the sidebar.
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), true),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
            && window
                .try_find(format!("remote-sidebar-device-{}-board-00", server.id))
                .is_some()
    })
    .await;
}

#[gpui_kit::test]
async fn remote_auto_login_follows_last_signed_in_state_across_restarts(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.json");
    let secrets = Arc::new(InMemorySecretStore::default());
    let server = Server::new(
        "AutoLoginServer".into(),
        "https://remote.example.test".into(),
        "operator".into(),
    );

    let open = |cx: &mut TestAppContext, backend: Arc<FakeRemote>| {
        let (settings, problem) = SettingsStore::load(settings_path.clone());
        assert!(problem.is_none());
        let (handle, workspace) = open_workspace_with_settings_and_tester(
            cx,
            HostStore::empty().with_secrets(secrets.clone()),
            settings,
            Arc::new(FakeConnectionTester::default()),
        );
        cx.update(|cx| {
            workspace
                .read(cx)
                .remote_management()
                .clone()
                .update(cx, |service, cx| service.set_backend(backend, cx));
        });
        in_frame(cx, handle, |window, cx| {
            window.click("show-remote-management", cx)
        });
        (handle, workspace)
    };

    // 1. Log in and keep signed in when closing.
    let backend1 = Arc::new(FakeRemote::default());
    let (handle1, workspace1) = open(cx, backend1);
    dispatch(
        cx,
        handle1,
        Command::SaveLogin(server.clone(), Secret::new("test password"), true),
    );
    cx.wait_for(handle1.into(), Duration::from_secs(3), |_, cx| {
        workspace1
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
            && workspace1
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .remote_servers
                .first()
                .is_some_and(|saved| saved.auto_login)
    })
    .await;

    // 2. Reopen while previously signed in: should auto-login silently.
    let backend2 = Arc::new(FakeRemote::default());
    let (handle2, workspace2) = open(cx, backend2);
    cx.wait_for(handle2.into(), Duration::from_secs(3), |_, cx| {
        workspace2
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;

    // 3. Explicitly log out: should persist auto_login = false.
    dispatch(cx, handle2, Command::LogoutServer(server.id.clone()));
    cx.wait_for(handle2.into(), Duration::from_secs(3), |_, cx| {
        !workspace2
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
            && workspace2
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .remote_servers
                .first()
                .is_some_and(|saved| !saved.auto_login)
    })
    .await;

    // 4. Reopen after logging out: must NOT auto-login on startup or RefreshAll.
    let backend3 = Arc::new(FakeRemote::default());
    let (handle3, workspace3) = open(cx, backend3.clone());
    cx.background_executor
        .timer(Duration::from_millis(250))
        .await;
    cx.run_until_parked();
    assert!(!cx.update(|cx| {
        workspace3
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    }));
    assert!(backend3.calls.lock().unwrap().is_empty());

    dispatch(cx, handle3, Command::RefreshAll);
    cx.background_executor
        .timer(Duration::from_millis(250))
        .await;
    cx.run_until_parked();
    assert!(backend3.calls.lock().unwrap().is_empty());

    // 5. Manually sign in again: should succeed with saved password and restore auto_login = true.
    dispatch(cx, handle3, Command::SignIn(server.id.clone()));
    cx.wait_for(handle3.into(), Duration::from_secs(3), |_, cx| {
        workspace3
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
            && workspace3
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .remote_servers
                .first()
                .is_some_and(|saved| saved.auto_login)
    })
    .await;

    // 6. Reopen again: should auto-login once more.
    let backend4 = Arc::new(FakeRemote::default());
    let (handle4, workspace4) = open(cx, backend4);
    cx.wait_for(handle4.into(), Duration::from_secs(3), |_, cx| {
        workspace4
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
    })
    .await;
}

#[gpui_kit::test]
async fn network_mode_selector_defaults_to_forwarding_and_can_reconnect_using_tun(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, backend, server) =
        open_connected_remote(cx, Arc::new(FakeTerminalFactory::default())).await;
    assert_eq!(
        *backend.requested_modes.lock().unwrap(),
        vec![NetworkMode::PortForward]
    );
    dispatch(cx, handle, Command::Diagnose(server.id.clone(), vec![]));
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .diagnostics(&server.id)
            .is_some()
    })
    .await;
    dispatch(cx, handle, Command::Devices(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        let local = window.find("remote-network-diagnostic");
        assert!(local.label().unwrap().contains("端口转发"));
        assert!(!local.label().unwrap().contains("虚拟网卡"));
        let result = window.find("remote-device-diagnostic-board-00");
        let label = result.label().unwrap();
        assert!(label.contains("SSH 响应：12.4 ms"), "{label}");
        assert!(label.contains("ICMP RTT：未检测"), "{label}");
        window.press("escape", cx);
    });
    dispatch(cx, handle, Command::Networks(server.id.clone()));
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.within("remote-network-mode").find(0usize).checked(),
            Some(true)
        );
        assert!(!enabled(&window.find("remote-connect-one")));
        window.within("remote-network-mode").click(1usize, cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.within("remote-network-mode").find(1usize).checked(),
            Some(true)
        );
        assert!(enabled(&window.find("remote-connect-one")));
        window.click("remote-connect-one", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .connection()
            .is_some_and(|active| active.mode == NetworkMode::Tun)
    })
    .await;
    assert_eq!(
        *backend.requested_modes.lock().unwrap(),
        vec![NetworkMode::PortForward, NetworkMode::Tun]
    );
    in_frame(cx, handle, |window, _| {
        assert!(!enabled(&window.find("remote-connect-one")));
    });
}

#[gpui_kit::test]
async fn ssh_only_devices_appear_and_hide_screen_mirroring_buttons(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.simulate_window_resize(handle.into(), size(px(1000.), px(750.)));
    let backend = Arc::new(FakeRemote::default());
    let server = Server::new(
        "Test".into(),
        "https://example.test".into(),
        "operator".into(),
    );
    cx.update(|cx| {
        workspace
            .read(cx)
            .remote_management()
            .clone()
            .update(cx, |service, cx| service.set_backend(backend.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        window.click("show-remote-management", cx)
    });
    dispatch(
        cx,
        handle,
        Command::SaveLogin(server.clone(), Secret::new("test password"), false),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        workspace
            .read(cx)
            .remote_management()
            .read(cx)
            .is_logged_in(&server.id)
            && window
                .try_find(format!("remote-sidebar-device-{}-board-01", server.id))
                .is_some()
    })
    .await;

    // In the sidebar: screen-capable board-00 has the screen button; SSH-only board-01
    // hides the screen button and exposes the SSH/devices quick button instead.
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .try_find(format!("remote-sidebar-screen-{}-board-00", server.id))
                .is_some()
        );
        assert!(
            window
                .try_find(format!("remote-sidebar-screen-{}-board-01", server.id))
                .is_none()
        );
        assert!(
            window
                .try_find(format!("remote-sidebar-ssh-{}-board-01", server.id))
                .is_some()
        );
        window.click(format!("remote-sidebar-ssh-{}-board-01", server.id), cx);
    });

    // Clicking the SSH-only sidebar button before connecting a network opens the device catalog,
    // where board-01 is visible with its screen button hidden while board-00 keeps it.
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("remote-device-board-01").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("remote-screen-board-00").is_some());
        assert!(window.try_find("remote-screen-board-01").is_none());
        assert!(window.try_find("remote-ssh-board-01").is_some());
        window.press("escape", cx);
    });
}
