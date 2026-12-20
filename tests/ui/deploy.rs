use crate::support::*;
use shellrs::app::DeploySerialProgram;
use shellrs::host::SerialSettings;

#[gpui_kit::test]
async fn deployment_requires_confirmation_and_a_valid_serial_boot_id(cx: &mut TestAppContext) {
    let mut store = HostStore::empty();
    let host = store.insert_unnotified(HostDraft::serial(
        "console",
        "COM3",
        SerialSettings {
            linux_shell: true,
            ..Default::default()
        },
        None,
    ));
    let line = Arc::new(FakeTerminalFactory::answering(&["@@boot_id\ninvalid\n"]));
    let (handle, workspace) = open_workspace_with_terminals(
        cx,
        store,
        Arc::new(FakeTerminalFactory::default()),
        Arc::new(FixedSerialTerminalTransportProvider::new(line.clone())),
    );
    let id = RemoteTerminalId(1);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ConnectHost(host)), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        remote_lifecycle(&workspace, id, cx) == TerminalLifecycle::Running
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("app");
    std::fs::write(&file, b"example").unwrap();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(DeploySerialProgram(id)), cx)
    });
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.directories && !options.multiple);
        Some(vec![file.clone()])
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window.try_find("deploy-target").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("deploy-target").value(), Some("/tmp/app"));
        assert_eq!(window.find("deploy-replace").checked(), Some(false));
        assert_eq!(window.find("deploy-run").checked(), Some(false));
        assert!(window.try_find("deploy-command").is_none());
        window.click("deploy-run", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("deploy-command", cx);
        window.input("echo user-command", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(
            !line
                .exec_commands()
                .iter()
                .any(|cmd| cmd.contains(".shelllf-"))
        );
        window.click("deploy-commit", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window.try_find("deploy-status").is_some()
            && window.find("deploy-commit").disabled() != Some(true)
    })
    .await;
    let commands = line.exec_commands();
    assert!(
        commands
            .iter()
            .any(|cmd| cmd.contains("/proc/sys/kernel/random/boot_id"))
    );
    assert!(!commands.iter().any(|cmd| cmd.contains(".shelllf-")
        || cmd.contains("chmod +x")
        || cmd.contains("user-command")));
}
