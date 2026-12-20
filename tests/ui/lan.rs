use crate::support::*;
use shellrs_lan::{Core, Executor, Network, SharedDevice, SharedHost};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::AtomicBool;

struct NoCommands;

#[gpui_kit::test]
fn lan_sleep_and_wake_guidance_is_visible_without_changing_system_settings(
    cx: &mut TestAppContext,
) {
    let (handle, _) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-tab-settings", cx)
    });
    in_frame(cx, handle, |window, _| {
        if cfg!(windows) {
            assert_eq!(
                window.find("lan-power-status").label(),
                Some("未保持唤醒：遵循系统原有睡眠策略")
            );
        }
    });
    in_frame(cx, handle, |window, cx| window.click("lan-power-guide", cx));
    in_frame(cx, handle, |window, _| {
        let snapshot = window.find("lan-power-help");
        let label = snapshot.label().unwrap();
        assert!(
            label.contains(if cfg!(windows) {
                "屏幕仍可关闭"
            } else {
                "目前仅支持 Windows"
            }),
            "unexpected help: {label}"
        );
        let help = window.find("lan-wake-help");
        let label = help.label().unwrap();
        assert!(label.contains("BIOS/UEFI") && label.contains("不会修改这些设置"));
        assert!(window.try_find("lan-cancel-wake").is_none());
    });
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("lan-wake-help").is_none());
    });
}

async fn reveal_lan_control(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    control: &'static str,
) {
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        if window
            .try_find(control)
            .is_some_and(|element| element.visible())
        {
            return true;
        }
        let anchor = [
            "lan-tab-connect",
            "lan-tab-share",
            "lan-tab-access",
            "lan-tab-activity",
            "lan-tab-settings",
            "lan-enable",
            "lan-password",
            "lan-firewall-check",
            "lan-address",
            "lan-device-access",
            "lan-refresh-local-devices",
        ]
        .into_iter()
        .find(|id| {
            window
                .try_find(*id)
                .is_some_and(|element| element.visible())
        });
        if let Some(anchor) = anchor {
            window.scroll(
                anchor,
                gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-300.))),
                cx,
            );
        }
        false
    })
    .await;
}
impl Executor for NoCommands {
    fn open_terminal(
        &self,
        _: &str,
        size: shellrs_lan::DeviceSize,
        commands: tokio::sync::mpsc::Receiver<shellrs_lan::DeviceInput>,
        events: tokio::sync::mpsc::Sender<shellrs_lan::DeviceEvent>,
        cancelled: &AtomicBool,
    ) -> anyhow::Result<()> {
        shellrs_lan::DeviceProvider::run(
            &EchoDevices::default(),
            "ssh",
            size,
            commands,
            events,
            cancelled,
        )
    }

    fn hosts(&self) -> Vec<SharedHost> {
        vec![SharedHost::new(
            "shared".into(),
            "test host".into(),
            "10.0.0.1".into(),
            22,
            "root".into(),
        )]
    }
    fn execute(
        &self,
        _: &str,
        _: &str,
        _: &AtomicBool,
        _: &mut dyn FnMut(bool, &[u8]) -> std::io::Result<()>,
    ) -> anyhow::Result<i32> {
        anyhow::bail!("not used")
    }
}

#[gpui_kit::test]
async fn serial_debug_can_be_granted_and_revoked_from_the_existing_tab(cx: &mut TestAppContext) {
    let desktop_directory = tempfile::tempdir().unwrap();
    let server_directory = tempfile::tempdir().unwrap();
    let desktop = Core::load(desktop_directory.path(), "Desktop", Arc::new(NoCommands)).unwrap();
    let server = Core::load_client(server_directory.path(), "Server").unwrap();
    desktop.set_password("strong pairing password").unwrap();
    let network = Network::start(desktop.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let target = server.inspect(network.tcp_address).unwrap();
    server
        .pair_password(target, "strong pairing password")
        .unwrap();

    let mut hosts = HostStore::empty();
    let host = hosts.insert_unnotified(HostDraft::serial(
        "COM3",
        "TEST-COM",
        Default::default(),
        None,
    ));
    let serial = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_terminals(
        cx,
        hosts,
        Arc::new(FakeTerminalFactory::default()),
        Arc::new(FixedSerialTerminalTransportProvider::new(serial.clone())),
    );
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| service.attach_core(desktop.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(Box::new(shellrs::app::ConnectHost(host)), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find(("serial-debug", 1_u64)).is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("serial-debug", 1_u64), cx)
    });
    let grant = format!("serial-debug-false-{}", server.id());
    in_frame(cx, handle, |window, cx| window.click(grant.clone(), cx));

    let tabs = || {
        server
            .request(
                desktop.id(),
                shellrs_lan::RemoteRequest::SerialTabs,
                &AtomicBool::new(false),
                &mut |_, _| Ok(()),
            )
            .unwrap()
            .serial_tabs
    };
    let shared = tabs();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].label, "COM3");
    assert!(!shared[0].execute);
    assert_eq!(serial.starts.load(Ordering::SeqCst), 1);
    in_frame(cx, handle, |window, cx| {
        window.click(("serial-debug", 1_u64), cx)
    });
    assert!(tabs().is_empty());
    assert_eq!(serial.starts.load(Ordering::SeqCst), 1);
}

