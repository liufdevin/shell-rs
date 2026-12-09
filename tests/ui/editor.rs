//! The built-in editor and previews: opening a file from an SFTP tab,
//! saving it back in place, what is asked before changes would be lost, and
//! images and Markdown shown in a preview.

use crate::support::*;
use shellrs::app::{
    CloseActiveTab, CloseEditor, CloseExplorer, ExplorerAction, ExplorerCommand, Quit,
    TranslateEditor,
};
use shellrs::editor::EditorId;
use shellrs::explorer::{IMAGE_LIMIT, NewEntryKind, PaneOperation};
use shellrs::translation::{
    Credentials, Error, Language, Provider, Settings, SystemCredentialStore, Translation,
    Translator,
};

const REMOTE_FILE: &str = "/home/tester/文件 甲.txt";
const OTHER_REMOTE_FILE: &str = "/home/tester/文件 乙.txt";
const LOCAL_FILE: &str = "/local/tester/文件 甲.txt";
const FIRST: EditorId = EditorId(1);

#[derive(Default)]
struct DocumentTranslator {
    requests: Arc<Mutex<Vec<String>>>,
}

impl Translator for DocumentTranslator {
    fn translate(&self, text: &str, _: &Settings, _: &Credentials) -> Result<Translation, Error> {
        self.requests.lock().unwrap().push(text.to_owned());
        Ok(Translation::new(format!("译文：{text}")))
    }
}

/// An SFTP tab on a server with these files, the remote side listed.
async fn open_server(
    cx: &mut TestAppContext,
    files: &[(&str, &[u8])],
) -> (WindowHandle<Root>, Entity<Workspace>, Arc<FakeSftpProvider>) {
    let provider = Arc::new(FakeSftpProvider::with_files(files));
    let (handle, workspace) = open_workspace_with_sftp(cx, provider.clone());
    open_test_explorer(cx, handle).await;
    (handle, workspace, provider)
}

fn open_file(cx: &mut TestAppContext, handle: WindowHandle<Root>, pane: &'static str, name: &str) {
    let name = ElementId::Name(format!("name:{name}").into());
    in_frame(cx, handle, |window, cx| {
        window.within((pane, SFTP_TAB)).double_click(name, cx)
    });
}

fn edit_remote_path(cx: &mut TestAppContext, handle: WindowHandle<Root>, path: &str) {
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Edit {
                    remote: true,
                    path: Some(path.into()),
                },
            )),
            cx,
        );
    });
}

async fn wait_for_editor(cx: &mut TestAppContext, handle: WindowHandle<Root>, id: EditorId) {
    cx.wait_for(handle.into(), Duration::from_secs(2), move |window, cx| {
        window.render_frame(cx);
        window.try_find(("editor", id.0)).is_some()
    })
    .await;
}

async fn wait_for(cx: &mut TestAppContext, handle: WindowHandle<Root>, id: &'static str) {
    cx.wait_for(handle.into(), Duration::from_secs(2), move |window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .await;
}

fn text_of(workspace: &Entity<Workspace>, id: EditorId, cx: &mut TestAppContext) -> String {
    cx.update(|cx| {
        workspace
            .read(cx)
            .editor(id)
            .expect("editor open")
            .read(cx)
            .state()
            .read(cx)
            .value()
            .to_string()
    })
}

fn is_open(workspace: &Entity<Workspace>, id: EditorId, cx: &mut TestAppContext) -> bool {
    cx.update(|cx| workspace.read(cx).editor(id).is_some())
}

/// Type at the start of the editor, which holds focus once it opens.
fn type_text(cx: &mut TestAppContext, handle: WindowHandle<Root>, text: &str) {
    in_frame(cx, handle, |window, cx| window.input(text, cx));
}

/// Until the fake server has seen `count` writes, and the tab its answer:
/// the SFTP tab polls its worker every 16 ms.
async fn wait_for_writes(cx: &mut TestAppContext, provider: &FakeSftpProvider, count: usize) {
    let writes = provider.writes.clone();
    for _ in 0..200 {
        if writes.lock().unwrap().len() >= count {
            for _ in 0..5 {
                cx.executor().advance_clock(Duration::from_millis(20));
                cx.run_until_parked();
            }
            return;
        }
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    panic!("expected {count} writes");
}

#[gpui_kit::test]
async fn double_clicking_a_remote_file_opens_it_once(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"hello world\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;

    assert_eq!(text_of(&workspace, FIRST, cx), "hello world\n");
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find(("editor-tab", FIRST.0)).label(),
            Some("文件 甲.txt")
        );
        assert_eq!(
            window.find(("editor-path", FIRST.0)).label(),
            Some("db-01:/home/tester/文件 甲.txt")
        );
        assert_eq!(
            window.find("status-editor-cursor").label(),
            Some("行 1，列 1")
        );
        assert_eq!(
            window.find("status-editor-format").label(),
            Some("UTF-8 · LF")
        );
        assert_eq!(
            window.find("status-connection").label(),
            Some("已连接 db-01")
        );
        // Nothing changed yet: no mark, nothing to save.
        assert!(
            window
                .within(("editor-tab", FIRST.0))
                .try_find("modified")
                .is_none()
        );
        assert!(window.try_find(("editor-state", FIRST.0)).is_none());
    });

    // Opening it again shows the same tab: no second read, no second tab.
    in_frame(cx, handle, |window, cx| {
        window.click(("explorer-tab", SFTP_TAB), cx)
    });
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find(("editor", FIRST.0)).is_some());
    });
    in_frame(cx, handle, |window, cx| {
        window.click(("explorer-tab", SFTP_TAB), cx)
    });
    in_frame(cx, handle, |window, cx| {
        window
            .within(("remote-pane", SFTP_TAB))
            .click("name:文件 甲.txt", cx);
        window.press("f4", cx);
    });
    cx.run_until_parked();
    assert_eq!(provider.reads.lock().unwrap().len(), 1);
    assert!(!is_open(&workspace, EditorId(2), cx));

    // A directory still opens as a directory.
    in_frame(cx, handle, |window, cx| {
        window.click(("explorer-tab", SFTP_TAB), cx)
    });
    open_file(cx, handle, "remote-pane", "目录");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window.find("remote-path").value() == Some("/home/tester/目录")
    })
    .await;
}

