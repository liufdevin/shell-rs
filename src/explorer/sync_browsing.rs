use super::{ExplorerPanel, LoadIntent, PaneOperation, child_path, path_ancestors};
use crate::app::ExplorerCommand;
use crate::host::ConnectionState;
use crate::i18n::t;
use gpui_kit::component::{WindowExt as _, dialog::DialogButtonProps, notification::Notification};
use gpui_kit::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Mirror {
    To(String),
    Unrelated,
    Beyond,
}

fn mirror(from: &str, to: &str, moved_remote: bool, other: &str) -> Mirror {
    let from = path_ancestors(from, moved_remote);
    let to = path_ancestors(to, moved_remote);
    let shared = from
        .iter()
        .zip(&to)
        .take_while(|((_, first), (_, second))| same_path(first, second, moved_remote))
        .count();
    let along = shared == from.len() || shared == to.len();
    if shared == 0 || (shared == 1 && !along) {
        return Mirror::Unrelated;
    }
    let other_side = path_ancestors(other, !moved_remote);
    let up = from.len() - shared;
    if up >= other_side.len() {
        return Mirror::Beyond;
    }
    let (_, base) = &other_side[other_side.len() - 1 - up];
    Mirror::To(to[shared..].iter().fold(base.clone(), |folder, (name, _)| {
        child_path(&folder, name, !moved_remote)
    }))
}

fn same_path(first: &str, second: &str, remote: bool) -> bool {
    if !remote && cfg!(windows) {
        first.replace('/', "\\").to_lowercase() == second.replace('/', "\\").to_lowercase()
    } else {
        first == second
    }
}

pub(super) struct Mirroring {
    pub(super) remote: bool,
    pub(super) request_id: u64,
    pub(super) path: String,
    pub(super) created: bool,
}

impl ExplorerPanel {
    pub fn sync_browsing(&self) -> bool {
        self.sync_browsing
    }

    pub(super) fn set_sync_browsing(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.is_sidebar() || self.sync_browsing == on {
            return;
        }
        self.sync_browsing = on;
        self.leading = [false; 2];
        self.mirroring = None;
        let host = self.host_id();
        self.store
            .update(cx, |store, cx| store.set_host_sync_browsing(host, on, cx));
        for pane in [self.pane(false).clone(), self.pane(true).clone()] {
            pane.update(cx, |pane, cx| pane.set_sync_browsing(on, cx));
        }
        cx.notify();
    }

    pub(super) fn stop_sync_browsing(
        &mut self,
        why: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sync_browsing {
            self.set_sync_browsing(false, cx);
            window.push_notification(Notification::warning(why), cx);
        }
    }

    pub(super) fn browse(
        &mut self,
        remote: bool,
        path: String,
        intent: LoadIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.navigate(remote, path, intent, window, cx).is_some() {
            self.leading[usize::from(remote)] = self.sync_browsing;
        }
    }

    pub(super) fn is_above(&self, remote: bool, path: &str, cx: &App) -> bool {
        let pane = self.pane(remote).read(cx);
        let path = pane.expanded_path(path);
        let chain = path_ancestors(&pane.path(), remote);
        chain.split_last().is_some_and(|(_, above)| {
            above
                .iter()
                .any(|(_, folder)| same_path(folder, &path, remote))
        })
    }

