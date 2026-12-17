//! Sharing a site on the internet through a Cloudflare quick tunnel: a
//! temporary `https://<random>.trycloudflare.com` address that forwards to the
//! local Apache. No Cloudflare account is involved, and the address stops
//! working when the tunnel is closed.

use std::fs::File;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::paths::Paths;
use super::proc::{kill_with_app, quiet_command};

const START_TIMEOUT: Duration = Duration::from_secs(40);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DNS_TIMEOUT: Duration = Duration::from_secs(300);
const REACHABILITY_TIMEOUT: Duration = Duration::from_secs(60);

/// Authoritative nameservers for `trycloudflare.com`, used to verify DNS
/// publication without poisoning Windows' or the ISP's recursive DNS cache
/// with negative `NXDOMAIN` answers.
const TRYCLOUDFLARE_NS: [&str; 2] = ["kevin.ns.cloudflare.com", "marjory.ns.cloudflare.com"];

/// Everything [`start`] needs to open and verify a tunnel without holding the
/// engine lock while waiting on Cloudflare and DNS propagation.
#[derive(Debug, Clone)]
pub struct ShareJob {
    pub cloudflared: PathBuf,
    pub site: String,
    pub hostname: String,
    pub http_port: u16,
    pub paths: Paths,
}

/// Ordered stages of bringing a shared site online.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShareStep {
    StartingTunnel,
    Connecting,
    WaitingForDns,
    CheckingSite,
}

impl ShareStep {
    pub const ALL: [ShareStep; 4] = [
        ShareStep::StartingTunnel,
        ShareStep::Connecting,
        ShareStep::WaitingForDns,
        ShareStep::CheckingSite,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ShareStep::StartingTunnel => "Start Cloudflare tunnel",
            ShareStep::Connecting => "Connect to Cloudflare",
            ShareStep::WaitingForDns => "Wait for DNS to propagate",
            ShareStep::CheckingSite => "Verify site is reachable",
        }
    }
}

/// Current stage and live status line shown to the user while a tunnel starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareProgress {
    pub step: ShareStep,
    pub detail: String,
}

impl ShareProgress {
    pub fn new(step: ShareStep, detail: impl Into<String>) -> Self {
        Self { step, detail: detail.into() }
    }
}

pub struct Share {
    child: Child,
    pub url: String,
}

impl Share {
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The 64-bit cloudflared in `bin\cloudflared`, or any other build found there.
pub fn find_cloudflared(paths: &Paths) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(paths.bin().join("cloudflared"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cloudflared"))
        })
        .collect();
    candidates.sort_by_key(|path| !path.to_string_lossy().contains("amd64"));
    candidates.into_iter().next()
}