#[gpui_kit::test]
async fn an_open_editor_translates_the_whole_document_and_keeps_code_untouched(
    cx: &mut TestAppContext,
) {
    let source = "# Title\n\nBody text.\n\n```sh\necho hello\n```\n";
    let (handle, workspace, _) = open_server(cx, &[(REMOTE_FILE, source.as_bytes())]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find(("editor-translate", FIRST.0)).is_none());
    });
    let translator = Arc::new(DocumentTranslator::default());
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(
                    |settings| {
                        settings.translation.enabled = true;
                        settings.translation.provider = Provider::GoogleWeb;
                        settings.translation.target = Language::Chinese;
                    },
                    cx,
                );
            });
        workspace
            .read(cx)
            .translation()
            .clone()
            .update(cx, |view, _| {
                view.set_services(translator.clone(), Arc::new(SystemCredentialStore))
            });
    });
    in_frame(cx, handle, |window, cx| {
        window.render_frame(cx);
        assert!(window.find(("editor-translate", FIRST.0)).visible());
        window.dispatch_action(Box::new(TranslateEditor(FIRST)), cx);
    });
    wait_for(cx, handle, "document-translation").await;
    cx.wait_for(handle.into(), Duration::from_secs(3), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("document-translation-status")
            .is_some_and(|status| status.label() == Some("翻译完成，共 2 个段落。"))
    })
    .await;
    let translated = in_frame(cx, handle, |window, _| {
        window
            .find("document-translation-result")
            .label()
            .unwrap_or_default()
            .to_owned()
    });
    assert_eq!(
        translated,
        "译文：# Title\n\nBody text.\n\n```sh\necho hello\n```\n"
    );
    assert!(translated.contains("译文：# Title"));
    assert!(translated.contains("```sh\necho hello\n```"));
    assert!(!translated.contains("译文：```"));
    assert_eq!(text_of(&workspace, FIRST, cx), source);
    assert_eq!(translator.requests.lock().unwrap().len(), 1);
    in_frame(cx, handle, |window, cx| {
        window.click("document-translation-copy", cx);
    });
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text())),
        Some(translated)
    );
    in_frame(cx, handle, |window, cx| {
        window.click("document-translation-close", cx);
    });
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("document-translation").is_none());
    });
}

#[gpui_kit::test]
async fn editor_follows_terminal_font_and_theme_and_highlights_java(cx: &mut TestAppContext) {
    use gpui_kit::component::ActiveTheme as _;
    use shellrs::terminal::TerminalTheme;

    let java_path = "/home/tester/Main.java";
    let java_source = b"public class Main {\n    public static void main(String[] args) {\n        System.out.println(\"hello\");\n    }\n}\n";
    let (handle, workspace, _) = open_server(cx, &[(java_path, java_source)]).await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Edit {
                    remote: true,
                    path: Some(java_path.into()),
                },
            )),
            cx,
        );
    });
    wait_for_editor(cx, handle, FIRST).await;
    let language = cx.update(|cx| {
        workspace
            .read(cx)
            .editor(FIRST)
            .expect("editor open")
            .read(cx)
            .state()
            .read(cx)
            .language_name()
    });
    assert_eq!(language.as_ref(), "java");

    let line_height = |cx: &mut TestAppContext| {
        in_frame(cx, handle, |window, cx| {
            window.render_frame(cx);
            workspace
                .read(cx)
                .editor(FIRST)
                .expect("editor open")
                .read(cx)
                .state()
                .read(cx)
                .prepaint_caret_geometry()
                .expect("editor prepainted")
                .line_height()
        })
    };
    let initial_height = line_height(cx);

    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(
                    |settings| {
                        settings.terminal_font.size = 20.;
                        settings.terminal_theme.app_follows = false;
                        settings.terminal_theme.light = "solarized-light".into();
                        settings.terminal_theme.dark = "dracula".into();
                    },
                    cx,
                );
            });
    });
    cx.run_until_parked();

    let larger_height = line_height(cx);
    assert!(
        larger_height > initial_height,
        "editor line height should grow with terminal font size: {initial_height:?} -> {larger_height:?}"
    );

    let (editor_bg, expected_bg) = cx.update(|cx| {
        let mode = cx.theme().mode;
        let expected_key = match mode {
            gpui_kit::component::ThemeMode::Light => "solarized-light",
            gpui_kit::component::ThemeMode::Dark => "dracula",
        };
        let expected = TerminalTheme::find(expected_key)
            .expect("built-in terminal theme")
            .background()
            .to_rgb();
        let actual = cx
            .theme()
            .highlight_theme
            .style
            .editor_background
            .expect("editor background set from terminal theme")
            .to_rgb();
        (actual, expected)
    });
    let close = |a: f32, b: f32| (a - b).abs() <= 1.5 / 255.;
    assert!(
        close(editor_bg.r, expected_bg.r)
            && close(editor_bg.g, expected_bg.g)
            && close(editor_bg.b, expected_bg.b),
        "editor background {editor_bg:?} should match terminal theme {expected_bg:?}"
    );
}