#[gpui_kit::test]
async fn shared_ssh_opens_interactive_tabs_and_reconnects_only_through_the_paired_computer(
    cx: &mut TestAppContext,
) {
    use shellrs::app::{CloseLocalTerminal, LanAction, RestartLocalTerminal};
    use shellrs::lan::LanCommand;
    let a_directory = tempfile::tempdir().unwrap();
    let b_directory = tempfile::tempdir().unwrap();
    let a = Core::load(a_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    a.set_password("strong pairing password").unwrap();
    b.set_password("strong pairing password").unwrap();
    b.set_sharing(BTreeSet::from(["shared".into()]), false)
        .unwrap();
    let _a_network = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let b_network = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    a.pair_password(
        a.inspect(b_network.tcp_address).unwrap(),
        "strong pairing password",
    )
    .unwrap();
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    cx.update(|cx| {
        workspace
            .read(cx)
            .lan()
            .clone()
            .update(cx, |lan, cx| lan.attach_core(a.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::RefreshHosts(b.id().to_owned()))),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    reveal_lan_control(cx, handle, "lan-open-host-shared").await;
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find("lan-open-host-shared").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::OpenHost {
                peer: b.id().to_owned(),
                host: "shared".into(),
            })),
            cx,
        );
    });
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .is_none()
        )
    });
    b.set_sharing(BTreeSet::from(["shared".into()]), true)
        .unwrap();
    b.set_execution_permission(a.id(), true).unwrap();
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::RefreshHosts(b.id().to_owned()))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        workspace
            .read(cx)
            .lan()
            .read(cx)
            .is_remote_execution_allowed()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::OpenHost {
                peer: b.id().to_owned(),
                host: "shared".into(),
            })),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                matches!(
                    panel.read(cx).terminal().read(cx).lifecycle(cx),
                    TerminalLifecycle::Running
                ) && panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("ssh-ready")
            })
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.input("ssh-interactive-input", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .screen_text(cx)
            .contains("ssh-interactive-input")
    })
    .await;
    b.set_execution_permission(a.id(), false).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.dispatch_action(Box::new(RestartLocalTerminal(LocalTerminalId(1))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    b.set_execution_permission(a.id(), true).unwrap();
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.dispatch_action(Box::new(RestartLocalTerminal(LocalTerminalId(1))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Running
        )
    })
    .await;
    cx.update(|cx| {
        let store = workspace.read(cx).store().read(cx);
        assert!(store.hosts().is_empty());
        assert!(store.temporary_hosts().is_empty());
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.dispatch_action(Box::new(CloseLocalTerminal(LocalTerminalId(1))), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, _| {
        b.active_devices().is_empty()
    })
    .await;
}

struct FakeFirewall {
    supported: bool,
    checks: std::sync::Mutex<
        std::collections::VecDeque<
            Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>,
        >,
    >,
    configurations: std::sync::Mutex<
        std::collections::VecDeque<
            Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>,
        >,
    >,
    removals: std::sync::Mutex<
        std::collections::VecDeque<
            Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>,
        >,
    >,
    check_count: std::sync::atomic::AtomicUsize,
    configure_count: std::sync::atomic::AtomicUsize,
    remove_count: std::sync::atomic::AtomicUsize,
    ready: AtomicBool,
}

impl shellrs::lan::firewall::FirewallBackend for FakeFirewall {
    fn is_supported(&self) -> bool {
        self.supported
    }
    fn check(
        &self,
    ) -> Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>
    {
        self.check_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !self.ready.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.checks
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected firewall check")
    }
    fn configure(
        &self,
    ) -> Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>
    {
        self.configure_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.configurations
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected firewall configuration")
    }
    fn remove(
        &self,
    ) -> Result<shellrs::lan::firewall::FirewallReport, shellrs::lan::firewall::FirewallFailure>
    {
        self.remove_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.removals
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected firewall removal")
    }
}

#[gpui_kit::test]
async fn firewall_buttons_check_explicitly_prevent_duplicate_jobs_and_handle_uac_cancellation(
    cx: &mut TestAppContext,
) {
    use shellrs::lan::{
        LanCommand,
        firewall::{FirewallFailure, FirewallReport},
    };
    let backend = Arc::new(FakeFirewall {
        supported: true,
        checks: std::sync::Mutex::new(
            [
                Ok(FirewallReport::new(false, false, false)),
                Err(FirewallFailure::Failed("policy query denied".into())),
            ]
            .into(),
        ),
        configurations: std::sync::Mutex::new(
            [
                Err(FirewallFailure::Cancelled),
                Ok(FirewallReport::new(true, true, true)),
            ]
            .into(),
        ),
        check_count: std::sync::atomic::AtomicUsize::new(0),
        configure_count: std::sync::atomic::AtomicUsize::new(0),
        removals: std::sync::Mutex::default(),
        remove_count: std::sync::atomic::AtomicUsize::new(0),
        ready: AtomicBool::new(false),
    });
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.set_firewall_backend(backend.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-tab-settings", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("lan-firewall-status").role(),
            Some(gpui_kit::Role::Status)
        );
        assert_eq!(
            window.find("lan-firewall-status").label(),
            Some("防火墙尚未检查")
        );
        assert_eq!(
            backend
                .check_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert_eq!(
            backend
                .configure_count
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        window.click("lan-firewall-check", cx);
        assert_eq!(
            window.find("lan-firewall-configure").label(),
            Some("配置防火墙…")
        );
        assert_eq!(
            window.find("lan-firewall-remove").label(),
            Some("删除防火墙配置…")
        );
        window.dispatch_action(
            Box::new(shellrs::app::LanAction(LanCommand::ConfigureFirewall)),
            cx,
        );
        window.dispatch_action(
            Box::new(shellrs::app::LanAction(LanCommand::CheckFirewall)),
            cx,
        );
        window.dispatch_action(
            Box::new(shellrs::app::LanAction(LanCommand::RemoveFirewall)),
            cx,
        );
    });
    assert_eq!(
        backend
            .configure_count
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    backend
        .ready
        .store(true, std::sync::atomic::Ordering::Release);
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        enabled(&window.find("lan-firewall-check"))
            && window
                .find("lan-firewall-status")
                .label()
                .is_some_and(|label| label.contains("缺少专用入站规则"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-firewall-network-warning").is_some());
        window.click("lan-firewall-configure", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        window
            .find("lan-firewall-status")
            .label()
            .is_some_and(|label| label.contains("已取消管理员授权"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-firewall-configure", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        window
            .find("lan-firewall-status")
            .label()
            .is_some_and(|label| label.contains("两条私有网络入站规则已就绪"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-firewall-network-warning").is_none());
        window.click("lan-firewall-check", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        window
            .find("lan-firewall-status")
            .label()
            .is_some_and(|label| label.contains("policy query denied"))
    })
    .await;
    assert_eq!(
        backend
            .check_count
            .load(std::sync::atomic::Ordering::Acquire),
        2
    );
    assert_eq!(
        backend
            .configure_count
            .load(std::sync::atomic::Ordering::Acquire),
        2
    );
    assert_eq!(
        backend
            .remove_count
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}

#[gpui_kit::test]
async fn firewall_removal_requires_verified_absence_and_can_be_configured_again(
    cx: &mut TestAppContext,
) {
    use shellrs::lan::firewall::{FirewallFailure, FirewallReport};
    let mut remaining = FirewallReport::new(true, false, false);
    remaining.managed_rules = 1;
    let backend = Arc::new(FakeFirewall {
        supported: true,
        checks: std::sync::Mutex::default(),
        configurations: std::sync::Mutex::new([Ok(FirewallReport::new(true, true, true))].into()),
        removals: std::sync::Mutex::new(
            [
                Err(FirewallFailure::Cancelled),
                Err(FirewallFailure::Failed("deletion denied".into())),
                Ok(remaining),
                Ok(FirewallReport::new(true, false, false)),
                Ok(FirewallReport::new(true, false, false)),
            ]
            .into(),
        ),
        check_count: std::sync::atomic::AtomicUsize::new(0),
        configure_count: std::sync::atomic::AtomicUsize::new(0),
        remove_count: std::sync::atomic::AtomicUsize::new(0),
        ready: AtomicBool::new(true),
    });
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| {
            service.set_firewall_backend(backend.clone(), cx)
        });
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-tab-settings", cx)
    });
    for expected in [
        "已取消管理员授权",
        "deletion denied",
        "未能确认删除完成",
        "专用防火墙规则已删除",
    ] {
        in_frame(cx, handle, |window, cx| {
            window.click("lan-firewall-remove", cx)
        });
        cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
            enabled(&window.find("lan-firewall-remove"))
                && window
                    .find("lan-firewall-status")
                    .label()
                    .is_some_and(|label| label.contains(expected))
        })
        .await;
    }
    in_frame(cx, handle, |window, cx| {
        window.click("lan-firewall-configure", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        window
            .find("lan-firewall-status")
            .label()
            .is_some_and(|label| label.contains("两条私有网络入站规则已就绪"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-firewall-remove", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, _| {
        window
            .find("lan-firewall-status")
            .label()
            .is_some_and(|label| label.contains("专用防火墙规则已删除"))
    })
    .await;
    assert_eq!(
        backend
            .remove_count
            .load(std::sync::atomic::Ordering::Acquire),
        5
    );
    assert_eq!(
        backend
            .configure_count
            .load(std::sync::atomic::Ordering::Acquire),
        1
    );
    assert_eq!(
        backend
            .check_count
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}

#[gpui_kit::test]
fn unsupported_firewall_controls_are_hidden_and_never_start_a_job(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeFirewall {
        supported: false,
        checks: std::sync::Mutex::default(),
        configurations: std::sync::Mutex::default(),
        removals: std::sync::Mutex::default(),
        check_count: std::sync::atomic::AtomicUsize::new(0),
        configure_count: std::sync::atomic::AtomicUsize::new(0),
        remove_count: std::sync::atomic::AtomicUsize::new(0),
        ready: AtomicBool::new(true),
    });
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.set_firewall_backend(backend.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-tab-settings", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-firewall-check").is_none());
        assert!(window.try_find("lan-firewall-configure").is_none());
        assert!(window.try_find("lan-firewall-remove").is_none());
        window.dispatch_action(
            Box::new(shellrs::app::LanAction(
                shellrs::lan::LanCommand::ConfigureFirewall,
            )),
            cx,
        );
    });
    assert_eq!(
        backend
            .configure_count
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
}

#[gpui_kit::test]
async fn ipv6_addresses_connect_from_the_lan_settings_without_protocol_notices(
    cx: &mut TestAppContext,
) {
    let controller_directory = tempfile::tempdir().unwrap();
    let owner_directory = tempfile::tempdir().unwrap();
    let controller = Core::load(controller_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let owner = Core::load(owner_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    controller.set_password("test pairing password").unwrap();
    owner.set_password("test pairing password").unwrap();
    let _controller_network =
        Network::start(controller.clone(), std::net::Ipv6Addr::LOCALHOST, 0, 0).unwrap();
    let owner_network = Network::start(owner.clone(), std::net::Ipv6Addr::LOCALHOST, 0, 0).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| service.attach_core(controller, cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-address", cx);
        window.input(&owner_network.tcp_address.to_string(), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-inspect", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |window, _| {
        window.try_find("lan-remote-password").is_some()
    })
    .await;
    reveal_lan_control(cx, handle, "lan-remote-password").await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-remote-password", cx);
        window.input("test pairing password", cx);
    });
    reveal_lan_control(cx, handle, "lan-password-pair").await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-password-pair", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, _| {
        !owner.grants().is_empty()
    })
    .await;
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, cx| {
        window.notifications(cx).len() == 1
            && window
                .find("lan-pair-status")
                .label()
                .is_some_and(|label| label.contains("已配对"))
    })
    .await;
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1)
    });
}

