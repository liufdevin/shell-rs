use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const LIMIT: usize = 500;
pub(super) const MAX_LINE: usize = 4096;
pub(crate) type SharedCommandHistory = Arc<Mutex<CommandHistory>>;

#[derive(Default)]
pub(crate) struct CommandHistory {
    commands: Vec<String>,
    candidates: Vec<(String, String)>,
    path: Option<PathBuf>,
    loaded: bool,
}

impl CommandHistory {
    pub(crate) fn memory() -> SharedCommandHistory {
        Arc::new(Mutex::new(Self::default()))
    }

    pub(crate) fn set_candidates(&mut self, mut candidates: Vec<(String, String)>) {
        candidates.retain(|(_, command)| kept(command));
        self.candidates = candidates;
    }

    pub(crate) fn shared(path: PathBuf) -> SharedCommandHistory {
        Arc::new(Mutex::new(Self::at(path)))
    }

    pub(super) fn at(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            ..Self::default()
        }
    }

    fn load(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(path) = &self.path else {
            return;
        };
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(commands) = serde_json::from_slice::<Vec<String>>(&bytes)
        {
            self.commands = commands
                .into_iter()
                .filter(|command| kept(command))
                .rev()
                .take(LIMIT)
                .collect();
            self.commands.reverse();
        }
    }

    pub(super) fn matching(&mut self, prefix: &str) -> Vec<String> {
        self.load();
        self.commands
            .iter()
            .filter(|command| command.starts_with(prefix))
            .cloned()
            .collect()
    }

    pub(super) fn suggestion(&mut self, prefix: &str) -> Option<String> {
        self.load();
        if prefix.is_empty() {
            return None;
        }
        self.commands
            .iter()
            .rev()
            .chain(self.candidates.iter().map(|(_, command)| command))
            .find(|command| command.len() > prefix.len() && command.starts_with(prefix))
            .cloned()
    }

    pub(super) fn candidates(&mut self, prefix: &str) -> Vec<String> {
        self.load();
        let mut seen = std::collections::HashSet::new();
        let target = prefix
            .strip_prefix("ssh ")
            .map(str::trim_start)
            .filter(|target| {
                !target.is_empty()
                    && !target.starts_with('-')
                    && !target.contains(char::is_whitespace)
            })
            .map(str::to_lowercase);
        let saved = self.candidates.iter().filter_map(|(name, command)| {
            let matches = command.starts_with(prefix)
                || target.as_ref().is_some_and(|target| {
                    name.to_lowercase().contains(target)
                        || command
                            .rsplit_once(' ')
                            .is_some_and(|(_, endpoint)| endpoint.to_lowercase().contains(target))
                });
            matches.then_some(command)
        });
        self.commands
            .iter()
            .rev()
            .filter(|command| command.starts_with(prefix))
            .chain(saved)
            .filter(|command| command.as_str() != prefix)
            .filter(|command| seen.insert(command.as_str()))
            .take(100)
            .cloned()
            .collect()
    }

    pub(super) fn search(&mut self, query: &str) -> Vec<String> {
        self.load();
        let mut seen = std::collections::HashSet::new();
        let query = query.to_lowercase();
        self.commands
            .iter()
            .rev()
            .filter(|command| query.is_empty() || command.to_lowercase().contains(&query))
            .filter(|command| seen.insert(command.as_str()))
            .cloned()
            .collect()
    }

    pub(super) fn clear(&mut self) -> anyhow::Result<()> {
        self.load();
        if let Some(path) = &self.path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.commands.clear();
        Ok(())
    }

    pub(super) fn record(&mut self, command: &str) {
        self.load();
        if !kept(command) || self.commands.last().is_some_and(|last| last == command) {
            return;
        }
        self.commands.push(command.to_owned());
        let overflow = self.commands.len().saturating_sub(LIMIT);
        self.commands.drain(..overflow);
        if let Some(path) = &self.path {
            let written = (|| -> anyhow::Result<()> {
                let directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
                std::fs::create_dir_all(directory)?;
                let mut file = tempfile::NamedTempFile::new_in(directory)?;
                use std::io::Write as _;
                file.write_all(&serde_json::to_vec(&self.commands)?)?;
                file.persist(path)?;
                Ok(())
            })();
            if let Err(error) = written {
                eprintln!("shellrs: cannot save command terminal history: {error}");
            }
        }
    }
}

fn kept(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.starts_with(' ')
        && command.len() <= MAX_LINE
        && !command.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_and_suggestions_use_recent_commands_and_skip_private_input() {
        let mut history = CommandHistory::default();
        history.record("ssh root@one");
        history.record("help");
        history.record("ssh admin@two");
        history.record("ssh admin@two");
        history.record(" private-value");
        history.record("");
        assert_eq!(history.matching("ssh"), ["ssh root@one", "ssh admin@two"]);
        assert_eq!(history.suggestion("ssh").as_deref(), Some("ssh admin@two"));
        assert!(history.suggestion("").is_none());
        assert!(history.suggestion("ssh admin@two").is_none());
        assert_eq!(history.matching("").len(), 3);
    }

    #[test]
    fn persisted_history_keeps_the_most_recent_commands_and_survives_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("command-history.json");
        let mut history = CommandHistory::at(path.clone());
        for number in 0..LIMIT + 2 {
            history.record(&format!("ssh host-{number}"));
        }
        let mut restored = CommandHistory::at(path);
        let commands = restored.matching("");
        assert_eq!(commands.len(), LIMIT);
        assert_eq!(commands[0], "ssh host-2");
        assert_eq!(commands.last().unwrap(), &format!("ssh host-{}", LIMIT + 1));
    }
}