#[gpui_kit::test]
async fn f4_and_enter_open_a_file_too(cx: &mut TestAppContext) {
    let (handle, workspace, _) = open_server(
        cx,
        &[(REMOTE_FILE, b"one\n"), (OTHER_REMOTE_FILE, b"two\n")],
    )
    .await;
    press_on_row(cx, handle, "remote-pane", "文件 甲.txt", "f4");
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(text_of(&workspace, FIRST, cx), "one\n");

    // Back to the list, and Enter on the other file.
    in_frame(cx, handle, |window, cx| {
        window.click(("explorer-tab", SFTP_TAB), cx)
    });
    press_on_row(cx, handle, "remote-pane", "文件 乙.txt", "enter");
    wait_for_editor(cx, handle, EditorId(2)).await;
    assert_eq!(text_of(&workspace, EditorId(2), cx), "two\n");
}

#[gpui_kit::test]
async fn saving_writes_the_file_back_and_clears_the_mark(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"hello world\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;

    type_text(cx, handle, "# ");
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("editor-tab", FIRST.0))
                .try_find("modified")
                .is_some()
        );
        assert_eq!(
            window.find(("editor-state", FIRST.0)).label(),
            Some("已修改")
        );
        assert_eq!(
            window.find("status-editor-cursor").label(),
            Some("行 1，列 3")
        );
    });

    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for_writes(cx, &provider, 1).await;
    cx.run_until_parked();

    let (path, bytes, expected) = provider.writes.lock().unwrap()[0].clone();
    assert_eq!(path, REMOTE_FILE);
    assert_eq!(bytes, b"# hello world\n");
    // Only over the file as it was read.
    assert_eq!(expected, Some(fake_stamp(b"hello world\n", 100)));
    assert_eq!(provider.file(REMOTE_FILE), b"# hello world\n");
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("editor-tab", FIRST.0))
                .try_find("modified")
                .is_none()
        );
        assert!(window.try_find(("editor-state", FIRST.0)).is_none());
    });

    // Undoing back to the saved text is no change either; the next save
    // expects the file as saved.
    type_text(cx, handle, "x");
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for_writes(cx, &provider, 2).await;
    let expected = provider.writes.lock().unwrap()[1].2;
    assert_eq!(expected, Some(fake_stamp(b"# hello world\n", 101)));
    assert_eq!(text_of(&workspace, FIRST, cx), "# xhello world\n");
}

