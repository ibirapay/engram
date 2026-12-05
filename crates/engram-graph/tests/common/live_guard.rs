//! The refusal every live Neo4j test shares: never the loopback ports a deployed
//! engram's own Neo4j publishes. Included with `#[path]` by `graphiti_live.rs` and
//! `conformance.rs` (a file under `tests/common/` is not a test target of its own).

use std::net::{IpAddr, ToSocketAddrs};

/// Ports a deployed engram's own Neo4j publishes; refused on any loopback address.
pub const REFUSED_LOOPBACK_PORTS: [u16; 2] = [7474, 7687];

/// `(host, port)` of an absolute URL, with `default_port` when it names none.
pub fn host_port(url: &str, default_port: u16) -> Result<(String, u16), String> {
    let (_, rest) = url
        .trim()
        .split_once("://")
        .ok_or_else(|| format!("{url:?} is not an absolute URL (scheme://host:port)"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, tail) = inner
            .split_once(']')
            .ok_or_else(|| format!("{url:?} has an unterminated IPv6 literal"))?;
        (host, tail.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(format!("{url:?} has no host"));
    }
    let port = match port {
        Some(port) => port
            .parse()
            .map_err(|_| format!("{url:?} has an invalid port"))?,
        None => default_port,
    };
    Ok((host.to_string(), port))
}

/// Whether `host` is, or resolves to, a loopback or unspecified address. A name that
/// does not resolve cannot be the live Neo4j (nothing would answer), so it is not.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if matches!(
        host.as_str(),
        "localhost" | "localhost.localdomain" | "ip6-localhost" | "ip6-loopback"
    ) {
        return true;
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        return address.is_loopback() || address.is_unspecified();
    }
    (host.as_str(), 0)
        .to_socket_addrs()
        .map(|mut addresses| addresses.any(|address| address.ip().is_loopback()))
        .unwrap_or(false)
}

/// Refuse a URL on the loopback ports of a deployed engram's Neo4j.
pub fn refuse_live_neo4j(url: &str, default_port: u16) -> Result<(), String> {
    let (host, port) = host_port(url, default_port)?;
    if REFUSED_LOOPBACK_PORTS.contains(&port) && is_loopback_host(&host) {
        return Err(format!(
            "refusing {url}: loopback port {port} is where a deployed engram's own Neo4j \
             listens; point the live tests at a throwaway test Neo4j on other ports"
        ));
    }
    Ok(())
}