#[gpui_kit::test]
async fn password_pairing_notifies_the_owner_once_without_a_request_prompt(
    cx: &mut TestAppContext,
) {
    let a_directory = tempfile::tempdir().unwrap();
    let b_directory = tempfile::tempdir().unwrap();
    let a = Core::load(a_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    b.set_password("test pairing password").unwrap();
    a.set_password("test pairing password").unwrap();
    let _a_network = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let network = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(b.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.notifications(cx).is_empty())
    });
    a.pair_password(
        a.inspect(network.tcp_address).unwrap(),
        "test pairing password",
    )
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("lan-accept-read").is_none())
    });
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1)
    });
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(b.clone(), cx));
    });
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1)
    });
}

#[gpui_kit::test]
async fn request_pairing_notifies_the_controller_once_when_approved(cx: &mut TestAppContext) {
    use shellrs::app::LanAction;
    use shellrs::lan::LanCommand;
    let a_directory = tempfile::tempdir().unwrap();
    let b_directory = tempfile::tempdir().unwrap();
    let a = Core::load(a_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    a.set_password("test pairing password").unwrap();
    b.set_password("test pairing password").unwrap();
    let _a_network = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let b_network = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(a.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(LanAction(LanCommand::Inspect(
                b_network.tcp_address.to_string(),
            ))),
            cx,
        )
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find("lan-request-pair").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-request-pair", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, _| {
        !b.pending().is_empty()
    })
    .await;
    let pending = b.pending().remove(0);
    b.approve(&pending.id, pending.token, BTreeSet::new(), false)
        .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(6), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
    assert_eq!(a.peers().len(), 1);
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1)
    });
}

