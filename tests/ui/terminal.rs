//! Terminals: local terminals, keys and input, selection, find, clearing,
//! the font and the size, links, the mouse for programs and their copies.

use std::path::PathBuf;

use crate::support::*;
use shellrs::app::SnippetShortcut;
use shellrs::app::{CopyTerminal, DuplicateTerminal, SelectAllTerminal, Shortcut};
use shellrs::host::SnippetDraft;
use shellrs::terminal::{MiddleClick, RightClick};

#[derive(Default)]
struct MonitorFactory {
    sizes: Arc<Mutex<Vec<TerminalSize>>>,
}

impl TerminalTransportFactory for MonitorFactory {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(MonitorTransport(self.sizes.clone()))
    }
}

struct MonitorTransport(Arc<Mutex<Vec<TerminalSize>>>);

impl TerminalTransport for MonitorTransport {
    fn run(
        self: Box<Self>,
        initial_size: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: async_channel::Sender<TerminalTransportEvent>,
    ) -> anyhow::Result<()> {
        events.send_blocking(TerminalTransportEvent::Started)?;
        events.send_blocking(TerminalTransportEvent::Output(b"\x1b[?1049h".to_vec()))?;
        events.send_blocking(TerminalTransportEvent::Output(monitor_screen(initial_size)))?;
        let mut fullscreen = true;
        while let Ok(command) = commands.recv() {
            match command {
                TerminalTransportCommand::Resize(size) => {
                    self.0.lock().unwrap().push(size);
                    if fullscreen {
                        events
                            .send_blocking(TerminalTransportEvent::Output(monitor_screen(size)))?;
                    }
                }
                TerminalTransportCommand::Write(bytes) if bytes == b"\x1b" => {
                    fullscreen = false;
                    events.send_blocking(TerminalTransportEvent::Output(
                        b"\x1b[?1049lreturned-shell".to_vec(),
                    ))?;
                }
                TerminalTransportCommand::Shutdown => break,
                _ => {}
            }
        }
        Ok(())
    }
}

fn monitor_screen(size: TerminalSize) -> Vec<u8> {
    let mut lines = (1..=32)
        .map(|row| {
            (0..4)
                .map(|column| format!("{:3}[|||| 90.0%]", row + column * 32))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>();
    lines.extend(
        [
            "Mem[42.9G/126G]",
            "Swp[0K/0K]",
            "Tasks: 609",
            "Load average: 102.69",
            "",
            "PID CPU% Command",
        ]
        .map(str::to_owned),
    );
    lines.extend((1..=8).map(|process| format!("{} 90.0 PROCESS_{process}", 75000 + process)));
    let mut output = String::from("\x1b[2J\x1b[H");
    for (row, line) in lines.iter().take(size.rows().saturating_sub(1)).enumerate() {
        output.push_str(&format!("\x1b[{};1H{line}", row + 1));
    }
    output.push_str(&format!("\x1b[{};1HF1Help F2Setup F10Quit", size.rows()));
    output.into_bytes()
}

#[gpui_kit::test]
async fn htop_keeps_the_configured_font_and_line_spacing_without_auto_fitting(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(MonitorFactory::default());
    let (handle, workspace) = open_workspace_with_local_terminals(
        cx,
        Arc::new(FixedLocalTerminalTransportProvider::new(factory.clone())),
        size(px(1780.), px(1080.)),
    );
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    settings.update(cx, |settings, cx| {
        settings.update(
            |settings| {
                settings.terminal_font.size = 18.;
                settings.terminal_font.line_height = 1.54;
            },
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        factory
            .sizes
            .lock()
            .unwrap()
            .last()
            .is_some_and(|size| size.cell_height() == 28 && size.rows() < 48)
            && local_screen(&workspace, cx).contains("F10Quit")
    })
    .await;
    let before = *factory.sizes.lock().unwrap().last().unwrap();
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    let resize_count = factory.sizes.lock().unwrap().len();
    for _ in 0..8 {
        in_frame(cx, handle, |window, cx| window.render_frame(cx));
    }
    assert_eq!(factory.sizes.lock().unwrap().len(), resize_count);
    cx.update(|cx| {
        assert_eq!(cx.global::<TerminalFont>().size, px(18.));
        assert_eq!(settings.read(cx).settings().terminal_font.size, 18.);
    });
    cx.simulate_window_resize(handle.into(), size(px(1500.), px(940.)));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        factory.sizes.lock().unwrap().last().is_some_and(|size| {
            size.cell_height() == before.cell_height() && size.rows() < before.rows()
        }) && !local_screen(&workspace, cx).contains("PROCESS_1")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.press("escape", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        local_screen(&workspace, cx).contains("returned-shell")
            && factory
                .sizes
                .lock()
                .unwrap()
                .last()
                .is_some_and(|size| size.cell_height() == 28)
    })
    .await;
}

#[gpui_kit::test]
async fn vim_alternate_screen_keeps_the_configured_font_size_even_in_small_windows(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, factory) = terminal_printing(
        cx,
        "\x1b[?1049h\x1b[2J\x1b[HVIM_BUFFER\r\ntext in an editor",
        "VIM_BUFFER",
    )
    .await;
    let settings = workspace.read_with(cx, |workspace, _| workspace.settings().clone());
    for font_size in [18., 28.] {
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| {
                    settings.terminal_font.size = font_size;
                    settings.terminal_font.line_height = 1.54;
                },
                cx,
            );
        });
        let configured_height = (font_size * 1.54_f32).round() as u16;
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
            window.render_frame(cx);
            factory
                .resizes
                .lock()
                .unwrap()
                .last()
                .is_some_and(|size| size.cell_height() == configured_height)
        })
        .await;
        let configured_width = factory.resizes.lock().unwrap().last().unwrap().cell_width();
        cx.simulate_window_resize(handle.into(), size(px(1280.), px(480.)));
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
            window.render_frame(cx);
            factory.resizes.lock().unwrap().last().is_some_and(|size| {
                size.cell_width() == configured_width
                    && size.cell_height() == configured_height
                    && size.rows() < 48
            }) && local_screen(&workspace, cx).contains("VIM_BUFFER")
        })
        .await;
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.settings().read(cx).settings().terminal_font.size,
                font_size
            );
        });
    }
}

#[gpui_kit::test]
async fn ai_citation_display_is_optional_and_keeps_raw_copy_and_grid_positions(
    cx: &mut TestAppContext,
) {
    const REFERENCE: &str = "\u{e200}cite\u{e202}turn0view0\u{e202}turn1search2\u{e201}";
    let output = concat!(
        "\x1b[?1049h\x1b[2J\x1b[H中文 ",
        "\u{e200}cite\u{e202}turn0view0\u{e202}turn1search2\u{e201}",
        " END\r\nnormal cite turn0view0 \u{e200} \u{f120}"
    );
    let (handle, workspace, _) = terminal_printing(cx, output, "normal cite").await;
    let original = cx.update(|cx| local_screen(&workspace, cx));
    assert!(original.contains(REFERENCE));
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-1", cx)
    });
    let position = in_frame(cx, handle, |window, _| {
        window.find("terminal-font-preview").bounds().center()
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_event(
            gpui_kit::ScrollEvent {
                position,
                delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-550.))),
                modifiers: gpui_kit::Modifiers::default(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                source: gpui_kit::ScrollSource::Pointer,
            }
            .to_platform_input(),
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        let mut page = window.within("settings");
        let mut group = page.within("group-1");
        let mut row = group.within("item-5");
        assert!(row.find("check").visible());
        assert_eq!(row.find("check").checked(), Some(false));
        row.click("check", cx);
    });
    let expected = original.replace(REFERENCE, &" ".repeat(REFERENCE.chars().count()));
    cx.update(|cx| assert_eq!(local_screen(&workspace, cx), expected));
    in_frame(cx, handle, |window, cx| window.click("close-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.dispatch_action(Box::new(SelectAllTerminal), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CopyTerminal), cx)
    });
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(original.trim_end())
        )
    });
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |settings| settings.terminal_interaction.hide_ai_citations = false,
                cx,
            )
        })
    });
    cx.run_until_parked();
    cx.update(|cx| assert_eq!(local_screen(&workspace, cx), original));
}

#[gpui_kit::test]
async fn styled_ascii_spaces_survive_terminal_redraw_zoom_and_copy(cx: &mut TestAppContext) {
    let output = "\x1b[?1049h\x1b[?2026h\x1b[2J\x1b[H\x1b[2m   \x1b[0m中文  English\x1b[2;1HOLD CONTENT\x1b[2;1H\x1b[2K\x1b[1m     ready\x1b[0m\x1b[?2026l";
    let expected = "   中文  English\n     ready";
    let (handle, workspace, _) = terminal_printing(cx, output, "ready").await;
    cx.update(|cx| assert_eq!(local_screen(&workspace, cx).trim_end(), expected));
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    for size in [18., 13.] {
        cx.update(|cx| {
            settings.update(cx, |store, cx| {
                store.update(|settings| settings.terminal_font.size = size, cx)
            })
        });
        in_frame(cx, handle, |window, _| {
            assert!(window.find(("local-terminal", 1_u64)).visible())
        });
        cx.update(|cx| assert_eq!(local_screen(&workspace, cx).trim_end(), expected));
    }
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.dispatch_action(Box::new(SelectAllTerminal), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CopyTerminal), cx)
    });
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(expected)
        )
    });
}

#[gpui_kit::test]
async fn control_wheel_zooms_terminal_text_without_reporting_to_the_program(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, factory) =
        terminal_printing(cx, "\x1b[?1000h\x1b[?1006hready", "ready").await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    let sizes = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let saved = settings.read(cx).settings();
            (saved.terminal_font.size, saved.interface.font_size)
        })
    };
    let original = sizes(cx);
    let height = last_cell_height(&factory).unwrap();
    let wheel = |cx: &mut TestAppContext, amount: f32| {
        in_frame(cx, handle, |window, cx| {
            let position = window.find(("local-terminal", 1u64)).bounds().center();
            control_wheel(window, position, amount, cx);
        });
    };
    wheel(cx, 1.);
    assert_eq!(
        cx.read(|cx| local_font_size(&workspace, cx)),
        original.0 + 1.
    );
    assert_eq!(sizes(cx), original);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        last_cell_height(&factory).is_some_and(|actual| actual > height)
    })
    .await;
    wheel(cx, -1.);
    assert_eq!(cx.read(|cx| local_font_size(&workspace, cx)), original.0);
    assert_eq!(sizes(cx), original);
    // Returning to the default by wheel alone resumes following settings.
    // A blocked step at either limit must not pin the tab at that size.
    let set_default = |cx: &mut TestAppContext, size| {
        cx.update(|cx| {
            settings.update(cx, |store, cx| {
                store.update(|settings| settings.terminal_font.size = size, cx)
            })
        });
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| local_font_size(&workspace, cx)), size);
    };
    for (limit, outward) in [(28., 1.), (10., -1.)] {
        set_default(cx, limit);
        wheel(cx, outward);
        assert_eq!(cx.read(|cx| local_font_size(&workspace, cx)), limit);
        assert_eq!(sizes(cx), (limit, original.1));
    }
    set_default(cx, 16.);
    for _ in 0..3 {
        wheel(cx, -0.25);
        assert_eq!(cx.read(|cx| local_font_size(&workspace, cx)), 16.);
    }
    wheel(cx, -0.25);
    assert_eq!(cx.read(|cx| local_font_size(&workspace, cx)), 15.);
    assert_eq!(sizes(cx), (16., original.1));
    assert!(factory.written_text().is_empty());
}

#[gpui_kit::test]
async fn regex_log_filter_highlights_copies_and_restores_terminal_output(cx: &mut TestAppContext) {
    let (handle, workspace, factory) = terminal_printing(
        cx,
        "INFO start\r\nERROR code=42\r\ninfo middle\r\nerror code=7\r\nINFO end",
        "INFO end",
    )
    .await;
    let before = cx.read(|cx| local_screen(&workspace, cx));
    in_frame(cx, handle, |window, cx| {
        window.press(
            if cfg!(target_os = "macos") {
                "cmd-f"
            } else {
                "ctrl-f"
            },
            cx,
        );
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("terminal-find").focused(), Some(true));
        window.click("terminal-find-regex", cx);
        window.input(r"^error code=\d+$", cx);
    });
    wait_for_find_count(cx, handle, "1/2").await;
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-find-lines", cx)
    });
    wait_for_find_count(cx, handle, "1/2").await;
    let original_size = cx.read(|cx| local_font_size(&workspace, cx));
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("terminal-filtered-logs").visible());
        let position = window.find("terminal-filter-results").bounds().center();
        control_wheel(window, position, 1., cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(local_font_size(&workspace, cx), original_size + 1.);
        assert_eq!(TerminalFont::current(cx).size, px(original_size));
        window.click("terminal-find-copy-results", cx);
    });
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("ERROR code=42\nerror code=7")
        );
    });
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-find-case", cx);
    });
    wait_for_find_count(cx, handle, "1/1").await;
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-find-pause", cx);
        window.input("[", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-find-error").is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("secondary-a", cx);
        window.input("error", cx);
        window.click("terminal-find-pause", cx);
    });
    wait_for_find_count(cx, handle, "1/1").await;
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("terminal-filtered-logs").is_none());
        assert_eq!(window.find(("local-terminal", 1u64)).focused(), Some(true));
    });
    assert!(factory.written_text().is_empty());
    assert_eq!(
        cx.read(|cx| local_screen(&workspace, cx)).trim_end(),
        before.trim_end()
    );
}

