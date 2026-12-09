//! What the editor decides without a window: which highlighter a file gets,
//! how it indents, and what the status line says.

use crate::host::HostId;
use crate::i18n::t;
use crate::sftp::{RemotePath, TextFormat};
use gpui_kit::component::input::TabSize;
use std::path::PathBuf;

/// Identity of an editor tab; one per file it edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EditorId(pub u64);

/// The file an editor edits. Opening it again shows that editor instead of
/// a second one: a remote file by host and path (whichever SFTP tab of the
/// host opened it), a local one by path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EditorKey {
    Remote(HostId, RemotePath),
    Local(PathBuf),
}

/// The highlighter for a file at `path` (a name alone will do): the
/// languages ShellRS is built with, `text` for anything else. Most go by
/// the name. `.conf` is no one format: only nginx's are told apart, by the
/// folder they are in (issue #142); the rest stay text.
pub fn language_for(path: &str) -> &'static str {
    let mut components = path.rsplit(['/', '\\']);
    let name = components.next().unwrap_or(path).to_ascii_lowercase();
    // The folders it is in, the nearest first.
    let folders: Vec<String> = components.map(str::to_ascii_lowercase).collect();
    match name.as_str() {
        "makefile" | "gnumakefile" => return "make",
        "cmakelists.txt" => return "cmake",
        "gemfile" | "rakefile" => return "ruby",
        ".bashrc" | ".bash_profile" | ".bash_aliases" | ".bash_logout" | ".profile" | ".zshrc"
        | ".zprofile" | ".envrc" => return "bash",
        "pipfile" | "cargo.lock" => return "toml",
        "nginx.conf" => return "nginx",
        ".gitconfig" | ".editorconfig" => return "ini",
        _ => {}
    }
    // In nginx's folders (`/etc/nginx`, `/usr/local/nginx`, `nginx-1.26`):
    // its `.conf` files, and the sites, which have no extension.
    let site = folders
        .first()
        .is_some_and(|parent| parent == "sites-available" || parent == "sites-enabled");
    if (name.ends_with(".conf") || site) && folders.iter().any(|folder| folder.starts_with("nginx"))
    {
        return "nginx";
    }
    let Some((_, extension)) = name.rsplit_once('.') else {
        return "text";
    };
    match extension {
        "sh" | "bash" | "zsh" | "ksh" | "env" => "bash",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "inl" => "cpp",
        "cmake" => "cmake",
        "cs" => "csharp",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        "json" | "jsonc" => "json",
        "py" | "pyi" | "pyw" => "python",
        "java" => "java",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "kt" | "kts" => "kotlin",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        "md" | "markdown" => "markdown",
        "sql" => "sql",
        "php" | "phtml" => "php",
        "proto" => "proto",
        "rb" => "ruby",
        "rs" => "rust",
        "scala" | "sc" => "scala",
        "swift" => "swift",
        "go" => "go",
        "graphql" | "gql" => "graphql",
        "lua" => "lua",
        "mk" | "mak" => "make",
        "diff" | "patch" => "diff",
        "zig" => "zig",
        "xml" | "xsd" | "xsl" | "xslt" | "svg" | "wsdl" => "xml",
        "properties" => "properties",
        // INI's, and systemd's units and yum's repositories, which are.
        "ini" | "cfg" | "cnf" | "repo" | "desktop" | "service" | "socket" | "timer" | "target"
        | "mount" | "automount" | "path" | "slice" | "swap" => "ini",
        _ => "text",
    }
}

/// How Tab indents. A Makefile needs real tabs, and so does a file that
/// mostly indents with them; others get spaces, as wide as is usual for
/// their language.
pub fn indentation(language: &str, text: &str) -> TabSize {
    let (mut tabs, mut spaces) = (0, 0);
    for line in text.lines().take(2000) {
        if line.starts_with('\t') {
            tabs += 1;
        } else if line.starts_with("  ") {
            spaces += 1;
        }
    }
    let hard_tabs = language == "make" || tabs > spaces;
    let tab_size = match language {
        "yaml" | "json" | "html" | "css" | "javascript" | "typescript" | "tsx" | "lua" | "ruby"
        | "proto" | "graphql" => 2,
        _ => 4,
    };
    TabSize {
        tab_size,
        hard_tabs,
    }
}

