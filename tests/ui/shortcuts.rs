//! 设置 › 键盘快捷键, and the tab keys it lists.

use shellrs::app::{CenterTab, Shortcut, parse_keys, unparse_keys};
use shellrs::terminal::RemoteTerminalId;

use crate::support::*;

fn default_keys(id: &str) -> &'static str {
    Shortcut::find(id).unwrap().default_keys()
}

/// cmd on macOS, ctrl elsewhere.
fn primary(key: &str) -> String {
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    format!("{modifier}-{key}")
}

fn active_tab(workspace: &Entity<Workspace>, cx: &mut TestAppContext) -> Option<CenterTab> {
    cx.update(|cx| workspace.read(cx).active_tab())
}

fn terminal(id: u64) -> Option<CenterTab> {
    Some(CenterTab::Terminal(RemoteTerminalId(id)))
}

/// Open 设置 › 键盘快捷键, the fifth category.
fn open_shortcuts(cx: &mut TestAppContext, handle: WindowHandle<Root>) {
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-4", cx)
    });
}

/// Scroll the page down to the tab shortcuts, below the window's fold.
fn scroll_to_tab_shortcuts(cx: &mut TestAppContext, handle: WindowHandle<Root>) {
    in_frame(cx, handle, |window, cx| {
        let position = window.find("shortcut-keys-new-host").bounds().center();
        window.dispatch_event(
            gpui_kit::ScrollEvent {
                position,
                delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-600.))),
                modifiers: gpui_kit::Modifiers::default(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                source: gpui_kit::ScrollSource::Pointer,
            }
            .to_platform_input(),
            cx,
        );
    });
}

fn overrides(workspace: &Entity<Workspace>, cx: &mut TestAppContext) -> serde_json::Value {
    cx.update(|cx| {
        serde_json::to_value(workspace.read(cx).settings().read(cx).settings().shortcuts).unwrap()
    })
}

#[gpui_kit::test]
fn shortcut_settings_replace_new_local_terminal_with_duplicate_current(cx: &mut TestAppContext) {
    let (handle, _) = open_workspace(cx);
    assert!(Shortcut::find("new-local-terminal").is_none());
    open_shortcuts(cx, handle);
    scroll_to_tab_shortcuts(cx, handle);
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .try_find("shortcut-keys-new-local-terminal")
                .is_none()
        );
        assert!(
            window
                .find("shortcut-keys-duplicate-active-terminal")
                .visible()
        );
    });
}

#[gpui_kit::test]
async fn duplicate_current_shortcut_follows_the_active_terminal_and_custom_keys(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_remote_factory(cx, HostStore::seed(), factory);
    let duplicate = Shortcut::find("duplicate-active-terminal").unwrap();
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.press(duplicate.default_keys(), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(3))
            .is_some()
    })
    .await;
    cx.update(|cx| {
        let copy = workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(3))
            .unwrap()
            .read(cx);
        assert_eq!(copy.host_id(), HostId(WEB_01));
    });
    let custom = primary("alt-d");
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.shortcuts.set(duplicate, custom.clone()),
                cx,
            )
        });
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.press(duplicate.default_keys(), cx)
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(4))
                .is_none()
        )
    });
    in_frame(cx, handle, |window, cx| window.press(&custom, cx));
    cx.wait_for(handle.into(), Duration::from_secs(5), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(4))
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| window.press(&custom, cx));
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(5))
                .is_none()
        )
    });
}

#[gpui_kit::test]
fn tabs_are_switched_from_the_keyboard(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx)
    });
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));

    let switch = default_keys("switch-to-tab");
    let press = |keys: String, cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, cx| window.press(&keys, cx))
    };
    press(default_keys("next-tab").into(), cx);
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
    // Around the end and back.
    press(default_keys("next-tab").into(), cx);
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
    press(default_keys("previous-tab").into(), cx);
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
    press(switch.into(), cx);
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
    // 9 is the last; past the last, nothing.
    press(switch.replace('1', "9"), cx);
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
    press(switch.replace('1', "5"), cx);
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
}

