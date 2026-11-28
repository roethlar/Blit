use std::path::{Path, PathBuf};

use eyre::{bail, eyre, Result};

/// Canonical remote path variants.
#[derive(Debug, Clone)]
pub enum RemotePath {
    /// Addressed via `server:/module/...`
    Module { module: String, rel_path: PathBuf },
    /// Addressed via `server://...` (default root/export)
    Root { rel_path: PathBuf },
    /// Discovery form (`server` or `server:port`)
    Discovery,
}

/// Why [`RemoteEndpoint::parse`] read an input as not remote at all —
/// carried as a type, so a caller tells the cases apart by it and never by
/// the error's words (D-2026-11-24-1), which may hold the input itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRemote {
    /// The input is a local path.
    LocalPath,
    /// A remote-shaped input written with backslashes; the input as given.
    Backslashes(String),
}

impl std::fmt::Display for NotRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalPath => f.write_str("input appears to be a local path"),
            Self::Backslashes(got) => write!(
                f,
                "remote paths must use forward slashes, not backslashes.\n\
                 Example: server:/module/path or server://path\n\
                 Got: {got}"
            ),
        }
    }
}

impl std::error::Error for NotRemote {}

/// Why the daemon's part of an operand — what stands before its path, or
/// the whole of a bare host — names no address (ipv6-unbracketed-misread).
/// Carried as a type, so a caller tells the cases apart by it and never by
/// the error's words (D-2026-11-24-1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressRefusal {
    /// The host holds a `:` that is not the one before its port: an IPv6
    /// address written without its brackets. Which of its groups is a port
    /// nobody can tell (`fd00::1:2`), so no address is ever taken from it.
    Unbracketed {
        /// The daemon's part, as typed.
        typed: String,
        /// What follows its last `:` is nothing or a port number: the
        /// text has the shape of `HOST:PORT` or `HOST:`, a daemon's
        /// address. A bare word of any other shape (`a:b:c`) is a local
        /// name to a transfer, as it was before an address with brackets
        /// was required.
        ends_like_an_address: bool,
    },
    /// `HOST:PORT:` — a port, then a `:` with nothing after it.
    NothingAfterPort {
        /// The daemon's part, as typed.
        typed: String,
    },
}

impl std::fmt::Display for AddressRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unbracketed { typed, .. } => write!(
                f,
                "'{typed}': a host with a ':' in it is an IPv6 address, and an IPv6 \
                 address is written in brackets: [::1]:/module/path, \
                 [::1]:PORT:/module/path"
            ),
            Self::NothingAfterPort { typed } => {
                let daemon = typed.strip_suffix(':').unwrap_or(typed);
                write!(
                    f,
                    "'{typed}' has nothing after its last ':': a module is written \
                     {daemon}:/module/path, the default root {daemon}://path, and the \
                     daemon alone {daemon}"
                )
            }
        }
    }
}

impl std::error::Error for AddressRefusal {}

/// Parsed representation of a canonical remote endpoint.
#[derive(Debug, Clone)]
pub struct RemoteEndpoint {
    pub host: String,
    pub port: u16,
    pub path: RemotePath,
}

impl RemoteEndpoint {
    /// The one statement of blit's default daemon port (w7-6): the
    /// daemon's bind default, `blit scan`'s display elision, and the
    /// TUI's local-row fallback all reference this constant.
    pub const DEFAULT_PORT: u16 = 9031;