#[gpui_kit::test]
async fn vscode_line_shortcuts_edit_the_file_body_and_undo(cx: &mut TestAppContext) {
    let path = "/home/tester/deploy.sh";
    let (handle, workspace, _) = open_server(cx, &[(path, b"echo one\necho two\n")]).await;
    edit_remote_path(cx, handle, path);
    wait_for_editor(cx, handle, FIRST).await;

    in_frame(cx, handle, |window, cx| {
        window.press("secondary-a", cx);
        window.press("secondary-/", cx);
    });
    assert_eq!(text_of(&workspace, FIRST, cx), "# echo one\n# echo two\n");

    in_frame(cx, handle, |window, cx| window.press("secondary-z", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two\n");

    in_frame(cx, handle, |window, cx| window.press("secondary-/", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-/", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-k", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-c", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "# echo one\n# echo two\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-k", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-u", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-f", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-/", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two\n");
}

#[gpui_kit::test]
async fn vscode_move_copy_delete_and_insert_shortcuts_work_in_the_focused_file(
    cx: &mut TestAppContext,
) {
    let path = "/home/tester/deploy.sh";
    let (handle, workspace, _) = open_server(cx, &[(path, b"echo one\necho two")]).await;
    edit_remote_path(cx, handle, path);
    wait_for_editor(cx, handle, FIRST).await;
    in_frame(cx, handle, |window, cx| window.press("shift-alt-down", cx));
    assert_eq!(
        text_of(&workspace, FIRST, cx),
        "echo one\necho one\necho two"
    );
    in_frame(cx, handle, |window, cx| window.press("alt-down", cx));
    assert_eq!(
        text_of(&workspace, FIRST, cx),
        "echo one\necho two\necho one"
    );
    in_frame(cx, handle, |window, cx| {
        window.press("secondary-shift-k", cx)
    });
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two");
    in_frame(cx, handle, |window, cx| window.press("secondary-enter", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-z", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\necho two");
}

#[gpui_kit::test]
async fn vscode_next_occurrence_edits_all_selected_words(cx: &mut TestAppContext) {
    let path = "/home/tester/deploy.sh";
    let (handle, workspace, _) = open_server(cx, &[(path, b"hello hello hello\n")]).await;
    edit_remote_path(cx, handle, path);
    wait_for_editor(cx, handle, FIRST).await;
    in_frame(cx, handle, |window, cx| window.press("secondary-d", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-d", cx));
    in_frame(cx, handle, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("world".into()));
        window.press("secondary-v", cx);
    });
    assert_eq!(text_of(&workspace, FIRST, cx), "world world hello\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-z", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "hello hello hello\n");
    in_frame(cx, handle, |_, cx| {
        let editor = workspace.read(cx).editor(FIRST).unwrap().clone();
        let state = editor.read(cx).state().clone();
        state.update(cx, |state, cx| state.set_selected_range(12..12, cx));
    });
    in_frame(cx, handle, |window, cx| window.press("secondary-d", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-d", cx));
    in_frame(cx, handle, |window, cx| window.press("secondary-v", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "world hello world\n");
}

#[gpui_kit::test]
async fn vscode_comment_shortcut_respects_custom_keys_and_disabling(cx: &mut TestAppContext) {
    let path = "/home/tester/deploy.sh";
    let (handle, workspace, _) = open_server(cx, &[(path, b"echo one\n")]).await;
    edit_remote_path(cx, handle, path);
    wait_for_editor(cx, handle, FIRST).await;
    let shortcut = shellrs::app::Shortcut::find("editor-toggle-comment").unwrap();
    let custom = if cfg!(target_os = "macos") {
        "cmd-alt-/"
    } else {
        "ctrl-alt-/"
    };
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |settings, cx| {
            settings.update(
                |settings| settings.shortcuts.set(shortcut, custom.into()),
                cx,
            );
        });
    });
    in_frame(cx, handle, |window, cx| window.press("secondary-/", cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "echo one\n");
    in_frame(cx, handle, |window, cx| window.press(custom, cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "# echo one\n");
    cx.update(|cx| {
        let settings = workspace.read(cx).settings().clone();
        settings.update(cx, |settings, cx| {
            settings.update(|settings| settings.shortcuts.disable(shortcut), cx);
        });
    });
    in_frame(cx, handle, |window, cx| window.press(custom, cx));
    assert_eq!(text_of(&workspace, FIRST, cx), "# echo one\n");
}

#[gpui_kit::test]
async fn crlf_and_a_byte_order_mark_are_written_back_as_they_were(cx: &mut TestAppContext) {
    let (handle, workspace, provider) =
        open_server(cx, &[(REMOTE_FILE, b"\xEF\xBB\xBFa=1\r\nb=2\r\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(text_of(&workspace, FIRST, cx), "a=1\nb=2\n");
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find("status-editor-format").label(),
            Some("UTF-8 BOM · CRLF")
        );
    });

    type_text(cx, handle, "c=3\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for_writes(cx, &provider, 1).await;
    assert_eq!(
        provider.writes.lock().unwrap()[0].1,
        b"\xEF\xBB\xBFc=3\r\na=1\r\nb=2\r\n"
    );
}

/// Text pasted from the Windows clipboard comes with CRLF; an LF script
/// keeps its LF, or a `\` at a line's end would no longer continue it
/// (issue #129).
#[gpui_kit::test]
async fn crlf_pasted_into_an_lf_file_is_saved_as_lf(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"echo done\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;

    cx.update(|cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(
            "bash run.sh \\\r\n  --master local\r\n".into(),
        ))
    });
    in_frame(cx, handle, |window, cx| window.press("secondary-v", cx));
    // The editor holds what was pasted as it came.
    assert_eq!(
        text_of(&workspace, FIRST, cx),
        "bash run.sh \\\r\n  --master local\r\necho done\n"
    );
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for_writes(cx, &provider, 1).await;
    assert_eq!(
        provider.writes.lock().unwrap()[0].1,
        b"bash run.sh \\\n  --master local\necho done\n"
    );
}

/// An old project's XML in GBK opens, says so, and is saved in GBK
/// (issue #159). What GBK cannot hold is not written.
#[gpui_kit::test]
async fn a_gbk_file_is_edited_and_saved_in_gbk(cx: &mut TestAppContext) {
    // 「<!-- 数据库配置 -->」「<name>订单系统</name>」 in GBK.
    let gbk: &[u8] = b"<!-- \xCA\xFD\xBE\xDD\xBF\xE2\xC5\xE4\xD6\xC3 -->\r\n\
                       <name>\xB6\xA9\xB5\xA5\xCF\xB5\xCD\xB3</name>\r\n";
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, gbk)]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(
        text_of(&workspace, FIRST, cx),
        "<!-- 数据库配置 -->\n<name>订单系统</name>\n"
    );
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find("status-editor-format").label(),
            Some("GBK · CRLF")
        );
    });

    type_text(cx, handle, "<!-- 改 -->\n");
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for_writes(cx, &provider, 1).await;
    let mut expected = b"<!-- \xB8\xC4 -->\r\n".to_vec();
    expected.extend_from_slice(gbk);
    assert_eq!(provider.writes.lock().unwrap()[0].1, expected);

    // GBK has no emoji: it says so, and writes nothing.
    type_text(cx, handle, "😀");
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    for _ in 0..5 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.notifications(cx).len(), 1);
    });
    assert_eq!(provider.writes.lock().unwrap().len(), 1);
}

#[gpui_kit::test]
async fn a_file_changed_on_the_server_is_overwritten_only_when_asked(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"mine\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    type_text(cx, handle, "1");
    provider.change_file(REMOTE_FILE, b"theirs\n");

    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for(cx, handle, "ok").await;
    // Not written: the file is theirs, and the editor keeps its changes.
    assert_eq!(provider.file(REMOTE_FILE), b"theirs\n");
    in_frame(cx, handle, |window, cx| window.click("cancel", cx));
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .within(("editor-tab", FIRST.0))
                .try_find("modified")
                .is_some()
        );
    });

    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for(cx, handle, "ok").await;
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    wait_for_writes(cx, &provider, 3).await;
    cx.run_until_parked();
    let writes = provider.writes.lock().unwrap().clone();
    assert_eq!(writes[2].2, None, "覆盖 writes without the check");
    assert_eq!(provider.file(REMOTE_FILE), b"1mine\n");
    assert_eq!(text_of(&workspace, FIRST, cx), "1mine\n");
}