/// Opens a tunnel to `job.hostname` on the local Apache and waits until the
/// tunnel is registered, its DNS record has propagated, and the site responds
/// over HTTPS. Returns `Ok(None)` if `cancel` is set while waiting.
pub fn start(
    job: &ShareJob,
    cancel: &AtomicBool,
    progress: &dyn Fn(ShareProgress),
) -> Result<Option<Share>> {
    let dir = job.paths.etc().join("cloudflared");
    std::fs::create_dir_all(&dir)?;
    // Quick tunnels refuse to start when the user's own `.cloudflared\config.yml`
    // exists, so point cloudflared at an empty configuration of ours instead.
    let config = dir.join("quick-tunnel.yml");
    // (It holds one harmless setting, because cloudflared logs an error for an empty file.)
    std::fs::write(&config, "# Used by OmniPHP for quick tunnels.\nno-autoupdate: true\n")?;

    let log_file = job.paths.logs().join(format!("share-{}.log", job.site));
    let log = File::create(&log_file).with_context(|| format!("cannot write {}", log_file.display()))?;

    progress(ShareProgress::new(
        ShareStep::StartingTunnel,
        "Requesting a public address from Cloudflare…",
    ));

    let child = quiet_command(&job.cloudflared)
        .arg("--config")
        .arg(&config)
        .args(["tunnel", "--no-autoupdate", "--url"])
        .arg(format!("http://127.0.0.1:{}", job.http_port))
        // Apache picks the site by this name.
        .args(["--http-host-header", &job.hostname])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .with_context(|| format!("cannot start {}", job.cloudflared.display()))?;
    kill_with_app(&child);
    let mut share = Share { child, url: String::new() };

    // Step 1: wait for cloudflared to print the assigned public URL.
    let step_start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            share.stop();
            return Ok(None);
        }
        let output = std::fs::read_to_string(&log_file).unwrap_or_default();
        if let Some(url) = find_tunnel_url(&output) {
            share.url = url;
            break;
        }
        if !share.is_alive() || step_start.elapsed() > START_TIMEOUT {
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare did not open a tunnel."));
        }
        let secs = step_start.elapsed().as_secs();
        if secs >= 3 {
            progress(ShareProgress::new(
                ShareStep::StartingTunnel,
                format!("Requesting a public address from Cloudflare… ({secs}s)"),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Step 2: wait for cloudflared to finish registering a connection to Cloudflare's edge.
    progress(ShareProgress::new(
        ShareStep::Connecting,
        "Establishing tunnel connection to Cloudflare…",
    ));
    let step_start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            share.stop();
            return Ok(None);
        }
        let output = std::fs::read_to_string(&log_file).unwrap_or_default();
        if is_tunnel_registered(&output) {
            break;
        }
        if !share.is_alive() {
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel while connecting."));
        }
        if step_start.elapsed() > CONNECT_TIMEOUT {
            share.stop();
            bail!(
                "{}",
                tunnel_failed_message(&output, "Timed out waiting for Cloudflare to connect the tunnel.")
            );
        }
        let secs = step_start.elapsed().as_secs();
        if secs >= 2 {
            progress(ShareProgress::new(
                ShareStep::Connecting,
                format!("Establishing tunnel connection to Cloudflare… ({secs}s)"),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Step 3: wait for Cloudflare's authoritative DNS to publish the new subdomain
    // before touching the local resolver (prevents Windows/Chrome NXDOMAIN caching).
    let public_host = tunnel_host(&share.url).context("invalid tunnel address")?.to_string();
    progress(ShareProgress::new(
        ShareStep::WaitingForDns,
        "Waiting for Cloudflare DNS to publish the new address…",
    ));
    let nameservers = resolve_authoritative_servers();
    let step_start = Instant::now();
    let mut use_doh = nameservers.is_empty();
    let mut attempt: u16 = 1;
    loop {
        if cancel.load(Ordering::Relaxed) {
            share.stop();
            return Ok(None);
        }
        if !share.is_alive() {
            let output = std::fs::read_to_string(&log_file).unwrap_or_default();
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel while waiting for DNS."));
        }

        let probe = if use_doh {
            probe_dns_doh(&public_host)
        } else {
            match probe_dns_authoritative(&public_host, &nameservers, attempt) {
                DnsProbe::TransportFailed => {
                    // UDP 53 may be blocked on this network; fall back to HTTPS DoH.
                    use_doh = true;
                    probe_dns_doh(&public_host)
                }
                other => other,
            }
        };
        attempt = attempt.wrapping_add(1).max(1);

        if probe == DnsProbe::Resolved {
            break;
        }
        if step_start.elapsed() > DNS_TIMEOUT {
            share.stop();
            bail!(
                "Cloudflare created the tunnel, but its DNS record did not propagate in time. \
                 Try starting sharing again."
            );
        }

        let wait = if use_doh { Duration::from_secs(5) } else { Duration::from_secs(2) };
        if !sleep_updating(wait, cancel, &mut share, || {
            let secs = step_start.elapsed().as_secs();
            let detail = if secs >= 30 {
                format!(
                    "Waiting for Cloudflare DNS to publish the new address… ({secs}s — Cloudflare quick-tunnel DNS can take a few minutes)"
                )
            } else {
                format!("Waiting for Cloudflare DNS to publish the new address… ({secs}s)")
            };
            progress(ShareProgress::new(ShareStep::WaitingForDns, detail));
        }) {
            if cancel.load(Ordering::Relaxed) {
                share.stop();
                return Ok(None);
            }
            let output = std::fs::read_to_string(&log_file).unwrap_or_default();
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel while waiting for DNS."));
        }
    }

    // Brief pause so recursive resolvers pick up the freshly published record on first lookup.
    if !sleep_updating(Duration::from_secs(1), cancel, &mut share, || {
        progress(ShareProgress::new(
            ShareStep::CheckingSite,
            "Checking that the site responds over HTTPS…",
        ));
    }) {
        if cancel.load(Ordering::Relaxed) {
            share.stop();
            return Ok(None);
        }
        let output = std::fs::read_to_string(&log_file).unwrap_or_default();
        share.stop();
        bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel before the site was ready."));
    }

    // Step 4: confirm the public URL resolves locally and reaches Apache through Cloudflare.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .into();
    let step_start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            share.stop();
            return Ok(None);
        }
        if !share.is_alive() {
            let output = std::fs::read_to_string(&log_file).unwrap_or_default();
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel while verifying the site."));
        }

        let last_reason = match check_site_reachable(&agent, &share.url) {
            SiteProbe::Ready => return Ok(Some(share)),
            SiteProbe::NotReady(reason) => reason,
        };

        if step_start.elapsed() > REACHABILITY_TIMEOUT {
            share.stop();
            bail!(
                "The tunnel started, but the site did not become reachable in time ({last_reason}). \
                 Try starting sharing again."
            );
        }

        if !sleep_updating(Duration::from_secs(2), cancel, &mut share, || {
            let secs = step_start.elapsed().as_secs();
            progress(ShareProgress::new(
                ShareStep::CheckingSite,
                format!("Checking that the site responds over HTTPS… ({secs}s — {last_reason})"),
            ));
        }) {
            if cancel.load(Ordering::Relaxed) {
                share.stop();
                return Ok(None);
            }
            let output = std::fs::read_to_string(&log_file).unwrap_or_default();
            share.stop();
            bail!("{}", tunnel_failed_message(&output, "Cloudflare closed the tunnel while verifying the site."));
        }
    }
}

/// Sleeps for `duration` in short intervals so cancellation and process exits
/// are noticed immediately, invoking `on_tick` along the way. Returns `false`
/// if cancelled or if `cloudflared` exited.
fn sleep_updating(
    duration: Duration,
    cancel: &AtomicBool,
    share: &mut Share,
    on_tick: impl Fn(),
) -> bool {
    let start = Instant::now();
    while start.elapsed() < duration {
        if cancel.load(Ordering::Relaxed) || !share.is_alive() {
            return false;
        }
        on_tick();
        let remaining = duration.saturating_sub(start.elapsed());
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }
    !cancel.load(Ordering::Relaxed) && share.is_alive()
}

fn tunnel_failed_message(output: &str, headline: &str) -> String {
    let lines: Vec<&str> = output.lines().filter(|line| !line.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(4)..].join("\n");
    if tail.is_empty() { headline.to_string() } else { format!("{headline}\n{tail}") }
}

/// The `https://….trycloudflare.com` address in cloudflared's output.
pub fn find_tunnel_url(output: &str) -> Option<String> {
    const SUFFIX: &str = ".trycloudflare.com";
    let end = output.find(SUFFIX)? + SUFFIX.len();
    let start = output[..end].rfind("https://")?;
    let url = &output[start..end];
    url["https://".len()..]
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        .then(|| url.to_string())
}

/// Whether cloudflared has registered at least one connection to Cloudflare's edge.
pub fn is_tunnel_registered(output: &str) -> bool {
    output.contains("Registered tunnel connection")
}

/// Extracts the hostname from an `https://…` tunnel URL.
pub fn tunnel_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split('/').next()?;
    (!host.is_empty()).then_some(host)
}

// ---- DNS propagation checks -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DnsProbe {
    Resolved,
    NotYet,
    TransportFailed,
}

