#![cfg(windows)]

use crate::support::*;
use shellrs::app::{CloseRkFlashing, OpenFlashing, OpenRkFlashing};

fn enable_rk(cx: &mut TestAppContext, workspace: &Entity<Workspace>) {
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |settings, cx| {
        settings.update(|settings| settings.rk_flashing_enabled = true, cx);
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn rk_flashing_is_opt_in_and_opens_a_separate_singleton_tab(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("open-rk-flashing").is_none());
        window.dispatch_action(Box::new(OpenRkFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("rk-flashing").is_none());
    });
    enable_rk(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("open-flashing").is_none());
        assert_eq!(window.find("open-rk-flashing").label(), Some("RK固件烧录"));
        window.click("open-rk-flashing", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("rk-flashing").visible());
        assert_eq!(window.find("rk-flashing-start").disabled(), Some(true));
        assert_eq!(window.find("rk-flashing-stop").disabled(), Some(true));
        window.dispatch_action(Box::new(OpenRkFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("rk-flashing").visible());
        window.dispatch_action(Box::new(CloseRkFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("rk-flashing").is_none());
    });
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |settings, cx| {
        settings.update(|settings| settings.flashing_enabled = true, cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing").is_some());
        window.dispatch_action(Box::new(OpenRkFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("rk-flashing").visible());
        window.dispatch_action(Box::new(CloseRkFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing").is_some());
    });
}

#[gpui_kit::test]
async fn rk_flashing_restores_paths_and_rejects_partition_images_before_running_tools(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let directory = tempfile::tempdir().unwrap();
    let tools = directory.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::write(tools.join("upgrade_tool.exe"), []).unwrap();
    let image = directory.path().join("boot.img");
    std::fs::write(&image, [0; 64]).unwrap();
    let (handle, workspace) = open_workspace(cx);
    enable_rk(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.click("open-rk-flashing", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("rk-flashing-tool", cx);
    });
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files);
        Some(vec![tools.clone()])
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        window.click("rk-flashing-firmware", cx);
    });
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.directories);
        Some(vec![image.clone()])
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_ne!(window.find("rk-flashing-start").disabled(), Some(true));
        window.dispatch_action(Box::new(CloseRkFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("open-rk-flashing", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_ne!(window.find("rk-flashing-start").disabled(), Some(true));
        window.click("rk-flashing-start", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.find("rk-flashing-status").label()
            == Some("请选择带 RKFW 标识的瑞芯微整包 IMG 固件，不支持单独分区镜像。")
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-stop").disabled(), Some(true));
    });
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .settings()
                .read(cx)
                .settings()
                .rk_flashing_firmware_path,
            Some(image)
        );
    });
}

#[gpui_kit::test]
async fn rk_flashing_driver_check_is_manual_read_only_and_can_be_retried(cx: &mut TestAppContext) {
    use shellrs::rk_flashing::DriverReport;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    let driver = workspace.read_with(cx, |workspace, cx| {
        workspace
            .settings_tab()
            .unwrap()
            .read(cx)
            .rk_flashing_driver_check()
            .clone()
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let count = calls.clone();
    driver.update(cx, |driver, cx| {
        driver.set_detector(
            Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|error| error.to_string())?;
                Ok(DriverReport::Installed(vec!["oem71.inf".into()]))
            }),
            cx,
        )
    });
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-8", cx)
    });
    for _ in 0..10 {
        if in_frame(cx, handle, |window, _| {
            window
                .try_find("rk-flashing-driver-check")
                .is_some_and(|button| button.visible())
        }) {
            break;
        }
        in_frame(cx, handle, |window, cx| {
            let bounds = window.find("settings").bounds();
            window.dispatch_event(
                gpui_kit::ScrollEvent {
                    position: point(bounds.right() - px(50.), bounds.center().y),
                    delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-600.))),
                    modifiers: Default::default(),
                    touch_phase: gpui_kit::TouchPhase::Moved,
                    source: gpui_kit::ScrollSource::Pointer,
                }
                .to_platform_input(),
                cx,
            );
        });
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    in_frame(cx, handle, |window, cx| {
        window.click("rk-flashing-driver-check", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        calls.load(Ordering::SeqCst) == 1
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("rk-flashing-driver-check").label(),
            Some("正在检测驱动…")
        );
        window.click("rk-flashing-driver-check", cx);
        window.dispatch_action(Box::new(shellrs::app::CheckRkFlashingDriver), cx);
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    release.send(()).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        driver.read(cx).message() == "已检测到瑞芯微 Rockusb 烧录驱动包"
    })
    .await;
    for (result, expected) in [
        (
            Ok(DriverReport::Missing),
            "未检测到瑞芯微 Rockusb 烧录驱动包",
        ),
        (
            Ok(DriverReport::OtherDriver(vec!["oem72.inf".into()])),
            "未检测到瑞芯微 Rockusb 烧录驱动包",
        ),
        (Err("permission denied".into()), "驱动检测失败，请重新检测"),
    ] {
        driver.update(cx, |driver, cx| {
            driver.set_detector(Arc::new(move || result.clone()), cx)
        });
        in_frame(cx, handle, |window, cx| {
            window.click("rk-flashing-driver-check", cx)
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
            driver.read(cx).message() == expected
        })
        .await;
    }
    workspace.read_with(cx, |workspace, cx| {
        assert!(!workspace.settings().read(cx).settings().rk_flashing_enabled)
    });
}

