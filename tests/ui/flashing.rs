use crate::support::*;
use shellrs::app::{CloseFlashing, OpenFlashing};

fn enable_flashing(cx: &mut TestAppContext, workspace: &Entity<Workspace>) {
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(|settings| settings.flashing_enabled = true, cx);
    });
    cx.run_until_parked();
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
                "flashing-native-key",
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
async fn native_firmware_without_soc_needs_no_confirmation(cx: &mut TestAppContext) {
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
        assert_eq!(window.find("flashing-phase-hint").label(), Some("固件就绪"));
        assert_eq!(window.find("flashing-auto-flash").checked(), Some(true));
        assert!(window.try_find("flashing-compatibility").is_none());
        assert!(window.try_find("flashing-confirm-unknown-soc").is_none());
        assert!(window.try_find("flashing-export-batch-csv").is_none());
        window.click("flashing-auto-flash", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-confirm-unknown-soc").is_none());
        assert!(!enabled(&window.find("flashing-native-start")));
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
fn fast_detection_defaults_on_and_remembers_when_disabled(cx: &mut TestAppContext) {
    init_app(cx);
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("flashing-auto-flash").checked(), Some(true));
        assert_eq!(window.find("flashing-fast-detection").checked(), Some(true));
        assert_eq!(
            window.find("flashing-native-status").label(),
            Some("等待 FEL/FES 设备")
        );
        window.click("flashing-fast-detection", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("flashing-fast-detection").checked(),
            Some(false)
        );
        assert_eq!(
            window.find("flashing-native-status").label(),
            Some("等待 FEL/FES 设备")
        );
        window.dispatch_action(Box::new(CloseFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find("flashing-fast-detection").checked(),
            Some(false)
        );
        assert_eq!(window.find("flashing-auto-flash").checked(), Some(true));
        assert_eq!(
            window.find("flashing-native-status").label(),
            Some("等待 FEL/FES 设备")
        );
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
fn missing_recent_firmware_is_removed_with_a_warning(cx: &mut TestAppContext) {
    init_app(cx);
    let folder = tempfile::tempdir().unwrap();
    let missing = folder.path().join("deleted.img");
    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    settings.update(cx, |store, cx| {
        store.update(
            |settings| settings.flashing_recent_firmwares = vec![missing.clone()],
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("flashing-recent").visible());
        window.dispatch_action(
            Box::new(shellrs::app::FlashingAction(
                shellrs::flashing::FlashingCommand::SelectFirmwarePath(missing),
            )),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1);
        assert!(window.try_find("flashing-recent").is_none());
        let saved = settings.read(cx).settings();
        assert!(saved.flashing_recent_firmwares.is_empty());
        assert!(saved.flashing_firmware_path.is_none());
    });
}

#[gpui_kit::test]
fn reopening_flashing_preserves_the_saved_firmware_when_missing(cx: &mut TestAppContext) {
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

#[gpui_kit::test]
async fn convert_dialog_selects_target_and_validates_capacity_before_choosing_output(
    cx: &mut TestAppContext,
) {
    use std::io::{Read as _, Seek as _, SeekFrom};

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    init_app(cx);
    let folder = tempfile::tempdir().unwrap();
    let firmware_path = folder.path().join("card.img");
    let output = folder.path().join("sd-converted.img");
    let mut mbr = vec![0u8; 16384];
    mbr[8..16].copy_from_slice(b"softw411");
    mbr[24..28].copy_from_slice(&1u32.to_le_bytes());
    mbr[32 + 4..32 + 8].copy_from_slice(&128u32.to_le_bytes());
    mbr[32 + 12..32 + 16].copy_from_slice(&64u32.to_le_bytes());
    mbr[32 + 32..32 + 38].copy_from_slice(b"rootfs");
    let mbr_crc = crc32(&mbr[4..]);
    mbr[..4].copy_from_slice(&mbr_crc.to_le_bytes());
    let mut boot0 = vec![0u8; 512];
    boot0[4..12].copy_from_slice(b"eGON.BT0");
    boot0[16..20].copy_from_slice(&512u32.to_le_bytes());
    let sum = boot0
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0u32, |sum, word| {
            sum.wrapping_add(u32::from_le_bytes(*word))
        })
        .wrapping_add(0x5f0a_6c39);
    boot0[12..16].copy_from_slice(&sum.to_le_bytes());
    let mut uboot = vec![0u8; 512];
    uboot[4..12].copy_from_slice(b"uboot\0\0\0");
    let config = b"[partition]\nname=rootfs\ndownloadfile=rootfs.fex\n";
    let entries: [(&str, &str, &str, Vec<u8>); 5] = [
        (
            "sunxi_mbr.fex",
            "12345678",
            "1234567890___MBR",
            mbr.repeat(4),
        ),
        (
            "sys_partition.fex",
            "COMMON",
            "SYS_CONFIG000000",
            config.to_vec(),
        ),
        ("boot0_sdcard.fex", "12345678", "1234567890BOOT_0", boot0),
        ("u-boot.fex", "12345678", "UBOOT_0000000000", uboot),
        (
            "rootfs.fex",
            "RFSFAT16",
            "ROOTFS_FEX000000",
            b"ROOTFS_DATA".to_vec(),
        ),
    ];
    let mut bytes = vec![0u8; 1024 * (entries.len() + 1)];
    bytes[..8].copy_from_slice(b"IMAGEWTY");
    bytes[8..12].copy_from_slice(&0x300u32.to_le_bytes());
    bytes[32..36].copy_from_slice(&1024u32.to_le_bytes());
    bytes[60..64].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    for (index, (name, main_type, subtype, contents)) in entries.iter().enumerate() {
        let offset = bytes.len() as u64;
        bytes.extend_from_slice(contents);
        bytes.resize(bytes.len().next_multiple_of(1024), 0);
        let entry = &mut bytes[(index + 1) * 1024..(index + 2) * 1024];
        entry[..4].copy_from_slice(&256u32.to_le_bytes());
        entry[8..8 + main_type.len()].copy_from_slice(main_type.as_bytes());
        entry[16..16 + subtype.len()].copy_from_slice(subtype.as_bytes());
        entry[36..36 + name.len()].copy_from_slice(name.as_bytes());
        entry[292..300].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        entry[300..308].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        entry[308..316].copy_from_slice(&offset.to_le_bytes());
    }
    std::fs::write(&firmware_path, bytes).unwrap();

    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::FlashingAction(
                shellrs::flashing::FlashingCommand::SelectFirmwarePath(firmware_path.clone()),
            )),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.find("flashing-native-extract").disabled() != Some(true)
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::FlashingAction(
                shellrs::flashing::FlashingCommand::ConvertFirmware(
                    shellrs_aw::ConvertTarget::SdCard,
                ),
            )),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("convert-image-target").visible());
        assert!(window.find("convert-image-size").visible());
        assert!(window.find("convert-image-commit").visible());
        window.click("convert-image-size", cx);
        window.input("bad", cx);
        window.click("convert-image-commit", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find("form-error").label(),
            Some("镜像大小无效。请输入例如 8GB 或 512MB，或留空使用自动大小。")
        );
        assert!(window.try_find("convert-image-commit").is_some());
    });
    in_frame(cx, handle, |window, cx| {
        window.click("convert-image-size", cx);
        window.press("backspace", cx);
        window.press("backspace", cx);
        window.press("backspace", cx);
        window.input("24MB", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("convert-image-commit", cx)
    });
    assert!(cx.did_prompt_for_new_path());
    cx.simulate_new_path_selection(|_| Some(output.clone()));
    cx.wait_for(handle.into(), Duration::from_secs(5), |window, cx| {
        window.render_frame(cx);
        output.exists() && window.try_find("flashing-native-stop").is_none()
    })
    .await;
    assert_eq!(std::fs::metadata(&output).unwrap().len(), 24 * 1024 * 1024);
    let mut converted = std::fs::File::open(&output).unwrap();
    converted.seek(SeekFrom::End(-512)).unwrap();
    let mut tail = [0u8; 8];
    converted.read_exact(&mut tail).unwrap();
    assert_eq!(&tail, b"EFI PART");
}

