use std::sync::{Arc, Mutex, mpsc};

use anyhow::Result;
use async_channel::Sender;
use unicode_width::UnicodeWidthChar as _;

use crate::host::{AuthKind, HostDraft};
use crate::i18n::t;

use super::command_history::{CommandHistory, MAX_LINE, SharedCommandHistory};
use super::{
    SharedTerminalTransportFactory, TerminalSize, TerminalTransport, TerminalTransportCommand,
    TerminalTransportEvent, TerminalTransportFactory, send_event,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshCommand {
    address: String,
    user: String,
    port: u16,
}

impl SshCommand {
    pub fn parse(line: &str) -> Result<Self, String> {
        let invalid = || t!("terminal.command.usage").to_string();
        let words = super::local_shell::split_command(line, super::local_shell::Quoting::Posix)
            .ok_or_else(invalid)?;
        if words.first().map(String::as_str) != Some("ssh") {
            return Err(invalid());
        }
        let mut words = words.into_iter().skip(1);
        let mut user = None;
        let mut port = 22;
        let mut target = None;
        while let Some(word) = words.next() {
            match word.as_str() {
                "-p" => {
                    port = words
                        .next()
                        .ok_or_else(invalid)?
                        .parse()
                        .ok()
                        .filter(|value| *value > 0)
                        .ok_or_else(invalid)?
                }
                "-l" => user = Some(words.next().ok_or_else(invalid)?),
                _ if word.starts_with("-p") && word.len() > 2 => {
                    port = word[2..]
                        .parse()
                        .ok()
                        .filter(|value| *value > 0)
                        .ok_or_else(invalid)?
                }
                _ if word.starts_with('-') || target.is_some() => return Err(invalid()),
                _ => target = Some(word),
            }
        }
        let target = target.ok_or_else(invalid)?;
        let (target_user, address) = target
            .rsplit_once('@')
            .map_or((None, target.as_str()), |(user, address)| {
                (Some(user.to_string()), address)
            });
        let address = address
            .strip_prefix('[')
            .and_then(|address| address.strip_suffix(']'))
            .unwrap_or(address);
        let command = Self {
            address: address.to_owned(),
            user: user.or(target_user).unwrap_or_else(|| "root".into()),
            port,
        };
        command.draft().validated().map_err(|_| invalid())?;
        if command
            .address
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
            || command.user.starts_with('-')
        {
            return Err(invalid());
        }
        Ok(command)
    }

    pub fn draft(&self) -> HostDraft {
        HostDraft::new(
            &self.address,
            &self.address,
            self.port,
            &self.user,
            AuthKind::Password,
            None,
        )
    }
}

pub fn command_terminal_factory() -> SharedTerminalTransportFactory {
    command_terminal_factory_with_history(CommandHistory::shared(
        crate::app::data_dir().join("command-history.json"),
    ))
}

pub(crate) fn command_terminal_factory_with_history(
    history: SharedCommandHistory,
) -> SharedTerminalTransportFactory {
    Arc::new(CommandTerminal { history })
}

const PROMPT: &[u8] = b"ShellLF> ";
const MENU_ROWS: usize = 8;

#[derive(Default)]
struct LineEditor {
    line: Vec<u8>,
    cursor: usize,
    pending: Vec<u8>,
    history: Arc<Mutex<CommandHistory>>,
    navigation: Option<HistoryNavigation>,
    menu: Option<CommandMenu>,
}

struct CommandMenu {
    draft: Vec<u8>,
    cursor: usize,
    items: Vec<String>,
    at: usize,
    searching: bool,
}

impl CommandMenu {
    fn selected(&self) -> Option<&str> {
        self.items.get(self.at).map(String::as_str)
    }
}

struct HistoryNavigation {
    commands: Vec<String>,
    at: usize,
    draft: Vec<u8>,
    cursor: usize,
}

impl LineEditor {
    fn show_completion(&mut self) -> bool {
        let prefix = String::from_utf8_lossy(&self.line);
        let items = self
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .candidates(&prefix);
        if items.is_empty() {
            return false;
        }
        self.menu = Some(CommandMenu {
            draft: std::mem::replace(&mut self.line, items[0].as_bytes().to_vec()),
            cursor: self.cursor,
            items,
            at: 0,
            searching: false,
        });
        self.cursor = self.line.len();
        true
    }

    fn accept_completion(&mut self) -> bool {
        let Some(command) = self.menu.as_ref().and_then(CommandMenu::selected) else {
            return false;
        };
        self.line = command.as_bytes().to_vec();
        self.cursor = self.line.len();
        self.menu = None;
        self.navigation = None;
        true
    }

    fn menu_move(&mut self, down: bool) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let count = menu.items.len();
        if count < 2 {
            return false;
        }
        menu.at = (menu.at + if down { 1 } else { count - 1 }) % count;
        if !menu.searching {
            self.line = menu.items[menu.at].as_bytes().to_vec();
            self.cursor = self.line.len();
        }
        true
    }

    fn start_search(&mut self) -> bool {
        if self.menu.as_ref().is_some_and(|menu| menu.searching) {
            return self.menu_move(true);
        }
        self.cancel_menu();
        self.menu = Some(CommandMenu {
            draft: self.line.clone(),
            cursor: self.cursor,
            items: Vec::new(),
            at: 0,
            searching: true,
        });
        self.edited();
        true
    }

    fn edited(&mut self) {
        self.navigation = None;
        if let Some(menu) = &mut self.menu
            && menu.searching
        {
            menu.items = self
                .history
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .search(&String::from_utf8_lossy(&self.line));
            menu.at = 0;
        } else {
            self.menu = None;
        }
    }

    fn cancel_menu(&mut self) -> bool {
        let Some(menu) = self.menu.take() else {
            return false;
        };
        self.line = menu.draft;
        self.cursor = menu.cursor;
        true
    }

    fn navigate(&mut self, older: bool) -> bool {
        if self.menu.is_some() {
            return self.menu_move(!older);
        }
        if self.navigation.is_none() {
            if !older {
                return false;
            }
            let commands = self
                .history
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .matching(&String::from_utf8_lossy(&self.line));
            let at = commands.len();
            self.navigation = Some(HistoryNavigation {
                commands,
                at,
                draft: self.line.clone(),
                cursor: self.cursor,
            });
        }
        let navigation = self.navigation.as_mut().unwrap();
        let next = if older {
            let Some(next) = navigation.at.checked_sub(1) else {
                return false;
            };
            next
        } else if navigation.at < navigation.commands.len() {
            navigation.at + 1
        } else {
            return false;
        };
        navigation.at = next;
        if next == navigation.commands.len() {
            self.line = navigation.draft.clone();
            self.cursor = navigation.cursor;
        } else {
            self.line = navigation.commands[next].as_bytes().to_vec();
            self.cursor = self.line.len();
        }
        true
    }

    fn suggestion(&self) -> Option<String> {
        let line = String::from_utf8_lossy(&self.line);
        if self.menu.is_some() || self.cursor != self.line.len() {
            return None;
        }
        self.history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .suggestion(&line)
            .map(|command| command[line.len()..].to_owned())
    }

    fn complete(&mut self) -> bool {
        if self.menu.is_some() {
            return self.accept_completion();
        }
        self.show_completion()
    }

    fn record(&mut self) {
        self.history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(&String::from_utf8_lossy(&self.line));
    }

    fn flush(&mut self) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let pending = std::mem::take(&mut self.pending);
        if self.line.len().saturating_add(pending.len()) > MAX_LINE {
            return false;
        }
        self.line
            .splice(self.cursor..self.cursor, pending.iter().copied());
        self.cursor += pending.len();
        self.edited();
        true
    }

    fn left(&mut self) -> bool {
        let cursor = previous_boundary(&self.line, self.cursor);
        if cursor == self.cursor {
            return false;
        }
        self.cursor = cursor;
        true
    }

    fn right(&mut self) -> bool {
        if self.menu.is_some() {
            return self.accept_completion();
        }
        if self.cursor == self.line.len() {
            let Some(suffix) = self.suggestion() else {
                return false;
            };
            self.line.extend_from_slice(suffix.as_bytes());
            self.cursor = self.line.len();
            self.navigation = None;
            return true;
        }
        let cursor = next_boundary(&self.line, self.cursor);
        if cursor == self.cursor {
            return false;
        }
        self.cursor = cursor;
        true
    }

    fn home(&mut self) -> bool {
        let changed = self.cursor != 0;
        self.cursor = 0;
        changed
    }

    fn end(&mut self) -> bool {
        let changed = self.cursor != self.line.len();
        self.cursor = self.line.len();
        changed
    }

    fn backspace(&mut self) -> bool {
        let start = previous_boundary(&self.line, self.cursor);
        if start == self.cursor {
            return false;
        }
        self.line.drain(start..self.cursor);
        self.cursor = start;
        self.edited();
        true
    }

    fn delete(&mut self) -> bool {
        let end = next_boundary(&self.line, self.cursor);
        if end == self.cursor {
            return false;
        }
        self.line.drain(self.cursor..end);
        self.edited();
        true
    }

    fn delete_to_end(&mut self) -> bool {
        if self.cursor == self.line.len() {
            return false;
        }
        self.line.truncate(self.cursor);
        self.edited();
        true
    }

    fn delete_word(&mut self) -> bool {
        let end = self.cursor;
        if !self.word_left() {
            return false;
        }
        self.line.drain(self.cursor..end);
        self.edited();
        true
    }

    fn word_left(&mut self) -> bool {
        let mut start = self.cursor;
        while start > 0 && self.line[start - 1].is_ascii_whitespace() {
            start -= 1;
        }
        while start > 0 && !self.line[start - 1].is_ascii_whitespace() {
            start = previous_boundary(&self.line, start);
        }
        if start == self.cursor {
            return false;
        }
        self.cursor = start;
        true
    }

    fn word_right(&mut self) -> bool {
        let mut end = self.cursor;
        while end < self.line.len() && !self.line[end].is_ascii_whitespace() {
            end = next_boundary(&self.line, end);
        }
        while end < self.line.len() && self.line[end].is_ascii_whitespace() {
            end = next_boundary(&self.line, end);
        }
        if end == self.cursor {
            return false;
        }
        self.cursor = end;
        true
    }

    fn clear(&mut self) {
        self.line.clear();
        self.cursor = 0;
        self.pending.clear();
        self.navigation = None;
        self.menu = None;
    }

    fn text(&self) -> String {
        if let Some(menu) = &self.menu {
            return menu.selected().unwrap_or_default().trim().to_owned();
        }
        String::from_utf8_lossy(&self.line).trim().to_owned()
    }

    fn redraw(&self, events: &Sender<TerminalTransportEvent>, size: TerminalSize) {
        let width = size.columns().saturating_sub(1);
        let mut output = b"\r\x1b[J".to_vec();
        let mut before = if self.menu.as_ref().is_some_and(|menu| menu.searching) {
            format!("{}> ", t!("terminal.command.history_search")).into_bytes()
        } else {
            PROMPT.to_vec()
        };
        before.extend_from_slice(&self.line[..self.cursor]);
        let after = String::from_utf8_lossy(&self.line[self.cursor..]);
        let mut cursor = display_columns(&before);
        let left_limit = if cursor > width {
            width - display_columns(after.as_bytes()).min(width / 2)
        } else {
            width
        };
        let mut start = 0;
        while cursor > left_limit {
            let end = next_boundary(&before, start);
            cursor -= display_columns(&before[start..end]);
            start = end;
        }
        output.extend_from_slice(&before[start..]);
        let remaining = width - cursor;
        output.extend_from_slice(fit_columns(&after, remaining).as_bytes());
        if let Some(hint) = self.suggestion() {
            output.extend_from_slice(b"\x1b[2m");
            output.extend_from_slice(fit_columns(&hint, remaining).as_bytes());
            output.extend_from_slice(b"\x1b[0m");
        }
        if let Some(menu) = &self.menu
            && size.rows() > 1
        {
            let available = size.rows() - 1;
            let rows = MENU_ROWS
                .min(available.saturating_sub(1).max(1))
                .min(menu.items.len());
            let start = menu
                .at
                .saturating_sub(rows / 2)
                .min(menu.items.len() - rows);
            for (ix, item) in menu.items.iter().enumerate().skip(start).take(rows) {
                output.extend_from_slice(b"\r\n");
                if ix == menu.at {
                    output.extend_from_slice(b"\x1b[1;7m");
                }
                let marker = if ix == menu.at { "> " } else { "  " };
                output.extend_from_slice(fit_columns(marker, width).as_bytes());
                output.extend_from_slice(fit_columns(item, width.saturating_sub(2)).as_bytes());
                if ix == menu.at {
                    output.extend_from_slice(b"\x1b[0m");
                }
            }
            let hint_row = rows < available;
            if hint_row {
                let hint = if rows == 0 {
                    t!("terminal.command.no_matches").to_string()
                } else {
                    format!(
                        "{}/{}  {}",
                        menu.at + 1,
                        menu.items.len(),
                        t!("terminal.command.menu_hint")
                    )
                };
                output.extend_from_slice(b"\r\n\x1b[2m");
                output.extend_from_slice(fit_columns(&hint, width).as_bytes());
                output.extend_from_slice(b"\x1b[0m");
            }
            output.extend_from_slice(format!("\x1b[{}A", rows + usize::from(hint_row)).as_bytes());
        }
        output.extend_from_slice(format!("\x1b[{}G", cursor + 1).as_bytes());
        send_event(events, TerminalTransportEvent::Output(output));
    }
}

