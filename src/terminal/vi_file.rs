//! The file a full-screen editor shows, read back through the shell so a
//! translation can cover the whole document rather than only its screen.

use super::ReportedDirectory;

/// Read one byte past the document limit, so an oversized file is refused
/// before it is transferred whole.
const FILE_READ_LIMIT: usize = shellrs_translate::MAX_DOCUMENT_BYTES + 1;

/// The file name in a vi/vim status line, from the last few rows of the
/// screen. The status line is one of:
///
/// ```text
/// "src/main.rs" 120L, 3456C
/// "notes.md" [Modified] 12L, 300C
/// "notes.md" [New File]
/// "notes.md" 12 lines, 300 characters
/// ```
pub(crate) fn vi_file_name(screen: &str) -> Option<String> {
    screen.lines().rev().take(3).find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix('"')?;
        let (name, tail) = rest.split_once('"')?;
        if name.is_empty() || name == "[No Name]" {
            return None;
        }
        let tail = tail.trim();
        let status = tail.starts_with('[') || tail.chars().next()?.is_ascii_digit();
        if !status || name.chars().any(char::is_control) {
            return None;
        }
        Some(name.to_owned())
    })
}

/// The command that reads `name` back over a POSIX shell, relative to the
/// folder the shell last reported when the editor showed a relative path.
pub(crate) fn vi_file_command(name: &str, directory: Option<&ReportedDirectory>) -> Option<String> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return None;
    }
    let path = if name.starts_with('/') {
        name.to_owned()
    } else if let Some(directory) = directory {
        format!("{}/{}", directory.path.trim_end_matches('/'), name)
    } else {
        format!("./{name}")
    };
    Some(format!(
        "head -c {} {}",
        FILE_READ_LIMIT,
        quote_posix(&path)
    ))
}

/// One literal argument for a POSIX shell, quotes and all.
fn quote_posix(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vim_and_vi_status_lines_name_the_file() {
        assert_eq!(
            vi_file_name("one\ntwo\n\"src/main.rs\" 120L, 3456C"),
            Some("src/main.rs".into())
        );
        assert_eq!(
            vi_file_name("\"notes.md\" [Modified] 12L, 300C"),
            Some("notes.md".into())
        );
        assert_eq!(
            vi_file_name("\"notes.md\" [New File]"),
            Some("notes.md".into())
        );
        assert_eq!(
            vi_file_name("\"notes.md\" 12 lines, 300 characters"),
            Some("notes.md".into())
        );
        assert_eq!(
            vi_file_name("\"a file with spaces.txt\" 1L, 2C\n:"),
            Some("a file with spaces.txt".into())
        );
    }

    #[test]
    fn ordinary_quoted_text_is_not_a_file_name() {
        assert_eq!(vi_file_name("\"quoted sentence\""), None);
        assert_eq!(vi_file_name("[No Name]"), None);
        assert_eq!(vi_file_name("\"file\" is mentioned here"), None);
    }

    #[test]
    fn a_relative_file_is_read_below_the_reported_folder() {
        let directory = ReportedDirectory {
            host: None,
            path: "/srv/app".into(),
        };
        assert_eq!(
            vi_file_command("src/main.rs", Some(&directory)).as_deref(),
            Some("head -c 1000001 '/srv/app/src/main.rs'")
        );
        assert_eq!(
            vi_file_command("/etc/hosts", Some(&directory)).as_deref(),
            Some("head -c 1000001 '/etc/hosts'")
        );
    }

    #[test]
    fn names_are_quoted_as_one_shell_argument() {
        assert_eq!(
            vi_file_command("it's;$(x)", None).as_deref(),
            Some(r#"head -c 1000001 './it'\''s;$(x)'"#)
        );
        assert_eq!(vi_file_command("bad\nname", None), None);
    }
}