#[gpui_kit::test]
fn recent_terminal_shortcut_toggles_by_use_and_skips_closed_tabs(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_STAGING_TERMINAL), cx);
    });
    in_frame(cx, handle, |window, cx| window.press("shift-tab", cx));
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
    in_frame(cx, handle, |window, cx| window.press("shift-tab", cx));
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
    in_frame(cx, handle, |window, cx| {
        window.click(("close-terminal", INITIAL_WEB_TERMINAL), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_STAGING_TERMINAL), cx);
        window.press("shift-tab", cx);
    });
    assert_eq!(
        active_tab(&workspace, cx),
        terminal(INITIAL_STAGING_TERMINAL)
    );
}

#[gpui_kit::test]
fn a_shortcut_takes_the_keys_pressed_for_it(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    scroll_to_tab_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("shortcut-keys-next-tab").visible());
        window.click("shortcut-keys-next-tab", cx);
    });
    in_frame(cx, handle, |window, cx| {
        let recorder = window.find("shortcut-recorder-next-tab");
        assert!(recorder.visible());
        assert_eq!(recorder.focused(), Some(true));
        window.press(&primary("j"), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("shortcut-recorder-next-tab").is_none());
    });
    let pressed = unparse_keys(&parse_keys(&primary("j")).unwrap());
    assert_eq!(
        overrides(&workspace, cx),
        serde_json::json!({ "next-tab": pressed })
    );

    // The new keys move on from the settings tab, the last, to the first;
    // the old ones no longer do anything.
    assert_eq!(active_tab(&workspace, cx), Some(CenterTab::Settings));
    in_frame(cx, handle, |window, cx| window.press(&primary("j"), cx));
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
    in_frame(cx, handle, |window, cx| {
        window.press(default_keys("next-tab"), cx)
    });
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
}

#[gpui_kit::test]
fn a_shortcut_turned_off_does_nothing_until_put_back(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    scroll_to_tab_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-disable-next-tab", cx)
    });
    assert_eq!(
        overrides(&workspace, cx),
        serde_json::json!({ "next-tab": null })
    );
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("shortcut-keys-next-tab").label(), Some("无"));
        window.press(default_keys("next-tab"), cx);
    });
    assert_eq!(active_tab(&workspace, cx), Some(CenterTab::Settings));

    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-reset-next-tab", cx)
    });
    assert_eq!(overrides(&workspace, cx), serde_json::json!({}));
    in_frame(cx, handle, |window, cx| {
        window.press(default_keys("next-tab"), cx)
    });
    assert_eq!(active_tab(&workspace, cx), terminal(INITIAL_WEB_TERMINAL));
}

#[gpui_kit::test]
async fn enabling_or_resetting_a_taken_shortcut_preserves_the_previous_keys(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-disable-new-host", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-keys-new-group", cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.press(default_keys("new-host"), cx)
    });
    let previous = overrides(&workspace, cx);
    assert_eq!(previous["new-group"], primary("n"));
    for id in ["shortcut-disable-new-host", "shortcut-reset-new-host"] {
        in_frame(cx, handle, |window, cx| window.click(id, cx));
        assert_eq!(overrides(&workspace, cx), previous);
        in_frame(cx, handle, |window, cx| {
            assert_eq!(window.find("shortcut-keys-new-host").label(), Some("无"));
            assert_eq!(window.notifications(cx).len(), 1, "{id}");
            window.clear_notifications(cx);
        });
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.render_frame(cx);
            window.notifications(cx).is_empty()
        })
        .await;
    }
    // The whole page can restore both rows in one operation.
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("reset", cx)
    });
    assert_eq!(overrides(&workspace, cx), serde_json::json!({}));
}

#[gpui_kit::test]
fn restoring_a_shortcut_does_not_override_a_snippet(cx: &mut TestAppContext) {
    use shellrs::app::SnippetShortcut;
    let (handle, workspace) = open_workspace(cx);
    let settings = cx.read(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings
                        .shortcuts
                        .disable(Shortcut::find("new-host").unwrap());
                    settings.snippet_shortcuts.set(
                        "fixture".into(),
                        Some(SnippetShortcut::new(primary("n"), false)),
                    );
                },
                cx,
            )
        })
    });
    open_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-reset-new-host", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1);
        assert_eq!(window.find("shortcut-keys-new-host").label(), Some("无"));
    });
    assert_eq!(
        overrides(&workspace, cx),
        serde_json::json!({"new-host": null})
    );
}

