//! One consent and one SSH channel per file. The sender never supplies a directory.
use std::{
    io::{Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail, ensure};
use russh::{ChannelId, ChannelMsg, server};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{Core, RemoteRequest, transport};

const MAX_SIZE: u64 = 2 * 1024 * 1024 * 1024;
const CONSENT: Duration = Duration::from_secs(120);
const IDLE: Duration = Duration::from_secs(30);

fn validate(name: &str, size: u64) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            n.chars().count() == 1
                && n.contains(|c: char| c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
        })
    });
    ensure!(
        !name.is_empty()
            && name.len() <= 255
            && name.trim() == name
            && !name.ends_with('.')
            && !reserved
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(|c| c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            && size <= MAX_SIZE,
        "invalid_file_offer"
    );
    Ok(())
}

#[derive(Clone)]
#[non_exhaustive]
pub struct FileOffer {
    pub token: u64,
    pub sender: String,
    pub source: IpAddr,
    pub name: String,
    pub size: u64,
}

pub(super) struct Incoming {
    pub(super) peer: String,
    pub(super) source: IpAddr,
    offer: FileOffer,
    decision: Option<oneshot::Sender<Option<PathBuf>>>,
}

pub(super) struct IncomingRequest {
    pub peer: String,
    pub source: IpAddr,
    pub name: String,
    pub size: u64,
    pub cancel: Arc<AtomicBool>,
}

pub(super) struct FileInput {
    ready: Arc<AtomicBool>,
    sender: mpsc::Sender<Option<Vec<u8>>>,
}

pub(super) struct FileStream {
    ready: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Option<Vec<u8>>>,
}

pub(super) fn file_channel() -> (FileInput, FileStream) {
    let ready = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::channel(16);
    (
        FileInput {
            ready: ready.clone(),
            sender,
        },
        FileStream { ready, receiver },
    )
}

impl FileInput {
    pub(super) async fn send(&self, bytes: Option<&[u8]>) -> bool {
        self.ready.load(Ordering::Acquire)
            && bytes.is_none_or(|data| data.len() <= 128 * 1024)
            && matches!(
                timeout(
                    Duration::from_secs(3),
                    self.sender.send(bytes.map(<[u8]>::to_vec))
                )
                .await,
                Ok(Ok(()))
            )
    }
}

impl Core {
    pub fn take_file_result(&self) -> Option<Result<String>> {
        self.state.lock().unwrap().file_results.pop_front()
    }

    pub fn file_offers(&self) -> Vec<FileOffer> {
        self.state
            .lock()
            .unwrap()
            .transfers
            .values()
            .filter(|item| item.decision.is_some())
            .map(|item| item.offer.clone())
            .collect()
    }

    /// Only a local decision can supply this destination. None rejects the offer.
    pub fn answer_file(&self, token: u64, directory: Option<PathBuf>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let decision = state
            .transfers
            .get_mut(&token)
            .and_then(|item| item.decision.take())
            .ok_or_else(|| anyhow!("file_offer_expired"))?;
        decision
            .send(directory)
            .map_err(|_| anyhow!("file_offer_expired"))
    }

