//! Delegation gate for the `DelegatedPull` RPC.
//!
//! Adding `DelegatedPull` gives any caller that can reach this daemon's
//! control plane the ability to make this daemon initiate an outbound
//! TCP connection to a source endpoint **chosen by the caller**. That
//! is a new outbound-network capability — an SSRF/network-pivot
//! primitive — that did not exist before delegation. The gate exists
//! to make this capability operator-controlled and opt-in.
//!
//! See `docs/plan/REMOTE_REMOTE_DELEGATION_PLAN.md` §4.3 for the full
//! design rationale, ordering invariants, and matching semantics.
//!
//! # Ordering invariant
//!
//! The handler invokes the gate **before** any module path resolution
//! and **before** any outbound connect. The handler-side ordering is
//! documented at the call site; the gate itself does not perform any
//! filesystem I/O or outbound TCP — only DNS resolution.
//!
//! # Matching semantics (§4.3.3)
//!
//! - **Hostname normalization**: case-insensitive, trailing dot
//!   stripped, IDNA punycode normalization for non-ASCII names.
//! - **CIDR / bare IP**: parsed once at config load; invalid entries
//!   fail config load loudly.
//! - **Hostname allowlist matches**: exact post-normalization equality.
//!   No wildcards in 0.1.0.
//! - **Resolution**: the source hostname (or literal IP) is resolved
//!   once. **Every** resolved address must match either a CIDR entry
//!   or a bare-IP entry; a hostname-form entry is sufficient on its
//!   own only for non-special-range addresses.
//! - **Loopback / link-local / unique-local / unspecified ranges
//!   require IP- or CIDR-form authorization** (R25-F3). Hostname-only
//!   entries cannot authorize them. Closes the SSRF-via-DNS pivot
//!   where an attacker-controlled DNS record points an allowlisted
//!   hostname at the daemon's loopback.
//! - **DNS-rebinding mitigation**: the resolved IP is bound to the
//!   outbound connection. The handler connects to a specific
//!   `SocketAddr`, not a re-resolvable hostname.

use std::net::{IpAddr, SocketAddr};

use eyre::{bail, Result};
use ipnet::IpNet;

/// One entry in `[delegation].allowed_source_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AllowEntry {
    /// A normalized hostname. Matches any resolved IP for this name
    /// **as long as the resolved IP is not in a special range** (see
    /// `is_special_range`); for special-range IPs the operator must
    /// also list a CIDR or bare-IP entry covering that address.
    Hostname(String),
    /// A CIDR block. Matches any resolved IP that falls inside it.
    Cidr(IpNet),
    /// A literal IP address. Matches an identical resolved address.
    BareIp(IpAddr),
}

/// Parsed delegation configuration. Built once at daemon config load
/// and used per-RPC by the handler.
#[derive(Debug, Clone, Default)]
pub(crate) struct DelegationConfig {
    /// Master switch. False by default — delegation is opt-in.
    pub(crate) allow_delegated_pull: bool,
    /// Source allowlist. Empty + `allow_delegated_pull = true` means
    /// "any host," which is acceptable on a fully trusted LAN but
    /// must be a deliberate operator choice.
    pub(crate) allowed_source_hosts: Vec<AllowEntry>,
}

/// Why the gate denied a request. Surfaced verbatim to the CLI as the
/// `upstream_message` of a `DelegatedPullError{phase=DELEGATION_REJECTED}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateDenial {
    /// The daemon-wide master switch is off.
    MasterSwitchOff,
    /// The locator's host failed parsing or normalization.
    InvalidHost(String),
    /// The locator's port is 0 — IANA-reserved and not connectable.
    /// audit-1: rejected at the gate, before DNS resolution or any
    /// outbound connection attempt.
    InvalidPort(u16),
    /// DNS resolution of the host failed or returned no addresses.
    ///
    /// cr-r49-5: `kind` is the I/O kind of the resolver's failure, when
    /// it gave one — a lookup that timed out says so, and is a transport's
    /// failure the initiator's `--retry` runs the transfer again for. A
    /// name the resolver says has no address gives no kind the retried set
    /// holds, and stays final, as on a direct connection.
    UnresolvableHost {
        host: String,
        kind: Option<std::io::ErrorKind>,
    },
    /// One or more resolved addresses are not covered by any allowlist
    /// entry. The reason string lists which addresses failed.
    UnauthorizedAddress(String),
    /// A resolved address is in a special range (loopback / link-local
    /// / unique-local / unspecified) and only a hostname-form entry
    /// authorizes it. Per §4.3.3 rule 7, special ranges require an
    /// IP- or CIDR-form entry.
    SpecialRangeNeedsIpAuth(String),
}

impl GateDenial {
    pub(crate) fn reason(&self) -> String {
        match self {
            GateDenial::MasterSwitchOff => {
                "delegated pull is disabled on this daemon (set [delegation] \
                 allow_delegated_pull = true to enable)"
                    .to_string()
            }
            GateDenial::InvalidHost(host) => {
                format!("invalid source host '{host}'")
            }
            GateDenial::InvalidPort(port) => {
                format!("source port {port} is reserved and not connectable")
            }
            GateDenial::UnresolvableHost { host, .. } => {
                format!("could not resolve source host '{host}'")
            }
            GateDenial::UnauthorizedAddress(detail) => {
                format!("source not in allowlist: {detail}")
            }
            GateDenial::SpecialRangeNeedsIpAuth(detail) => {
                format!(
                    "source resolves to a special-range address that requires \
                     IP- or CIDR-form authorization (not a hostname entry): {detail}"
                )
            }
        }
    }

