use crate::support::*;
use shellrs::connection::Latency;
use shellrs::terminal::TerminalView;

const INITIAL: &str = "\x1b[?2026h\x1b[2J\x1b[H完整画面 Codex ready\r\n> \x1b[?2026l";

struct RedrawFactory {
    starts: Arc<Mutex<Vec<TerminalSize>>>,
    ready: Mutex<mpsc::Receiver<async_channel::Sender<TerminalTransportEvent>>>,
    sender: mpsc::Sender<async_channel::Sender<TerminalTransportEvent>>,
    resizes: Arc<Mutex<Vec<TerminalSize>>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
    initial: &'static str,
}

impl RedrawFactory {
    fn new(initial: &'static str) -> Self {
        let (sender, ready) = mpsc::channel();
        Self {
            starts: Arc::default(),
            ready: Mutex::new(ready),
            sender,
            resizes: Arc::default(),
            writes: Arc::default(),
            initial,
        }
    }
}

impl TerminalTransportFactory for RedrawFactory {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(RedrawTransport {
            starts: self.starts.clone(),
            sender: self.sender.clone(),
            resizes: self.resizes.clone(),
            writes: self.writes.clone(),
            initial: self.initial,
        })
    }
}

struct RedrawTransport {
    starts: Arc<Mutex<Vec<TerminalSize>>>,
    sender: mpsc::Sender<async_channel::Sender<TerminalTransportEvent>>,
    resizes: Arc<Mutex<Vec<TerminalSize>>>,
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
    initial: &'static str,
}

impl TerminalTransport for RedrawTransport {
    fn run(
        self: Box<Self>,
        initial_size: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: async_channel::Sender<TerminalTransportEvent>,
    ) -> anyhow::Result<()> {
        self.starts.lock().unwrap().push(initial_size);
        self.sender.send(events.clone())?;
        events.send_blocking(TerminalTransportEvent::Started)?;
        events.send_blocking(TerminalTransportEvent::Output(
            self.initial.as_bytes().to_vec(),
        ))?;
        while let Ok(command) = commands.recv() {
            match command {
                TerminalTransportCommand::Resize(size) => self.resizes.lock().unwrap().push(size),
                TerminalTransportCommand::Write(bytes) => self.writes.lock().unwrap().push(bytes),
                TerminalTransportCommand::Shutdown => break,
                _ => {}
            }
        }
        Ok(())
    }
}

async fn open_redraw(
    cx: &mut TestAppContext,
    serial: bool,
    initial: &'static str,
) -> (
    WindowHandle<Root>,
    Entity<Workspace>,
    Entity<TerminalView>,
    Arc<RedrawFactory>,
    async_channel::Sender<TerminalTransportEvent>,
) {
    let factory = Arc::new(RedrawFactory::new(initial));
    let (store, host) = if serial {
        let mut store = HostStore::empty();
        let host = store.insert_unnotified(HostDraft::serial(
            "console",
            "TEST-COM",
            shellrs::host::SerialSettings::default(),
            None,
        ));
        (store, host)
    } else {
        one_host_store(AuthKind::NoPassword)
    };
    let (handle, workspace) = open_workspace_with_terminals(
        cx,
        store,
        factory.clone(),
        Arc::new(FixedSerialTerminalTransportProvider::new(factory.clone())),
    );
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ConnectHost(host)), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .is_some_and(|panel| {
                panel
                    .read(cx)
                    .terminal()
                    .read(cx)
                    .screen_text(cx)
                    .contains("ready")
            })
    })
    .await;
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    let terminal = cx.update(|cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .clone()
    });
    let sender = factory
        .ready
        .lock()
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    (handle, workspace, terminal, factory, sender)
}

async fn output(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    terminal: &Entity<TerminalView>,
    sender: &async_channel::Sender<TerminalTransportEvent>,
    bytes: &str,
    marker: u64,
) {
    sender
        .send_blocking(TerminalTransportEvent::Output(bytes.as_bytes().to_vec()))
        .unwrap();
    let latency = Latency::Measured(Duration::from_millis(marker));
    sender
        .send_blocking(TerminalTransportEvent::Latency(latency))
        .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        terminal.read(cx).latency(cx) == Some(latency)
    })
    .await;
}