fn resolve_authoritative_servers() -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    for ns in TRYCLOUDFLARE_NS {
        if let Ok(resolved) = (ns, 53).to_socket_addrs() {
            // Prefer IPv4 addresses for UDP queries.
            for addr in resolved {
                if addr.is_ipv4() && !addrs.contains(&addr) {
                    addrs.push(addr);
                    break;
                }
            }
        }
    }
    addrs
}

/// Sends a direct non-recursive UDP A-record query to `trycloudflare.com`'s
/// authoritative nameservers.
fn probe_dns_authoritative(host: &str, servers: &[SocketAddr], txid: u16) -> DnsProbe {
    let Some(packet) = build_dns_a_query(host, txid) else {
        return DnsProbe::TransportFailed;
    };
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
        return DnsProbe::TransportFailed;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));

    let mut saw_reply = false;
    let mut buf = [0u8; 512];
    for server in servers {
        if socket.send_to(&packet, server).is_err() {
            continue;
        }
        let Ok((len, _)) = socket.recv_from(&mut buf) else {
            continue;
        };
        match parse_dns_response(&buf[..len], txid) {
            Some(true) => return DnsProbe::Resolved,
            Some(false) => {
                saw_reply = true;
                // No need to ask the second server once one authoritative server answered NXDOMAIN.
                break;
            }
            None => {}
        }
    }
    if saw_reply { DnsProbe::NotYet } else { DnsProbe::TransportFailed }
}