    pub fn send_file(&self, peer: &str, path: &Path, cancelled: &AtomicBool) -> Result<()> {
        let device = self
            .state
            .lock()
            .unwrap()
            .configuration
            .peers
            .get(peer)
            .cloned()
            .ok_or_else(|| anyhow!("device_not_authorized"))?;
        ensure!(
            self.is_active() && !cancelled.load(Ordering::Acquire),
            "file_cancelled"
        );
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("invalid_file_offer"))?;
        ensure!(path.symlink_metadata()?.is_file(), "invalid_file_offer");
        let mut file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "invalid_file_offer");
        let size = metadata.len();
        validate(name, size)?;
        let request = RemoteRequest::OfferFile {
            name: name.into(),
            size,
        };
        transport::runtime()?.block_on(async {
            let transport::Connection {
                session,
                accepted,
                endpoint,
                ..
            } = transport::connect(
                self,
                device.endpoint,
                Some(peer.to_owned()),
                "trusted",
                None,
                cancelled,
                true,
            )
            .await?;
            let check = || -> Result<()> {
                ensure!(
                    self.is_active()
                        && self.has_peer(peer)
                        && !self.is_blocked(endpoint.ip())
                        && !cancelled.load(Ordering::Acquire),
                    "file_cancelled"
                );
                Ok(())
            };
            check()?;
            ensure!(accepted, "device_not_authorized");
            let mut channel =
                timeout(Duration::from_secs(5), session.channel_open_session()).await??;
            channel.exec(true, serde_json::to_vec(&request)?).await?;
            let mut sent = false;
            let mut deadline = Instant::now() + CONSENT + Duration::from_secs(5);
            loop {
                check()?;
                ensure!(Instant::now() < deadline, "file_offer_expired");
                let Ok(message) = timeout(Duration::from_millis(100), channel.wait()).await else {
                    continue;
                };
                match message {
                    Some(ChannelMsg::ExtendedData { ext: 3, data })
                        if !sent && data.as_ref() == b"ready" =>
                    {
                        let mut left = size;
                        let mut buffer = [0; 32 * 1024];
                        while left > 0 {
                            check()?;
                            let count = buffer.len().min(left as usize);
                            file.read_exact(&mut buffer[..count])?;
                            timeout(IDLE, channel.data(&buffer[..count])).await??;
                            left -= count as u64;
                        }
                        check()?;
                        channel.eof().await?;
                        sent = true;
                        deadline = Instant::now() + IDLE;
                    }
                    Some(ChannelMsg::ExtendedData { ext: 2, data }) if data.len() <= 4096 => {
                        bail!("{}", String::from_utf8_lossy(&data))
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: 0 }) if sent => return Ok(()),
                    Some(
                        ChannelMsg::Success | ChannelMsg::WindowAdjusted { .. } | ChannelMsg::Eof,
                    ) => {}
                    _ => bail!("file_transfer_failed"),
                }
            }
        })
    }
}

struct Registration {
    core: Arc<Core>,
    token: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.core
            .state
            .lock()
            .unwrap()
            .transfers
            .remove(&self.token);
    }
}

struct Destination {
    name: String,
    size: u64,
    cancel: Arc<AtomicBool>,
    folder: PathBuf,
}

pub(super) async fn receive(
    core: Arc<Core>,
    request: IncomingRequest,
    stream: FileStream,
    channel: ChannelId,
    handle: &server::Handle,
) -> Result<()> {
    let IncomingRequest {
        peer,
        source,
        name,
        size,
        cancel,
    } = request;
    validate(&name, size)?;
    let token = rand::random();
    let (decision, mut answer) = oneshot::channel();
    {
        let mut state = core.state.lock().unwrap();
        ensure!(
            core.is_active() && !state.configuration.blocked_ips.contains(&source),
            "device_not_authorized"
        );
        let grant = state
            .configuration
            .grants
            .get(&peer)
            .ok_or_else(|| anyhow!("device_not_authorized"))?;
        ensure!(
            state.transfers.len() < 4
                && !state.transfers.contains_key(&token)
                && !state.transfers.values().any(|item| item.peer == peer),
            "file_busy"
        );
        let offer = FileOffer {
            token,
            sender: grant.name.clone(),
            source,
            name: name.clone(),
            size,
        };
        state.transfers.insert(
            token,
            Incoming {
                peer,
                source,
                offer,
                decision: Some(decision),
            },
        );
    }
    let registration = Registration {
        core: core.clone(),
        token,
    };
    let deadline = Instant::now() + CONSENT;
    let folder = loop {
        ensure!(
            !cancel.load(Ordering::Acquire) && Instant::now() < deadline,
            "file_offer_expired"
        );
        if let Ok(decision) = timeout(Duration::from_millis(100), &mut answer).await {
            break decision
                .ok()
                .flatten()
                .ok_or_else(|| anyhow!("file_refused"))?;
        }
    };
    let result = save(
        core.clone(),
        Destination {
            name: name.clone(),
            size,
            cancel,
            folder,
        },
        registration,
        stream,
        channel,
        handle,
    )
    .await;
    {
        let mut state = core.state.lock().unwrap();
        if state.file_results.len() >= 16 {
            state.file_results.pop_front();
        }
        state.file_results.push_back(match &result {
            Ok(()) => Ok(name),
            Err(error) => Err(anyhow!("{error}")),
        });
    }
    result?;
    handle
        .exit_status_request(channel, 0)
        .await
        .map_err(|_| anyhow!("file_cancelled"))
}