#[gpui_kit::test]
async fn serial_history_position_survives_settings_round_trip(cx: &mut TestAppContext) {
    let (handle, workspace, terminal, _factory, sender) = open_redraw(cx, true, "ready").await;
    let settings = cx.read(|cx| workspace.read(cx).settings().clone());
    let text = (0..150)
        .map(|i| format!("history line {i:03}\r\n"))
        .collect::<String>();
    output(
        cx,
        handle,
        &terminal,
        &sender,
        &format!("\x1b[2J\x1b[H{text}"),
        1,
    )
    .await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1_u64), cx);
        window.dispatch_action(Box::new(shellrs::app::ToggleWideTerminal), cx);
    });
    let scroll = |cx: &mut TestAppContext, amount: f32| {
        in_frame(cx, handle, |window, cx| {
            let position = window.find(("terminal", 1_u64)).bounds().center();
            for _ in 0..4 {
                window.dispatch_event(
                    gpui_kit::ScrollEvent {
                        position,
                        delta: gpui_kit::ScrollDelta::Lines(point(0., amount)),
                        modifiers: gpui_kit::Modifiers::default(),
                        touch_phase: gpui_kit::TouchPhase::Moved,
                        source: gpui_kit::ScrollSource::Pointer,
                    }
                    .to_platform_input(),
                    cx,
                );
            }
        })
    };
    scroll(cx, 5.);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        let screen = terminal.read(cx).screen_text(cx);
        screen.contains("history line ") && !screen.contains("history line 149")
    })
    .await;
    let before = cx.read(|cx| terminal.read(cx).screen_text(cx));
    in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
    in_frame(cx, handle, |window, cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |prefs| prefs.wide_terminal.columns = shellrs::terminal::WideColumns::Col320,
                cx,
            )
        });
        window.click(("terminal-tab", 1_u64), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        terminal.read(cx).status(cx).columns() == 320
    })
    .await;
    in_frame(cx, handle, |_, cx| {
        assert_eq!(terminal.read(cx).screen_text(cx), before);
    });
    scroll(cx, -100.);
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        terminal
            .read(cx)
            .screen_text(cx)
            .contains("history line 149")
    })
    .await;
}

#[gpui_kit::test]
async fn wide_serial_changes_wrap_width_when_returning_from_settings(cx: &mut TestAppContext) {
    use shellrs::terminal::WideColumns;

    let (handle, workspace, terminal, factory, sender) = open_redraw(cx, true, "ready").await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1_u64), cx);
        window.dispatch_action(Box::new(shellrs::app::ToggleWideTerminal), cx);
    });
    let settings = cx.read(|cx| workspace.read(cx).settings().clone());
    let mut visible = None;
    let row = format!("{:<276}TAIL", "CPU0");
    for (choice, columns) in [(WideColumns::Col240, 240), (WideColumns::Col320, 320)] {
        in_frame(cx, handle, |window, cx| window.click("open-settings", cx));
        in_frame(cx, handle, |window, cx| {
            settings.update(cx, |store, cx| {
                store.update(
                    |prefs| {
                        prefs.terminal_font.size = 19.;
                        prefs.wide_terminal.columns = choice;
                        prefs.wide_terminal.auto_fit = false;
                    },
                    cx,
                )
            });
            window.click(("terminal-tab", 1_u64), cx);
        });
        cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
            window.render_frame(cx);
            terminal.read(cx).status(cx).columns() == columns
                && factory
                    .resizes
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|size| size.columns() == columns)
        })
        .await;
        output(
            cx,
            handle,
            &terminal,
            &sender,
            &format!("\x1b[?7h\x1b[2J\x1b[H{row}"),
            columns as u64,
        )
        .await;
        in_frame(cx, handle, |window, cx| {
            let view = terminal.read(cx);
            assert_eq!(view.font_size(cx), px(19.));
            let capacity = view.status(cx).wide_visible_columns().unwrap();
            assert!((1..240).contains(&capacity));
            assert_eq!(*visible.get_or_insert(capacity), capacity);
            assert_eq!(view.screen_text(cx).contains(&row), columns == 320);
            assert!(
                window
                    .find("status-terminal-size")
                    .label()
                    .unwrap()
                    .starts_with(&format!("宽屏 {columns}×"))
            );
        });
    }
    // Resizing the window can change only the visible count.
    cx.simulate_window_resize(handle.into(), size(px(900.), px(600.)));
    in_frame(cx, handle, |window, cx| {
        let status = terminal.read(cx).status(cx);
        assert_eq!(status.columns(), 320);
        assert!(status.wide_visible_columns().unwrap() < visible.unwrap());
        window.dispatch_action(Box::new(shellrs::app::ToggleWideTerminal), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(terminal.read(cx).status(cx).wide_visible_columns(), None);
        assert!(
            !window
                .find("status-terminal-size")
                .label()
                .unwrap()
                .contains("宽屏")
        );
    });
}