/// Builds a minimal RFC 1035 non-recursive DNS `A` query (`RD=0`).
fn build_dns_a_query(host: &str, txid: u16) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&txid.to_be_bytes());
    buf.extend_from_slice(&0x0000u16.to_be_bytes()); // standard query, RD = 0
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0

    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // root label
    buf.extend_from_slice(&1u16.to_be_bytes()); // QTYPE = A
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    Some(buf)
}

/// Parses a DNS response header. Returns `Some(true)` if `RCODE == 0` with at
/// least one answer record, `Some(false)` for a valid response with no answers
/// (such as `NXDOMAIN`), or `None` if malformed / wrong transaction ID.
fn parse_dns_response(packet: &[u8], expected_txid: u16) -> Option<bool> {
    if packet.len() < 12 {
        return None;
    }
    let txid = u16::from_be_bytes([packet[0], packet[1]]);
    if txid != expected_txid {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let is_response = (flags & 0x8000) != 0;
    if !is_response {
        return None;
    }
    let rcode = flags & 0x000F;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);
    Some(rcode == 0 && ancount > 0)
}

/// Fallback DNS check over Cloudflare's HTTPS DoH endpoint when UDP 53 is blocked.
fn probe_dns_doh(host: &str) -> DnsProbe {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();
    let url = format!("https://1.1.1.1/dns-query?name={host}&type=A");
    let Ok(mut response) = agent
        .get(&url)
        .header("Accept", "application/dns-json")
        .header("User-Agent", "omniphp-local-dev")
        .call()
    else {
        return DnsProbe::TransportFailed;
    };
    let Ok(body) = response.body_mut().read_to_string() else {
        return DnsProbe::TransportFailed;
    };
    if doh_json_has_answer(&body) { DnsProbe::Resolved } else { DnsProbe::NotYet }
}

fn doh_json_has_answer(json: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return false;
    };
    let status = value.get("Status").and_then(|v| v.as_u64());
    let has_answers = value
        .get("Answer")
        .and_then(|v| v.as_array())
        .is_some_and(|answers| !answers.is_empty());
    status == Some(0) && has_answers
}

// ---- HTTPS reachability check -----------------------------------------------

enum SiteProbe {
    Ready,
    NotReady(String),
}

fn check_site_reachable(agent: &ureq::Agent, url: &str) -> SiteProbe {
    match agent.head(url).header("User-Agent", "omniphp-local-dev").call() {
        Ok(response) => {
            let status = response.status().as_u16();
            if is_http_status_ready(status) {
                SiteProbe::Ready
            } else {
                SiteProbe::NotReady(format!("Cloudflare returned HTTP {status}"))
            }
        }
        Err(error) => {
            let text = error.to_string();
            let reason = if text.to_lowercase().contains("dns") || text.to_lowercase().contains("resolve") {
                "waiting for local DNS".to_string()
            } else {
                "waiting for tunnel route".to_string()
            };
            SiteProbe::NotReady(reason)
        }
    }
}