/// 「行 12，列 5」, from the editor's zero-based position.
pub fn cursor_label(line: u32, character: u32) -> String {
    t!(
        "editor.status.cursor",
        line = line + 1,
        column = character + 1
    )
    .to_string()
}

/// 「UTF-8 · LF」, 「UTF-8 BOM · CRLF」, 「GBK · CRLF」.
pub fn format_label(format: TextFormat) -> String {
    let encoding = if format.bom() {
        "UTF-8 BOM"
    } else {
        format.encoding_name()
    };
    let lines = if format.crlf() { "CRLF" } else { "LF" };
    format!("{encoding} · {lines}")
}

/// The common VS Code line commands, kept here so their text ranges are
/// testable without a window. The editor owns focus and applies the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEdit {
    ToggleComment,
    ToggleBlockComment,
    AddComment,
    RemoveComment,
    Duplicate { down: bool },
    Move { down: bool },
    Delete,
    Insert { above: bool },
    SelectLine,
    SelectNextOccurrence,
}

impl LineEdit {
    pub fn apply(
        self,
        text: &str,
        selection: std::ops::Range<usize>,
        comment: Option<CommentStyle>,
    ) -> TextChange {
        let lines = Lines::new(text);
        let (first, last) = lines.selected_rows(&selection);
        match self {
            Self::ToggleComment | Self::AddComment | Self::RemoveComment => match comment {
                Some(CommentStyle::Line(prefix)) => {
                    toggle_line_comment(text, &lines, first, last, prefix, selection, self)
                }
                Some(CommentStyle::Block(open, close)) => {
                    toggle_block_comment(text, selection, open, close)
                }
                None => TextChange::unchanged(text, selection),
            },
            Self::ToggleBlockComment => match comment {
                Some(CommentStyle::Block(open, close)) => {
                    toggle_block_comment(text, selection, open, close)
                }
                _ => TextChange::unchanged(text, selection),
            },
            Self::Duplicate { down } => {
                let start = lines.start(first);
                let end = lines.end(last);
                let copied = &text[start..end];
                let block_end = lines.end_with_break(last);
                let line_break = line_break(text);
                let (at, inserted) = if !down {
                    (start, format!("{copied}{line_break}"))
                } else if block_end > end {
                    (block_end, text[start..block_end].to_owned())
                } else {
                    (end, format!("{line_break}{copied}"))
                };
                let delta = if down { inserted.len() } else { 0 };
                TextChange::insert(at, inserted, selection.start + delta..selection.end + delta)
            }
            Self::Move { down } => move_lines(text, &lines, first, last, down, selection),
            Self::Delete => {
                let mut start = lines.start(first);
                let end = lines.end_with_break(last);
                if end == text.len() && lines.end(last) == end && first > 0 {
                    start = lines.end(first - 1);
                }
                TextChange::replace(start..end, "")
            }
            Self::Insert { above } => {
                let current = &text[lines.start(first)..lines.end(first)];
                let indentation = &current[..current.len() - current.trim_start().len()];
                let line_break = line_break(text);
                let (at, inserted, caret) = if above {
                    let at = lines.start(first);
                    (
                        at,
                        format!("{indentation}{line_break}"),
                        at + indentation.len(),
                    )
                } else {
                    let at = lines.end(last);
                    (
                        at,
                        format!("{line_break}{indentation}"),
                        at + line_break.len() + indentation.len(),
                    )
                };
                TextChange::insert(at, inserted, caret..caret)
            }
            Self::SelectLine => {
                let end = if selection.start == lines.start(first)
                    && selection.end == lines.end_with_break(last)
                    && selection.end < text.len()
                {
                    lines.end_with_break(last + 1)
                } else {
                    lines.end_with_break(last)
                };
                let mut change = TextChange::unchanged(text, selection);
                change.selection = lines.start(first)..end;
                change
            }
            Self::SelectNextOccurrence => TextChange::unchanged(text, selection),
        }
    }
}