    /// cr-r49-5: the I/O kind of the transport failure behind this
    /// denial — a name lookup's, when it gave one. Every other denial is
    /// one the daemon means, and has none.
    pub(crate) fn io_kind(&self) -> Option<std::io::ErrorKind> {
        match self {
            GateDenial::UnresolvableHost { kind, .. } => *kind,
            _ => None,
        }
    }

    /// The denial of a lookup of `host` that found no address.
    fn unresolvable(host: &str) -> Self {
        GateDenial::UnresolvableHost {
            host: host.to_string(),
            kind: None,
        }
    }
}

/// Parse one allowlist entry from raw config text. Tries CIDR first
/// (because `192.168.1.0/24` parses as a hostname under the IDNA
/// liberal policy), then bare IP, then falls back to hostname.
///
/// Hostnames are normalized: lowercased, trailing dot stripped, IDNA
/// punycode normalization applied. Returns a clear error string on
/// failure (so config-load errors point at the offending entry).
pub(crate) fn parse_allow_entry(raw: &str) -> Result<AllowEntry> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty entry in allowed_source_hosts");
    }

    // Try CIDR first — it's the only form containing '/'.
    if trimmed.contains('/') {
        let net: IpNet = trimmed
            .parse()
            .map_err(|e| eyre::eyre!("invalid CIDR '{trimmed}': {e}"))?;
        return Ok(AllowEntry::Cidr(net));
    }

    // An address, in brackets or not, read as the client reads it
    // (ipv6-zone-three-readings). An entry names an address, never the
    // interface it is reached through: it is matched whatever interface
    // that is (cr-r49-6, `"fe80::1"` allows a source written
    // `fe80::1%eth0`). So an entry written WITH an interface cannot be
    // what it says — no entry can limit an address to one interface — and
    // read as the bare address it would admit that address on every link,
    // where it can be another machine: more than was written, which an
    // allowlist must never admit. It stops the daemon at start, saying to
    // write the address alone. (It was kept as a host name, which allows
    // no address of the ranges a zone belongs to: the daemon started, and
    // allowed nothing.)
    if let Some(literal) = blit_core::remote::endpoint::ip_literal(trimmed) {
        if let Some(zone) = literal.zone {
            bail!(
                "'{trimmed}' names the interface `{zone}`: an entry names an address, and is \
                 matched whatever interface the address is reached through — an entry cannot \
                 limit an address to one interface. Write the address without its zone: \
                 \"{ip}\"",
                ip = literal.ip
            );
        }
        return Ok(AllowEntry::BareIp(normalize_ip(literal.ip)));
    }
    if trimmed.contains('%') {
        bail!(
            "'{trimmed}' is not an address with a zone (an IPv6 address, then `%` and its \
             interface: fe80::1%eth0), and no host name holds a `%`"
        );
    }

    // Fall through to hostname.
    let hostname = normalize_hostname(trimmed)
        .map_err(|e| eyre::eyre!("invalid hostname '{trimmed}': {e}"))?;
    Ok(AllowEntry::Hostname(hostname))
}

/// Normalize a hostname per §4.3.3 rule 1: lowercase, strip trailing
/// dot, apply IDNA punycode. Returns the ASCII (punycode) form.
pub(crate) fn normalize_hostname(raw: &str) -> std::result::Result<String, String> {
    let mut s = raw.trim();
    // Strip a single trailing dot — `server.lan.` and `server.lan`
    // are equivalent.
    if let Some(stripped) = s.strip_suffix('.') {
        s = stripped;
    }
    if s.is_empty() {
        return Err("hostname is empty after normalization".to_string());
    }
    // IDNA conversion to ASCII (punycode). `idna::domain_to_ascii_strict`
    // rejects names that would round-trip differently and gives us a
    // stable comparison form.
    let ascii = idna::domain_to_ascii(s).map_err(|e| format!("IDNA failure: {e}"))?;
    Ok(ascii.to_ascii_lowercase())
}

/// Normalize an IP for comparison: flatten IPv4-mapped IPv6 to its
/// IPv4 form (per §4.3.3 rule 6).
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Special ranges that require IP- or CIDR-form authorization (R25-F3).
/// Hostname-form allowlist entries cannot authorize these even if the
/// hostname matches.
pub(crate) fn is_special_range(ip: IpAddr) -> bool {
    let normalized = normalize_ip(ip);
    match normalized {
        IpAddr::V4(v4) => {
            v4.is_loopback()              // 127.0.0.0/8
                || v4.is_link_local()     // 169.254.0.0/16
                || v4.is_unspecified()    // 0.0.0.0
                || v4.octets()[0] == 0 // 0.0.0.0/8 ("this network")
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()              // ::1
                || v6.is_unspecified()    // ::
                || v6.segments()[0] & 0xffc0 == 0xfe80   // fe80::/10 link-local
                || v6.segments()[0] & 0xfe00 == 0xfc00 // fc00::/7 unique-local
        }
    }
}