#[gpui_kit::test]
fn saved_shortcut_conflicts_name_the_other_command_and_clear_on_reassignment(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace(cx);
    let settings = cx.read(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings
                        .shortcuts
                        .set(Shortcut::find("new-group").unwrap(), primary("n"));
                },
                cx,
            )
        })
    });
    open_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        let message = window.find("shortcut-conflict-new-host");
        assert!(message.label().unwrap().contains("新建分组"));
        assert!(
            window
                .find("shortcut-conflict-new-group")
                .label()
                .unwrap()
                .contains("新建主机")
        );
        window.click("shortcut-reset-new-group", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("shortcut-conflict-new-host").is_none());
        assert!(window.try_find("shortcut-conflict-new-group").is_none());
    });
}

#[gpui_kit::test]
fn cross_scope_shortcut_is_saved_with_a_notice(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-keys-new-host", cx)
    });
    let key = default_keys("terminal-wide");
    in_frame(cx, handle, |window, cx| window.press(key, cx));
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1);
        assert!(window.try_find("shortcut-recorder-new-host").is_none());
        assert!(window.try_find("shortcut-conflict-new-host").is_none());
    });
    assert_eq!(
        overrides(&workspace, cx)["new-host"],
        unparse_keys(&parse_keys(key).unwrap())
    );
}

#[gpui_kit::test]
fn keys_that_are_taken_or_plain_are_refused_and_escape_gives_up(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    scroll_to_tab_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        window.click("shortcut-keys-next-tab", cx)
    });
    // A plain letter, another shortcut's keys, a text field's: each said
    // and refused, still listening. ⌘W does not close the tab meanwhile.
    for keys in [
        "j".to_string(),
        default_keys("new-host").to_string(),
        default_keys("close-tab").to_string(),
        primary("z"),
    ] {
        in_frame(cx, handle, |window, cx| window.press(&keys, cx));
        in_frame(cx, handle, |window, _| {
            assert!(
                window.find("shortcut-recorder-next-tab").visible(),
                "{keys}"
            );
        });
    }
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 4);
    });
    assert_eq!(active_tab(&workspace, cx), Some(CenterTab::Settings));
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("shortcut-recorder-next-tab").is_none());
        assert!(window.find("shortcut-keys-next-tab").visible());
    });
    assert_eq!(overrides(&workspace, cx), serde_json::json!({}));
}

#[gpui_kit::test]
fn the_system_wide_shortcut_starts_with_no_key_and_takes_one_the_system_knows(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace(cx);
    open_shortcuts(cx, handle);
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("shortcut-keys-show-hide-app").label(),
            Some("无")
        );
        window.click("shortcut-keys-show-hide-app", cx);
    });
    // No key the system has a name for: said and refused, still listening.
    in_frame(cx, handle, |window, cx| window.press("ctrl-alt-+", cx));
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("shortcut-recorder-show-hide-app").visible());
        assert_eq!(window.notifications(cx).len(), 1);
        window.press("alt-space", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("shortcut-recorder-show-hide-app").is_none());
    });
    assert_eq!(
        overrides(&workspace, cx),
        serde_json::json!({ "show-hide-app": "alt-space" })
    );
}