    pub fn parse(raw: &str) -> Result<Self> {
        // cr-uv1-1: what follows the host is a PATH, and a space at the
        // end of a path is part of its last name. The whole text was
        // trimmed here, so `host:/m/report ` named `report` — another
        // file, and `rm` removed it. Only what comes before the host is
        // set aside; a bare host, which holds no path, is trimmed below.
        let trimmed = raw.trim_start();
        if trimmed.trim_end().is_empty() {
            bail!("remote location cannot be empty");
        }

        match check_local_path(trimmed) {
            LocalPathCheck::IsLocal => return Err(NotRemote::LocalPath.into()),
            LocalPathCheck::RemoteWithBackslashes => {
                return Err(NotRemote::Backslashes(trimmed.to_string()).into());
            }
            LocalPathCheck::NotLocal => {}
        }

        if let Some(idx) = trimmed.find("://") {
            // Root export (server://path)
            let host_port = &trimmed[..idx];
            let remainder = &trimmed[idx + 3..];
            let (host, port) = parse_host_port(host_port, Before::Path)?;
            let rel = normalize_relative_path_buf(remainder);
            return Ok(Self {
                host,
                port,
                path: RemotePath::Root { rel_path: rel },
            });
        }

        if let Some(idx) = trimmed.find(":/") {
            // Module export (server:/module/...)
            let host_port = &trimmed[..idx];
            let remainder = &trimmed[idx + 2..];
            let (host, port) = parse_host_port(host_port, Before::Path)?;

            let slash_idx = remainder.find('/').ok_or_else(|| {
                eyre!(
                    "module path must end with '/' (e.g., server:/module/ or server:/module/path)"
                )
            })?;

            let module = &remainder[..slash_idx];
            if module.is_empty() {
                bail!("module name cannot be empty; expected server:/module/...");
            }
            let rest = &remainder[slash_idx + 1..];
            let rel = normalize_relative_path_buf(rest);

            return Ok(Self {
                host,
                port,
                path: RemotePath::Module {
                    module: module.to_string(),
                    rel_path: rel,
                },
            });
        }

        // Discovery (server or server:port)
        let (host, port) = parse_host_port(trimmed.trim_end(), Before::Nothing)?;
        Ok(Self {
            host,
            port,
            path: RemotePath::Discovery,
        })
    }

    /// Where, in an operand [`parse`](Self::parse) reads as holding a
    /// path, the path below the module — or below the default root —
    /// begins: its byte offset in `raw`. What stands before it is the
    /// daemon's part of the operand, separators and all (cr-uv1-4).
    pub fn path_offset(raw: &str) -> Option<usize> {
        let lead = raw.len() - raw.trim_start().len();
        let trimmed = &raw[lead..];
        if let Some(at) = trimmed.find("://") {
            return Some(lead + at + 3);
        }
        let at = trimmed.find(":/")?;
        let module_ends = trimmed[at + 2..].find('/')?;
        Some(lead + at + 2 + module_ends + 1)
    }

    pub fn control_plane_uri(&self) -> String {
        // R58-F10: IPv6 literals must be bracketed in the URI's
        // authority component — by the one builder, which brackets once
        // whether the host came bracketed or not (delegated-ipv6-source-uri).
        control_plane_uri(&self.host, self.port)
    }

    /// Render just the `host[:port]` portion of this endpoint
    /// — drops the module / path suffix. Used by user-facing
    /// hints that reference the host as an argument
    /// (e.g. `blit jobs cancel <host> <id>`), where stitching
    /// the full canonical path back together would be wrong.
    /// Handles bracketed IPv6 via [`display_host`]; preserves
    /// non-default ports.
    pub fn host_port_display(&self) -> String {
        let host = display_host(&self.host);
        if self.port == Self::DEFAULT_PORT {
            host
        } else {
            format!("{}:{}", host, self.port)
        }
    }

    /// Display helper used by CLI for canonical formatting.
    pub fn display(&self) -> String {
        let host = display_host(&self.host);
        let host_port = if self.port == Self::DEFAULT_PORT {
            host
        } else {
            format!("{}:{}", host, self.port)
        };

        match &self.path {
            RemotePath::Module { module, rel_path } => {
                let mut path = format!("{}:/{}", host_port, module);
                if rel_path.as_os_str().is_empty() {
                    path.push('/');
                } else {
                    path.push('/');
                    path.push_str(&rel_path_to_string(rel_path));
                }
                path
            }
            RemotePath::Root { rel_path } => {
                if rel_path.as_os_str().is_empty() {
                    format!("{host_port}://")
                } else {
                    format!("{}://{}", host_port, rel_path_to_string(rel_path))
                }
            }
            RemotePath::Discovery => host_port,
        }
    }
}

/// delegated-ipv6-source-uri: the ONE place a host and a port become what
/// a transport reads — a control-plane URI ([`control_plane_uri`]) or a
/// socket's dial target ([`dial_target`]). A host is taken as anyone writes
/// it: a name, an IPv4 address, an IPv6 address bare or in brackets, with a
/// zone (`fe80::1%eth0`) or not. A name and an IPv4 address never hold a
/// `:`, so a host that does is an IPv6 address.
///
/// The host without its brackets, as the parser stores it.
pub fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
}