#[gpui_kit::test]
async fn filtered_log_zoom_keeps_the_tail_or_first_visible_result(cx: &mut TestAppContext) {
    let text = (0..120)
        .map(|i| format!("entry {i}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    let (handle, workspace, _) =
        terminal_printing(cx, Box::leak(text.into_boxed_str()), "entry 119").await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(FindInTerminal), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.input("entry", cx);
        window.click("terminal-find-lines", cx);
    });
    wait_for_find_count(cx, handle, "1/120").await;

    let scroll = |cx: &mut TestAppContext, lines| {
        in_frame(cx, handle, |window, cx| {
            let position = window.find("terminal-filter-results").bounds().center();
            window.dispatch_event(
                gpui_kit::ScrollEvent {
                    position,
                    delta: gpui_kit::ScrollDelta::Lines(point(0., lines)),
                    modifiers: gpui_kit::Modifiers::default(),
                    touch_phase: gpui_kit::TouchPhase::Moved,
                    source: gpui_kit::ScrollSource::Pointer,
                }
                .to_platform_input(),
                cx,
            );
        })
    };
    let zoom = |cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, cx| {
            let position = window.find("terminal-filter-results").bounds().center();
            control_wheel(window, position, 3., cx);
            control_wheel(window, position, 3., cx);
        })
    };
    let visible_rows = |cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, _| {
            let bounds = window.find("terminal-filter-results").bounds();
            window
                .within("terminal-filter-results")
                .elements()
                .into_iter()
                .filter(|row| {
                    row.bounds().bottom() > bounds.top() && row.bounds().top() < bounds.bottom()
                })
                .filter_map(|row| row.label()?.strip_prefix("entry ")?.parse::<usize>().ok())
                .collect::<Vec<_>>()
        })
    };
    scroll(cx, -500.);
    assert_eq!(visible_rows(cx).last(), Some(&119));
    let original = cx.read(|cx| local_font_size(&workspace, cx));
    zoom(cx);
    assert!(cx.read(|cx| local_font_size(&workspace, cx)) > original);
    assert_eq!(visible_rows(cx).last(), Some(&119));
    scroll(cx, 16.);
    let rows = visible_rows(cx);
    assert!(rows[0] > 0 && *rows.last().unwrap() < 119);
    zoom(cx);
    assert_eq!(visible_rows(cx)[0], rows[0]);
}

#[gpui_kit::test]
async fn filtered_logs_refresh_can_pause_and_never_type_into_the_shell(cx: &mut TestAppContext) {
    let (handle, workspace, factory) =
        terminal_printing(cx, "ERROR one\r\nINFO ready", "INFO ready").await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(FindInTerminal), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.input("ERROR", cx);
        window.click("terminal-find-lines", cx);
    });
    wait_for_find_count(cx, handle, "1/1").await;
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-filter-results", cx);
        window.input("must-not-reach-the-shell", cx);
    });
    assert!(factory.written_text().is_empty());
    let append = |cx: &mut TestAppContext, text: &str| {
        let terminal = cx.update(|cx| {
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal()
                .clone()
        });
        terminal.update(cx, |terminal, cx| {
            terminal.enter_command(text, true, false, cx).unwrap()
        });
    };
    append(cx, "\nERROR two");
    wait_for_find_count(cx, handle, "1/2").await;
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-find-pause", cx)
    });
    append(cx, "\nERROR three");
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).contains("ERROR three")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("terminal-find-count").label(), Some("1/2"));
        window.click("terminal-find-pause", cx);
    });
    wait_for_find_count(cx, handle, "1/3").await;
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-find-next", cx);
    });
    wait_for_find_count(cx, handle, "2/3").await;
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
}

#[gpui_kit::test]
async fn snippet_shortcuts_insert_and_execute_in_local_terminals(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.update(|cx| {
        let (store, settings) = {
            let workspace = workspace.read(cx);
            (workspace.store().clone(), workspace.settings().clone())
        };
        let public_id = store.update(cx, |store, cx| {
            let id =
                store.insert_snippet(SnippetDraft::new("长命令", "echo local shortcut", None), cx);
            store.snippet(id).unwrap().sync_id.to_string()
        });
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings
                        .snippet_shortcuts
                        .set(public_id, Some(SnippetShortcut::new("ctrl-1".into(), true)))
                },
                cx,
            );
        });
    });
    in_frame(cx, handle, |window, cx| window.press("ctrl-1", cx));
    take_written(cx, handle, &factory, "echo local shortcut\r").await;
}

#[gpui_kit::test]
async fn mouse_buttons_send_enter_and_paste_with_terminal_encoding(cx: &mut TestAppContext) {
    let (handle, workspace, factory) = terminal_printing(cx, "\x1b[?2004hready", "ready").await;
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings.terminal_interaction.right_click = RightClick::Enter;
                    settings.terminal_interaction.middle_click = MiddleClick::Paste;
                },
                cx,
            );
        });
        cx.write_to_clipboard(ClipboardItem::new_string("echo pasted".into()));
    });
    in_frame(cx, handle, |window, cx| {
        window.right_click(("local-terminal", 1u64), cx);
    });
    take_written(cx, handle, &factory, "\r").await;
    in_frame(cx, handle, |window, cx| {
        let position = window.find(("local-terminal", 1u64)).bounds().center();
        button_click_at(
            window,
            position,
            MouseButton::Middle,
            Default::default(),
            cx,
        );
    });
    take_written(cx, handle, &factory, "\x1b[200~echo pasted\x1b[201~").await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("popup-menu").is_none());
    });
}

/// Files dropped on a local terminal paste their paths, as Terminal.app
/// does (issue #181): each one word to the shell, with a space after each,
/// as a paste, from which Claude Code reads an image. The terminal takes
/// the focus, so typing goes on there.
#[gpui_kit::test]
async fn files_dropped_on_a_local_terminal_paste_their_paths(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::printing("\x1b[?2004h$ "));
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).contains('$')
    })
    .await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("host-search", cx);
        assert_ne!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        let position = window.find(("local-terminal", 1_u64)).bounds().center();
        let paths = gpui_kit::ExternalPaths(
            vec![
                PathBuf::from("/Users/me/截图 1.png"),
                PathBuf::from("/tmp/notes.txt"),
            ]
            .into(),
        );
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
    let typed = if cfg!(windows) {
        r#""/Users/me/截图 1.png" /tmp/notes.txt "#
    } else {
        r"/Users/me/截图\ 1.png /tmp/notes.txt "
    };
    let pasted = format!("\x1b[200~{typed}\x1b[201~");
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == pasted
    })
    .await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn external_files_dropped_on_background_local_tab_paste_into_that_terminal(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, _) = open_running_local_terminal(cx, factory.clone()).await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find(("local-terminal", 2_u64)).is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        let position = window.find(("local-terminal", 2_u64)).bounds().center();
        let paths = gpui_kit::ExternalPaths(vec![PathBuf::from("/tmp/on-tab.txt")].into());
        window.dispatch_event(
            gpui_kit::FileDropEvent::Entered { position, paths }.to_platform_input(),
            cx,
        );
        let position = window.find(("local-terminal-tab", 1_u64)).bounds().center();
        window.dispatch_event(
            gpui_kit::FileDropEvent::Submit { position }.to_platform_input(),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory
            .writes_by_run
            .lock()
            .unwrap()
            .iter()
            .any(|(run, data)| *run == 1 && String::from_utf8_lossy(data).contains("on-tab.txt"))
    })
    .await;
    let writes = factory.writes_by_run.lock().unwrap();
    assert!(
        !writes
            .iter()
            .any(|(run, data)| *run == 2 && String::from_utf8_lossy(data).contains("on-tab.txt"))
    );
}

/// With only an image on the clipboard, 粘贴 presses Ctrl+V for the program
/// (issue #181): Claude Code and Codex read the image from the clipboard
/// themselves. Text still pastes as text.
#[gpui_kit::test]
async fn pasting_an_image_presses_ctrl_v_for_the_program(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, _) = open_running_local_terminal(cx, factory.clone()).await;
    let keys = Shortcut::find("terminal-paste").unwrap().default_keys();
    let paste = |cx: &mut TestAppContext, item: ClipboardItem| {
        cx.write_to_clipboard(item);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.press(keys, cx);
        })
        .unwrap();
    };
    let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, b"\x89PNG".to_vec());
    paste(cx, ClipboardItem::new_image(&image));
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "\x16"
    })
    .await;
    paste(cx, ClipboardItem::new_string("ls".into()));
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "\x16ls"
    })
    .await;
}

/// 中键行为 and 右键行为 make way for a program that asked for the mouse:
/// it hears the middle and the right button, and nothing is pasted and no
/// menu opens, unless Shift is held, as in xterm (issue #89: herdr's own
/// menu on its tabs).
#[gpui_kit::test]
async fn a_program_that_asked_for_the_mouse_hears_the_middle_and_right_buttons(
    cx: &mut TestAppContext,
) {
    let (handle, workspace, factory) =
        terminal_printing(cx, "\x1b[?1000h\x1b[?1006hmouse on", "mouse on").await;
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.terminal_interaction.middle_click = MiddleClick::Paste,
                cx,
            )
        });
        cx.write_to_clipboard(ClipboardItem::new_string("剪贴板".into()));
    });
    let click = |cx: &mut TestAppContext, button: MouseButton, modifiers: gpui_kit::Modifiers| {
        in_frame(cx, handle, |window, cx| {
            let cell = cell_center(window, &factory, 2, 0);
            button_click_at(window, cell, button, modifiers, cx);
        });
    };

    click(cx, MouseButton::Middle, gpui_kit::Modifiers::none());
    take_written(cx, handle, &factory, "\x1b[<1;3;1M\x1b[<1;3;1m").await;

    click(cx, MouseButton::Middle, gpui_kit::Modifiers::shift());
    take_written(cx, handle, &factory, "剪贴板").await;

    click(cx, MouseButton::Right, gpui_kit::Modifiers::none());
    take_written(cx, handle, &factory, "\x1b[<2;3;1M\x1b[<2;3;1m").await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("popup-menu").is_none())
    });

    click(cx, MouseButton::Right, gpui_kit::Modifiers::shift());
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("popup-menu").is_some())
    });
    assert_eq!(factory.written_text(), "");
}

#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
async fn shift_insert_pastes_in_local_terminals_and_survives_keymap_rebuilds(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    in_frame(cx, handle, |window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("中文\r\nsecond".into()));
        window.click(("local-terminal", 1_u64), cx);
        window.press("shift-insert", cx);
    });
    take_written(cx, handle, &factory, "中文\nsecond").await;
    in_frame(cx, handle, |window, cx| window.press("ctrl-shift-v", cx));
    take_written(cx, handle, &factory, "中文\nsecond").await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings.shortcuts.set(
                        shellrs::app::Shortcut::find("terminal-paste").unwrap(),
                        "ctrl-alt-v".into(),
                    );
                },
                cx,
            )
        })
    });
    in_frame(cx, handle, |window, cx| window.press("shift-insert", cx));
    take_written(cx, handle, &factory, "中文\nsecond").await;
    in_frame(cx, handle, |window, cx| window.press("ctrl-alt-v", cx));
    take_written(cx, handle, &factory, "中文\nsecond").await;
    in_frame(cx, handle, |window, cx| window.press("insert", cx));
    take_written(cx, handle, &factory, "\x1b[2~").await;
    in_frame(cx, handle, |window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
        window.press("shift-insert", cx);
        window.press("enter", cx);
    });
    take_written(cx, handle, &factory, "\r").await;
}

pub(super) fn open_workspace_with_factory(
    cx: &mut TestAppContext,
    factory: Arc<FakeTerminalFactory>,
) -> (WindowHandle<Root>, Entity<Workspace>) {
    open_workspace_with_local_terminals(
        cx,
        Arc::new(FixedLocalTerminalTransportProvider::new(factory)),
        size(px(1280.), px(800.)),
    )
}

/// With `local` asked for each local terminal's start.
fn open_workspace_with_local_terminals(
    cx: &mut TestAppContext,
    local: Arc<FixedLocalTerminalTransportProvider>,
    window_size: gpui_kit::Size<gpui_kit::Pixels>,
) -> (WindowHandle<Root>, Entity<Workspace>) {
    init_app(cx);
    // Dialogs still, as in every fixture: see `open_workspace_with_tester`.
    cx.update(|cx| cx.set_reduce_motion(true));
    let mut workspace = None;
    let handle = cx.open_window(window_size, |window, cx| {
        let store = cx.new(|_| HostStore::seed());
        let remote = Arc::new(FixedRemoteTerminalTransportProvider::new(Arc::new(
            FakeTerminalFactory::default(),
        )));
        let view = cx.new(|cx| {
            Workspace::new_with_services(
                store,
                cx.new(|_| settings_store()),
                remote,
                fake_telnet_terminals(),
                fake_serial_terminals(),
                local.clone(),
                Arc::new(FakeSftpProvider::default()),
                Arc::new(FakeLocalDirectory::default()),
                Arc::new(FakeConnectionTester::default()),
                Arc::new(FakeForwardProvider::default()),
                window,
                cx,
            )
        });
        workspace = Some(view.clone());
        Root::new(view, window, cx)
    });
    (handle, workspace.expect("workspace created"))
}

#[gpui_kit::test]
async fn creates_a_local_terminal_from_the_button_and_a_command_terminal_from_the_shortcut(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .map(|element| element.label() == Some("运行中 本地终端"))
            .unwrap_or(false)
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("local-terminal", 1_u64)).visible());
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        #[cfg(target_os = "macos")]
        window.press("cmd-t", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-t", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .map(|element| element.label() == Some("ShellLF 命令终端"))
            .unwrap_or(false)
            && window.try_find(("local-terminal", 2_u64)).is_some()
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("local-terminal", 2_u64)).visible());
        assert_eq!(
            window.find("status-connection").label(),
            Some("ShellLF 命令终端")
        );
        window.click(("close-local-terminal", 2_u64), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(("local-terminal", 2_u64)).is_none());
        assert!(window.find(("local-terminal", 1_u64)).visible());
    })
    .unwrap();

    cx.update(|cx| {
        let workspace = workspace.read(cx);
        assert!(workspace.local_terminal(LocalTerminalId(1)).is_some());
        assert!(workspace.local_terminal(LocalTerminalId(2)).is_none());
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
    });
}

