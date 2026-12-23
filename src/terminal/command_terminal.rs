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
const SEARCH_PROMPT: &[u8] = b"(history search) ";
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

enum CommandMenu {
    Complete {
        items: Vec<String>,
        at: usize,
    },
    Search {
        query: String,
        items: Vec<String>,
        at: usize,
    },
}

struct HistoryNavigation {
    commands: Vec<String>,
    at: usize,
    draft: Vec<u8>,
    cursor: usize,
}

impl LineEditor {
    fn prompt(&self) -> &[u8] {
        match self.menu {
            Some(CommandMenu::Search { .. }) => SEARCH_PROMPT,
            _ => PROMPT,
        }
    }

    fn show_completion(&mut self, accept_first: bool) -> bool {
        let prefix = String::from_utf8_lossy(&self.line).trim_end().to_owned();
        let items = self
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .candidates(&prefix);
        if items.is_empty() {
            return false;
        }
        if accept_first {
            self.line = items[0].as_bytes().to_vec();
            self.cursor = self.line.len();
        }
        self.menu = Some(CommandMenu::Complete { items, at: 0 });
        true
    }

    fn accept_completion(&mut self) -> bool {
        let Some(menu) = &self.menu else {
            return false;
        };
        let (items, at) = match menu {
            CommandMenu::Complete { items, at } | CommandMenu::Search { items, at, .. } => {
                (items, *at)
            }
        };
        let Some(command) = items.get(at).cloned() else {
            return false;
        };
        self.line = command.into_bytes();
        self.cursor = self.line.len();
        self.menu = None;
        true
    }