    pub(super) fn go_home(&mut self, remote: bool, window: &mut Window, cx: &mut Context<Self>) {
        let home = self.pane(remote).read(cx).home();
        if home.is_empty() {
            return;
        }
        self.navigate(remote, home, LoadIntent::Visit, window, cx);
        if self.sync_browsing {
            let other = self.pane(!remote).read(cx);
            let (home, path) = (other.home(), other.path());
            if !home.is_empty() && home != path {
                self.follow(!remote, home, false, window, cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn pane_loaded(
        &mut self,
        remote: bool,
        request_id: u64,
        intent: LoadIntent,
        from: &str,
        path: &Result<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .mirroring
            .as_ref()
            .is_some_and(|pending| pending.remote == remote && pending.request_id == request_id)
        {
            let pending = self.mirroring.take().expect("checked above");
            if let Err(error) = path {
                if pending.created {
                    self.stop_sync_browsing(
                        t!("explorer.sync_browsing.stopped_because", error = error),
                        window,
                        cx,
                    );
                } else {
                    self.ask_to_create(pending.remote, pending.path, error, window, cx);
                }
            }
            return;
        }
        let leading = std::mem::take(&mut self.leading[usize::from(remote)]);
        if !leading || !self.sync_browsing || intent == LoadIntent::Reload {
            return;
        }
        let Ok(to) = path else {
            return;
        };
        let other = self.pane(!remote).read(cx).path();
        if from.is_empty() || from == to || other.is_empty() {
            return;
        }
        match mirror(from, to, remote, &other) {
            Mirror::To(target) if target == other => {}
            Mirror::To(target) => self.follow(!remote, target, false, window, cx),
            Mirror::Unrelated => {}
            Mirror::Beyond => {
                self.stop_sync_browsing(t!("explorer.sync_browsing.stopped"), window, cx)
            }
        }
    }

    fn follow(
        &mut self,
        remote: bool,
        path: String,
        created: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.navigate(remote, path.clone(), LoadIntent::Visit, window, cx) {
            Some(request_id) => {
                self.mirroring = Some(Mirroring {
                    remote,
                    request_id,
                    path,
                    created,
                })
            }
            None => self.stop_sync_browsing(
                t!("explorer.sync_browsing.stopped_disconnected"),
                window,
                cx,
            ),
        }
    }

    fn ask_to_create(
        &mut self,
        remote: bool,
        path: String,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            self.stop_sync_browsing(
                t!("explorer.sync_browsing.stopped_because", error = error),
                window,
                cx,
            );
            return;
        }
        let description = if remote {
            t!(
                "explorer.sync_browsing.missing_remote",
                path = path,
                error = error
            )
        } else {
            t!(
                "explorer.sync_browsing.missing_local",
                path = path,
                error = error
            )
        };
        let sender = self.sender();
        let focus = window.focused(cx);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let restore = {
                let focus = focus.clone();
                move |window: &mut Window, cx: &mut App| {
                    if let Some(focus) = &focus {
                        window.focus(focus, cx);
                    }
                }
            };
            dialog
                .title(t!("explorer.sync_browsing.create_title"))
                .description(description.clone())
                .button_props(
                    DialogButtonProps::default()
                        .ok_text(t!("explorer.sync_browsing.create"))
                        .cancel_text(t!("explorer.sync_browsing.turn_off")),
                )
                .show_cancel(true)
                .on_ok({
                    let (sender, restore, path) = (sender.clone(), restore.clone(), path.clone());
                    move |_, window, cx| {
                        restore(window, cx);
                        sender.send(
                            ExplorerCommand::CreateSyncFolder {
                                remote,
                                path: path.clone(),
                            },
                            window,
                            cx,
                        );
                        true
                    }
                })
                .on_cancel({
                    let (sender, restore) = (sender.clone(), restore.clone());
                    move |_, window, cx| {
                        restore(window, cx);
                        sender.send(ExplorerCommand::SyncBrowsing { on: false }, window, cx);
                        true
                    }
                })
        });
    }

    pub(super) fn create_sync_folder(
        &mut self,
        remote: bool,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sync_browsing {
            return;
        }
        if remote && self.connection_state() != ConnectionState::Connected {
            self.stop_sync_browsing(
                t!("explorer.sync_browsing.stopped_disconnected"),
                window,
                cx,
            );
        } else if !self.can_modify(remote, cx) {
            self.stop_sync_browsing(t!("explorer.sync_browsing.stopped"), window, cx);
        } else {
            self.start_operation(remote, PaneOperation::CreateFolders { path }, window, cx);
        }
    }

    pub(super) fn sync_folder_created(
        &mut self,
        remote: bool,
        path: String,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) if self.sync_browsing => self.follow(remote, path, true, window, cx),
            Ok(()) => {}
            Err(error) => self.stop_sync_browsing(
                t!("explorer.sync_browsing.stopped_because", error = error),
                window,
                cx,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Mirror, mirror};

    #[test]
    fn unrelated_jumps_and_moves_beyond_the_other_root_are_not_followed() {
        assert_eq!(
            mirror("/srv/site", "/etc/nginx", true, "/local/site"),
            Mirror::Unrelated
        );
        assert_eq!(mirror("/srv/site", "/", true, "/"), Mirror::Beyond);
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_ignore_case_and_preserve_drives() {
        assert_eq!(
            mirror("C:/www/site", r"c:\WWW\site\css", false, "/srv/site"),
            Mirror::To("/srv/site/css".into())
        );
        assert_eq!(
            mirror(r"C:\www\site", r"c:\WWW\site\css", false, "/srv/site"),
            Mirror::To("/srv/site/css".into())
        );
        assert_eq!(
            mirror("/srv/site", "/srv/site/css", true, r"C:\www\site"),
            Mirror::To(r"C:\www\site\css".into())
        );
        assert_eq!(
            mirror(r"C:\www", r"D:\backup", false, "/srv"),
            Mirror::Unrelated
        );
        assert_eq!(mirror("/srv/a/b", "/srv", true, r"C:\www"), Mirror::Beyond);
    }

    #[cfg(not(windows))]
    #[test]
    fn relative_moves_work_in_both_directions() {
        assert_eq!(
            mirror("/srv/site", "/srv/site/css", true, "/local/site"),
            Mirror::To("/local/site/css".into())
        );
        assert_eq!(
            mirror("/local/site/css", "/local/site/js", false, "/srv/site/css"),
            Mirror::To("/srv/site/js".into())
        );
        assert_eq!(
            mirror("/srv/site/css", "/srv", true, "/local/site/css"),
            Mirror::To("/local".into())
        );
    }
}