/// `host:port` as a URI's authority: an IPv6 address in brackets, once.
pub fn authority(host: &str, port: impl std::fmt::Display) -> String {
    let bare = bare_host(host);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

/// The control plane's URI for `host` and `port`. The validated IPv6
/// literal a delegation dials came in brackets and was bracketed again
/// (`http://[[::1]]:…`), and no daemon-to-daemon transfer from an IPv6
/// source could start.
pub fn control_plane_uri(host: &str, port: u16) -> String {
    format!("http://{}", authority(host, port))
}

/// What a socket dials for `host` and `port` (`TcpStream::connect` takes
/// the text): an address the text names exactly where it can — an IPv6
/// address in brackets, with its zone when the zone is a number — and a
/// name the system resolves otherwise. An IPv6 address with a zone's NAME
/// stays bare: no address text holds a zone's name, and the system's
/// resolver reads it. Data-plane dials wrote `{host}:{port}` — a bare IPv6
/// address reached its socket only through the resolver's reading of the
/// whole text as a name, and a bracketed one as an address; this is one
/// rule for both.
pub fn dial_target(host: &str, port: impl std::fmt::Display) -> String {
    let bare = bare_host(host);
    let named_zone = bare
        .split_once('%')
        .is_some_and(|(_, zone)| zone.is_empty() || !zone.bytes().all(|b| b.is_ascii_digit()));
    if bare.contains(':') && !named_zone {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

/// An IP address as it is written to blit, wherever an address is taken —
/// the client's operands, `blit-daemon --bind`, `allowed_source_hosts`, a
/// delegated source (ipv6-zone-three-readings): an IPv4 address, or an IPv6
/// address bare or in brackets, with or without a zone after a `%` — the
/// interface it is reached through, by name or by number (`fe80::1%eth0`,
/// `fe80::1%2`). The client took a zone by name and by number, the daemon's
/// `--bind` by number alone, and an allowlist entry with a zone was kept as
/// a host name that allowed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpLiteral<'a> {
    /// The address.
    pub ip: std::net::IpAddr,
    /// Its zone as written, never empty; only an IPv6 address has one.
    pub zone: Option<&'a str>,
}

/// `text` read as an [`IpLiteral`]; `None` when it is no address — a host
/// name, an empty zone, a zone on an IPv4 address.
pub fn ip_literal(text: &str) -> Option<IpLiteral<'_>> {
    let bare = bare_host(text);
    match bare.split_once('%') {
        None => bare.parse().ok().map(|ip| IpLiteral { ip, zone: None }),
        Some((addr, zone)) if !zone.is_empty() => {
            addr.parse::<std::net::Ipv6Addr>().ok().map(|ip| IpLiteral {
                ip: std::net::IpAddr::V6(ip),
                zone: Some(zone),
            })
        }
        Some(_) => None,
    }
}

impl IpLiteral<'_> {
    /// The number of the zone: the number written, or the one the system's
    /// resolver reads the zone's name as — the reading a connection to the
    /// address so written gets, since [`dial_target`] leaves a named zone to
    /// that resolver. No name is looked up: what the resolver reads is an
    /// address with a zone. `0` with no zone.
    pub async fn zone_index(&self) -> std::io::Result<u32> {
        let Some(zone) = self.zone else {
            return Ok(0);
        };
        if zone.bytes().all(|b| b.is_ascii_digit()) {
            return zone.parse().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("zone number {zone} is too large"),
                )
            });
        }
        let written = format!("{}%{zone}", self.ip);
        let mut read = tokio::net::lookup_host((written.as_str(), 0)).await?;
        read.find_map(|addr| match addr {
            std::net::SocketAddr::V6(v6) if std::net::IpAddr::V6(*v6.ip()) == self.ip => {
                Some(v6.scope_id())
            }
            _ => None,
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("the system's resolver read {written} as no such address"),
            )
        })
    }
}

/// A peer's address as it is judged and shown (mapped-ipv4-not-loopback):
/// an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is the IPv4 address it
/// is. A daemon listening on `::` serves both families, and sees an IPv4
/// peer in that mapped form: `127.0.0.1` was then no loopback, and the same
/// client was shown two ways by daemons bound to the two families.
pub fn peer_address(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => std::net::SocketAddr::new(std::net::IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        v4 => v4,
    }
}

