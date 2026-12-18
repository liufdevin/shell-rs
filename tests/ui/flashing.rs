use crate::support::*;
use shellrs::app::{CloseFlashing, OpenFlashing};

fn enable_flashing(cx: &mut TestAppContext, workspace: &Entity<Workspace>) {
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(|settings| settings.flashing_enabled = true, cx);
    });
    cx.run_until_parked();
}

#[cfg(windows)]
#[gpui_kit::test]
fn phoenix_console_is_opt_in_and_replaces_the_native_controls(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-8", cx)
    });
    for _ in 0..8 {
        if in_frame(cx, handle, |window, _| {
            window
                .try_find("flashing-phoenix-console")
                .is_some_and(|field| field.visible())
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
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("flashing-phoenix-console").checked(),
            Some(false)
        );
        window.click("flashing-phoenix-console", cx);
    });
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, _| {
        assert!(store.settings().flashing_phoenix_console);
        assert!(store.settings().flashing_enabled);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, _| {
        assert!(window.find("flashing-choose-tool").visible());
        assert!(window.try_find("flashing-native-inspect").is_none());
    });
    settings.update(cx, |store, cx| {
        store.update(|settings| settings.flashing_phoenix_console = false, cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("flashing-choose-tool").visible());
        window.dispatch_action(Box::new(CloseFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-choose-tool").is_none());
        assert!(window.find("flashing-native-inspect").visible());
        assert_eq!(
            window.find("flashing-native-status").label(),
            Some("等待 FEL/FES 设备")
        );
    });
}

#[gpui_kit::test]
async fn flashing_driver_check_is_manual_read_only_and_can_be_retried(cx: &mut TestAppContext) {
    use shellrs::flashing::DriverReport;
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
            .flashing_driver_check()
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
                Ok(DriverReport::Installed(vec![
                    "oem42.inf".into(),
                    "oem60.inf".into(),
                ]))
            }),
            cx,
        )
    });
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-8", cx)
    });
    for _ in 0..8 {
        if in_frame(cx, handle, |window, _| {
            window
                .try_find("flashing-driver-check")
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
        window.click("flashing-driver-check", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, _| {
        calls.load(Ordering::SeqCst) == 1
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("flashing-driver-check").label(),
            Some("正在检测驱动…")
        );
        window.click("flashing-driver-check", cx);
        window.dispatch_action(Box::new(shellrs::app::CheckFlashingDriver), cx);
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    release.send(()).unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        driver.read(cx).message() == "已检测到全志 USBDrv 烧录驱动包"
    })
    .await;
    for (result, expected) in [
        (Ok(DriverReport::Missing), "未检测到全志 USBDrv 烧录驱动包"),
        (
            Ok(DriverReport::OtherDriver(vec!["oem43.inf".into()])),
            "未检测到全志 USBDrv 烧录驱动包",
        ),
        (Err("permission denied".into()), "驱动检测失败，请重新检测"),
    ] {
        driver.update(cx, |driver, cx| {
            driver.set_detector(Arc::new(move || result.clone()), cx)
        });
        in_frame(cx, handle, |window, cx| {
            window.click("flashing-driver-check", cx)
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
            driver.read(cx).message() == expected
        })
        .await;
    }
    workspace.read_with(cx, |workspace, cx| {
        assert!(!workspace.settings().read(cx).settings().flashing_enabled)
    });
}

#[cfg(windows)]
#[gpui_kit::test]
fn flashing_is_hidden_until_enabled_in_application_settings(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("open-flashing").is_none());
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing").is_none());
        window.click("open-settings", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-8", cx);
    });
    for _ in 0..8 {
        if in_frame(cx, handle, |window, _| {
            window
                .try_find("flashing-enabled")
                .is_some_and(|field| field.visible())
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
    let recent_limit = |window: &mut gpui_kit::Window| {
        dropdown_value(
            window
                .within("settings")
                .within("group-4")
                .within("item-1")
                .find("btn")
                .label(),
        )
    };
    in_frame(cx, handle, |window, cx| {
        assert_eq!(recent_limit(window).as_deref(), Some("8（默认）"));
        assert_eq!(window.find("flashing-enabled").checked(), Some(false));
        window.click("flashing-enabled", cx);
    });
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        assert!(store.settings().flashing_enabled);
        store.update(|settings| settings.flashing_recent_limit = Some(20), cx);
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(recent_limit(window).as_deref(), Some("20"));
        assert!(window.find("open-flashing").visible());
        assert_eq!(window.find("open-flashing").label(), Some("AW固件烧录"));
        window.click("flashing-enabled", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("open-flashing").is_none());
    });
}

