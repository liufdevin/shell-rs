use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::{AppContext as _, Context, PathPromptOptions};
use shellrs_lan::Core;

use super::{LanService, error_text};
use crate::i18n::t;

impl LanService {
    pub(super) fn reset_presence(&mut self) {
        self.discovery_task = None;
        self.devices.clear();
        self.online.clear();
        self.discovered = false;
        self.next_discovery = 0;
    }

    pub(super) fn discover(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(core) = self.core.clone() else {
            return;
        };
        if !core.is_active() {
            if self.discovered || self.discovery_task.is_some() || !self.online.is_empty() {
                self.reset_presence();
                cx.notify();
            }
            return;
        }
        // Injected nodes never start discovery. Explicit loopback instances can
        // check their saved addresses without sending a LAN broadcast.
        let broadcast = self
            .network
            .as_ref()
            .is_some_and(|network| !network.tcp_address.ip().is_loopback());
        if self.discovery_task.is_some()
            || (!manual && (self.network.is_none() || self.ticks < self.next_discovery))
        {
            return;
        }
        self.next_discovery = self.ticks + 60;
        self.discovery_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let hints = if broadcast {
                        shellrs_lan::discover()?
                    } else {
                        Vec::new()
                    };
                    core.refresh_presence(hints)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.discovery_task = None;
                if let Some(core) = this.core.as_ref().filter(|core| core.is_active()) {
                    match result {
                        Ok(mut presence) => {
                            presence.nearby.retain(|device| {
                                !core.has_peer(&device.id) && !core.is_blocked(device.endpoint.ip())
                            });
                            this.devices = presence.nearby;
                            this.online = presence.online;
                            this.discovered = true;
                        }
                        Err(error) => {
                            this.devices.clear();
                            this.online.clear();
                            this.discovered = false;
                            this.status = error_text(&error);
                        }
                    }
                } else {
                    this.reset_presence();
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn send_files(
        &mut self,
        core: Arc<Core>,
        peer: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.file_task.is_some() || !core.is_active() || !core.has_peer(&peer) {
            return;
        }
        let picker = paths.is_empty().then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some(t!("lan.files.choose")),
            })
        });
        self.file_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.file_cancel.clone();
        self.file_task = Some(cx.spawn(async move |this, cx| {
            let result: anyhow::Result<usize> = async {
                let paths = if let Some(picker) = picker {
                    picker.await??.unwrap_or_default()
                } else {
                    paths
                };
                let count = paths.len();
                for (ix, path) in paths.into_iter().enumerate() {
                    if cancel.load(Ordering::Acquire) {
                        anyhow::bail!("file_cancelled");
                    }
                    let sender = core.clone();
                    let target = peer.clone();
                    let stop = cancel.clone();
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    this.update(cx, |service, cx| {
                        service.status = t!(
                            "lan.files.sending",
                            name = name.clone(),
                            index = ix + 1,
                            count = count
                        )
                        .to_string();
                        cx.notify();
                    })?;
                    cx.background_spawn(async move { sender.send_file(&target, &path, &stop) })
                        .await?;
                }
                Ok(count)
            }
            .await;
            let _ = this.update(cx, |service, cx| {
                service.file_task = None;
                service.status = match result {
                    Ok(0) => t!("lan.ready").to_string(),
                    Ok(count) => t!("lan.files.sent", count = count).to_string(),
                    Err(error) => error_text(&error),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn answer_file(
        &mut self,
        core: Arc<Core>,
        token: u64,
        accept: bool,
        cx: &mut Context<Self>,
    ) {
        if !accept || !core.is_active() || self.choosing_folder {
            let _ = core.answer_file(token, None);
            return;
        }
        if !core.file_offers().iter().any(|offer| offer.token == token) {
            return;
        }
        self.choosing_folder = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("lan.files.accept")),
        });
        cx.spawn(async move |this, cx| {
            let chosen = picker.await;
            let _ = this.update(cx, |service, cx| {
                service.choosing_folder = false;
                let folder = match chosen {
                    Ok(Ok(folder)) => folder.and_then(|mut paths| paths.pop()),
                    _ => {
                        service.status = t!("lan.files.failed").to_string();
                        None
                    }
                };
                if let Err(error) = core.answer_file(token, folder) {
                    service.status = error_text(&error);
                }
                cx.notify();
            });
        })
        .detach();
    }
}