#[gpui_kit::test]
async fn lan_settings_separate_connection_pairing_sharing_and_access_into_named_groups(
    cx: &mut TestAppContext,
) {
    let (handle, _) = open_workspace(cx);
    cx.simulate_window_resize(handle.into(), size(px(1100.), px(800.)));
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    for (tab, id) in [
        ("connect", "lan-connect-tab"),
        ("share", "lan-share-tab"),
        ("access", "lan-access-tab"),
        ("activity", "lan-activity-tab"),
        ("settings", "lan-settings-tab"),
    ] {
        in_frame(cx, handle, |window, cx| {
            window.click(format!("lan-tab-{tab}"), cx)
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
            window.try_find(id).is_some_and(|element| element.visible())
        })
        .await;
        in_frame(cx, handle, |window, _| {
            let panel = window.find(id);
            assert!(
                panel.visible(),
                "{id} should be reachable using the LAN tabs"
            );
            assert!(panel.bounds().size.width > px(200.));
        });
    }
}

#[gpui_kit::test]
fn settings_search_finds_lan_and_exposes_its_status_to_assistive_technology(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::load(directory.path(), "B", Arc::new(NoCommands)).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(core, cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        let search = gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|element| {
                element.role() == Some(gpui_kit::Role::TextInput)
                    && element.path().contains(&ElementId::from("settings"))
            })
            .expect("settings search");
        assert!(search.bounds().size.width > px(0.));
        window.within("settings").click("input-state", cx);
        window.input("局域网协作", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("lan-setup").is_some());
        assert_eq!(
            window.find("lan-status").role(),
            Some(gpui_kit::Role::Status)
        );
    });
}

