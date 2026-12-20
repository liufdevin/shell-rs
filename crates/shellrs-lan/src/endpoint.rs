//! Finding a paired peer again when its saved LAN address no longer works.
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Result, ensure};
use tokio::{net::TcpStream, task::JoinSet, time::timeout};

use crate::{
    Core, address,
    transport::{ClientHandler, Seen},
};

pub(super) type Connection = (
    russh::client::Handle<ClientHandler>,
    Arc<Mutex<Seen>>,
    SocketAddr,
);

pub(super) async fn handshake(
    core: &Core,
    endpoint: SocketAddr,
    expected: Option<&str>,
) -> Result<Connection> {
    ensure!(
        address::valid_stored_endpoint(endpoint) && address::is_lan(endpoint.ip()),
        "use a local network address"
    );
    ensure!(!core.is_blocked(endpoint.ip()), "blocked_by_device");
    dial(endpoint, expected.map(str::to_owned)).await
}

async fn dial(endpoint: SocketAddr, expected: Option<String>) -> Result<Connection> {
    let stream = timeout(Duration::from_secs(3), TcpStream::connect(endpoint))
        .await
        .map_err(std::io::Error::from)??;
    stream.set_nodelay(true)?;
    let seen = Arc::new(Mutex::new(Seen::default()));
    let config = Arc::new(russh::client::Config {
        nodelay: true,
        inactivity_timeout: Some(Duration::from_secs(150)),
        keepalive_interval: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    let handler = ClientHandler {
        expected,
        seen: seen.clone(),
    };
    let session = timeout(
        Duration::from_secs(5),
        russh::client::connect_stream(config, stream, handler),
    )
    .await??;
    Ok((session, seen, endpoint))
}

/// Finish key exchange before selecting a route. An unrelated SSH server
/// answering first on a recycled address cannot win the race.
async fn try_routes(
    core: &Core,
    peer: &str,
    routes: &[SocketAddr],
    stagger: Duration,
) -> Result<Connection> {
    let mut error = None;
    for group in routes.chunks(4) {
        let mut attempts = JoinSet::new();
        for (index, &route) in group.iter().enumerate() {
            if address::valid_stored_endpoint(route)
                && address::is_lan(route.ip())
                && !core.is_blocked(route.ip())
            {
                let delay = if index == 0 { Duration::ZERO } else { stagger };
                let peer = peer.to_owned();
                attempts.spawn(async move {
                    tokio::time::sleep(delay).await;
                    dial(route, Some(peer)).await
                });
            }
        }
        while let Some(result) = attempts.join_next().await {
            match result? {
                Ok(connection) => return Ok(connection),
                Err(failure) if !failure.is::<std::io::Error>() => error = Some(failure),
                Err(_) => {}
            }
        }
    }
    Err(error.unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::NotConnected).into()))
}

pub(super) async fn connect_paired(
    core: &Core,
    peer: &str,
    saved: SocketAddr,
    cancelled: &AtomicBool,
) -> Result<Connection> {
    let mut tried = vec![saved];
    let mut fresh = |routes: Vec<SocketAddr>| -> Vec<SocketAddr> {
        routes
            .into_iter()
            .filter(|route| {
                if tried.contains(route) {
                    return false;
                }
                tried.push(*route);
                true
            })
            .collect()
    };
    // Race the saved address with cached IPv4 routes. A stale link-local IPv6
    // endpoint must not impose its TCP timeout before a usable route is tried.
    let mut known_routes = vec![saved];
    let mut cached = core.paired_ipv4(peer, saved.port());
    if saved.ip().is_loopback() {
        cached.retain(|route| route.ip().is_loopback());
    }
    known_routes.extend(fresh(cached));
    let known_error = match try_routes(core, peer, &known_routes, Duration::from_millis(250)).await
    {
        Ok(connection) => return Ok(connection),
        Err(error) => error,
    };
    // A loopback-only development instance must never broadcast or wake
    // real computers while recovering an isolated connection.
    if saved.ip().is_loopback() {
        return Err(known_error);
    }
    let identity = peer.to_owned();
    let discovered =
        tokio::task::spawn_blocking(move || crate::discovery::peer_endpoints(&identity)).await?;
    if let Ok(routes) = discovered {
        match try_routes(core, peer, &fresh(routes), Duration::from_millis(250)).await {
            Ok(connection) => return Ok(connection),
            Err(error) if !error.is::<std::io::Error>() => return Err(error),
            Err(_) => {}
        }
    }
    // An SSH handshake failure (including a changed key) is not evidence
    // that a machine needs waking.
    if !known_error.is::<std::io::Error>() {
        return Err(known_error);
    }
    crate::wake::retry(
        core,
        peer,
        cancelled,
        Duration::from_secs(45),
        || core.wake_peer(peer, saved),
        async || try_routes(core, peer, &tried, Duration::ZERO).await,
    )
    .await
}

impl Core {
    pub(super) fn remember_endpoint(
        &self,
        peer: &str,
        previous: SocketAddr,
        verified: SocketAddr,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let mut configuration = state.configuration.clone();
        let device = configuration
            .peers
            .get_mut(peer)
            .ok_or_else(|| anyhow::anyhow!("device is not paired"))?;
        if device.endpoint == previous {
            device.endpoint = verified;
            self.persist(&configuration)?;
            state.configuration = configuration;
        }
        Ok(())
    }
}