/// True iff the resolved IP is covered by some IP-form or CIDR-form
/// entry in the allowlist. Hostname entries don't count.
fn matched_by_ip_form(ip: IpAddr, entries: &[AllowEntry]) -> bool {
    let normalized = normalize_ip(ip);
    entries.iter().any(|e| match e {
        AllowEntry::Hostname(_) => false,
        AllowEntry::Cidr(net) => net.contains(&normalized),
        AllowEntry::BareIp(literal) => *literal == normalized,
    })
}

/// True iff the (post-normalization) hostname matches some hostname
/// entry in the allowlist.
fn matched_by_hostname(hostname: &str, entries: &[AllowEntry]) -> bool {
    entries.iter().any(|e| match e {
        AllowEntry::Hostname(h) => h == hostname,
        _ => false,
    })
}

/// The locator the gate inspects. Decoupled from the proto type so
/// tests can construct one directly without touching tonic.
#[derive(Debug, Clone)]
pub(crate) struct LocatorView<'a> {
    pub(crate) host: &'a str,
    pub(crate) port: u16,
}

/// Resolver trait so tests can simulate DNS rebinding (resolver
/// returns A on the first call, B on the second).
///
/// cr-r49-6: it answers with socket addresses, as the system's resolver
/// does — an IPv6 address with its zone (`fe80::1%lo` is `[fe80::1%1]`).
/// It answered with bare IPs, and the zone a link-local source is reached
/// by was gone before the gate had looked at it.
#[async_trait::async_trait]
pub(crate) trait HostResolver: Send + Sync {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>>;
}

/// Production resolver — uses tokio's stdlib-backed lookup. The port
/// is folded in only because `lookup_host` requires a `host:port`
/// string; the returned addresses are what the gate validates.
pub(crate) struct StdResolver;

/// audit-1: bound DNS resolution in the delegation gate. A
/// slow/black-holed resolver would otherwise stall the `DelegatedPull`
/// handler for the OS resolver's own timeout (5-30s+). 10s is generous
/// for a healthy resolver while bounding the worst case.
const DNS_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[async_trait::async_trait]
impl HostResolver for StdResolver {
    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let lookup = tokio::net::lookup_host((host, port));
        let addrs = crate::net_timeout::within(DNS_RESOLVE_TIMEOUT, lookup)
            .await
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("DNS resolution of '{host}' timed out after {DNS_RESOLVE_TIMEOUT:?}"),
                )
            })??;
        Ok(addrs.collect())
    }
}

/// A resolved address as the gate keeps it: an IPv4-mapped IPv6 address
/// as its IPv4 form (§4.3.3 rule 6), and an IPv6 address with its zone
/// (cr-r49-6) — at the locator's port.
fn normalize_addr(addr: SocketAddr, port: u16) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), port),
            None => SocketAddr::V6(std::net::SocketAddrV6::new(
                *v6.ip(),
                port,
                v6.flowinfo(),
                v6.scope_id(),
            )),
        },
        SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V4(*v4.ip()), port),
    }
}

