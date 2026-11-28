mod active_jobs;
mod delegation_gate;
mod job_logs;
mod metrics;
mod net_timeout;
mod recents_store;
mod runtime;
mod service;

use crate::metrics::TransferMetrics;
use crate::runtime::{load_runtime, DaemonArgs, DaemonRuntime};
use crate::service::{spawn_progress_ticker, BlitServer, BlitService};
use blit_core::mdns::{self, AdvertiseOptions, MdnsAdvertiser};
use clap::Parser;
use eyre::Result;
use std::io::Write as _;
use std::net::SocketAddr;
use std::process::ExitCode;
use tonic::transport::server::TcpIncoming;

#[tokio::main]
async fn main() -> Result<ExitCode> {
    // w5-1: without a backend every log::warn!/error! in blit-core is
    // silently discarded. Stderr, warn level, `blitd: <level>: <msg>`.
    blit_core::stderr_log::init("blitd");
    let args = DaemonArgs::parse();
    let runtime = load_runtime(&args)?;
    let DaemonRuntime {
        bind_host,
        port,
        modules,
        default_root,
        mdns,
        motd,
        warnings,
        server_checksums_enabled,
        delegation,
        jobs_keep,
    } = runtime;

    for warning in &warnings {
        log::warn!("{warning}");
    }

    let addr = listen_address(&bind_host, port).await?;
    // daemon-listening-then-fails: the address is taken first, before
    // anything is announced — on the network (mDNS) or to the operator.
    // A daemon that cannot have it says so in one plain line, naming the
    // address and why, and exits 1; it used to say it was listening and
    // then fail with `Error: transport error … Address already in use`.
    let incoming = match TcpIncoming::bind(addr) {
        // `Server::serve(addr)`'s own socket options: TCP_NODELAY on, no
        // TCP keepalive (the server's HTTP/2 keepalive is unchanged).
        Ok(incoming) => incoming.with_nodelay(Some(true)),
        Err(error) => {
            eprintln!("blitd: cannot listen on {addr}: {error}");
            return Ok(ExitCode::from(1));
        }
    };
    if let Some(motd) = motd {
        say(&format!("motd: {motd}"));
    }
    if let Some(root) = &default_root {
        eprintln!(
            "blitd: default root export: {}{}",
            root.path.display(),
            if root.read_only { " (read-only)" } else { "" }
        );
    }

    let module_names: Vec<String> = modules.keys().cloned().collect();
    let mdns_guard: Option<MdnsAdvertiser> = if mdns.disabled {
        if let Some(name) = &mdns.name {
            eprintln!(
                "blitd: mDNS advertising disabled; instance name '{}' ignored",
                name
            );
        }
        None
    } else {
        match mdns::advertise(AdvertiseOptions {
            port,
            instance_name: mdns.name.as_deref(),
            module_names: &module_names,
            // §3.2: surface delegation availability so `blit scan`
            // can show which daemons can act as remote→remote
            // delegation destinations without operators having to
            // probe each one.
            delegation_enabled: delegation.allow_delegated_pull,
        }) {
            Ok(handle) => {
                eprintln!(
                    "blitd: mDNS advertising '{}' on port {}",
                    handle.instance_name(),
                    port
                );
                Some(handle)
            }
            Err(err) => {
                log::warn!("failed to advertise mDNS service: {err:?}");
                None
            }
        }
    };

    // Counters are off by default; the `--metrics` flag turns collection
    // on AND wires the daemon to emit a one-line stderr summary at the
    // end of each push / pull / pull_sync / delegated_pull / purge RPC
    // — operator-facing visibility under systemd or foreground without
    // needing the (future) TUI. See `metrics::TransferMetrics::log_completion`.
    let metrics = if args.metrics {
        eprintln!("blitd: internal RPC metrics enabled; per-RPC summary lines on stderr");
        TransferMetrics::enabled()
    } else {
        TransferMetrics::disabled()
    };

    if delegation.allow_delegated_pull {
        eprintln!(
            "blitd: delegated pull enabled ({} allowlist entries)",
            delegation.allowed_source_hosts.len()
        );
    }
    // ph-1c: the daemon's own performance-history store (ruling R5:
    // never the operator's config-dir store). An unresolvable store
    // is a warning and no recording — never a startup failure.
    let perf_store = match blit_core::perf_history::HistoryStore::daemon() {
        Ok(store) => Some(store),
        Err(err) => {
            eprintln!("blitd: performance history disabled: {err:#}");
            None
        }
    };
    // jl-1b: job logs in the daemon's state dir, finishing any a stopped
    // daemon left behind before serving. Unresolvable is a warning and no
    // logs — never a startup failure (logging never fails a transfer).
    let job_logs = match blit_core::config::daemon_state_dir() {
        Ok(state_dir) => {
            match tokio::task::spawn_blocking(move || {
                job_logs::JobLogs::open(&state_dir, jobs_keep)
            })
            .await?
            {
                Ok(logs) => Some(logs),
                Err(err) => {
                    eprintln!("blitd: job logs disabled: {err}");
                    None
                }
            }
        }
        Err(err) => {
            eprintln!("blitd: job logs disabled: {err:#}");
            None
        }
    };
    let service = BlitService::from_runtime(
        modules,
        default_root,
        args.force_grpc_data,
        server_checksums_enabled,
        metrics,
        delegation,
        perf_store,
    )
    .with_job_logs(job_logs);
    // c-4: kick off the periodic `TransferProgress` emitter.
    // The handle is owned by the runtime for the daemon's
    // lifetime; on process exit tokio aborts in-flight tasks.
    let _progress_ticker = spawn_progress_ticker(&service);

    // rec-1: hydrate the recent-runs ring from disk and arm
    // write-through persistence before serving, so `GetState.recent[]`
    // survives daemon restarts. A store that can't be read degrades to
    // an empty ring (handled in `recents_store::load`); only path
    // resolution can fail here, which is fatal config breakage worth
    // surfacing.
    let _recents_writer = active_jobs::spawn_recents_writer(service.active_jobs.arm_persistence()?);

    // The address is bound (above): the daemon is listening.
    say(&format!("blitd v2 listening on {addr}"));

    // audit-1: HTTP/2 keepalive reaps subscribers that vanish
    // mid-stream while leaving healthy idle ones untouched. The values
    // and full rationale (owner decision 2026-05-23) live with
    // `blit_core::remote::grpc_server` — the shared builder the
    // in-process test servers also start from, so test/prod server
    // config cannot drift (w9-3).
    blit_core::remote::grpc_server::production_server_builder()
        .add_service(blit_core::remote::grpc_server::watched(BlitServer::new(
            service,
        )))
        .serve_with_incoming(incoming)
        .await?;

    drop(mdns_guard);

    Ok(ExitCode::SUCCESS)
}