#[gpui_kit::test]
async fn wide_terminal_serial_default_and_live_layout(cx: &mut TestAppContext) {
    use shellrs::terminal::{WideColumns, WideScope};

    let factory = Arc::new(RedrawFactory::new("ready"));
    let (mut store, ssh) = one_host_store(AuthKind::NoPassword);
    let serial = store.insert_unnotified(HostDraft::serial(
        "console",
        "TEST-COM",
        shellrs::host::SerialSettings::default(),
        None,
    ));
    let (handle, workspace) = open_workspace_with_terminals(
        cx,
        store,
        factory.clone(),
        Arc::new(FixedSerialTerminalTransportProvider::new(factory.clone())),
    );
    let settings = cx.update(|cx| workspace.read(cx).settings().clone());
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |s| {
                    s.terminal_font.size = 20.;
                    s.wide_terminal.enabled = true;
                    s.wide_terminal.scope = WideScope::Serial;
                    s.wide_terminal.columns = WideColumns::Custom;
                    s.wide_terminal.custom_columns = 212;
                },
                cx,
            )
        })
    });
    for host in [ssh, serial] {
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(Box::new(ConnectHost(host)), cx)
        });
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.render_frame(cx);
            let sizes = factory.resizes.lock().unwrap();
            sizes.last().is_some_and(|size| {
                if host == serial {
                    size.columns() == 212
                } else {
                    size.columns() < 212
                }
            })
        })
        .await;
    }
    assert_eq!(
        factory
            .starts
            .lock()
            .unwrap()
            .iter()
            .map(TerminalSize::columns)
            .collect::<Vec<_>>(),
        [80, 212]
    );
    let original = *factory.resizes.lock().unwrap().last().unwrap();
    cx.update(|cx| {
        settings.update(cx, |store, cx| {
            store.update(
                |s| {
                    s.wide_terminal.enabled = false;
                    s.wide_terminal.columns = WideColumns::Col200;
                    s.wide_terminal.auto_fit = true;
                },
                cx,
            )
        })
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        factory
            .resizes
            .lock()
            .unwrap()
            .last()
            .is_some_and(|size| size.columns() == 200 && size.cell_width() < original.cell_width())
    })
    .await;
    // Manual zoom starts at the fitted size and takes precedence until reset.
    let terminal = cx.read(|cx| {
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(2))
            .unwrap()
            .read(cx)
            .terminal()
            .clone()
    });
    let fitted = in_frame(cx, handle, |window, cx| {
        let fitted = terminal.read(cx).font_size(cx);
        assert!(fitted < px(20.));
        window.click(("terminal", 2_u64), cx);
        let center = window.find(("terminal", 2_u64)).bounds().center();
        control_wheel(window, center, 1., cx);
        fitted
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(terminal.read(cx).font_size(cx), fitted + px(1.));
        // Both shortcuts can arrive before the next paint. The second must
        // start from the fitted size, not the last frame's manual zoom.
        window.dispatch_action(Box::new(shellrs::app::ZoomTerminalReset), cx);
        window.dispatch_action(Box::new(shellrs::app::ZoomTerminalIn), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(terminal.read(cx).font_size(cx), fitted + px(1.));
        window.dispatch_action(Box::new(shellrs::app::ZoomTerminalReset), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert_eq!(terminal.read(cx).font_size(cx), fitted);
        assert_eq!(TerminalFont::current(cx).size, px(20.));
        window.dispatch_action(Box::new(shellrs::app::ToggleWideTerminal), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        factory
            .resizes
            .lock()
            .unwrap()
            .last()
            .is_some_and(|size| size.columns() < 200 && size.cell_width() == original.cell_width())
    })
    .await;
}

#[gpui_kit::test]
async fn wide_terminal_keeps_the_last_column_visible_without_changing_font(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

    for serial in [false, true] {
        let (handle, _workspace, terminal, factory, sender) =
            open_redraw(cx, serial, "ready").await;
        let before = cx.update(|cx| terminal.read(cx).requested_columns());
        assert!(before < 240);
        let font = cx.update(|cx| TerminalFont::current(cx));
        in_frame(cx, handle, |window, cx| {
            window.click(("terminal", 1_u64), cx);
            window.press(
                if cfg!(target_os = "macos") {
                    "cmd-alt-w"
                } else {
                    "ctrl-alt-w"
                },
                cx,
            );
        });
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.render_frame(cx);
            factory
                .resizes
                .lock()
                .unwrap()
                .last()
                .is_some_and(|size| size.columns() == 240)
        })
        .await;
        let row = format!("{:<236}TAIL", "CPU0  CPU1  CPU2  CPU3");
        output(
            cx,
            handle,
            &terminal,
            &sender,
            &format!("\x1b[?7l\x1b[2J\x1b[H{row}"),
            1,
        )
        .await;
        in_frame(cx, handle, |window, cx| {
            assert_eq!(TerminalFont::current(cx), font);
            assert!(terminal.read(cx).screen_text(cx).contains(&row));
            let position = window.find("terminal-grid").bounds().center();
            window.dispatch_event(
                ScrollEvent {
                    position,
                    delta: ScrollDelta::Lines(point(0., -200.)),
                    modifiers: Modifiers::shift(),
                    touch_phase: TouchPhase::Moved,
                    source: ScrollSource::Pointer,
                }
                .to_platform_input(),
                cx,
            );
        });
        output(
            cx,
            handle,
            &terminal,
            &sender,
            "\x1b[1;229HLEFT    LAST\r\n",
            2,
        )
        .await;
        let select_end = |window: &mut gpui_kit::Window, cx: &mut App, expected: &str| {
            let bounds = window.find("terminal-grid").bounds();
            let size = *factory.resizes.lock().unwrap().last().unwrap();
            let middle = bounds.top() + px(size.cell_height() as f32 * 0.5);
            let width = px(size.cell_width() as f32);
            window.drag(
                point(bounds.right() - width * 3.75, middle),
                point(bounds.right() - width * 0.25, middle),
                cx,
            );
            assert_eq!(
                terminal.read(cx).selection_text(cx).as_deref(),
                Some(expected)
            );
        };
        in_frame(cx, handle, |window, cx| {
            select_end(window, cx, "LAST");
            window.dispatch_action(Box::new(shellrs::app::CopyTerminal), cx);
        });
        in_frame(cx, handle, |window, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("LAST")
            );
            window.press("alt-shift-left", cx);
        });
        in_frame(cx, handle, |window, cx| {
            select_end(window, cx, "LEFT");
            window.press("alt-shift-right", cx);
        });
        let previous = *factory.resizes.lock().unwrap().last().unwrap();
        in_frame(cx, handle, |window, cx| {
            select_end(window, cx, "LAST");
            for _ in 0..4 {
                window.dispatch_action(Box::new(shellrs::app::ZoomTerminalIn), cx);
            }
        });
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.render_frame(cx);
            factory
                .resizes
                .lock()
                .unwrap()
                .last()
                .is_some_and(|size| size.cell_width() > previous.cell_width())
        })
        .await;
        in_frame(cx, handle, |window, cx| {
            select_end(window, cx, "LAST");
            window.dispatch_action(Box::new(shellrs::app::ZoomTerminalReset), cx);
            window.dispatch_action(Box::new(shellrs::app::ToggleWideTerminal), cx);
        });
        cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
            window.render_frame(cx);
            factory
                .resizes
                .lock()
                .unwrap()
                .last()
                .is_some_and(|size| size.columns() == before)
        })
        .await;
        assert!(factory.writes.lock().unwrap().is_empty());
    }
}