#[gpui_kit::test]
async fn lan_settings_require_a_matching_password_before_enabling(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::load(directory.path(), "B", Arc::new(NoCommands)).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(core.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-setup").is_some());
        assert_eq!(
            window.find("lan-save-password").label(),
            Some("设置配对密码")
        );
        assert!(!enabled(&window.find("lan-setup")));
        window.dispatch_action(
            Box::new(shellrs::app::LanAction(shellrs::lan::LanCommand::Enable)),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert!(!core.is_running());
        assert!(!core.enabled_on_start());
        assert_eq!(
            window.find("lan-status").label(),
            Some("请先设置配对密码，再开启局域网协作")
        );
        window.click("lan-password", cx);
        window.input("abcde", cx);
        window.click("lan-password-repeat", cx);
        window.input("abcde", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(!enabled(&window.find("lan-save-password")));
        for (field, text) in [
            ("lan-password", "lan6ok"),
            ("lan-password-repeat", "wrong6"),
        ] {
            window.click(field, cx);
            window.press(
                if cfg!(target_os = "macos") {
                    "cmd-a"
                } else {
                    "ctrl-a"
                },
                cx,
            );
            window.input(text, cx);
        }
    });
    in_frame(cx, handle, |window, cx| {
        assert!(!enabled(&window.find("lan-save-password")));
        window.click("lan-password-repeat", cx);
        window.press(
            if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            },
            cx,
        );
        window.input("lan6ok", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-save-password", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(10), |window, _| {
        core.has_password()
            && window
                .try_find("lan-enable")
                .is_some_and(|element| enabled(&element) && element.checked() == Some(false))
    })
    .await;
    assert!(!core.is_running());
    let file = std::fs::read_to_string(directory.path().join("access.json")).unwrap();
    assert!(!file.contains("lan6ok"));
}

#[gpui_kit::test]
async fn discoverability_is_an_independent_persisted_switch_and_starts_off(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::load(directory.path(), "B", Arc::new(NoCommands)).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(core.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-setup").is_some());
        assert_eq!(window.find("lan-discoverable").checked(), Some(false));
        assert_eq!(
            window.find("lan-discoverable").role(),
            Some(gpui_kit::Role::Switch)
        );
        window.click("lan-discoverable", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        core.is_discoverable()
            && window.find("lan-discoverable").checked() == Some(true)
            && enabled(&window.find("lan-discoverable"))
    })
    .await;
    assert!(!core.is_running());
    assert!(!core.enabled_on_start());
    let reloaded = Core::load(directory.path(), "B", Arc::new(NoCommands)).unwrap();
    assert!(reloaded.is_discoverable());
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("lan-discoverable").focused(), Some(true));
        window.press("space", cx);
        window.dispatch_event(
            gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent {
                keystroke: gpui_kit::Keystroke::parse("space").unwrap(),
            }),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        !core.is_discoverable() && window.find("lan-discoverable").checked() == Some(false)
    })
    .await;
    let reloaded = Core::load(directory.path(), "B", Arc::new(NoCommands)).unwrap();
    assert!(!reloaded.is_discoverable());
}