async fn save(
    core: Arc<Core>,
    file: Destination,
    registration: Registration,
    mut stream: FileStream,
    channel: ChannelId,
    handle: &server::Handle,
) -> Result<()> {
    let token = registration.token;
    let Destination {
        name,
        size,
        cancel,
        folder,
    } = file;
    let _usage = core.keep_awake()?;
    // Blocking disk I/O runs outside the SSH event loop. A bounded queue
    // provides backpressure while the writer checks for revocation, even at idle.
    let handle = handle.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let _registration = registration;
        let check = || -> Result<()> {
            ensure!(
                core.is_active()
                    && !cancel.load(Ordering::Acquire)
                    && core.state.lock().unwrap().transfers.contains_key(&token),
                "file_cancelled"
            );
            Ok(())
        };
        check()?;
        ensure!(
            folder.is_absolute() && folder.symlink_metadata()?.is_dir(),
            "invalid_file_destination"
        );
        let folder = folder.canonicalize()?;
        let destination = folder.join(name);
        ensure!(!destination.try_exists()?, "file_exists");
        let mut file = tempfile::NamedTempFile::new_in(&folder)?;
        let runtime = tokio::runtime::Handle::current();
        stream.ready.store(true, Ordering::Release);
        runtime
            .block_on(handle.extended_data(channel, 3, b"ready".to_vec()))
            .map_err(|_| anyhow!("file_cancelled"))?;
        let mut remaining = size;
        let mut last = Instant::now();
        loop {
            check()?;
            ensure!(last.elapsed() < IDLE, "file_cancelled");
            let Ok(frame) = runtime.block_on(async {
                timeout(Duration::from_millis(100), stream.receiver.recv()).await
            }) else {
                continue;
            };
            let Some(data) = frame.ok_or_else(|| anyhow!("file_cancelled"))? else {
                break;
            };
            ensure!(
                !data.is_empty() && data.len() as u64 <= remaining,
                "invalid_file_offer"
            );
            file.write_all(&data)?;
            remaining -= data.len() as u64;
            last = Instant::now();
        }
        ensure!(remaining == 0, "file_transfer_failed");
        file.as_file().sync_all()?;
        // Serialize final publication with grant removal, even for fast re-grants.
        let state = core.state.lock().unwrap();
        ensure!(
            state.transfers.contains_key(&token)
                && core.is_active()
                && !cancel.load(Ordering::Acquire),
            "file_cancelled"
        );
        file.persist_noclobber(destination)
            .map_err(|_| anyhow!("file_save_failed"))?;
        drop(state);
        Ok(())
    })
    .await?
}

#[test]
fn collaboration_files_reject_paths_devices_and_deceptive_names() {
    for name in [
        "",
        ".",
        "..",
        "x/../a",
        "a\\b",
        "C:test",
        "NUL",
        "con.log",
        "COM2.txt",
        "LPT¹",
        "x.",
        "x ",
        "a\nb",
        "a\u{202e}doc",
    ] {
        assert!(validate(name, 0).is_err(), "{name:?}");
    }
    assert!(validate("empty.txt", 0).is_ok());
    assert!(validate("huge", MAX_SIZE + 1).is_err());
}