#[gpui_kit::test]
async fn command_terminal_ssh_opens_a_temporary_host_with_remote_tools(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.input("ssh -p 2222 ubuntu@192.0.2.10", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("tool-services")
            .is_some_and(|tool| tool.visible())
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.find("tool-files").visible());
        assert!(window.find("tool-monitor").visible());
        assert!(window.try_find(("local-terminal", 1_u64)).is_none());
    });
    cx.update(|cx| {
        let workspace = workspace.read(cx);
        let store = workspace.store().read(cx);
        assert!(store.hosts().is_empty());
        assert_eq!(store.temporary_hosts().len(), 1);
        let host = &store.temporary_hosts()[0];
        assert_eq!(host.address.as_ref(), "192.0.2.10");
        assert_eq!(host.user.as_ref(), "ubuntu");
        assert_eq!(host.port, 2222);
    });
}

async fn start_command_ssh(
    cx: &mut TestAppContext,
    factory: Arc<FakeTerminalFactory>,
) -> (WindowHandle<Root>, Entity<Workspace>) {
    let (handle, workspace) = open_workspace_with_remote_factory(cx, HostStore::empty(), factory);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.input("ssh root@192.0.2.10", cx);
        window.press("enter", cx);
    });
    (handle, workspace)
}

#[gpui_kit::test]
async fn command_terminal_recovers_after_failed_ssh_and_accepts_another_address(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::fail_first());
    let (handle, workspace) = start_command_ssh(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window
            .try_find(("local-terminal", 1_u64))
            .is_some_and(|terminal| terminal.focused() == Some(true))
            && local_screen(&workspace, cx).contains("测试启动失败")
            && local_screen(&workspace, cx)
                .trim_end()
                .ends_with("ShellLF>")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(!local_screen(&workspace, cx).contains("按 Enter 重新连接"));
        assert!(
            workspace
                .read(cx)
                .store()
                .read(cx)
                .temporary_hosts()
                .is_empty()
        );
        assert!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .is_none()
        );
        window.press("up", cx);
        window.press("backspace", cx);
        window.input("1", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(2))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    cx.update(|cx| {
        let workspace = workspace.read(cx);
        assert!(workspace.local_terminal(LocalTerminalId(1)).is_none());
        let store = workspace.store().read(cx);
        assert_eq!(store.temporary_hosts().len(), 1);
        assert_eq!(store.temporary_hosts()[0].address.as_ref(), "192.0.2.11");
        assert_eq!(factory.starts(), 2);
    });
}

#[gpui_kit::test]
async fn command_terminal_accepts_new_input_after_cancelling_ssh(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory {
        behavior: FakeBehavior::ConnectingForever,
        ..FakeTerminalFactory::default()
    });
    let (handle, workspace) = start_command_ssh(cx, factory).await;
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find(("terminal", 1_u64))
            .is_some_and(|terminal| terminal.focused() == Some(true))
    })
    .await;
    in_frame(cx, handle, |window, cx| window.press("ctrl-c", cx));
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.try_find(("local-terminal", 1_u64)).is_some()
            && local_screen(&workspace, cx).contains("连接已取消")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.input("ssh admin@192.0.2.42", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window.try_find(("terminal", 2_u64)).is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::CloseTerminal(RemoteTerminalId(2))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .store()
            .read(cx)
            .temporary_hosts()
            .is_empty()
    })
    .await;
    cx.update(|cx| {
        assert!(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .is_none()
        )
    });
}

#[gpui_kit::test]
async fn command_terminal_returns_to_prompt_after_remote_session_disconnects(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::exit_first());
    let (handle, workspace) = start_command_ssh(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window
            .try_find(("local-terminal", 1_u64))
            .is_some_and(|terminal| terminal.focused() == Some(true))
            && local_screen(&workspace, cx).contains("alpha.txt 会议纪要.md")
            && local_screen(&workspace, cx)
                .trim_end()
                .ends_with("ShellLF>")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        let screen = local_screen(&workspace, cx);
        assert!(!screen.contains("按 Enter 重新连接"));
        assert!(
            workspace
                .read(cx)
                .store()
                .read(cx)
                .temporary_hosts()
                .is_empty()
        );
        assert!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .is_none()
        );
        // Can immediately connect to a completely different SSH host.
        window.input("ssh admin@192.0.2.20", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(2))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    cx.update(|cx| {
        let workspace = workspace.read(cx);
        let store = workspace.store().read(cx);
        assert_eq!(store.temporary_hosts().len(), 1);
        assert_eq!(store.temporary_hosts()[0].address.as_ref(), "192.0.2.20");
        assert_eq!(store.temporary_hosts()[0].user.as_ref(), "admin");
    });

    // Disconnecting a live SSH session also returns to the command prompt,
    // where pressing Up + Enter can reconnect or another command can be typed.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::DisconnectTerminal(RemoteTerminalId(2))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window
            .try_find(("local-terminal", 1_u64))
            .is_some_and(|terminal| terminal.focused() == Some(true))
            && local_screen(&workspace, cx).contains("已断开连接")
            && local_screen(&workspace, cx)
                .trim_end()
                .ends_with("ShellLF>")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(!local_screen(&workspace, cx).contains("按 Enter 重新连接"));
        window.press("up", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(3))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    cx.update(|cx| {
        let workspace = workspace.read(cx);
        let store = workspace.store().read(cx);
        assert_eq!(store.temporary_hosts().len(), 1);
        assert_eq!(store.temporary_hosts()[0].address.as_ref(), "192.0.2.20");
        assert_eq!(factory.starts(), 3);
    });

    // Explicitly closing the connected SSH tab closes it instead of
    // reopening the command prompt, and cleans up the temporary host.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::CloseTerminal(RemoteTerminalId(3))),
            cx,
        );
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.try_find(("terminal", 3_u64)).is_none()
            && window.try_find(("local-terminal", 1_u64)).is_none()
            && workspace
                .read(cx)
                .store()
                .read(cx)
                .temporary_hosts()
                .is_empty()
    })
    .await;
}

#[gpui_kit::test]
async fn command_terminal_edits_at_the_cursor_with_arrows_home_end_and_delete(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.input("abcd", cx);
        window.press("left", cx);
        window.press("left", cx);
        window.press("backspace", cx);
        window.input("X", cx);
        window.press("right", cx);
        window.press("backspace", cx);
        window.press("home", cx);
        window.press("delete", cx);
        window.press("end", cx);
        window.input("!", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> Xd!")
    })
    .await;
}

#[gpui_kit::test]
async fn command_terminal_browses_history_by_prefix_and_restores_the_draft(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.input("alpha", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> alpha")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.input("al", cx);
        window.press("up", cx);
        window.input("X", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> alphaX")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("secondary-u", cx);
        window.input("draft", cx);
        window.press("up", cx);
        window.press("down", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> draft")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("secondary-u", cx);
        window.input("al", cx);
        window.press("tab", cx);
        window.press("right", cx);
        window.input("!", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> alpha!")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("secondary-u", cx);
        window.input("history -c", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).contains("命令历史已清空")
    })
    .await;
}

#[gpui_kit::test]
async fn command_terminal_filters_history_and_cancels_without_losing_input(
    cx: &mut TestAppContext,
) {
    let (handle, workspace) = open_workspace_with_store(cx, HostStore::empty());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.input("alpha demo", cx);
        window.press("enter", cx);
        window.input("beta demo", cx);
        window.press("enter", cx);
        window.press("ctrl-l", cx);
        window.press("ctrl-r", cx);
        window.input("alpha", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        let screen = local_screen(&workspace, cx);
        screen.contains("搜索历史> alpha") && screen.contains("1/1")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        let screen = local_screen(&workspace, cx);
        assert!(screen.contains("搜索历史> alpha"), "{screen:?}");
        assert!(screen.contains("> alpha demo"), "{screen:?}");
        assert!(!screen.contains("beta demo"), "{screen:?}");
        window.input("z", cx);
        window.press("enter", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        local_screen(&workspace, cx).contains("无匹配命令")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("backspace", cx);
        window.press("tab", cx);
        window.press("ctrl-left", cx);
        window.press("ctrl-r", cx);
        window.press("escape", cx);
        window.input("X", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        let screen = local_screen(&workspace, cx);
        screen.contains("ShellLF> alpha Xdemo") && !screen.contains("搜索历史>")
    })
    .await;
}

#[gpui_kit::test]
async fn ctrl_c_cancels_a_terminal_that_is_still_connecting(cx: &mut TestAppContext) {
    let mut store = HostStore::empty();
    let host = store.insert_unnotified(HostDraft::new(
        "slow-host",
        "192.0.2.55",
        22,
        "root",
        AuthKind::Password,
        None,
    ));
    let factory = Arc::new(FakeTerminalFactory {
        behavior: FakeBehavior::ConnectingForever,
        ..FakeTerminalFactory::default()
    });
    let (handle, workspace) = open_workspace_with_remote_factory(cx, store, factory);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ConnectHost(host)), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window.try_find(("terminal", 1_u64)).is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .unwrap()
                .read(cx)
                .lifecycle(cx),
            TerminalLifecycle::Starting
        );
        window.press("ctrl-c", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|terminal| {
                matches!(
                    terminal.read(cx).lifecycle(cx),
                    TerminalLifecycle::Exited { .. }
                )
            })
    })
    .await;
}

#[gpui_kit::test]
async fn command_terminal_completion_lists_saved_ssh_hosts(cx: &mut TestAppContext) {
    let mut store = HostStore::empty();
    store.insert_unnotified(HostDraft::new(
        "board",
        "10.0.0.18",
        2222,
        "deploy",
        AuthKind::Password,
        None,
    ));
    let (handle, workspace) = open_workspace_with_store(cx, store);
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::NewCommandTerminal), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|status| status.label() == Some("ShellLF 命令终端"))
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1_u64), cx);
        window.input("ssh boa", cx);
        window.press("tab", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        let screen = local_screen(&workspace, cx);
        screen.contains("1/1") && screen.contains("10.0.0.18")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("escape", cx);
        window.input("rd!", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        let screen = local_screen(&workspace, cx);
        screen.contains("ShellLF> ssh board!") && !screen.contains("10.0.0.18")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.press("ctrl-u", cx);
        window.input("ssh 10.0", cx);
        window.press("tab", cx);
        window.press("right", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx)
            .lines()
            .any(|line| line.trim_end() == "ShellLF> ssh -p 2222 deploy@10.0.0.18")
    })
    .await;
}

#[gpui_kit::test]
async fn tab_keys_are_sent_to_the_focused_terminal_when_recent_switching_is_disabled(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(
                    |settings| {
                        settings.shortcuts.disable(
                            shellrs::app::Shortcut::find("switch-to-recent-terminal").unwrap(),
                        )
                    },
                    cx,
                );
            });
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|element| element.label() == Some("运行中 本地终端"))
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        window.press("tab", cx);
        window.press("shift-tab", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "\t\x1b[Z"
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
    })
    .unwrap();
}

#[gpui_kit::test]
async fn ctrl_t_creates_a_command_terminal_while_other_control_keys_reach_the_shell(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|element| element.label() == Some("运行中 本地终端"))
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        window.press("ctrl-b", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "\x02"
    })
    .await;
    cx.run_until_parked();
    assert!(cx.update(|cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_none()
    }));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(("local-terminal", 1_u64), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-t", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(cx.update(|cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some()
    }));
}

/// Midnight Commander's keys reach it (issue #145): Shift+F5 with its Shift,
/// and F3 (查看), which the find keys take only while the find bar is
/// open. Shift+Insert pastes, except on a Mac, whose keyboard has no
/// Insert.
#[gpui_kit::test]
async fn function_keys_reach_the_program_unless_find_or_paste_take_them(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    // 查找下一个 as on Windows and Linux.
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |store, cx| {
            store.update(
                |settings| {
                    settings.shortcuts.set(
                        shellrs::app::Shortcut::find("terminal-find-next").unwrap(),
                        "f3".into(),
                    )
                },
                cx,
            )
        });
        cx.write_to_clipboard(ClipboardItem::new_string("pasted".into()));
    });
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        window.press("shift-f5", cx);
        window.press("f3", cx);
        window.press("shift-insert", cx);
    })
    .unwrap();
    let insert = if cfg!(target_os = "macos") {
        "\x1b[2;2~"
    } else {
        "pasted"
    };
    let sent = format!("\x1b[15;2~\x1bOR{insert}");
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == sent
    })
    .await;

    // With the bar open F3 finds, and the program gets nothing.
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(FindInTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("terminal-find").focused(), Some(true));
        window.press("f3", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(factory.written_text(), sent);
}

/// Outside macOS Ctrl+Insert copies what is selected and keeps the
/// selection, as in Xshell and Windows Terminal: selection tools, as
/// Feishu's, press it to read the selection (issue #158). With nothing
/// selected, and on a Mac, it goes to the program.
#[gpui_kit::test]
async fn ctrl_insert_copies_the_selection_or_reaches_the_program(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        local_screen(&workspace, cx).contains("会议纪要")
    })
    .await;
    let clipboard = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };
    let press = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
            window.press("ctrl-insert", cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    let ctrl_insert = "\x1b[2;5~";
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into())));

    press(cx);
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == ctrl_insert
    })
    .await;
    assert_eq!(clipboard(cx).as_deref(), Some("原剪贴板"));

    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(SelectAllTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();
    press(cx);
    if cfg!(target_os = "macos") {
        cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
            factory.written_text() == ctrl_insert.repeat(2)
        })
        .await;
        assert_eq!(clipboard(cx).as_deref(), Some("原剪贴板"));
        return;
    }
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("run:1$ alpha.txt 会议纪要.md")
    );
    assert_eq!(factory.written_text(), ctrl_insert);
    // Still selected: 复制 copies it again.
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into())));
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(CopyTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("run:1$ alpha.txt 会议纪要.md")
    );
}