fn previous_boundary(bytes: &[u8], index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    let mut start = index - 1;
    while start > 0 && bytes[start] & 0xc0 == 0x80 {
        start -= 1;
    }
    start
}

fn next_boundary(bytes: &[u8], index: usize) -> usize {
    if index >= bytes.len() {
        return bytes.len();
    }
    let mut end = index + 1;
    while end < bytes.len() && bytes[end] & 0xc0 == 0x80 {
        end += 1;
    }
    end
}

fn fit_columns(text: &str, mut remaining: usize) -> &str {
    for (index, character) in text.char_indices() {
        let width = character.width().unwrap_or(0);
        if width > remaining {
            return &text[..index];
        }
        remaining -= width;
    }
    text
}

fn display_columns(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|character| character.width().unwrap_or(0))
        .sum()
}

fn apply_escape(sequence: &[u8], editor: &mut LineEditor) -> bool {
    let Some(final_byte) = sequence.last().copied() else {
        return false;
    };
    if sequence.len() < 3 {
        return false;
    }
    let body = &sequence[2..sequence.len() - 1];
    match final_byte {
        b'A' => editor.navigate(true),
        b'B' => editor.navigate(false),
        b'C' if matches!(body, b"1;3" | b"1;5") => editor.word_right(),
        b'D' if matches!(body, b"1;3" | b"1;5") => editor.word_left(),
        b'C' => editor.right(),
        b'D' => editor.left(),
        b'H' => editor.home(),
        b'F' => editor.end(),
        b'~' => match body.split(|byte| *byte == b';').next() {
            Some(b"1" | b"7") => editor.home(),
            Some(b"4" | b"8") => editor.end(),
            Some(b"3") => editor.delete(),
            _ => false,
        },
        _ => false,
    }
}