#[gpui_kit::test]
async fn fixed_find_bar_resizes_a_tui_without_losing_its_complete_frame(cx: &mut TestAppContext) {
    let (handle, _workspace, terminal, factory, sender) = open_redraw(cx, false, INITIAL).await;
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        !factory.resizes.lock().unwrap().is_empty()
    })
    .await;
    let size_before = *factory.resizes.lock().unwrap().last().unwrap();
    let before = cx.update(|cx| terminal.read(cx).screen_text(cx));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(FindInTerminal), cx);
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.resizes.lock().unwrap().last().is_some_and(|size| {
            size.rows() < size_before.rows() && size.columns() == size_before.columns()
        })
    })
    .await;
    in_frame(cx, handle, |window, cx| {
        let bar = window.find("terminal-find-bar").bounds();
        let grid = window.find("terminal-grid").bounds();
        assert!(bar.bottom() <= grid.top());
        assert_eq!(terminal.read(cx).screen_text(cx), before);
    });
    output(
        cx,
        handle,
        &terminal,
        &sender,
        "\x1b[?2026h\x1b[2J\x1b[H查找后完整画面\r\n> \x1b[?2026l",
        1,
    )
    .await;
    cx.update(|cx| assert!(terminal.read(cx).screen_text(cx).contains("查找后完整画面")));
    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory.resizes.lock().unwrap().last() == Some(&size_before)
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("terminal-find-bar").is_none());
        assert_eq!(window.find(("terminal", 1u64)).focused(), Some(true));
    });
    assert!(factory.writes.lock().unwrap().is_empty());
}

