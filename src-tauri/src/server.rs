// Companion HTTP + WebSocket server for phone / remote access.
//
// It serves the SAME built React bundle the desktop webview uses (via Tauri's
// embedded asset resolver) and mirrors the app's commands over the network:
//   POST /rpc/:command   → one-shot commands (JSON in, JSON out)
//   GET  /ws?token=...   → streaming commands multiplexed by request id
//   GET  /*              → the built UI (SPA)
//
// Security: every /rpc and /ws call must carry the shared bearer token, or come
// from a device signed in to the same Tailscale account as this Mac (see
// `tailnet_owner_device`), so a phone of yours works without scanning the QR
// code first. Dangerous
// agent actions (shell, file writes/moves/deletes) are gated by an approval that
// pops up ON THE DESKTOP MAC — the remote device can request, but a human at the
// Mac must approve. Bind is LAN/Tailscale-facing; never port-forward publicly.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path, Query, State,
    },
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::EventSink;

/// Pending remote approvals keyed by id — shared between the axum handlers (which
/// create and await them) and the `resolve_remote_approval` command (which the
/// desktop UI calls to fulfil them).
#[derive(Default, Clone)]
pub struct ApprovalRegistry(Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>);

impl ApprovalRegistry {
    /// Called from the desktop after the user approves/denies on the Mac.
    pub fn resolve(&self, id: &str, approved: bool) {
        if let Some(tx) = self.0.lock().unwrap().remove(id) {
            let _ = tx.send(approved);
        }
    }
    fn register(&self, id: String, tx: oneshot::Sender<bool>) {
        self.0.lock().unwrap().insert(id, tx);
    }
    fn cancel(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

/// Per-request cancellation flags for streaming generation, shared between the
/// task running the stream and the `cancel_generation` command the UI calls when
/// the user hits Stop. Keyed by a client-supplied request id so Stop actually
/// aborts the upstream request (and stops burning cloud credits) instead of just
/// ignoring tokens on the client.
#[derive(Default, Clone)]
pub struct CancelRegistry(Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

impl CancelRegistry {
    /// Register a fresh flag for `id` and return it for the stream loop to poll.
    pub fn register(&self, id: String) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.0.lock().unwrap().insert(id, flag.clone());
        flag
    }
    /// Signal the stream for `id` to stop (called from the desktop when Stop is hit).
    pub fn cancel(&self, id: &str) {
        if let Some(f) = self.0.lock().unwrap().get(id) {
            f.store(true, Ordering::Relaxed);
        }
    }
    pub fn remove(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

/// The desktop's current settings (API key, model, generation options, …), pushed
/// from the webview so a paired phone uses the *same* configuration instead of its
/// own empty per-device localStorage. Held as the raw JSON the frontend serializes.
#[derive(Default, Clone)]
pub struct RemoteSettings(Arc<Mutex<Option<String>>>);

impl RemoteSettings {
    pub fn set(&self, json: String) {
        *self.0.lock().unwrap() = Some(json);
    }
    /// The last-pushed settings as JSON (Null if the frontend hasn't pushed yet).
    /// Also read by the desktop tool guard, so both transports share one policy.
    pub fn value(&self) -> Value {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null)
    }
}

/// Lifecycle handle for the running server (shutdown signal + wake-lock child).
#[derive(Default)]
pub struct RemoteState(Mutex<RemoteInner>);

#[derive(Default)]
struct RemoteInner {
    shutdown: Option<oneshot::Sender<()>>,
    caffeinate: Option<std::process::Child>,
    token: String,
    port: u16,
    running: bool,
}

/// State handed to every axum handler.
#[derive(Clone)]
struct ServerCtx {
    app: AppHandle,
    token: String,
    registry: ApprovalRegistry,
    settings: RemoteSettings,
}

/// Start (or restart) the server. Returns the reachable URLs + token.
pub async fn start(
    app: AppHandle,
    state: &RemoteState,
    registry: &ApprovalRegistry,
    settings: &RemoteSettings,
    port: u16,
    token: String,
    wake_lock: bool,
) -> Result<Value, String> {
    // Tear down any previous instance first.
    stop(state);

    let ctx = ServerCtx {
        app: app.clone(),
        token: token.clone(),
        registry: registry.clone(),
        settings: settings.clone(),
    };
    let router = Router::new()
        .route("/rpc/:command", post(rpc))
        .route("/ws", get(ws_upgrade))
        .fallback(get(serve_asset))
        .with_state(ctx);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Could not bind port {port}: {e}"))?;

    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        // Connect info: auth needs the caller's address to recognise a request
        // relayed by `tailscale serve` (loopback) or sent from a tailnet peer.
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    // Away mode: keep the Mac awake (but let the display sleep) while serving.
    // `-w <pid>` makes caffeinate exit automatically if the app quits, so the
    // wake-lock can't outlive the process even if `stop` is never called.
    let caffeinate = if wake_lock {
        std::process::Command::new("caffeinate")
            .args(["-i", "-w", &std::process::id().to_string()])
            .spawn()
            .ok()
    } else {
        None
    };

    {
        let mut inner = state.0.lock().unwrap();
        inner.shutdown = Some(tx);
        inner.caffeinate = caffeinate;
        inner.token = token;
        inner.port = port;
        inner.running = true;
    }

    Ok(urls(state))
}

/// Stop the server and release the wake-lock.
pub fn stop(state: &RemoteState) {
    let mut inner = state.0.lock().unwrap();
    if let Some(tx) = inner.shutdown.take() {
        let _ = tx.send(());
    }
    if let Some(mut child) = inner.caffeinate.take() {
        let _ = child.kill();
    }
    inner.running = false;
}

/// Reachable URLs (LAN + Tailscale) plus token / running state, for the UI + QR.
pub fn urls(state: &RemoteState) -> Value {
    let inner = state.0.lock().unwrap();
    let port = if inner.port == 0 { 8787 } else { inner.port };
    let lan = local_ip_address::local_ip()
        .ok()
        .map(|ip| format!("http://{ip}:{port}"));
    let tailscale = tailscale_ip().map(|ip| format!("http://{ip}:{port}"));
    // Preferred when present: a `tailscale serve` HTTPS endpoint (secure context —
    // better on mobile: clipboard, installable PWA, no "Not Secure" banner).
    let tailscale_https = tailscale_https_url(port);
    json!({
        "running": inner.running,
        "port": port,
        "token": inner.token,
        "lan": lan,
        "tailscale": tailscale,
        "tailscaleHttps": tailscale_https,
    })
}

/// The `tailscale` CLI, set up so it can reach the Tailscale app.
///
/// The macOS CLI is a shim that talks to the Tailscale app, and it only does so
/// when TERM is set — from a terminal it always is; in an app started from
/// Finder it is not, and the shim prints "The Tailscale GUI failed to start"
/// and gives up. That is why the HTTPS link never appeared in the installed
/// app while every command worked when tried by hand.
fn ts_command(bin: &str) -> std::process::Command {
    let mut c = std::process::Command::new(bin);
    c.env("TERM", std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()));
    c
}

/// Locate a runnable `tailscale` CLI (GUI apps rarely have it on PATH).
fn tailscale_bin() -> Option<&'static str> {
    const CANDIDATES: [&str; 4] = [
        "tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];
    CANDIDATES.into_iter().find(|bin| {
        ts_command(bin)
            .arg("version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Best-effort Tailscale IPv4 lookup.
fn tailscale_ip() -> Option<String> {
    // Ask the machine, not the CLI. The macOS `tailscale` binary is a shim that
    // talks to the GUI app, and it cannot reach it from the environment a
    // Finder-launched app runs in — it prints "The Tailscale GUI failed to
    // start" and exits 0 no matter which variables you hand it. Meanwhile the
    // address is sitting on a utun interface where anyone can read it.
    if let Some(ip) = tailscale_ip_from_interfaces() {
        return Some(ip);
    }
    // Fall back to the CLI, which does work when the app inherits a terminal's
    // environment (`npm run tauri dev`), and on any platform without the shim.
    let bin = tailscale_bin()?;
    let out = ts_command(bin).args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    first_ipv4(&String::from_utf8_lossy(&out.stdout))
}

/// Tailscale hands every node an address in the carrier-grade NAT range
/// 100.64.0.0/10 and puts it on a `utun` tunnel. Requiring the tunnel matters:
/// a Mac whose own ISP uses CGNAT can hold a 100.64/10 address on `en0`, and
/// offering that as a remote-access link would be quietly wrong.
fn tailscale_ip_from_interfaces() -> Option<String> {
    local_ip_address::list_afinet_netifas()
        .ok()?
        .into_iter()
        .find_map(|(name, ip)| match ip {
            std::net::IpAddr::V4(v4) if name.starts_with("utun") && is_cgnat(v4) => {
                Some(v4.to_string())
            }
            _ => None,
        })
}

fn is_cgnat(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// The first line that is genuinely an IPv4 address.
///
/// Not the first line, whatever it says. When the Tailscale GUI is not running,
/// the macOS CLI prints "The Tailscale GUI failed to start: …" to STDOUT and
/// still exits 0, so a success check passes and the message itself was handed
/// back as the address. It reached the UI as
/// `http://The Tailscale GUI failed to start: …:8787` and was encoded into the
/// QR code, which phones then refused as unreadable. Parsing instead of trusting
/// turns any such output into "not detected", which the panel already handles.
fn first_ipv4(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(str::trim)
        .find(|l| l.parse::<std::net::Ipv4Addr>().is_ok())
        .map(str::to_string)
}

/// This node's MagicDNS name (e.g. `machine.tailnet.ts.net`), used for the HTTPS URL.
fn tailscale_dns_name() -> Option<String> {
    let bin = tailscale_bin()?;
    let out = ts_command(bin).args(["status", "--json"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let name = v.get("Self")?.get("DNSName")?.as_str()?.trim_end_matches('.');
    (!name.is_empty()).then(|| name.to_string())
}

/// If `tailscale serve` is exposing OUR port over HTTPS, return that https URL.
fn tailscale_https_url(port: u16) -> Option<String> {
    let bin = tailscale_bin()?;
    let out = ts_command(bin)
        .args(["serve", "status", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let web = v.get("Web")?.as_object()?;
    let needle = format!(":{port}");
    for (host_key, cfg) in web {
        // host_key looks like "machine.tailnet.ts.net:443".
        let proxies_our_port = cfg
            .get("Handlers")
            .and_then(|h| h.as_object())
            .map(|handlers| {
                handlers.values().any(|hd| {
                    hd.get("Proxy")
                        .and_then(|p| p.as_str())
                        .map(|p| p.contains(&needle))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        if proxies_our_port {
            let host = host_key.split(':').next().unwrap_or(host_key);
            return Some(format!("https://{host}"));
        }
    }
    None
}

/// Turn on `tailscale serve` HTTPS for our port and return the resulting URL.
/// Requires Tailscale installed + Serve/HTTPS enabled for the tailnet. Bounded by a
/// timeout so a headless `--bg` invocation (no controlling tty) can't hang the UI.
pub async fn serve_enable(state: &RemoteState) -> Result<String, String> {
    let port = {
        let inner = state.0.lock().unwrap();
        if inner.port == 0 { 8787 } else { inner.port }
    };
    // Already serving over HTTPS? Just hand back the URL.
    if let Some(u) = tailscale_https_url(port) {
        return Ok(u);
    }
    let bin = tailscale_bin().ok_or("Tailscale isn't installed on this Mac.")?;
    let run = tokio::process::Command::from(ts_command(bin))
        .args(["serve", "--bg", &format!("localhost:{port}")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(6), run).await;

    // Guidance shown when the app can't drive `serve` itself — the Mac App Store
    // Tailscale blocks config-writes by other apps, so it must be run manually.
    let manual = format!(
        "Enable HTTPS certificates for your tailnet at https://login.tailscale.com/admin/dns , then run  tailscale serve --bg localhost:{port}  in Terminal — the HTTPS link then appears here automatically. (The Mac App Store Tailscale can't be driven by the app; the standalone build from tailscale.com/download can.)"
    );

    match out {
        Ok(Ok(o)) => {
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            // Serve is a per-tailnet capability; the CLI prints an enable link.
            if msg.contains("/f/serve") || msg.contains("not enabled") {
                let link = msg
                    .split_whitespace()
                    .find(|w| w.contains("login.tailscale.com"))
                    .unwrap_or("https://login.tailscale.com/admin/dns");
                return Err(format!(
                    "Tailscale Serve isn't enabled for your tailnet yet. Enable it here, then click Enable HTTPS again:  {link}"
                ));
            }
            // App Store sandbox refuses the write from a non-GUI caller.
            if msg.contains("GUI failed to start") || msg.contains("CLIError") {
                return Err(manual);
            }
            tailscale_https_url(port)
                .or_else(|| tailscale_dns_name().map(|n| format!("https://{n}")))
                .ok_or(manual)
        }
        Ok(Err(e)) => Err(format!("run tailscale serve: {e}")),
        // Hung (the App Store build stalls on writes) — fall back to guidance.
        Err(_) => tailscale_https_url(port).ok_or(manual),
    }
}

// ---- auth ----------------------------------------------------------------

/// Length-independent-leak-only constant-time byte comparison (guards the token
/// check against timing side-channels).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn bearer_ok(ctx: &ServerCtx, headers: &HeaderMap) -> bool {
    if ctx.token.is_empty() {
        return false; // fail closed — never serve command endpoints without a token
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|s| s.trim());
    match bearer {
        Some(b) => constant_time_eq(b.as_bytes(), ctx.token.as_bytes()),
        None => false,
    }
}

/// The pairing token, or failing that, one of the owner's own Tailscale devices.
async fn authorized(ctx: &ServerCtx, headers: &HeaderMap, peer: SocketAddr) -> bool {
    if ctx.token.is_empty() {
        return false; // remote access was never set up: nothing is trusted
    }
    bearer_ok(ctx, headers) || tailnet_owner_device(headers, peer).await
}

// ---- tailnet identity ------------------------------------------------------
//
// A phone that has never scanned the QR code (or whose Safari / home-screen app
// lost the saved token) has no token, yet it may well be the owner's own phone on
// the owner's own tailnet — Tailscale has already authenticated it. So a request
// is also let in when Tailscale vouches that it comes from a device signed in to
// the SAME Tailscale account as this Mac:
//
// * via `tailscale serve` (https://<mac>.<tailnet>.ts.net): the proxy connects
//   from loopback and sets `Tailscale-User-Login` to the caller's login. tailscaled
//   deletes any client-supplied copy of that header first, adds none for Funnel
//   (public) or tagged-device traffic, and a LAN client can't fake a loopback
//   source address — so the header is trustworthy exactly when the peer is local.
// * direct to http://100.x.y.z:<port>: the source address is a tailnet address,
//   and `tailscale whois` names its owner.
//
// Anyone else — other Tailscale users the Mac is shared with, tagged servers,
// LAN devices, Funnel visitors — still needs the token.

const TS_LOGIN_HEADER: &str = "tailscale-user-login";

async fn tailnet_owner_device(headers: &HeaderMap, peer: SocketAddr) -> bool {
    let ip = peer.ip();
    let via_serve = ip.is_loopback();
    let login = headers
        .get(TS_LOGIN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());
    if via_serve && login.is_none() {
        return false; // a local process or Funnel visitor, not a tailnet device
    }
    if !via_serve && !is_tailnet_ip(ip) {
        return false;
    }
    tokio::task::spawn_blocking(move || {
        let Some(owner) = tailnet_owner() else { return false };
        let caller = if via_serve { login } else { whois_login(ip) };
        caller.is_some_and(|c| c.eq_ignore_ascii_case(&owner))
    })
    .await
    .unwrap_or(false)
}

fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_cgnat(v4),
        // Tailscale's IPv6 range, fd7a:115c:a1e0::/48.
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

type Cached<T> = Mutex<Option<(std::time::Instant, T)>>;
const TS_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// The Tailscale login this Mac is signed in as (e.g. "me@example.com").
fn tailnet_owner() -> Option<String> {
    static OWNER: Cached<Option<String>> = Mutex::new(None);
    if let Some((at, v)) = OWNER.lock().unwrap().as_ref() {
        if at.elapsed() < TS_TTL {
            return v.clone();
        }
    }
    let v = (|| {
        let out = ts_command(tailscale_bin()?).args(["status", "--json"]).output().ok()?;
        let j: Value = serde_json::from_slice(&out.stdout).ok()?;
        owner_login_from_status(&j)
    })();
    // Only remember a success: a lookup that failed because Tailscale was
    // still starting shouldn't lock the phone out for five minutes.
    if v.is_some() {
        *OWNER.lock().unwrap() = Some((std::time::Instant::now(), v.clone()));
    }
    v
}

fn owner_login_from_status(j: &Value) -> Option<String> {
    let id = j.get("Self")?.get("UserID")?;
    let id = id.as_u64().map(|n| n.to_string()).or_else(|| id.as_str().map(String::from))?;
    j.get("User")?.get(&id)?.get("LoginName")?.as_str().map(String::from)
}

/// The login owning the tailnet node at `ip`, or None for a tagged node (owned
/// by the tailnet, not a person) or an address Tailscale doesn't know.
fn whois_login(ip: IpAddr) -> Option<String> {
    static SEEN: Mutex<Option<HashMap<IpAddr, (std::time::Instant, Option<String>)>>> =
        Mutex::new(None);
    if let Some((at, v)) = SEEN.lock().unwrap().get_or_insert_with(HashMap::new).get(&ip) {
        if at.elapsed() < TS_TTL {
            return v.clone();
        }
    }
    let v = (|| {
        let out = ts_command(tailscale_bin()?)
            .args(["whois", "--json", &ip.to_string()])
            .output()
            .ok()?;
        let j: Value = serde_json::from_slice(&out.stdout).ok()?;
        login_from_whois(&j)
    })();
    SEEN.lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(ip, (std::time::Instant::now(), v.clone()));
    v
}

fn login_from_whois(j: &Value) -> Option<String> {
    let tagged = j
        .get("Node")
        .and_then(|n| n.get("Tags"))
        .and_then(|t| t.as_array())
        .is_some_and(|t| !t.is_empty());
    if tagged {
        return None;
    }
    j.get("UserProfile")?.get("LoginName")?.as_str().map(String::from)
}

// ---- remote filesystem confinement ---------------------------------------

/// Resolve a remote-supplied path through the shared guard: confined to the
/// configured agent workspace, with `..`, symlink escapes and protected locations
/// (credentials, shell startup files, launch agents) refused.
///
/// Desktop tool calls run through the very same `guard::confine`, so there is one
/// definition of "where may the agent touch" rather than two that can drift.
fn confine(ctx: &ServerCtx, path: &str) -> Result<String, String> {
    crate::guard::confine(&crate::guard::Policy::from_settings(&ctx.settings.value()), path)
}

/// Block until the desktop user approves (or denies / times out) an action.
async fn require_approval(ctx: &ServerCtx, title: &str, body: &str) -> Result<(), String> {
    require_approval_diff(ctx, title, body, None).await
}

/// Like `require_approval`, but also sends a `diff` preview so the human at the Mac
/// sees exactly what a file write/edit will change before approving.
async fn require_approval_diff(
    ctx: &ServerCtx,
    title: &str,
    body: &str,
    diff: Option<String>,
) -> Result<(), String> {
    let id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel::<bool>();
    ctx.registry.register(id.clone(), tx);
    let _ = ctx.app.emit(
        "remote-approval",
        json!({ "id": id, "title": title, "body": body, "diff": diff }),
    );
    match tokio::time::timeout(std::time::Duration::from_secs(300), rx).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err("Denied on the desktop Mac".to_string()),
        _ => {
            ctx.registry.cancel(&id);
            Err("No response on the desktop Mac (approval timed out)".to_string())
        }
    }
}

/// A capped, naive line-level diff for the approval preview: old lines as `-`,
/// new lines as `+`. Good enough to see what an edit/overwrite does.
pub(crate) fn preview_diff(old: &str, new: &str) -> String {
    const MAX: usize = 200;
    let mut out = String::new();
    for l in old.lines().take(MAX) {
        out.push_str("- ");
        out.push_str(l);
        out.push('\n');
    }
    if old.lines().count() > MAX {
        out.push_str("… (truncated)\n");
    }
    for l in new.lines().take(MAX) {
        out.push_str("+ ");
        out.push_str(l);
        out.push('\n');
    }
    if new.lines().count() > MAX {
        out.push_str("… (truncated)\n");
    }
    out
}

// ---- API-key confidentiality ---------------------------------------------

/// Placeholder the phone sees in place of a real key: non-empty so the UI's
/// "is a key configured?" checks pass, but never the actual secret. The server
/// treats it as "empty" and injects the Mac's real key.
const REMOTE_KEY_SENTINEL: &str = "__stored-on-mac__";

fn is_placeholder_or_empty(k: &str) -> bool {
    k.is_empty() || k == REMOTE_KEY_SENTINEL
}

/// Strip secrets from the settings blob before it's ever sent to a paired device.
/// A configured key becomes a non-empty sentinel (so the phone knows one exists)
/// but never the real value; the pairing token is removed outright. Provider calls
/// run on the Mac, which injects the real key, so it never traverses the LAN or
/// lives in the phone's storage.
fn strip_secrets(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        // Every provider key. This listed only the first two, so a Google,
        // Anthropic or OpenAI key went to the phone as itself.
        for k in ["openrouterKey", "customKey", "anthropicKey", "openaiKey", "googleKey", "elevenlabsKey"] {
            let configured = o.get(k).and_then(|x| x.as_str()).map_or(false, |s| !s.is_empty());
            o.insert(
                k.into(),
                Value::String(if configured { REMOTE_KEY_SENTINEL.into() } else { String::new() }),
            );
        }
        o.remove("remoteToken");
    }
    v
}

/// The Mac's own API key appropriate for `base_url` (OpenRouter vs. a custom
/// OpenAI-compatible endpoint), read from the desktop-pushed `settings` JSON.
pub(crate) fn mac_key_for(settings: &Value, base_url: &str, model: &str) -> String {
    let pick = |k: &str| settings.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    // A prefixed model goes straight to its provider, with no base URL to go
    // by. Choosing on the URL alone handed "google:…" the OpenRouter key: the
    // request failed, and the OpenRouter key was sent to Google.
    if let (Some(direct), _) = crate::providers::split(model) {
        return pick(match direct {
            crate::providers::Direct::Anthropic => "anthropicKey",
            crate::providers::Direct::OpenAi => "openaiKey",
            crate::providers::Direct::Google => "googleKey",
        });
    }
    if base_url.contains("openrouter.ai") {
        pick("openrouterKey")
    } else {
        let custom = pick("customKey");
        if custom.is_empty() {
            pick("openrouterKey")
        } else {
            custom
        }
    }
}

/// Fill in `params.apiKey` with `key` when the incoming key is empty.
fn inject_key_value(mut args: Value, key: &str) -> Value {
    if !key.is_empty() {
        if let Some(params) = args.get_mut("params").and_then(|p| p.as_object_mut()) {
            let needs = params
                .get("apiKey")
                .and_then(|v| v.as_str())
                .map_or(true, is_placeholder_or_empty);
            if needs {
                params.insert("apiKey".into(), Value::String(key.to_string()));
            }
        }
    }
    args
}

/// Inject the Mac's key chosen by `params.baseUrl` (for chat/text calls that carry
/// a base URL). The phone never needs — or receives — the key.
fn inject_key(ctx: &ServerCtx, args: Value) -> Value {
    let param = |k: &str| {
        args.get("params")
            .and_then(|p| p.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let key = mac_key_for(&ctx.settings.value(), &param("baseUrl"), &param("model"));
    inject_key_value(args, &key)
}

// ---- the Mac's screen, from the phone ---------------------------------------
//
// Seeing the screen and driving the mouse and keyboard is the most a paired
// phone can do, so it is gated like opening a terminal: approved once on the
// Mac (or automatically in away mode), then free for as long as it is in use.
// Left alone for SCREEN_IDLE it lapses and the next request asks again. The Mac
// is told with a notification whenever the phone takes the screen over.

/// How long the phone keeps screen access without using it.
const SCREEN_IDLE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// When the phone last used its screen access, if it has any. A tokio mutex,
/// held across the approval, so a burst of requests asks the Mac once.
static SCREEN_GRANT: tokio::sync::Mutex<Option<std::time::Instant>> = tokio::sync::Mutex::const_new(None);

async fn require_screen(ctx: &ServerCtx) -> Result<(), String> {
    let mut grant = SCREEN_GRANT.lock().await;
    if let Some(at) = *grant {
        if at.elapsed() < SCREEN_IDLE {
            *grant = Some(std::time::Instant::now());
            return Ok(());
        }
    }
    require_approval(
        ctx,
        "Let your phone see and control this Mac?",
        "Screenshots of this screen go to your phone, and it can click, type and press keys here.",
    )
    .await?;
    *grant = Some(std::time::Instant::now());
    crate::tasks::notify(
        &ctx.app,
        "Your phone is controlling this Mac",
        "It can see the screen and use the mouse and keyboard.",
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsAsleep(display: u32) -> bool;
}

/// Wake the Mac's display if it has gone to sleep. The phone is mostly used
/// when nobody is at the Mac, which is exactly when the display is off, and a
/// sleeping display captures as a black rectangle. `caffeinate -u` declares
/// the user active, which turns it back on, and keeps it on a little while.
async fn wake_display() {
    #[cfg(target_os = "macos")]
    {
        // One keep-awake at a time: Live asks every few seconds, and each
        // caffeinate already holds the display for 30.
        static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        let asleep = unsafe { CGDisplayIsAsleep(CGMainDisplayID()) };
        let due = {
            let mut last = LAST.lock().unwrap();
            let due = asleep || last.map_or(true, |t| t.elapsed() > std::time::Duration::from_secs(20));
            if due {
                *last = Some(std::time::Instant::now());
            }
            due
        };
        if due {
            let _ = tokio::process::Command::new("/usr/bin/caffeinate").args(["-u", "-t", "30"]).spawn();
        }
        if asleep {
            // Long enough for the panel to light and the desktop to be drawn.
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
    }
}

/// Run a mouse/keyboard action off the async runtime: typing waits between
/// keystrokes, and a worker thread must not sit in those sleeps.
async fn control<F>(f: F) -> Result<Value, String>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    let done = tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())??;
    Ok(Value::String(done))
}

// ---- /rpc (one-shot commands) --------------------------------------------

async fn rpc(
    State(ctx): State<ServerCtx>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(command): Path<String>,
    headers: HeaderMap,
    Json(args): Json<Value>,
) -> Response {
    if !authorized(&ctx, &headers, peer).await {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response();
    }
    match dispatch_rpc(&ctx, &command, args).await {
        Ok(v) => Json(json!({ "result": v })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

/// Deserialize the `params` object commands receive (mirrors `invoke(name, {params})`).
fn params<T: DeserializeOwned>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.get("params").cloned().unwrap_or(Value::Null))
        .map_err(|e| e.to_string())
}

/// The Video tab's form, from an RPC's arguments.
fn form(args: &Value) -> Result<crate::motion::Form, String> {
    serde_json::from_value(args.get("form").cloned().unwrap_or(Value::Null)).map_err(|e| format!("bad form: {e}"))
}

async fn dispatch_rpc(ctx: &ServerCtx, command: &str, args: Value) -> Result<Value, String> {
    let s = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    match command {
        // --- text / models (safe) — the Mac injects its own key ---
        "chat_completion" => crate::chat_completion(params(&inject_key(ctx, args.clone()))?).await,
        "list_openrouter_models" => {
            let mut key = args.get("apiKey").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if is_placeholder_or_empty(&key) {
                key = mac_key_for(&ctx.settings.value(), "https://openrouter.ai", "");
            }
            let key = if key.is_empty() { None } else { Some(key) };
            serde_json::to_value(crate::list_openrouter_models(key).await?).map_err(|e| e.to_string())
        }
        "list_ollama_models" => Ok(json!(crate::list_ollama_models(s("baseUrl")).await?)),
        // A direct provider's models. The phone holds a placeholder, never the
        // key; the Mac lists them on its own key for that provider. Missing
        // from here, the phone's pickers said "no models; check the key" while
        // the very same key was doing the work.
        "list_provider_image_models" => {
            let provider = s("provider");
            let key = mac_key_for(&ctx.settings.value(), "", &format!("{provider}:"));
            Ok(json!(crate::list_provider_image_models(provider, key).await?))
        }
        "list_provider_models" => {
            let provider = s("provider");
            let key = mac_key_for(&ctx.settings.value(), "", &format!("{provider}:"));
            Ok(json!(crate::list_provider_models(provider, key).await?))
        }
        "list_comfy_checkpoints" => Ok(json!(crate::list_comfy_checkpoints(s("baseUrl")).await?)),
        "system_info" => Ok(crate::system_info()),
        // The desktop's settings, so a paired phone adopts the same model/options —
        // but with secrets (API key, token) stripped: the key never leaves the Mac.
        "get_remote_settings" => Ok(strip_secrets(ctx.settings.value())),
        // Shared key/value store (chat history), same on desktop and phone.
        "remote_store_get" => {
            Ok(crate::remote_store_get(s("key")).map(Value::String).unwrap_or(Value::Null))
        }
        "remote_store_set" => {
            crate::remote_store_set(s("key"), s("value"))?;
            Ok(Value::Null)
        }
        // Conflict-free list merge (chat sessions + Write documents). This is how a
        // phone pulls the Mac's chats/docs — without it, phone sync fell back to
        // local-only and never saw the desktop's data.
        "store_merge_list" => {
            Ok(Value::String(crate::store_merge_list(s("key"), s("incoming"))?))
        }
        // Shared image gallery (files on the Mac), same on desktop and phone.
        "image_put" => {
            crate::image_put(s("id"), s("record"))?;
            Ok(Value::Null)
        }
        "image_list" => Ok(Value::Array(crate::image_list())),
        // Document version history — same store, so a draft snapshotted on the
        // Mac is restorable from the phone and vice versa.
        "doc_version_put" => {
            let at = args.get("at").and_then(|v| v.as_i64()).unwrap_or(0);
            crate::doc_version_put(s("docId"), at, s("record"))?;
            Ok(Value::Null)
        }
        "doc_version_list" => Ok(Value::Array(crate::doc_version_list(s("docId")))),
        "doc_version_get" => {
            let at = args.get("at").and_then(|v| v.as_i64()).unwrap_or(0);
            Ok(crate::doc_version_get(s("docId"), at).map(Value::String).unwrap_or(Value::Null))
        }
        "doc_versions_clear" => {
            crate::doc_versions_clear(s("docId"))?;
            Ok(Value::Null)
        }
        // A file dropped onto the phone's terminal: the Mac writes the bytes and
        // hands back a path the shell can actually open.
        "save_dropped_file" => Ok(Value::String(crate::save_dropped_file(
            s("base64"),
            s("name"),
        )?)),
        // Images attached to a chat message. Bytes only: the path variant reads
        // anywhere on the Mac, so it stays off the remote surface.
        "attach_image_bytes" => serde_json::to_value(crate::attach::attach_image_bytes(s("base64"), s("name"))?)
            .map_err(|e| e.to_string()),
        "attachment_get" => Ok(Value::String(crate::attach::attachment_get(s("id"))?)),
        // The assistant. A task runs on the Mac whoever started it; the phone
        // starts, watches and answers. The key is resolved on the Mac from the
        // model, never taken from the phone.
        "task_start" => {
            let list = |k: &str| args.get(k).and_then(|v| v.as_array()).cloned().unwrap_or_default();
            serde_json::to_value(crate::tasks::start(&ctx.app, s("goal"), list("images"), s("baseUrl"), s("model"), list("history"), &s("kind"))?)
                .map_err(|e| e.to_string())
        }
        "task_send" => {
            let images = args.get("images").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            crate::tasks::send(&ctx.app, &s("id"), s("text"), images, s("baseUrl"), s("model"))?;
            Ok(Value::Null)
        }
        "task_list" => Ok(Value::Array(crate::tasks::list(&ctx.app))),
        // Motion graphics. Like a task, the job runs on the Mac with the Mac's
        // keys (ElevenLabs, OpenRouter); the phone starts and watches it.
        "motion_audio" => Ok(Value::String(crate::motion::motion_audio(s("id"), s("file"))?)),
        "motion_get" => serde_json::to_value(crate::motion::motion_get(ctx.app.clone(), s("id"), args.get("since").and_then(|v| v.as_u64()))?)
            .map_err(|e| e.to_string()),
        "motion_options" => crate::motion::motion_options(ctx.app.clone()).await,
        "motion_list" => Ok(Value::Array(crate::motion::motion_list(ctx.app.clone()))),
        "motion_new" => serde_json::to_value(crate::motion::motion_new(ctx.app.clone(), s("baseUrl"), s("model"))).map_err(|e| e.to_string()),
        "motion_save" => serde_json::to_value(crate::motion::motion_save(ctx.app.clone(), s("id"), form(&args)?)?).map_err(|e| e.to_string()),
        "motion_add_asset" => serde_json::to_value(crate::motion::motion_add_asset(ctx.app.clone(), s("id"), s("attachment"), s("name"))?).map_err(|e| e.to_string()),
        "motion_remove_asset" => serde_json::to_value(crate::motion::motion_remove_asset(ctx.app.clone(), s("id"), s("file"))?).map_err(|e| e.to_string()),
        "motion_asset" => Ok(Value::String(crate::motion::motion_asset(s("id"), s("file"))?)),
        "motion_script" => serde_json::to_value(crate::motion::motion_script(ctx.app.clone(), s("id"), form(&args)?).await?).map_err(|e| e.to_string()),
        "motion_make" => serde_json::to_value(crate::motion::motion_make(ctx.app.clone(), s("id"), form(&args)?)?).map_err(|e| e.to_string()),
        "motion_revise" => {
            crate::motion::motion_revise(ctx.app.clone(), s("id"), s("feedback"), s("redo"))?;
            Ok(Value::Null)
        }
        "motion_sample" => Ok(Value::String(
            crate::motion::motion_sample(ctx.app.clone(), s("id"), s("source"), s("model"), s("voice"), s("text")).await?,
        )),
        "motion_delete" => {
            crate::motion::motion_delete(ctx.app.clone(), s("id"));
            Ok(Value::Null)
        }
        "motion_stop" => {
            crate::motion::motion_stop(ctx.app.clone(), s("id"));
            Ok(Value::Null)
        }
        "task_get" => serde_json::to_value(crate::tasks::get(&ctx.app, &s("id"), args.get("since").and_then(|v| v.as_u64()))?)
            .map_err(|e| e.to_string()),
        "task_answer" => {
            let approved = args.get("approved").and_then(|v| v.as_bool());
            let text = args.get("text").and_then(|v| v.as_str()).map(str::to_string);
            crate::tasks::answer(&ctx.app, &s("pendingId"), approved, text)?;
            Ok(Value::Null)
        }
        // The in-app browser panel: the assistant's Chrome, seen and used
        // from here or the phone.
        "browser_view" => {
            let host = { use tauri::Manager; ctx.app.state::<crate::browser::BrowserHost>().inner().clone() };
            crate::browser::view(&host, args.get("target").and_then(|v| v.as_str()).filter(|t| !t.is_empty())).await
        }
        "browser_input" => {
            let host = { use tauri::Manager; ctx.app.state::<crate::browser::BrowserHost>().inner().clone() };
            host.input(&s("target"), args.get("event").unwrap_or(&Value::Null)).await?;
            Ok(Value::Null)
        }
        "browser_resize" => {
            let host = { use tauri::Manager; ctx.app.state::<crate::browser::BrowserHost>().inner().clone() };
            let n = |k: &str| args.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
            host.resize(&s("target"), n("width"), n("height")).await?;
            Ok(Value::Null)
        }
        "browser_window" => {
            let host = { use tauri::Manager; ctx.app.state::<crate::browser::BrowserHost>().inner().clone() };
            if args.get("show").and_then(|v| v.as_bool()).unwrap_or(false) {
                host.show(&s("target")).await?;
            } else {
                host.hide().await;
            }
            Ok(Value::Null)
        }
        "task_stop" => {
            crate::tasks::stop(&ctx.app, &s("id"));
            Ok(Value::Null)
        }
        "task_delete" => {
            crate::tasks::delete(&ctx.app, &s("id"))?;
            Ok(Value::Null)
        }
        "export_library" => {
            let files = args
                .get("files")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            Ok(Value::String(crate::export_library(files)?))
        }
        "video_put" => {
            crate::video::video_put(s("id"), s("record"))?;
            Ok(Value::Null)
        }
        "video_list" => Ok(Value::Array(crate::video::video_list())),
        "video_get" => Ok(crate::video::video_get(s("id")).map(Value::String).unwrap_or(Value::Null)),
        "video_data" => Ok(Value::String(crate::video::video_data(s("id"))?)),
        "video_delete" => {
            crate::video::video_delete(s("id"))?;
            Ok(Value::Null)
        }
        "video_save" => {
            let name = args.get("name").and_then(|v| v.as_str()).map(|x| x.to_string());
            Ok(Value::String(crate::video::video_save(s("id"), name)?))
        }
        "image_get" => Ok(crate::image_get(s("id")).map(Value::String).unwrap_or(Value::Null)),
        "image_delete" => {
            crate::image_delete(s("id"))?;
            Ok(Value::Null)
        }
        // --- image generation (safe) ---
        "generate_image" => Ok(Value::String(crate::generate_image(params(&args)?).await?)),
        "generate_image_comfy" => Ok(Value::String(crate::generate_image_comfy(params(&args)?).await?)),
        "generate_img2img_comfy" => {
            Ok(Value::String(crate::generate_img2img_comfy(params(&args)?).await?))
        }
        "list_image_models" => {
            let a = inject_key_value(
                args.clone(),
                &mac_key_for(&ctx.settings.value(), "https://openrouter.ai", ""),
            );
            serde_json::to_value(crate::list_image_models(params(&a)?).await?)
                .map_err(|e| e.to_string())
        }
        // The key follows the model: "google:…" draws on the Gemini key, a bare
        // id on OpenRouter's.
        "generate_image_openrouter" => {
            let model = args["params"]["model"].as_str().unwrap_or("").to_string();
            let a = inject_key_value(args.clone(), &mac_key_for(&ctx.settings.value(), "https://openrouter.ai", &model));
            Ok(Value::String(crate::generate_image_openrouter(params(&a)?).await?))
        }
        "edit_image_openrouter" => {
            let model = args["params"]["model"].as_str().unwrap_or("").to_string();
            let a = inject_key_value(args.clone(), &mac_key_for(&ctx.settings.value(), "https://openrouter.ai", &model));
            Ok(Value::String(crate::edit_image_openrouter(params(&a)?).await?))
        }
        // --- filesystem / web (read-only, confined to the workspace root) ---
        "fs_read" => Ok(Value::String(crate::fs_read_core(confine(ctx, &s("path"))?)?)),
        "fs_list" => Ok(json!(crate::fs_list_core(confine(ctx, &s("path"))?)?)),
        "fs_search" => {
            let kind = args.get("kind").and_then(|v| v.as_str()).map(|s| s.to_string());
            Ok(json!(crate::fs_search_core(confine(ctx, &s("root"))?, s("query"), kind)?))
        }
        "web_fetch" => Ok(Value::String(crate::web_fetch(s("url")).await?)),
        // --- dangerous → confined AND approved on the Mac ---
        "fs_write" => {
            let path = confine(ctx, &s("path"))?;
            let old = std::fs::read_to_string(&path).unwrap_or_default();
            let diff = preview_diff(&old, &s("content"));
            let title = if old.is_empty() { "Create a file?" } else { "Overwrite a file?" };
            require_approval_diff(ctx, title, &path, Some(diff)).await?;
            Ok(Value::String(crate::fs_write_core(path, s("content"))?))
        }
        "fs_edit" => {
            let path = confine(ctx, &s("path"))?;
            let diff = preview_diff(&s("old"), &s("new"));
            require_approval_diff(ctx, "Edit a file?", &path, Some(diff)).await?;
            crate::fs_edit_core(path, s("old"), s("new"))
        }
        "fs_move" => {
            let from = confine(ctx, &s("from"))?;
            let to = confine(ctx, &s("to"))?;
            require_approval(ctx, "Move a file?", &format!("{from}\n→ {to}")).await?;
            Ok(Value::String(crate::fs_move_core(from, to)?))
        }
        "fs_delete" => {
            let path = confine(ctx, &s("path"))?;
            require_approval(ctx, "Delete this path?", &path).await?;
            Ok(Value::String(crate::fs_delete_core(path)?))
        }
        "run_command" => {
            require_approval(ctx, "Run this command?", &s("command")).await?;
            crate::run_command(s("command")).await
        }
        // Save a generated PNG onto the desktop machine's Downloads folder. Scoped
        // to ~/Downloads by the command itself, so no approval prompt is needed.
        "save_png" => {
            let name = args.get("name").and_then(|v| v.as_str()).map(|s| s.to_string());
            Ok(Value::String(crate::save_png(s("base64"), name)?))
        }
        // Interactive terminal I/O. The session was gated at open (`pty_open` over
        // the WS); keystrokes/resize/close then flow freely to that live shell.
        "pty_write" => {
            use tauri::Manager;
            crate::pty::pty_write_core(&s("id"), &s("data"), &ctx.app.state::<crate::pty::PtyRegistry>())?;
            Ok(Value::Null)
        }
        "pty_resize" => {
            use tauri::Manager;
            let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
            let cols = args.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
            crate::pty::pty_resize_core(&s("id"), rows, cols, &ctx.app.state::<crate::pty::PtyRegistry>())?;
            Ok(Value::Null)
        }
        "pty_kill" => {
            use tauri::Manager;
            crate::pty::pty_kill_core(&s("id"), &ctx.app.state::<crate::pty::PtyRegistry>());
            Ok(Value::Null)
        }
        // --- the Mac's screen (gated: see require_screen) ---
        "capture_screen" => {
            require_screen(ctx).await?;
            wake_display().await;
            Ok(Value::String(crate::screen::capture_screen(ctx.app.clone()).await?))
        }
        "screen_size" => Ok(json!(crate::screen::screen_size(ctx.app.clone())?)),
        "control_trusted" => Ok(json!(crate::control::control_trusted())),
        "control_status" => {
            require_screen(ctx).await?;
            Ok(crate::control::control_status())
        }
        "control_move" | "control_click" | "control_drag" | "control_scroll" | "control_type"
        | "control_key" | "control_system" => {
            require_screen(ctx).await?;
            let f = |k: &str| args.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let (x, y) = (f("x"), f("y"));
            match command {
                "control_move" => control(move || crate::control::control_move(x, y)).await,
                "control_click" => {
                    let button = args.get("button").and_then(|v| v.as_str()).unwrap_or("left").to_string();
                    let count = args.get("count").and_then(|v| v.as_i64()).unwrap_or(1);
                    control(move || crate::control::control_click(x, y, button, count)).await
                }
                "control_drag" => {
                    let (x1, y1, x2, y2) = (f("x1"), f("y1"), f("x2"), f("y2"));
                    control(move || crate::control::control_drag(x1, y1, x2, y2)).await
                }
                "control_scroll" => {
                    let (dx, dy) = (f("dx"), f("dy"));
                    control(move || crate::control::control_scroll(x, y, dx, dy)).await
                }
                "control_type" => {
                    let text = s("text");
                    control(move || crate::control::control_type(text)).await
                }
                "control_key" => {
                    let combo = s("combo");
                    control(move || crate::control::control_key(combo)).await
                }
                _ => {
                    let (action, value) = (s("action"), s("value"));
                    control(move || crate::control::control_system(action, value)).await
                }
            }
        }
        other => Err(format!("unknown or non-RPC command: {other}")),
    }
}

// ---- /ws (streaming commands) --------------------------------------------

#[derive(serde::Deserialize)]
struct WsQuery {
    token: Option<String>,
}

async fn ws_upgrade(
    State(ctx): State<ServerCtx>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<WsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // Fail closed: an empty configured token never authorizes, and the supplied
    // token is compared in constant time.
    let token_ok = !ctx.token.is_empty()
        && q
            .token
            .as_deref()
            .map(|t| constant_time_eq(t.as_bytes(), ctx.token.as_bytes()))
            .unwrap_or(false);
    let ok = token_ok || (!ctx.token.is_empty() && tailnet_owner_device(&headers, peer).await);
    if !ok {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    ws.on_upgrade(move |socket| handle_ws(socket, ctx))
}

/// EventSink that frames streamed events as `{id, event}` onto the WebSocket.
struct WsSink {
    id: u64,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
}
impl EventSink for WsSink {
    fn emit(&self, value: Value) {
        let frame = json!({ "id": self.id, "event": value });
        let _ = self.tx.send(frame.to_string());
    }
}

async fn handle_ws(socket: WebSocket, ctx: ServerCtx) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // Single writer drains the outbound queue to the socket.
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sender.send(Message::Text(msg)).await.is_err() {
                break;
            }
        }
    });

    // Cancellation flags for in-flight streaming generations on THIS connection,
    // keyed by the client's request id, so a `cancel_generation` frame can abort a
    // running `generate_text`.
    let cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));

    while let Some(Ok(msg)) = receiver.next().await {
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            _ => continue,
        };
        let req: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = req["id"].as_u64().unwrap_or(0);
        let command = req["command"].as_str().unwrap_or("").to_string();
        let cmd_args = req["args"].clone();

        // Cancel is handled inline (don't spawn): flip the target request's flag.
        if command == "cancel_generation" {
            if let Some(rid) = cmd_args.get("targetRequestId").and_then(|v| v.as_str()) {
                if let Some(f) = cancels.lock().unwrap().get(rid) {
                    f.store(true, Ordering::Relaxed);
                }
            }
            let _ = tx.send(json!({ "id": id, "done": true, "result": Value::Null }).to_string());
            continue;
        }

        // Register a cancel flag for long-lived streams so we can abort them: a
        // generation by its request id, or an interactive PTY by its session id
        // (flipped on disconnect below so a phone leaving doesn't orphan a shell).
        let cancel_key = match command.as_str() {
            "generate_text" => cmd_args.get("requestId").and_then(|v| v.as_str()),
            "pty_open" => cmd_args.get("id").and_then(|v| v.as_str()),
            _ => None,
        };
        let cancel = cancel_key.map(|rid| {
            let f = Arc::new(AtomicBool::new(false));
            cancels.lock().unwrap().insert(rid.to_string(), f.clone());
            (rid.to_string(), f)
        });

        let ctx2 = ctx.clone();
        let tx2 = tx.clone();
        let cancels2 = cancels.clone();
        // Each request runs concurrently; results are multiplexed by id.
        tokio::spawn(async move {
            let sink = WsSink { id, tx: tx2.clone() };
            let flag = cancel.as_ref().map(|(_, f)| f.clone());
            let frame = match dispatch_ws(&ctx2, &command, cmd_args, &sink, flag).await {
                Ok(v) => json!({ "id": id, "done": true, "result": v }),
                Err(e) => json!({ "id": id, "done": true, "error": e }),
            };
            if let Some((rid, _)) = cancel {
                cancels2.lock().unwrap().remove(&rid);
            }
            let _ = tx2.send(frame.to_string());
        });
    }

    // Connection closed: flip every remaining cancel flag so any live PTY shell
    // (or generation) tied to this device is torn down rather than orphaned.
    for (_, f) in cancels.lock().unwrap().iter() {
        f.store(true, Ordering::Relaxed);
    }
    drop(tx);
    let _ = writer.await;
}

async fn dispatch_ws(
    ctx: &ServerCtx,
    command: &str,
    args: Value,
    sink: &dyn EventSink,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Value, String> {
    let s = |key: &str| {
        args.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    match command {
        // Screen Assist's replies, streamed, on the Mac's key.
        "chat_completion_stream" => crate::chatstream::chat_stream_core(params(&inject_key(ctx, args.clone()))?, sink).await,
        "generate_text" => {
            crate::generate_text_core(params(&inject_key(ctx, args.clone()))?, sink, cancel).await?;
            Ok(Value::Null)
        }
        "pull_ollama_model" => {
            crate::pull_ollama_model_core(s("baseUrl"), s("model"), sink).await?;
            Ok(Value::Null)
        }
        "download_file" => {
            let dest = confine(ctx, &s("dest"))?;
            require_approval(ctx, "Download a file?", &format!("{}\n→ {dest}", s("url"))).await?;
            crate::download_file_core(s("url"), dest, sink).await?;
            Ok(Value::Null)
        }
        "run_command_stream" => {
            require_approval(ctx, "Run this command?", &s("command")).await?;
            let timeout = args.get("timeoutSecs").and_then(|v| v.as_u64());
            let cwd = args.get("cwd").and_then(|v| v.as_str()).map(|c| c.to_string());
            crate::run_command_stream_core(s("command"), timeout, cwd, sink).await
        }
        // Opening an interactive shell is the gated action; keystrokes afterward
        // (pty_write) flow without prompts. `cancel` is flipped on disconnect.
        "pty_open" => {
            use tauri::Manager;
            require_approval(ctx, "Open an interactive terminal?", "A live shell on this Mac").await?;
            let rows = args.get("rows").and_then(|v| v.as_u64()).unwrap_or(24) as u16;
            let cols = args.get("cols").and_then(|v| v.as_u64()).unwrap_or(80) as u16;
            crate::pty::pty_open_core(
                s("id"),
                rows,
                cols,
                &ctx.app.state::<crate::pty::PtyRegistry>(),
                sink,
                cancel,
            )
            .await
        }
        other => Err(format!("unknown streaming command: {other}")),
    }
}

// ---- static UI (the built React bundle, embedded by Tauri) ----------------

async fn serve_asset(State(ctx): State<ServerCtx>, uri: Uri) -> Response {
    let raw = uri.path().trim_start_matches('/');
    let path = if raw.is_empty() { "index.html" } else { raw };
    let resolver = ctx.app.asset_resolver();
    // Tauri keys assets with a leading slash; try a few forms then fall back to
    // index.html so client-side routes still load (SPA).
    let asset = resolver
        .get(format!("/{path}"))
        .or_else(|| resolver.get(path.to_string()))
        .or_else(|| resolver.get("/index.html".to_string()))
        .or_else(|| resolver.get("index.html".to_string()));
    if let Some(a) = asset {
        return ([(header::CONTENT_TYPE, a.mime_type)], a.bytes).into_response();
    }
    // In `tauri dev` the embedded assets are empty (the webview uses the Vite dev
    // server), so fall back to the built `dist/` on disk if present — this makes
    // remote access testable in dev after a one-time `npm run build`.
    if let Some(resp) = serve_from_dist(path) {
        return resp;
    }
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Serve a file from a nearby `dist/` directory (dev fallback). Guards against
/// path traversal by rejecting any `..` component.
fn serve_from_dist(path: &str) -> Option<Response> {
    if path.split('/').any(|seg| seg == "..") {
        return None;
    }
    let candidates = ["../dist", "dist", "../../dist"];
    for base in candidates {
        let dir = std::path::Path::new(base);
        if !dir.join("index.html").exists() {
            continue;
        }
        let file = dir.join(path);
        let bytes = std::fs::read(&file)
            .ok()
            .or_else(|| std::fs::read(dir.join("index.html")).ok())?;
        let mime = mime_for(&file);
        return Some(([(header::CONTENT_TYPE, mime)], bytes).into_response());
    }
    None
}

fn mime_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CLI prints failures to stdout and exits 0, so anything that is not an
    /// address must be refused rather than pasted into a URL and a QR code.
    #[test]
    fn tailscale_output_that_is_not_an_address_is_refused() {
        // Verbatim from a real failure, which shipped into the QR as a hostname.
        assert_eq!(
            first_ipv4("The Tailscale GUI failed to start: The operation couldn't be completed. (Tailscale.CLIError error 3.)"),
            None
        );
        assert_eq!(first_ipv4(""), None);
        assert_eq!(first_ipv4("Logged out."), None);
        assert_eq!(first_ipv4("100.94.156.10\n"), Some("100.94.156.10".to_string()));
        // IPv6 also appears in some outputs; we asked for -4.
        assert_eq!(first_ipv4("fd7a:115c:a1e0::1\n100.94.156.10\n"), Some("100.94.156.10".to_string()));
    }

    /// Only the Tailscale range counts. An ordinary LAN or public address on a
    /// tunnel must not be offered as a remote-access link.
    #[test]
    fn only_the_tailscale_cgnat_range_counts() {
        let ip = |s: &str| s.parse::<std::net::Ipv4Addr>().unwrap();
        assert!(is_cgnat(ip("100.94.156.10"))); // a real tailnet address
        assert!(is_cgnat(ip("100.64.0.0"))); // first in range
        assert!(is_cgnat(ip("100.127.255.255"))); // last in range
        assert!(!is_cgnat(ip("100.63.255.255"))); // just below
        assert!(!is_cgnat(ip("100.128.0.0"))); // just above
        assert!(!is_cgnat(ip("192.168.0.26"))); // the LAN address
        assert!(!is_cgnat(ip("10.0.0.1")));
    }

    #[test]
    fn tailnet_identity_parsing() {
        // Shapes as printed by `tailscale status --json` / `whois --json`.
        let status = json!({
            "Self": { "UserID": 1172613179202242u64 },
            "User": { "1172613179202242": { "LoginName": "me@example.com" } }
        });
        assert_eq!(owner_login_from_status(&status).as_deref(), Some("me@example.com"));

        let phone = json!({ "Node": { "Tags": null }, "UserProfile": { "LoginName": "me@example.com" } });
        assert_eq!(login_from_whois(&phone).as_deref(), Some("me@example.com"));
        // A tagged node belongs to the tailnet, not a person: never the owner.
        let server = json!({ "Node": { "Tags": ["tag:server"] }, "UserProfile": { "LoginName": "tagged-devices" } });
        assert_eq!(login_from_whois(&server), None);

        assert!(is_tailnet_ip("100.97.252.65".parse().unwrap()));
        assert!(is_tailnet_ip("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_tailnet_ip("192.168.0.21".parse().unwrap()));
        assert!(!is_tailnet_ip("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn strip_secrets_masks_keys_and_removes_token() {
        let input = json!({
            "openrouterKey": "sk-real-secret",
            "customKey": "",
            "remoteToken": "tok-123",
            "model": "anthropic/claude-fable-5",
        });
        let out = strip_secrets(input);
        // A configured key becomes the sentinel, never the real value.
        assert_eq!(out["openrouterKey"], REMOTE_KEY_SENTINEL);
        assert!(!out.to_string().contains("sk-real-secret"));
        // An unset key stays empty; the token is removed entirely.
        assert_eq!(out["customKey"], "");
        assert!(out.get("remoteToken").is_none());
        // Non-secret settings survive.
        assert_eq!(out["model"], "anthropic/claude-fable-5");
    }

    #[test]
    fn no_provider_key_reaches_the_phone() {
        let out = strip_secrets(json!({
            "googleKey": "AIza-real", "anthropicKey": "sk-ant-real", "openaiKey": "sk-proj-real",
        }));
        for k in ["googleKey", "anthropicKey", "openaiKey"] {
            assert_eq!(out[k], REMOTE_KEY_SENTINEL, "{k}");
        }
        assert!(!out.to_string().contains("real"));
    }

    #[test]
    fn mac_key_for_picks_by_base_url() {
        let s = json!({ "openrouterKey": "sk-or", "customKey": "sk-cust" });
        assert_eq!(mac_key_for(&s, "https://openrouter.ai/api/v1", "google/gemini-3.8-flash"), "sk-or");
        assert_eq!(mac_key_for(&s, "http://my-proxy.local/v1", "m"), "sk-cust");
        // With no custom key, a custom endpoint falls back to the OpenRouter key.
        let s2 = json!({ "openrouterKey": "sk-or", "customKey": "" });
        assert_eq!(mac_key_for(&s2, "http://my-proxy.local/v1", "m"), "sk-or");
    }

    #[test]
    fn a_direct_model_gets_its_own_providers_key_and_never_openrouters() {
        let s = json!({ "openrouterKey": "sk-or", "googleKey": "g-key", "anthropicKey": "" });
        assert_eq!(mac_key_for(&s, "", "google:gemini-3.8-flash"), "g-key");
        // No key for that provider: send none, rather than someone else's.
        assert_eq!(mac_key_for(&s, "", "anthropic:claude-sonnet-5"), "");
    }

    #[test]
    fn inject_key_value_fills_placeholder_and_empty_only() {
        let key = "sk-injected";
        // Empty apiKey → filled.
        let a = inject_key_value(json!({ "params": { "apiKey": "" } }), key);
        assert_eq!(a["params"]["apiKey"], "sk-injected");
        // Sentinel apiKey (what the phone holds) → filled.
        let b = inject_key_value(json!({ "params": { "apiKey": REMOTE_KEY_SENTINEL } }), key);
        assert_eq!(b["params"]["apiKey"], "sk-injected");
        // A real key the caller set → left untouched.
        let c = inject_key_value(json!({ "params": { "apiKey": "sk-caller" } }), key);
        assert_eq!(c["params"]["apiKey"], "sk-caller");
        // No key to inject → unchanged.
        let d = inject_key_value(json!({ "params": { "apiKey": "" } }), "");
        assert_eq!(d["params"]["apiKey"], "");
    }
}