/// How a language's comment command wraps a line or selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentStyle {
    Line(&'static str),
    Block(&'static str, &'static str),
}

/// The comment style VS Code applies for a highlighted language.
pub fn comment_style(language: &str) -> Option<CommentStyle> {
    Some(match language {
        "rust" | "c" | "cpp" | "csharp" | "java" | "javascript" | "typescript" | "tsx"
        | "kotlin" | "scala" | "swift" | "go" | "proto" | "php" | "zig" | "json" => {
            CommentStyle::Line("// ")
        }
        "bash" | "yaml" | "toml" | "python" | "ruby" | "make" | "properties" | "nginx" | "ini"
        | "cmake" | "graphql" => CommentStyle::Line("# "),
        "sql" | "lua" => CommentStyle::Line("-- "),
        "css" => CommentStyle::Block("/* ", " */"),
        "html" | "xml" | "markdown" => CommentStyle::Block("<!-- ", " -->"),
        _ => return None,
    })
}

pub fn block_comment_style(language: &str) -> Option<CommentStyle> {
    match language {
        "html" | "xml" | "markdown" => Some(CommentStyle::Block("<!-- ", " -->")),
        "css" | "rust" | "c" | "cpp" | "csharp" | "java" | "javascript" | "typescript" | "tsx"
        | "kotlin" | "scala" | "swift" | "go" | "proto" | "php" | "sql" | "json" => {
            Some(CommentStyle::Block("/* ", " */"))
        }
        "lua" => Some(CommentStyle::Block("--[[ ", " ]]")),
        _ => None,
    }
}

pub fn word_range(text: &str, caret: usize) -> std::ops::Range<usize> {
    let caret = caret.min(text.len());
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let start = text[..caret]
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_word(*character))
        .last()
        .map_or(caret, |(offset, _)| offset);
    let end = text[caret..]
        .char_indices()
        .take_while(|(_, character)| is_word(*character))
        .last()
        .map_or(caret, |(offset, character)| {
            caret + offset + character.len_utf8()
        });
    start..end
}

/// What a line command does to a document, and where its selection lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextChange {
    pub range: std::ops::Range<usize>,
    pub replacement: String,
    pub selection: std::ops::Range<usize>,
}

impl TextChange {
    fn insert(at: usize, text: String, selection: std::ops::Range<usize>) -> Self {
        Self {
            range: at..at,
            selection,
            replacement: text,
        }
    }

    fn unchanged(text: &str, selection: std::ops::Range<usize>) -> Self {
        Self {
            range: selection.clone(),
            replacement: text[selection.clone()].to_owned(),
            selection,
        }
    }

    fn replace(range: std::ops::Range<usize>, text: &str) -> Self {
        Self {
            selection: range.start..range.start + text.len(),
            range,
            replacement: text.to_owned(),
        }
    }
}

struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(offset, _)| offset + 1));
        Self { text, starts }
    }

    fn row(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }

    fn selected_rows(&self, selection: &std::ops::Range<usize>) -> (usize, usize) {
        let start = self.row(selection.start.min(self.text.len()));
        let mut end = self.row(selection.end.min(self.text.len()));
        if selection.end > selection.start && self.start(end) == selection.end && end > start {
            end -= 1;
        }
        (start, end)
    }

    fn start(&self, row: usize) -> usize {
        self.starts[row.min(self.starts.len() - 1)]
    }

    fn end(&self, row: usize) -> usize {
        let end = self.text[self.start(row)..]
            .find('\n')
            .map_or(self.text.len(), |offset| self.start(row) + offset);
        if end > self.start(row) && self.text.as_bytes()[end - 1] == b'\r' {
            end - 1
        } else {
            end
        }
    }

    fn end_with_break(&self, row: usize) -> usize {
        self.starts.get(row + 1).copied().unwrap_or(self.text.len())
    }
}