#[gpui_kit::test]
fn opening_the_flashing_tab_shows_the_firmware_picker_and_log(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, _cx| {
        assert!(window.try_find("flashing").is_some());
        assert!(window.try_find("flashing-tool-directory").is_none());
        assert!(window.try_find("flashing-open-tool").is_none());
        assert!(window.try_find("flashing-choose-tool").is_none());
        assert!(window.try_find("flashing-start").is_none());
        assert!(window.find("flashing-native-inspect").visible());
        assert!(window.find("flashing-native-extract").visible());
        assert!(window.find("flashing-native-compare").visible());
        assert!(window.try_find("flashing-native-burn").is_none());
        assert_ne!(window.find("flashing-choose").disabled(), Some(true));
        assert!(window.try_find("flashing-choose").is_some());
        assert!(window.try_find("flashing-log").is_some());
        assert!(window.try_find("flashing-log-text").is_some());
        assert!(window.try_find("flashing-adb").is_none());
        assert!(window.try_find("flashing-elapsed").is_none());
        assert!(window.try_find("flashing-resume").is_none());
    });
}

#[gpui_kit::test]
fn firmware_toolbar_keeps_actions_inside_the_panel(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    for width in [1600., 1000., 720.] {
        cx.simulate_window_resize(handle.into(), size(px(width), px(800.)));
        cx.run_until_parked();
        in_frame(cx, handle, |window, _| {
            let panel = window.find("flashing").bounds();
            for action in [
                "flashing-native-adb",
                "flashing-native-inspect",
                "flashing-native-extract",
                "flashing-native-compare",
                "flashing-reset-layout",
            ] {
                let button = window.find(action);
                let bounds = button.bounds();
                assert!(
                    button.visible()
                        && bounds.left() >= panel.left()
                        && bounds.right() <= panel.right().min(px(width))
                        && bounds.top() >= panel.top()
                        && bounds.bottom() <= panel.bottom(),
                    "{action} at {bounds:?} outside {panel:?} in {width} wide window"
                );
            }
        });
    }
}

#[gpui_kit::test]
async fn native_firmware_loads_without_phoenix_and_is_ready_to_flash_automatically(
    cx: &mut TestAppContext,
) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("offline.img");
    let mut mbr = vec![0u8; 16384];
    mbr[8..16].copy_from_slice(b"softw411");
    mbr[24..28].copy_from_slice(&1u32.to_le_bytes());
    mbr[36..40].copy_from_slice(&128u32.to_le_bytes());
    mbr[44..48].copy_from_slice(&32u32.to_le_bytes());
    mbr[64..68].copy_from_slice(b"boot");
    let mut bytes = vec![0u8; 4096];
    bytes[..8].copy_from_slice(b"IMAGEWTY");
    bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
    bytes[32..36].copy_from_slice(&1024u32.to_le_bytes());
    bytes[60..64].copy_from_slice(&3u32.to_le_bytes());
    for (index, (name, contents)) in [
        ("sunxi_mbr.fex", mbr.as_slice()),
        (
            "sys_partition.fex",
            b"[partition]\nname=boot\ndownloadfile=boot.fex\n".as_slice(),
        ),
        ("boot.fex", b"boot image".as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let offset = bytes.len() as u64;
        let header = &mut bytes[(index + 1) * 1024..(index + 2) * 1024];
        header[..4].copy_from_slice(&256u32.to_le_bytes());
        header[36..36 + name.len()].copy_from_slice(name.as_bytes());
        for field in [292, 300] {
            header[field..field + 8].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        }
        header[308..316].copy_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(contents);
    }
    std::fs::write(&path, bytes).unwrap();
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(
            |settings| {
                settings.flashing_tool_directory = Some(folder.path().join("missing"));
                settings.flashing_partition_mode = true;
            },
            cx,
        )
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-choose-tool").is_none());
        window.dispatch_action(
            Box::new(shellrs::app::FlashingAction(
                shellrs::flashing::FlashingCommand::SelectFirmwarePath(path.clone()),
            )),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-partition-0").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-native-burn").is_none());
        assert_eq!(window.find("flashing-phase").label(), Some("待开始"));
        window.click("flashing-native-extract", cx);
    });
    let output = folder.path().join("offline_unpacked/partitions/boot.img");
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        output.exists() && window.try_find("flashing-native-stop").is_none()
    })
    .await;
    assert_eq!(std::fs::read(output).unwrap(), b"boot image");
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-partition-0", cx)
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("flashing-phase").label(), Some("待开始"));
        assert!(window.try_find("flashing-native-burn").is_none());
        assert!(window.try_find("flashing-start").is_none());
    });
}