#[gpui_kit::test]
async fn key_manager_queries_without_password_and_rejects_wrong_password(cx: &mut TestAppContext) {
    exercise_key_manager(cx, None).await;
}

#[gpui_kit::test]
#[ignore = "requires SHELLLF_TEST_ENABLE_PASSWORD and SHELLLF_TEST_WRITE_PASSWORD"]
async fn key_manager_requires_both_passwords_and_rejects_unsupported_devices(
    cx: &mut TestAppContext,
) {
    let enable = zeroize::Zeroizing::new(std::env::var("SHELLLF_TEST_ENABLE_PASSWORD").unwrap());
    let write = zeroize::Zeroizing::new(std::env::var("SHELLLF_TEST_WRITE_PASSWORD").unwrap());
    exercise_key_manager(cx, Some((&enable, &write))).await;
}

async fn exercise_key_manager(cx: &mut TestAppContext, passwords: Option<(&str, &str)>) {
    use shellrs::flashing::{
        KeyChannel, KeyProbeReport, KeyService, KeyStatus, KeyTarget, KeyWriteResult,
        KeyWriteSource, SerialHostHint, SshHostCandidate, TargetSpec,
    };
    use std::sync::{Arc, Mutex};

    struct FakeKeyService {
        stored_key: Mutex<Option<String>>,
        issued_key: Mutex<String>,
        last_platform: Mutex<Option<String>>,
        writes: Mutex<usize>,
    }

    impl KeyService for FakeKeyService {
        fn discover(
            &self,
            channel: KeyChannel,
            ssh_hosts: &[SshHostCandidate],
            _serial_hints: &[SerialHostHint],
        ) -> Result<Vec<KeyTarget>, String> {
            match channel {
                KeyChannel::Adb => Ok(vec![
                    KeyTarget {
                        id: "adb:rk-01".into(),
                        channel: KeyChannel::Adb,
                        label: "RK3588 (rk-01)".into(),
                        detail: "USB ADB · rk3588".into(),
                        allwinner_hint: Some(false),
                        spec: TargetSpec::Adb {
                            serial: "rk-01".into(),
                        },
                    },
                    KeyTarget {
                        id: "adb:aw-01".into(),
                        channel: KeyChannel::Adb,
                        label: "Custom Board (aw-01)".into(),
                        detail: "USB ADB · sun50iw10p1".into(),
                        allwinner_hint: Some(true),
                        spec: TargetSpec::Adb {
                            serial: "aw-01".into(),
                        },
                    },
                ]),
                KeyChannel::Serial => Ok(vec![KeyTarget {
                    id: "serial:COM3".into(),
                    channel: KeyChannel::Serial,
                    label: "COM3".into(),
                    detail: "串口 · 115200 bps".into(),
                    allwinner_hint: None,
                    spec: TargetSpec::Serial {
                        port: "COM3".into(),
                        baud: 115_200,
                    },
                }]),
                KeyChannel::Ssh => Ok(ssh_hosts
                    .iter()
                    .map(|h| KeyTarget {
                        id: format!("ssh:{}", h.id.0),
                        channel: KeyChannel::Ssh,
                        label: format!("{} ({})", h.name, h.endpoint),
                        detail: "SSH 主机".into(),
                        allwinner_hint: None,
                        spec: TargetSpec::Ssh {
                            host_id: h.id,
                            login: Box::new(h.login.clone()),
                        },
                    })
                    .collect()),
            }
        }

        fn probe(&self, target: &KeyTarget) -> Result<KeyProbeReport, String> {
            if target.id == "adb:rk-01" {
                return Ok(KeyProbeReport {
                    target_label: target.label.clone(),
                    channel: target.channel,
                    is_allwinner: false,
                    model: Some("RK3588".into()),
                    hardware: Some("rk30board".into()),
                    board_platform: Some("rk3588".into()),
                    compatible: Some("rockchip,rk3588".into()),
                    sys_info: shellrs_aw::secure_storage::SunxiSysInfo::default(),
                    emmc_device: None,
                    emmc_layout_ok: false,
                    emmc_error: Some("目标设备不是全志平台，已禁止秘钥写入。".into()),
                    existing_items: Vec::new(),
                    key_status: KeyStatus::Unavailable("非全志设备".into()),
                });
            }
            let current = self.stored_key.lock().unwrap().clone();
            let status = match current {
                Some(key) if shellrs_aw::secure_storage::is_invalid_key_placeholder(&key) => {
                    KeyStatus::Invalid {
                        value: key,
                        slot_index: 1,
                        write_protected: false,
                    }
                }
                Some(key) => KeyStatus::Present {
                    key,
                    slot_index: 1,
                    write_protected: false,
                },
                None => KeyStatus::Absent,
            };
            Ok(KeyProbeReport {
                target_label: target.label.clone(),
                channel: target.channel,
                is_allwinner: true,
                model: Some("Custom Board".into()),
                hardware: Some("sun50iw10p1".into()),
                board_platform: Some("ceres".into()),
                compatible: Some("allwinner,sun50i-a133".into()),
                sys_info: shellrs_aw::secure_storage::parse_sys_info(
                    "sunxi_platform : sun50iw10\nsunxi_chipid : 0102030405060708a1b2c3d411223344\n",
                ),
                emmc_device: Some("/dev/block/mmcblk0".into()),
                emmc_layout_ok: true,
                emmc_error: None,
                existing_items: if matches!(
                    status,
                    KeyStatus::Present { .. } | KeyStatus::Invalid { .. }
                ) {
                    vec!["szbaijie_key".into()]
                } else {
                    Vec::new()
                },
                key_status: status,
            })
        }

        fn fetch_key(&self, platform: &str, uid: &str) -> Result<String, String> {
            assert_eq!(uid, "0403020108070605d4c3b2a144332211");
            *self.last_platform.lock().unwrap() = Some(platform.to_owned());
            Ok(self.issued_key.lock().unwrap().clone())
        }

        fn write(
            &self,
            target: &KeyTarget,
            source: &KeyWriteSource,
        ) -> Result<KeyWriteResult, String> {
            *self.writes.lock().unwrap() += 1;
            let key = match source {
                KeyWriteSource::Manual(k) => k.clone(),
                KeyWriteSource::AutoFetch { .. } => panic!("must commit the reviewed key"),
            };
            *self.stored_key.lock().unwrap() = Some(key.clone());
            let report = self.probe(target)?;
            Ok(KeyWriteResult {
                written_key: key,
                report,
            })
        }
    }

    let (handle, workspace) = open_workspace(cx);
    enable_flashing(cx, &workspace);
    let fake_service = Arc::new(FakeKeyService {
        stored_key: Mutex::new(Some("faile".into())),
        issued_key: Mutex::new("k".repeat(136)),
        last_platform: Mutex::new(None),
        writes: Mutex::new(0),
    });
    workspace.update(cx, |workspace, _| {
        workspace.set_flashing_key_service(fake_service.clone());
    });

    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-native-key", cx);
    });

    // Wait for ADB target discovery; Allwinner board should be auto-preferred.
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-target-adb:aw-01").is_some()
    })
    .await;

    // Only explicitly checked targets are read. Batch results never open a key.
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-key-write").is_none());
        assert!(window.try_find("flashing-key-password").is_none());
        assert_eq!(window.find("flashing-key-batch").disabled(), Some(true));
        window.click("flashing-key-select-adb:aw-01", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-batch", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window
            .try_find("flashing-key-batch-result-adb:aw-01")
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .try_find("flashing-key-batch-result-adb:rk-01")
                .is_none()
        );
        assert!(window.try_find("flashing-key-report").is_none());
        assert!(window.try_find("flashing-key-history").is_some());
        window.click("flashing-key-select-all", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-batch", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window
            .try_find("flashing-key-batch-result-adb:rk-01")
            .is_some()
            && window
                .try_find("flashing-key-batch-result-adb:aw-01")
                .is_some()
    })
    .await;
    assert_eq!(*fake_service.writes.lock().unwrap(), 0);
    // Reading/probing works without entering any password.
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-key-write").is_none());
        assert!(window.try_find("flashing-key-password").is_none());
        window.click("flashing-key-probe", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-report").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let element = window.find("flashing-key-report");
        let report = element.label().unwrap_or_default();
        assert!(!report.contains("6 MiB"), "{report}");
        assert!(!report.contains("Secure Storage"), "{report}");
        assert!(!report.contains("eMMC"), "{report}");
    });

    // Switching to Serial and SSH channels works cleanly.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-channel-serial", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-target-serial:COM3").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-channel-ssh", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-target-ssh:1").is_some()
    })
    .await;

    // Back to ADB: check non-Allwinner device blocks writing after unlock.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-channel-adb", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-target-adb:rk-01").is_some()
    })
    .await;

    // Enable writing in settings, which requires its own password.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-close", cx)
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window.try_find("settings").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-8", cx);
    });
    for _ in 0..12 {
        if in_frame(cx, handle, |window, _| {
            window
                .try_find("flashing-key-write-enabled")
                .is_some_and(|item| item.visible())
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
            window.find("flashing-key-write-enabled").checked(),
            Some(false)
        );
        window.click("flashing-key-write-enabled", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("flashing-key-enable-password").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-enable-password", cx);
        window.input("wrong-enable-password", cx);
        window.click("flashing-key-enable-submit", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-key-enable-error").is_some());
        if passwords.is_none() {
            window.press("escape", cx);
        }
    });
    let Some((enable_password, write_password)) = passwords else {
        in_frame(cx, handle, |window, _| {
            assert_eq!(
                window.find("flashing-key-write-enabled").checked(),
                Some(false)
            );
        });
        return;
    };
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-enable-password", cx);
        window.press("secondary-a", cx);
        window.input(enable_password, cx);
        window.click("flashing-key-enable-submit", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("flashing-key-enable-password").is_none()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("flashing-key-write-enabled").checked(),
            Some(true)
        );
        window.dispatch_action(Box::new(shellrs::app::CloseSettings), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenFlashing), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-native-key", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-target-adb:rk-01").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-key-password").is_some());
        assert!(window.try_find("flashing-key-write").is_none());
    });

    // Wrong write password stays locked; the second password unlocks only writing.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-password", cx);
        window.input("wrongpass", cx);
        window.click("flashing-key-unlock", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-key-password-error").is_some());
        assert!(window.try_find("flashing-key-write").is_none());
    });

    // Correct password unlocks writing for the session.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-password", cx);
        window.input(write_password, cx);
        window.click("flashing-key-unlock", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-key-write").is_some());
    });

    // Non-Allwinner device must keep write button disabled even when unlocked.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-target-adb:rk-01", cx);
        window.click("flashing-key-probe", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-report").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("flashing-key-write").disabled(), Some(true));
    });

    // Select Allwinner device with "faile" stored and sun50iw10 (no auto platform):
    // must show invalid-key warning and require explicit/custom platform before writing.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-target-adb:aw-01", cx);
        window.click("flashing-key-probe", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-invalid").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("flashing-key-value").is_none());
        // Platform was not auto-detected ("sun50iw10"), so write stays disabled until specified.
        assert_eq!(window.find("flashing-key-write").disabled(), Some(true));
        window.click("flashing-key-preset-a133", cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_ne!(window.find("flashing-key-write").disabled(), Some(true));
        window.click("flashing-key-write", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("ok").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(*fake_service.writes.lock().unwrap(), 0);
        window.click("ok", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("flashing-key-value").is_some()
    })
    .await;
    assert_eq!(
        fake_service.last_platform.lock().unwrap().as_deref(),
        Some("a133")
    );
    assert_eq!(
        fake_service.stored_key.lock().unwrap().as_deref(),
        Some("k".repeat(136).as_str())
    );
    assert_eq!(*fake_service.writes.lock().unwrap(), 1);

    // Overwriting a present key requires an explicit confirmation.
    in_frame(cx, handle, |window, cx| {
        window.scroll(
            "flashing-key-value",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-800.))),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("flashing-key-write").label(), Some("核对密钥…"));
        window.click("flashing-key-write", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.find("flashing-key-write").disabled() != Some(true)
            && window.try_find("flashing-key-status").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("ok").is_none());
        assert_eq!(*fake_service.writes.lock().unwrap(), 1);
        *fake_service.issued_key.lock().unwrap() = "n".repeat(136);
        window.click("flashing-key-write", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("ok").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("ok").label(), Some("覆盖写入秘钥"));
        assert_eq!(*fake_service.writes.lock().unwrap(), 1);
        window.press("escape", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("ok").is_none());
        assert_eq!(*fake_service.writes.lock().unwrap(), 1);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-write", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        window.try_find("ok").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        *fake_service.issued_key.lock().unwrap() = "x".repeat(136);
        window.click("ok", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(4), |window, _| {
        *fake_service.writes.lock().unwrap() == 2
            && window.find("flashing-key-write").disabled() != Some(true)
    })
    .await;
    assert_eq!(
        fake_service.stored_key.lock().unwrap().as_deref(),
        Some("n".repeat(136).as_str())
    );

    // Refreshing clears the previous report so the write button cannot reuse it.
    in_frame(cx, handle, |window, cx| {
        window.scroll(
            "flashing-key-value",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(800.))),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-refresh", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-key-report").is_none());
        assert_eq!(window.find("flashing-key-write").disabled(), Some(true));
    });

    // Close and reopen dialog: write remains unlocked for the rest of the session.
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-key-close", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("flashing-native-key", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("flashing-key-password").is_none());
        assert!(window.try_find("flashing-key-write").is_some());
    });
}