#[gpui_kit::test]
async fn sidebar_resize_retains_the_complete_frame_until_synchronized_redraw_finishes(
    cx: &mut TestAppContext,
) {
    let (handle, _workspace, terminal, factory, sender) = open_redraw(cx, false, INITIAL).await;
    let before = cx.update(|cx| terminal.read(cx).screen_text(cx));
    let sizes = factory.resizes.lock().unwrap().len();
    let width = in_frame(cx, handle, |window, cx| {
        let width = window
            .within(("terminal", 1u64))
            .find("terminal-grid")
            .bounds()
            .size
            .width;
        window.click("tool-snippets", cx);
        width
    });
    in_frame(cx, handle, |window, cx| {
        assert!(
            window
                .within(("terminal", 1u64))
                .find("terminal-grid")
                .bounds()
                .size
                .width
                < width
        );
        assert_eq!(terminal.read(cx).screen_text(cx), before);
    });
    output(
        cx,
        handle,
        &terminal,
        &sender,
        "\x1b[?2026h\x1b[2J\x1b[H半帧",
        1,
    )
    .await;
    cx.update(|cx| assert_eq!(terminal.read(cx).screen_text(cx), before));
    output(
        cx,
        handle,
        &terminal,
        &sender,
        "\r\n完整新画面\x1b[?2026l",
        2,
    )
    .await;
    cx.update(|cx| assert!(terminal.read(cx).screen_text(cx).contains("完整新画面")));
    in_frame(cx, handle, |window, cx| window.click("tool-snippets", cx));
    output(
        cx,
        handle,
        &terminal,
        &sender,
        "\x1b[?2026h\x1b[2J\x1b[H恢复宽屏\x1b[?2026l",
        3,
    )
    .await;
    cx.update(|cx| assert!(terminal.read(cx).screen_text(cx).contains("恢复宽屏")));
    assert!(factory.writes.lock().unwrap().is_empty());
    let resizes = factory.resizes.lock().unwrap();
    assert_eq!(resizes.len(), sizes + 2);
    assert!(resizes.windows(2).all(|pair| pair[0] != pair[1]));
}

#[gpui_kit::test]
async fn hiding_the_host_sidebar_keeps_the_terminal_grid_until_the_window_resizes(
    cx: &mut TestAppContext,
) {
    let (handle, _workspace, terminal, factory, _sender) = open_redraw(cx, false, INITIAL).await;
    let before = cx.update(|cx| terminal.read(cx).screen_text(cx));
    let columns = cx.update(|cx| terminal.read(cx).requested_columns());
    let resizes = factory.resizes.lock().unwrap().len();

    in_frame(cx, handle, |window, cx| window.click("toggle-hosts", cx));
    in_frame(cx, handle, |_, _| {});
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("host-dropdown").is_some());
    });
    cx.update(|cx| {
        assert_eq!(terminal.read(cx).requested_columns(), columns);
        assert_eq!(terminal.read(cx).screen_text(cx), before);
    });
    let after = factory.resizes.lock().unwrap().clone();
    assert_eq!(
        after.len(),
        resizes,
        "hiding the sidebar must not resize the terminal: {after:?}"
    );

    cx.simulate_window_resize(handle.into(), size(px(1400.), px(800.)));
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory
            .resizes
            .lock()
            .unwrap()
            .last()
            .is_some_and(|size| size.columns() > columns)
    })
    .await;
}