/// A line on standard output — the daemon's own announcements. One that
/// cannot be written (nobody reads it any more) is no reason to stop
/// serving: `println!` would end the daemon with a crash report.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// Where the daemon listens: `bind_host` (an IPv4 or IPv6 address, the
/// latter bare or in brackets, with its zone by name or by number) at
/// `port`. delegated-ipv6-source-uri: `--bind ::1` was written `::1:9031`,
/// which is no socket address, and the daemon did not start.
/// ipv6-zone-three-readings: an address is read as the client reads it
/// ([`ip_literal`](blit_core::remote::endpoint::ip_literal)) — a zone's name
/// was refused here, where the client took it. A link-local address names
/// no interface without its zone: it is refused for that, before the
/// system is asked to listen on it and answers only "Invalid argument".
async fn listen_address(bind_host: &str, port: u16) -> Result<SocketAddr> {
    use std::net::{IpAddr, SocketAddrV6};
    let Some(literal) = blit_core::remote::endpoint::ip_literal(bind_host) else {
        eyre::bail!(
            "--bind {bind_host}: not an address to listen on (an IPv4 or IPv6 address; \
             a host name is refused)"
        );
    };
    let addr = match literal.ip {
        IpAddr::V4(_) => SocketAddr::new(literal.ip, port),
        IpAddr::V6(ip) => {
            let zone = literal.zone_index().await.map_err(|err| {
                eyre::eyre!(
                    "--bind {bind_host}: this system reads `{}` as no interface to reach {ip} \
                     through ({err})",
                    literal.zone.unwrap_or_default()
                )
            })?;
            SocketAddr::V6(SocketAddrV6::new(ip, port, 0, zone))
        }
    };
    if let SocketAddr::V6(v6) = addr {
        if v6.ip().segments()[0] & 0xffc0 == 0xfe80 && v6.scope_id() == 0 {
            eyre::bail!(
                "--bind {bind_host}: a link-local address is reached through one interface, \
                 and none is named: write the address with its zone, the interface's name or \
                 number after a `%` ({ip}%eth0, {ip}%2)",
                ip = v6.ip()
            );
        }
    }
    Ok(addr)
}

