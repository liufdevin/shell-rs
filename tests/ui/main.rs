//! UI integration tests: the production `Workspace` rendered in a headless
//! window, driven through real pointer and keyboard events.
//!
//! One test binary, one module per feature: every file directly under
//! `tests/` would be a binary of its own, linking the whole GPUI stack
//! again. `support` holds the fixtures and fakes the modules share.

mod support;

mod analytics;
mod android;
mod app_lock;
mod assistant;
mod cli;
mod compose;
mod connection;
mod credential;
mod deploy;
mod detached;
mod device_logs;
mod docker;
mod editor;
mod encoding;
mod file_sidebar;
#[cfg(windows)]
mod flashing;
mod forward;
mod gpu;
mod history;
mod host_dialog;
mod host_import;
mod host_tree;
mod kubernetes;
mod lan;
mod monitor;
mod netstat;
mod open_with;
mod processes;
mod projects;
mod quit;
mod remote_management;
mod rk_flashing;
mod serial;
mod serial_maintenance;
mod serial_presence;
mod serial_tools;
mod services;
mod settings;
mod sftp;
mod shortcuts;
mod snippets;
mod sync;
mod telnet;
mod terminal;
mod terminal_groups;
mod terminal_resize;
mod tmux;
mod transfer;
mod translation;
mod update;
mod utilities;
mod workspace;
mod zmodem;