    fn menu_move(&mut self, down: bool) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let (items, at) = match menu {
            CommandMenu::Complete { items, at } | CommandMenu::Search { items, at, .. } => {
                (items, at)
            }
        };
        if items.is_empty() {
            return false;
        }
        *at = if down {
            (*at + 1) % items.len()
        } else {
            (*at + items.len() - 1) % items.len()
        };
        self.line = items[*at].as_bytes().to_vec();
        self.cursor = self.line.len();
        true
    }

    fn start_search(&mut self) -> bool {
        if let Some(CommandMenu::Search { items, at, .. }) = &mut self.menu {
            if items.is_empty() {
                return false;
            }
            *at = (*at + items.len() - 1) % items.len();
            self.line = items[*at].as_bytes().to_vec();
            self.cursor = self.line.len();
            return true;
        }
        let query = String::from_utf8_lossy(&self.line).trim_end().to_owned();
        let items = self
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .search(&query);
        if items.is_empty() {
            return false;
        }
        self.line = items[0].as_bytes().to_vec();
        self.cursor = self.line.len();
        self.menu = Some(CommandMenu::Search {
            query,
            items,
            at: 0,
        });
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
        let line = line.trim_end();
        if self.cursor != self.line.len() {
            return None;
        }
        self.history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .suggestion(line)
            .map(|command| command.strip_prefix(line).unwrap_or_default().to_owned())
            .filter(|suffix| !suffix.is_empty())
    }

    fn complete(&mut self) -> bool {
        if self.menu.is_some() {
            return self.accept_completion();
        }
        self.show_completion(true)
    }

    fn complete_suggestion(&mut self) -> bool {
        let line = String::from_utf8_lossy(&self.line);
        let line = line.trim_end().to_owned();
        let Some(command) = self
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .suggestion(&line)
        else {
            return false;
        };
        self.line = command.into_bytes();
        self.cursor = self.line.len();
        self.navigation = None;
        self.menu = None;
        true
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
        self.navigation = None;
        self.menu = None;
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
            return self.complete_suggestion() || self.show_completion(true);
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
        self.navigation = None;
        true
    }

    fn delete(&mut self) -> bool {
        let end = next_boundary(&self.line, self.cursor);
        if end == self.cursor {
            return false;
        }
        self.line.drain(self.cursor..end);
        self.navigation = None;
        true
    }

    fn delete_to_end(&mut self) -> bool {
        let changed = self.cursor < self.line.len();
        self.line.truncate(self.cursor);
        self.navigation = None;
        changed
    }

    fn delete_word(&mut self) -> bool {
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
        self.line.drain(start..self.cursor);
        self.cursor = start;
        self.navigation = None;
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
        String::from_utf8_lossy(&self.line).trim().to_owned()
    }

    fn redraw(&self, events: &Sender<TerminalTransportEvent>) {
        let mut output = b"\r\x1b[J".to_vec();
        let prompt = self.prompt();
        output.extend_from_slice(prompt);
        output.extend_from_slice(&self.line);
        let suggestion = self.suggestion();
        let hint = suggestion.as_deref().unwrap_or_default();
        if !hint.is_empty() {
            output.extend_from_slice(b"\x1b[2m");
            output.extend_from_slice(hint.as_bytes());
            output.extend_from_slice(b"\x1b[0m");
        }
        let columns = display_columns(&self.line[self.cursor..]) + display_columns(hint.as_bytes());
        if columns > 0 {
            output.extend_from_slice(format!("\x1b[{columns}D").as_bytes());
        }
        if let Some(menu) = &self.menu {
            let (items, at) = match menu {
                CommandMenu::Complete { items, at } | CommandMenu::Search { items, at, .. } => {
                    (items, *at)
                }
            };
            output.extend_from_slice(b"\x1b[s");
            if let CommandMenu::Search { query, .. } = menu {
                output.extend_from_slice(b"\r\n\x1b[2m");
                output.extend_from_slice(
                    t!("terminal.command.history_search", query = query).as_bytes(),
                );
                output.extend_from_slice(b"\x1b[0m");
            }
            let start = at.saturating_sub(MENU_ROWS.saturating_sub(1) / 2);
            for (ix, item) in items.iter().enumerate().skip(start).take(MENU_ROWS) {
                output.extend_from_slice(b"\r\n");
                if ix == at {
                    output.extend_from_slice(b"\x1b[1;36m> ");
                } else {
                    output.extend_from_slice(b"  ");
                }
                output.extend_from_slice(item.as_bytes());
                if ix == at {
                    output.extend_from_slice(b"\x1b[0m");
                }
            }
            output.extend_from_slice(b"\x1b[u");
        }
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
        _: TerminalSize,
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
                    for byte in bytes {
                        if !escape.is_empty() {
                            escape.push(byte);
                            if escape.len() == 2 && byte != b'[' && byte != b'O' {
                                escape.clear();
                            } else if escape.len() > 2 && (0x40..=0x7e).contains(&byte) {
                                let sequence = std::mem::take(&mut escape);
                                if apply_escape(&sequence, &mut editor) {
                                    editor.redraw(&events);
                                }
                            }
                            continue;
                        }
                        if byte == 27 {
                            if editor.flush() {
                                editor.redraw(&events);
                            }
                            escape.push(byte);
                            continue;
                        }
                        if byte >= 32 && byte != 127 {
                            editor.pending.push(byte);
                            continue;
                        }
                        let mut dirty = editor.flush();
                        match byte {
                            b'\r' | b'\n' => {
                                if byte == b'\n' && previous_cr {
                                    previous_cr = false;
                                    continue;
                                }
                                previous_cr = byte == b'\r';
                                if dirty {
                                    editor.redraw(&events);
                                    dirty = false;
                                }
                                let text = editor.text();
                                editor.record();
                                editor.clear();
                                send_event(
                                    &events,
                                    TerminalTransportEvent::Output(b"\r\n".to_vec()),
                                );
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
                                editor.redraw(&events);
                                dirty = false;
                            }
                            8 | 127 => dirty |= editor.backspace(),
                            9 => dirty |= editor.complete(),
                            18 => dirty |= editor.start_search(),
                            1 => dirty |= editor.home(),
                            5 => dirty |= editor.end(),
                            11 => dirty |= editor.delete_to_end(),
                            23 => dirty |= editor.delete_word(),
                            _ => {}
                        }
                        if dirty {
                            editor.redraw(&events);
                        }
                        previous_cr = byte == b'\r';
                    }
                    if editor.flush() {
                        editor.redraw(&events);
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
            .set_candidates(vec!["ssh admin@board".into()]);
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
}