fn write_package(path: &std::path::Path) {
    fn put32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let parts: [(&str, &str, &[u8], u32); 2] = [
        ("boot", "boot.img", b"BOOT-DATA", 2048),
        ("rootfs", "rootfs.img", b"ROOTFS-DATA!", 4096),
    ];
    let mut bytes = vec![0; 2048 + 6144];
    bytes[..4].copy_from_slice(b"RKFW");
    put32(&mut bytes, 0x21, 2048);
    put32(&mut bytes, 0x25, 6144);
    bytes[0x37..0x39].copy_from_slice(b"HI");
    bytes[2048..2052].copy_from_slice(b"RKAF");
    put32(&mut bytes, 2048 + 136, parts.len() as u32);
    for (index, (name, path, data, offset)) in parts.iter().enumerate() {
        let entry = 2048 + 140 + index * 112;
        bytes[entry..entry + name.len()].copy_from_slice(name.as_bytes());
        bytes[entry + 32..entry + 32 + path.len()].copy_from_slice(path.as_bytes());
        put32(&mut bytes, entry + 96, *offset);
        put32(&mut bytes, entry + 104, data.len().div_ceil(2048) as u32);
        put32(&mut bytes, entry + 108, data.len() as u32);
        let start = 2048 + *offset as usize;
        bytes[start..start + data.len()].copy_from_slice(data);
    }
    std::fs::write(path, bytes).unwrap();
}

#[gpui_kit::test]
async fn rk_partition_mode_lists_the_package_and_saves_the_selection(cx: &mut TestAppContext) {
    use shellrs::app::RkFlashingAction;
    use shellrs::rk_flashing::RkFlashingCommand;

    init_app(cx);
    let directory = tempfile::tempdir().unwrap();
    let tools = directory.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::write(tools.join("upgrade_tool.exe"), []).unwrap();
    let image = directory.path().join("update.img");
    write_package(&image);
    let (handle, workspace) = open_workspace(cx);
    enable_rk(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.click("open-rk-flashing", cx);
    });
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(
            |settings| {
                settings.rk_flashing_tool_directory = Some(tools.clone());
                settings.rk_flashing_firmware_path = Some(image.clone());
            },
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseRkFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("open-rk-flashing", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(RkFlashingAction(RkFlashingCommand::SelectPartitionMode)),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find("rk-flashing-partition-0").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-start").disabled(), Some(true));
        assert!(window.try_find("rk-flashing-partitions").is_some());
        assert!(window.try_find("rk-flashing-partition-0").is_some());
        assert!(window.try_find("rk-flashing-partition-1").is_some());
    });
    for _ in 0..8 {
        if in_frame(cx, handle, |window, _| {
            window.find("rk-flashing-partition-0").visible()
        }) {
            break;
        }
        in_frame(cx, handle, |window, cx| {
            let bounds = window.find("rk-flashing").bounds();
            window.dispatch_event(
                gpui_kit::ScrollEvent {
                    position: point(bounds.left() + px(100.), bounds.center().y),
                    delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-200.))),
                    modifiers: Default::default(),
                    touch_phase: gpui_kit::TouchPhase::Moved,
                    source: gpui_kit::ScrollSource::Pointer,
                }
                .to_platform_input(),
                cx,
            );
        });
    }
    in_frame(cx, handle, |window, cx| {
        window.click("rk-flashing-partition-0", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert_ne!(window.find("rk-flashing-start").disabled(), Some(true));
        assert_eq!(window.find("rk-flashing-partition-0").checked(), Some(true));
        assert_eq!(
            window.find("rk-flashing-partition-1").checked(),
            Some(false)
        );
    });
    workspace.read_with(cx, |workspace, cx| {
        let settings = workspace.settings().read(cx).settings();
        assert!(settings.rk_flashing_partition_mode);
        assert_eq!(settings.rk_flashing_selected_partitions, ["boot"]);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseRkFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("open-rk-flashing", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find("rk-flashing-partition-0").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-partition-0").checked(), Some(true));
        assert_ne!(window.find("rk-flashing-start").disabled(), Some(true));
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(RkFlashingAction(RkFlashingCommand::SelectAllPartitions)),
            cx,
        );
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-partition-1").checked(), Some(true));
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(RkFlashingAction(RkFlashingCommand::InvertPartitions)),
            cx,
        );
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-start").disabled(), Some(true));
        assert_eq!(
            window.find("rk-flashing-partition-0").checked(),
            Some(false)
        );
        assert_eq!(
            window.find("rk-flashing-partition-1").checked(),
            Some(false)
        );
    });
    let replacement = directory.path().join("replacement.img");
    write_package(&replacement);
    let mut bytes = std::fs::read(&replacement).unwrap();
    bytes[2048 + 140..2048 + 172].fill(0);
    bytes[2048 + 140..2048 + 146].copy_from_slice(b"vendor");
    std::fs::write(&replacement, bytes).unwrap();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(RkFlashingAction(RkFlashingCommand::TogglePartition(
                "boot".into(),
            ))),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(RkFlashingAction(RkFlashingCommand::SelectFirmwarePath(
                replacement.clone(),
            ))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, _| {
        window.try_find("rk-flashing-partition-0").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("rk-flashing-start").disabled(), Some(true));
        assert_eq!(
            window.find("rk-flashing-partition-0").checked(),
            Some(false)
        );
    });
    workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .settings()
                .read(cx)
                .settings()
                .rk_flashing_selected_partitions
                .is_empty()
        );
    });
}