#[gpui_kit::test]
async fn lan_connect_supports_enter_and_back_to_address_form(cx: &mut TestAppContext) {
    let controller_directory = tempfile::tempdir().unwrap();
    let owner_directory = tempfile::tempdir().unwrap();
    let controller = Core::load(controller_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let owner = Core::load(owner_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    controller.set_password("test pairing password").unwrap();
    owner.set_password("test pairing password").unwrap();
    let _controller_network =
        Network::start(controller.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let owner_network = Network::start(owner.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| service.attach_core(controller, cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("lan-address", cx);
        window.input(&owner_network.tcp_address.to_string(), cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |window, _| {
        window.try_find("lan-remote-password").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("lan-target-identity").is_some());
        assert!(window.try_find("lan-request-pair").is_some());
    });
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| {
            service.dispatch(shellrs::lan::LanCommand::BackToComputers, cx)
        });
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find("lan-remote-password").is_none()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("lan-address").is_some());
    });
}

#[gpui_kit::test]
async fn incoming_pair_can_be_rejected_blacklisted_unblocked_and_then_accepted(
    cx: &mut TestAppContext,
) {
    let a_directory = tempfile::tempdir().unwrap();
    let b_directory = tempfile::tempdir().unwrap();
    let a = Core::load(a_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    a.set_password("strong pairing password").unwrap();
    b.set_password("strong pairing password").unwrap();
    b.set_sharing(BTreeSet::from(["shared".into()]), false)
        .unwrap();
    let _a_network = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let b_network = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(b.clone(), cx));
    });
    let device = a.inspect(b_network.tcp_address).unwrap();
    a.request_pair(&device).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("lan-block-on-reject").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-block-on-reject", cx);
        window.press("escape", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        b.is_blocked(IpAddr::V4(Ipv4Addr::LOCALHOST))
            && window.try_find("lan-block-on-reject").is_none()
    })
    .await;
    assert!(
        a.request_pair(&device)
            .unwrap_err()
            .to_string()
            .contains("blocked_by_device")
    );
    assert!(b.pending().is_empty());
    in_frame(cx, handle, |window, cx| {
        assert!(window.notifications(cx).is_empty())
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    in_frame(cx, handle, |window, cx| window.click("lan-tab-access", cx));
    reveal_lan_control(cx, handle, "lan-unblock-127.0.0.1").await;
    in_frame(cx, handle, |window, cx| {
        window.click("lan-unblock-127.0.0.1", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |_, _| {
        b.blocked_ips().is_empty()
    })
    .await;
    a.request_pair(&device).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("lan-accept-read").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| window.click("lan-accept-read", cx));
    cx.wait_for(handle.into(), Duration::from_secs(4), |_, _| {
        !b.grants().is_empty()
    })
    .await;
    assert!(!b.grants()[0].execute);
    a.complete_pair(device).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
}

#[derive(Default)]
struct EchoDevices {
    inputs: Mutex<Vec<shellrs_lan::DeviceInput>>,
}

impl shellrs_lan::DeviceProvider for EchoDevices {
    fn devices(&self) -> Vec<SharedDevice> {
        vec![
            SharedDevice::new(
                "uart".into(),
                "B UART".into(),
                shellrs_lan::DeviceKind::Serial,
                "COM-ONLY-ON-B".into(),
                "9600 8N1".into(),
                "utf-8".into(),
            )
            .with_serial(shellrs_lan::SerialParameters::new(
                9600,
                8,
                "none".into(),
                1,
                "none".into(),
            )),
            SharedDevice::new(
                "android".into(),
                "B Android".into(),
                shellrs_lan::DeviceKind::Adb,
                "android-on-B".into(),
                "ADB shell".into(),
                "utf-8".into(),
            ),
        ]
    }

    fn run(
        &self,
        id: &str,
        _: shellrs_lan::DeviceSize,
        mut commands: tokio::sync::mpsc::Receiver<shellrs_lan::DeviceInput>,
        events: tokio::sync::mpsc::Sender<shellrs_lan::DeviceEvent>,
        cancelled: &AtomicBool,
    ) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        events.blocking_send(shellrs_lan::DeviceEvent::Started)?;
        events.blocking_send(shellrs_lan::DeviceEvent::Output(
            format!("{id}-ready\r\n").into_bytes(),
        ))?;
        while !cancelled.load(Ordering::Acquire) {
            match commands.try_recv() {
                Ok(command) => {
                    self.inputs.lock().unwrap().push(command.clone());
                    if let shellrs_lan::DeviceInput::Write(bytes) = command {
                        events.blocking_send(shellrs_lan::DeviceEvent::Output(bytes))?;
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        Ok(())
    }
}

#[gpui_kit::test]
async fn shared_serial_and_adb_open_real_terminal_views_and_revoke_without_local_fallback(
    cx: &mut TestAppContext,
) {
    use shellrs::app::{
        CloseLocalTerminal, CloseTerminal, DuplicateTerminal, LanAction, ReconnectTerminal,
        RestartLocalTerminal, SendBreak,
    };
    use shellrs::lan::LanCommand;
    use shellrs_lan::{DeviceInput, DeviceProvider as _};
    let a_directory = tempfile::tempdir().unwrap();
    let b_directory = tempfile::tempdir().unwrap();
    let a = Core::load(a_directory.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_directory.path(), "B", Arc::new(NoCommands)).unwrap();
    let devices = Arc::new(EchoDevices::default());
    b.set_device_provider(devices.clone()).unwrap();
    a.set_password("strong pairing password").unwrap();
    b.set_password("strong pairing password").unwrap();
    b.set_device_sharing(
        devices
            .devices()
            .iter()
            .map(|device| device.id.clone())
            .collect(),
        true,
    )
    .unwrap();
    let _a_network = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let b_network = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let target = a.inspect(b_network.tcp_address).unwrap();
    a.pair_password(target, "strong pairing password").unwrap();
    let local_serial = Arc::new(FixedSerialTerminalTransportProvider::new(Arc::new(
        FakeTerminalFactory::default(),
    )));
    let (handle, workspace) = open_workspace_with_terminals(
        cx,
        HostStore::empty(),
        Arc::new(FakeTerminalFactory::default()),
        local_serial.clone(),
    );
    cx.update(|cx| {
        let service = workspace.read(cx).lan().clone();
        service.update(cx, |service, cx| service.attach_core(a.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::RefreshDevices(b.id().to_owned()))),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    reveal_lan_control(cx, handle, "lan-open-device-uart").await;
    cx.wait_for(handle.into(), Duration::from_secs(8), |window, _| {
        window.try_find("lan-open-device-uart").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("lan-adb-tools-android").is_some());
        assert!(window.try_find("lan-adb-files-android").is_some());
        assert!(window.try_find("lan-adb-tools-uart").is_none());
        assert!(window.try_find("lan-adb-files-uart").is_none());
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::OpenDevice {
                peer: b.id().to_owned(),
                device: "uart".into(),
            })),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| {
                matches!(panel.read(cx).lifecycle(cx), TerminalLifecycle::Running)
                    && panel
                        .read(cx)
                        .terminal()
                        .read(cx)
                        .screen_text(cx)
                        .contains("uart-ready")
            })
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1u64), cx);
        window.input("serial-input", cx);
        window.dispatch_action(Box::new(SendBreak(RemoteTerminalId(1))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .screen_text(cx)
            .contains("serial-input")
            && devices.inputs.lock().unwrap().contains(&DeviceInput::Break)
    })
    .await;
    assert!(local_serial.lines().is_empty());
    cx.update(|cx| {
        let store = workspace.read(cx).store().read(cx);
        assert!(store.hosts().is_empty());
        assert!(
            store.temporary_hosts()[0]
                .address
                .starts_with("lan-device:")
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(DuplicateTerminal(RemoteTerminalId(1))), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(2))
            .is_some_and(|panel| {
                matches!(panel.read(cx).lifecycle(cx), TerminalLifecycle::Failed(_))
            })
    })
    .await;
    assert!(local_serial.lines().is_empty());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseTerminal(RemoteTerminalId(2))), cx)
    });
    b.set_device_permission(a.id(), "uart", false).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .unwrap()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1u64), cx);
        window.dispatch_action(Box::new(ReconnectTerminal(RemoteTerminalId(1))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .unwrap()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    assert!(local_serial.lines().is_empty());
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(
            Box::new(LanAction(LanCommand::OpenDevice {
                peer: b.id().to_owned(),
                device: "android".into(),
            })),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .is_some_and(|panel| {
                matches!(
                    panel.read(cx).terminal().read(cx).lifecycle(cx),
                    TerminalLifecycle::Running
                ) && panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("android-ready")
            })
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.input("adb-input", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .screen_text(cx)
            .contains("adb-input")
    })
    .await;
    b.revoke_device_access(a.id()).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx);
        window.dispatch_action(Box::new(RestartLocalTerminal(LocalTerminalId(1))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, cx| {
        matches!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Failed(_)
        )
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(Box::new(CloseLocalTerminal(LocalTerminalId(1))), cx);
        window.dispatch_action(Box::new(CloseTerminal(RemoteTerminalId(1))), cx);
    });
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .store()
                .read(cx)
                .temporary_hosts()
                .is_empty()
        )
    });
}