#[derive(Clone, Default)]
struct CommandTerminal {
    history: Arc<Mutex<CommandHistory>>,
}

impl TerminalTransportFactory for CommandTerminal {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(self.clone())
    }
}

impl TerminalTransport for CommandTerminal {
    fn run(
        self: Box<Self>,
        mut size: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: Sender<TerminalTransportEvent>,
    ) -> Result<()> {
        send_event(&events, TerminalTransportEvent::Started);
        send_event(
            &events,
            TerminalTransportEvent::Output(
                format!("{}\r\n\r\nShellLF> ", t!("terminal.command.welcome")).into_bytes(),
            ),
        );
        let mut editor = LineEditor {
            history: self.history.clone(),
            ..LineEditor::default()
        };
        let mut escape = Vec::new();
        let mut connecting = false;
        let mut previous_cr = false;
        while let Ok(command) = commands.recv() {
            match command {
                TerminalTransportCommand::Shutdown => break,
                TerminalTransportCommand::Resize(next) => {
                    size = next;
                    if !connecting && (editor.menu.is_some() || !editor.line.is_empty()) {
                        editor.redraw(&events, size);
                    }
                }
                TerminalTransportCommand::ResumeCommandPrompt(mut output) if connecting => {
                    connecting = false;
                    previous_cr = false;
                    escape.clear();
                    editor.clear();
                    if !output.is_empty() && !output.ends_with(b"\r\n") {
                        output.extend_from_slice(b"\r\n");
                    }
                    output.extend_from_slice(b"\x1b[0m");
                    output.extend_from_slice(PROMPT);
                    send_event(&events, TerminalTransportEvent::Output(output));
                }
                TerminalTransportCommand::Write(bytes) if !connecting => {
                    let mut bytes = bytes.into_iter().peekable();
                    while let Some(byte) = bytes.next() {
                        let skip_lf = previous_cr && byte == b'\n';
                        previous_cr = byte == b'\r';
                        if skip_lf {
                            continue;
                        }
                        if !escape.is_empty() {
                            escape.push(byte);
                            if escape.len() > 2 && (0x40..=0x7e).contains(&byte) {
                                let sequence = std::mem::take(&mut escape);
                                if apply_escape(&sequence, &mut editor) {
                                    editor.redraw(&events, size);
                                }
                            }
                            continue;
                        }
                        if byte == 27 {
                            let mut dirty = editor.flush();
                            match bytes.peek() {
                                Some(b'[' | b'O') => escape.push(byte),
                                Some(8 | 127) => {
                                    bytes.next();
                                    dirty |= editor.delete_word();
                                }
                                _ => dirty |= editor.cancel_menu(),
                            }
                            if dirty {
                                editor.redraw(&events, size);
                            }
                            continue;
                        }
                        if byte >= 32 && byte != 127 {
                            editor.pending.push(byte);
                            continue;
                        }
                        let mut dirty = editor.flush();
                        match byte {
                            b'\r' | b'\n' => {
                                if editor.menu.is_some() && !editor.accept_completion() {
                                    editor.redraw(&events, size);
                                    continue;
                                }
                                dirty = false;
                                let text = editor.text();
                                if !matches!(text.as_str(), "history" | "history -c") {
                                    editor.record();
                                }
                                let mut submitted = b"\r\x1b[J".to_vec();
                                submitted.extend_from_slice(PROMPT);
                                submitted.extend_from_slice(&editor.line);
                                submitted.extend_from_slice(b"\r\n");
                                editor.clear();
                                send_event(&events, TerminalTransportEvent::Output(submitted));
                                if text == "exit" {
                                    send_event(
                                        &events,
                                        TerminalTransportEvent::Exited {
                                            code: 0,
                                            signal: None,
                                        },
                                    );
                                    return Ok(());
                                }
                                if text == "history" || text == "history -c" {
                                    let mut history = editor
                                        .history
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner());
                                    let message = if text == "history -c" {
                                        match history.clear() {
                                            Ok(()) => t!("terminal.command.history_cleared"),
                                            Err(error) => t!(
                                                "terminal.command.history_clear_failed",
                                                error = error
                                            ),
                                        }
                                    } else {
                                        let commands = history.search("");
                                        if commands.is_empty() {
                                            t!("terminal.command.history_empty")
                                        } else {
                                            commands
                                                .into_iter()
                                                .rev()
                                                .map(|command| format!("  {command}"))
                                                .collect::<Vec<_>>()
                                                .join("\r\n")
                                                .into()
                                        }
                                    };
                                    send_event(
                                        &events,
                                        TerminalTransportEvent::Output(
                                            format!("{message}\r\n").into_bytes(),
                                        ),
                                    );
                                } else if !text.is_empty() && text != "help" {
                                    match SshCommand::parse(&text) {
                                        Ok(command) => {
                                            send_event(
                                                &events,
                                                TerminalTransportEvent::ConnectSsh(command),
                                            );
                                            connecting = true;
                                            break;
                                        }
                                        Err(error) => {
                                            send_event(
                                                &events,
                                                TerminalTransportEvent::Output(
                                                    format!("{error}\r\n").into_bytes(),
                                                ),
                                            );
                                        }
                                    }
                                } else if text == "help" {
                                    send_event(
                                        &events,
                                        TerminalTransportEvent::Output(
                                            format!("{}\r\n", t!("terminal.command.usage"))
                                                .into_bytes(),
                                        ),
                                    );
                                }
                                send_event(
                                    &events,
                                    TerminalTransportEvent::Output(PROMPT.to_vec()),
                                );
                            }
                            3 | 21 => {
                                editor.clear();
                                dirty = true;
                            }
                            12 => {
                                send_event(
                                    &events,
                                    TerminalTransportEvent::Output(b"\x1b[2J\x1b[H".to_vec()),
                                );
                                dirty = true;
                            }
                            8 | 127 => dirty |= editor.backspace(),
                            9 => dirty |= editor.complete(),
                            18 => dirty |= editor.start_search(),
                            1 => dirty |= editor.home(),
                            5 => dirty |= editor.end(),
                            11 => dirty |= editor.delete_to_end(),
                            23 => dirty |= editor.delete_word(),
                            7 => dirty |= editor.cancel_menu(),
                            _ => {}
                        }
                        if dirty {
                            editor.redraw(&events, size);
                        }
                    }
                    if editor.flush() {
                        editor.redraw(&events, size);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_commands_keep_the_port_user_and_ipv6_address() {
        let command = SshCommand::parse("ssh -p 2222 -l admin '[2001:db8::1]'").unwrap();
        assert_eq!(
            command,
            SshCommand {
                address: "2001:db8::1".into(),
                user: "admin".into(),
                port: 2222
            }
        );
        assert_eq!(SshCommand::parse("ssh root@board").unwrap().user, "root");
        for invalid in [
            "ssh",
            "ssh -p 0 root@board",
            "ssh root@board rm",
            "ssh -o ProxyCommand=bad board",
            "echo test",
            "ssh 'board",
        ] {
            assert!(SshCommand::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn line_edits_happen_at_the_cursor_and_cursor_keys_move_over_characters() {
        let mut editor = LineEditor::default();
        editor.pending.extend_from_slice(b"abcd");
        assert!(editor.flush());
        assert!(apply_escape(b"\x1b[D", &mut editor));
        assert!(apply_escape(b"\x1b[D", &mut editor));
        assert!(editor.backspace());
        editor.pending.extend_from_slice(b"X");
        assert!(editor.flush());
        assert!(apply_escape(b"\x1b[C", &mut editor));
        assert!(editor.backspace());
        assert!(apply_escape(b"\x1b[H", &mut editor));
        assert!(apply_escape(b"\x1b[3~", &mut editor));
        assert!(apply_escape(b"\x1b[F", &mut editor));
        editor.pending.extend_from_slice(b"!");
        assert!(editor.flush());
        assert_eq!(editor.text(), "Xd!");

        let mut wide = LineEditor::default();
        wide.pending.extend_from_slice("你a".as_bytes());
        assert!(wide.flush());
        assert!(wide.backspace());
        assert_eq!(wide.text(), "你");
        assert!(wide.backspace());
        assert_eq!(wide.text(), "");
    }

    #[test]
    fn history_arrows_filter_by_prefix_and_keep_an_unsent_draft() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        history.lock().unwrap().record("help");
        history.lock().unwrap().record("ssh root@one");
        history.lock().unwrap().record("help clear");
        let mut editor = LineEditor {
            history,
            ..LineEditor::default()
        };
        editor.pending.extend_from_slice(b"he");
        assert!(editor.flush());
        assert_eq!(editor.suggestion().as_deref(), Some("lp clear"));
        assert!(apply_escape(b"\x1b[A", &mut editor));
        assert_eq!(editor.text(), "help clear");
        assert!(apply_escape(b"\x1b[A", &mut editor));
        assert_eq!(editor.text(), "help");
        assert!(!apply_escape(b"\x1b[A", &mut editor));
        assert!(apply_escape(b"\x1b[B", &mut editor));
        assert_eq!(editor.text(), "help clear");
        assert!(apply_escape(b"\x1b[B", &mut editor));
        assert_eq!(editor.text(), "he");

        editor.pending.extend_from_slice(b"lp ");
        assert!(editor.flush());
        editor.clear();
        editor.pending.extend_from_slice(b"he");
        assert!(editor.flush());
        assert!(editor.complete());
        assert_eq!(editor.text(), "help clear");
    }

    #[test]
    fn tab_and_right_arrow_accept_the_grey_history_suffix() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        history.lock().unwrap().record("ssh operator@example");
        let mut editor = LineEditor {
            history,
            ..LineEditor::default()
        };
        editor.pending.extend_from_slice(b"ssh op");
        assert!(editor.flush());
        assert!(editor.right());
        assert_eq!(editor.text(), "ssh operator@example");
    }

    #[test]
    fn the_candidate_menu_lists_saved_hosts_and_cycles_them() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        history.lock().unwrap().record("ssh old@example");
        history
            .lock()
            .unwrap()
            .set_candidates(vec![("board".into(), "ssh admin@board".into())]);
        let mut editor = LineEditor {
            history,
            ..LineEditor::default()
        };
        editor.pending.extend_from_slice(b"ssh ");
        assert!(editor.flush());
        assert!(editor.complete());
        assert_eq!(editor.text(), "ssh old@example");
        assert!(editor.navigate(false));
        assert_eq!(editor.text(), "ssh admin@board");
        assert!(editor.right());
        assert_eq!(editor.text(), "ssh admin@board");
    }

    #[test]
    fn reverse_search_cycles_matches_and_history_can_be_cleared() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        history.lock().unwrap().record("ssh root@one");
        history.lock().unwrap().record("help");
        history.lock().unwrap().record("ssh admin@two");
        let mut editor = LineEditor {
            history: history.clone(),
            ..LineEditor::default()
        };
        editor.pending.extend_from_slice(b"ssh");
        assert!(editor.flush());
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh admin@two");
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh root@one");
        assert!(editor.right());
        assert_eq!(editor.text(), "ssh root@one");
        history.lock().unwrap().clear().unwrap();
        assert!(history.lock().unwrap().matching("").is_empty());
    }

    #[test]
    fn resuming_after_ssh_outputs_replay_and_accepts_another_ssh_command() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        let transport = Box::new(CommandTerminal { history });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = async_channel::unbounded();
        let worker = std::thread::spawn(move || {
            transport.run(TerminalSize::new(80, 24, 8, 16), cmd_rx, evt_tx)
        });

        assert!(matches!(
            evt_rx.recv_blocking().unwrap(),
            TerminalTransportEvent::Started
        ));
        let _welcome = evt_rx.recv_blocking().unwrap();

        cmd_tx
            .send(TerminalTransportCommand::Write(
                b"ssh root@board-a\r".to_vec(),
            ))
            .unwrap();
        let mut first = None;
        while let Ok(event) = evt_rx.recv_blocking() {
            if let TerminalTransportEvent::ConnectSsh(command) = event {
                first = Some(command);
                break;
            }
        }
        assert_eq!(
            first.unwrap(),
            SshCommand {
                address: "board-a".into(),
                user: "root".into(),
                port: 22,
            }
        );

        cmd_tx
            .send(TerminalTransportCommand::ResumeCommandPrompt(
                b"root@board-a:~# reboot\r\n[lost]".to_vec(),
            ))
            .unwrap();
        let resumed = match evt_rx.recv_blocking().unwrap() {
            TerminalTransportEvent::Output(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            other => panic!("expected resumed output, got {other:?}"),
        };
        assert!(resumed.contains("root@board-a:~# reboot"));
        assert!(resumed.contains("[lost]\r\n\x1b[0mShellLF> "));

        cmd_tx
            .send(TerminalTransportCommand::Write(
                b"ssh admin@board-b\r".to_vec(),
            ))
            .unwrap();
        let mut second = None;
        while let Ok(event) = evt_rx.recv_blocking() {
            if let TerminalTransportEvent::ConnectSsh(command) = event {
                second = Some(command);
                break;
            }
        }
        assert_eq!(
            second.unwrap(),
            SshCommand {
                address: "board-b".into(),
                user: "admin".into(),
                port: 22,
            }
        );

        cmd_tx.send(TerminalTransportCommand::Shutdown).unwrap();
        worker.join().unwrap().unwrap();
    }

    fn type_text(editor: &mut LineEditor, text: &str) {
        editor.pending.extend_from_slice(text.as_bytes());
        assert!(editor.flush());
    }

    fn prompt_events(
        history: SharedCommandHistory,
        writes: &[&[u8]],
    ) -> Vec<TerminalTransportEvent> {
        let transport = Box::new(CommandTerminal { history });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = async_channel::unbounded();
        for write in writes {
            cmd_tx
                .send(TerminalTransportCommand::Write(write.to_vec()))
                .unwrap();
        }
        cmd_tx.send(TerminalTransportCommand::Shutdown).unwrap();
        transport
            .run(TerminalSize::DEFAULT, cmd_rx, evt_tx)
            .unwrap();
        std::iter::from_fn(|| evt_rx.try_recv().ok()).collect()
    }

    fn prompt_output(events: &[TerminalTransportEvent]) -> String {
        let mut bytes = Vec::new();
        for event in events {
            if let TerminalTransportEvent::Output(chunk) = event {
                bytes.extend_from_slice(chunk);
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn saved_hosts_complete_by_name_address_or_endpoint_without_auto_running() {
        let mut history = CommandHistory::default();
        history.set_candidates(vec![
            ("Build Box".into(), "ssh deploy@10.0.0.18".into()),
            ("Board".into(), "ssh -p 2222 admin@board.example".into()),
            ("Unsafe".into(), "ssh user@host\x1b[2J".into()),
        ]);
        assert_eq!(history.candidates("ssh bu"), ["ssh deploy@10.0.0.18"]);
        assert_eq!(
            history.candidates("ssh 10.0.0.18"),
            ["ssh deploy@10.0.0.18"]
        );
        assert_eq!(
            history.candidates("ssh BOARD"),
            ["ssh -p 2222 admin@board.example"]
        );
        assert_eq!(
            history.candidates("ssh -p 22"),
            ["ssh -p 2222 admin@board.example"]
        );
        assert_eq!(history.candidates("ssh ").len(), 2);
        assert!(history.candidates("ssh missing").is_empty());
        assert_eq!(
            history.suggestion("ssh -p"),
            Some("ssh -p 2222 admin@board.example".into())
        );
    }

    #[test]
    fn reverse_search_filters_as_you_type_and_escape_restores_the_draft() {
        let history = Arc::new(Mutex::new(CommandHistory::default()));
        history.lock().unwrap().record("ssh admin@prod.example");
        history.lock().unwrap().record("ssh staging.example");
        history.lock().unwrap().record("ssh root@board.example");
        let mut editor = LineEditor {
            history,
            ..LineEditor::default()
        };
        type_text(&mut editor, "ssh");
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh root@board.example");
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh staging.example");
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh admin@prod.example");
        assert!(editor.start_search());
        assert_eq!(editor.text(), "ssh root@board.example");

        type_text(&mut editor, " ro");
        assert_eq!(editor.text(), "ssh root@board.example");
        assert!(!editor.navigate(false));
        type_text(&mut editor, "错");
        assert!(!editor.accept_completion());
        assert!(editor.backspace());
        assert_eq!(editor.text(), "ssh root@board.example");
        assert!(editor.cancel_menu());
        assert_eq!(editor.text(), "ssh");
        assert_eq!(editor.cursor, 3);
        assert!(editor.menu.is_none());

        assert!(editor.left());
        assert!(editor.complete());
        assert!(editor.navigate(false));
        assert!(editor.cancel_menu());
        assert_eq!(editor.cursor, 2);
        assert_eq!(editor.text(), "ssh");
        assert!(editor.end());
        assert!(editor.complete());
        assert!(editor.complete());
        assert_eq!(editor.text(), "ssh root@board.example");
    }

    #[test]
    fn menu_at_the_bottom_of_a_narrow_screen_keeps_the_prompt_and_cursor_together() {
        use alacritty_terminal::Term;
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::index::{Column, Line, Point};
        use alacritty_terminal::term::Config;
        use alacritty_terminal::vte::ansi::Processor;

        let mut editor = LineEditor::default();
        for number in 0..10 {
            editor
                .history
                .lock()
                .unwrap()
                .record(&format!("ssh 开发服务器-{number}"));
        }
        type_text(&mut editor, "ssh ");
        let size = TerminalSize::new(18, 4, 8, 16);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"\r\n\r\n\r\n");
        let (sender, receiver) = async_channel::unbounded();
        let mut draw = |editor: &LineEditor, term: &mut Term<VoidListener>| {
            editor.redraw(&sender, size);
            let TerminalTransportEvent::Output(bytes) = receiver.try_recv().unwrap() else {
                panic!("expected a prompt");
            };
            processor.advance(term, &bytes);
        };
        assert!(editor.complete());
        assert!(editor.navigate(true));
        draw(&editor, &mut term);
        assert_eq!(term.grid().cursor.point.line, Line(0));
        assert_eq!(term.grid()[Line(2)][Column(0)].c, '>');
        assert!(editor.cancel_menu());
        draw(&editor, &mut term);
        assert_eq!(term.grid().cursor.point, Point::new(Line(0), Column(13)));
        assert_eq!(term.grid()[Line(2)][Column(0)].c, ' ');
        assert_eq!(editor.line, b"ssh ");
    }

    #[test]
    fn control_arrows_move_by_word() {
        let mut editor = LineEditor::default();
        type_text(&mut editor, "one two three");
        assert!(apply_escape(b"\x1b[1;5D", &mut editor));
        assert_eq!(editor.cursor, 8);
        assert!(apply_escape(b"\x1b[1;5D", &mut editor));
        assert_eq!(editor.cursor, 4);
        type_text(&mut editor, "X");
        assert_eq!(editor.text(), "one Xtwo three");
        assert!(apply_escape(b"\x1b[1;5C", &mut editor));
        assert_eq!(editor.cursor, 9);
        assert!(apply_escape(b"\x1b[3~", &mut editor));
        assert_eq!(editor.text(), "one Xtwo hree");
    }

    #[test]
    fn escape_restores_search_without_swallowing_the_next_character_or_word_delete() {
        let history = CommandHistory::memory();
        history.lock().unwrap().record("ssh admin@prod.example");
        let events = prompt_events(
            history.clone(),
            &[
                b"ssh draft",
                b"\x12",
                b"missing\r",
                b"\x1b",
                b"x",
                b" ",
                b"tail",
                b"\x1b\x7f",
                b"!",
            ],
        );
        let output = prompt_output(&events);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, TerminalTransportEvent::ConnectSsh(_)))
        );
        assert!(output.contains("ShellLF> ssh draftx tail"));
        assert!(output.contains("ShellLF> ssh draftx !"));
        assert!(history.lock().unwrap().matching("ssh draft").is_empty());
    }

    #[test]
    fn enter_runs_the_filtered_history_match_while_tab_only_accepts_it() {
        let history = CommandHistory::memory();
        history
            .lock()
            .unwrap()
            .record("ssh -p 2222 admin@board.example");
        history.lock().unwrap().record("help");
        let events = prompt_events(history.clone(), &[b"\x12", b"BOARD", b"\r"]);
        assert!(events.iter().any(|event| matches!(
            event,
            TerminalTransportEvent::ConnectSsh(command)
                if command.address == "board.example"
                    && command.user == "admin"
                    && command.port == 2222
        )));
        assert!(prompt_output(&events).contains("ShellLF> ssh -p 2222 admin@board.example\r\n"));

        let events = prompt_events(history, &[b"\x12", b"help", b"\t", b" --all", b"\r"]);
        let output = prompt_output(&events);
        assert!(output.contains("ShellLF> help --all\r\n"));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, TerminalTransportEvent::ConnectSsh(_)))
        );
    }
}