#[cfg(test)]
mod listen_address_tests {
    use super::listen_address;

    #[tokio::test]
    async fn a_daemon_listens_on_any_form_of_an_address() {
        for (bind, at) in [
            ("127.0.0.1", "127.0.0.1:9031"),
            ("0.0.0.0", "0.0.0.0:9031"),
            ("::1", "[::1]:9031"),
            ("[::1]", "[::1]:9031"),
            ("::", "[::]:9031"),
            ("2001:db8::1", "[2001:db8::1]:9031"),
        ] {
            assert_eq!(
                listen_address(bind, 9031).await.unwrap().to_string(),
                at,
                "{bind}"
            );
        }
        assert!(listen_address("not an address", 9031).await.is_err());
    }

    /// ipv6-zone-three-readings: `--bind` reads a zone as the client does,
    /// by number and — the system's resolver reading it — by the
    /// interface's name, bare or in brackets; what it listens on is the
    /// address with the zone's number, as the daemon prints it and the
    /// client takes it back. A link-local address with no zone is refused
    /// for that, and a zone the system reads as no interface is refused.
    #[tokio::test]
    async fn a_daemon_takes_a_zone_by_its_number_and_by_its_name() {
        for (bind, at) in [
            ("fe80::1%3", "[fe80::1%3]:9031"),
            ("[fe80::1%3]", "[fe80::1%3]:9031"),
            ("::1%1", "[::1%1]:9031"),
        ] {
            assert_eq!(
                listen_address(bind, 9031).await.unwrap().to_string(),
                at,
                "{bind}"
            );
        }
        for bind in ["fe80::1", "[fe80::1]", "fe80::abcd:1"] {
            let refused = listen_address(bind, 9031).await.unwrap_err().to_string();
            assert!(
                refused.contains("a link-local address is reached through one interface"),
                "{bind}: {refused}"
            );
        }
        for bind in ["fe80::1%", "10.0.0.1%3", "host%eth0", "localhost"] {
            let refused = listen_address(bind, 9031).await.unwrap_err().to_string();
            assert!(
                refused.contains("not an address to listen on"),
                "{bind}: {refused}"
            );
        }
        let refused = listen_address("fe80::1%no-such-interface-here", 9031)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("this system reads `no-such-interface-here` as no interface"),
            "{refused}"
        );

        // By the interface's name: the loopback's, on Linux, where its
        // index can be read and the system's resolver reads a link-local
        // address's zone by name.
        let Some(lo) = std::fs::read_to_string("/sys/class/net/lo/ifindex")
            .ok()
            .and_then(|index| index.trim().parse::<u32>().ok())
        else {
            eprintln!(
                "SKIPPED (by name): no /sys/class/net/lo/ifindex here (this part runs on Linux)"
            );
            return;
        };
        for bind in ["fe80::1%lo", "[fe80::1%lo]"] {
            assert_eq!(
                listen_address(bind, 9031).await.unwrap().to_string(),
                format!("[fe80::1%{lo}]:9031"),
                "{bind}"
            );
        }
    }
}
