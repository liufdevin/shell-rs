//! Discovery replies are hints. Only a pinned SSH connection and an accepted
//! pairing status can mark a saved computer online or change its address.
use std::{collections::BTreeSet, sync::atomic::AtomicBool, time::Duration};

use anyhow::{Result, ensure};

use crate::{Core, Device, RemoteRequest, transport};

#[derive(Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Presence {
    pub nearby: Vec<Device>,
    pub online: BTreeSet<String>,
}

impl Core {
    pub fn is_pinned(&self, peer: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .configuration
            .pinned
            .contains(peer)
    }

    pub fn set_pinned(&self, peer: &str, pinned: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let mut config = state.configuration.clone();
        ensure!(config.peers.contains_key(peer), "device_not_authorized");
        if pinned {
            config.pinned.insert(peer.to_owned());
        } else {
            config.pinned.remove(peer);
        }
        self.persist(&config)?;
        state.configuration = config;
        Ok(())
    }

    /// Poll saved addresses even for hidden peers. Status never activates Wake-on-LAN.
    pub fn refresh_presence(&self, mut replies: Vec<Device>) -> Result<Presence> {
        ensure!(self.is_active(), "device_stream_cancelled");
        replies.retain(|device| device.id != self.id() && !self.is_blocked(device.endpoint.ip()));
        let peers = self.peers();
        let mut online = BTreeSet::new();
        for batch in peers.chunks(4) {
            std::thread::scope(|scope| -> Result<()> {
                let mut checks = Vec::new();
                for saved in batch {
                    let hint = replies.iter().find(|item| item.id == saved.id);
                    checks.push(scope.spawn(move || self.check_presence(saved, hint)));
                }
                for (saved, check) in batch.iter().zip(checks) {
                    if check
                        .join()
                        .map_err(|_| anyhow::anyhow!("presence_check_failed"))??
                    {
                        online.insert(saved.id.clone());
                    }
                }
                Ok(())
            })?;
        }
        replies.retain(|device| !self.has_peer(&device.id));
        replies.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(Presence {
            nearby: replies,
            online,
        })
    }

    fn check_presence(&self, saved: &Device, hint: Option<&Device>) -> Result<bool> {
        let runtime = transport::runtime()?;
        for route in
            std::iter::once(saved).chain(hint.filter(|item| item.endpoint != saved.endpoint))
        {
            if !self.is_active()
                || !self.has_peer(&saved.id)
                || self.is_blocked(route.endpoint.ip())
                || (saved.endpoint.ip().is_loopback() && !route.endpoint.ip().is_loopback())
            {
                return Ok(false);
            }
            let result = runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(4),
                    transport::request_async(
                        self,
                        route,
                        false,
                        RemoteRequest::Status,
                        &AtomicBool::new(false),
                        &mut |_, _| Ok(()),
                    ),
                )
                .await
            });
            if let Ok(Ok(response)) = result {
                if response.status != "accepted" || !self.is_active() || !self.has_peer(&saved.id) {
                    return Ok(false);
                }
                if saved.endpoint != route.endpoint {
                    self.remember_endpoint(&saved.id, saved.endpoint, route.endpoint)?;
                }
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Core {
    /// Wait for a saved, authenticated endpoint to return. Automatic discovery
    /// may have replaced the address in the meantime. Never wake a sleeping peer.
    pub fn wait_for_peer(&self, peer: &str, cancelled: &AtomicBool) -> Result<()> {
        use std::sync::atomic::Ordering;
        transport::runtime()?.block_on(async {
            let wait = async {
                for seconds in [1, 2, 4, 8, 8, 8, 8] {
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    let device = self.state.lock().unwrap().configuration.peers.get(peer)
                        .cloned().ok_or_else(|| anyhow::anyhow!("device_not_authorized"))?;
                    ensure!(!self.is_blocked(device.endpoint.ip()), "blocked_by_device");
                    let status = tokio::time::timeout(Duration::from_secs(4), transport::request_async(
                        self, &device, false, RemoteRequest::Status, cancelled, &mut |_, _| Ok(())
                    )).await;
                    if let Ok(Ok(response)) = status {
                        ensure!(response.status == "accepted", "device_not_authorized");
                        return Ok(());
                    }
                }
                anyhow::bail!("device_connection_lost")
            };
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(45), wait) =>
                    result.map_err(|_| anyhow::anyhow!("device_connection_lost"))?,
                () = async {
                    while !cancelled.load(Ordering::Acquire) && self.is_active() && self.has_peer(peer) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                } => anyhow::bail!("device_stream_cancelled"),
            }
        })
    }
}