#[gpui_kit::test]
async fn local_terminals_run_the_shell_the_settings_name(cx: &mut TestAppContext) {
    let local = fake_local_terminals();
    // Tall enough for the whole of 终端, whose groups the page's list
    // draws only near the view.
    let (handle, workspace) =
        open_workspace_with_local_terminals(cx, local.clone(), size(px(1280.), px(2400.)));
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());

    // Until one is named, the system's default shell.
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    assert_eq!(local.shells(), [LocalShell::default()]);

    // 终端 › 本地终端, the page's last group: the field is empty, and what
    // is typed in it is the setting at once.
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-1", cx)
    });
    in_frame(cx, handle, |window, cx| {
        // The field runs across the row under its title, 选择文件… at its
        // end, inside the page.
        let field = window.find("local-shell").bounds();
        let choose = window.find("browse-local-shell").bounds();
        let page = window.find("settings").bounds();
        assert!(
            field.size.width > page.size.width / 2.,
            "{field:?} in {page:?}"
        );
        assert!(field.right() <= choose.left() && choose.right() <= page.right());
        assert_eq!(window.find("local-shell").value(), Some(""));
        window.click("local-shell", cx);
        window.input("/bin/bash -l ", cx);
    });
    let shell =
        |cx: &mut TestAppContext| cx.update(|cx| settings.read(cx).settings().local_terminal.shell);
    assert_eq!(shell(cx).as_deref(), Some("/bin/bash -l"));
    in_frame(cx, handle, |window, _| {
        // The blank typed last stays in the field, ready for what follows.
        assert_eq!(window.find("local-shell").value(), Some("/bin/bash -l "));
    });

    // The open terminal takes it when it restarts, a new one at once.
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal-tab", 1_u64), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("restart-local-terminal-toolbar", 1_u64), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    let bash = LocalShell::new("/bin/bash -l");
    assert_eq!(
        local.shells(),
        [LocalShell::default(), bash.clone(), bash.clone()]
    );

    // Set back elsewhere (重置, the file read anew), the field follows.
    settings.update(cx, |store, cx| {
        store.update(|settings| settings.local_terminal.shell = None, cx)
    });
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("local-shell").value(), Some(""));
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    assert_eq!(local.shells().last(), Some(&LocalShell::default()));
}

#[gpui_kit::test]
async fn exited_local_terminal_keeps_its_tab_and_restarts_fresh(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::exit_first());
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();

    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find(("local-terminal-exit", 1_u64)).is_some()
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find(("local-terminal", 1_u64)).visible());
        assert!(window.find(("local-terminal-exit", 1_u64)).visible());
        window.click(("local-terminal", 1_u64), cx);
        window.press("enter", cx);
        assert_eq!(
            factory.starts(),
            1,
            "local shells do not opt into SSH reconnect"
        );
        assert!(!local_screen(&workspace, cx).contains("按 Enter 重新连接"));
        cx.write_to_clipboard(ClipboardItem::new_string("退出后不可粘贴".into()));
        #[cfg(target_os = "macos")]
        window.press("cmd-v", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-shift-v", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("shift-insert", cx);
        assert!(factory.written_text().is_empty());

        let bounds = window.find(("local-terminal", 1_u64)).bounds();
        window.drag(
            point(bounds.left() + px(1.), bounds.top() + px(8.)),
            point(bounds.right() - px(1.), bounds.top() + px(8.)),
            cx,
        );
        #[cfg(target_os = "macos")]
        window.press("cmd-c", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-shift-c", cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("run:1$ alpha.txt 会议纪要.md".into())
        );
        window.click(("restart-local-terminal", 1_u64), cx);
    })
    .unwrap();

    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find(("local-terminal-exit", 1_u64)).is_none()
            && window
                .try_find("status-connection")
                .map(|element| element.label() == Some("运行中 本地终端"))
                .unwrap_or(false)
    })
    .await;

    cx.update(|cx| {
        let panel = workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .clone();
        assert_eq!(
            panel.read(cx).status(cx).lifecycle(),
            &TerminalLifecycle::Running
        );
        assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
    });
}

#[gpui_kit::test]
async fn local_terminal_start_failure_is_kept_with_a_chinese_error(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::fail_first());
    let (handle, workspace) = open_workspace_with_factory(cx, factory);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();

    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find(("local-terminal-exit", 1_u64)).is_some()
    })
    .await;

    cx.update(|cx| {
        let panel = workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .unwrap()
            .clone();
        assert!(matches!(
            panel.read(cx).status(cx).lifecycle(),
            TerminalLifecycle::Failed(error) if error.contains("测试启动失败")
        ));
        assert!(
            panel
                .read(cx)
                .terminal()
                .read(cx)
                .screen_text(cx)
                .contains("终端错误：测试启动失败")
        );
    });
}

#[gpui_kit::test]
async fn terminal_selection_copies_only_on_command_and_finishes_outside_view(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, _) = open_workspace_with_factory(cx, factory);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|element| element.label() == Some("运行中 本地终端"))
    })
    .await;

    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into())));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.right_click(("local-terminal", 1_u64), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let mut popup = window.within("popup-menu");
        assert_eq!(popup.find(0_usize).label(), Some("复制"));
        popup.click(0_usize, cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("原剪贴板".into())
        );
        window.click("host-search", cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find(("local-terminal", 1_u64)).bounds();
        let from = point(bounds.left() + px(1.), bounds.top() + px(8.));
        let to = point(bounds.right() - px(1.), bounds.top() + px(8.));
        window.drag(from, to, cx);

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("原剪贴板".into())
        );
        #[cfg(target_os = "macos")]
        window.press("cmd-c", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-shift-c", cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("run:1$ alpha.txt 会议纪要.md".into())
        );

        window.right_click(("local-terminal", 1_u64), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let mut popup = window.within("popup-menu");
        assert_eq!(popup.find(0_usize).label(), Some("复制"));
        assert_eq!(popup.find(1_usize).label(), Some("粘贴"));
        popup.click(0_usize, cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find(("local-terminal", 1_u64)).bounds();
        let from = point(bounds.left() + px(100.), bounds.top() + px(8.));
        let outside = point(px(20.), bounds.top() + px(8.));
        let to = point(bounds.right() - px(1.), bounds.top() + px(8.));
        window.drag(from, outside, cx);
        #[cfg(target_os = "macos")]
        window.press("cmd-c", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-shift-c", cx);
        let selection_after_release = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("outside release leaves a valid selection");

        cx.write_to_clipboard(ClipboardItem::new_string("哨兵".into()));
        window.dispatch_event(
            MouseMoveEvent {
                position: to,
                pressed_button: Some(MouseButton::Left),
                modifiers: Default::default(),
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        #[cfg(target_os = "macos")]
        window.press("cmd-c", cx);
        #[cfg(not(target_os = "macos"))]
        window.press("ctrl-shift-c", cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(selection_after_release)
        );
        window.click(("close-local-terminal", 1_u64), cx);
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn copy_on_select_puts_what_the_mouse_selects_on_the_clipboard(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory).await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        local_screen(&workspace, cx).contains("会议纪要")
    })
    .await;

    // 终端交互 is the second group of 终端: 选中复制, off, then 右键行为.
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        window.within("settings").click("0-1", cx)
    });
    in_frame(cx, handle, |window, cx| {
        let mut settings = window.within("settings");
        let mut group = settings.within("group-1");
        assert_eq!(group.within("item-0").find("check").checked(), Some(false));
        assert_eq!(
            dropdown_value(group.within("item-1").find("btn").label()).as_deref(),
            Some("显示菜单")
        );
        group.within("item-0").click("check", cx);
    });
    cx.update(|cx| {
        assert!(
            settings
                .read(cx)
                .settings()
                .terminal_interaction
                .copy_on_select
        )
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal-tab", 1_u64), cx)
    });

    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into())));
    in_frame(cx, handle, |window, cx| {
        let bounds = window.find(("local-terminal", 1_u64)).bounds();
        let from = point(bounds.left() + px(1.), bounds.top() + px(8.));
        let to = point(bounds.right() - px(1.), bounds.top() + px(8.));
        // A click selects nothing, and the clipboard keeps what it had.
        click_at(window, from, gpui_kit::Modifiers::none(), cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("原剪贴板".into())
        );
        window.drag(from, to, cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("run:1$ alpha.txt 会议纪要.md".into())
        );
    });
}

#[gpui_kit::test]
async fn selecting_a_path_name_keeps_adjacent_slashes_out(cx: &mut TestAppContext) {
    let (handle, workspace, factory) = terminal_printing(
        cx,
        "\x1b[2J\x1b[H/vendor/\r\nroot@HelperA133:~# /vendor/\r\n\x1b[1m中文\x1b[0m /vendor/\r\nready",
        "ready",
    )
    .await;
    let cell = *factory.resizes.lock().unwrap().last().unwrap();
    let locations: Vec<_> = cx.update(|cx| {
        local_screen(&workspace, cx)
            .lines()
            .enumerate()
            .filter_map(|(row, line)| {
                line.find("/vendor/")
                    .map(|offset| (row, unicode_width::UnicodeWidthStr::width(&line[..offset])))
            })
            .collect()
    });
    assert_eq!(locations.len(), 3);
    let bounds = in_frame(cx, handle, |window, _| {
        window.find(("local-terminal", 1_u64)).bounds()
    });
    for (row, start_column) in locations {
        let at = |column: f32| {
            point(
                bounds.left() + px(cell.cell_width() as f32) * (start_column as f32 + column),
                bounds.top() + px(cell.cell_height() as f32) * (row as f32 + 0.5),
            )
        };
        // The blank half of either slash's cell is next to the word. Starting
        // there must keep that boundary instead of expanding to the whole cell.
        for (from, to) in [
            (at(0.8), at(7.2)),
            (at(7.2), at(0.8)),
            (at(1.2), at(6.8)),
            (at(6.8), at(1.2)),
        ] {
            cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
            in_frame(cx, handle, |window, cx| {
                window.drag(from, to, cx);
                window.dispatch_action(Box::new(CopyTerminal), cx);
            });
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
                Some("vendor".into()),
                "selection from {from:?} to {to:?}"
            );
        }
    }
}

#[gpui_kit::test]
async fn alt_drag_block_selection_preserves_newlines_even_with_mouse_reporting(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{Modifiers, MouseDownEvent, MouseUpEvent};

    let (handle, workspace, factory) = terminal_printing(
        cx,
        "xxabczz\r\nxxdefzz\r\nready\x1b[?1003h\x1b[?1006h",
        "ready",
    )
    .await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    let first_row = cx.update(|cx| {
        local_screen(&workspace, cx)
            .lines()
            .position(|line| line == "xxabczz")
            .expect("the block-selection fixture is visible")
    });
    for (reverse, margin, copy_on_select, expected) in [
        (false, false, true, "abc\ndef"),
        (true, false, false, "abc\ndef"),
        (false, true, true, "xxabc\nxxdef"),
    ] {
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.terminal_interaction.copy_on_select = copy_on_select,
                cx,
            );
        });
        cx.run_until_parked();
        in_frame(cx, handle, |window, cx| {
            let cell = *factory.resizes.lock().unwrap().last().unwrap();
            let mut from = cell_center(window, &factory, 2, first_row);
            from.x -= px(cell.cell_width() as f32 * 0.3);
            if margin {
                from.x = window.find("terminal-grid").bounds().left() - px(4.);
            }
            let mut to = cell_center(window, &factory, 4, first_row + 1);
            to.x += px(cell.cell_width() as f32 * 0.3);
            if reverse {
                std::mem::swap(&mut from, &mut to);
            }
            cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into()));
            let modifiers = Modifiers {
                alt: true,
                ..Modifiers::none()
            };
            window.dispatch_event(
                MouseMoveEvent {
                    position: from,
                    pressed_button: None,
                    modifiers,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: from,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: to,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::none(),
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: to,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(if copy_on_select { expected } else { "sentinel" })
            );
            cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into()));
            window.dispatch_action(Box::new(CopyTerminal), cx);
        });
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .as_deref(),
            Some(expected)
        );
    }
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert!(
        factory.written_text().is_empty(),
        "{}",
        factory.written_text()
    );
}

#[gpui_kit::test]
async fn selecting_a_long_command_respects_the_first_cell_boundary(cx: &mut TestAppContext) {
    const LINE: &str =
        "root@HelperA133:~# baijie-remote-service-test start remote -u baijie -p testpass";
    let (handle, workspace, factory) = terminal_printing(
        cx,
        "\r\nroot@HelperA133:~# baijie-remote-service-test start remote -u baijie -p testpass\r\nready",
        "ready",
    )
    .await;
    cx.simulate_window_resize(handle.into(), size(px(1100.5), px(760.5)));
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        local_screen(&workspace, cx).contains(LINE)
    })
    .await;
    let cell = *factory
        .resizes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .last()
        .expect("the terminal has been laid out");
    let (cell_width, cell_height) = (px(cell.cell_width() as f32), px(cell.cell_height() as f32));
    let line = cx
        .update(|cx| {
            local_screen(&workspace, cx)
                .lines()
                .position(|line| line.contains("baijie-remote-service-test"))
        })
        .expect("the long command is on screen");
    let (bounds, margin_x) = in_frame(cx, handle, |window, _| {
        (
            window.find(("local-terminal", 1_u64)).bounds(),
            window.find("terminal-grid").bounds().left() - px(4.),
        )
    });
    let y = bounds.top() + cell_height * (line as f32 + 0.5);
    let margin_start = point(margin_x, y);
    let start_left = point(bounds.left() + cell_width * 0.25, y);
    // The first cell's right half is the boundary after that character.
    let start_right = point(bounds.left() + cell_width * 0.75, y);
    let reverse_end = point(bounds.left() + cell_width * 0.25, y);
    let end = point(bounds.left() + cell_width * (LINE.len() as f32 + 0.5), y);
    for (from, to, expected) in [
        (margin_start, end, LINE),
        (start_left, end, LINE),
        (start_right, end, &LINE[1..]),
        (end, reverse_end, LINE),
    ] {
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        in_frame(cx, handle, |window, cx| {
            window.drag(from, to, cx);
            window.dispatch_action(Box::new(CopyTerminal), cx);
        });
        let copied = cx
            .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("a selection");
        assert_eq!(copied, expected);
    }
}