#[gpui_kit::test]
async fn lan_receive_requires_a_local_folder_and_escape_refuses(cx: &mut TestAppContext) {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let a = Core::load(a_dir.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_dir.path(), "B", Arc::new(NoCommands)).unwrap();
    a.set_password("strong pairing password").unwrap();
    b.set_password("strong pairing password").unwrap();
    let _local = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let other = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    a.pair_password(
        a.inspect(other.tcp_address).unwrap(),
        "strong pairing password",
    )
    .unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(b.clone(), cx));
    });
    let path = a_dir.path().join("sample.bin");
    std::fs::write(&path, b"bytes").unwrap();
    for accept in [false, true] {
        let sender = a.clone();
        let peer = b.id().to_owned();
        let path = path.clone();
        let sending =
            std::thread::spawn(move || sender.send_file(&peer, &path, &AtomicBool::new(false)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while b.file_offers().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
            window.try_find("lan-file-detail").is_some()
        })
        .await;
        in_frame(cx, handle, |window, cx| {
            assert!(
                window
                    .find("lan-file-detail")
                    .label()
                    .unwrap()
                    .contains("sample.bin")
            );
            assert!(!dest.path().join("sample.bin").exists());
            if accept {
                window.click("lan-file-accept", cx);
            } else {
                window.press("escape", cx);
            }
        });
        cx.run_until_parked();
        if accept {
            cx.simulate_path_prompt_response(|options| {
                assert!(options.directories && !options.files && !options.multiple);
                Some(vec![dest.path().to_owned()])
            });
        }
        cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
            window.try_find("lan-file-detail").is_none() && b.file_offers().is_empty()
        })
        .await;
        assert_eq!(sending.join().unwrap().is_ok(), accept);
    }
    assert_eq!(
        std::fs::read(dest.path().join("sample.bin")).unwrap(),
        b"bytes"
    );
}