#[gpui_kit::test]
fn partition_mode_is_saved_without_arming_an_empty_selection(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-mode-partitions", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("flashing-mode-partitions").checked(),
            Some(true)
        );
        assert_eq!(
            window.find("flashing-partitions-all").checked(),
            Some(false)
        );
        assert!(window.try_find("flashing-elapsed").is_none());
        window.dispatch_action(Box::new(CloseFlashing), cx);
    });
    workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .settings()
                .read(cx)
                .settings()
                .flashing_partition_mode
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find("flashing-mode-partitions").checked(),
            Some(true)
        );
        assert!(window.try_find("flashing-partitions").is_some());
        assert!(window.try_find("flashing-resume").is_none());
    });
}

#[gpui_kit::test]
fn reopening_flashing_restores_the_selected_erase_mode(cx: &mut TestAppContext) {
    use shellrs::flashing::EraseMode;

    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    for mode in [
        EraseMode::EraseLogical,
        EraseMode::EraseAll,
        EraseMode::KeepData,
    ] {
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(OpenFlashing), cx)
        });
        cx.run_until_parked();
        let id = gpui_kit::SharedString::from(format!("flashing-mode-{}", mode.flag()));
        in_frame(cx, handle, |window, cx| window.click(id.clone(), cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.settings().read(cx).settings().flashing_erase_mode,
                mode
            );
        });
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(CloseFlashing), cx)
        });
        cx.run_until_parked();
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(OpenFlashing), cx)
        });
        cx.run_until_parked();
        in_frame(cx, handle, |window, _| {
            assert_eq!(window.find(id.clone()).checked(), Some(true));
        });
    }
}

#[gpui_kit::test]
fn closing_the_flashing_tab_removes_it(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseFlashing), cx)
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, _cx| {
        assert!(window.try_find("flashing").is_none());
    });
}

#[gpui_kit::test]
fn reopening_flashing_preserves_the_saved_firmware_even_when_its_tool_is_unavailable(
    cx: &mut TestAppContext,
) {
    init_app(cx);
    let folder = tempfile::tempdir().unwrap();
    let firmware = folder.path().join("offline.img");
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(
            |settings| {
                settings.flashing_firmware_path = Some(firmware.clone());
                settings.flashing_tool_directory = Some(folder.path().to_path_buf());
            },
            cx,
        );
    });
    for _ in 0..2 {
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(OpenFlashing), cx);
        });
        in_frame(cx, handle, |window, cx| {
            assert_eq!(
                window.find("flashing-firmware-path").label(),
                firmware.to_str()
            );
            assert!(window.try_find("flashing-elapsed").is_none());
            window.dispatch_action(Box::new(CloseFlashing), cx);
        });
    }
    assert_eq!(
        settings.read_with(cx, |settings, _| settings.settings().flashing_firmware_path),
        Some(firmware)
    );
}

#[cfg(windows)]
#[gpui_kit::test]
fn choosing_a_valid_tool_directory_is_saved_and_restored(cx: &mut TestAppContext) {
    init_app(cx);
    let directory = tempfile::tempdir().unwrap();
    let tool = directory.path().join("PhoenixTools");
    std::fs::create_dir(&tool).unwrap();
    std::fs::write(tool.join("PhoenixConsole.exe"), []).unwrap();
    std::fs::write(tool.join("adb.exe"), []).unwrap();
    let (handle, workspace) = open_workspace(cx);
    workspace.update(cx, |workspace, cx| {
        workspace.settings().update(cx, |store, cx| {
            store.update(|settings| settings.flashing_phoenix_console = true, cx);
        });
    });
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-choose-tool", cx)
    });
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![tool.clone()])
    });
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .settings()
                .read(cx)
                .settings()
                .flashing_tool_directory,
            Some(tool.clone())
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-choose-tool", cx)
    });
    cx.simulate_path_prompt_response(|_| Some(vec![directory.path().to_path_buf()]));
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(
            workspace
                .settings()
                .read(cx)
                .settings()
                .flashing_tool_directory,
            Some(tool.clone())
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find("flashing-tool-directory")
                .label()
                .unwrap()
                .contains(tool.to_str().unwrap())
        );
        assert!(enabled(&window.find("flashing-choose")));
    });
}