#[gpui_kit::test]
async fn closing_an_edited_file_asks_whether_to_save_it(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"text\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    type_text(cx, handle, "1");

    // 取消 keeps the tab and the changes.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseEditor(FIRST)), cx)
    });
    wait_for(cx, handle, "editor-close-save").await;
    in_frame(cx, handle, |window, cx| {
        window.click("editor-close-cancel", cx)
    });
    assert!(is_open(&workspace, FIRST, cx));

    // ⌘W asks the same; 放弃修改 closes without writing.
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseActiveTab), cx)
    });
    wait_for(cx, handle, "editor-close-discard").await;
    in_frame(cx, handle, |window, cx| {
        window.click("editor-close-discard", cx)
    });
    assert!(!is_open(&workspace, FIRST, cx));
    assert!(provider.writes.lock().unwrap().is_empty());

    // 保存 writes, then closes. (Closing the editor showed the SFTP tab.)
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, EditorId(2)).await;
    type_text(cx, handle, "2");
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseEditor(EditorId(2))), cx)
    });
    wait_for(cx, handle, "editor-close-save").await;
    in_frame(cx, handle, |window, cx| {
        window.click("editor-close-save", cx)
    });
    wait_for_writes(cx, &provider, 1).await;
    cx.run_until_parked();
    assert_eq!(provider.file(REMOTE_FILE), b"2text\n");
    assert!(!is_open(&workspace, EditorId(2), cx));

    // Without changes nothing is asked.
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, EditorId(3)).await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseEditor(EditorId(3))), cx)
    });
    assert!(!is_open(&workspace, EditorId(3), cx));
}

#[gpui_kit::test]
async fn a_binary_file_to_edit_or_a_too_large_one_is_explained_not_opened(cx: &mut TestAppContext) {
    let large = vec![b'a'; EDIT_LIMIT as usize + 1];
    let (handle, workspace, _) = open_server(
        cx,
        &[
            (REMOTE_FILE, b"PK\x03\x04\x00\x00"),
            (OTHER_REMOTE_FILE, &large),
        ],
    )
    .await;
    // 编辑 (F4) on a binary file; a double-click hands it to the default
    // app instead (see `open_with`).
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Edit {
                    remote: true,
                    path: Some(REMOTE_FILE.into()),
                },
            )),
            cx,
        )
    });
    wait_for(cx, handle, "ok").await;
    assert!(!is_open(&workspace, FIRST, cx));

    // 下载… is the way out for a remote file.
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    wait_for(cx, handle, "download-confirm").await;
    in_frame(cx, handle, |window, cx| window.press("escape", cx));

    // Too large, a double-click keeps the refusal: it would be copied here
    // whole first.
    open_file(cx, handle, "remote-pane", "文件 乙.txt");
    wait_for(cx, handle, "ok").await;
    assert!(!is_open(&workspace, FIRST, cx));
}

#[gpui_kit::test]
async fn a_local_file_is_edited_on_this_machine(cx: &mut TestAppContext) {
    let local = FakeLocalDirectory::default();
    local
        .files
        .lock()
        .unwrap()
        .insert(LOCAL_FILE.into(), b"local\n".to_vec());
    let provider = Arc::new(FakeSftpProvider::default());
    let (handle, workspace) = open_workspace_with_services(cx, provider.clone(), local.clone());
    open_test_explorer(cx, handle).await;
    open_file(cx, handle, "local-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(text_of(&workspace, FIRST, cx), "local\n");
    let displayed_path = std::path::Path::new("/local/tester")
        .join("文件 甲.txt")
        .to_string_lossy()
        .into_owned();
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find(("editor-path", FIRST.0)).label(),
            Some(displayed_path.as_str())
        );
        assert_eq!(window.find("status-connection").label(), Some("本机文件"));
    });

    type_text(cx, handle, "edited ");
    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window.try_find(("editor-state", FIRST.0)).is_none()
    })
    .await;
    assert_eq!(
        local.files.lock().unwrap()[std::path::Path::new(LOCAL_FILE)],
        b"edited local\n"
    );
    assert!(
        local
            .calls
            .lock()
            .unwrap()
            .contains(&format!("write {displayed_path}"))
    );
    // Nothing went to the server.
    assert!(provider.writes.lock().unwrap().is_empty());
}

#[gpui_kit::test]
async fn closing_the_sftp_tab_asks_once_and_takes_its_files_along(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"text\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    type_text(cx, handle, "1");

    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(Box::new(CloseExplorer(ExplorerId(SFTP_TAB))), cx)
    });
    wait_for(cx, handle, "ok").await;
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    cx.run_until_parked();
    cx.update(|cx| assert!(workspace.read(cx).explorer(ExplorerId(SFTP_TAB)).is_none()));
    assert!(!is_open(&workspace, FIRST, cx));
    assert!(provider.writes.lock().unwrap().is_empty());
}

#[gpui_kit::test]
async fn saving_while_disconnected_offers_to_reconnect(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(cx, &[(REMOTE_FILE, b"text\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    type_text(cx, handle, "1");
    let events = provider.events.lock().unwrap()[0].clone();
    events
        .send_blocking(SftpEvent::Disconnected("连接中断".into()))
        .unwrap();
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window
            .find("status-connection")
            .label()
            .is_some_and(|text| text.starts_with("未连接"))
    })
    .await;

    in_frame(cx, handle, |window, cx| window.press("secondary-s", cx));
    wait_for(cx, handle, "ok").await;
    assert!(provider.writes.lock().unwrap().is_empty());
    assert!(cx.update(|cx| {
        workspace
            .read(cx)
            .editor(FIRST)
            .unwrap()
            .read(cx)
            .is_dirty()
    }));
}

#[gpui_kit::test]
async fn a_new_file_opens_in_the_editor(cx: &mut TestAppContext) {
    let (handle, workspace, _) = open_server(cx, &[]).await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Operate {
                    remote: true,
                    operation: PaneOperation::Create {
                        kind: NewEntryKind::File,
                        name: "新.conf".into(),
                    },
                },
            )),
            cx,
        )
    });
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(text_of(&workspace, FIRST, cx), "");
    in_frame(cx, handle, |window, _| {
        assert_eq!(
            window.find(("editor-tab", FIRST.0)).label(),
            Some("新.conf")
        );
    });
}