/// 全选 takes the scrollback too, without the blank lines below the text.
/// It only selects; with 选中复制 on, selecting is copying.
#[gpui_kit::test]
async fn select_all_takes_the_scrollback_too(cx: &mut TestAppContext) {
    let lines: Vec<String> = (1..=80).map(|line| format!("第 {line} 行")).collect();
    let printed: &'static str = Box::leak(format!("{}\r\n", lines.join("\r\n")).into_boxed_str());
    let (handle, workspace, _) = terminal_printing(cx, printed, "第 80 行").await;
    assert!(
        !cx.update(|cx| local_screen(&workspace, cx))
            .contains("第 1 行")
    );
    let everything = format!("run:1$ alpha.txt 会议纪要.md\n{}", lines.join("\n"));
    let clipboard = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };
    let dispatch = |cx: &mut TestAppContext, action: Box<dyn gpui_kit::Action>| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_action(action, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };

    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into())));
    dispatch(cx, Box::new(SelectAllTerminal));
    assert_eq!(clipboard(cx).as_deref(), Some("原剪贴板"));
    dispatch(cx, Box::new(CopyTerminal));
    assert_eq!(clipboard(cx), Some(everything.clone()));

    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.terminal_interaction.copy_on_select = true,
                cx,
            )
        });
        cx.write_to_clipboard(ClipboardItem::new_string("原剪贴板".into()));
    });
    dispatch(cx, Box::new(SelectAllTerminal));
    assert_eq!(clipboard(cx), Some(everything));
}

/// Below 复制, a remote terminal's menu copies its host's address and ID.
#[gpui_kit::test]
async fn a_remote_terminals_menu_copies_the_host_address_and_id(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    let public_id = workspace.read_with(cx, |workspace, cx| {
        let store = workspace.store().read(cx);
        store.host(HostId(WEB_01)).unwrap().public_id.to_string()
    });
    let pick = |cx: &mut TestAppContext, item: usize| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click(("terminal", INITIAL_WEB_TERMINAL), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let mut popup = window.within("popup-menu");
            let labels: Vec<_> = (0..5_usize)
                .map(|item| popup.find(item).label().map(str::to_owned))
                .collect();
            assert_eq!(
                labels,
                ["复制", "复制 IP", "复制 ID", "粘贴", "全选"].map(|label| Some(label.to_owned()))
            );
            popup.click(item, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };

    assert_eq!(pick(cx, 1).as_deref(), Some("10.0.1.12"));
    assert_eq!(pick(cx, 2), Some(public_id));
}

#[gpui_kit::test]
async fn right_click_pastes_or_does_nothing_when_set_to(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    let right_click = |cx: &mut TestAppContext, action: RightClick, clipboard: &str| {
        cx.update(|cx| {
            settings.update(cx, |settings, cx| {
                settings.update(
                    |settings| settings.terminal_interaction.right_click = action,
                    cx,
                )
            });
            cx.write_to_clipboard(ClipboardItem::new_string(clipboard.into()));
        });
        in_frame(cx, handle, |window, cx| {
            window.right_click(("local-terminal", 1_u64), cx)
        });
        in_frame(cx, handle, |window, _| {
            assert!(window.try_find("popup-menu").is_none())
        });
    };

    right_click(cx, RightClick::Paste, "粘贴一次");
    take_written(cx, handle, &factory, "粘贴一次").await;

    // Nothing is pasted: had it been, the next paste would follow it.
    right_click(cx, RightClick::Nothing, "不该粘贴");
    right_click(cx, RightClick::Paste, "再粘贴");
    take_written(cx, handle, &factory, "再粘贴").await;
}

#[gpui_kit::test]
async fn cjk_input_is_sent_once_and_resize_commands_are_deduplicated(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_workspace_with_factory(cx, factory.clone());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|element| element.label() == Some("运行中 本地终端"))
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("输入一次", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "输入一次"
    })
    .await;

    cx.update(|cx| {
        let terminal = workspace
            .read(cx)
            .local_terminal(LocalTerminalId(1))
            .expect("local terminal exists")
            .read(cx)
            .terminal()
            .clone();
        let screen = terminal.read(cx).screen_text(cx);
        assert_eq!(screen.matches("输入一次").count(), 1);
    });

    let resizes = factory
        .resizes
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(!resizes.is_empty());
    assert!(resizes.windows(2).all(|sizes| sizes[0] != sizes[1]));
}

/// Open a local terminal on `factory` and wait for the fake shell's banner.
async fn open_running_local_terminal(
    cx: &mut TestAppContext,
    factory: Arc<FakeTerminalFactory>,
) -> (WindowHandle<Root>, Entity<Workspace>) {
    let (handle, workspace) = open_workspace_with_factory(cx, factory);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find("status-connection")
            .is_some_and(|element| element.label() == Some("运行中 本地终端"))
    })
    .await;
    (handle, workspace)
}

/// The row height the fake shell was last told about.
fn last_cell_height(factory: &FakeTerminalFactory) -> Option<u16> {
    factory
        .resizes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .last()
        .map(TerminalSize::cell_height)
}

/// Menus are not driven here: the settings page's fields write the settings
/// store, so the test writes it the same way.
#[gpui_kit::test]
async fn the_terminal_font_setting_reaches_open_terminals_and_the_preview(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());

    // The defaults keep the 20 px rows terminals had before the setting.
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        last_cell_height(&factory) == Some(20)
    })
    .await;

    cx.update(|cx| {
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| {
                    settings.terminal_font.size = 16.;
                    settings.terminal_font.line_height = 1.5;
                },
                cx,
            )
        })
    });
    // The open terminal takes the new rows at once.
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        last_cell_height(&factory) == Some(24)
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // 终端 is the second category.
        window.within("settings").click("0-1", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let default_family = cx.update(|cx| cx.theme().mono_font_family.to_string());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let field = |window: &mut gpui_kit::Window, item: usize| {
            dropdown_value(
                window
                    .within("settings")
                    .within("group-0")
                    .within(format!("item-{item}"))
                    .find("btn")
                    .label(),
            )
        };
        assert_eq!(field(window, 0), Some(format!("{default_family}（默认）")));
        assert_eq!(field(window, 1).as_deref(), Some("16"));
        assert_eq!(
            window.find("terminal-font-preview").label(),
            Some(format!("{default_family} 16 px，行高 1.5").as_str())
        );
    })
    .unwrap();

    // A family that is not installed, say from a file copied from another
    // machine, gives way to the default instead of a wrong font.
    cx.update(|cx| {
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.terminal_font.family = Some("没有这个字体".into()),
                cx,
            )
        })
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(cx.global::<TerminalFont>().family, None);
        assert_eq!(
            settings.read(cx).settings().terminal_font.family.as_deref(),
            Some("没有这个字体")
        );
    });
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("terminal-font-preview").label(),
            Some(format!("{default_family} 16 px，行高 1.5").as_str())
        );
    })
    .unwrap();
}

fn local_font_size(workspace: &Entity<Workspace>, cx: &App) -> f32 {
    workspace
        .read(cx)
        .local_terminal(LocalTerminalId(1))
        .unwrap()
        .read(cx)
        .terminal()
        .read(cx)
        .font_size(cx)
        .as_f32()
}

fn local_screen(workspace: &Entity<Workspace>, cx: &App) -> String {
    workspace
        .read(cx)
        .local_terminal(LocalTerminalId(1))
        .expect("local terminal exists")
        .read(cx)
        .terminal()
        .read(cx)
        .screen_text(cx)
}

async fn wait_for_find_count(cx: &mut TestAppContext, handle: WindowHandle<Root>, label: &str) {
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("terminal-find-count")
            .is_some_and(|element| element.label() == Some(label))
    })
    .await;
}

#[gpui_kit::test]
async fn find_highlights_matches_and_steps_between_them(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    // The banner holds one 「alpha」; the fake shell echoes two more.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("alpha alpha", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).matches("alpha").count() == 3
    })
    .await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(FindInTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("terminal-find").focused(), Some(true));
        // Nothing is counted before there is a query.
        assert!(window.try_find("terminal-find-count").is_none());
        // The bar has its own row; clicking it must not hand the keyboard
        // back to the terminal below.
        window.click("terminal-find", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("terminal-find").focused(), Some(true));
        window.input("alpha", cx);
    })
    .unwrap();
    // The first match on screen is focused.
    wait_for_find_count(cx, handle, "1/3").await;
    // What is typed into the find bar never reaches the shell.
    assert_eq!(factory.written_text(), "alpha alpha");

    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(FindNextInTerminal), cx);
    })
    .unwrap();
    wait_for_find_count(cx, handle, "2/3").await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(Box::new(FindPreviousInTerminal), cx);
        window.dispatch_action(Box::new(FindPreviousInTerminal), cx);
    })
    .unwrap();
    // Stepping up from the first match wraps to the last.
    wait_for_find_count(cx, handle, "3/3").await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    })
    .unwrap();
    wait_for_find_count(cx, handle, "1/3").await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("backspace", cx);
        window.input("z", cx);
    })
    .unwrap();
    wait_for_find_count(cx, handle, "无结果").await;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("escape", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("terminal-find").is_none());
        assert_eq!(window.find(("local-terminal", 1_u64)).focused(), Some(true));
        window.input("!", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == "alpha alpha!"
    })
    .await;
}

#[gpui_kit::test]
async fn find_shortcut_toggles_the_bar_and_returns_focus_to_the_terminal(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, _) = open_running_local_terminal(cx, factory).await;
    let keys = shellrs::app::Shortcut::find("terminal-find")
        .unwrap()
        .default_keys();
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.find("terminal-find-bar").visible());
        assert_eq!(window.find("terminal-find").focused(), Some(true));
    });
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("terminal-find-bar").is_none());
        assert_eq!(window.find(("local-terminal", 1u64)).focused(), Some(true));
    });
    in_frame(cx, handle, |window, cx| window.press(keys, cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.find("terminal-find-bar").visible());
        assert_eq!(window.find("terminal-find").focused(), Some(true));
    });
}

#[gpui_kit::test]
async fn find_bar_reserves_a_row_and_moves_options_into_a_menu_when_narrow(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        !factory.resizes.lock().unwrap().is_empty()
    })
    .await;
    let before = in_frame(cx, handle, |window, _| {
        window.find(("local-terminal", 1u64)).bounds()
    });
    let size_before = *factory.resizes.lock().unwrap().last().unwrap();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(FindInTerminal), cx);
    });
    in_frame(cx, handle, |window, _| {
        let bar = window.find("terminal-find-bar").bounds();
        let after = window.find(("local-terminal", 1u64)).bounds();
        assert!(bar.bottom() <= after.top());
        assert!(after.top() > before.top());
        assert_eq!(after.bottom(), before.bottom());
        assert!(
            bar.size.height
                <= window.find("terminal-find").bounds().size.height + window.rem_size()
        );
        assert!(window.find("terminal-find-regex").visible());
        assert!(window.find("terminal-find-case").visible());
        assert!(window.try_find("terminal-find-options").is_none());
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.resizes.lock().unwrap().last().is_some_and(|size| {
            size.rows() < size_before.rows() && size.columns() == size_before.columns()
        })
    })
    .await;
    cx.simulate_window_resize(handle.into(), size(px(640.), px(600.)));
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-find-options").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let bar = window.find("terminal-find-bar").bounds();
        let input = window.find("terminal-find").bounds();
        assert!(window.find("terminal-find-options").visible());
        assert!(window.try_find("terminal-find-regex").is_none());
        assert!(window.try_find("terminal-find-case").is_none());
        assert_eq!(window.find("terminal-find").focused(), Some(true));
        assert!(input.size.width > px(0.));
        for id in [
            "terminal-find-options",
            "terminal-find-previous",
            "terminal-find-next",
            "terminal-find-close",
        ] {
            let bounds = window.find(id).bounds();
            assert!(bounds.left() >= bar.left() && bounds.right() <= bar.right());
            assert!(bounds.top() >= bar.top() && bounds.bottom() <= bar.bottom());
        }
    });
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(
                    |settings| {
                        settings.language = InterfaceLanguage::English;
                        settings.interface.font_size = 20.;
                    },
                    cx,
                );
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(shellrs::app::ToggleTerminalFindOption(
                shellrs::terminal::TerminalFindOption::Regex,
            )),
            cx,
        );
        window.input("[", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-find-error").is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let bar = window.find("terminal-find-bar").bounds();
        assert_eq!(window.find("terminal-find").label(), Some("Find"));
        assert!(
            bar.size.height
                <= window.find("terminal-find").bounds().size.height + window.rem_size()
        );
        assert!(bar.bottom() <= window.find("terminal-grid").bounds().top());
    });
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("terminal-find-bar").is_none());
        assert_eq!(window.find(("local-terminal", 1u64)).focused(), Some(true));
    });
    assert!(factory.written_text().is_empty());
    assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
}