fn toggle_line_comment(
    text: &str,
    lines: &Lines<'_>,
    first: usize,
    last: usize,
    prefix: &str,
    selection: std::ops::Range<usize>,
    command: LineEdit,
) -> TextChange {
    let start = lines.start(first);
    let end = lines.end(last);
    let rows: Vec<std::ops::Range<usize>> = (first..=last)
        .map(|row| lines.start(row)..lines.end(row))
        .filter(|range| first == last || !text[range.clone()].trim().is_empty())
        .collect();
    let marker = prefix.trim_end();
    let all_commented = !rows.is_empty()
        && rows
            .iter()
            .all(|range| text[range.clone()].trim_start().starts_with(marker));
    let remove =
        command == LineEdit::RemoveComment || (command == LineEdit::ToggleComment && all_commented);
    let mut edits = Vec::new();
    let mut replacement = String::new();
    let mut cursor = start;
    for row in rows {
        let indentation = text[row.clone()].len() - text[row.clone()].trim_start().len();
        let change_at = row.start + indentation;
        replacement.push_str(&text[cursor..change_at]);
        if remove && text[change_at..].starts_with(marker) {
            let removed = if text[change_at..].starts_with(prefix) {
                prefix.len()
            } else {
                marker.len()
            };
            edits.push((change_at..change_at + removed, 0));
            replacement.push_str(&text[change_at + removed..row.end]);
        } else if remove
            || (command == LineEdit::AddComment && text[change_at..].starts_with(marker))
        {
            replacement.push_str(&text[change_at..row.end]);
        } else {
            edits.push((change_at..change_at, prefix.len()));
            replacement.push_str(prefix);
            replacement.push_str(&text[change_at..row.end]);
        }
        cursor = row.end;
    }
    replacement.push_str(&text[cursor..end]);
    let mut change = TextChange::replace(start..end, &replacement);
    change.selection =
        adjusted_offset(selection.start, &edits)..adjusted_offset(selection.end, &edits);
    change
}

fn toggle_block_comment(
    text: &str,
    selection: std::ops::Range<usize>,
    open: &str,
    close: &str,
) -> TextChange {
    let lines = Lines::new(text);
    let (first, last) = lines.selected_rows(&selection);
    let range = if selection.is_empty() {
        lines.start(first)..lines.end(last)
    } else {
        selection.clone()
    };
    let (start, end) = (range.start, range.end);
    let selected = &text[start..end];
    let trimmed = selected.trim();
    if trimmed.starts_with(open.trim_end()) && trimmed.ends_with(close.trim_start()) {
        let opening = selected.find(open.trim_end()).unwrap_or(0);
        let closing = selected.rfind(close.trim_start()).unwrap_or(selected.len());
        let mut opening_end = opening + open.trim_end().len();
        let mut closing_start = closing;
        if opening_end > closing_start {
            return TextChange::unchanged(text, selection);
        }
        if selected[opening_end..closing_start].starts_with(' ') {
            opening_end += 1;
        }
        if selected[opening_end..closing_start].ends_with(' ') {
            closing_start -= 1;
        }
        let mut replacement = selected[..opening].to_owned();
        replacement.push_str(&selected[opening_end..closing_start]);
        replacement.push_str(&selected[closing + close.trim_start().len()..]);
        let mut change = TextChange::replace(start..end, &replacement);
        let edits = [
            (start + opening..start + opening_end, 0),
            (
                start + closing_start..start + closing + close.trim_start().len(),
                0,
            ),
        ];
        change.selection =
            adjusted_offset(selection.start, &edits)..adjusted_offset(selection.end, &edits);
        change
    } else {
        let mut change = TextChange::replace(start..end, &format!("{open}{selected}{close}"));
        change.selection = if selection.is_empty() {
            selection.start + open.len()..selection.end + open.len()
        } else {
            start..start + change.replacement.len()
        };
        change
    }
}