/// Any HTTP status from the site (including redirects like WordPress's 301/302
/// or app-level 401/403/404/405/500) proves the tunnel reaches Apache.
/// Status 530 is Cloudflare's own "origin DNS / tunnel unavailable" error.
fn is_http_status_ready(status: u16) -> bool {
    status != 530
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_public_address_in_cloudflared_output() {
        let output = "2026-11-21T22:00:00Z INF Requesting new quick Tunnel on trycloudflare.com...\n\
                      2026-11-21T22:00:02Z INF |  https://shop-demo-blue-river.trycloudflare.com   |\n";
        assert_eq!(
            find_tunnel_url(output).as_deref(),
            Some("https://shop-demo-blue-river.trycloudflare.com")
        );
        assert_eq!(find_tunnel_url("INF Requesting new quick Tunnel on trycloudflare.com..."), None);
    }

    #[test]
    fn detects_registered_tunnel_connection() {
        assert!(!is_tunnel_registered("INF Requesting new quick Tunnel on trycloudflare.com..."));
        assert!(is_tunnel_registered(
            "2026-12-17T18:44:43Z INF Registered tunnel connection connIndex=0 connection=abc ip=198.41.200.63"
        ));
    }

    #[test]
    fn extracts_hostname_from_tunnel_url() {
        assert_eq!(
            tunnel_host("https://shop-demo-blue-river.trycloudflare.com"),
            Some("shop-demo-blue-river.trycloudflare.com")
        );
        assert_eq!(tunnel_host("http://not-https.example"), None);
    }

    #[test]
    fn builds_dns_query_and_parses_responses() {
        let packet = build_dns_a_query("demo-site.trycloudflare.com", 0x1234).unwrap();
        assert_eq!(&packet[0..2], &[0x12, 0x34]); // txid
        assert_eq!(&packet[2..4], &[0x00, 0x00]); // RD=0
        assert_eq!(&packet[4..6], &[0x00, 0x01]); // QDCOUNT=1
        assert_eq!(packet[12], 9); // "demo-site".len()
        assert_eq!(&packet[13..22], b"demo-site");
        assert_eq!(&packet[packet.len() - 5..], &[0, 0, 1, 0, 1]); // root + A + IN

        // NOERROR with 2 answers -> resolved
        let ok_reply = [0x12, 0x34, 0x84, 0x00, 0, 1, 0, 2, 0, 0, 0, 0];
        assert_eq!(parse_dns_response(&ok_reply, 0x1234), Some(true));
        // Wrong txid -> ignored
        assert_eq!(parse_dns_response(&ok_reply, 0x9999), None);
        // NXDOMAIN (RCODE=3) -> valid reply, not yet resolved
        let nxdomain = [0x12, 0x34, 0x84, 0x03, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_dns_response(&nxdomain, 0x1234), Some(false));
        // NOERROR with 0 answers -> not yet resolved
        let empty = [0x12, 0x34, 0x84, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_dns_response(&empty, 0x1234), Some(false));
    }

    #[test]
    fn parses_doh_json_answers() {
        let resolved = r#"{"Status":0,"Answer":[{"name":"a.trycloudflare.com","type":1,"data":"104.16.1.1"}]}"#;
        let nxdomain = r#"{"Status":3,"Authority":[{"name":"trycloudflare.com","type":6}]}"#;
        let no_answers = r#"{"Status":0,"Answer":[]}"#;
        assert!(doh_json_has_answer(resolved));
        assert!(!doh_json_has_answer(nxdomain));
        assert!(!doh_json_has_answer(no_answers));
    }

    #[test]
    fn classifies_http_readiness() {
        assert!(is_http_status_ready(200));
        assert!(is_http_status_ready(301));
        assert!(is_http_status_ready(302));
        assert!(is_http_status_ready(403));
        assert!(is_http_status_ready(404));
        assert!(is_http_status_ready(405));
        assert!(is_http_status_ready(500));
        assert!(!is_http_status_ready(530));
    }
}