/// The interface language changes under an open find bar: the placeholder
/// gpui-kit keeps is given again, and what is drawn is drawn in English.
#[gpui_kit::test]
async fn an_open_find_bar_follows_the_interface_language(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(FindInTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("terminal-find").label(), Some("查找"));
        window.input("zzz", cx);
    })
    .unwrap();
    wait_for_find_count(cx, handle, "无结果").await;

    workspace.update(cx, |workspace, cx| {
        workspace.settings().update(cx, |settings, cx| {
            settings.update(
                |settings| settings.language = InterfaceLanguage::English,
                cx,
            )
        });
    });
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("terminal-find").label(), Some("Find"));
        assert_eq!(
            window.find(("local-terminal", 1_u64)).label(),
            Some("Local terminal 1")
        );
    })
    .unwrap();
    wait_for_find_count(cx, handle, "No results").await;
}

#[gpui_kit::test]
async fn clearing_a_terminal_keeps_only_the_prompt_line(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("root@localhost:~# ", cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).contains("root@localhost:~#")
    })
    .await;
    assert!(
        cx.update(|cx| local_screen(&workspace, cx))
            .contains("alpha.txt")
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(ClearTerminal), cx);
    })
    .unwrap();
    cx.run_until_parked();

    assert_eq!(
        cx.update(|cx| local_screen(&workspace, cx)).trim_end(),
        "root@localhost:~#"
    );
    // Clearing happens on this side; the shell is not sent anything.
    assert_eq!(factory.written_text(), "root@localhost:~# ");
}

#[gpui_kit::test]
async fn the_status_bar_shows_the_size_of_the_terminal_in_front(cx: &mut TestAppContext) {
    let (handle, workspace) = open_workspace(cx);
    let terminal = RemoteTerminalId(FIRST_NEW_TERMINAL);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.dispatch_action(Box::new(ConnectHost(HostId(WEB_01))), cx);
    })
    .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        remote_lifecycle(&workspace, terminal, cx) == TerminalLifecycle::Running
    })
    .await;
    let columns = |cx: &App| {
        workspace
            .read(cx)
            .remote_terminal(terminal)
            .expect("terminal exists")
            .read(cx)
            .status(cx)
            .columns()
    };
    // Whether the status bar shows the terminal's screen as it is now.
    let shows_its_size = |window: &mut gpui_kit::Window, cx: &mut App| {
        let status = workspace
            .read(cx)
            .remote_terminal(terminal)
            .expect("terminal exists")
            .read(cx)
            .status(cx);
        let size = format!("{}×{}", status.columns(), status.rows());
        window
            .try_find("status-terminal-size")
            .is_some_and(|element| element.label() == Some(size.as_str()))
    };
    // Laid out in the window, not the 80 columns it starts with.
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        columns(cx) > 80 && shows_its_size(window, cx)
    })
    .await;
    let wide = cx.update(|cx| columns(cx));

    // A smaller window, a smaller terminal, and the status bar follows.
    cx.simulate_window_resize(handle.into(), size(px(900.), px(600.)));
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        columns(cx) < wide && shows_its_size(window, cx)
    })
    .await;

    // An SFTP tab has no terminal, so no size either.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenExplorer(HostId(WEB_01))), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window
            .try_find(("explorer", SFTP_TAB))
            .is_some_and(|explorer| explorer.visible())
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("status-connection").visible());
        assert!(window.try_find("status-terminal-size").is_none());
        window.click("new-local-terminal", cx);
    });

    // A local terminal shows its own.
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        let Some(local) = workspace.read(cx).local_terminal(LocalTerminalId(1)) else {
            return false;
        };
        let status = local.read(cx).status(cx);
        let size = format!("{}×{}", status.columns(), status.rows());
        // Laid out, so no longer the 80×24 it starts with.
        size != "80×24"
            && window
                .try_find("status-terminal-size")
                .is_some_and(|element| element.label() == Some(size.as_str()))
    })
    .await;
}

/// Where the cell `(column, row)` of the first local terminal is, by the cell
/// size the fake shell was told of.
fn cell_center(
    window: &mut gpui_kit::Window,
    factory: &FakeTerminalFactory,
    column: usize,
    row: usize,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    let size = *factory
        .resizes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .last()
        .expect("the terminal has been laid out");
    let bounds = window.find(("local-terminal", 1_u64)).bounds();
    point(
        bounds.left() + px(size.cell_width() as f32 * (column as f32 + 0.5)),
        bounds.top() + px(size.cell_height() as f32 * (row as f32 + 0.5)),
    )
}

/// A local terminal whose shell has printed `text`, which ends in `marker`,
/// laid out.
async fn terminal_printing(
    cx: &mut TestAppContext,
    text: &'static str,
    marker: &'static str,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Arc<FakeTerminalFactory>,
) {
    let factory = Arc::new(FakeTerminalFactory::printing(text));
    let (handle, workspace) = open_running_local_terminal(cx, factory.clone()).await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        local_screen(&workspace, cx).contains(marker) && last_cell_height(&factory).is_some()
    })
    .await;
    (handle, workspace, factory)
}

#[gpui_kit::test]
async fn links_open_with_the_command_key_and_show_where_they_lead(cx: &mut TestAppContext) {
    // The prompt line is row 0; the link starts row 1.
    let (handle, _, factory) =
        terminal_printing(cx, "https://example.com/docs. 文档\r\n", "文档").await;

    // A plain click selects, as it always has, and opens nothing.
    in_frame(cx, handle, |window, cx| {
        let link = cell_center(window, &factory, 2, 1);
        click_at(window, link, gpui_kit::Modifiers::none(), cx);
    });
    assert_eq!(cx.opened_url(), None);

    // Resting on it shows where it leads, without the full stop.
    cx.background_executor
        .advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        assert_eq!(
            window.find("terminal-link-tooltip").label(),
            Some("https://example.com/docs")
        );
        let link = cell_center(window, &factory, 2, 1);
        click_at(window, link, gpui_kit::Modifiers::secondary_key(cx), cx);
    });
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/docs"));
}

/// A program that asks for the background and then for the cursor, as
/// termenv does (ollama), hears the answers in that order: it takes a
/// cursor report coming first to mean no color is coming, and the color
/// that comes after would reach the shell as typed text.
#[gpui_kit::test]
async fn a_program_hears_its_queries_answered_in_the_order_asked(cx: &mut TestAppContext) {
    let (handle, _, factory) = terminal_printing(cx, "\x1b]11;?\x1b\\\x1b[6nasked", "asked").await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text().contains('R')
    })
    .await;
    let written = factory.written_text();
    assert!(written.starts_with("\x1b]11;rgb:"), "{written:?}");
    assert!(written.ends_with("\x1b\\\x1b[2;1R"), "{written:?}");
}

/// Wait until the fake shell has been sent `expected`, which it records on
/// its own thread, and forget it.
async fn take_written(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    factory: &FakeTerminalFactory,
    expected: &str,
) {
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.written_text() == expected
    })
    .await;
    factory
        .writes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

#[gpui_kit::test]
async fn terminal_history_stays_put_when_switching_tabs(cx: &mut TestAppContext) {
    let text: String = (1..=200).map(|line| format!("line {line}\r\n")).collect();
    let (handle, workspace, _) = terminal_printing(cx, String::leak(text + "end"), "end").await;
    in_frame(cx, handle, |window, cx| window.press("shift-pageup", cx));
    let scrolled = cx.read(|cx| local_screen(&workspace, cx));
    assert!(!scrolled.contains("end"));
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find(("local-terminal", 1_u64)).is_none());
        window.click(("local-terminal-tab", 1_u64), cx)
    });
    in_frame(cx, handle, |_, cx| {
        assert_eq!(local_screen(&workspace, cx), scrolled)
    });
}

#[gpui_kit::test]
async fn programs_that_ask_for_the_mouse_hear_clicks_and_the_wheel(cx: &mut TestAppContext) {
    // 1000: clicks, 1006: SGR encoding.
    let (handle, _, factory) =
        terminal_printing(cx, "\x1b[?1000h\x1b[?1006hmouse on", "mouse on").await;
    in_frame(cx, handle, |window, cx| {
        let cell = cell_center(window, &factory, 2, 0);
        click_at(window, cell, gpui_kit::Modifiers::none(), cx);
    });
    take_written(cx, handle, &factory, "\x1b[<0;3;1M\x1b[<0;3;1m").await;

    // Shift keeps the mouse for selecting text: the program hears only the
    // wheel after it.
    in_frame(cx, handle, |window, cx| {
        let cell = cell_center(window, &factory, 2, 0);
        click_at(window, cell, gpui_kit::Modifiers::shift(), cx);
        let position = cell_center(window, &factory, 4, 1);
        window.dispatch_event(
            gpui_kit::ScrollEvent {
                position,
                delta: gpui_kit::ScrollDelta::Lines(point(0., 1.)),
                modifiers: gpui_kit::Modifiers::default(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                source: gpui_kit::ScrollSource::Pointer,
            }
            .to_platform_input(),
            cx,
        );
    });
    take_written(cx, handle, &factory, "\x1b[<64;5;2M").await;
}

#[gpui_kit::test]
async fn the_scrollbar_scrolls_back_through_the_history(cx: &mut TestAppContext) {
    let text: String = (1..=200).map(|line| format!("line {line}\r\n")).collect();
    let (handle, workspace, _) = terminal_printing(cx, String::leak(text + "end"), "end").await;
    let screen = |cx: &mut TestAppContext| cx.read(|cx| local_screen(&workspace, cx));
    assert!(!screen(cx).lines().any(|line| line == "line 1"));

    // A click at the top of the scrollbar's track, in the margin beside the
    // text, goes to the oldest line.
    in_frame(cx, handle, |window, cx| {
        let terminal = window.find(("local-terminal", 1_u64)).bounds();
        let top = point(terminal.right() + px(2.), terminal.top() + px(2.));
        click_at(window, top, gpui_kit::Modifiers::none(), cx);
    });
    let lines = screen(cx);
    assert!(lines.lines().any(|line| line == "line 1"), "{lines}");
    assert!(!lines.contains("end"), "{lines}");
}

/// Shift+PageUp and Shift+PageDown page through the history, everywhere
/// (issue #148); the program hears neither.
#[gpui_kit::test]
async fn shift_page_keys_page_through_the_history(cx: &mut TestAppContext) {
    let text: String = (1..=200).map(|line| format!("line {line}\r\n")).collect();
    let (handle, workspace, factory) =
        terminal_printing(cx, String::leak(text + "end"), "end").await;
    let screen = |cx: &mut TestAppContext| cx.read(|cx| local_screen(&workspace, cx));
    let number = |line: &str| {
        line.strip_prefix("line ")
            .and_then(|number| number.parse::<usize>().ok())
    };
    let top = screen(cx).lines().find_map(number).unwrap();

    // A page: the line above the top one is now at the bottom.
    in_frame(cx, handle, |window, cx| window.press("shift-pageup", cx));
    let lines = screen(cx);
    assert_eq!(
        lines.lines().rev().find_map(number),
        Some(top - 1),
        "{lines}"
    );
    in_frame(cx, handle, |window, cx| window.press("shift-pagedown", cx));
    let lines = screen(cx);
    assert!(lines.contains("end"), "{lines}");
    assert_eq!(factory.written_text(), "");
}

/// A full-screen program has no history, so it gets the keys, as less's
/// Shift+PageUp.
#[gpui_kit::test]
async fn a_full_screen_program_gets_the_shift_page_keys(cx: &mut TestAppContext) {
    let (handle, _, factory) = terminal_printing(cx, "\x1b[?1049hfull screen", "full screen").await;
    in_frame(cx, handle, |window, cx| {
        window.press("shift-pageup", cx);
        window.press("shift-pagedown", cx);
    });
    take_written(cx, handle, &factory, "\x1b[5;2~\x1b[6;2~").await;
}

/// A selection dragged past the bottom takes the view down with it, step
/// by step while the pointer stays out there, as in every editor; the wheel
/// turned while dragging does the same. It stops once let go.
#[gpui_kit::test]
async fn a_selection_dragged_past_the_edge_scrolls_on(cx: &mut TestAppContext) {
    use gpui_kit::{
        MouseDownEvent, MouseUpEvent, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase,
    };

    let text: String = (1..=200).map(|line| format!("line {line}\r\n")).collect();
    let (handle, workspace, _) = terminal_printing(cx, String::leak(text + "end"), "end").await;
    let screen = |cx: &mut TestAppContext| cx.read(|cx| local_screen(&workspace, cx));
    // The topmost numbered line on screen; the oldest line is the prompt.
    let first_line = |cx: &mut TestAppContext| {
        screen(cx).lines().find_map(|line| {
            line.strip_prefix("line ")
                .and_then(|number| number.trim().parse::<usize>().ok())
        })
    };

    // To the oldest line, then press at the start of it.
    let terminal = cx
        .update_window(handle.into(), |_, window, _| {
            window.find(("local-terminal", 1_u64)).bounds()
        })
        .unwrap();
    in_frame(cx, handle, |window, cx| {
        let top = point(terminal.right() + px(2.), terminal.top() + px(2.));
        click_at(window, top, gpui_kit::Modifiers::none(), cx);
    });
    assert_eq!(first_line(cx), Some(1));
    let start = point(terminal.left() + px(1.), terminal.top() + px(4.));
    let below = point(terminal.left() + px(40.), terminal.bottom() + px(30.));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_event(
            MouseDownEvent {
                button: MouseButton::Left,
                position: start,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            MouseMoveEvent {
                position: below,
                pressed_button: Some(MouseButton::Left),
                modifiers: Default::default(),
            }
            .to_platform_input(),
            cx,
        );
    });

    // Held out there, it goes on scrolling down.
    for _ in 0..5 {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }
    let scrolled = first_line(cx).expect("still in the history");
    assert!(scrolled > 5, "scrolled to line {scrolled}");

    // The wheel, still dragging, takes it further.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_event(
            ScrollEvent {
                position: point(terminal.left() + px(40.), terminal.bottom() - px(4.)),
                delta: ScrollDelta::Lines(point(0., -5.)),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            }
            .to_platform_input(),
            cx,
        );
    });
    let wheeled = first_line(cx).expect("still in the history");
    assert!(wheeled > scrolled, "{wheeled} after {scrolled}");

    // Let go: what was selected runs from line 1 to the bottom of the view,
    // and nothing scrolls any more.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_event(
            MouseUpEvent {
                button: MouseButton::Left,
                position: below,
                modifiers: Default::default(),
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_action(Box::new(CopyTerminal), cx);
    });
    let copied = cx
        .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .expect("a selection");
    assert!(copied.starts_with("run:1$"), "from the first row: {copied}");
    assert!(copied.contains("\nline 1\nline 2\n"), "{copied}");
    // Down to the bottom row, as far across as the pointer.
    let last = screen(cx).lines().last().unwrap_or_default().to_string();
    let end = copied.lines().last().unwrap_or_default();
    assert!(
        !end.is_empty() && last.starts_with(end),
        "{end:?} of {last:?}"
    );
    let settled = first_line(cx);
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(first_line(cx), settled);
}