/// The host text that names exactly `addr`'s address (cr-r47-5): an IPv4
/// address, or an IPv6 address with its zone's number when it has one —
/// so [`dial_target`] of it, with any port, is an address `SocketAddr`
/// parses as it is, and no resolver is asked. What the initiator dials its
/// data plane at: the address its control connection is connected to.
pub fn host_of(addr: std::net::SocketAddr) -> String {
    match addr {
        std::net::SocketAddr::V4(v4) => v4.ip().to_string(),
        std::net::SocketAddr::V6(v6) if v6.scope_id() != 0 => {
            format!("{}%{}", v6.ip(), v6.scope_id())
        }
        std::net::SocketAddr::V6(v6) => v6.ip().to_string(),
    }
}

/// The daemon's part of an operand — `HOST`, `HOST:PORT`, `[IPV6]`,
/// `[IPV6]:PORT`, each with a `:` after it or not — as a host and a port.
/// ipv6-unbracketed-misread: the ONE reading of it, for every command that
/// takes a daemon. A host holds no `:` unless it is in brackets: the text
/// was split at its last `:`, so `::1` was the host `:` at port 1, and
/// `fd00::1:2` the address `fd00::1` at port 2 — addresses nobody typed.
fn parse_host_port(authority: &str, before: Before) -> Result<(String, u16)> {
    if authority.is_empty() {
        bail!("remote location missing host");
    }

    if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal
        let closing = stripped
            .find(']')
            .ok_or_else(|| eyre!("unterminated IPv6 address: {}", authority))?;
        let host = &stripped[..closing];
        let remainder = &stripped[closing + 1..];
        let port = if let Some(port_str) = remainder.strip_prefix(':') {
            parse_port(authority, port_str, before)?
        } else if remainder.is_empty() {
            RemoteEndpoint::DEFAULT_PORT
        } else {
            bail!("invalid host specification: {}", authority);
        };
        return Ok((host.to_string(), port));
    }

    match authority.split_once(':') {
        None => Ok((authority.to_string(), RemoteEndpoint::DEFAULT_PORT)),
        Some((host, port)) if !port.contains(':') => {
            if host.is_empty() {
                bail!("remote location missing host before ':'");
            }
            Ok((host.to_string(), parse_port(authority, port, before)?))
        }
        Some(_) => Err(many_colons(authority, before).into()),
    }
}

/// What follows the daemon's part of an operand.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    /// `:/MODULE/…` or `://PATH`: the daemon's part ends at that `:`.
    Path,
    /// Nothing: the operand is the daemon's part alone.
    Nothing,
}

/// A port as typed after a host's `:` — nothing there is the default port.
/// A port with a `:` and nothing after it (`[::1]:9031:`) is refused for
/// what is missing: the port is right.
fn parse_port(authority: &str, raw: &str, before: Before) -> Result<u16> {
    if raw.is_empty() {
        return Ok(RemoteEndpoint::DEFAULT_PORT);
    }
    if before == Before::Nothing
        && raw
            .strip_suffix(':')
            .is_some_and(|port| port.parse::<u16>().is_ok())
    {
        return Err(AddressRefusal::NothingAfterPort {
            typed: authority.to_string(),
        }
        .into());
    }
    raw.parse::<u16>()
        .map_err(|_| eyre!("invalid port '{}'", raw))
}

/// A daemon's part with two or more `:` outside brackets: `HOST:PORT:`
/// with nothing after it, or else an IPv6 address without its brackets.
fn many_colons(authority: &str, before: Before) -> AddressRefusal {
    let typed = authority.to_string();
    if let Some((host, port)) = authority
        .strip_suffix(':')
        .filter(|_| before == Before::Nothing)
        .and_then(|daemon| daemon.split_once(':'))
    {
        if !host.is_empty() && !port.contains(':') && port.parse::<u16>().is_ok() {
            return AddressRefusal::NothingAfterPort { typed };
        }
    }
    let last = authority.rsplit(':').next().unwrap_or_default();
    AddressRefusal::Unbracketed {
        typed,
        ends_like_an_address: last.is_empty() || last.parse::<u16>().is_ok(),
    }
}

fn normalize_relative_path_buf(raw: &str) -> PathBuf {
    if raw.is_empty() {
        PathBuf::new()
    } else {
        let trimmed = raw.trim_start_matches('/');
        if trimmed.is_empty() {
            PathBuf::new()
        } else {
            PathBuf::from(trimmed)
        }
    }
}

fn rel_path_to_string(path: &Path) -> String {
    // Delegate to the canonical POSIX-form helper.
    crate::path_posix::relative_path_to_posix(path)
}

fn display_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') && !host.ends_with(']') {
        format!("[{}]", host)
    } else {
        host.to_string()
    }
}