#[gpui_kit::test]
async fn quitting_with_unsaved_changes_asks_first(cx: &mut TestAppContext) {
    let (handle, workspace, _) = open_server(cx, &[(REMOTE_FILE, b"text\n")]).await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    // 退出前确认 off: the open SFTP tab asks nothing, unsaved changes do.
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.window.confirm_quit = false, cx);
            });
    });

    // Nothing unsaved: nothing asked.
    cx.update(|cx| cx.dispatch_action(&Quit));
    cx.run_until_parked();
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("ok").is_none())
    });

    type_text(cx, handle, "1");
    // From the app, with no window in front, as ⌘Q may arrive after a
    // dialog left nothing focused. The tray restores the main window and
    // dispatches Quit, even when closing to the tray is enabled.
    cx.update(|cx| {
        workspace
            .read(cx)
            .settings()
            .clone()
            .update(cx, |store, cx| {
                store.update(|settings| settings.window.close_to_tray = true, cx);
            });
        cx.set_global(shellrs::app::MainWindow(handle.into()));
        cx.dispatch_action(&shellrs::app::ShowApp);
        cx.dispatch_action(&Quit);
    });
    wait_for(cx, handle, "ok").await;
    in_frame(cx, handle, |window, cx| {
        assert_eq!(window.find("ok").label(), Some("放弃修改并退出"));
        window.click("cancel", cx)
    });
    assert!(is_open(&workspace, FIRST, cx));
}

#[gpui_kit::test]
async fn closing_all_tabs_asks_once_for_every_unsaved_file(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_server(
        cx,
        &[(REMOTE_FILE, b"one\n"), (OTHER_REMOTE_FILE, b"two\n")],
    )
    .await;
    open_file(cx, handle, "remote-pane", "文件 甲.txt");
    wait_for_editor(cx, handle, FIRST).await;
    type_text(cx, handle, "1");
    in_frame(cx, handle, |window, cx| {
        window.click(("explorer-tab", SFTP_TAB), cx)
    });
    open_file(cx, handle, "remote-pane", "文件 乙.txt");
    wait_for_editor(cx, handle, EditorId(2)).await;
    type_text(cx, handle, "2");

    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(CloseTabs {
                tab: CenterTab::Editor(EditorId(2)),
                scope: CloseScope::All,
            }),
            cx,
        )
    });
    wait_for(cx, handle, "ok").await;
    // One question, not one per file.
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("editor-close-save").is_none())
    });
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    cx.run_until_parked();
    assert!(!is_open(&workspace, FIRST, cx));
    assert!(!is_open(&workspace, EditorId(2), cx));
    assert!(provider.writes.lock().unwrap().is_empty());
}

/// A 1×1 PNG.
const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\xf8\xcf\xc0\xf0\x1f\x00\x05\x00\x01\xff\x89\x99\x3d\x1d\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

/// An SFTP tab whose remote side lists `/pictures`, where these files are.
async fn open_pictures(
    cx: &mut TestAppContext,
    files: &[(&str, &[u8])],
) -> (WindowHandle<Root>, Entity<Workspace>, Arc<FakeSftpProvider>) {
    let (handle, workspace, provider) = open_server(cx, files).await;
    in_frame(cx, handle, |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Navigate {
                    remote: true,
                    path: "/pictures".into(),
                },
            )),
            cx,
        )
    });
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window.find("remote-path").value() == Some("/pictures")
    })
    .await;
    (handle, workspace, provider)
}

fn preview(cx: &mut TestAppContext, handle: WindowHandle<Root>, remote: bool, path: &str) {
    let path = path.to_string();
    in_frame(cx, handle, move |window, cx| {
        window.dispatch_action(
            Box::new(ExplorerAction::new(
                ExplorerId(SFTP_TAB),
                ExplorerCommand::Preview {
                    remote,
                    path: Some(path),
                },
            )),
            cx,
        )
    });
}

#[gpui_kit::test]
async fn double_clicking_an_image_previews_it(cx: &mut TestAppContext) {
    let (handle, workspace, provider) = open_pictures(cx, &[("/pictures/图.png", PNG)]).await;
    open_file(cx, handle, "remote-pane", "图.png");
    wait_for(cx, handle, "file-preview").await;
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("file-preview").label(), Some("图.png"));
        assert!(window.try_find("preview-image").is_some());
        assert!(
            window
                .find("preview-info")
                .label()
                .is_some_and(|info| info.ends_with("70 B"))
        );
        // A remote image can be downloaded; it cannot be edited.
        assert!(window.try_find("preview-download").is_some());
        assert!(window.try_find("preview-edit").is_none());
    });
    assert!(!is_open(&workspace, FIRST, cx));
    assert_eq!(*provider.reads.lock().unwrap(), vec!["/pictures/图.png"]);

    in_frame(cx, handle, |window, cx| window.press("escape", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("file-preview").is_none())
    });
}