#[gpui_kit::test]
async fn hiding_the_sidebar_preserves_a_background_serial_terminal(cx: &mut TestAppContext) {
    let (handle, _, terminal, factory, _) = open_redraw(cx, true, INITIAL).await;
    let columns = cx.update(|cx| terminal.read(cx).requested_columns());
    let frame = cx.update(|cx| terminal.read(cx).screen_text(cx));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(OpenSettings), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.try_find("terminal-grid").is_none());
        window.click("toggle-hosts", cx);
    });
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(shellrs::app::CloseSettings), cx);
    });
    in_frame(cx, handle, |window, cx| {
        assert!(window.find("terminal-grid").visible());
        assert_eq!(terminal.read(cx).requested_columns(), columns);
        assert_eq!(terminal.read(cx).screen_text(cx), frame);
    });
    assert!(factory.writes.lock().unwrap().is_empty());
    // A height-only window resize also ends the hold and uses the full width.
    cx.simulate_window_resize(handle.into(), size(px(1280.), px(720.)));
    cx.wait_for(handle.into(), Duration::from_secs(2), |_, _| {
        factory
            .resizes
            .lock()
            .unwrap()
            .last()
            .is_some_and(|size| size.columns() > columns)
    })
    .await;
}

#[gpui_kit::test]
async fn sidebar_resize_has_a_bounded_fallback_when_a_tui_stops_redrawing(cx: &mut TestAppContext) {
    let (handle, _workspace, terminal, _, sender) = open_redraw(cx, false, INITIAL).await;
    in_frame(cx, handle, |window, cx| window.click("tool-snippets", cx));
    output(
        cx,
        handle,
        &terminal,
        &sender,
        "\x1b[2J\x1b[H未同步的新内容",
        1,
    )
    .await;
    cx.update(|cx| assert!(!terminal.read(cx).screen_text(cx).contains("未同步的新内容")));
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    in_frame(cx, handle, |window, cx| {
        window.render_frame(cx);
        assert!(terminal.read(cx).screen_text(cx).contains("未同步的新内容"));
    });
}

#[gpui_kit::test]
async fn sidebar_resize_does_not_hold_normal_shell_or_serial_output(cx: &mut TestAppContext) {
    for (serial, initial) in [(false, "shell ready"), (true, INITIAL)] {
        let (handle, _workspace, terminal, factory, sender) =
            open_redraw(cx, serial, initial).await;
        in_frame(cx, handle, |window, cx| window.click("tool-snippets", cx));
        output(
            cx,
            handle,
            &terminal,
            &sender,
            "\r\n立即显示串口或普通输出",
            1,
        )
        .await;
        cx.update(|cx| {
            assert!(
                terminal
                    .read(cx)
                    .screen_text(cx)
                    .contains("立即显示串口或普通输出")
            )
        });
        assert!(factory.writes.lock().unwrap().is_empty());
    }
}

#[gpui_kit::test]
async fn sidebar_resize_releases_on_input_disconnect_and_reconnect(cx: &mut TestAppContext) {
    let (handle, workspace, terminal, factory, sender) = open_redraw(cx, false, INITIAL).await;
    in_frame(cx, handle, |window, cx| window.click("tool-snippets", cx));
    output(cx, handle, &terminal, &sender, "\x1b[2J\x1b[H等待输入", 1).await;
    in_frame(cx, handle, |window, cx| {
        window.click(("terminal", 1u64), cx);
        window.input("x", cx);
    });
    cx.update(|cx| assert!(terminal.read(cx).screen_text(cx).contains("等待输入")));
    output(cx, handle, &terminal, &sender, INITIAL, 2).await;
    in_frame(cx, handle, |window, cx| window.click("tool-snippets", cx));
    sender
        .send_blocking(TerminalTransportEvent::Exited {
            code: 0,
            signal: None,
        })
        .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        !terminal.read(cx).lifecycle(cx).accepts_input()
    })
    .await;
    cx.update(|cx| assert!(terminal.read(cx).screen_text(cx).contains("进程已退出")));
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(ReconnectTerminal(RemoteTerminalId(1))), cx)
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        workspace
            .read(cx)
            .remote_terminal(RemoteTerminalId(1))
            .unwrap()
            .read(cx)
            .terminal()
            .read(cx)
            .screen_text(cx)
            .contains("ready")
            && terminal.read(cx).generation(cx) == 2
    })
    .await;
    assert!(
        factory
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|bytes| bytes == b"x")
    );
}