fn move_lines(
    text: &str,
    lines: &Lines<'_>,
    first: usize,
    last: usize,
    down: bool,
    selection: std::ops::Range<usize>,
) -> TextChange {
    let start = lines.start(first);
    let end = lines.end_with_break(last);
    let selected = &text[start..end];
    let line_break = line_break(text);
    let (range, replacement, selection_start) = if down {
        if last + 1 >= lines.starts.len() {
            return TextChange::unchanged(text, selection);
        }
        let next_end = lines.end_with_break(last + 1);
        let next = &text[end..next_end];
        if next.ends_with('\n') {
            (
                start..next_end,
                format!("{next}{selected}"),
                start + next.len(),
            )
        } else {
            let selected = strip_line_break(selected);
            (
                start..next_end,
                format!("{next}{line_break}{selected}"),
                start + next.len() + line_break.len(),
            )
        }
    } else {
        if first == 0 {
            return TextChange::unchanged(text, selection);
        }
        let previous_start = lines.start(first - 1);
        let previous = &text[previous_start..start];
        if selected.ends_with('\n') {
            (
                previous_start..end,
                format!("{selected}{previous}"),
                previous_start,
            )
        } else {
            let previous = strip_line_break(previous);
            (
                previous_start..end,
                format!("{selected}{line_break}{previous}"),
                previous_start,
            )
        }
    };
    TextChange {
        selection: (selection_start + selection.start - start).min(text.len())
            ..(selection_start + selection.end - start).min(text.len()),
        range,
        replacement,
    }
}

fn adjusted_offset(offset: usize, edits: &[(std::ops::Range<usize>, usize)]) -> usize {
    let mut adjusted = offset;
    for (range, inserted) in edits {
        if offset >= range.end {
            adjusted = adjusted + inserted - range.len();
        } else if offset > range.start {
            adjusted -= offset - range.start;
        }
    }
    adjusted
}