#[gpui_kit::test]
async fn markdown_is_edited_on_a_double_click_and_previewed_from_the_menu(cx: &mut TestAppContext) {
    let (handle, workspace, _) = open_pictures(
        cx,
        &[("/pictures/README.md", "# 标题\n\n正文\n".as_bytes())],
    )
    .await;
    open_file(cx, handle, "remote-pane", "README.md");
    wait_for_editor(cx, handle, FIRST).await;

    preview(cx, handle, true, "/pictures/README.md");
    wait_for(cx, handle, "preview-markdown").await;
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find("preview-info")
                .label()
                .is_some_and(|info| info.starts_with("Markdown"))
        );
    });
    // 编辑 goes to the editor already open, not a second one.
    in_frame(cx, handle, |window, cx| window.click("preview-edit", cx));
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("file-preview").is_none());
        assert!(window.try_find(("editor", FIRST.0)).is_some());
    });
    assert!(!is_open(&workspace, EditorId(2), cx));

    // 下载… asks where to, as a download does.
    preview(cx, handle, true, "/pictures/README.md");
    wait_for(cx, handle, "preview-download").await;
    in_frame(cx, handle, |window, cx| {
        window.click("preview-download", cx)
    });
    wait_for(cx, handle, "download-confirm").await;
}

#[gpui_kit::test]
async fn an_image_too_large_to_preview_offers_the_download(cx: &mut TestAppContext) {
    let large = vec![0; IMAGE_LIMIT as usize + 1];
    let (handle, _, _) = open_pictures(cx, &[("/pictures/图.png", &large)]).await;
    open_file(cx, handle, "remote-pane", "图.png");
    wait_for(cx, handle, "ok").await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("file-preview").is_none())
    });
    in_frame(cx, handle, |window, cx| window.click("ok", cx));
    wait_for(cx, handle, "download-confirm").await;
}

#[gpui_kit::test]
async fn a_local_image_is_previewed_without_a_download(cx: &mut TestAppContext) {
    let local = FakeLocalDirectory::default();
    local
        .files
        .lock()
        .unwrap()
        .insert("/local/tester/图.png".into(), PNG.to_vec());
    let (handle, _) =
        open_workspace_with_services(cx, Arc::new(FakeSftpProvider::default()), local);
    open_test_explorer(cx, handle).await;
    preview(cx, handle, false, "/local/tester/图.png");
    wait_for(cx, handle, "file-preview").await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("preview-image").is_some());
        assert!(window.try_find("preview-download").is_none());
    });
}

/// A 4×2000 PNG: a long screenshot, in small, taller than any frame.
const LONG_PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x04\x00\x00\x07\xd0\x08\x06\x00\x00\x00\xe5\xf9\xfe\xc9\x00\x00\x00\x6e\x49\x44\x41\x54\x78\xda\xed\xc8\xb1\x0d\x00\x00\x08\xc0\xa0\xfe\xff\xb4\xee\x7e\x60\xc2\xc0\x42\xd5\x1c\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x08\x21\x84\x10\x42\x88\x9f\xb1\xc4\x5f\x22\x92\xa1\xbb\x97\x39\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

/// The preview's zoom, once the image is decoded and the frame measured.
async fn wait_for_zoom(cx: &mut TestAppContext, handle: WindowHandle<Root>, zoom: &'static str) {
    cx.wait_for(handle.into(), Duration::from_secs(2), move |window, cx| {
        window.render_frame(cx);
        window
            .try_find("preview-zoom")
            .is_some_and(|label| label.label() == Some(zoom))
    })
    .await;
}

fn bounds_of(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    id: &'static str,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    in_frame(cx, handle, |window, _| window.find(id).bounds())
}

fn scroll_preview(cx: &mut TestAppContext, handle: WindowHandle<Root>, by: f32, zoom: bool) {
    in_frame(cx, handle, |window, cx| {
        let position = window.find("preview-image").bounds().center();
        window.dispatch_event(
            gpui_kit::ScrollEvent {
                position,
                delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(by))),
                modifiers: if zoom {
                    gpui_kit::Modifiers::secondary_key(cx)
                } else {
                    gpui_kit::Modifiers::default()
                },
                touch_phase: gpui_kit::TouchPhase::Moved,
                source: gpui_kit::ScrollSource::Pointer,
            }
            .to_platform_input(),
            cx,
        );
    });
}

#[gpui_kit::test]
async fn a_previewed_image_fits_its_frame_in_the_middle(cx: &mut TestAppContext) {
    let (handle, _, _) = open_pictures(
        cx,
        &[("/pictures/长图.png", LONG_PNG), ("/pictures/点.png", PNG)],
    )
    .await;
    // A long image: scaled down to the frame's height, in its middle.
    open_file(cx, handle, "remote-pane", "长图.png");
    wait_for_zoom(cx, handle, "28%").await;
    let frame = bounds_of(cx, handle, "preview-image");
    let picture = bounds_of(cx, handle, "preview-picture");
    in_frame(cx, handle, |window, _| {
        assert!(
            window
                .find("preview-info")
                .label()
                .is_some_and(|info| info.starts_with("4 × 2000 像素"))
        );
    });
    assert!(
        (picture.size.height - frame.size.height).abs() < px(1.),
        "{picture:?} in {frame:?}"
    );
    assert!(
        (picture.center().x - frame.center().x).abs() < px(1.),
        "{picture:?} in {frame:?}"
    );
    in_frame(cx, handle, |window, cx| window.press("escape", cx));

    // A small one keeps its size, in the middle both ways.
    open_file(cx, handle, "remote-pane", "点.png");
    wait_for_zoom(cx, handle, "100%").await;
    let frame = bounds_of(cx, handle, "preview-image");
    let picture = bounds_of(cx, handle, "preview-picture");
    assert_eq!(picture.size, size(px(1.), px(1.)));
    assert!((picture.center().x - frame.center().x).abs() < px(1.));
    assert!((picture.center().y - frame.center().y).abs() < px(1.));
}