#[gpui_kit::test]
async fn native_mode_supports_full_erase_udisk_zero_size_adb_and_repeated_extract(
    cx: &mut TestAppContext,
) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("a133.img");
    let mut mbr = vec![0u8; 16384];
    mbr[8..16].copy_from_slice(b"softw411");
    mbr[24..28].copy_from_slice(&2u32.to_le_bytes());
    // Partition 0: rootfs at sector 0, ro = 1
    mbr[32 + 4..32 + 8].copy_from_slice(&0u32.to_le_bytes());
    mbr[32 + 12..32 + 16].copy_from_slice(&32u32.to_le_bytes());
    mbr[32 + 32..32 + 38].copy_from_slice(b"rootfs");
    mbr[32 + 56..32 + 60].copy_from_slice(&1u32.to_le_bytes());
    // Partition 1: UDISK trailing auto-sized (sectors = 0)
    mbr[32 + 128 + 4..32 + 128 + 8].copy_from_slice(&32u32.to_le_bytes());
    mbr[32 + 128 + 12..32 + 128 + 16].copy_from_slice(&0u32.to_le_bytes());
    mbr[32 + 128 + 32..32 + 128 + 37].copy_from_slice(b"UDISK");

    let config = b"[partition]\nname=rootfs\ndownloadfile=rootfs.fex\n\
                   [partition]\nname=UDISK\ndownloadfile=udisk.fex\n";
    let mut bytes = vec![0u8; 5 * 1024];
    bytes[..8].copy_from_slice(b"IMAGEWTY");
    bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
    bytes[32..36].copy_from_slice(&1024u32.to_le_bytes());
    bytes[60..64].copy_from_slice(&4u32.to_le_bytes());
    for (index, (name, contents)) in [
        ("sunxi_mbr.fex", mbr.as_slice()),
        ("sys_partition.fex", config.as_slice()),
        ("rootfs.fex", b"ROOTFS_IMG".as_slice()),
        ("udisk.fex", b"UDISK_IMG".as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let offset = bytes.len() as u64;
        let header = &mut bytes[(index + 1) * 1024..(index + 2) * 1024];
        header[..4].copy_from_slice(&256u32.to_le_bytes());
        header[36..36 + name.len()].copy_from_slice(name.as_bytes());
        for field in [292, 300] {
            header[field..field + 8].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        }
        header[308..316].copy_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(contents);
    }
    std::fs::write(&path, bytes).unwrap();

    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("flashing-native-adb").visible());
        assert!(enabled(&window.find("flashing-native-adb")));
        window.dispatch_action(
            Box::new(shellrs::app::FlashingAction(
                shellrs::flashing::FlashingCommand::SelectFirmwarePath(path.clone()),
            )),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.find("flashing-native-extract").disabled() != Some(true)
    })
    .await;
    // Full erase must remain selectable in native mode even when usbtool.fex is absent.
    in_frame(cx, handle, |window, cx| {
        assert!(enabled(&window.find("flashing-mode-12")));
        window.click("flashing-mode-12", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("flashing-mode-12").checked(), Some(true));
        window.click("flashing-native-extract", cx);
    });
    let first_out = folder.path().join("a133_unpacked/partitions/rootfs.img");
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        first_out.exists() && window.try_find("flashing-native-stop").is_none()
    })
    .await;
    assert_eq!(std::fs::read(&first_out).unwrap(), b"ROOTFS_IMG");

    // Extracting a second time auto-numbers to a133_unpacked_2 instead of failing.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-native-extract", cx);
    });
    let second_out = folder.path().join("a133_unpacked_2/partitions/rootfs.img");
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        second_out.exists() && window.try_find("flashing-native-stop").is_none()
    })
    .await;
    assert_eq!(std::fs::read(&second_out).unwrap(), b"ROOTFS_IMG");
}