/// Validate the locator against the gate config, resolving the host
/// once and binding the outbound connection to the chosen address.
/// Returns the `SocketAddr` the handler connects to — the resolved
/// address, an IPv6 address's zone with it (cr-r49-6), at the locator's
/// port — or a `GateDenial` describing why delegation was refused.
pub(crate) async fn validate_source<R: HostResolver + ?Sized>(
    config: &DelegationConfig,
    locator: &LocatorView<'_>,
    resolver: &R,
) -> std::result::Result<SocketAddr, GateDenial> {
    if !config.allow_delegated_pull {
        return Err(GateDenial::MasterSwitchOff);
    }

    if locator.host.trim().is_empty() {
        return Err(GateDenial::InvalidHost(locator.host.to_string()));
    }

    // audit-1: reject the IANA-reserved port 0 at the gate, before any
    // DNS resolution or outbound connection. Port 0 is never a valid
    // delegation target — fail fast with a clear reason rather than
    // letting it fall through to a resolve/connect that would error
    // opaquely (or, on some stacks, bind an ephemeral port).
    if locator.port == 0 {
        return Err(GateDenial::InvalidPort(locator.port));
    }

    // Locator's host can be a literal IP (with or without brackets) or
    // a hostname. Normalize either way.
    let unbracketed = locator
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(locator.host);

    // ipv6-zone-three-readings: an address is read as the client reads it.
    // One with a zone is an address, never a host name: its zone is given
    // to the system's resolver as written — a host name's normalizing
    // lowercased an interface's name — and no host-name entry matches it.
    let (normalized_hostname, literal_ip): (Option<String>, Option<IpAddr>) =
        match blit_core::remote::endpoint::ip_literal(locator.host) {
            Some(literal) if literal.zone.is_none() => (None, Some(normalize_ip(literal.ip))),
            Some(_) => (None, None),
            None => match normalize_hostname(unbracketed) {
                Ok(h) => (Some(h), None),
                Err(_) => return Err(GateDenial::InvalidHost(locator.host.to_string())),
            },
        };

    // Resolution. For a literal IP we skip DNS entirely. (A literal with a
    // zone, `fe80::1%eth0`, is no `IpAddr`: the system's resolver reads
    // it, and answers with the zone.)
    let resolved: Vec<SocketAddr> = if let Some(ip) = literal_ip {
        vec![SocketAddr::new(ip, locator.port)]
    } else {
        let host = normalized_hostname.as_deref().unwrap_or(unbracketed);
        match resolver.resolve(host, locator.port).await {
            Ok(addrs) if !addrs.is_empty() => addrs
                .into_iter()
                .map(|addr| normalize_addr(addr, locator.port))
                .collect(),
            Ok(_) => return Err(GateDenial::unresolvable(host)),
            Err(err) => {
                return Err(GateDenial::UnresolvableHost {
                    host: host.to_string(),
                    kind: Some(err.kind()),
                })
            }
        }
    };

    // If the allowlist is empty AND the master switch is on, the
    // operator has explicitly opted into "any host" — accept the
    // first resolved address.
    if config.allowed_source_hosts.is_empty() {
        return resolved
            .into_iter()
            .next()
            .ok_or_else(|| GateDenial::unresolvable(unbracketed));
    }

    // For each resolved address, decide whether the allowlist
    // authorizes it:
    //
    //   * if the address is in a special range, ONLY an IP- or
    //     CIDR-form entry can authorize it (R25-F3);
    //   * otherwise, either an IP/CIDR match OR (for a name-based
    //     locator) a hostname entry that matches the normalized
    //     hostname is enough.
    let hostname_matches = match &normalized_hostname {
        Some(h) => matched_by_hostname(h, &config.allowed_source_hosts),
        None => false,
    };

    // cr-r49-6: an address is matched against the allowlist without its
    // zone — an entry names an address, never the interface it is reached
    // on (`fe80::1` allows `fe80::1%eth0`). The zone is kept for the dial.
    let mut chosen: Option<SocketAddr> = None;
    for addr in &resolved {
        let ip = addr.ip();
        let by_ip = matched_by_ip_form(ip, &config.allowed_source_hosts);
        if is_special_range(ip) && !by_ip {
            return Err(GateDenial::SpecialRangeNeedsIpAuth(format!(
                "{} resolved to {} which is in a special range and was not \
                 authorized by an IP/CIDR entry (hostname entries do not \
                 authorize special ranges)",
                normalized_hostname.as_deref().unwrap_or(unbracketed),
                ip
            )));
        }
        if !by_ip && !hostname_matches {
            return Err(GateDenial::UnauthorizedAddress(format!(
                "{} resolved to {} which matches no allowlist entry",
                normalized_hostname.as_deref().unwrap_or(unbracketed),
                ip
            )));
        }
        if chosen.is_none() {
            chosen = Some(*addr);
        }
    }

    chosen.ok_or_else(|| GateDenial::unresolvable(unbracketed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    /// Test resolver that returns scripted responses, advancing the
    /// script on each call. Used for the DNS-rebinding test.
    struct ScriptedResolver {
        script: Mutex<Vec<Vec<IpAddr>>>,
    }

    impl ScriptedResolver {
        fn new(responses: Vec<Vec<IpAddr>>) -> Self {
            Self {
                script: Mutex::new(responses),
            }
        }
    }

    #[async_trait::async_trait]
    impl HostResolver for ScriptedResolver {
        async fn resolve(&self, _host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
            let mut s = self.script.lock().unwrap();
            if s.is_empty() {
                return Err(std::io::Error::other("ScriptedResolver exhausted"));
            }
            Ok(s.remove(0)
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect())
        }
    }

    /// A resolver that answers every lookup with the addresses it holds,
    /// exactly — an IPv6 address with its zone among them, at any port.
    struct AnswersWith(Vec<SocketAddr>);

    #[async_trait::async_trait]
    impl HostResolver for AnswersWith {
        async fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            Ok(self.0.clone())
        }
    }

    fn ip4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<Ipv4Addr>().unwrap())
    }

    // ── parse_allow_entry ────────────────────────────────────────────

    #[test]
    fn parse_hostname_entry_lowercases_and_strips_trailing_dot() {
        let entry = parse_allow_entry("Server-A.LAN.").unwrap();
        assert_eq!(entry, AllowEntry::Hostname("server-a.lan".to_string()));
    }

    #[test]
    fn parse_cidr_v4() {
        let entry = parse_allow_entry("10.0.0.0/8").unwrap();
        match entry {
            AllowEntry::Cidr(net) => assert_eq!(net.to_string(), "10.0.0.0/8"),
            _ => panic!("expected Cidr"),
        }
    }

    /// ipv6-zone-three-readings: an entry written with a zone — by name
    /// or by number, in brackets or not — stops the daemon at start, saying
    /// to write the address alone: an entry is matched whatever interface
    /// its address is reached through, and cannot limit it to one. Read as
    /// the bare address, it would admit that address on every link — more
    /// than was written. (It was kept as a host name, and allowed nothing.)
    /// The address alone is the entry, and allows a source written with a
    /// zone (cr-r49-6). A `%` that makes no address with a zone stops the
    /// daemon at start too: no host name holds one.
    #[tokio::test]
    async fn an_entry_with_a_zone_stops_the_daemon_and_says_to_write_the_address_alone() {
        for (entry, alone) in [
            ("fe80::1%eth0", "fe80::1"),
            ("[fe80::1%eth0]", "fe80::1"),
            ("fe80::1%2", "fe80::1"),
            ("[fe80::1%2]", "fe80::1"),
            ("::1%lo", "::1"),
        ] {
            let refused = format!("{:#}", parse_allow_entry(entry).unwrap_err());
            let zone = entry.trim_end_matches(']').rsplit('%').next().unwrap();
            assert_eq!(
                refused,
                format!(
                    "'{entry}' names the interface `{zone}`: an entry names an address, and \
                     is matched whatever interface the address is reached through — an entry \
                     cannot limit an address to one interface. Write the address without its \
                     zone: \"{alone}\""
                ),
                "{entry}"
            );
            // What it says to write is an entry.
            assert_eq!(
                parse_allow_entry(alone).unwrap(),
                AllowEntry::BareIp(alone.parse().unwrap()),
                "{entry}"
            );
        }
        for entry in ["fe80::1%", "10.0.0.1%eth0", "host.lan%eth0", "%eth0"] {
            assert!(parse_allow_entry(entry).is_err(), "{entry}");
        }

        // The address alone allows a source written with a zone, by name
        // or by number; the zone the resolver answered is kept.
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            0,
            0,
            7,
        ));
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("fe80::1").unwrap()],
        };
        for host in ["fe80::1%eth7", "[fe80::1%7]"] {
            let approved = validate_source(
                &cfg,
                &LocatorView { host, port: 9031 },
                &AnswersWith(vec![scoped]),
            )
            .await
            .unwrap_or_else(|denial| panic!("{host}: {denial:?}"));
            assert_eq!(
                approved,
                SocketAddr::V6(std::net::SocketAddrV6::new(
                    "fe80::1".parse().unwrap(),
                    9031,
                    0,
                    7
                )),
                "{host}"
            );
        }
    }

    /// ipv6-zone-three-readings: a source written with a zone is an address
    /// — no host-name entry matches it — and its zone goes to the resolver
    /// as written: a host name's normalizing lowercased an interface's
    /// name, which the client's own connection does not. The entry naming
    /// its address allows it, the zone the resolver answered kept.
    #[tokio::test]
    async fn a_source_with_a_zone_is_an_address_and_its_zone_is_read_as_written() {
        struct Records(Mutex<Vec<String>>, SocketAddr);
        #[async_trait::async_trait]
        impl HostResolver for Records {
            async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
                self.0.lock().unwrap().push(host.to_string());
                Ok(vec![self.1])
            }
        }
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            0,
            0,
            7,
        ));
        let resolver = Records(Mutex::new(Vec::new()), scoped);
        let locator = LocatorView {
            host: "[fe80::1%Eth7]",
            port: 9031,
        };
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("fe80::1").unwrap()],
        };
        let approved = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_or_else(|denial| panic!("{denial:?}"));
        assert_eq!(
            approved,
            SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                9031,
                0,
                7
            ))
        );
        assert_eq!(*resolver.0.lock().unwrap(), ["fe80::1%Eth7"]);
    }

    #[test]
    fn parse_cidr_v6() {
        let entry = parse_allow_entry("fd00::/8").unwrap();
        assert!(matches!(entry, AllowEntry::Cidr(_)));
    }

    #[test]
    fn parse_bare_ipv4() {
        let entry = parse_allow_entry("127.0.0.1").unwrap();
        assert_eq!(entry, AllowEntry::BareIp(ip4("127.0.0.1")));
    }

    #[test]
    fn parse_bare_ipv6() {
        let entry = parse_allow_entry("::1").unwrap();
        assert!(matches!(entry, AllowEntry::BareIp(IpAddr::V6(_))));
    }

    #[test]
    fn parse_bracketed_ipv6() {
        let entry = parse_allow_entry("[::1]").unwrap();
        assert!(matches!(entry, AllowEntry::BareIp(IpAddr::V6(_))));
    }

    #[test]
    fn parse_invalid_cidr_fails() {
        let err = parse_allow_entry("10.0.0.0/99").unwrap_err();
        assert!(err.to_string().contains("invalid CIDR"));
    }

    #[test]
    fn parse_empty_fails() {
        assert!(parse_allow_entry("   ").is_err());
    }

    // ── is_special_range ─────────────────────────────────────────────

    #[test]
    fn loopback_is_special() {
        assert!(is_special_range(ip4("127.0.0.1")));
        assert!(is_special_range(ip4("127.255.255.255")));
        assert!(is_special_range("::1".parse().unwrap()));
    }

    #[test]
    fn link_local_is_special() {
        assert!(is_special_range(ip4("169.254.1.1")));
        assert!(is_special_range("fe80::1".parse().unwrap()));
    }

    #[test]
    fn unique_local_v6_is_special() {
        assert!(is_special_range("fd00::1".parse().unwrap()));
        assert!(is_special_range("fc00::1".parse().unwrap()));
    }

    #[test]
    fn unspecified_is_special() {
        assert!(is_special_range(ip4("0.0.0.0")));
        assert!(is_special_range("::".parse().unwrap()));
    }

    #[test]
    fn public_ip_is_not_special() {
        assert!(!is_special_range(ip4("1.2.3.4")));
        assert!(!is_special_range(ip4("8.8.8.8")));
        assert!(!is_special_range("2606:4700::".parse().unwrap()));
    }

    #[test]
    fn ipv4_mapped_ipv6_normalized_for_specialness() {
        // ::ffff:127.0.0.1 should be treated as 127.0.0.1.
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(is_special_range(mapped));
    }

    // ── validate_source: master switch + empty allowlist ─────────────

    fn fixed_resolver(addrs: Vec<IpAddr>) -> ScriptedResolver {
        ScriptedResolver::new(vec![addrs])
    }

    #[tokio::test]
    async fn master_switch_off_denies_immediately() {
        let cfg = DelegationConfig::default();
        let resolver = fixed_resolver(vec![ip4("1.2.3.4")]);
        let locator = LocatorView {
            host: "example.com",
            port: 9031,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert_eq!(err, GateDenial::MasterSwitchOff);
    }

    /// audit-1: port 0 is rejected at the gate, before DNS. The resolver
    /// has no scripted responses, so had the gate reached resolution it
    /// would surface `UnresolvableHost` — asserting `InvalidPort` proves
    /// the port-0 check fires first (no DNS, no outbound connect).
    #[tokio::test]
    async fn port_zero_rejected_before_dns() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true, // past the master switch
            allowed_source_hosts: vec![],
        };
        let resolver = ScriptedResolver::new(vec![]);
        let locator = LocatorView {
            host: "example.com",
            port: 0,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert_eq!(err, GateDenial::InvalidPort(0));
    }

    // ── DNS rebinding (audit-6f) ─────────────────────────────────────

    /// audit-6 item 6: the gate's rebinding mitigation is "resolve once,
    /// bind the validated IP." A malicious resolver that returns an
    /// allowlisted IP on the first lookup and an internal/special-range
    /// IP on a hypothetical second lookup must not be able to redirect
    /// the connect — `validate_source` returns the FIRST, validated IP
    /// and never consults the second answer.
    #[tokio::test]
    async fn validate_source_binds_first_resolution_against_rebind() {
        let safe = ip4("203.0.113.10"); // public, authorized by the hostname entry
        let rebind = ip4("169.254.169.254"); // link-local metadata endpoint
        let resolver = ScriptedResolver::new(vec![vec![safe], vec![rebind]]);
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("rebind.test").unwrap()],
        };
        let locator = LocatorView {
            host: "rebind.test",
            port: 9031,
        };

        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(
            sa,
            SocketAddr::new(safe, 9031),
            "the gate must bind the first, validated resolution"
        );

        // The malicious second answer is still queued — proving the gate
        // resolved exactly once. Had it re-resolved, this is the address
        // it would have connected to.
        let leftover = resolver.resolve("rebind.test", 9031).await.unwrap();
        assert_eq!(
            leftover,
            vec![SocketAddr::new(rebind, 9031)],
            "the second (malicious) resolution must remain unconsumed by the gate"
        );
    }

    /// audit-6 item 6 (converse): the gate decides on the FIRST
    /// resolution only. If the first answer is unauthorized (here a
    /// special-range IP that a hostname entry cannot authorize), the gate
    /// denies — even though a later resolution would have been fine. A
    /// gate that re-resolved at connect time could be tricked the other
    /// way; this locks in single-resolution semantics.
    #[tokio::test]
    async fn validate_source_decides_on_first_resolution_only() {
        let first = ip4("169.254.169.254"); // special range; hostname entry can't authorize
        let benign_second = ip4("203.0.113.10");
        let resolver = ScriptedResolver::new(vec![vec![first], vec![benign_second]]);
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("rebind.test").unwrap()],
        };
        let locator = LocatorView {
            host: "rebind.test",
            port: 9031,
        };

        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert!(
            matches!(err, GateDenial::SpecialRangeNeedsIpAuth(_)),
            "first resolution to a special range must be denied, got: {err:?}"
        );
        // The benign second answer was never consulted.
        let leftover = resolver.resolve("rebind.test", 9031).await.unwrap();
        assert_eq!(leftover, vec![SocketAddr::new(benign_second, 9031)]);
    }

    /// cr-r49-6: the address the gate approves is the address it answers
    /// with, its zone with it — whether the allowlist is open, names the
    /// address's range, or names the address itself, which it matches
    /// without the zone. It answered with `[fe80::1]`, the interface gone.
    #[tokio::test]
    async fn the_gate_answers_with_the_zone_of_the_address_it_approved() {
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            0,
            0,
            7,
        ));
        let resolver = AnswersWith(vec![scoped]);
        let locator = LocatorView {
            host: "fe80::1%eth7",
            port: 9031,
        };
        for allowed in [
            vec![],
            vec!["fe80::/10"],
            vec!["fe80::1"],
            vec!["[fe80::1]"],
        ] {
            let cfg = DelegationConfig {
                allow_delegated_pull: true,
                allowed_source_hosts: allowed
                    .iter()
                    .map(|entry| parse_allow_entry(entry).unwrap())
                    .collect(),
            };
            let approved = validate_source(&cfg, &locator, &resolver)
                .await
                .unwrap_or_else(|denial| panic!("{allowed:?}: {denial:?}"));
            let SocketAddr::V6(approved) = approved else {
                panic!("{allowed:?}: {approved}");
            };
            assert_eq!(IpAddr::V6(*approved.ip()), scoped.ip(), "{allowed:?}");
            assert_eq!(approved.port(), 9031, "{allowed:?}");
            assert_eq!(approved.scope_id(), 7, "{allowed:?}: the zone is kept");
        }
        // Another address is not allowed by this one's entry, zone or not.
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("fe80::2").unwrap()],
        };
        assert!(matches!(
            validate_source(&cfg, &locator, &resolver).await,
            Err(GateDenial::SpecialRangeNeedsIpAuth(_))
        ));
        // An IPv4-mapped answer is still kept as its IPv4 form.
        let mapped = AnswersWith(vec!["[::ffff:10.1.2.3]:0".parse().unwrap()]);
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        let locator = LocatorView {
            host: "host.lan",
            port: 9031,
        };
        assert_eq!(
            validate_source(&cfg, &locator, &mapped).await.unwrap(),
            "10.1.2.3:9031".parse::<SocketAddr>().unwrap()
        );
    }

    /// cr-r49-6, as the review found it: on Linux the system's resolver
    /// reads `fe80::1%lo` as `[fe80::1%<lo's index>]`, and the gate's
    /// answer keeps that index. Said aloud, and not run, elsewhere.
    #[tokio::test]
    async fn a_link_local_source_named_with_its_interface_is_answered_with_it() {
        let Some(lo) = std::fs::read_to_string("/sys/class/net/lo/ifindex")
            .ok()
            .and_then(|index| index.trim().parse::<u32>().ok())
        else {
            eprintln!(
                "SKIPPED: no /sys/class/net/lo/ifindex here, so no loopback interface \
                 index to name a link-local address by (this guard runs on Linux)"
            );
            return;
        };
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("fe80::/10").unwrap()],
        };
        let locator = LocatorView {
            host: "fe80::1%lo",
            port: 9031,
        };
        let approved = validate_source(&cfg, &locator, &StdResolver)
            .await
            .expect("a link-local address on the loopback is allowed");
        assert_eq!(
            approved,
            SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::1".parse().unwrap(),
                9031,
                0,
                lo
            )),
            "the address, with the loopback's index as its zone"
        );
    }

    /// A resolver whose every lookup fails with `kind`.
    struct FailingResolver(std::io::ErrorKind);

    #[async_trait::async_trait]
    impl HostResolver for FailingResolver {
        async fn resolve(&self, _host: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            Err(std::io::Error::new(self.0, "lookup failed"))
        }
    }

    /// cr-r49-5: a name that does not resolve is refused with the kind of
    /// the resolver's failure — a lookup that timed out is a transport's
    /// failure, as a fact; a name with no address is none. Every other
    /// denial is one the daemon means, and carries no kind.
    #[tokio::test]
    async fn an_unresolvable_source_carries_the_kind_of_its_lookup_failure() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![],
        };
        let locator = LocatorView {
            host: "source.lan",
            port: 9031,
        };
        let timed_out = FailingResolver(std::io::ErrorKind::TimedOut);
        let err = validate_source(&cfg, &locator, &timed_out)
            .await
            .unwrap_err();
        assert_eq!(err.io_kind(), Some(std::io::ErrorKind::TimedOut));
        assert_eq!(err.reason(), "could not resolve source host 'source.lan'");

        let no_address = fixed_resolver(vec![]);
        let err = validate_source(&cfg, &locator, &no_address)
            .await
            .unwrap_err();
        assert_eq!(err, GateDenial::unresolvable("source.lan"));
        assert_eq!(err.io_kind(), None);

        for meant in [
            GateDenial::MasterSwitchOff,
            GateDenial::InvalidHost("x".into()),
            GateDenial::InvalidPort(0),
            GateDenial::UnauthorizedAddress("x".into()),
            GateDenial::SpecialRangeNeedsIpAuth("x".into()),
        ] {
            assert_eq!(meant.io_kind(), None, "{meant:?}");
        }
    }

    #[tokio::test]
    async fn master_switch_on_with_empty_allowlist_accepts_any() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![],
        };
        let resolver = fixed_resolver(vec![ip4("1.2.3.4")]);
        let locator = LocatorView {
            host: "example.com",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("1.2.3.4"));
        assert_eq!(sa.port(), 9031);
    }

    // ── hostname / CIDR / bare-IP matching ───────────────────────────

    #[tokio::test]
    async fn hostname_entry_authorizes_public_ip() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("server-a.lan").unwrap()],
        };
        let resolver = fixed_resolver(vec![ip4("203.0.113.10")]);
        let locator = LocatorView {
            host: "Server-A.LAN.",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("203.0.113.10"));
    }

    #[tokio::test]
    async fn cidr_entry_authorizes_address_inside_range() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        let resolver = fixed_resolver(vec![ip4("10.5.6.7")]);
        let locator = LocatorView {
            host: "host.lan",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("10.5.6.7"));
    }

    #[tokio::test]
    async fn cidr_entry_rejects_address_outside_range() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        let resolver = fixed_resolver(vec![ip4("11.0.0.1")]);
        let locator = LocatorView {
            host: "host.lan",
            port: 9031,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert!(matches!(err, GateDenial::UnauthorizedAddress(_)));
    }

    #[tokio::test]
    async fn multi_a_record_with_one_outside_allowlist_denied() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        // Two A records: one inside the CIDR, one outside.
        let resolver = fixed_resolver(vec![ip4("10.1.2.3"), ip4("11.0.0.1")]);
        let locator = LocatorView {
            host: "multi.lan",
            port: 9031,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert!(matches!(err, GateDenial::UnauthorizedAddress(_)));
    }

    // ── R25-F3: special-range IP-form rule ───────────────────────────

    #[tokio::test]
    async fn hostname_only_entry_does_not_authorize_loopback() {
        // evil.example.com is in the hostname allowlist but resolves to
        // 127.0.0.1. The gate must deny — this is the SSRF-via-DNS
        // scenario.
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("evil.example.com").unwrap()],
        };
        let resolver = fixed_resolver(vec![ip4("127.0.0.1")]);
        let locator = LocatorView {
            host: "evil.example.com",
            port: 9031,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert!(
            matches!(err, GateDenial::SpecialRangeNeedsIpAuth(_)),
            "expected SpecialRangeNeedsIpAuth, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cidr_authorizing_loopback_permits_when_combined_with_hostname() {
        // Same hostname, but operator explicitly added 127.0.0.0/8 as
        // a CIDR entry. Now the loopback resolution is permitted.
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![
                parse_allow_entry("evil.example.com").unwrap(),
                parse_allow_entry("127.0.0.0/8").unwrap(),
            ],
        };
        let resolver = fixed_resolver(vec![ip4("127.0.0.1")]);
        let locator = LocatorView {
            host: "evil.example.com",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("127.0.0.1"));
    }

    #[tokio::test]
    async fn bare_ip_loopback_entry_permits_loopback_locator() {
        // Operator pinned 127.0.0.1 as a bare-IP entry; locator is the
        // literal IP.
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("127.0.0.1").unwrap()],
        };
        let resolver = ScriptedResolver::new(vec![]); // shouldn't be called
        let locator = LocatorView {
            host: "127.0.0.1",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("127.0.0.1"));
    }

    #[tokio::test]
    async fn link_local_v6_requires_ip_form() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("router.local").unwrap()],
        };
        let resolver = fixed_resolver(vec!["fe80::1".parse().unwrap()]);
        let locator = LocatorView {
            host: "router.local",
            port: 9031,
        };
        let err = validate_source(&cfg, &locator, &resolver)
            .await
            .unwrap_err();
        assert!(matches!(err, GateDenial::SpecialRangeNeedsIpAuth(_)));
    }

    // ── DNS-rebinding mitigation ────────────────────────────────────

    #[tokio::test]
    async fn validates_and_returns_first_resolution_dns_rebinding_safe() {
        // The resolver script offers two different responses across
        // calls. We must only call it once, and the SocketAddr we
        // return is the address that was validated.
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        let resolver = ScriptedResolver::new(vec![
            vec![ip4("10.1.2.3")],  // first call: in-range (validated + bound)
            vec![ip4("127.0.0.1")], // second call: would-be rebind to loopback
        ]);
        let locator = LocatorView {
            host: "rebinder.lan",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("10.1.2.3"));
        // The second response in the script should still be there —
        // we only resolved once.
        let remaining = resolver.script.lock().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0], vec![ip4("127.0.0.1")]);
    }

    // ── Public IP via hostname-only entry (R25-F3 happy path) ────────

    #[tokio::test]
    async fn public_ip_authorized_by_hostname_entry_only() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("server-a.lan").unwrap()],
        };
        let resolver = fixed_resolver(vec![ip4("1.2.3.4")]);
        let locator = LocatorView {
            host: "server-a.lan",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("1.2.3.4"));
    }

    // ── Bracketed IPv6 + IPv4-mapped IPv6 ────────────────────────────

    #[tokio::test]
    async fn bracketed_ipv6_locator_parses() {
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("::1").unwrap()],
        };
        let resolver = ScriptedResolver::new(vec![]);
        let locator = LocatorView {
            host: "[::1]",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert!(matches!(sa.ip(), IpAddr::V6(_)));
    }

    #[tokio::test]
    async fn ipv4_mapped_v6_resolution_normalized_then_matched() {
        // Resolver returns ::ffff:10.1.2.3 (IPv4-mapped IPv6); operator
        // wrote 10.0.0.0/8 in the allowlist. The mapping should flatten
        // and the match should succeed.
        let mapped: IpAddr = "::ffff:10.1.2.3".parse().unwrap();
        let cfg = DelegationConfig {
            allow_delegated_pull: true,
            allowed_source_hosts: vec![parse_allow_entry("10.0.0.0/8").unwrap()],
        };
        let resolver = fixed_resolver(vec![mapped]);
        let locator = LocatorView {
            host: "host.lan",
            port: 9031,
        };
        let sa = validate_source(&cfg, &locator, &resolver).await.unwrap();
        assert_eq!(sa.ip(), ip4("10.1.2.3"));
    }
}