#[gpui_kit::test]
async fn a_previewed_image_zooms_and_scrolls(cx: &mut TestAppContext) {
    let (handle, _, _) = open_pictures(cx, &[("/pictures/长图.png", LONG_PNG)]).await;
    open_file(cx, handle, "remote-pane", "长图.png");
    wait_for_zoom(cx, handle, "28%").await;

    // 原图: its own size, larger than the frame, from its middle.
    in_frame(cx, handle, |window, cx| {
        window.click("preview-actual-size", cx)
    });
    wait_for_zoom(cx, handle, "100%").await;
    let frame = bounds_of(cx, handle, "preview-image");
    let picture = bounds_of(cx, handle, "preview-picture");
    assert_eq!(picture.size.height, px(2000.));
    assert!((picture.center().y - frame.center().y).abs() < px(1.));

    // It scrolls.
    scroll_preview(cx, handle, -300., false);
    let scrolled = bounds_of(cx, handle, "preview-picture");
    assert_eq!(scrolled.top(), picture.top() - px(300.));

    // The buttons and the keys step the zoom.
    in_frame(cx, handle, |window, cx| window.click("preview-zoom-in", cx));
    wait_for_zoom(cx, handle, "125%").await;
    in_frame(cx, handle, |window, cx| window.press("secondary--", cx));
    wait_for_zoom(cx, handle, "100%").await;
    in_frame(cx, handle, |window, cx| window.press("secondary-9", cx));
    wait_for_zoom(cx, handle, "28%").await;
    in_frame(cx, handle, |window, cx| {
        window.click("preview-zoom-out", cx)
    });
    wait_for_zoom(cx, handle, "25%").await;
    in_frame(cx, handle, |window, cx| window.press("secondary-0", cx));
    wait_for_zoom(cx, handle, "100%").await;
    in_frame(cx, handle, |window, cx| window.click("preview-fit", cx));
    wait_for_zoom(cx, handle, "28%").await;

    // A double click goes to 100% and back.
    in_frame(cx, handle, |window, cx| {
        window.double_click("preview-picture", cx)
    });
    wait_for_zoom(cx, handle, "100%").await;
    in_frame(cx, handle, |window, cx| {
        window.double_click("preview-picture", cx)
    });
    wait_for_zoom(cx, handle, "28%").await;

    // ⌘ with the wheel zooms instead of scrolling.
    scroll_preview(cx, handle, 100., true);
    in_frame(cx, handle, |window, _| {
        assert_eq!(window.find("preview-zoom").label(), Some("42%"));
    });
}

#[gpui_kit::test]
async fn an_svg_is_edited_on_a_double_click_and_previewed_from_the_menu(cx: &mut TestAppContext) {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="20"><rect width="10" height="20" fill="red"/></svg>"#;
    let (handle, workspace, _) = open_pictures(cx, &[("/pictures/logo.svg", svg.as_bytes())]).await;
    // An SVG is text: a double click edits it.
    open_file(cx, handle, "remote-pane", "logo.svg");
    wait_for_editor(cx, handle, FIRST).await;
    assert_eq!(text_of(&workspace, FIRST, cx), svg);
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("file-preview").is_none())
    });

    preview(cx, handle, true, "/pictures/logo.svg");
    wait_for(cx, handle, "file-preview").await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("preview-image").is_some());
        // The editor is open already; the preview offers no second way in.
        assert!(window.try_find("preview-edit").is_none());
    });
}

#[gpui_kit::test]
async fn an_image_that_cannot_be_decoded_says_so(cx: &mut TestAppContext) {
    let (handle, _, _) = open_pictures(cx, &[("/pictures/坏.png", b"not a png at all")]).await;
    open_file(cx, handle, "remote-pane", "坏.png");
    cx.wait_for(handle.into(), Duration::from_secs(2), |window, cx| {
        window.render_frame(cx);
        window
            .try_find("preview-note")
            .is_some_and(|note| note.label() == Some("无法显示这张图片"))
    })
    .await;
    in_frame(cx, handle, |window, _| {
        assert!(window.try_find("preview-picture").is_none())
    });
}

/// The highlighter goes by the whole path: nginx's `.conf` files are told
/// apart by the folder they are in, and other `.conf` files stay text.
#[gpui_kit::test]
async fn an_nginx_file_is_highlighted_as_nginx_by_its_folder(cx: &mut TestAppContext) {
    let (handle, workspace, _) = open_server(
        cx,
        &[
            ("/etc/nginx/conf.d/site.conf", b"server { listen 80; }\n"),
            ("/etc/redis/redis.conf", b"port 6379\n"),
        ],
    )
    .await;
    for (id, path, language) in [
        (FIRST, "/etc/nginx/conf.d/site.conf", "nginx"),
        (EditorId(2), "/etc/redis/redis.conf", "text"),
    ] {
        in_frame(cx, handle, |window, cx| {
            window.dispatch_action(
                Box::new(ExplorerAction::new(
                    ExplorerId(SFTP_TAB),
                    ExplorerCommand::Edit {
                        remote: true,
                        path: Some(path.into()),
                    },
                )),
                cx,
            );
        });
        wait_for_editor(cx, handle, id).await;
        let chosen = cx.update(|cx| {
            workspace
                .read(cx)
                .editor(id)
                .expect("editor open")
                .read(cx)
                .state()
                .read(cx)
                .language_name()
        });
        assert_eq!(chosen.as_ref(), language, "{path}");
    }
}