#[gpui_kit::test]
async fn lan_pin_and_drop_target_the_paired_computer(cx: &mut TestAppContext) {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let a = Core::load(a_dir.path(), "A", Arc::new(NoCommands)).unwrap();
    let b = Core::load(b_dir.path(), "B", Arc::new(NoCommands)).unwrap();
    a.set_password("strong pairing password").unwrap();
    b.set_password("strong pairing password").unwrap();
    let _local = Network::start(a.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    let other = Network::start(b.clone(), Ipv4Addr::LOCALHOST, 0, 0).unwrap();
    a.pair_password(
        a.inspect(other.tcp_address).unwrap(),
        "strong pairing password",
    )
    .unwrap();
    let (handle, workspace) = open_workspace(cx);
    cx.update(|cx| {
        let lan = workspace.read(cx).lan().clone();
        lan.update(cx, |lan, cx| lan.attach_core(a.clone(), cx));
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-9", cx)
    });
    let pin = format!("lan-pin-{}", b.id());
    in_frame(cx, handle, |window, cx| window.click(pin.clone(), cx));
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        a.is_pinned(b.id()) && window.find(pin.clone()).label() == Some("取消置顶")
    })
    .await;
    let path = a_dir.path().join("dropped.txt");
    std::fs::write(&path, b"drop").unwrap();
    let receiver = b.clone();
    let folder = dest.path().to_owned();
    let worker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(offer) = receiver.file_offers().pop() {
                assert_eq!(offer.name, "dropped.txt");
                receiver.answer_file(offer.token, Some(folder)).unwrap();
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    in_frame(cx, handle, |window, cx| {
        let position = window
            .find(format!("lan-peer-{}", b.id()))
            .bounds()
            .center();
        let paths = gpui_kit::ExternalPaths(vec![path].into());
        window.dispatch_event(
            gpui_kit::FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui_kit::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(8), |_, _| {
        dest.path().join("dropped.txt").exists()
    })
    .await;
    worker.join().unwrap();
    assert_eq!(
        std::fs::read(dest.path().join("dropped.txt")).unwrap(),
        b"drop"
    );
}