#[gpui_kit::test]
async fn a_program_copies_to_the_local_clipboard(cx: &mut TestAppContext) {
    // 「你好」 in base64.
    let (handle, _, _) = terminal_printing(cx, "\x1b]52;c;5L2g5aW9\x07copied", "copied").await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        cx.read_from_clipboard().and_then(|item| item.text()) == Some("你好".into())
    })
    .await;
}

/// Have local terminal `id` print `text`: the fake shell prints back what it
/// is sent, and a paste outside bracketed paste mode sends it as it is.
fn print_into(cx: &mut TestAppContext, workspace: &Entity<Workspace>, id: u64, text: &str) {
    cx.update(|cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        let terminal = workspace
            .read(cx)
            .local_terminal(LocalTerminalId(id))
            .expect("the terminal is open")
            .read(cx)
            .terminal()
            .clone();
        terminal.update(cx, |terminal, cx| terminal.paste_clipboard(cx));
    });
}

#[gpui_kit::test]
async fn tab_output_indicator_marks_only_unread_background_output(cx: &mut TestAppContext) {
    let (handle, workspace) =
        open_running_local_terminal(cx, Arc::new(FakeTerminalFactory::default())).await;
    let tab_frame = cx.update(|cx| {
        (
            "dock-tab-frame",
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(1))
                .unwrap()
                .entity_id()
                .as_u64(),
        )
    });
    print_into(cx, &workspace, 1, "foreground-output");
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        local_screen(&workspace, cx).contains("foreground-output")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
        window.click("new-local-terminal", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some_and(|panel| {
                panel.read(cx).status(cx).lifecycle() == &TerminalLifecycle::Running
            })
    })
    .await;
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.terminal_font.size = 16., cx)
        })
    });
    let idle_title = in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
        window.find(("local-terminal-tab", 1u64)).bounds()
    });
    print_into(cx, &workspace, 1, "background-output");
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .within(("local-terminal-tab", 1u64))
            .try_find("new-output")
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, _| {
        let dot = window
            .within(("local-terminal-tab", 1u64))
            .find("new-output");
        assert_eq!(dot.label(), Some("有新输出"));
        assert!(dot.bounds().size.width >= px(6.5));
        let title = window.find(("local-terminal-tab", 1u64)).bounds();
        let strip = window.within(tab_frame).find("new-output-strip").bounds();
        let frame = window.find(tab_frame).bounds();
        assert_eq!(strip.top(), frame.top());
        assert_eq!(strip.left(), frame.left());
        assert_eq!(strip.size.width, frame.size.width);
        assert_eq!(strip.size.height, px(1.));
        assert!(strip.top() < title.top());
        assert!(strip.size.width > title.size.width);
        assert_eq!(title.size, idle_title.size);
        assert_eq!(title.origin, idle_title.origin);
        assert!(dot.bounds().center().x < title.center().x);
        assert!(dot.bounds().left() >= title.left());
        assert!(dot.bounds().top() >= title.top());
        assert!(dot.bounds().bottom() <= title.bottom());
    });
    cx.update(|cx| cx.set_reduce_motion(false));
    for elapsed in [600, 500] {
        cx.executor().advance_clock(Duration::from_millis(elapsed));
        in_frame(cx, handle, |window, _| {
            let dot = window
                .within(("local-terminal-tab", 1u64))
                .find("new-output");
            assert_eq!(dot.label(), Some("有新输出"));
            assert!(dot.visible());
            assert!(window.within(tab_frame).find("new-output-strip").visible());
            assert_eq!(
                window.find(("local-terminal-tab", 1u64)).bounds(),
                idle_title
            );
        });
    }
    cx.update(|cx| cx.set_reduce_motion(true));
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal-tab", 1u64), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
        window.click(("local-terminal-tab", 2u64), cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(tab_frame)
                .try_find("new-output-strip")
                .is_none()
        );
        assert_eq!(
            window.find(("local-terminal-tab", 1u64)).bounds().size,
            idle_title.size
        );
    });
    print_into(cx, &workspace, 1, "another-background-output");
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .within(("local-terminal-tab", 1u64))
            .try_find("new-output")
            .is_some()
    })
    .await;
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.notifications.tab_output = false, cx)
        })
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
    });
    print_into(cx, &workspace, 1, "disabled-output");
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        local_screen(&workspace, cx).contains("disabled-output")
    })
    .await;
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(|settings| settings.notifications.tab_output = true, cx)
        })
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
    });
    print_into(cx, &workspace, 1, "enabled-again");
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .within(("local-terminal-tab", 1u64))
            .try_find("new-output")
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("close-local-terminal", 1u64), cx)
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find(("local-terminal-tab", 1u64)).is_none());
    });
}

#[gpui_kit::test]
async fn local_output_repaints_without_notifying_the_workspace(cx: &mut TestAppContext) {
    let (handle, workspace) =
        open_running_local_terminal(cx, Arc::new(FakeTerminalFactory::default())).await;
    in_frame(cx, handle, |window, cx| {
        window.click(("local-terminal", 1u64), cx)
    });
    cx.run_until_parked();
    let notifications = Arc::new(AtomicUsize::new(0));
    let counted = notifications.clone();
    let _subscription = cx.update(|cx| {
        cx.observe(&workspace, move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
        })
    });
    for round in 0..5 {
        let marker = format!("local-frame-{round}");
        in_frame(cx, handle, |window, cx| window.input(&marker, cx));
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.find(("local-terminal", 1u64)).visible()
                && local_screen(&workspace, cx).contains(&marker)
        })
        .await;
    }
    assert_eq!(notifications.load(Ordering::SeqCst), 0);
}

#[gpui_kit::test]
async fn remote_output_repaints_without_notifying_the_workspace(cx: &mut TestAppContext) {
    let (store, host) = one_host_store(AuthKind::Password);
    let (handle, workspace) =
        open_workspace_with_remote_factory(cx, store, Arc::new(FakeTerminalFactory::default()));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ConnectHost(host)), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx).accepts_input())
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1u64), cx)
    });
    cx.run_until_parked();
    let notifications = Arc::new(AtomicUsize::new(0));
    let counted = notifications.clone();
    let _subscription = cx.update(|cx| {
        cx.observe(&workspace, move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
        })
    });
    for round in 0..5 {
        let marker = format!("remote-frame-{round}");
        in_frame(cx, handle, |window, cx| window.input(&marker, cx));
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            let owner = workspace.read(cx);
            let terminal = owner
                .remote_terminal(RemoteTerminalId(1))
                .unwrap()
                .read(cx)
                .terminal();
            window.find(("terminal", 1u64)).visible()
                && terminal.read(cx).screen_text(cx).contains(&marker)
        })
        .await;
    }
    assert_eq!(notifications.load(Ordering::SeqCst), 0);
}

#[gpui_kit::test]
async fn tab_output_indicator_does_not_reappear_for_an_idle_cli_redraw(cx: &mut TestAppContext) {
    let (handle, workspace) =
        open_running_local_terminal(cx, Arc::new(FakeTerminalFactory::default())).await;
    let finished = "\x1b[?2026h\x1b[2J\x1b[HFinished answer\r\n> \x1b[?2026l";
    print_into(cx, &workspace, 1, finished);
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        local_screen(&workspace, cx).contains("Finished answer")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some_and(|panel| {
                panel.read(cx).status(cx).lifecycle() == &TerminalLifecycle::Running
            })
    })
    .await;
    for (title, redraw) in [
        ("idle-cursor", "\x1b[?25l\x1b[H\x1b[?25h"),
        ("idle-redraw", finished),
    ] {
        print_into(cx, &workspace, 1, &format!("{redraw}\x1b]0;{title}\x07"));
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
            window.render_frame(cx);
            window.find(("local-terminal-tab", 1u64)).label() == Some(title)
        })
        .await;
        in_frame(cx, handle, |window, _| {
            assert!(
                window
                    .within(("local-terminal-tab", 1u64))
                    .try_find("new-output")
                    .is_none()
            );
        });
    }
    let new_answer = "\x1b[?2026h\x1b[2J\x1b[HAnother answer\r\n> \x1b[?2026l";
    print_into(cx, &workspace, 1, new_answer);
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .within(("local-terminal-tab", 1u64))
            .try_find("new-output")
            .is_some()
    })
    .await;
    print_into(
        cx,
        &workspace,
        1,
        &format!("{new_answer}\x1b]0;answer-finished\x07"),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window.find(("local-terminal-tab", 1u64)).label() == Some("answer-finished")
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_some()
        );
        window.click(("local-terminal-tab", 1u64), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
        window.click(("local-terminal-tab", 2u64), cx);
    });
    print_into(
        cx,
        &workspace,
        1,
        &format!("{new_answer}\x1b]0;idle-after-reading\x07"),
    );
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window.find(("local-terminal-tab", 1u64)).label() == Some("idle-after-reading")
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("local-terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
    });
}

#[gpui_kit::test]
async fn tab_output_indicator_also_tracks_remote_terminals(cx: &mut TestAppContext) {
    let (mut store, host) = one_host_store(AuthKind::Password);
    store.set_host_os_unnotified(host, Some(HostOs::RedHat));
    let (handle, workspace) =
        open_workspace_with_remote_factory(cx, store, Arc::new(FakeTerminalFactory::default()));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ConnectHost(host)), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| panel.read(cx).lifecycle(cx) == TerminalLifecycle::Running)
    })
    .await;
    let tab_frame = cx.update(|cx| {
        (
            "dock-tab-frame",
            workspace
                .read(cx)
                .remote_terminal(RemoteTerminalId(1))
                .unwrap()
                .entity_id()
                .as_u64(),
        )
    });
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    let idle_remote = in_frame(cx, handle, |window, _| {
        (
            window.find(("terminal-tab", 1u64)).bounds(),
            window.find(("terminal-tab-os", 1u64)).bounds(),
        )
    });
    cx.update(|cx| {
        let terminal = workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .clone();
        terminal.update(cx, |terminal, cx| {
            terminal
                .enter_command("remote-background-output", false, false, cx)
                .unwrap();
        });
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .within(("terminal-tab", 1u64))
            .try_find("new-output")
            .is_some()
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        let mark = window.find(("terminal-tab-os", 1u64)).bounds();
        let badge = window
            .within(("terminal-tab", 1u64))
            .find("new-output")
            .bounds();
        assert!(badge.right() < mark.left());
        assert!(badge.size.width >= px(6.5));
        assert_eq!(
            window.find(("terminal-tab", 1u64)).bounds().size,
            idle_remote.0.size
        );
        assert_eq!(mark.origin, idle_remote.1.origin);
        let strip = window.within(tab_frame).find("new-output-strip").bounds();
        let frame = window.find(tab_frame).bounds();
        assert_eq!(strip.size.width, frame.size.width);
        assert_eq!(strip.top(), frame.top());
        assert_eq!(strip.size.height, px(1.));
        assert!(strip.size.width > idle_remote.0.size.width);
        window.click(("terminal-tab", 1u64), cx)
    });
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("terminal-tab", 1u64))
                .try_find("new-output")
                .is_none()
        );
        assert!(
            window
                .within(tab_frame)
                .try_find("new-output-strip")
                .is_none()
        );
    });
}

/// The system notifications shown once there are `count` of them.
async fn system_notifications(
    cx: &mut TestAppContext,
    count: usize,
) -> Vec<gpui_kit::SystemNotification> {
    for _ in 0..200 {
        let shown = cx.shown_system_notifications();
        if shown.len() >= count {
            return shown;
        }
        cx.executor().timer(Duration::from_millis(10)).await;
    }
    panic!(
        "expected {count} system notifications, got {:?}",
        cx.shown_system_notifications()
    );
}

fn in_window(cx: &mut TestAppContext, handle: WindowHandle<Root>) -> usize {
    cx.update_window(handle.into(), |_, window, cx| {
        window.notifications(cx).len()
    })
    .unwrap()
}