/// Result of checking if input looks like a local path
enum LocalPathCheck {
    /// Definitely a local path
    IsLocal,
    /// Looks like a remote path with backslashes - user error
    RemoteWithBackslashes,
    /// Not a local path
    NotLocal,
}

fn check_local_path(input: &str) -> LocalPathCheck {
    if input.is_empty() {
        return LocalPathCheck::NotLocal;
    }

    let first = input.chars().next().expect("non-empty input checked above");
    if matches!(first, '.' | '/' | '\\' | '~') {
        return LocalPathCheck::IsLocal;
    }

    // UNC paths: \\server\share or //server/share
    if input.starts_with("//") || input.starts_with("\\\\") {
        return LocalPathCheck::IsLocal;
    }

    // Windows drive letter: C:\path or C:/path - check BEFORE backslash handling
    if input.len() >= 3 {
        let mut chars = input.chars();
        let drive = chars.next().expect("len >= 3 checked above");
        if drive.is_ascii_alphabetic() {
            if let Some(':') = chars.next() {
                if matches!(chars.next(), Some('\\') | Some('/')) {
                    return LocalPathCheck::IsLocal;
                }
            }
        }
    }

    // Check for backslashes - but distinguish between local paths and
    // remote paths where user mistakenly used backslashes
    if input.contains('\\') {
        // Pattern like "host:\path" or "host:\\path" suggests user meant remote
        if let Some(colon_idx) = input.find(':') {
            let before_colon = &input[..colon_idx];
            let after_colon = &input[colon_idx + 1..];
            // If before colon looks like a hostname (no slashes/backslashes)
            // and after colon starts with backslash, user probably meant remote
            // But NOT if before_colon is a single letter (Windows drive)
            if before_colon.len() > 1
                && !before_colon.contains('/')
                && !before_colon.contains('\\')
                && (after_colon.starts_with('\\') || after_colon.starts_with('/'))
            {
                return LocalPathCheck::RemoteWithBackslashes;
            }
        }
        return LocalPathCheck::IsLocal;
    }

    if input.contains('/') && !input.contains(":/") && !input.contains("://") {
        return LocalPathCheck::IsLocal;
    }

    LocalPathCheck::NotLocal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_module_root() {
        let ep = RemoteEndpoint::parse("example.com:/media/").unwrap();
        assert_eq!(ep.host, "example.com");
        assert_eq!(ep.port, RemoteEndpoint::DEFAULT_PORT);
        match ep.path {
            RemotePath::Module {
                ref module,
                ref rel_path,
            } => {
                assert_eq!(module, "media");
                assert!(rel_path.as_os_str().is_empty());
            }
            _ => panic!("expected module path"),
        }
    }

    /// cr-uv1-1: a path is kept as typed — a space at its end, a
    /// separator after it, a `.` as its last name. Only what stands
    /// before the host, and around a bare host, is set aside.
    #[test]
    fn a_path_is_kept_as_typed() {
        let typed = |raw: &str| match RemoteEndpoint::parse(raw).expect(raw).path {
            RemotePath::Module { module, rel_path } => {
                (module, rel_path.to_str().expect("text").to_string())
            }
            RemotePath::Root { rel_path } => {
                (String::new(), rel_path.to_str().expect("text").to_string())
            }
            RemotePath::Discovery => panic!("{raw} holds a path"),
        };
        for (raw, rel) in [
            ("srv:/m/report", "report"),
            ("srv:/m/report ", "report "),
            ("srv:/m/ report", " report"),
            ("srv:/m/dir/", "dir/"),
            ("srv:/m/dir//", "dir//"),
            ("srv:/m/work/.", "work/."),
            ("srv:/m/work/..", "work/.."),
            ("srv:/m/a/./b", "a/./b"),
            ("  srv:/m/report ", "report "),
            ("srv:/m/", ""),
            ("srv:/m/ ", " "),
        ] {
            assert_eq!(typed(raw), ("m".to_string(), rel.to_string()), "{raw:?}");
        }
        assert_eq!(typed("srv://dir/ "), (String::new(), "dir/ ".to_string()));
        // Where the path begins, for each form.
        for (raw, daemon) in [
            ("srv:/m/report", "srv:/m/"),
            ("srv:/m/", "srv:/m/"),
            ("srv://", "srv://"),
            ("srv://dir/x", "srv://"),
            ("srv:9031:/m/a/b", "srv:9031:/m/"),
            ("[::1]:9031:/m/a", "[::1]:9031:/m/"),
            ("  srv:/m/x ", "  srv:/m/"),
        ] {
            assert_eq!(
                RemoteEndpoint::path_offset(raw).map(|at| &raw[..at]),
                Some(daemon),
                "{raw:?}"
            );
        }
        assert_eq!(RemoteEndpoint::path_offset("srv"), None);
        assert_eq!(RemoteEndpoint::path_offset("srv:/m"), None);
        // A bare host holds no path: the space around it is nobody's name.
        let host = RemoteEndpoint::parse("  example.com:9130  ").expect("a host");
        assert_eq!((host.host.as_str(), host.port), ("example.com", 9130));
        assert!(RemoteEndpoint::parse("   ").is_err());
    }

    #[test]
    fn parses_module_with_subpath() {
        let ep = RemoteEndpoint::parse("example.com:9000:/data/projects/foo").unwrap();
        assert_eq!(ep.port, 9000);
        match ep.path {
            RemotePath::Module {
                ref module,
                ref rel_path,
            } => {
                assert_eq!(module, "data");
                assert_eq!(rel_path_to_string(rel_path), "projects/foo");
            }
            _ => panic!("expected module path"),
        }
    }

    #[test]
    fn parses_root_path() {
        let ep = RemoteEndpoint::parse("example.com://backups").unwrap();
        match ep.path {
            RemotePath::Root { ref rel_path } => {
                assert_eq!(rel_path_to_string(rel_path), "backups");
            }
            _ => panic!("expected root path"),
        }
    }

    #[test]
    fn parses_discovery_host_only() {
        let ep = RemoteEndpoint::parse("example.com").unwrap();
        matches!(ep.path, RemotePath::Discovery);
    }

    #[test]
    fn parses_discovery_with_port() {
        let ep = RemoteEndpoint::parse("example.com:9130").unwrap();
        assert_eq!(ep.port, 9130);
        matches!(ep.path, RemotePath::Discovery);
    }

    #[test]
    fn parses_ipv6_module() {
        let ep = RemoteEndpoint::parse("[2001:db8::1]:/share/").unwrap();
        assert_eq!(ep.host, "2001:db8::1");
        match ep.path {
            RemotePath::Module {
                ref module,
                ref rel_path,
            } => {
                assert_eq!(module, "share");
                assert!(rel_path.as_os_str().is_empty());
            }
            _ => panic!("expected module path"),
        }
    }

    /// ipv6-unbracketed-misread: a host holds no `:` outside brackets. One
    /// that does is refused for it, by its type, wherever the daemon's part
    /// stands — before a path, or alone — and no address is made up from it:
    /// `::1` was the host `:` at port 1, `::1:47601` the address `::1` at
    /// port 47601 by luck, `fd00::1:2` the address `fd00::1` at port 2.
    /// `HOST:PORT:` with nothing after it is refused for what is missing.
    #[test]
    fn a_host_with_a_colon_outside_brackets_is_never_read_as_an_address() {
        let refusal = |raw: &str| match RemoteEndpoint::parse(raw) {
            Ok(read) => panic!("{raw:?} was read as {read:?}"),
            Err(error) => error
                .downcast::<AddressRefusal>()
                .unwrap_or_else(|other| panic!("{raw:?}: {other:#}")),
        };
        for raw in [
            "::1",
            "::1:9031",
            "::",
            "fd00::1:2",
            "2001:db8::1",
            "a:b:",
            "::1:/m/p/",
            "::1:47601:/m/p/",
            "fd00::1:2:/m/",
            "fe80::1%eth0:/m/",
            "::1:47601://x",
            // A stray `:` before the path is no `HOST:PORT:`.
            "host:47601::/m/",
        ] {
            assert!(
                matches!(refusal(raw), AddressRefusal::Unbracketed { .. }),
                "{raw:?}"
            );
        }
        for (raw, typed) in [
            ("[::1]:47601:", "[::1]:47601:"),
            ("localhost:47601:", "localhost:47601:"),
            ("  srv:9031:  ", "srv:9031:"),
        ] {
            assert_eq!(
                refusal(raw),
                AddressRefusal::NothingAfterPort {
                    typed: typed.into()
                },
                "{raw:?}"
            );
        }
        // Whether what follows the last `:` reads as a port: the shape of
        // a daemon's address, or of no address at all.
        for (raw, like) in [
            ("::1", true),
            ("::1:9031", true),
            ("a:b:", true),
            ("a:b:c", false),
            ("fe80::1%eth0", false),
            ("2001:db8::abcd", false),
        ] {
            assert_eq!(
                refusal(raw),
                AddressRefusal::Unbracketed {
                    typed: raw.into(),
                    ends_like_an_address: like
                },
                "{raw:?}"
            );
        }
        // The forms an address is written in are read as before.
        for (raw, host, port) in [
            ("[::1]", "::1", 9031),
            ("[::1]:", "::1", 9031),
            ("[::1]:47601", "::1", 47601),
            ("[::1]:47601:/m/", "::1", 47601),
            ("[::1]:/m/", "::1", 9031),
            ("[fe80::1%eth0]:47601:/m/", "fe80::1%eth0", 47601),
            ("[fe80::1%2]://x", "fe80::1%2", 9031),
            ("host", "host", 9031),
            ("host:", "host", 9031),
            ("host:47601", "host", 47601),
            ("host:47601:/m/x", "host", 47601),
            ("10.0.0.1:47601://x", "10.0.0.1", 47601),
        ] {
            let read = RemoteEndpoint::parse(raw).unwrap_or_else(|e| panic!("{raw:?}: {e:#}"));
            assert_eq!((read.host.as_str(), read.port), (host, port), "{raw:?}");
        }
    }

    #[test]
    fn errors_on_missing_module_slash() {
        assert!(RemoteEndpoint::parse("example.com:/module").is_err());
    }

    #[test]
    fn errors_on_backslash_with_helpful_message() {
        let result = RemoteEndpoint::parse(r"server:\module\path");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("forward slashes"),
            "error should mention forward slashes, got: {}",
            err
        );
    }

    #[test]
    fn errors_on_double_backslash_with_helpful_message() {
        let result = RemoteEndpoint::parse(r"server:\\");
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("forward slashes"),
            "error should mention forward slashes, got: {}",
            err
        );
    }

    #[test]
    fn host_port_display_drops_default_port() {
        let ep = RemoteEndpoint::parse("server:/m/path").expect("parse");
        assert_eq!(ep.host_port_display(), "server");
    }

    #[test]
    fn host_port_display_preserves_non_default_port() {
        let ep = RemoteEndpoint::parse("server:9444:/m/path").expect("parse");
        assert_eq!(ep.host_port_display(), "server:9444");
    }

    #[test]
    fn one_builder_turns_every_form_of_a_host_into_a_uri_and_a_dial_target() {
        // (the host as given, its URI, its dial target)
        let cases = [
            ("server", "http://server:9031", "server:9031"),
            ("10.0.0.1", "http://10.0.0.1:9031", "10.0.0.1:9031"),
            ("::1", "http://[::1]:9031", "[::1]:9031"),
            ("[::1]", "http://[::1]:9031", "[::1]:9031"),
            (
                "2001:db8::1",
                "http://[2001:db8::1]:9031",
                "[2001:db8::1]:9031",
            ),
            (
                "[2001:db8::1]",
                "http://[2001:db8::1]:9031",
                "[2001:db8::1]:9031",
            ),
            (
                "fe80::1%eth0",
                "http://[fe80::1%eth0]:9031",
                "fe80::1%eth0:9031",
            ),
            (
                "[fe80::1%eth0]",
                "http://[fe80::1%eth0]:9031",
                "fe80::1%eth0:9031",
            ),
            // A zone's number: an address the text names exactly.
            ("fe80::1%2", "http://[fe80::1%2]:9031", "[fe80::1%2]:9031"),
            ("[fe80::1%2]", "http://[fe80::1%2]:9031", "[fe80::1%2]:9031"),
        ];
        for (host, uri, dial) in cases {
            assert_eq!(control_plane_uri(host, 9031), uri, "{host}");
            assert_eq!(dial_target(host, 9031u32), dial, "{host}");
            // Every URI is one the client takes, with the address as its
            // host — once bracketed.
            let parsed: tonic::transport::Uri =
                uri.parse().unwrap_or_else(|e| panic!("{uri}: {e}"));
            assert_eq!(parsed.port_u16(), Some(9031), "{uri}");
            assert!(!parsed.host().unwrap().starts_with("[["), "{uri}");
            crate::client::endpoint(uri.to_string()).unwrap_or_else(|e| panic!("{uri}: {e}"));
        }
        // The endpoint's own URI goes through the builder, from the form
        // the command line writes.
        let ep = RemoteEndpoint::parse("[::1]:4567:/module/path").unwrap();
        assert_eq!(ep.host, "::1");
        assert_eq!(ep.control_plane_uri(), "http://[::1]:4567");
        let bracketed = RemoteEndpoint {
            host: "[::1]".into(),
            port: 4567,
            path: RemotePath::Discovery,
        };
        assert_eq!(bracketed.control_plane_uri(), "http://[::1]:4567");
    }

    /// cr-r47-5: the address a connection is connected to, written as a
    /// host and dialed, is that address exactly — the zone of a link-local
    /// one included — and asks no resolver: the text parses as the address.
    #[test]
    fn the_host_of_an_address_dials_that_address_exactly() {
        use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
        let addrs = [
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9031)),
            SocketAddr::from((Ipv4Addr::new(10, 1, 2, 3), 9031)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 9031)),
            SocketAddr::from(("2001:db8::1".parse::<Ipv6Addr>().unwrap(), 9031)),
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 9031, 0, 2)),
            SocketAddr::from(("::ffff:10.1.2.3".parse::<Ipv6Addr>().unwrap(), 9031)),
        ];
        for addr in addrs {
            let target = dial_target(&host_of(addr), 4242u32);
            let dialed: SocketAddr = target
                .parse()
                .unwrap_or_else(|e| panic!("{addr} as {target}: {e}"));
            let mut expected = addr;
            expected.set_port(4242);
            assert_eq!(dialed, expected, "{addr} as {target}");
            if let (SocketAddr::V6(dialed), SocketAddr::V6(addr)) = (dialed, addr) {
                assert_eq!(dialed.scope_id(), addr.scope_id(), "the zone, {target}");
            }
        }
    }

    /// mapped-ipv4-not-loopback: a peer is judged and shown as the address
    /// it is — an IPv4-mapped IPv6 address as its IPv4 address, port kept;
    /// every other address as it came.
    #[test]
    fn a_mapped_ipv4_peer_is_the_ipv4_address_it_is() {
        for (seen, is) in [
            ("[::ffff:127.0.0.1]:34210", "127.0.0.1:34210"),
            ("[::ffff:10.1.2.3]:9031", "10.1.2.3:9031"),
            ("127.0.0.1:34210", "127.0.0.1:34210"),
            ("[::1]:34210", "[::1]:34210"),
            ("[fe80::1%2]:34210", "[fe80::1%2]:34210"),
            // IPv4-compatible (deprecated, `::a.b.c.d`) is no mapped address.
            ("[::127.0.0.1]:34210", "[::7f00:1]:34210"),
        ] {
            let seen: std::net::SocketAddr = seen.parse().unwrap();
            assert_eq!(peer_address(seen).to_string(), is, "{seen}");
        }
        assert!(peer_address("[::ffff:127.0.0.1]:1".parse().unwrap())
            .ip()
            .is_loopback());
    }

    /// The dial target reaches an IPv6 socket, bare or bracketed — and,
    /// on Linux, with a zone: the loopback's, by its number (the system's
    /// resolver takes a zone's name for a link-local address only).
    #[tokio::test]
    async fn a_dial_target_reaches_an_ipv6_socket() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            eprintln!("SKIPPED: no IPv6 loopback here");
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let hosts: Vec<String> = ["::1".to_string(), "[::1]".to_string()]
            .into_iter()
            .chain(loopback_with_its_zone())
            .collect();
        for host in &hosts {
            let target = dial_target(host, port);
            // The kernel completes the handshake into the backlog: dial,
            // then take the connection.
            tokio::net::TcpStream::connect(&target)
                .await
                .unwrap_or_else(|e| panic!("{host} as {target}: {e}"));
            listener.accept().await.unwrap();
        }
    }

    /// `::1` with the loopback's zone, bare and bracketed — on Linux, where
    /// the loopback has one.
    fn loopback_with_its_zone() -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: a NUL-terminated name.
            let lo = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
            if lo != 0 {
                return vec![format!("::1%{lo}"), format!("[::1%{lo}]")];
            }
        }
        Vec::new()
    }

    #[test]
    fn host_port_display_brackets_ipv6() {
        let ep = RemoteEndpoint::parse("[::1]:9444:/m/path").expect("parse");
        assert_eq!(ep.host_port_display(), "[::1]:9444");
    }
}
