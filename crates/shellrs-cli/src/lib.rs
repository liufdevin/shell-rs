use std::io::{Read as _, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Subcommand;
use serde_json::json;
use shellrs_lan::{Core, Device, RemoteRequest, Response, SerialDebugTab};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Discover online ShellLF computers on the local network.
    Discover {
        /// Print a human-readable table instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
    /// Show CLI identity, paired computers, and live shared serial tabs.
    Status {
        /// Print a human-readable summary instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
    /// Show the remote computer's fingerprint and the pairing code.
    Inspect { address: String },
    /// Request pairing (or pair with password), then wait for approval in ShellLF.
    Pair {
        /// LAN IP or host[:port] of the ShellLF computer. Omit to auto-discover when one is online.
        address: Option<String>,
        /// Verify the remote computer's SHA256 fingerprint before pairing.
        #[arg(long)]
        fingerprint: Option<String>,
        /// Pair immediately using the remote ShellLF LAN pairing password.
        #[arg(long)]
        password: Option<String>,
        /// Maximum seconds to wait for window approval in ShellLF.
        #[arg(long, value_parser = clap::value_parser!(u64).range(5..=300), default_value_t = 120)]
        timeout: u64,
    },
    /// Remove a paired computer from this CLI's saved peers.
    #[command(visible_alias = "forget")]
    Unpair {
        /// Paired computer (fingerprint, prefix, name, or IP).
        peer: String,
    },
    /// List computers paired by this headless CLI identity.
    Peers {
        /// Print a human-readable list instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
    /// List live serial tabs explicitly shared with this CLI.
    Tabs {
        /// Paired computer (fingerprint, prefix, name, IP, or "auto"). Omit when only one is paired.
        peer: Option<String>,
        /// Print a human-readable list instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
    /// Read serial output. --follow emits one record per batch (or live text with --raw).
    Logs {
        /// Paired computer (fingerprint, prefix, name, IP, or "auto"). Omit when only one is paired.
        peer: Option<String>,
        /// Shared serial tab (tab ID, prefix, COM/tab label, or "auto"). Omit when only one is shared.
        tab: Option<String>,
        #[arg(long)]
        after: Option<u64>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=20000), default_value_t = 0)]
        wait_ms: u32,
        #[arg(short, long)]
        follow: bool,
        /// Print raw serial text directly instead of JSON records.
        #[arg(short, long)]
        raw: bool,
        /// Keep only the last N lines on the initial read.
        #[arg(long)]
        tail: Option<usize>,
    },
    /// Run one non-interactive command at an idle Linux Shell prompt (explicit peer & tab).
    Exec {
        /// Paired computer (fingerprint, prefix, name, IP, or "auto").
        peer: String,
        /// Shared serial tab (tab ID, prefix, COM/tab label, or "auto").
        tab: String,
        #[arg(required_unless_present = "stdin")]
        command: Option<String>,
        #[arg(long, conflicts_with = "command")]
        stdin: bool,
        /// Print command output directly instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
    /// Run one command on the sole (or selected) paired computer and shared serial tab.
    Run {
        /// Paired computer (fingerprint, prefix, name, IP, or "auto").
        #[arg(short, long)]
        peer: Option<String>,
        /// Shared serial tab (tab ID, prefix, COM/tab label, or "auto").
        #[arg(short, long)]
        tab: Option<String>,
        #[arg(required_unless_present = "stdin")]
        command: Option<String>,
        #[arg(long, conflicts_with = "command")]
        stdin: bool,
        /// Print command output directly instead of JSON.
        #[arg(short, long)]
        raw: bool,
    },
}

pub fn run(
    command: Command,
    directory: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32> {
    let command = match command {
        Command::Exec {
            peer,
            tab,
            stdin: true,
            raw,
            ..
        } => Command::Exec {
            peer,
            tab,
            command: Some(read_stdin_command()?),
            stdin: false,
            raw,
        },
        Command::Run {
            peer,
            tab,
            stdin: true,
            raw,
            ..
        } => Command::Run {
            peer,
            tab,
            command: Some(read_stdin_command()?),
            stdin: false,
            raw,
        },
        command => command,
    };
    run_command(command, directory, stdout, stderr)
}

fn read_stdin_command() -> Result<String> {
    let mut input = String::new();
    std::io::stdin()
        .take(shellrs_lan::DEBUG_COMMAND_LIMIT as u64 + 3)
        .read_to_string(&mut input)?;
    ensure!(
        input.len() <= shellrs_lan::DEBUG_COMMAND_LIMIT + 2,
        "invalid_serial_debug_command"
    );
    Ok(input.trim_end_matches(['\r', '\n']).into())
}

fn validate_exec_command(command: Option<&str>) -> Result<String> {
    let text = command.unwrap_or_default();
    ensure!(
        !text.trim().is_empty()
            && text.len() <= shellrs_lan::DEBUG_COMMAND_LIMIT
            && !text.chars().any(char::is_control),
        "invalid_serial_debug_command"
    );
    Ok(text.to_owned())
}

fn run_command(
    command: Command,
    directory: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32> {
    // Validate exec/run command syntax before touching disk or creating an identity.
    let validated_exec = match &command {
        Command::Exec { command, .. } | Command::Run { command, .. } => {
            Some(validate_exec_command(command.as_deref())?)
        }
        _ => None,
    };

    let core = load_client(directory)?;
    match command {
        Command::Discover { raw } => {
            let devices = shellrs_lan::discover()?;
            if raw {
                if devices.is_empty() {
                    writeln!(stdout, "No discoverable ShellLF computers found on LAN.")?;
                } else {
                    for device in &devices {
                        writeln!(
                            stdout,
                            "{}\t{}\t{}\tcode={}",
                            device.name,
                            device.endpoint,
                            device.id,
                            device.pairing_code(core.id())
                        )?;
                    }
                }
                stdout.flush()?;
            } else {
                let items: Vec<_> = devices
                    .iter()
                    .map(|device| {
                        json!({
                            "name": device.name,
                            "endpoint": device.endpoint,
                            "peer": device.id,
                            "pairing_code": device.pairing_code(core.id()),
                        })
                    })
                    .collect();
                write_json(stdout, &items)?;
            }
        }
        Command::Status { raw } => {
            let peers = core.peers();
            let mut peer_statuses = Vec::with_capacity(peers.len());
            for peer in &peers {
                match request(&core, &peer.id, RemoteRequest::SerialTabs) {
                    Ok(response) => peer_statuses.push((peer, Ok(response.serial_tabs))),
                    Err(error) => peer_statuses.push((peer, Err(error.to_string()))),
                }
            }
            if raw {
                writeln!(
                    stdout,
                    "ShellLF CLI {}\nIdentity: {} ({})\nData dir: {}",
                    env!("CARGO_PKG_VERSION"),
                    core.id(),
                    core.name(),
                    directory.join("lan-cli").display()
                )?;
                if peer_statuses.is_empty() {
                    writeln!(
                        stdout,
                        "Paired computers: none (run 'shelllf-cli lan debug pair <address>')"
                    )?;
                } else {
                    writeln!(stdout, "Paired computers ({}):", peer_statuses.len())?;
                    for (peer, tabs) in &peer_statuses {
                        match tabs {
                            Ok(tabs) if tabs.is_empty() => writeln!(
                                stdout,
                                "  - {} ({}) [{}] -> online, no shared serial tabs",
                                peer.name, peer.endpoint, peer.id
                            )?,
                            Ok(tabs) => {
                                writeln!(
                                    stdout,
                                    "  - {} ({}) [{}] -> online, {} shared tab(s):",
                                    peer.name,
                                    peer.endpoint,
                                    peer.id,
                                    tabs.len()
                                )?;
                                for tab in tabs {
                                    let mode = if tab.execute {
                                        "read+exec"
                                    } else {
                                        "read-only"
                                    };
                                    writeln!(
                                        stdout,
                                        "      * {} ({}) [{}]",
                                        tab.label, tab.id, mode
                                    )?;
                                }
                            }
                            Err(error) => writeln!(
                                stdout,
                                "  - {} ({}) [{}] -> unreachable ({error})",
                                peer.name, peer.endpoint, peer.id
                            )?,
                        }
                    }
                }
                stdout.flush()?;
            } else {
                let items: Vec<_> = peer_statuses
                    .into_iter()
                    .map(|(peer, tabs)| match tabs {
                        Ok(tabs) => json!({
                            "name": peer.name,
                            "endpoint": peer.endpoint,
                            "peer": peer.id,
                            "reachable": true,
                            "tabs": tabs,
                        }),
                        Err(error) => json!({
                            "name": peer.name,
                            "endpoint": peer.endpoint,
                            "peer": peer.id,
                            "reachable": false,
                            "tabs": [],
                            "error": error,
                        }),
                    })
                    .collect();
                write_json(
                    stdout,
                    &json!({
                        "version": env!("CARGO_PKG_VERSION"),
                        "client_id": core.id(),
                        "client_name": core.name(),
                        "data_dir": directory.join("lan-cli"),
                        "peers": items,
                    }),
                )?;
            }
        }
        Command::Inspect { address } => {
            let peer = core.inspect(shellrs_lan::parse_endpoint(&address)?)?;
            write_json(
                stdout,
                &json!({
                    "name": peer.name,
                    "endpoint": peer.endpoint,
                    "peer": peer.id,
                    "pairing_code": peer.pairing_code(core.id()),
                }),
            )?;
        }
        Command::Pair {
            address,
            fingerprint,
            password,
            timeout,
        } => {
            let peer = match address {
                Some(address) => core.inspect(shellrs_lan::parse_endpoint(&address)?)?,
                None => discover_single_peer(&core)?,
            };
            if let Some(expected) = fingerprint {
                ensure!(
                    fingerprint_matches(&peer.id, &expected),
                    "device_identity_changed"
                );
            }
            if let Some(password) = password {
                core.pair_password(peer.clone(), &password)?;
            } else {
                core.request_pair(&peer)?;
                writeln!(
                    stderr,
                    "Connecting to {} ({}, {})...",
                    peer.name, peer.endpoint, peer.id
                )?;
                writeln!(
                    stderr,
                    "Approve the request in ShellLF. Pairing code: {}",
                    peer.pairing_code(core.id())
                )?;
                let deadline = Instant::now() + Duration::from_secs(timeout);
                loop {
                    match core.complete_pair(peer.clone()) {
                        Ok(()) => break,
                        Err(error)
                            if error.to_string() == "pairing_pending"
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            write_json(
                stdout,
                &json!({
                    "peer": peer.id,
                    "name": peer.name,
                    "endpoint": peer.endpoint,
                }),
            )?;
        }
        Command::Unpair { peer } => {
            let resolved = resolve_peer(&core, Some(&peer))?;
            core.forget(&resolved.id)?;
            write_json(
                stdout,
                &json!({
                    "removed": resolved.id,
                    "name": resolved.name,
                }),
            )?;
        }
        Command::Peers { raw } => {
            let peers = core.peers();
            if raw {
                if peers.is_empty() {
                    writeln!(stdout, "No paired computers.")?;
                } else {
                    for peer in &peers {
                        writeln!(stdout, "{}\t{}\t{}", peer.name, peer.endpoint, peer.id)?;
                    }
                }
                stdout.flush()?;
            } else {
                write_json(stdout, &peers)?;
            }
        }
        Command::Tabs { peer, raw } => {
            let resolved = resolve_peer(&core, peer.as_deref())?;
            let tabs = request(&core, &resolved.id, RemoteRequest::SerialTabs)?.serial_tabs;
            if raw {
                if tabs.is_empty() {
                    writeln!(
                        stdout,
                        "No live serial tabs shared by {} ({}).",
                        resolved.name, resolved.endpoint
                    )?;
                } else {
                    for tab in &tabs {
                        let mode = if tab.execute {
                            "read+exec"
                        } else {
                            "read-only"
                        };
                        writeln!(stdout, "{}\t{}\t{}", tab.label, tab.id, mode)?;
                    }
                }
                stdout.flush()?;
            } else {
                write_json(stdout, &tabs)?;
            }
        }
        Command::Logs {
            peer,
            tab,
            mut after,
            wait_ms,
            follow,
            raw,
            tail,
        } => {
            let (peer_id, tab_id) = resolve_peer_and_tab(&core, peer.as_deref(), tab.as_deref())?;
            let mut first_batch = true;
            loop {
                let mut log = match request(
                    &core,
                    &peer_id,
                    RemoteRequest::SerialLogs {
                        tab: tab_id.clone(),
                        after,
                        wait_ms: if follow { 20_000 } else { wait_ms },
                    },
                ) {
                    Ok(response) => response.serial_log.context("missing_serial_debug_log")?,
                    Err(error)
                        if first_batch
                            && tab.is_some()
                            && error.to_string().contains("serial_debug_not_authorized") =>
                    {
                        // User may have passed a COM label like "COM3" or prefix instead of tab UUID.
                        let resolved_tab =
                            resolve_tab_from_server(&core, &peer_id, tab.as_deref())?;
                        request(
                            &core,
                            &peer_id,
                            RemoteRequest::SerialLogs {
                                tab: resolved_tab,
                                after,
                                wait_ms: if follow { 20_000 } else { wait_ms },
                            },
                        )?
                        .serial_log
                        .context("missing_serial_debug_log")?
                    }
                    Err(error) => return Err(error),
                };

                if first_batch && let Some(limit) = tail {
                    log.text = tail_lines(&log.text, limit);
                }
                first_batch = false;

                if !follow || !log.text.is_empty() || log.gap {
                    if raw {
                        if log.gap {
                            writeln!(
                                stderr,
                                "[shelllf-cli: older serial output rolled out of buffer]"
                            )?;
                        }
                        if !log.text.is_empty() {
                            write!(stdout, "{}", log.text)?;
                            stdout.flush()?;
                        }
                    } else {
                        write_json(stdout, &log)?;
                    }
                }
                if !follow {
                    break;
                }
                after = Some(log.cursor);
            }
        }
        Command::Exec { peer, tab, raw, .. } => {
            let cmd = validated_exec.unwrap_or_default();
            let resolved_peer = resolve_peer(&core, Some(&peer))?;
            let tab_id = if is_auto_selector(&tab) {
                resolve_tab_from_server(&core, &resolved_peer.id, None)?
            } else {
                tab.clone()
            };
            let result = match request(
                &core,
                &resolved_peer.id,
                RemoteRequest::SerialExec {
                    tab: tab_id,
                    command: cmd.clone(),
                },
            ) {
                Ok(response) => response
                    .serial_result
                    .context("missing_serial_debug_result")?,
                Err(error) if error.to_string().contains("serial_debug_not_authorized") => {
                    let resolved_tab =
                        resolve_tab_from_server(&core, &resolved_peer.id, Some(&tab))?;
                    request(
                        &core,
                        &resolved_peer.id,
                        RemoteRequest::SerialExec {
                            tab: resolved_tab,
                            command: cmd,
                        },
                    )?
                    .serial_result
                    .context("missing_serial_debug_result")?
                }
                Err(error) => return Err(error),
            };
            emit_exec_result(stdout, stderr, &result, raw)?;
            return Ok(result.exit_code);
        }
        Command::Run { peer, tab, raw, .. } => {
            let cmd = validated_exec.unwrap_or_default();
            let (peer_id, tab_id) = resolve_peer_and_tab(&core, peer.as_deref(), tab.as_deref())?;
            let result = match request(
                &core,
                &peer_id,
                RemoteRequest::SerialExec {
                    tab: tab_id,
                    command: cmd.clone(),
                },
            ) {
                Ok(response) => response
                    .serial_result
                    .context("missing_serial_debug_result")?,
                Err(error)
                    if tab.is_some()
                        && error.to_string().contains("serial_debug_not_authorized") =>
                {
                    let resolved_tab = resolve_tab_from_server(&core, &peer_id, tab.as_deref())?;
                    request(
                        &core,
                        &peer_id,
                        RemoteRequest::SerialExec {
                            tab: resolved_tab,
                            command: cmd,
                        },
                    )?
                    .serial_result
                    .context("missing_serial_debug_result")?
                }
                Err(error) => return Err(error),
            };
            emit_exec_result(stdout, stderr, &result, raw)?;
            return Ok(result.exit_code);
        }
    }
    Ok(0)
}

fn emit_exec_result(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    result: &shellrs_lan::SerialDebugResult,
    raw: bool,
) -> Result<()> {
    if raw {
        if !result.output.is_empty() {
            write!(stdout, "{}", result.output)?;
            if !result.output.ends_with('\n') {
                writeln!(stdout)?;
            }
            stdout.flush()?;
        }
        if result.truncated {
            writeln!(stderr, "[shelllf-cli: output truncated]")?;
        }
    } else {
        write_json(stdout, result)?;
    }
    Ok(())
}

fn is_auto_selector(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.is_empty() || trimmed == "-" || trimmed.eq_ignore_ascii_case("auto")
}

fn fingerprint_matches(actual: &str, expected: &str) -> bool {
    let expected = expected.trim();
    actual == expected
        || actual
            .strip_prefix("SHA256:")
            .is_some_and(|bare| bare == expected)
}

fn discover_single_peer(core: &Core) -> Result<Device> {
    let mut found = shellrs_lan::discover()?;
    match found.len() {
        0 => bail!(
            "no_discoverable_peers: pass the ShellLF computer's LAN IP (e.g. 'shelllf-cli lan debug pair 192.168.1.20')"
        ),
        1 => Ok(found.remove(0)),
        _ => {
            let choices: Vec<String> = found
                .iter()
                .map(|peer| {
                    format!(
                        "{} ({}, code={})",
                        peer.name,
                        peer.endpoint,
                        peer.pairing_code(core.id())
                    )
                })
                .collect();
            bail!(
                "multiple_discoverable_peers: specify an address ({})",
                choices.join("; ")
            )
        }
    }
}

fn match_peer<'a>(peers: &'a [Device], selector: &str) -> Vec<&'a Device> {
    let query = selector.trim();
    if let Some(exact) = peers.iter().find(|peer| peer.id == query) {
        return vec![exact];
    }
    let query_bare = query.strip_prefix("SHA256:").unwrap_or(query);
    let query_lower = query.to_ascii_lowercase();
    peers
        .iter()
        .filter(|peer| {
            let peer_bare = peer.id.strip_prefix("SHA256:").unwrap_or(&peer.id);
            peer.name.eq_ignore_ascii_case(query)
                || peer.endpoint.ip().to_string() == query
                || peer.endpoint.to_string() == query
                || (!query_bare.is_empty()
                    && peer_bare
                        .to_ascii_lowercase()
                        .starts_with(&query_bare.to_ascii_lowercase()))
                || peer.name.to_ascii_lowercase().contains(&query_lower)
        })
        .collect()
}

fn resolve_peer(core: &Core, selector: Option<&str>) -> Result<Device> {
    let peers = core.peers();
    if peers.is_empty() {
        bail!(
            "no_paired_peers: pair a ShellLF computer first with 'shelllf-cli lan debug pair <address>'"
        );
    }
    match selector {
        None => select_single_peer(&peers),
        Some(selector) if is_auto_selector(selector) => select_single_peer(&peers),
        Some(selector) => {
            let matches = match_peer(&peers, selector);
            match matches.len() {
                0 => {
                    // Preserve raw fingerprint requests when the caller gave a literal SHA256 id
                    // so Core::request reports its canonical unknown-peer error if needed.
                    if selector.starts_with("SHA256:") {
                        bail!("unknown_peer: {selector}");
                    }
                    let known: Vec<String> = peers
                        .iter()
                        .map(|p| format!("{} ({})", p.name, p.endpoint.ip()))
                        .collect();
                    bail!("unknown_peer '{selector}' (paired: {})", known.join(", "))
                }
                1 => Ok(matches[0].clone()),
                _ => {
                    let ambiguous: Vec<String> = matches
                        .iter()
                        .map(|p| format!("{} [{}]", p.name, p.id))
                        .collect();
                    bail!(
                        "ambiguous_peer '{selector}': matches {}",
                        ambiguous.join(", ")
                    )
                }
            }
        }
    }
}

fn select_single_peer(peers: &[Device]) -> Result<Device> {
    if peers.len() == 1 {
        return Ok(peers[0].clone());
    }
    let choices: Vec<String> = peers
        .iter()
        .map(|p| format!("{} ({})", p.name, p.endpoint.ip()))
        .collect();
    bail!(
        "multiple_paired_peers: specify <peer> ({})",
        choices.join(", ")
    )
}

fn resolve_peer_and_tab(
    core: &Core,
    peer_arg: Option<&str>,
    tab_arg: Option<&str>,
) -> Result<(String, String)> {
    match (peer_arg, tab_arg) {
        (Some(peer), Some(tab)) => {
            let resolved_peer = resolve_peer(core, Some(peer))?;
            let resolved_tab = if is_auto_selector(tab) {
                resolve_tab_from_server(core, &resolved_peer.id, None)?
            } else {
                tab.to_owned()
            };
            Ok((resolved_peer.id, resolved_tab))
        }
        (Some(single), None) => {
            let peers = core.peers();
            if peers.is_empty() {
                bail!(
                    "no_paired_peers: pair a ShellLF computer first with 'shelllf-cli lan debug pair <address>'"
                );
            }
            if is_auto_selector(single) || !match_peer(&peers, single).is_empty() {
                let resolved_peer = resolve_peer(core, Some(single))?;
                let resolved_tab = resolve_tab_from_server(core, &resolved_peer.id, None)?;
                Ok((resolved_peer.id, resolved_tab))
            } else if peers.len() == 1 {
                // Single positional arg with 1 paired peer: treat it as a tab label/ID (e.g. "COM3")!
                let peer_id = peers[0].id.clone();
                let resolved_tab = resolve_tab_from_server(core, &peer_id, Some(single))?;
                Ok((peer_id, resolved_tab))
            } else {
                let _ = resolve_peer(core, Some(single))?;
                unreachable!()
            }
        }
        (None, maybe_tab) => {
            let resolved_peer = resolve_peer(core, None)?;
            let resolved_tab = match maybe_tab {
                Some(tab) if !is_auto_selector(tab) => {
                    resolve_tab_from_server(core, &resolved_peer.id, Some(tab))?
                }
                _ => resolve_tab_from_server(core, &resolved_peer.id, None)?,
            };
            Ok((resolved_peer.id, resolved_tab))
        }
    }
}

fn resolve_tab_from_server(core: &Core, peer_id: &str, selector: Option<&str>) -> Result<String> {
    let tabs = request(core, peer_id, RemoteRequest::SerialTabs)?.serial_tabs;
    select_tab(&tabs, selector)
}

fn select_tab(tabs: &[SerialDebugTab], selector: Option<&str>) -> Result<String> {
    if tabs.is_empty() {
        bail!("no_shared_serial_tabs: share an open serial tab in ShellLF first");
    }
    let Some(selector) = selector.filter(|s| !is_auto_selector(s)) else {
        if tabs.len() == 1 {
            return Ok(tabs[0].id.clone());
        }
        let choices: Vec<String> = tabs
            .iter()
            .map(|t| format!("{} ({})", t.label, t.id))
            .collect();
        bail!(
            "multiple_shared_serial_tabs: specify <tab> ({})",
            choices.join(", ")
        );
    };

    let query = selector.trim();
    if let Some(exact) = tabs.iter().find(|tab| tab.id == query) {
        return Ok(exact.id.clone());
    }
    if let Some(exact_label) = tabs
        .iter()
        .filter(|tab| tab.label.eq_ignore_ascii_case(query))
        .collect::<Vec<_>>()
        .as_slice()
        .first()
        .filter(|_| {
            tabs.iter()
                .filter(|tab| tab.label.eq_ignore_ascii_case(query))
                .count()
                == 1
        })
    {
        return Ok(exact_label.id.clone());
    }

    let query_lower = query.to_ascii_lowercase();
    let matches: Vec<&SerialDebugTab> = tabs
        .iter()
        .filter(|tab| {
            tab.id.to_ascii_lowercase().starts_with(&query_lower)
                || tab.label.to_ascii_lowercase().contains(&query_lower)
        })
        .collect();
    match matches.len() {
        0 => {
            let available: Vec<String> = tabs
                .iter()
                .map(|t| format!("{} ({})", t.label, t.id))
                .collect();
            bail!(
                "serial_debug_not_authorized: tab '{query}' not found (shared: {})",
                available.join(", ")
            )
        }
        1 => Ok(matches[0].id.clone()),
        _ => {
            let ambiguous: Vec<String> = matches
                .iter()
                .map(|t| format!("{} ({})", t.label, t.id))
                .collect();
            bail!(
                "ambiguous_serial_tab '{query}': matches {}",
                ambiguous.join(", ")
            )
        }
    }
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 || text.is_empty() {
        return String::new();
    }
    let trailing_newline = text.ends_with('\n');
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.to_owned();
    }
    let mut out = lines[lines.len() - max_lines..].join("\n");
    if trailing_newline {
        out.push('\n');
    }
    out
}

fn load_client(directory: &Path) -> Result<Arc<Core>> {
    let name = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "shelllf-cli".into());
    Core::load_client(&directory.join("lan-cli"), &name)
}

fn request(core: &Core, peer: &str, request: RemoteRequest) -> Result<Response> {
    core.request(peer, request, &AtomicBool::new(false), &mut |_, _| Ok(()))
}

fn write_json(stdout: &mut dyn Write, value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer(&mut *stdout, value)?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{select_tab, tail_lines};
    use serde_json::json;
    use shellrs_lan::SerialDebugTab;

    fn tab(id: &str, label: &str, execute: bool) -> SerialDebugTab {
        serde_json::from_value(json!({
            "id": id,
            "label": label,
            "execute": execute,
        }))
        .unwrap()
    }

    #[test]
    fn tab_selector_matches_auto_id_prefix_and_com_label() {
        let one = [tab("tab-a1b2c3", "COM3", true)];
        assert_eq!(select_tab(&one, None).unwrap(), "tab-a1b2c3");
        assert_eq!(select_tab(&one, Some("auto")).unwrap(), "tab-a1b2c3");
        assert_eq!(select_tab(&one, Some("com3")).unwrap(), "tab-a1b2c3");

        let two = [
            tab("tab-1111", "COM3", true),
            tab("tab-2222", "HelperA133", false),
        ];
        assert!(select_tab(&two, None).is_err());
        assert_eq!(select_tab(&two, Some("COM3")).unwrap(), "tab-1111");
        assert_eq!(select_tab(&two, Some("helper")).unwrap(), "tab-2222");
        assert_eq!(select_tab(&two, Some("tab-22")).unwrap(), "tab-2222");
    }

    #[test]
    fn tail_lines_keeps_last_n_lines_and_trailing_newline() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
        assert_eq!(tail_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb\n");
        assert_eq!(tail_lines("a\nb\n", 0), "");
    }
}