#[gpui_kit::test]
async fn terminals_notify_where_the_user_will_see_it(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory).await;
    // Test windows start out not active.
    in_frame(cx, handle, |window, _| window.activate_window());
    assert!(cx.shown_system_notifications().is_empty());

    // In sight, a program's notice shows in the window; the bell says nothing.
    print_into(cx, &workspace, 1, "\x1b]777;notify;构建;完成\x07\x07");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(in_window(cx, handle), 1);
    assert!(cx.shown_system_notifications().is_empty());

    // Its notice gone, the first terminal rings behind a second one.
    cx.background_executor
        .advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert_eq!(in_window(cx, handle), 0);
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some_and(|terminal| {
                terminal.read(cx).status(cx).lifecycle() == &TerminalLifecycle::Running
            })
    })
    .await;
    print_into(cx, &workspace, 1, "y/N\x07");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;

    // With the window away, a notice goes to the system, under the tab's
    // name, and clicking it shows that terminal.
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).active_tab(),
            Some(shellrs::app::CenterTab::LocalTerminal(LocalTerminalId(2)))
        );
    });
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    print_into(cx, &workspace, 1, "\x1b]9;部署完成\x07");
    let shown = system_notifications(cx, 1).await;
    assert_eq!(shown[0].tag.as_ref(), "terminal:local:1");
    assert_eq!(shown[0].title.as_ref(), "本地终端 1");
    assert_eq!(shown[0].body.as_ref(), "部署完成");
    cx.simulate_system_notification_response(gpui_kit::SystemNotificationResponse {
        tag: shown[0].tag.clone(),
        action_id: None,
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).active_tab(),
            Some(shellrs::app::CenterTab::LocalTerminal(LocalTerminalId(1)))
        );
    });
}

#[gpui_kit::test]
async fn a_terminal_in_a_split_beside_rings_without_a_reminder(cx: &mut TestAppContext) {
    use gpui_kit::component::Placement;
    use gpui_kit::component::dock::{DockPlacement, InsertTarget, PanelId};

    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory).await;
    in_frame(cx, handle, |window, _| window.activate_window());
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some_and(|terminal| {
                terminal.read(cx).status(cx).lifecycle() == &TerminalLifecycle::Running
            })
    })
    .await;
    // The second beside the first.
    cx.update_window(handle.into(), |_, window, cx| {
        let panel = PanelId::from(
            workspace
                .read(cx)
                .local_terminal(LocalTerminalId(2))
                .expect("the second terminal")
                .entity_id(),
        );
        let area = workspace.read(cx).dock_area().clone();
        area.update(cx, |area, cx| {
            let node = area
                .layout(DockPlacement::Center)
                .and_then(|tree| tree.find_panel_node(panel))
                .expect("in the center");
            area.move_panel(
                panel,
                InsertTarget::Split {
                    node,
                    placement: Placement::Right,
                    size: None,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    in_frame(cx, handle, |window, _| {
        assert!(window.find(("local-terminal", 1_u64)).visible());
        assert!(window.find(("local-terminal", 2_u64)).visible());
    });
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).active_tab(),
            Some(shellrs::app::CenterTab::LocalTerminal(LocalTerminalId(1)))
        );
    });
    // In sight, though not the tab in front: the bell says nothing.
    print_into(cx, &workspace, 2, "y/N\x07");
    cx.background_executor
        .advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(in_window(cx, handle), 0);
}

/// Have the settings hold `rules`, as the 关键字高亮 page writes them, with
/// highlighting on.
fn set_highlight_rules(
    cx: &mut TestAppContext,
    workspace: &Entity<Workspace>,
    rules: Vec<shellrs::terminal::HighlightRule>,
) {
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    settings.update(cx, |settings, cx| {
        settings.update(
            |settings| {
                settings.terminal_highlight.enabled = true;
                settings.terminal_highlight.rules = rules;
            },
            cx,
        )
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn a_matching_line_notifies_from_a_terminal_out_of_sight(cx: &mut TestAppContext) {
    use shellrs::terminal::HighlightRule;

    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) = open_running_local_terminal(cx, factory).await;
    // WARN only colors; ERROR tells.
    set_highlight_rules(
        cx,
        &workspace,
        vec![
            HighlightRule {
                pattern: "WARN".into(),
                ..HighlightRule::default()
            },
            HighlightRule {
                pattern: "ERROR".into(),
                notify: true,
                ..HighlightRule::default()
            },
        ],
    );
    in_frame(cx, handle, |window, _| window.activate_window());

    // Behind a second terminal, a finished line that matches shows in the
    // window; neither the WARN line nor the line still being written does.
    in_frame(cx, handle, |window, cx| {
        window.click("new-local-terminal", cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .local_terminal(LocalTerminalId(2))
            .is_some_and(|terminal| {
                terminal.read(cx).status(cx).lifecycle() == &TerminalLifecycle::Running
            })
    })
    .await;
    print_into(cx, &workspace, 1, "12:01 WARN low disk\n12:02 ERR");
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        local_screen(&workspace, cx).contains("12:02 ERR")
    })
    .await;
    print_into(cx, &workspace, 1, "OR boom\n");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;

    // With the window away, the system's notification names the tab and
    // the rule, and has the line.
    cx.background_executor
        .advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    print_into(cx, &workspace, 1, "12:03 ERROR again\n");
    let shown = system_notifications(cx, 1).await;
    assert_eq!(shown[0].tag.as_ref(), "terminal:local:1");
    assert_eq!(shown[0].title.as_ref(), "本地终端 1：ERROR");
    assert_eq!(shown[0].body.as_ref(), "12:03 ERROR again");

    // In sight, a matching line says nothing: had it, the next one would
    // be held back as too soon after it.
    cx.background_executor
        .advance_clock(Duration::from_secs(10));
    cx.simulate_system_notification_response(gpui_kit::SystemNotificationResponse {
        tag: shown[0].tag.clone(),
        action_id: None,
    });
    cx.run_until_parked();
    in_frame(cx, handle, |window, _| window.activate_window());
    cx.update(|cx| {
        assert_eq!(
            workspace.read(cx).active_tab(),
            Some(shellrs::app::CenterTab::LocalTerminal(LocalTerminalId(1)))
        );
    });
    // The program's notice after it comes once the line has been weighed.
    print_into(cx, &workspace, 1, "12:04 ERROR seen\n\x1b]9;done\x07");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.notifications(cx).len() == 1
    })
    .await;
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    print_into(cx, &workspace, 1, "12:05 ERROR later\n");
    let shown = system_notifications(cx, 2).await;
    assert_eq!(shown[1].body.as_ref(), "12:05 ERROR later");
}

/// A local terminal where one ssh'd on to a machine that runs `rz`: the
/// picker is asked for there too, and choosing nothing cancels it.
#[gpui_kit::test]
async fn rz_in_a_local_terminal_asks_for_files_too(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::printing(
        "rz waiting to receive.**\x18B0100000023be50\r\n\x11",
    ));
    let (handle, _) = open_workspace_with_factory(cx, factory.clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("new-local-terminal", cx);
    })
    .unwrap();
    cx.run_until_parked();
    for _ in 0..200 {
        if cx.did_prompt_for_paths() {
            break;
        }
        cx.executor().timer(Duration::from_millis(10)).await;
        cx.run_until_parked();
    }
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple);
        None
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.data().starts_with(&[0x18; 10])
    })
    .await;
}

/// The copied tab keeps its own connection and title, then restores the
/// source's reported folder once. The source receives no new command.
#[gpui_kit::test]
async fn duplicating_a_terminal_keeps_its_title_connection_and_directory(cx: &mut TestAppContext) {
    let remote = Arc::new(RecordingRemoteProvider::default());
    let factory = remote.factory.clone();
    let (handle, workspace) = open_workspace_with_credentials(
        cx,
        HostStore::seed(),
        remote.clone(),
        Arc::new(FakeConnectionTester::default()),
    );
    let source = RemoteTerminalId(INITIAL_WEB_TERMINAL);
    let copied = RemoteTerminalId(FIRST_NEW_TERMINAL);
    let directory = "/srv/it's project/中文;$(printf oops)";
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        remote_lifecycle(&workspace, source, cx) == TerminalLifecycle::Running
    })
    .await;
    let original_login = remote.logins()[0].clone();
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(RenameTerminal(source)), cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.click("tab-name", cx);
        window.press("secondary-a", cx);
        window.input("排查日志", cx);
        window.click("commit", cx);
    });
    wait_for_dialog_to_close(cx, handle).await;
    // OSC 1337 reports a path without a hostname, as some shells do.
    cx.update(|cx| {
        let panel = workspace.read(cx).remote_terminal(source).unwrap().clone();
        let terminal = panel.read(cx).terminal().clone();
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "\x1b]1337;CurrentDir={directory}\x07"
        )));
        terminal.update(cx, |terminal, cx| terminal.paste_clipboard(cx));
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        workspace
            .read(cx)
            .remote_terminal(source)
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .directory(cx)
            .is_some_and(|reported| reported.path == directory)
    })
    .await;
    // A normal new connection would take these changed settings. A copy
    // keeps the connection that the source actually opened.
    cx.update(|cx| {
        let store = workspace.read(cx).store().clone();
        let mut draft = store.read(cx).host(HostId(WEB_01)).unwrap().draft();
        draft.name = "renamed-host".into();
        draft.address = "new.example.test".into();
        draft.user = "another-user".into();
        store.update(cx, |store, cx| {
            store.update(HostId(WEB_01), draft, cx);
        });
    });
    in_frame(cx, handle, |window, cx| {
        window.click("host-search", cx);
        window.dispatch_action(Box::new(DuplicateTerminal(source)), cx);
    });
    let command = "cd -- '/srv/it'\\''s project/中文;$(printf oops)'\r";
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        remote_lifecycle(&workspace, copied, cx) == TerminalLifecycle::Running
            && window
                .try_find(("terminal-tab", copied.0))
                .is_some_and(|tab| tab.label() == Some("排查日志"))
            && factory
                .writes_by_run
                .lock()
                .unwrap()
                .iter()
                .any(|(run, bytes)| *run == 3 && bytes == command.as_bytes())
    })
    .await;
    assert_eq!(remote.logins().last(), Some(&original_login));
    let writes = factory.writes_by_run.lock().unwrap().clone();
    assert_eq!(
        writes
            .iter()
            .filter(|(_, bytes)| bytes == command.as_bytes())
            .count(),
        1
    );
    assert!(
        writes
            .iter()
            .filter(|(run, _)| *run != 3)
            .all(|(_, bytes)| !bytes.starts_with(b"cd --"))
    );
    // The restoration belongs to the copy's first connection, not every
    // later reconnect of that tab.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ReconnectTerminal(copied)), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        factory.starts() == 4
            && remote_lifecycle(&workspace, copied, cx) == TerminalLifecycle::Running
    })
    .await;
    assert_eq!(
        factory
            .writes_by_run
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, bytes)| bytes.starts_with(b"cd --"))
            .count(),
        1
    );
}

#[gpui_kit::test]
async fn duplicating_a_terminal_without_a_reported_directory_only_copies_its_name(
    cx: &mut TestAppContext,
) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) =
        open_workspace_with_remote_factory(cx, HostStore::seed(), factory.clone());
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(DuplicateTerminal(RemoteTerminalId(INITIAL_WEB_TERMINAL))),
            cx,
        );
    });
    let copied = RemoteTerminalId(FIRST_NEW_TERMINAL);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        remote_lifecycle(&workspace, copied, cx) == TerminalLifecycle::Running
            && window
                .try_find(("terminal-tab", copied.0))
                .is_some_and(|tab| tab.label() == Some("web-01"))
    })
    .await;
    assert!(!factory.written_text().contains("cd --"));
}

#[gpui_kit::test]
async fn crowded_htop_shows_hint_with_zoom_copy_and_mute(cx: &mut TestAppContext) {
    let factory = Arc::new(FakeTerminalFactory::default());
    let (handle, workspace) =
        open_workspace_with_remote_factory(cx, HostStore::seed(), factory.clone());
    let terminal_id = RemoteTerminalId(INITIAL_WEB_TERMINAL);
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, cx| {
        remote_lifecycle(&workspace, terminal_id, cx) == TerminalLifecycle::Running
    })
    .await;

    let mut crowded = String::from("\x1b[?1049h\x1b[2J\x1b[H");
    for i in 1..=32 {
        crowded.push_str(&format!(
            "{:>3} [        0.0%] {:>3} [|       0.6%] {:>3} [        0.0%] {:>3} [        0.0%]\r\n",
            i,
            i + 32,
            i + 64,
            i + 96
        ));
    }

    let paste = |cx: &mut TestAppContext, text: &str| {
        cx.update(|cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
            let terminal = workspace
                .read(cx)
                .remote_terminal(terminal_id)
                .unwrap()
                .read(cx)
                .terminal()
                .clone();
            terminal.update(cx, |terminal, cx| terminal.paste_clipboard(cx));
        });
    };

    paste(cx, &crowded);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-htop-hint").is_some()
            && window.try_find("terminal-htop-zoom-out").is_some()
            && window.try_find("terminal-htop-processes").is_some()
            && window.try_find("terminal-htop-copy-config").is_some()
    })
    .await;

    let terminal = cx.read(|cx| {
        workspace
            .read(cx)
            .remote_terminal(terminal_id)
            .unwrap()
            .read(cx)
            .terminal()
            .clone()
    });
    let size_before = cx.read(|cx| terminal.read(cx).font_size(cx));
    in_frame(cx, handle, |window, cx| {
        window.click("terminal-htop-zoom-out", cx);
    });
    cx.read(|cx| {
        assert_eq!(terminal.read(cx).font_size(cx), size_before - px(1.));
        assert_eq!(TerminalFont::current(cx).size, size_before);
    });

    in_frame(cx, handle, |window, cx| {
        window.click("terminal-htop-copy-config", cx);
    });
    let copied = cx
        .update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
        .expect("copied htop compact command");
    assert!(copied.contains("htoprc"));
    assert!(copied.contains("left_meters"));
    assert!(copied.contains("column_meters_0"));

    // Leaving alternate screen automatically hides the hint.
    paste(cx, "\x1b[?1049l");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-htop-hint").is_none()
    })
    .await;

    // Re-entering shows it again until muted.
    paste(cx, &crowded);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-htop-hint").is_some()
    })
    .await;

    in_frame(cx, handle, |window, cx| {
        window.click("terminal-htop-mute", cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, _| {
        window.try_find("terminal-htop-hint").is_none()
    })
    .await;
}