fn line_break(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn strip_line_break(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::super::languages::register_languages;
    use super::*;
    use gpui_kit::component::highlighter::LanguageRegistry;

    #[test]
    fn a_file_gets_the_highlighter_its_name_says() {
        for (name, language) in [
            ("docker-compose.yml", "yaml"),
            ("deploy.SH", "bash"),
            (".bashrc", "bash"),
            ("Makefile", "make"),
            ("CMakeLists.txt", "cmake"),
            ("rules.mk", "make"),
            ("package.json", "json"),
            ("app.py", "python"),
            ("Main.java", "java"),
            ("driver.c", "c"),
            ("driver.h", "c"),
            ("engine.cpp", "cpp"),
            ("engine.hpp", "cpp"),
            ("lib.rs", "rust"),
            ("app.ts", "typescript"),
            ("App.tsx", "tsx"),
            ("Main.kt", "kotlin"),
            ("service.proto", "proto"),
            ("Program.cs", "csharp"),
            ("Gemfile", "ruby"),
            ("main.swift", "swift"),
            ("main.zig", "zig"),
            ("README.md", "markdown"),
            ("init.sql", "sql"),
            ("fix.patch", "diff"),
            ("hosts", "text"),
            ("archive.tar.gz", "text"),
            ("pom.xml", "xml"),
            ("logo.SVG", "xml"),
            ("application.properties", "properties"),
            ("php.ini", "ini"),
            ("setup.cfg", "ini"),
            ("my.cnf", "ini"),
            ("nginx.service", "ini"),
            ("epel.repo", "ini"),
            (".gitconfig", "ini"),
            ("nginx.conf", "nginx"),
            // Other `.conf` files are no one format.
            ("redis.conf", "text"),
        ] {
            assert_eq!(language_for(name), language, "{name}");
        }
    }

    #[test]
    fn nginx_s_files_are_told_by_their_folder() {
        for (path, language) in [
            ("/etc/nginx/nginx.conf", "nginx"),
            ("/etc/nginx/conf.d/default.conf", "nginx"),
            ("/usr/local/nginx/conf/proxy.conf", "nginx"),
            ("/opt/nginx-1.26.2/conf/upstream.conf", "nginx"),
            ("/etc/nginx/sites-available/example.com", "nginx"),
            ("/etc/nginx/sites-enabled/default", "nginx"),
            (r"C:\nginx\conf\gzip.conf", "nginx"),
            // Not nginx's.
            ("/etc/supervisor/conf.d/app.conf", "text"),
            ("/etc/sysctl.d/99-tuning.conf", "text"),
            ("/etc/apache2/sites-available/example.com", "text"),
            ("/etc/nginx/mime.types", "text"),
            ("/etc/systemd/system/nginx.service", "ini"),
            ("/etc/nginx/ssl/site.xml", "xml"),
        ] {
            assert_eq!(language_for(path), language, "{path}");
        }
    }

    #[test]
    fn every_language_named_is_built_in() {
        register_languages();
        let registry = LanguageRegistry::singleton();
        for name in [
            "bash",
            "c",
            "cmake",
            "cpp",
            "csharp",
            "yaml",
            "toml",
            "json",
            "python",
            "java",
            "javascript",
            "typescript",
            "tsx",
            "kotlin",
            "html",
            "css",
            "markdown",
            "sql",
            "php",
            "proto",
            "ruby",
            "rust",
            "scala",
            "swift",
            "go",
            "graphql",
            "lua",
            "make",
            "diff",
            "zig",
        ]
        .into_iter()
        .chain(super::super::languages::ADDED)
        {
            assert!(
                registry
                    .language(name)
                    .is_some_and(|config| config.has_grammar()),
                "{name} is not compiled in"
            );
        }
    }

    /// What ShellRS adds parses, and its highlights take the theme's colors:
    /// a query that names what its grammar lacks would leave the file plain.
    #[test]
    fn the_added_highlighters_color_what_they_read() {
        use gpui_kit::component::highlighter::{HighlightTheme, SyntaxHighlighter};
        use gpui_kit::component::input::Rope;

        register_languages();
        let theme = HighlightTheme::default_light();
        for (language, text, styled) in [
            (
                "java",
                "// greeting\npublic class Main {\n    public static void main(String[] args) {\n        System.out.println(\"hello\");\n    }\n}\n",
                ["// greeting", "public", "class", "String", "\"hello\""].as_slice(),
            ),
            (
                "c",
                "/* init */\n#include <stdio.h>\nint main(void) { return 0; }\n",
                ["/* init */", "int", "return", "0"].as_slice(),
            ),
            (
                "xml",
                "<?xml version=\"1.0\"?>\n<project id=\"a\"><!-- note --></project>\n",
                ["project", "id", "<!-- note -->"].as_slice(),
            ),
            (
                "properties",
                "# 数据库\nspring.datasource.url=jdbc:mysql://db/app\n",
                &["# 数据库", "spring", "jdbc:mysql://db/app"],
            ),
            (
                "ini",
                "; comment\n[mysqld]\nport = 3306\n",
                &["; comment", "mysqld", "port"],
            ),
            (
                "nginx",
                "# proxy\nserver {\n    listen 80;\n    location / { proxy_pass http://app; }\n}\n",
                &["# proxy", "listen", "location"],
            ),
        ] {
            let mut highlighter = SyntaxHighlighter::new(language);
            assert_eq!(highlighter.language().as_ref(), language);
            let rope = Rope::from(text);
            highlighter.update(None, &rope, None);
            let styles = highlighter.styles(&(0..text.len()), &*theme);
            for part in styled {
                let at = text.find(part).unwrap();
                assert!(
                    styles
                        .iter()
                        .any(|(range, style)| range.contains(&at) && style.color.is_some()),
                    "{language}: {part} is plain in {styles:?}"
                );
            }
        }
    }

    #[test]
    fn makefiles_and_tab_indented_files_indent_with_tabs() {
        assert!(indentation("make", "all:\n    echo").hard_tabs);
        assert!(indentation("text", "a {\n\tb;\n\tc;\n}").hard_tabs);
        let yaml = indentation("yaml", "a:\n  b: 1\n");
        assert!(!yaml.hard_tabs);
        assert_eq!(yaml.tab_size, 2);
        assert_eq!(indentation("python", "").tab_size, 4);
    }

    #[test]
    fn the_status_line_counts_from_one() {
        assert_eq!(cursor_label(11, 4), "行 12，列 5");
        assert_eq!(format_label(TextFormat::default()), "UTF-8 · LF");
        assert_eq!(
            format_label(TextFormat::new(true, true)),
            "UTF-8 BOM · CRLF"
        );
        // 「中文」 in GBK (issue #159).
        let gbk = crate::sftp::TextFile::decode::<()>(
            b"\xD6\xD0\xCE\xC4\r\n".to_vec(),
            crate::sftp::FileStamp::new(0, None),
        )
        .unwrap();
        assert_eq!(format_label(gbk.format()), "GBK · CRLF");
    }

    fn changed(text: &str, change: &TextChange) -> String {
        let mut output = text.to_owned();
        output.replace_range(change.range.clone(), &change.replacement);
        output
    }

    #[test]
    fn comment_shortcuts_use_each_language_s_marker_and_toggle_back() {
        let text = "  let a = 1;\nlet b = 2;\n";
        let comment = LineEdit::ToggleComment.apply(text, 0..text.len(), comment_style("rust"));
        assert_eq!(changed(text, &comment), "  // let a = 1;\n// let b = 2;\n");
        let uncommented = LineEdit::ToggleComment.apply(
            &changed(text, &comment),
            comment.selection.clone(),
            comment_style("rust"),
        );
        assert_eq!(changed(&changed(text, &comment), &uncommented), text);

        let shell = "echo one\necho two\n";
        let comment = LineEdit::ToggleComment.apply(shell, 0..shell.len(), comment_style("bash"));
        assert_eq!(changed(shell, &comment), "# echo one\n# echo two\n");
    }

    #[test]
    fn duplicate_and_move_keep_the_file_s_line_endings() {
        let text = "a\nb\n";
        let duplicate = LineEdit::Duplicate { down: true }.apply(text, 0..1, None);
        assert_eq!(changed(text, &duplicate), "a\na\nb\n");

        let final_line = LineEdit::Duplicate { down: false }.apply("a\nb", 2..3, None);
        assert_eq!(changed("a\nb", &final_line), "a\nb\nb");

        let down = LineEdit::Move { down: true }.apply(text, 0..1, None);
        assert_eq!(changed(text, &down), "b\na\n");
        let up = LineEdit::Move { down: false }.apply("a\nb", 2..3, None);
        assert_eq!(changed("a\nb", &up), "b\na");

        let crlf = "a\r\nb\r\n";
        let duplicate = LineEdit::Duplicate { down: true }.apply(crlf, 0..1, None);
        assert_eq!(changed(crlf, &duplicate), "a\r\na\r\nb\r\n");
    }

    #[test]
    fn block_comments_and_delete_line_toggle_without_leaving_padding() {
        let text = "body {}\n";
        let commented =
            LineEdit::ToggleComment.apply(text, 0..text.len() - 1, comment_style("css"));
        assert_eq!(changed(text, &commented), "/* body {} */\n");
        let plain = LineEdit::ToggleComment.apply(
            &changed(text, &commented),
            commented.selection.clone(),
            comment_style("css"),
        );
        assert_eq!(changed(&changed(text, &commented), &plain), text);

        let deleted = LineEdit::Delete.apply("a\nb\n", 0..1, None);
        assert_eq!(changed("a\nb\n", &deleted), "b\n");
    }

    #[test]
    fn a_plain_text_comment_shortcut_leaves_text_and_selection_alone() {
        let text = "one\ntwo\n";
        let unchanged = LineEdit::ToggleComment.apply(text, 4..7, None);
        assert_eq!(unchanged.replacement, "two");
        assert_eq!(unchanged.selection, 4..7);
    }
}
