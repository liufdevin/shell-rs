use anyhow::{Result, bail, ensure};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

fn default_auto_login() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Server {
    pub id: String,
    pub name: String,
    pub url: String,
    pub username: String,
    #[serde(default = "default_auto_login")]
    pub auto_login: bool,
}

impl Server {
    pub fn new(name: String, url: String, username: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            url,
            username,
            auto_login: true,
        }
    }
    pub fn validate(&self) -> Result<()> {
        uuid::Uuid::parse_str(&self.id)?;
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 128,
            "invalid_server"
        );
        ensure!(
            !self.username.trim().is_empty() && self.username.len() <= 256,
            "invalid_server"
        );
        server_url(&self.url)?;
        Ok(())
    }
}

/// A standalone debug-screen device saved locally (its debug key lives only in
/// the OS keychain, never in settings).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SavedDebugDevice {
    pub id: String,
    pub name: String,
    pub url: String,
    pub device_id: String,
}

impl SavedDebugDevice {
    pub fn new(name: String, url: String, device_id: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            url,
            device_id,
        }
    }

    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.device_id
        } else {
            &self.name
        }
    }

    pub fn validate(&self) -> Result<()> {
        uuid::Uuid::parse_str(&self.id)?;
        ensure!(self.name.len() <= 128, "invalid_server");
        ensure!(
            !self.device_id.trim().is_empty() && self.device_id.len() <= 64,
            "invalid_params"
        );
        server_url(&self.url)?;
        Ok(())
    }
}