#[gpui_kit::test]
fn terminal_zoom_preserves_find_input_editing_keys(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    let view = cx.read(|cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(INITIAL_WEB_TERMINAL))
            .unwrap()
            .read(cx)
            .terminal()
            .clone()
    });
    let size = |cx: &TestAppContext| cx.read(|cx| view.read(cx).font_size(cx));
    let press = |keys: &str, cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, cx| window.press(keys, cx))
    };
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx)
    });
    press(default_keys("terminal-find"), cx);
    for (key, expected) in [("=", 14.), ("-", 13.), ("-", 12.), ("0", 13.)] {
        press(&primary(key), cx);
        assert_eq!(size(cx), px(expected));
    }
    press("escape", cx);
    cx.update(|cx| {
        let store = workspace.read(cx).settings().clone();
        store.update(cx, |store, cx| {
            store.update(
                |settings| {
                    let keys = &mut settings.shortcuts;
                    // On macOS Cmd+A is also the terminal's default Select All.
                    keys.disable(Shortcut::find("terminal-select-all").unwrap());
                    keys.set(Shortcut::find("terminal-zoom-in").unwrap(), primary("a"));
                    keys.set(Shortcut::find("terminal-zoom-out").unwrap(), "f8".into());
                },
                cx,
            );
        });
    });
    press(&primary("a"), cx);
    assert_eq!(size(cx), px(14.));
    press(default_keys("terminal-find"), cx);
    in_frame(cx, handle, |window, cx| window.input("old query", cx));
    press(&primary("a"), cx);
    in_frame(cx, handle, |window, cx| window.input("new", cx));
    assert_eq!(size(cx), px(14.));
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("terminal-find").value(), Some("new"));
    });
    press("f8", cx);
    assert_eq!(size(cx), px(13.));
}

#[gpui_kit::test]
fn the_zoom_keys_size_a_terminals_text_and_the_interface_elsewhere(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    let terminal_size = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(INITIAL_WEB_TERMINAL))
                .unwrap()
                .read(cx)
                .terminal()
                .read(cx)
                .font_size(cx)
                .as_f32()
        })
    };
    // What the interface is drawn at, and what 外观 › 界面字号 holds.
    let interface_size = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let saved = workspace
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .interface
                .font_size;
            assert_eq!(cx.theme().font_size.as_f32(), saved);
            saved
        })
    };
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal-tab", INITIAL_WEB_TERMINAL), cx)
    });
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find(("terminal", INITIAL_WEB_TERMINAL)).focused(),
            Some(true)
        );
    });
    let press = |keys: String, cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, cx| window.press(&keys, cx))
    };

    // 外观 › 界面字号 by default: 16, or 14 on Windows.
    let default = DEFAULT_INTERFACE_FONT_SIZE;

    // In a terminal only its own text changes, a pixel a step.
    press(primary("="), cx);
    assert_eq!((terminal_size(cx), interface_size(cx)), (14., default));
    cx.read(|cx| {
        assert_eq!(
            workspace
                .read(cx)
                .settings()
                .read(cx)
                .settings()
                .terminal_font
                .size,
            13.
        );
        let other = workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(INITIAL_STAGING_TERMINAL))
            .unwrap();
        assert_eq!(other.read(cx).terminal().read(cx).font_size(cx), px(13.));
    });
    press(primary("-"), cx);
    press(primary("-"), cx);
    assert_eq!((terminal_size(cx), interface_size(cx)), (12., default));
    // No smaller than 设置 › 终端 › 字号 goes.
    for _ in 0..5 {
        press(primary("-"), cx);
    }
    assert_eq!(terminal_size(cx), 10.);
    press(primary("0"), cx);
    assert_eq!((terminal_size(cx), interface_size(cx)), (13., default));

    // Elsewhere, the interface: two pixels a step, kept in the settings.
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    press(primary("="), cx);
    assert_eq!((terminal_size(cx), interface_size(cx)), (13., default + 2.));
    // No larger than 设置 › 外观 › 界面字号 goes.
    for _ in 0..3 {
        press(primary("="), cx);
    }
    assert_eq!(interface_size(cx), 20.);
    press(primary("0"), cx);
    assert_eq!((terminal_size(cx), interface_size(cx)), (13., default));
    // The settings' own one pixel steps, which the keys step on from.
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |settings, cx| {
            settings.update(|settings| settings.interface.font_size = 15., cx)
        })
    });
    cx.run_until_parked();
    assert_eq!(interface_size(cx), 15.);
    press(primary("-"), cx);
    assert_eq!(interface_size(cx), 13.);
}