pub(super) fn server_url(text: &str) -> Result<String> {
    let url = Url::parse(text).map_err(|_| anyhow::anyhow!("invalid_server"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
            && url.host_str().is_some(),
        "invalid_server"
    );
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "https_required"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub(super) fn null_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn device_enabled<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Boolean(bool),
        Integer(u8),
    }
    match Flag::deserialize(deserializer)? {
        Flag::Boolean(value) => Ok(value),
        Flag::Integer(0) => Ok(false),
        Flag::Integer(1) => Ok(true),
        Flag::Integer(_) => Err(serde::de::Error::custom("expected boolean or 0/1")),
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Device {
    pub device_id: String,
    #[serde(default, deserialize_with = "null_string")]
    pub display_name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub customer_name: String,
    #[serde(default)]
    pub virtual_ip: Option<Ipv4Addr>,
    #[serde(default, deserialize_with = "null_string")]
    pub status: String,
    #[serde(default, deserialize_with = "device_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub network_id: String,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(skip)]
    lease_deadline: Option<Instant>,
}

impl Device {
    pub(super) fn anchor_lease(&mut self, server_now_ms: u64, received_at: Instant) {
        let remaining_ms = self
            .expires_at
            .saturating_sub(server_now_ms)
            .min(365 * 24 * 60 * 60 * 1000);
        self.lease_deadline = received_at.checked_add(Duration::from_millis(remaining_ms));
    }

    pub fn lease_valid(&self) -> bool {
        if !self.enabled || self.virtual_ip.is_none() {
            return false;
        }
        if let Some(deadline) = self.lease_deadline {
            return Instant::now() < deadline;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_millis() as u64)
            .unwrap_or(u64::MAX);
        self.expires_at > now
    }

    /// Whether the remote screen service reports this device as currently online.
    pub fn screen_online(&self) -> bool {
        !self.status.is_empty() && !self.status.eq_ignore_ascii_case("offline")
    }

    /// Whether either remote screen or SSH is currently online/available.
    pub fn is_online(&self) -> bool {
        self.screen_online() || self.lease_valid()
    }

    pub fn label(&self) -> &str {
        if !self.display_name.is_empty() {
            &self.display_name
        } else if !self.name.is_empty() {
            &self.name
        } else {
            &self.device_id
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Network {
    pub network_id: String,
    pub name: String,
    pub subnet: String,
    pub enabled: bool,
    #[serde(default)]
    pub device_count: usize,
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Catalog {
    pub name: String,
    pub username: String,
    pub role: String,
    pub devices: Vec<Device>,
    pub networks: Vec<Network>,
}

#[derive(Clone)]
pub(super) struct Account {
    pub server: Server,
    token: Zeroizing<String>,
    pub catalog: Catalog,
    client: Client,
}

impl Account {
    pub fn login(server: Server, password: &str) -> Result<Self> {
        server.validate()?;
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(8))
            .build()?;
        let mut account = Self {
            server,
            token: Zeroizing::new(String::new()),
            catalog: Catalog::default(),
            client,
        };
        let value = account.request(
            "/api/auth/login",
            Some(serde_json::json!({
                "username": account.server.username, "password": password
            })),
        )?;
        account.token = Zeroizing::new(
            value["token"]
                .as_str()
                .filter(|token| !token.is_empty() && token.len() <= 16384)
                .ok_or_else(|| anyhow::anyhow!("invalid_response"))?
                .to_owned(),
        );
        account.catalog.name = value["name"]
            .as_str()
            .unwrap_or(&account.server.username)
            .to_owned();
        account.catalog.username = value["username"]
            .as_str()
            .unwrap_or(&account.server.username)
            .to_owned();
        account.catalog.role = value["role"].as_str().unwrap_or_default().to_owned();
        if let Err(error) = account.refresh(true) {
            let _ = account.logout();
            return Err(error);
        }
        Ok(account)
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn request(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.request_timeout(path, body, Duration::from_secs(20))
    }

    pub fn request_timeout(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        self.request_with_server_time(path, body, timeout)
            .map(|(value, _)| value)
    }

    fn request_with_server_time(
        &self,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<(serde_json::Value, Option<u64>)> {
        let url = format!("{}{path}", server_url(&self.server.url)?);
        let mut request = if body.is_some() {
            self.client.post(url)
        } else {
            self.client.get(url)
        };
        request = request
            .timeout(timeout)
            .header("X-Baijie-Request", "1")
            .header("X-Baijie-Client", "native");
        if !self.token.is_empty() {
            request = request.bearer_auth(self.token.as_str());
        }
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(&body)?);
        }
        let response = request
            .send()
            .map_err(|_| anyhow::anyhow!("server_unreachable"))?;
        let status = response.status();
        let server_now_ms = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_http_date_ms);
        let bytes = {
            use std::io::Read as _;
            let mut bytes = Vec::new();
            response.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            Zeroizing::new(bytes)
        };
        ensure!(bytes.len() <= 4 * 1024 * 1024, "invalid_response");
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid_response"))?;
        if !status.is_success() {
            let code = value["error"].as_str().unwrap_or("request_failed");
            if [
                "busy",
                "client_in_use",
                "client_acl_not_configured",
                "client_address_pool_exhausted",
                "network_disabled",
                "no_authorized_devices",
                "not_configured",
                "not_ready",
            ]
            .contains(&code)
            {
                bail!("{code}");
            }
            bail!("http_{}", status.as_u16());
        }
        Ok((value, server_now_ms))
    }

    pub fn refresh(&mut self, online_only: bool) -> Result<()> {
        let mut devices: Vec<Device> = Vec::new();
        let mut index_by_id: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut addresses = HashSet::new();

        // 1. Fetch screen-capable devices via `/api/devices` (does not require SSH).
        // Older servers or mock endpoints that do not expose `/api/devices` return 404/405
        // and fall through to `/api/client/ssh/devices`.
        let mut screen_endpoint_ok = false;
        let mut offset = 0usize;
        loop {
            let query = if online_only {
                format!("/api/devices?online=1&limit=100&offset={offset}")
            } else {
                format!("/api/devices?limit=100&offset={offset}")
            };
            match self.request_with_server_time(&query, None, Duration::from_secs(20)) {
                Ok((page, _)) => {
                    screen_endpoint_ok = true;
                    let total = page["total"]
                        .as_u64()
                        .filter(|total| *total <= 10000)
                        .ok_or_else(|| anyhow::anyhow!("invalid_response"))?
                        as usize;
                    let rows: Vec<Device> = serde_json::from_value(page["devices"].clone())
                        .map_err(|_| anyhow::anyhow!("invalid_device_response"))?;
                    ensure!(
                        rows.len() <= 100 && (!rows.is_empty() || offset >= total),
                        "invalid_response"
                    );
                    offset += rows.len();
                    for mut device in rows {
                        device.device_id.make_ascii_lowercase();
                        ensure!(
                            !device.device_id.is_empty() && device.device_id.len() <= 256,
                            "invalid_response"
                        );
                        // `/api/devices` only reports screen presence and static metadata,
                        // never an active SSH lease. Clear SSH lease fields until step 2
                        // confirms them from `/api/client/ssh/devices`.
                        device.virtual_ip = None;
                        device.network_id.clear();
                        device.enabled = false;
                        device.expires_at = 0;
                        device.lease_deadline = None;
                        if !index_by_id.contains_key(&device.device_id) {
                            index_by_id.insert(device.device_id.clone(), devices.len());
                            devices.push(device);
                        }
                    }
                    if offset >= total {
                        break;
                    }
                    ensure!(offset <= 10000, "invalid_response");
                }
                Err(error)
                    if offset == 0
                        && matches!(error.to_string().as_str(), "http_404" | "http_405") =>
                {
                    break;
                }
                Err(error) => return Err(error),
            }
        }

        // 2. Fetch SSH-authorized devices and merge their virtual IP / lease info.
        // If `/api/devices` already succeeded and the account/server does not expose SSH,
        // degrade gracefully instead of failing the whole refresh.
        let mut ssh_offset = 0usize;
        loop {
            let (page, server_now_ms) = match self.request_with_server_time(
                &format!("/api/client/ssh/devices?limit=100&offset={ssh_offset}"),
                None,
                Duration::from_secs(20),
            ) {
                Ok(result) => result,
                Err(error)
                    if screen_endpoint_ok
                        && ssh_offset == 0
                        && is_ssh_unavailable_error(&error.to_string()) =>
                {
                    tracing::warn!(
                        %error,
                        "SSH device catalog unavailable; showing screen catalog only"
                    );
                    break;
                }
                Err(error) => return Err(error),
            };
            let received_at = Instant::now();
            let total = page["total"]
                .as_u64()
                .filter(|total| *total <= 10000)
                .ok_or_else(|| anyhow::anyhow!("invalid_response"))?
                as usize;
            let rows: Vec<Device> = serde_json::from_value(page["devices"].clone())
                .map_err(|_| anyhow::anyhow!("invalid_device_response"))?;
            ensure!(
                rows.len() <= 100 && (!rows.is_empty() || ssh_offset >= total),
                "invalid_response"
            );
            ssh_offset += rows.len();
            for mut device in rows {
                device.device_id.make_ascii_lowercase();
                ensure!(
                    !device.device_id.is_empty() && device.device_id.len() <= 256,
                    "invalid_response"
                );
                uuid::Uuid::parse_str(&device.network_id)
                    .map_err(|_| anyhow::anyhow!("invalid_device_response"))?;
                if let Some(server_now) = server_now_ms {
                    device.anchor_lease(server_now, received_at);
                }
                if device.lease_valid() {
                    ensure!(
                        addresses.insert((device.network_id.clone(), device.virtual_ip.unwrap())),
                        "invalid_device_response"
                    );
                    if let Some(&existing_ix) = index_by_id.get(&device.device_id) {
                        let existing = &mut devices[existing_ix];
                        existing.virtual_ip = device.virtual_ip;
                        existing.network_id = device.network_id;
                        existing.enabled = device.enabled;
                        existing.expires_at = device.expires_at;
                        existing.lease_deadline = device.lease_deadline;
                        if existing.display_name.is_empty() {
                            existing.display_name = device.display_name;
                        }
                        if existing.name.is_empty() {
                            existing.name = device.name;
                        }
                        if existing.customer_name.is_empty() {
                            existing.customer_name = device.customer_name;
                        }
                    } else {
                        // `/api/client/ssh/devices` hardcodes `"status": "online"` to indicate
                        // SSH presence, never remote screen mirroring. Clear it so SSH-only
                        // devices are not misclassified as screen-online.
                        device.status.clear();
                        index_by_id.insert(device.device_id.clone(), devices.len());
                        devices.push(device);
                    }
                }
            }
            if ssh_offset >= total {
                break;
            }
            ensure!(ssh_offset <= 10000, "invalid_response");
        }

        let networks = match self.request("/api/client/ssh/networks", None) {
            Ok(value) => {
                let networks: Vec<Network> = serde_json::from_value(value["networks"].clone())
                    .map_err(|_| anyhow::anyhow!("invalid_network_response"))?;
                ensure!(networks.len() <= 1000, "invalid_response");
                for network in &networks {
                    uuid::Uuid::parse_str(&network.network_id)
                        .map_err(|_| anyhow::anyhow!("invalid_response"))?;
                }
                networks
            }
            Err(error) if screen_endpoint_ok && is_ssh_unavailable_error(&error.to_string()) => {
                tracing::warn!(
                    %error,
                    "SSH network catalog unavailable; continuing without SSH networks"
                );
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        self.catalog.devices = devices;
        self.catalog.networks = networks;
        Ok(())
    }

    pub fn logout(&self) -> Result<()> {
        self.request("/api/auth/logout", Some(serde_json::json!({})))?;
        Ok(())
    }

    pub fn resolve_screen(
        &self,
        device_id: &str,
        device_name: &str,
    ) -> Result<super::RemoteScreenSession> {
        let base = server_url(&self.server.url)?;
        // Request the maximum server-supported link lifetime (1 hour) so
        // in-session WebSocket reconnects triggered by quality scaling or
        // fallback relay switching do not fail with an expired access token.
        let body = serde_json::json!({ "deviceId": device_id, "expiresIn": 3600 });
        match self.request("/api/client/view-links", Some(body.clone())) {
            Ok(value) => {
                let url = screen_url_from_link_response(&base, device_id, &value)?;
                return Ok(super::RemoteScreenSession {
                    server_id: self.server.id.clone(),
                    device_id: device_id.to_owned(),
                    device_name: device_name.to_owned(),
                    url,
                    fallback_bearer: None,
                });
            }
            // Older baijie-remote servers reject unknown POST routes with 405
            // (Method Not Allowed) or 404 before `/api/client/view-links` existed.
            Err(error) if matches!(error.to_string().as_str(), "http_404" | "http_405") => {}
            Err(error) => return Err(error),
        }
        // Fallback for older baijie-remote servers before `/api/client/view-links`:
        // platform admins can use `/api/platform/access-links`, and regular customers
        // verify access with `/api/view-tickets` and bootstrap the WebView session.
        if matches!(self.catalog.role.as_str(), "admin" | "platform")
            && let Ok(value) = self.request("/api/platform/access-links", Some(body))
            && let Ok(url) = screen_url_from_link_response(&base, device_id, &value)
        {
            return Ok(super::RemoteScreenSession {
                server_id: self.server.id.clone(),
                device_id: device_id.to_owned(),
                device_name: device_name.to_owned(),
                url,
                fallback_bearer: None,
            });
        }
        let _ = self.request(
            "/api/view-tickets",
            Some(serde_json::json!({ "deviceId": device_id })),
        )?;
        Ok(super::RemoteScreenSession {
            server_id: self.server.id.clone(),
            device_id: device_id.to_owned(),
            device_name: device_name.to_owned(),
            url: format!("{base}/"),
            fallback_bearer: Some(self.token.as_str().to_owned()),
        })
    }
}

fn parse_http_date_ms(header: &str) -> Option<u64> {
    let parsed = chrono::DateTime::parse_from_rfc2822(header.trim()).ok()?;
    u64::try_from(parsed.timestamp_millis()).ok()
}

fn is_ssh_unavailable_error(code: &str) -> bool {
    matches!(
        code,
        "http_403"
            | "http_404"
            | "http_405"
            | "not_configured"
            | "no_authorized_devices"
            | "network_disabled"
    )
}

fn screen_url_from_link_response(
    base: &str,
    device_id: &str,
    value: &serde_json::Value,
) -> Result<String> {
    // Prefer the canonical `url` returned by the server (`publicBaseUrl`),
    // because `/ws/browser` enforces `Origin == publicOrigin`. Clients configured
    // with a legacy alias or port (e.g. `test.szbaijie.com:8180` -> `rc.szbaijie.com`)
    // would otherwise be rejected with HTTP 403 on WebSocket upgrade.
    if let Some(raw_url) = value["url"].as_str().filter(|url| !url.is_empty()) {
        let target_url = if raw_url.starts_with('/') {
            format!("{base}{raw_url}")
        } else {
            raw_url.to_owned()
        };
        validate_screen_target_url(base, &target_url, Some(device_id))?;
        return Ok(target_url);
    }
    if let Some(access) = value["access"].as_str().filter(|token| !token.is_empty()) {
        return Ok(format!("{base}/#device={device_id}&access={access}"));
    }
    bail!("invalid_response")
}

fn validate_screen_target_url(
    base: &str,
    target: &str,
    expected_device_id: Option<&str>,
) -> Result<()> {
    let parsed_base = Url::parse(base).map_err(|_| anyhow::anyhow!("invalid_server"))?;
    let parsed_target = Url::parse(target).map_err(|_| anyhow::anyhow!("invalid_response"))?;
    ensure!(
        parsed_target.username().is_empty() && parsed_target.password().is_none(),
        "invalid_response"
    );
    let target_host = parsed_target
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("invalid_response"))?;
    let base_host = parsed_base
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("invalid_server"))?;
    let target_loopback = is_loopback_host(target_host);
    ensure!(
        parsed_target.scheme() == "https" || (parsed_target.scheme() == "http" && target_loopback),
        "invalid_response"
    );
    if parsed_base.scheme() == "https" {
        ensure!(parsed_target.scheme() == "https", "invalid_response");
    }
    ensure!(
        parsed_target.origin() == parsed_base.origin() || hosts_share_site(base_host, target_host),
        "invalid_response"
    );
    if let Some(expected_id) = expected_device_id {
        let fragment = parsed_target
            .fragment()
            .ok_or_else(|| anyhow::anyhow!("invalid_response"))?;
        let mut device_param = None;
        let mut access_param = None;
        for part in fragment.split('&') {
            if let Some((key, val)) = part.split_once('=') {
                match key {
                    "device" => device_param = Some(val),
                    "access" => access_param = Some(val),
                    _ => {}
                }
            }
        }
        ensure!(
            device_param.is_some_and(|id| id.eq_ignore_ascii_case(expected_id))
                && access_param.is_some_and(|token| !token.is_empty()),
            "invalid_response"
        );
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Returns true when two hosts belong to the same site (identical host regardless
/// of port, or subdomains under the same registrable domain such as
/// `test.szbaijie.com` and `rc.szbaijie.com`). IP literals and `localhost`
/// require an exact host match.
fn hosts_share_site(base_host: &str, target_host: &str) -> bool {
    if base_host.eq_ignore_ascii_case(target_host) {
        return true;
    }
    let is_ip_or_local = |host: &str| {
        host.eq_ignore_ascii_case("localhost")
            || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
    };
    if is_ip_or_local(base_host) || is_ip_or_local(target_host) {
        return false;
    }
    let registrable = |host: &str| -> Option<String> {
        let labels: Vec<&str> = host
            .trim_end_matches('.')
            .split('.')
            .filter(|label| !label.is_empty())
            .collect();
        if labels.len() < 2 {
            return None;
        }
        let suffix2 = format!(
            "{}.{}",
            labels[labels.len() - 2].to_ascii_lowercase(),
            labels[labels.len() - 1].to_ascii_lowercase()
        );
        const TWO_PART_PUBLIC_SUFFIXES: &[&str] = &[
            "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn", "co.uk", "org.uk", "ac.uk", "co.jp",
            "ne.jp", "or.jp", "com.au", "net.au", "com.hk", "com.tw", "com.sg", "co.kr", "com.br",
        ];
        if TWO_PART_PUBLIC_SUFFIXES.contains(&suffix2.as_str()) {
            if labels.len() < 3 {
                return None;
            }
            Some(format!(
                "{}.{suffix2}",
                labels[labels.len() - 3].to_ascii_lowercase()
            ))
        } else {
            Some(suffix2)
        }
    };
    matches!((registrable(base_host), registrable(target_host)), (Some(a), Some(b)) if a == b)
}

fn anonymous_post(base: &str, path: &str, body: serde_json::Value) -> Result<serde_json::Value> {
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        .build()?;
    let response = client
        .post(format!("{base}{path}"))
        .header("X-Baijie-Request", "1")
        .header("X-Baijie-Client", "native")
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body)?)
        .send()
        .map_err(|_| anyhow::anyhow!("server_unreachable"))?;
    let status = response.status();
    let bytes = {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        response.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        Zeroizing::new(bytes)
    };
    ensure!(bytes.len() <= 1024 * 1024, "invalid_response");
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid_response"))?;
    if !status.is_success() {
        let code = value["error"].as_str().unwrap_or("request_failed");
        if [
            "debug_unavailable",
            "rate_limited",
            "busy",
            "conflict",
            "invalid_params",
            "https_required",
            "forbidden",
            "unavailable",
        ]
        .contains(&code)
        {
            bail!("{code}");
        }
        bail!("http_{}", status.as_u16());
    }
    Ok(value)
}

/// Exchange a device ID (8-character short ID or 32-character chip ID) and
/// temporary debug key for a standalone remote screen session.
pub fn connect_debug_screen(
    url: &str,
    device_id: &str,
    key: &str,
) -> Result<super::RemoteScreenSession> {
    let base = server_url(url)?;
    let device_id = device_id.trim();
    let key = key.trim();
    ensure!(
        !device_id.is_empty() && !key.is_empty() && device_id.len() <= 64 && key.len() <= 64,
        "invalid_params"
    );
    let value = anonymous_post(
        &base,
        "/api/debug/connect",
        serde_json::json!({ "deviceId": device_id, "key": key }),
    )?;
    let resolved_id = value["deviceId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 64)
        .ok_or_else(|| anyhow::anyhow!("invalid_response"))?
        .to_owned();
    let raw_url = value["url"]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid_response"))?;
    let target_url = if raw_url.starts_with('/') {
        format!("{base}{raw_url}")
    } else {
        raw_url.to_owned()
    };
    validate_screen_target_url(&base, &target_url, Some(&resolved_id))?;
    let display_name = value["shortId"]
        .as_str()
        .filter(|short| !short.is_empty())
        .map(format_short_id)
        .unwrap_or_else(|| resolved_id.clone());
    Ok(super::RemoteScreenSession {
        server_id: format!("debug:{base}"),
        device_id: resolved_id,
        device_name: display_name,
        url: target_url,
        fallback_bearer: None,
    })
}

fn format_short_id(short: &str) -> String {
    let clean: String = short
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    if clean.len() == 9 && clean.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}-{}-{}", &clean[..3], &clean[3..6], &clean[6..])
    } else if clean.len() == 8 {
        format!("{}-{}", &clean[..4], &clean[4..])
    } else {
        short.to_owned()
    }
}

/// Submit a customer account registration request to a `baijie-remote` server.
pub fn register_account(url: &str, name: &str, username: &str, password: &str) -> Result<String> {
    let base = server_url(url)?;
    let name = name.trim();
    let username = username.trim();
    ensure!(
        !name.is_empty() && name.len() <= 100 && !username.is_empty() && username.len() <= 64,
        "invalid_params"
    );
    ensure!(
        password.len() >= 8 && password.len() <= 128,
        "invalid_params"
    );
    let value = anonymous_post(
        &base,
        "/api/auth/register",
        serde_json::json!({
            "name": name,
            "username": username,
            "password": password,
        }),
    )?;
    ensure!(
        value["status"].as_str() == Some("pending"),
        "invalid_response"
    );
    Ok(username.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_devices_require_a_current_ip_and_unexpired_enabled_lease() {
        let mut device = Device {
            enabled: true,
            virtual_ip: Some("10.215.0.11".parse().unwrap()),
            expires_at: 4102444800000,
            ..Device::default()
        };
        assert!(device.lease_valid());
        device.expires_at = 1;
        assert!(!device.lease_valid());
        device.expires_at = 4102444800000;
        device.enabled = false;
        assert!(!device.lease_valid());
        device.enabled = true;
        device.virtual_ip = None;
        assert!(!device.lease_valid());
    }

    #[test]
    fn device_flags_accept_booleans_and_sqlite_zero_one_values() {
        for (flag, expected) in [("true", true), ("false", false), ("1", true), ("0", false)] {
            let device: Device =
                serde_json::from_str(&format!(r#"{{"deviceId":"board","enabled":{flag}}}"#))
                    .unwrap();
            assert_eq!(device.enabled, expected);
        }
        for flag in ["2", "-1", "null", r#""1""#] {
            assert!(
                serde_json::from_str::<Device>(&format!(
                    r#"{{"deviceId":"board","enabled":{flag}}}"#
                ))
                .is_err()
            );
        }
    }

    #[test]
    #[ignore = "requires explicitly provided test server credentials; reads catalogs and logs out"]
    fn live_server_login_reads_catalog_and_logs_out() {
        let server = Server::new(
            "test".into(),
            std::env::var("SHELLLF_REMOTE_TEST_URL").unwrap(),
            std::env::var("SHELLLF_REMOTE_TEST_USER").unwrap(),
        );
        let password = Zeroizing::new(std::env::var("SHELLLF_REMOTE_TEST_PASSWORD").unwrap());
        let account = Account::login(server, &password).unwrap();
        println!(
            "Login OK; {} devices, {} networks; no network started",
            account.catalog.devices.len(),
            account.catalog.networks.len()
        );
        account.logout().unwrap();
    }
    #[test]
    fn server_addresses_require_final_https_origins() {
        assert_eq!(
            server_url("https://example.test:8180/").unwrap(),
            "https://example.test:8180"
        );
        assert!(server_url("http://127.0.0.1:1234").is_ok());
        for url in [
            "http://example.test",
            "https://user:secret@example.test",
            "https://example.test/path",
            "https://example.test/?token=x",
            "file:///etc/passwd",
        ] {
            assert!(server_url(url).is_err());
        }
    }

    #[test]
    fn login_uses_native_headers_pins_origin_and_reads_the_server_catalog() {
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let replies = [
                (
                    "200 OK",
                    r#"{"token":"fixture-token","username":"operator","name":"Customer","role":"customer"}"#,
                ),
                ("404 Not Found", r#"{"error":"not_found"}"#),
                (
                    "200 OK",
                    r#"{"total":1,"devices":[{"deviceId":"board","displayName":"Board","virtualIp":"10.215.0.11","enabled":1,"networkId":"00000000-0000-4000-8000-000000000001","expiresAt":4102444800000}]}"#,
                ),
                (
                    "200 OK",
                    r#"{"networks":[{"networkId":"00000000-0000-4000-8000-000000000001","name":"Customer","subnet":"10.215.0.0/24","enabled":true,"deviceCount":1}]}"#,
                ),
                ("200 OK", r#"{}"#),
            ];
            for (index, (status, reply)) in replies.iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8_lossy(&bytes).to_lowercase();
                assert!(
                    request.contains("x-baijie-client: native")
                        && request.contains("x-baijie-request: 1")
                );
                if index == 2 {
                    assert!(request.starts_with("get /api/client/ssh/devices?limit=100&offset=0 "));
                }
                if index > 0 {
                    assert!(request.contains("authorization: bearer fixture-token"));
                }
                write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}", reply.len(), reply).unwrap();
            }
        });
        let account = Account::login(
            Server::new("test".into(), url, "operator".into()),
            "test-password",
        )
        .unwrap();
        assert_eq!(account.catalog.name, "Customer");
        assert_eq!(account.catalog.devices.len(), 1);
        assert_eq!(account.catalog.networks.len(), 1);
        account.logout().unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn resolve_screen_uses_client_view_link_and_falls_back_to_view_tickets() {
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let replies = [
                (
                    "200 OK",
                    r#"{"token":"tok-1","username":"operator","name":"Customer","role":"customer"}"#,
                ),
                ("200 OK", r#"{"total":0,"devices":[]}"#),
                ("200 OK", r#"{"total":0,"devices":[]}"#),
                ("200 OK", r#"{"networks":[]}"#),
                // First resolve_screen: server supports /api/client/view-links
                (
                    "200 OK",
                    r#"{"url":"/#device=board01&access=abc123","deviceId":"board01","access":"abc123","expiresIn":300}"#,
                ),
                // Second resolve_screen: older server returns 404 on /api/client/view-links,
                // then succeeds on /api/view-tickets.
                ("404 Not Found", r#"{"error":"not_found"}"#),
                ("200 OK", r#"{"ticket":"tkt-999","expiresIn":30}"#),
            ];
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let account = Account::login(
            Server::new("test".into(), url.clone(), "operator".into()),
            "pw",
        )
        .unwrap();
        let direct = account.resolve_screen("board01", "开发板-01").unwrap();
        assert_eq!(direct.url, format!("{url}/#device=board01&access=abc123"));
        assert!(direct.fallback_bearer.is_none());

        let fallback = account.resolve_screen("board01", "开发板-01").unwrap();
        assert_eq!(fallback.url, format!("{url}/"));
        assert_eq!(fallback.fallback_bearer.as_deref(), Some("tok-1"));
        worker.join().unwrap();
    }

    #[test]
    fn debug_screen_and_account_registration_talk_to_server_endpoints() {
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let expected_url = format!(
            "{url}/#device=0123456789abcdef0123456789abcdef&access=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        let debug_reply = serde_json::json!({
            "deviceId": "0123456789abcdef0123456789abcdef",
            "shortId": "7K9M2R8X",
            "url": expected_url,
            "expiresIn": 3600
        })
        .to_string();
        let register_reply =
            r#"{"requestId":"req-1","username":"new_user","name":"测试客户","status":"pending"}"#
                .to_owned();
        let worker = std::thread::spawn(move || {
            for (index, (status, body)) in
                [("200 OK", debug_reply), ("202 Accepted", register_reply)]
                    .into_iter()
                    .enumerate()
            {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let header = String::from_utf8_lossy(&bytes).to_lowercase();
                if index == 0 {
                    assert!(header.starts_with("post /api/debug/connect "));
                } else {
                    assert!(header.starts_with("post /api/auth/register "));
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let session = connect_debug_screen(&url, "7K9M-2R8X", "5W3P-6T4H").unwrap();
        assert_eq!(session.device_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(session.device_name, "7K9M-2R8X");
        assert!(session.fallback_bearer.is_none());

        let registered = register_account(&url, "测试客户", "new_user", "strong-pass-123").unwrap();
        assert_eq!(registered, "new_user");
        worker.join().unwrap();
    }

    #[test]
    fn refresh_merges_screen_only_online_devices_without_ssh() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        let network_id = "11111111-2222-3333-4444-555555555555";
        let login_body = r#"{"token":"tok","name":"Demo","username":"op","role":"customer"}"#;
        let screen_body = serde_json::json!({
            "total": 2,
            "devices": [
                {
                    "deviceId": "screen-only-01",
                    "displayName": "仅投屏板子",
                    "customerName": "Demo",
                    "status": "online"
                },
                {
                    "deviceId": "both-02",
                    "displayName": "双功能板子",
                    "customerName": "Demo",
                    "status": "online"
                }
            ]
        })
        .to_string();
        let ssh_body = serde_json::json!({
            "total": 1,
            "devices": [
                {
                    "deviceId": "both-02",
                    "displayName": "双功能板子",
                    "customerName": "Demo",
                    "virtualIp": "10.66.0.2",
                    "enabled": true,
                    "networkId": network_id,
                    "expiresAt": future
                }
            ]
        })
        .to_string();
        let net_body = serde_json::json!({
            "networks": [
                {
                    "networkId": network_id,
                    "name": "Lab",
                    "subnet": "10.66.0.0/24",
                    "enabled": true,
                    "deviceCount": 1
                }
            ]
        })
        .to_string();
        let worker = std::thread::spawn(move || {
            for (expected_prefix, body) in [
                ("post /api/auth/login ", login_body.to_owned()),
                ("get /api/devices?online=1&limit=100&offset=0 ", screen_body),
                ("get /api/client/ssh/devices?limit=100&offset=0 ", ssh_body),
                ("get /api/client/ssh/networks ", net_body),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let header = String::from_utf8_lossy(&bytes).to_lowercase();
                assert!(header.starts_with(expected_prefix), "got: {header}");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let server = Server::new("Demo".into(), url, "op".into());
        let account = Account::login(server, "pw").unwrap();
        assert_eq!(account.catalog.devices.len(), 2);
        let screen_only = account
            .catalog
            .devices
            .iter()
            .find(|d| d.device_id == "screen-only-01")
            .unwrap();
        assert!(screen_only.screen_online());
        assert!(!screen_only.lease_valid());
        let both = account
            .catalog
            .devices
            .iter()
            .find(|d| d.device_id == "both-02")
            .unwrap();
        assert!(both.screen_online());
        assert!(both.lease_valid());
        assert_eq!(both.virtual_ip, Some(std::net::Ipv4Addr::new(10, 66, 0, 2)));
        worker.join().unwrap();
    }

    #[test]
    fn screen_url_prefers_canonical_same_site_url_and_rejects_external_or_downgraded_urls() {
        let device = "0123456789abcdef0123456789abcdef";
        let reply = serde_json::json!({
            "url": format!("https://rc.szbaijie.com/#device={device}&access=tok123"),
            "deviceId": device,
            "access": "tok123",
            "expiresIn": 3600
        });
        // Legacy alias / port on the same registrable domain must follow canonical publicBaseUrl.
        assert_eq!(
            screen_url_from_link_response("https://test.szbaijie.com:8180", device, &reply)
                .unwrap(),
            format!("https://rc.szbaijie.com/#device={device}&access=tok123")
        );
        assert_eq!(
            screen_url_from_link_response("https://rc.szbaijie.com:8180", device, &reply).unwrap(),
            format!("https://rc.szbaijie.com/#device={device}&access=tok123")
        );
        // Relative URL still resolves against base.
        let relative = serde_json::json!({
            "url": format!("/#device={device}&access=tok123"),
            "access": "tok123"
        });
        assert_eq!(
            screen_url_from_link_response("https://rc.szbaijie.com", device, &relative).unwrap(),
            format!("https://rc.szbaijie.com/#device={device}&access=tok123")
        );
        // Unrelated host, HTTP downgrade, or mismatched device id must be rejected.
        for bad in [
            format!("https://evil.example/#device={device}&access=tok123"),
            format!("http://rc.szbaijie.com/#device={device}&access=tok123"),
            "https://rc.szbaijie.com/#device=ffffffffffffffffffffffffffffffff&access=tok123"
                .to_owned(),
            format!("https://evil.com.cn/#device={device}&access=tok123"),
        ] {
            let reply = serde_json::json!({ "url": bad, "access": "tok123" });
            assert!(
                screen_url_from_link_response("https://test.szbaijie.com:8180", device, &reply)
                    .is_err(),
                "expected rejection for {bad}"
            );
        }
        assert!(hosts_share_site("a.example.com.cn", "b.example.com.cn"));
        assert!(!hosts_share_site("a.example.com.cn", "evil.com.cn"));
        assert!(!hosts_share_site("127.0.0.1", "127.0.0.2"));
    }

    #[test]
    fn format_short_id_supports_nine_digit_and_legacy_eight_char_ids() {
        assert_eq!(format_short_id("123456789"), "123-456-789");
        assert_eq!(format_short_id("123-456-789"), "123-456-789");
        assert_eq!(format_short_id("7k9m2r8x"), "7K9M-2R8X");
        assert_eq!(
            format_short_id("0123456789abcdef0123456789abcdef"),
            "0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn resolve_screen_requests_one_hour_ttl_and_falls_back_on_405_for_admin_role() {
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let expected_link = format!("{url}/#device=board01&access=admin-token");
        let admin_link_body = serde_json::json!({
            "url": expected_link,
            "expiresIn": 3600
        })
        .to_string();
        let worker = std::thread::spawn(move || {
            let replies = [
                (
                    "200 OK",
                    r#"{"token":"adm-tok","username":"admin","name":"平台管理员","role":"admin"}"#
                        .to_owned(),
                ),
                ("200 OK", r#"{"total":0,"devices":[]}"#.to_owned()),
                ("200 OK", r#"{"total":0,"devices":[]}"#.to_owned()),
                ("200 OK", r#"{"networks":[]}"#.to_owned()),
                // Older baijie-remote returns 405 on unhandled POST /api/client/view-links.
                (
                    "405 Method Not Allowed",
                    r#"{"error":"Method not allowed"}"#.to_owned(),
                ),
                ("200 OK", admin_link_body),
            ];
            for (index, (status, body)) in replies.into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 2048];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let header_end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let header = String::from_utf8_lossy(&bytes[..header_end]).to_lowercase();
                let content_len = header
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while bytes.len() < header_end + content_len {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                if index == 4 {
                    let req_body = String::from_utf8_lossy(&bytes[header_end..]);
                    assert!(header.starts_with("post /api/client/view-links "));
                    assert!(req_body.contains("\"expiresIn\":3600"), "body: {req_body}");
                } else if index == 5 {
                    assert!(header.starts_with("post /api/platform/access-links "));
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let account = Account::login(
            Server::new("Admin".into(), url.clone(), "admin".into()),
            "pw",
        )
        .unwrap();
        let session = account.resolve_screen("board01", "开发板-01").unwrap();
        assert_eq!(
            session.url,
            format!("{url}/#device=board01&access=admin-token")
        );
        assert!(session.fallback_bearer.is_none());
        worker.join().unwrap();
    }

    #[test]
    fn http_date_header_parses_rfc7231_gmt_timestamps() {
        assert_eq!(
            parse_http_date_ms("Thu, 01 Jan 2026 00:00:00 GMT"),
            Some(1_767_225_600_000)
        );
        assert_eq!(parse_http_date_ms("not-a-date"), None);
    }

    #[test]
    fn refresh_keeps_ssh_only_devices_under_local_clock_skew_and_clears_screen_status() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server_date = "Thu, 01 Jan 2026 00:00:00 GMT";
        let server_now_ms = 1_767_225_600_000u64;
        let network_id = "11111111-2222-3333-4444-555555555555";
        let login_body = r#"{"token":"tok","name":"Demo","username":"op","role":"customer"}"#;
        let screen_body = serde_json::json!({
            "total": 1,
            "devices": [
                {
                    "deviceId": "screen-only-01",
                    "displayName": "仅投屏板子",
                    "customerName": "Demo",
                    "virtualIp": "10.66.0.99",
                    "status": "ready",
                    "enabled": 1
                }
            ]
        })
        .to_string();
        let ssh_body = serde_json::json!({
            "total": 2,
            "devices": [
                {
                    "deviceId": "ssh-only-02",
                    "displayName": "仅SSH板子",
                    "customerName": "Demo",
                    "virtualIp": "10.66.0.12",
                    "status": "online",
                    "enabled": true,
                    "networkId": network_id,
                    "expiresAt": server_now_ms + 300_000
                },
                {
                    "deviceId": "ssh-expired-03",
                    "displayName": "已过期SSH板子",
                    "customerName": "Demo",
                    "virtualIp": "10.66.0.13",
                    "status": "online",
                    "enabled": true,
                    "networkId": network_id,
                    "expiresAt": server_now_ms - 10_000
                }
            ]
        })
        .to_string();
        let net_body = serde_json::json!({
            "networks": [
                {
                    "networkId": network_id,
                    "name": "Lab",
                    "subnet": "10.66.0.0/24",
                    "enabled": true,
                    "deviceCount": 1
                }
            ]
        })
        .to_string();
        let worker = std::thread::spawn(move || {
            for (expected_prefix, body) in [
                ("post /api/auth/login ", login_body.to_owned()),
                ("get /api/devices?online=1&limit=100&offset=0 ", screen_body),
                ("get /api/client/ssh/devices?limit=100&offset=0 ", ssh_body),
                ("get /api/client/ssh/networks ", net_body),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                let header = String::from_utf8_lossy(&bytes).to_lowercase();
                assert!(header.starts_with(expected_prefix), "got: {header}");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nDate: {server_date}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let server = Server::new("Demo".into(), url, "op".into());
        let account = Account::login(server, "pw").unwrap();
        assert_eq!(account.catalog.devices.len(), 2);

        let screen_only = account
            .catalog
            .devices
            .iter()
            .find(|d| d.device_id == "screen-only-01")
            .unwrap();
        assert!(screen_only.screen_online());
        assert!(!screen_only.lease_valid());
        assert_eq!(screen_only.virtual_ip, None);

        let ssh_only = account
            .catalog
            .devices
            .iter()
            .find(|d| d.device_id == "ssh-only-02")
            .unwrap();
        assert!(!ssh_only.screen_online());
        assert!(ssh_only.lease_valid());
        assert!(ssh_only.is_online());
        assert_eq!(
            ssh_only.virtual_ip,
            Some(std::net::Ipv4Addr::new(10, 66, 0, 12))
        );
        worker.join().unwrap();
    }

    #[test]
    fn refresh_degrades_only_for_ssh_unavailable_errors_and_surfaces_rate_limit() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let replies = [
                (
                    "200 OK",
                    r#"{"token":"tok","name":"Demo","username":"op","role":"customer"}"#,
                ),
                (
                    "200 OK",
                    r#"{"total":1,"devices":[{"deviceId":"scr-1","displayName":"屏","status":"ready"}]}"#,
                ),
                ("409 Conflict", r#"{"error":"not_configured"}"#),
                ("409 Conflict", r#"{"error":"not_configured"}"#),
                // Second refresh: SSH endpoint returns 429 busy; must not be swallowed.
                (
                    "200 OK",
                    r#"{"total":1,"devices":[{"deviceId":"scr-1","displayName":"屏","status":"ready"}]}"#,
                ),
                ("429 Too Many Requests", r#"{"error":"busy"}"#),
            ];
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 1024];
                while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..read]);
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let server = Server::new("Demo".into(), url, "op".into());
        let mut account = Account::login(server, "pw").unwrap();
        assert_eq!(account.catalog.devices.len(), 1);
        assert!(account.catalog.networks.is_empty());

        let err = account.refresh(true).unwrap_err();
        assert_eq!(err.to_string(), "busy");
        worker.join().unwrap();
    }
}
