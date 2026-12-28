/// Transparent HTTP proxy intercept layer.
///
/// Binds on 127.0.0.1:6767 (the address clients point at) and forwards every
/// request unchanged to 127.0.0.1:<backend_port>, where headroom actually
/// listens. The backend port is normally 6768 but is selected at proxy spawn
/// time and stored in `crate::backend_port`; it can shift to 6769..=6790 if
/// 6768 is held by a foreign process. We re-read the port per connection so
/// the intercept (which spawns before proxy startup runs the selection) picks
/// up the chosen value as soon as it's set.
///
/// As each request passes through, any `Authorization: Bearer …` header is
/// captured into `AppState::claude_bearer_token` so the usage-stats feature
/// can call the Anthropic OAuth usage endpoint without touching the keychain.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use base64::Engine;

use crate::backend_port;
use crate::bearer::{BearerToken, BEARER_TOKEN_TTL};
use crate::models::{
    ClaudePlanUsage, CodexPlanTier, CodexRateLimitSnapshot, CodexUsageWindow, PlanWindow,
};

pub const INTERCEPT_PORT: u16 = 6767;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
// Request bodies arrive over loopback so even multi-MB payloads land in well
// under a second; 30s is a generous stall bound, not a throughput budget.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_BYTES: usize = 64 * 1024;
// Ceiling on the client-supplied Content-Length that sizes the up-front body
// allocation in the direct-forward path. Prevents a single request with e.g.
// `Content-Length: 9000000000` from OOM-ing the tray process (which carries the
// always-on proxy). 100 MiB clears Anthropic's 32 MB request limit with room to
// spare for image payloads.
const MAX_DIRECT_BODY: usize = 100 * 1024 * 1024;
// The bundled Python proxy decodes up to 1 GiB for image-heavy Codex requests
// (2x its 512 MiB wire cap). Keep in step with the sitecustomize vendor.
// Inspect in bounded chunks before handing it a request that it would reject.
const MAX_CODEX_DECODED_BODY: usize = 1024 * 1024 * 1024;
// A measured request can hold up to 100 MiB compressed in this process, and
// direct forwarding can briefly copy it. Bound total memory across sessions.
static CODEX_BODY_PROBES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Max requests forwarded to the Python backend concurrently. Each forward
/// holds a client + backend FD for the request's full lifetime (SSE streams
/// run for minutes), so an unbounded spawn pile-up under 30+ Claude Code
/// sessions can starve accept() with EMFILE even after the startup RLIMIT
/// raise. When saturated, `handle` fails fast with 503 + Retry-After, which
/// Claude Code retries transparently, unlike a dropped connect that kills the
/// user's turn. Codex shows the same 503 as a disconnect ("Reconnecting...
/// n/5"), so a saturated Codex request goes direct to its provider instead.
/// Overridable via HEADROOM_INTERCEPT_MAX_INFLIGHT.
const DEFAULT_MAX_INFLIGHT: usize = 512;

/// A backend relay with no bytes in either direction for this long is closed,
/// releasing its in-flight permit. Every client has given up by then (Codex's
/// stream idle timeout is 5 minutes, Claude Code's request timeout 10), so it
/// only ever closes a relay nobody is waiting on. Without it such relays held
/// their permits forever: on Windows the cap filled within minutes of a launch
/// and every Codex request got a 503 from then on (RUST-GY, user 4055,
/// 2026-10-09..14, no request through Headroom for four days). Upgraded
/// (WebSocket) relays are exempt: idle is normal for them.
const RELAY_IDLE_LIMIT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(600)
};
const RELAY_IDLE_CHECK: Duration = if cfg!(test) {
    Duration::from_millis(250)
} else {
    Duration::from_secs(30)
};
/// How long a relay's client half may outlive the backend's response. Every
/// forward is one request per connection (`force_connection_close`), so once
/// the backend has finished nothing the client sends can be used, yet the
/// relay waited for the client to close too: a close that never reached us
/// (RUST-GY's leak) held the permit for the whole idle limit.
const RESPONSE_DONE_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};
static IDLE_RELAYS_CLOSED: AtomicU64 = AtomicU64::new(0);
static IDLE_RELAY_CLOSED_LAST_REPORTED: AtomicU64 = AtomicU64::new(0);

static BACKEND_INFLIGHT: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

fn backend_inflight() -> &'static Arc<tokio::sync::Semaphore> {
    BACKEND_INFLIGHT.get_or_init(|| {
        let cap = std::env::var("HEADROOM_INTERCEPT_MAX_INFLIGHT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_INFLIGHT);
        Arc::new(tokio::sync::Semaphore::new(cap))
    })
}

/// Dedicated Codex subscription-usage endpoint (ChatGPT OAuth/session auth).
/// Current Codex no longer ships `x-codex-*` on the `/responses` handshake, so
/// this is the only source left for the desktop gauge's rate-limit window.
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_USAGE_POLL_MIN_INTERVAL_SECS: u64 = 60;
const CODEX_USAGE_POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// Epoch-seconds of the last usage-poll attempt; throttles the fire-and-forget
/// GET to at most one per `CODEX_USAGE_POLL_MIN_INTERVAL_SECS`.
static CODEX_USAGE_LAST_POLL: AtomicU64 = AtomicU64::new(0);

/// Epoch-seconds of the last time the Python backend delivered response bytes
/// through this intercept. Stamped by `StampReader` on every backend->client
/// read; consumed by the watchdog to distinguish a busy backend (streams still
/// flowing, event loop alive) from a wedged one before force-killing it.
/// Direct-to-Anthropic bypass paths never stamp, so bypassed traffic can't
/// mask a dead backend.
static BACKEND_LAST_TRAFFIC_EPOCH: AtomicU64 = AtomicU64::new(0);

/// The same stamp minus the app's own local paths (/readyz, /stats, ...) and
/// clients' reachability probes, for the idle update applier. The tray polls
/// /readyz through this intercept every 5s, so the backend stamp never went a
/// minute without traffic and no staged update ever applied itself.
static CLIENT_LAST_TRAFFIC_EPOCH: AtomicU64 = AtomicU64::new(0);

/// True when the backend delivered response bytes within `window`.
pub fn backend_traffic_within(window: Duration) -> bool {
    stamped_within(&BACKEND_LAST_TRAFFIC_EPOCH, window)
}

/// True when the backend delivered response bytes for a client's request
/// within `window`.
pub fn client_traffic_within(window: Duration) -> bool {
    stamped_within(&CLIENT_LAST_TRAFFIC_EPOCH, window)
}

fn stamped_within(stamp: &AtomicU64, window: Duration) -> bool {
    let last = stamp.load(Ordering::Acquire);
    last != 0 && now_epoch_secs().saturating_sub(last) <= window.as_secs()
}

fn stamp_backend_traffic(client: bool) {
    let now = now_epoch_secs();
    BACKEND_LAST_TRAFFIC_EPOCH.store(now, Ordering::Release);
    if client {
        CLIENT_LAST_TRAFFIC_EPOCH.store(now, Ordering::Release);
    }
}

/// Provider-bound requests seen by this intercept, per agent, regardless of
/// whether they were forwarded to the backend or fell back direct-to-provider.
/// Setup verification polls these in paywall-first onboarding, where the
/// Python backend (and thus `/stats`) does not exist yet.
static INTERCEPT_CLAUDE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static INTERCEPT_CODEX_REQUESTS: AtomicU64 = AtomicU64::new(0);
static INTERCEPT_OPENCODE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static INTERCEPT_GROK_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// Request bytes forwarded unoptimized while the pricing gate was on, this
/// process. Feeds the "unsaved since Headroom paused" counter in the gate
/// card: the wall is otherwise invisible from the terminal (measured
/// 2026-09-07: 191 of 368 lapsed trials kept the app running, blocked).
/// ponytail: in-memory, resets on relaunch; persist via usage_counters if
/// the counter proves to move purchases.
static GATED_BYPASS_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn gated_bypass_bytes() -> u64 {
    GATED_BYPASS_BYTES.load(Ordering::Relaxed)
}

/// Account-level gate (trial ended / sign-in required), set by
/// `AppState::apply_pricing_gate_status`. Unlike the Claude flags it is
/// honored by EVERY client: OpenCode and Grok keep Python alive (it owns
/// their third-party upstream routing) and used to sail
/// through it fully optimized after the wall. Plan-usage metering stays
/// per product; only the account wall is shared.
static ACCOUNT_GATE: AtomicBool = AtomicBool::new(false);

pub fn set_account_gate(on: bool) {
    ACCOUNT_GATE.store(on, Ordering::Release);
}

pub fn account_gate() -> bool {
    ACCOUNT_GATE.load(Ordering::Acquire)
}

fn record_gated_bypass(head: &[u8]) {
    if let Some(len) =
        extract_header_value(head, "content-length").and_then(|v| v.parse::<u64>().ok())
    {
        GATED_BYPASS_BYTES.fetch_add(len, Ordering::Relaxed);
    }
}

/// One-shot guard: has the `first_optimized_request` funnel beacon been sent
/// this process yet? Fires when a request is actually forwarded to the backend
/// (optimized), not on bypass/passthrough. See the fire site in `handle`.
static FIRST_OPTIMIZED_REQUEST_REPORTED: AtomicBool = AtomicBool::new(false);

/// Same one-shot guard for the `first_prompt_request` funnel beacon, which
/// fires only for prompt-sized completion POSTs (`is_prompt_request_head`) —
/// agent startup noise like the models fetch or Claude Code's tiny quota ping
/// fires `first_optimized_request` but not this. The two beacons split the
/// funnel tail into "launched an agent once" vs "actually prompted one".
static FIRST_PROMPT_REQUEST_REPORTED: AtomicBool = AtomicBool::new(false);

/// Connections `handle` accepted, and those that closed before their request
/// head arrived, for `note_head_read_failure`, neither counting a bare probe
/// (`is_bare_probe`). A healthy machine sees almost none. On one Windows
/// machine with ESET (2026-10-06) two thirds of 6767 connections were reset or
/// hung while the backend on 6768 answered every request, and `handle` left no
/// trace of either.
static CONNECTIONS_ACCEPTED: AtomicU64 = AtomicU64::new(0);
static HEAD_READ_FAILURES: AtomicU64 = AtomicU64::new(0);
static HEAD_READ_FAILURES_REPORTED: AtomicBool = AtomicBool::new(false);

/// `/readyz` requests relayed to the backend, and those whose answer never
/// reached the client (see `note_readyz_relay`). Same machine: the backend
/// logged the timed-out status probes and answered each in under a
/// millisecond, so the answer was lost inside this relay.
static READYZ_RELAYS: AtomicU64 = AtomicU64::new(0);
static READYZ_RELAY_FAILURES: AtomicU64 = AtomicU64::new(0);
static READYZ_RELAY_OTHER_FAILURES: AtomicU64 = AtomicU64::new(0);
static READYZ_RELAY_FAILURES_REPORTED: AtomicBool = AtomicBool::new(false);

/// `/readyz` relays torn by a connection reset within `READYZ_FILTER_RESET_WINDOW`
/// of accept, and the epoch-second they last made up a systemic share of all
/// relays (0 = never). That is a traffic filter cutting the 6767 front door:
/// AdGuard for Windows on RUST-NG (Costa, 2026-10-06; disabling it stopped
/// it), with the backend answering every probe and 6768 never failing. The
/// dashboard otherwise flaps "runtime offline, proxy unreachable" and points
/// at the runtime.
static READYZ_RELAY_FAST_RESETS: AtomicU64 = AtomicU64::new(0);
static LOCAL_CONNECTION_FILTER_LAST_SEEN: AtomicU64 = AtomicU64::new(0);
/// Under the watchdog's 1.5s probe budget (`state::is_headroom_proxy_reachable`),
/// so a client that gave up on a slow backend never counts as a filter.
const READYZ_FILTER_RESET_WINDOW: Duration = Duration::from_secs(1);
const LOCAL_CONNECTION_FILTER_HINT_TTL_SECS: u64 = 15 * 60;
/// Says only what was measured; the dashboard links docs/troubleshooting for
/// the per-product fixes. Those live on the website because they change faster
/// than releases: the first in-app fix ("exclude Headroom in AdGuard") turned
/// out not to work two days later, the network driver did.
const LOCAL_CONNECTION_FILTER_HINT: &str = "Something on this computer is cutting your coding tools' connections to Headroom, so some of their requests fail. A traffic filter, antivirus or VPN is the usual cause.";

/// Local log lines per failure kind and process before going quiet; Sentry
/// carries the totals.
const INTERCEPT_FAILURE_LOG_LINES: u64 = 200;

/// The status probe's own budget (`state::headroom_proxy_readyz`): a `/readyz`
/// relay still running past it has already failed from the app's side.
const READYZ_RELAY_STALL: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};
/// Every `/readyz` caller is a status probe with a budget of seconds, so a relay
/// open this long has no reader. Without the bound one whose backend close never
/// arrived held its permit to the idle limit: 17 of RUST-QA's 22 idle closes
/// (2026-10-14..18, all Windows) were these.
const READYZ_RELAY_LIMIT: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(30)
};

/// Backend reachability, logged on transition only (0=unknown, 1=reachable,
/// 2=unreachable). Without this the log records every direct-fallback request
/// but nothing when the backend finally comes up, so "did the runtime finish
/// installing, and when" is only answerable as the *absence* of the unreachable
/// line — miserable to read. Transition logging gives a positive "reachable"
/// line (with how long it was down) and collapses the per-request spam.
static BACKEND_REACHABILITY_STATE: AtomicU8 = AtomicU8::new(0);
static BACKEND_DOWN_SINCE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
static CODEX_INFLIGHT_503_LAST_REPORTED: AtomicU64 = AtomicU64::new(0);
static CODEX_STREAM_NO_TERMINAL_LAST_REPORTED: AtomicU64 = AtomicU64::new(0);
const CODEX_RECONNECT_REPORT_MIN_INTERVAL_SECS: u64 = 60;
/// Consecutive failed Codex prompts; any success resets it. See
/// `note_codex_prompt_outcome`.
static CODEX_PROMPT_FAILURE_STREAK: AtomicU64 = AtomicU64::new(0);
/// Codex retries a 5xx or dropped stream about five times before it gives up on
/// a turn, so ten in a row is at least one turn the user saw fail.
const CODEX_FAILURE_STREAK_REPORT_AT: u64 = 10;
/// Last-reported epoch-seconds per (client, status) for `report_upstream_error`:
/// one Sentry event per error class per interval. A client looping on a 4xx
/// (RUST-BT: one host, 472 events of the same 400 in 19h, 4/min in bursts)
/// otherwise turns the capture into a quota drain; the signal is the fleet-wide
/// host spread, not the per-host retry rate, and every occurrence still lands
/// in the local log. A Vec, not a map: at most a handful of (client, status)
/// pairs ever exist, and `Mutex::new(Vec::new())` is const.
static UPSTREAM_ERROR_LAST_REPORTED: Mutex<Vec<((&'static str, u16), u64)>> =
    Mutex::new(Vec::new());
const UPSTREAM_ERROR_REPORT_MIN_INTERVAL_SECS: u64 = 300;
static HEADROOM_BODY_LIMIT_LAST_REPORTED: AtomicU64 = AtomicU64::new(0);

/// Epoch-second of the last backend 502 whose body said the provider's TLS
/// certificate could not be verified (a corporate proxy / antivirus re-signing
/// HTTPS), or of a bypass forward that failed its own handshake that way.
/// Read by `runtime_status` to show the user what to do: the failure is
/// otherwise invisible to them (Claude Code shows a generic 502) and to us
/// (5xx is not captured). 0 = never seen.
static UPSTREAM_TLS_INTERCEPTION_LAST_SEEN: AtomicU64 = AtomicU64::new(0);
const UPSTREAM_TLS_INTERCEPTION_HINT_TTL_SECS: u64 = 15 * 60;
const UPSTREAM_TLS_INTERCEPTION_HINT: &str = "Your network is intercepting secure connections, so Headroom cannot verify the AI provider's certificate and requests are failing. Point HEADROOM_CA_BUNDLE at your organization's root certificate and restart Headroom, or pause Headroom to send traffic direct. Contact support@extraheadroom.com if you need help.";

/// True when an upstream error body is the backend's own connection failure on
/// certificate verification (Python ssl's `CERTIFICATE_VERIFY_FAILED`, or the
/// self-signed-chain reason it carries). Same signals `classify_bootstrap_failure`
/// keys on for the install path. Substring match: the body is SSE for Claude
/// (`event: error\ndata: {...}`) and JSON for Codex. Since wheel 0.40.0 (#3851)
/// the body no longer carries the exception text, only `tls_diagnostics`'
/// sentence for a certificate it could not verify; its bare `upstream_tls_error`
/// code also covers handshake failures that are not inspection.
fn is_tls_interception_error(body: &[u8]) -> bool {
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|w| w == needle)
    }
    contains(body, b"could not verify the TLS certificate")
        || contains(body, b"CERTIFICATE_VERIFY_FAILED")
        || contains(body, b"self-signed certificate in certificate chain")
        || contains(body, b"self signed certificate in certificate chain")
}

/// The same diagnosis for the bypass forwarder's own reqwest send: rustls
/// found no trusted root for the provider's chain, which with the OS store
/// loaded means an inspection root the machine does not trust either. The
/// rustls error sits a few sources down (reqwest > hyper > io::Error).
fn is_untrusted_certificate_error(err: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(err), |e| e.source()).any(|e| {
        e.to_string()
            .contains("invalid peer certificate: UnknownIssuer")
    })
}

/// User-facing hint while certificate-verification failures are recent (within
/// the TTL), `None` otherwise so a fixed network clears the banner on its own.
pub fn upstream_tls_interception_hint() -> Option<&'static str> {
    seen_within(
        &UPSTREAM_TLS_INTERCEPTION_LAST_SEEN,
        UPSTREAM_TLS_INTERCEPTION_HINT_TTL_SECS,
    )
    .then_some(UPSTREAM_TLS_INTERCEPTION_HINT)
}

/// User-facing hint while a traffic filter is resetting the intercept's
/// connections (see `READYZ_RELAY_FAST_RESETS`), `None` once it stops.
pub fn local_connection_filter_hint() -> Option<&'static str> {
    seen_within(
        &LOCAL_CONNECTION_FILTER_LAST_SEEN,
        LOCAL_CONNECTION_FILTER_HINT_TTL_SECS,
    )
    .then_some(LOCAL_CONNECTION_FILTER_HINT)
}

fn seen_within(last_seen: &AtomicU64, ttl_secs: u64) -> bool {
    let seen = last_seen.load(Ordering::Relaxed);
    seen != 0 && now_epoch_secs().saturating_sub(seen) < ttl_secs
}

fn should_report_throttled(slot: &AtomicU64) -> bool {
    let now = now_epoch_secs();
    let mut last = slot.load(Ordering::Relaxed);
    loop {
        if last != 0 && now.saturating_sub(last) < CODEX_RECONNECT_REPORT_MIN_INTERVAL_SECS {
            return false;
        }
        match slot.compare_exchange_weak(last, now, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => last = current,
        }
    }
}

/// True when (`client`, `status`) has not been reported within
/// `UPSTREAM_ERROR_REPORT_MIN_INTERVAL_SECS`; claims the slot when it returns true.
fn should_report_upstream_error(client: &'static str, status: u16) -> bool {
    let now = now_epoch_secs();
    let mut slots = UPSTREAM_ERROR_LAST_REPORTED.lock();
    match slots.iter_mut().find(|(key, _)| *key == (client, status)) {
        Some((_, last)) => {
            if now.saturating_sub(*last) < UPSTREAM_ERROR_REPORT_MIN_INTERVAL_SECS {
                return false;
            }
            *last = now;
        }
        None => slots.push(((client, status), now)),
    }
    true
}

/// `ErrorKind` plus the raw OS code, which on Windows tells a reset (10054)
/// from an abort (10053) where the kind alone does not.
fn describe_io_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{:?} (os error {code})", e.kind()),
        None => format!("{:?}", e.kind()),
    }
}

/// Log why an accepted connection closed before sending its request head
/// (`err` None = `HEADER_READ_TIMEOUT`): the client's request was lost on the
/// way in, which no other signal sees. A bare probe is not a lost request and
/// counts as neither a failure nor a connection.
fn note_head_read_failure(err: Option<&std::io::Error>, bytes: usize, waited: Duration) {
    if is_bare_probe(err, bytes) {
        CONNECTIONS_ACCEPTED.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let failures = HEAD_READ_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    let accepted = CONNECTIONS_ACCEPTED.load(Ordering::Relaxed);
    let detail = err.map_or_else(|| "timed out".to_string(), describe_io_error);
    // info, not warn: the log bridge ships warn to Sentry per line.
    if failures <= INTERCEPT_FAILURE_LOG_LINES {
        log::info!(
            "[proxy_intercept] connection closed before its request head: {detail} after {}ms, {bytes} bytes read ({failures} of {accepted} connections)",
            waited.as_millis()
        );
    }
    report_intercept_failures_once(
        "request head read",
        &HEAD_READ_FAILURES_REPORTED,
        failures,
        accepted,
        format!(
            "{detail} after {}ms, {bytes} bytes read",
            waited.as_millis()
        ),
    );
}

/// Record a `/readyz` relayed to the backend. `failure` is why its answer never
/// reached the client (None = delivered); `head_read` is how long the request
/// head took to arrive after accept, which tells a relay that stalled from one
/// whose request was already slow to come in. `socket_reset` means the socket
/// failed with a connection reset.
fn note_readyz_relay(
    failure: Option<String>,
    socket_reset: bool,
    head_read: Duration,
    total: Duration,
) {
    let relays = READYZ_RELAYS.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(failure) = failure else {
        return;
    };
    let failures = READYZ_RELAY_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    let fast_reset = socket_reset && total < READYZ_FILTER_RESET_WINDOW;
    if fast_reset {
        let resets = READYZ_RELAY_FAST_RESETS.fetch_add(1, Ordering::Relaxed) + 1;
        if intercept_failures_are_systemic(resets, relays) {
            LOCAL_CONNECTION_FILTER_LAST_SEEN.store(now_epoch_secs(), Ordering::Relaxed);
        }
    }
    if failures <= INTERCEPT_FAILURE_LOG_LINES {
        log::info!(
            "[proxy_intercept] /readyz answer not delivered: {failure} after {}ms, request head read after {}ms ({failures} of {relays} relays)",
            total.as_millis(),
            head_read.as_millis()
        );
    }
    // Fast resets have their own dashboard hint (RUST-NG). A history of those
    // resets must not hide a separate, systemic relay failure.
    if fast_reset {
        return;
    }
    let other_failures = READYZ_RELAY_OTHER_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    report_intercept_failures_once(
        "readyz relay",
        &READYZ_RELAY_FAILURES_REPORTED,
        other_failures,
        relays,
        format!(
            "{failure} after {}ms, head read after {}ms",
            total.as_millis(),
            head_read.as_millis()
        ),
    );
}

/// One Sentry event per kind and process once `failures` are systemic: then
/// the intercept is losing its clients' traffic, the status banner flaps, and
/// the dashboard has no way to say why.
fn report_intercept_failures_once(
    kind: &'static str,
    reported: &AtomicBool,
    failures: u64,
    total: u64,
    last: String,
) {
    if !intercept_failures_are_systemic(failures, total) || reported.swap(true, Ordering::AcqRel) {
        return;
    }
    sentry::with_scope(
        |scope| {
            scope.set_tag("intercept_failure", kind);
            scope.set_extra("failures", (failures as i64).into());
            scope.set_extra("total", (total as i64).into());
            scope.set_extra("last", last.into());
            scope.set_fingerprint(Some(&["intercept-local-failures", kind]));
        },
        || {
            sentry::capture_message(
                &format!("intercept: {kind} failing on a large share of connections"),
                sentry::Level::Warning,
            );
        },
    );
}

/// A clean close before the first byte: our own liveness probes connect and
/// hang up, the shell blocks' `__headroom_up` in every new shell and every
/// `claude`/`codex` call, the guard hooks and the crash guard. An HTTP client
/// writes its head as soon as it connects, so a lost request shows up as a
/// reset, a timeout or a partial head instead. RUST-NJ on 0.9.36-rc.6: a test
/// guest restoring ~28 Terminal windows at login sent 55 probes in 10s.
fn is_bare_probe(err: Option<&std::io::Error>, bytes: usize) -> bool {
    bytes == 0 && err.is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof)
}

/// Enough failures to rule out a stray burst (a client killed mid-connect),
/// and at least a quarter of the total: the status poll alone makes a
/// healthy request every few seconds.
fn intercept_failures_are_systemic(failures: u64, total: u64) -> bool {
    failures >= 30 && failures.saturating_mul(4) >= total
}

/// Record the backend's reachability and log only when it changes. Called on
/// every request from both the connect-failed and connect-succeeded paths.
fn note_backend_reachability(reachable: bool, backend_addr: SocketAddr) {
    let new_state = if reachable { 1u8 } else { 2u8 };
    let previous_state = BACKEND_REACHABILITY_STATE.swap(new_state, Ordering::Relaxed);
    if previous_state == new_state {
        return;
    }
    if !reachable && previous_state == 0 {
        // First observation of this process: the app just launched and the
        // backend is still booting (Python + litellm import, tiktoken prefetch
        // — tens of seconds on a cold machine). An agent that was already
        // running sends into that window and gets direct-fallback, which is
        // expected, not an outage. Arming the down-timer here reported every
        // launch as `backend_unreachable` (RUST-5J: ~11 hosts, 20-210s
        // "downtime", 1-2 events per host). A backend that never comes up is
        // the actionable case and has its own signal — the watchdog's
        // `proxy_unreachable_post_boot` auto-pause (RUST-5D).
        log::info!("backend {backend_addr} not up yet at launch; using per-request fallback");
        return;
    }
    if reachable {
        match BACKEND_DOWN_SINCE.lock().take() {
            Some(since) => {
                let downtime = since.elapsed();
                log::info!(
                    "backend {backend_addr} reachable (after {:.0}s unreachable)",
                    downtime.as_secs_f64()
                );
            }
            None => log::info!("backend {backend_addr} reachable"),
        }
    } else {
        *BACKEND_DOWN_SINCE.lock() = Some(std::time::Instant::now());
        log::info!("backend {backend_addr} unreachable; using per-request fallback");
    }
}

/// Same key shape as `/stats` `agent_usage.agents[]` (`claude-code`, `codex`)
/// so the frontend verification anchor/delta logic works against either source.
pub fn intercept_request_counts() -> std::collections::HashMap<String, u64> {
    std::collections::HashMap::from([
        (
            "claude-code".to_string(),
            INTERCEPT_CLAUDE_REQUESTS.load(Ordering::Acquire),
        ),
        (
            "codex".to_string(),
            INTERCEPT_CODEX_REQUESTS.load(Ordering::Acquire),
        ),
        (
            "opencode".to_string(),
            INTERCEPT_OPENCODE_REQUESTS.load(Ordering::Acquire),
        ),
        (
            "grok-build".to_string(),
            INTERCEPT_GROK_REQUESTS.load(Ordering::Acquire),
        ),
    ])
}

/// Whether this process has forwarded a prompt-sized completion request yet
/// (the `first_prompt_request` funnel signal). Feeds the post-install
/// checklist's "first prompt sent" row; process-local is fine there because
/// the checklist only renders during the install session itself.
pub fn first_prompt_request_seen() -> bool {
    FIRST_PROMPT_REQUEST_REPORTED.load(Ordering::Acquire)
}

/// AsyncRead wrapper that stamps `BACKEND_LAST_TRAFFIC_EPOCH` whenever the
/// inner reader yields bytes (and `CLIENT_LAST_TRAFFIC_EPOCH` when the bool
/// says the request was a client's). Wrapped around the backend->client half of
/// the splices below.
struct StampReader<R>(R, bool);

/// A relay socket that stamps `last` (epoch milliseconds) whenever bytes are
/// read from it, so `handle` can tell an idle relay from a live one (see
/// `RELAY_IDLE_LIMIT`). Epoch, not `Instant`: a relay that slept through a
/// system sleep is dead (its upstream connection is) and should look idle.
/// Milliseconds, not seconds: whole seconds made the limit fire up to a second
/// early, which under `cfg(test)`'s 2s limit could cut a relay idle for 1s.
struct Touched<S> {
    inner: S,
    last: Arc<AtomicU64>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Touched<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.last.store(now_epoch_millis(), Ordering::Relaxed);
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Touched<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Observe client frame headers independently of TCP read boundaries. The
/// relay still forwards every byte. Only the fixed header and extended length
/// are buffered here. Masking keys and payloads are skipped by length.
#[derive(Default)]
struct ClientWsFrameHeaders {
    header: [u8; 10],
    header_len: usize,
    remaining: u64,
}

impl ClientWsFrameHeaders {
    fn observe(&mut self, mut bytes: &[u8]) -> bool {
        let mut started_message = false;
        while !bytes.is_empty() {
            if self.remaining > 0 {
                let skipped = self.remaining.min(bytes.len() as u64) as usize;
                self.remaining -= skipped as u64;
                bytes = &bytes[skipped..];
                continue;
            }

            let header_size = if self.header_len < 2 {
                2
            } else {
                match self.header[1] & 0x7f {
                    126 => 4,
                    127 => 10,
                    _ => 2,
                }
            };
            let copied = (header_size - self.header_len).min(bytes.len());
            self.header[self.header_len..self.header_len + copied]
                .copy_from_slice(&bytes[..copied]);
            self.header_len += copied;
            bytes = &bytes[copied..];
            if self.header_len < 2 {
                break;
            }

            let payload_len = match self.header[1] & 0x7f {
                126 if self.header_len == 4 => {
                    u16::from_be_bytes([self.header[2], self.header[3]]).into()
                }
                127 if self.header_len == 10 => {
                    u64::from_be_bytes(self.header[2..].try_into().unwrap())
                }
                126 | 127 => continue,
                len => u64::from(len),
            };
            let masked = self.header[1] & 0x80 != 0;
            self.remaining = payload_len.saturating_add(if masked { 4 } else { 0 });
            self.header_len = 0;
            started_message |= masked && matches!(self.header[0] & 0x0f, 1 | 2);
        }
        started_message
    }
}

/// The client half of a Codex relay. On a WebSocket its turns are frames on
/// one GET, which `is_counted_request` and the per-request stamps never see.
/// The first data message counts the socket as one Codex request for the Home
/// badge and unrouted detector. Later messages still stamp client traffic.
/// A bare handshake or protocol control frames do neither.
struct CodexWsFrames<R> {
    inner: R,
    switched: Arc<AtomicBool>,
    frames: ClientWsFrameHeaders,
    counted: bool,
}

impl<R: AsyncRead + Unpin> AsyncRead for CodexWsFrames<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(())))
            && self.switched.load(Ordering::Acquire)
            && self.frames.observe(&buf.filled()[before..])
        {
            CLIENT_LAST_TRAFFIC_EPOCH.store(now_epoch_secs(), Ordering::Release);
            if !self.counted {
                self.counted = true;
                crate::usage_counters::record_request("codex");
                if !FIRST_PROMPT_REQUEST_REPORTED.swap(true, Ordering::AcqRel) {
                    crate::pricing::report_funnel_step_device_only("first_prompt_request");
                }
            }
        }
        poll
    }
}

/// Whether the wall clock moved a minute past a relay idle check since the
/// previous one: a system sleep, which kills every connection. Wall clock,
/// because Windows' `Instant` counts the sleep, so a relay's open time could
/// not show it (RUST-QA's Windows relays "open" 717s..9297s).
fn idle_check_slept(prev_ms: u64, now_ms: u64) -> bool {
    u128::from(now_ms.saturating_sub(prev_ms))
        > (RELAY_IDLE_CHECK + Duration::from_secs(60)).as_millis()
}

/// Logs a relay `handle` closed for idling and, at most once a minute, tells
/// Sentry which client and path it was, the one thing the in-flight cap
/// report cannot say (RUST-GY).
fn note_idle_relay_closed(
    client: &'static str,
    path: &str,
    open: Duration,
    backend_answered: bool,
    slept: bool,
) {
    let closed = IDLE_RELAYS_CLOSED.fetch_add(1, Ordering::Relaxed) + 1;
    let path = path.split('?').next().unwrap_or_default();
    log::info!(
        "[proxy_intercept] closed a relay idle for {}s: {client} {path} (open {}s, {closed} closed this run)",
        RELAY_IDLE_LIMIT.as_secs(),
        open.as_secs()
    );
    // A relay that lived through a system sleep is dead (its upstream
    // connection is). Closing it is right; reporting it would bury the leaks
    // this report exists to find.
    if slept || !should_report_throttled(&IDLE_RELAY_CLOSED_LAST_REPORTED) {
        return;
    }
    sentry::with_scope(
        |scope| {
            scope.set_tag("relay_client", client);
            scope.set_tag("relay_path", path);
            scope.set_extra("open_secs", (open.as_secs() as i64).into());
            scope.set_extra("closed_this_run", (closed as i64).into());
            // false: the backend never answered; true: its answer or close
            // was lost on the way (RUST-QA's Windows host also resets
            // loopback relays, RUST-NG).
            scope.set_extra("backend_answered", backend_answered.into());
            scope.set_extra(
                "permits_available",
                (backend_inflight().available_permits() as i64).into(),
            );
            scope.set_fingerprint(Some(&["intercept-idle-relay-closed"]));
        },
        || {
            sentry::capture_message(
                "intercept closed an idle backend relay",
                sentry::Level::Warning,
            );
        },
    );
}

impl<R: AsyncRead + Unpin> AsyncRead for StampReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.0).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
            stamp_backend_traffic(self.1);
        }
        poll
    }
}

/// AsyncRead wrapper that watches the first bytes of a spliced response for
/// the status line and records an upstream 429 for the request's client
/// bucket. Buffers at most one status line's worth of bytes, never content.
/// Sniffs the backend->client response on the zero-copy splice every non-Codex
/// client uses: counts 429s for the usage gauge and, when the status is a
/// reportable upstream error (see [`is_reportable_upstream_error`]), buffers a
/// bounded slice of the response so [`report_upstream_error`] can fire when the
/// stream ends (`Drop`). This is the Claude-side sibling of
/// `splice_with_codex_capture`'s error peek: without it, a Claude client
/// looping on a 4xx was invisible in Sentry (the 2026-09-03 Codex 401 loop had
/// no Claude equivalent only by luck).
struct ResponseSniffer<R> {
    inner: R,
    buf: Vec<u8>,
    status: Option<u16>,
    done: bool,
    client_key: &'static str,
    /// Request path for error attribution; `None` disables error capture
    /// (local proxy paths like /stats, or an unparseable request head).
    capture_path: Option<String>,
    request_bytes: Option<usize>,
    /// Count a failed status in `failed_requests` (see `is_counted_request`).
    count_failures: bool,
    /// Claude Code conversation this response belongs to. On a 2xx the head
    /// is read to its end and `x-headroom-tokens-saved` is booked against it
    /// for the statusline (claude_statusline.rs).
    savings_session: Option<String>,
    /// A Claude Code conversation's response whose plan-usage headers are
    /// still to be read. Every status carries them, a 429 at the cap included.
    usage_pending: bool,
    /// The status called for error capture: keep the bounded slice.
    capturing: bool,
}

/// A real status line ("HTTP/1.1 429 Too Many Requests\r\n") fits well within
/// this; hitting the cap without a CRLF means a non-HTTP stream — stop looking.
const STATUS_LINE_SNIFF_CAP: usize = 64;

impl<R> ResponseSniffer<R> {
    fn new(inner: R, client_key: &'static str, capture_path: Option<String>) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            status: None,
            done: false,
            client_key,
            count_failures: capture_path.is_some(),
            capture_path,
            request_bytes: None,
            savings_session: None,
            usage_pending: false,
            capturing: false,
        }
    }

    fn with_savings_session(mut self, session: Option<String>) -> Self {
        self.usage_pending = session.is_some();
        self.savings_session = session;
        self
    }

    fn observe(&mut self, bytes: &[u8]) {
        if self.done || bytes.is_empty() {
            return;
        }
        let take = MAX_ERROR_BODY
            .saturating_sub(self.buf.len())
            .min(bytes.len());
        self.buf.extend_from_slice(&bytes[..take]);
        if self.status.is_none() {
            if !self.buf.windows(2).any(|w| w == b"\r\n") {
                if self.buf.len() >= STATUS_LINE_SNIFF_CAP {
                    // Non-HTTP stream — stop looking.
                    self.done = true;
                    self.buf = Vec::new();
                }
                return;
            }
            self.status = parse_response_status(&self.buf);
            self.capturing = self.capture_path.is_some()
                && self
                    .status
                    .is_some_and(|s| is_reportable_upstream_error(&s));
            if self.status == Some(429) {
                crate::usage_counters::record_429(self.client_key);
            } else if let Some(status) = self.status.filter(|s| {
                // A captured failure is counted on drop, with its body's label.
                self.count_failures && !self.capturing && is_failed_request_status(*s)
            }) {
                crate::usage_counters::record_failure(self.client_key, &status.to_string());
            }
            if !self.status.is_some_and(|s| (200..300).contains(&s)) {
                self.savings_session = None;
            }
            if !self.capturing && self.savings_session.is_none() && !self.usage_pending {
                self.done = true;
                self.buf = Vec::new();
                return;
            }
        }
        if self.usage_pending && find_header_end(&self.buf).is_some() {
            self.usage_pending = false;
            if let Some(usage) = parse_claude_plan_usage(&self.buf) {
                crate::claude_statusline::record_plan_usage(usage);
            }
            let header = |name: &str| extract_header_value(&self.buf, name);
            let usage_limit = self.status == Some(429)
                && header("anthropic-ratelimit-unified-status").as_deref() == Some("rejected");
            if usage_limit {
                crate::usage_counters::record_429(
                    crate::usage_counters::CLAUDE_USAGE_LIMIT_429_KEY,
                );
            }
            crate::tip_signals::note_claude_response(
                header("anthropic-ratelimit-unified-overage-in-use").as_deref() == Some("true"),
                usage_limit.then(|| {
                    header("anthropic-ratelimit-unified-reset").and_then(|v| v.trim().parse().ok())
                }),
            );
        }
        // 2xx for a Claude Code conversation: read on to the end of the head,
        // book its saving, stop. The cap bounds a head that never ends.
        if let Some(session) = self.savings_session.as_deref() {
            if find_header_end(&self.buf).is_some() {
                if let Some(saved) = extract_header_value(&self.buf, "x-headroom-tokens-saved")
                    .and_then(|v| v.trim().parse::<i64>().ok())
                {
                    crate::claude_statusline::record(session, saved);
                }
                self.done = true;
                self.buf = Vec::new();
            } else if self.buf.len() >= MAX_ERROR_BODY {
                self.done = true;
                self.buf = Vec::new();
            }
            return;
        }
        // Only here for the plan usage: stop once read, or at the cap if the
        // head never ends.
        if !self.capturing {
            if !self.usage_pending || self.buf.len() >= MAX_ERROR_BODY {
                self.done = true;
                self.buf = Vec::new();
            }
            return;
        }
        // Capturing: keep the bounded slice; stop observing once full. Error
        // responses are small JSON, so the cap is about hostile inputs, not a
        // truncation we expect to hit.
        if self.buf.len() >= MAX_ERROR_BODY {
            self.done = true;
        }
    }
}

impl<R> Drop for ResponseSniffer<R> {
    fn drop(&mut self) {
        let Some(status) = self.status else {
            return;
        };
        if self.capturing && self.count_failures && is_failed_request_status(status) {
            let body = find_header_end(&self.buf)
                .map_or(&[][..], |end| &self.buf[(end + 4).min(self.buf.len())..]);
            crate::usage_counters::record_failure(
                self.client_key,
                &with_unreachable_cause(failure_kind(status, body)),
            );
        }
        let Some(path) = self.capture_path.as_deref() else {
            return;
        };
        if !is_reportable_upstream_error(&status) || self.buf.is_empty() {
            return;
        }
        report_upstream_error(
            self.client_key,
            status,
            path,
            self.request_bytes,
            &self.buf,
            &[],
        );
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ResponseSniffer<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(())))
            && buf.filled().len() > before
            && !self.done
        {
            let bytes = buf.filled()[before..].to_vec();
            self.observe(&bytes);
        }
        poll
    }
}

/// Backend response reader that stamps liveness and notices whether a Codex
/// SSE stream delivered any terminal Responses API event. The small rolling
/// tail catches event names split across TCP reads without buffering content.
struct CodexTerminalReader<R> {
    inner: R,
    tail: Vec<u8>,
    saw_terminal: bool,
    failed: bool,
    /// The failure frame from its `event:` line on, kept only once `failed`
    /// is set, until its `data:` line ends (see `failure_body`).
    failure_frame: Vec<u8>,
}

/// Bound on the failure frame kept: a `response.failed` echoes the whole
/// response object (instructions, tools), tens of KB on a Codex turn.
const FAILURE_FRAME_CAP: usize = 1 << 20;

impl<R> CodexTerminalReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            tail: Vec::new(),
            saw_terminal: false,
            failed: false,
            failure_frame: Vec::new(),
        }
    }

    fn keep_failure_frame(&mut self, bytes: &[u8]) {
        let room = FAILURE_FRAME_CAP.saturating_sub(self.failure_frame.len());
        self.failure_frame
            .extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    /// Whether the kept frame reached the blank line ending its event. The raw
    /// bytes still carry chunk framing (see `unchunk`), which never holds
    /// `\n\n`, so this can overshoot (bounded by the cap) but never stop
    /// before the data line ends.
    fn failure_frame_complete(&self) -> bool {
        let frame = &self.failure_frame;
        frame
            .windows(5)
            .position(|w| w == b"data:")
            .is_some_and(|at| frame[at..].windows(2).any(|w| w == b"\n\n"))
    }

    fn observe(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.saw_terminal {
            if self.failed
                && self.failure_frame.len() < FAILURE_FRAME_CAP
                && !self.failure_frame_complete()
            {
                self.keep_failure_frame(bytes);
            }
            return;
        }
        const TERMINAL_EVENTS: &[&[u8]] = &[
            b"response.completed",
            b"response.failed",
            b"response.incomplete",
            // The backend synthesizes `event: error` and closes when the
            // upstream connection drops mid-stream (streaming.py connection-
            // error path) after the 200 status line already went out. That is
            // a terminal signal the client acts on, not a silent truncation —
            // without it this reader false-fired RUST-5N on error-terminated
            // streams.
            b"event: error",
        ];
        const TAIL_BYTES: usize = 32;

        // The subset of terminals that end the turn in an error Codex shows
        // the user (a bare "System error" in the ChatGPT app).
        const FAILURE_EVENTS: &[&[u8]] = &[b"response.failed", b"event: error"];

        let mut combined = Vec::with_capacity(self.tail.len() + bytes.len());
        combined.extend_from_slice(&self.tail);
        combined.extend_from_slice(bytes);
        let hit = |needles: &[&[u8]]| {
            needles.iter().any(|needle| {
                combined
                    .windows(needle.len())
                    .any(|window| window == *needle)
            })
        };
        self.saw_terminal = hit(TERMINAL_EVENTS);
        self.failed = self.saw_terminal && hit(FAILURE_EVENTS);
        if self.failed {
            // From the start of the line naming the failure: its `event:` line.
            let at = FAILURE_EVENTS
                .iter()
                .filter_map(|needle| {
                    combined
                        .windows(needle.len())
                        .position(|window| window == *needle)
                })
                .min()
                .unwrap_or(0);
            let line = combined[..at]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            self.keep_failure_frame(&combined[line..]);
        }
        let keep_from = combined.len().saturating_sub(TAIL_BYTES);
        self.tail.clear();
        self.tail.extend_from_slice(&combined[keep_from..]);
    }

    fn saw_terminal(&self) -> bool {
        self.saw_terminal
    }

    fn failed(&self) -> bool {
        self.failed
    }

    /// The failure frame's error as JSON `codex_error_summary` reads, so a
    /// stream_error run says who failed the turn (RUST-NY: 38 hosts on every
    /// release at once, no code): `{"error": response.error}` for a
    /// `response.failed`, else the frame's data as sent (OpenAI's in-band
    /// `error` event, or the backend's `{"type":"error","error":{...}}`).
    fn failure_body(&self) -> Vec<u8> {
        let frame = unchunk(&self.failure_frame);
        let Some(data) = sse_data_line(&frame) else {
            return self.failure_frame.clone();
        };
        match serde_json::from_slice::<serde_json::Value>(data) {
            Ok(json) if json["type"] == "response.failed" => {
                serde_json::json!({ "error": json["response"]["error"] })
                    .to_string()
                    .into_bytes()
            }
            _ => data.to_vec(),
        }
    }
}

/// The first SSE `data:` line in `frame`, once its newline arrived.
fn sse_data_line(frame: &[u8]) -> Option<&[u8]> {
    let at = frame.windows(5).position(|w| w == b"data:")? + 5;
    let len = frame[at..].iter().position(|&b| b == b'\n')?;
    Some(frame[at..at + len].trim_ascii())
}

/// `bytes` without HTTP/1.1 chunk framing. The backend streams SSE chunked,
/// one chunk per upstream read, so a `response.failed` data line tens of KB
/// long arrives with `\r\n<size>\r\n` inside it and reading to the first
/// newline cut its JSON there. SSE fields always carry a `:`, so a line of
/// hex digits between CRLFs can only be a chunk size.
fn unchunk(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\r\n") {
            let digits = bytes[i + 2..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            if digits > 0 && bytes[i + 2 + digits..].starts_with(b"\r\n") {
                i += digits + 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

impl<R: AsyncRead + Unpin> AsyncRead for CodexTerminalReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
            stamp_backend_traffic(true);
            let bytes = &buf.filled()[before..];
            self.observe(bytes);
        }
        poll
    }
}

/// Shared state written by the intercept layer.
pub type SharedToken = Arc<Mutex<Option<BearerToken>>>;

/// Latest Codex rate-limit snapshot captured from `x-codex-*` response headers.
/// Shared with `AppState::codex_rate_limits`; read by `pricing::fetch_codex_usage`.
pub type CodexRateLimitSlot = Arc<Mutex<Option<CodexRateLimitSnapshot>>>;

/// When set to `true`, the intercept forwards traffic directly to
/// api.anthropic.com instead of the local Python proxy. Used to keep already-
/// running Claude Code sessions alive after the pricing gate has stopped the
/// Python proxy because the user crossed the free disable threshold.
pub type BypassFlag = Arc<AtomicBool>;

/// Shared with `AppState::codex_plan_tier`; populated from the Codex OAuth bearer
/// JWT and read by `pricing::fetch_codex_usage` to pick the recommended tier.
pub type CodexPlanSlot = Arc<Mutex<Option<crate::models::CodexPlanTier>>>;

/// Why the intercept is not listening on [`INTERCEPT_PORT`], or `None` while it
/// is serving normally. Shared with `AppState::intercept_bind_error` so the UI
/// can name the real cause: clients are hard-configured to 127.0.0.1:6767, so a
/// failed bind refuses every request regardless of the Python backend's state,
/// and the banner would otherwise blame the runtime.
pub type BindErrorSlot = Arc<Mutex<Option<String>>>;

/// Channel sender used to notify a background worker that the intercept just
/// captured a bearer token whose value differs from whatever was previously
/// in the slot. Empty payload — the worker reads the bearer from `AppState`
/// directly. Cloned per-connection in `run`.
pub type FreshBearerNotifier = mpsc::Sender<()>;

pub const ANTHROPIC_DIRECT_BASE: &str = "https://api.anthropic.com";
/// Every credential Anthropic issues starts with this (API keys
/// `sk-ant-api03-`, Claude OAuth `sk-ant-oat01-`); a third-party provider's
/// key (GLM, Kimi, DeepSeek) never does.
const ANTHROPIC_CREDENTIAL_PREFIX: &str = "sk-ant-";
pub const OPENAI_DIRECT_BASE: &str = "https://api.openai.com";
/// Where a ChatGPT-subscription Codex request really goes. Its OAuth token is
/// scoped to this backend and rejected by api.openai.com with a misleading
/// "missing api.responses.write" 401, which is why those requests used to be
/// answered 503 whenever the Python backend was down instead of forwarded.
/// Same formula as the backend's `providers/codex/endpoints.py`.
pub const CHATGPT_CODEX_DIRECT_BASE: &str = "https://chatgpt.com/backend-api/codex";

/// Test seam. Shipped builds have no override and always use the const above;
/// it exists so the direct-forward path can be exercised against a local mock
/// instead of the real chatgpt.com, which a test must never call.
#[cfg(test)]
static CHATGPT_CODEX_BASE_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

fn chatgpt_codex_direct_base() -> String {
    #[cfg(test)]
    if let Some(base) = CHATGPT_CODEX_BASE_OVERRIDE.lock().clone() {
        return base;
    }
    CHATGPT_CODEX_DIRECT_BASE.to_string()
}

/// Path on `CHATGPT_CODEX_DIRECT_BASE` for a request Codex sent to our `/v1`
/// provider base: `/v1/responses` -> `/responses`, query intact. A path with
/// no `/v1` prefix is passed through unchanged rather than guessed at.
fn chatgpt_codex_direct_path(path: &str) -> &str {
    match path.strip_prefix("/v1") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') => rest,
        _ => path,
    }
}

/// What a held intercept port means, given who (if anyone) is listening on it
/// and how long we have been trying.
///
/// Split out from the bind loop so the decision is testable: the loop itself
/// is an infinite async retry that cannot be driven from a unit test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeldPortVerdict {
    /// Bind says in-use but nothing is LISTENING, and we are still inside the
    /// window where a previous instance's sockets could be draining. Windows
    /// only in practice: Rust sets `SO_REUSEADDR` on Unix but not there, so an
    /// exiting instance's accepted connections hold the port through
    /// TIME_WAIT. Self-healing, so it is not worth an error report.
    Draining,
    /// Same shape, but past the longest drain Windows can be configured for
    /// (`TcpTimedWaitDelay` maxes at 300s). No longer safe to assume it clears.
    Stuck,
    /// A live foreign listener. Does not clear on its own, and we can name it,
    /// so this is the one the user can actually act on.
    Foreign { name: String, pid: u32 },
    /// A live listener we could not name: the probe's connect was accepted,
    /// but `listener_process` found nobody. Another user's socket does this
    /// (lsof and ss only see the caller's own processes), and so does a
    /// Windows host whose policy blocks netstat. Never `Draining`: that would
    /// turn on `SO_REUSEADDR`, which on Windows binds beside a live listener.
    Unidentified,
}

/// What answered a connect to 127.0.0.1 on the probed port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortProbe {
    /// Nothing accepted the connect within the timeout.
    Refused,
    /// A listener answered `GET /health` with HTTP. Says nothing about WHO:
    /// see `held_by_our_other_window`.
    Http,
    /// A listener accepted the connect but did not answer with HTTP.
    NonHttp,
}

/// The `bind_error` holder for `HeldPortVerdict::Unidentified`, worded for the
/// ` is held by ` arm of `state::intercept_bind_hint`.
const UNIDENTIFIED_HOLDER: &str =
    "a program Headroom cannot identify, such as another signed-in user's Headroom";

/// `UNIDENTIFIED_HOLDER` inside WSL2, whose mirrored networking shares
/// localhost ports with Windows, where `ss` cannot see the holder. RUST-N3/N5
/// had 6767 and 6768 both held that way: Headroom's own pair, running on the
/// Windows side.
fn unidentified_holder() -> &'static str {
    if is_wsl() {
        "a program on the Windows side of WSL, such as Headroom for Windows"
    } else {
        UNIDENTIFIED_HOLDER
    }
}

pub(crate) fn is_wsl() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"))
}

/// The `bind_error` holder for a `HeldPortVerdict::Foreign` that is another
/// copy of Headroom this same user runs (see
/// `tool_manager::pid_is_same_user_headroom_desktop`), the one holder the bind
/// loop leaves the clients wired to. `state::intercept_bind_hint` keys on it.
pub(crate) const OTHER_HEADROOM_COPY: &str = "another copy of Headroom";

/// Whether a 6767 holder is Paseo ("Paseo Helper" on macOS), whose agent daemon
/// listens on 6767 by default (RUST-KD). Its hint says how to move it.
pub(crate) fn is_paseo(holder: &str) -> bool {
    holder.to_ascii_lowercase().starts_with("paseo")
}

/// Whether the port's holder is another window of this same Headroom, run by
/// this same user: the one holder a second window may stand beside as a
/// spectator, because clients reaching it are still optimized for this user.
///
/// An HTTP answer alone proves only that something speaks HTTP. Bazarr's
/// default port is 6767, and another signed-in user's Headroom answers exactly
/// like ours; calling either a spectator told this user their traffic was
/// being optimized while it went to that process, credentials included, and
/// skipped the diagnosis that names the holder. `is_twin` shells out, so it
/// only runs once the probe has answered.
fn held_by_our_other_window(probe: PortProbe, is_twin: impl FnOnce() -> bool) -> bool {
    probe == PortProbe::Http && is_twin()
}

/// Set while this window has stood past the relaunch grace beside another
/// window of this same Headroom that serves 6767, cleared when this one binds.
/// The clients are that window's, so this one's quit or restart must leave
/// them wired: clearing them sent every client direct while the other window
/// kept serving 6767 to nobody. If nothing answers 6767 once we are gone, the
/// crash guard still unwires them.
pub(crate) static SPECTATING_TWIN: AtomicBool = AtomicBool::new(false);

/// Whether a verdict makes a `SO_REUSEADDR` rebind safe.
///
/// Only `Draining` does, and the distinction is a correctness boundary rather
/// than a preference. On Windows `SO_REUSEADDR` also permits binding over a
/// socket that is actively LISTENING, so reusing on `Foreign` would bind us
/// alongside a live holder, and reusing on any verdict reached while another
/// Headroom held the port would defeat single-instance protection and split
/// traffic across two proxies. `Draining` is the only verdict that guarantees
/// nothing is listening.
pub(crate) fn verdict_permits_reuse(verdict: &HeldPortVerdict) -> bool {
    matches!(verdict, HeldPortVerdict::Draining)
}

/// Whether a verdict unwires every client until the port is ours again.
///
/// Any live holder that is not this user's Headroom does: every wired client's
/// requests fail there, and its bearer and prompts go to that program. The
/// exception is another copy of Headroom this same user runs (`is_own_copy`,
/// which shells out, so it only runs for a named holder): it manages the same
/// client files, and unwiring them would fight it. `Draining` and `Stuck` have
/// nothing listening, and a draining update relaunch must never unwire.
pub(crate) fn verdict_unwires_clients(
    verdict: &HeldPortVerdict,
    is_own_copy: impl FnOnce(u32) -> bool,
) -> bool {
    match verdict {
        HeldPortVerdict::Unidentified => true,
        HeldPortVerdict::Foreign { pid, .. } => !is_own_copy(*pid),
        HeldPortVerdict::Draining | HeldPortVerdict::Stuck => false,
    }
}

/// Counts the bind loop's consecutive stranger verdicts
/// (`verdict_unwires_clients`) in `streak` and says whether to act on this
/// one. A single diagnosis is not enough: one failed `ps` or netstat makes
/// this user's second copy look like a stranger, and a holder the reclaim just
/// killed can still be listed, so only a second verdict in a row unwires.
fn stranger_confirmed(streak: &mut u32, stranger: bool) -> bool {
    *streak = if stranger {
        streak.saturating_add(1)
    } else {
        0
    };
    *streak >= 2
}

pub(crate) fn classify_held_port(
    occupant: Option<(String, u32)>,
    probe: PortProbe,
    elapsed: std::time::Duration,
    drain_grace: std::time::Duration,
) -> HeldPortVerdict {
    match occupant {
        Some((name, pid)) => HeldPortVerdict::Foreign { name, pid },
        None if probe != PortProbe::Refused => HeldPortVerdict::Unidentified,
        None if elapsed < drain_grace => HeldPortVerdict::Draining,
        None => HeldPortVerdict::Stuck,
    }
}

/// Locale-invariant identity for an OS error.
///
/// `io::Error`'s `Display` is the *localized* platform string, so keying a
/// Sentry message on it fingerprints one bug once per OS language: the held
/// intercept port arrived as RUST-7D (English) and RUST-7B (Spanish), which
/// can never be resolved together. The numeric code is the same everywhere;
/// the localized text still ships as an extra for the human reading it.
fn os_error_key(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("os error {code}"),
        // Not all io::Errors come from the OS (e.g. synthesized by a wrapper).
        // Nothing locale-dependent to strip, so the text is the best key.
        None => e.to_string(),
    }
}

/// Spawn the intercept proxy as a background Tokio task.
/// Returns immediately; the server runs until the process exits.
/// Uses a dedicated OS thread with its own Tokio runtime so it's safe to call
/// from Tauri's `.setup()` before the main async runtime has started.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    token_slot: SharedToken,
    codex_slot: CodexRateLimitSlot,
    codex_plan_slot: CodexPlanSlot,
    bypass: BypassFlag,
    claude_only_bypass: BypassFlag,
    codex_bypass: BypassFlag,
    fresh_bearer_tx: FreshBearerNotifier,
    bind_error: BindErrorSlot,
) {
    std::thread::Builder::new()
        .name("proxy-intercept-supervisor".into())
        .spawn(move || {
            supervise_intercept(
                || {
                    serve(
                        token_slot.clone(),
                        codex_slot.clone(),
                        codex_plan_slot.clone(),
                        bypass.clone(),
                        claude_only_bypass.clone(),
                        codex_bypass.clone(),
                        fresh_bearer_tx.clone(),
                        bind_error.clone(),
                    )
                },
                std::time::Duration::from_secs(2),
            )
        })
        .expect("spawn proxy intercept supervisor");
}

/// Restart the intercept thread whenever it dies, until it returns normally.
///
/// The runtime can die under the server: tokio panics on any I/O driver poll
/// error, and Windows returns one when the kernel runs out of resources (os
/// error 1450, RUST-N9). mio leaves its selector unusable after that error, so
/// a fresh runtime is the only way back. Before this the panic ended the
/// thread and the app's front door stayed shut until relaunch. The panic hook
/// has already reported the panic, so the restart only logs locally. The
/// delay doubles while the machine keeps failing (each panic is a Sentry
/// event) and resets after a run that held up.
fn supervise_intercept(
    mut serve: impl FnMut() -> std::io::Result<std::thread::JoinHandle<()>>,
    first_delay: std::time::Duration,
) {
    const HEALTHY_RUN: std::time::Duration = std::time::Duration::from_secs(600);
    const MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(300);
    let mut delay = first_delay;
    loop {
        let started = std::time::Instant::now();
        match serve().map(|worker| worker.join()) {
            Ok(Ok(())) => return,
            Ok(Err(_)) => log::info!("[proxy_intercept] runtime panicked; restarting"),
            Err(e) => log::info!("[proxy_intercept] could not start the server thread: {e}"),
        }
        if started.elapsed() >= HEALTHY_RUN {
            delay = first_delay;
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(MAX_DELAY);
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    token_slot: SharedToken,
    codex_slot: CodexRateLimitSlot,
    codex_plan_slot: CodexPlanSlot,
    bypass: BypassFlag,
    claude_only_bypass: BypassFlag,
    codex_bypass: BypassFlag,
    fresh_bearer_tx: FreshBearerNotifier,
    bind_error: BindErrorSlot,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let upstream_base = Arc::new(ANTHROPIC_DIRECT_BASE.to_string());
    std::thread::Builder::new()
        .name("proxy-intercept".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("proxy intercept runtime");
            rt.block_on(async move {
                let bind_addr: SocketAddr = ([127, 0, 0, 1], INTERCEPT_PORT).into();
                // The intercept is the app's front door: client configs point
                // all traffic at this port, so a bind failure must never end
                // the thread permanently — the squatter (a crashed prior
                // instance mid-exit, or a foreign process) may release the
                // port at any time, and giving up strands every client on a
                // dead endpoint with no recovery until app relaunch. Retry
                // forever; report each distinct error to Sentry once.
                let mut reported_errors: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                // One reclaim attempt per launch: past the grace, a
                // held-but-not-serving port is most often a stranded prior
                // Headroom desktop instance (updater relaunch), which nothing
                // else ever clears -- see reclaim_stranded_intercept_holder.
                let mut reclaim_attempted = false;
                // Consecutive stranger verdicts; see `stranger_confirmed`.
                let mut stranger_streak = 0u32;
                let mut orphans_reaped = false;
                // A restart -- the updater relaunch, or the "Restart now"
                // button -- starts the new process while the old one still
                // holds the port, so the first bind after launch routinely
                // fails through no fault of the machine. Publishing that
                // immediately paints "Headroom is not hooked up" over a window
                // that heals itself on the next retry, and files a Sentry error
                // that fixed itself.
                //
                // The grace is measured in TIME, not attempts. It used to be
                // "one attempt", and with a flat 15s retry that gave the old
                // process exactly 15s to exit -- enough on macOS, not on
                // Windows, where an exiting process can hold the socket longer
                // and every update therefore filed one self-healing
                // `os error 10048` (RUST-7M: one event per release, i.e. one
                // per update relaunch, not one per launch). `run` never returns
                // once it has bound (accept errors log and keep serving), so
                // neither the clock nor the counter needs a reset.
                const RELAUNCH_GRACE: std::time::Duration =
                    std::time::Duration::from_secs(90);
                // ...but the UI banner is on a shorter clock. `run` clears the
                // slot the instant it binds, so a real overlap never reaches
                // this; anything still held after it is something the user has
                // to be told about.
                const HINT_GRACE: std::time::Duration = std::time::Duration::from_secs(15);
                // Past RELAUNCH_GRACE a held port is still not necessarily a
                // problem: on Windows the exiting instance's accepted
                // connections hold the port through TIME_WAIT with nothing
                // in LISTENING state, and `TcpTimedWaitDelay` tops out at
                // 300s. Below that a listener-less port is still draining;
                // above it, it is stuck and worth saying so.
                const DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(300);
                let launched_at = tokio::time::Instant::now();
                // DRAIN_GRACE runs from the last time anything held the port
                // live, not from launch: RUST-JY's wslrelay.exe let go 38h in
                // and its seconds-old TIME_WAIT was reported as stuck.
                let mut listener_seen_at = launched_at;
                let mut consecutive_failures = 0usize;
                // Set only by the `Draining` verdict, which is the one case
                // where nothing is listening and the port is held purely by
                // sockets on their way out. Never reset: once we have
                // established that, a plain bind has nothing left to prove,
                // and `run` does not return after it binds.
                let mut reuse_addr = false;
                // Whether the holder of a port Windows refuses us (10013) is
                // this user's other window, decided once: the check shells
                // out, and the loop retries for as long as Windows refuses.
                let mut denied_by_twin: Option<bool> = None;
                loop {
                    match run(
                        bind_addr,
                        reuse_addr,
                        token_slot.clone(),
                        codex_slot.clone(),
                        codex_plan_slot.clone(),
                        bypass.clone(),
                        claude_only_bypass.clone(),
                        codex_bypass.clone(),
                        fresh_bearer_tx.clone(),
                        upstream_base.clone(),
                        bind_error.clone(),
                    )
                    .await
                    {
                        Ok(()) => return,
                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                            consecutive_failures += 1;
                            // If our other window serves the port (the
                            // single-instance plugin should normally prevent
                            // this, but a crashed or still-exiting prior
                            // process can leave it held) it is benign, just
                            // wait for it to go away. Anything else, HTTP or
                            // not, goes through the diagnosis below.
                            let probe = probe_port(INTERCEPT_PORT).await;
                            if probe != PortProbe::Refused {
                                listener_seen_at = tokio::time::Instant::now();
                            }
                            let twin = held_by_our_other_window(probe, || {
                                crate::tool_manager::port_held_by_desktop_twin(INTERCEPT_PORT)
                            });
                            // Every iteration, so a twin that has since quit
                            // hands the clients back to this window's exit.
                            SPECTATING_TWIN.store(
                                twin && launched_at.elapsed() >= RELAUNCH_GRACE,
                                Ordering::Release,
                            );
                            if twin {
                                // Name the real cause. `bind_error` is only
                                // ever cleared by a successful bind and this
                                // arm never binds, so whatever an earlier
                                // iteration wrote sticks for the process
                                // lifetime -- and that was "in use;
                                // identifying what holds it", which renders as
                                // "Headroom is checking what holds it" and
                                // then never resolves, because the diagnosis
                                // it promises only runs in the arm below.
                                //
                                // Deliberately overwritten, NOT cleared: this
                                // instance is a spectator, so its view of
                                // traffic is not authoritative and the
                                // detectors keyed on `intercept_bind_failed`
                                // must stay stood down.
                                *bind_error.lock() = Some(format!(
                                    "port {INTERCEPT_PORT} is served by another Headroom instance"
                                ));
                                stranger_streak = 0;
                                // Clients still reach A Headroom, so this is
                                // benign for traffic -- but nothing in this
                                // loop ever clears it, and a second instance
                                // really does happen (`restart_app`'s `open -n`
                                // relauncher bypasses single-instance). Past
                                // the relaunch window it has stopped being an
                                // overlapping restart and this window is a
                                // spectator whose toggles reach no proxy, so
                                // say so once at a level that leaves a trace.
                                if launched_at.elapsed() >= RELAUNCH_GRACE
                                    && reported_errors.insert("existing_proxy".to_string())
                                {
                                    let held_secs = launched_at.elapsed().as_secs();
                                    log::info!(
                                        "[proxy_intercept] port {INTERCEPT_PORT} still served by another Headroom proxy {held_secs}s after launch; this instance is not the one clients reach"
                                    );
                                    // The elapsed seconds are an EXTRA, and the
                                    // fingerprint is fixed: interpolated into
                                    // the message they open one issue per
                                    // second-count (RUST-EH arrived as "93s"),
                                    // and this target does not match the
                                    // `[proxy_intercept] ... retrying` skip
                                    // rule either. Same split the two sibling
                                    // reclaim reports use.
                                    sentry::with_scope(
                                        |scope| {
                                            scope.set_tag("flow", "intercept_second_instance");
                                            scope.set_extra("held_secs", held_secs.into());
                                            scope.set_extra("port", INTERCEPT_PORT.into());
                                            scope.set_fingerprint(Some(&[
                                                "intercept_second_instance",
                                            ]));
                                        },
                                        || {
                                            sentry::capture_message(
                                                "[proxy_intercept] port still served by another Headroom proxy past the relaunch grace; this instance is not the one clients reach",
                                                sentry::Level::Warning,
                                            );
                                        },
                                    );
                                } else {
                                    log::info!(
                                        "[proxy_intercept] port {INTERCEPT_PORT} owned by existing Headroom proxy; retrying in 15s"
                                    );
                                }
                            } else if launched_at.elapsed() < RELAUNCH_GRACE {
                                // Sentry stays quiet for the whole grace: a
                                // bind that heals itself is not an error worth
                                // a report. The banner must not, or the window
                                // sits on "runtime offline, proxy unreachable"
                                // -- which blames the Python runtime for a port
                                // that never opened -- for the full 90s.
                                if launched_at.elapsed() >= HINT_GRACE {
                                    // Deliberately NOT the raw OS string.
                                    // `state::intercept_bind_hint` renders
                                    // 10048 as "in use by another program,
                                    // here is how to find it", which inside
                                    // the relaunch window names the wrong
                                    // culprit (it is our own outgoing
                                    // instance) and is loud: a startup error
                                    // hint bypasses the notification layer's
                                    // cold-start grace, so an update fired
                                    // "Headroom stopped running" over a window
                                    // that healed itself. Same phrase as the
                                    // Draining verdict below, so the banner
                                    // reads identically whether the port
                                    // clears before or after the grace, and a
                                    // real foreign holder still corrects it at
                                    // RELAUNCH_GRACE.
                                    *bind_error.lock() = Some(format!(
                                        "port {INTERCEPT_PORT} is still being released; reconnecting"
                                    ));
                                }
                                log::info!(
                                    "[proxy_intercept] port {INTERCEPT_PORT} still held {}s after launch (a restart overlapping the previous instance looks exactly like this); retrying ({e})",
                                    launched_at.elapsed().as_secs()
                                );
                                // Orphans only, so safe while the previous
                                // instance is still on its way out; no need to
                                // sit out the rest of the grace first.
                                if launched_at.elapsed() >= HINT_GRACE && !orphans_reaped {
                                    orphans_reaped = true;
                                    if reap_orphans_holding_intercept() {
                                        continue;
                                    }
                                }
                            } else {
                                // Nothing answered /health, so the port is
                                // held without being served: bind says in-use
                                // while connect is refused. Observed causes
                                // include a leftover Headroom whose socket
                                // outlived it, an unrelated app, and reserved
                                // ranges. Say only what was measured -- an
                                // earlier "held by foreign process" wording
                                // asserted the holder was not ours and sent a
                                // whole investigation down the wrong path.
                                //
                                // Deliberately NOT the raw OS string. Everything
                                // between here and the verdict below shells out
                                // (reclaim, then netstat + tasklist on Windows),
                                // which is seconds, and for those seconds the
                                // banner rendered `os error 10048` as "in use by
                                // another program, here is the PowerShell command
                                // to find it" -- an instruction the user cannot
                                // act on yet, over a port we are still retrying
                                // and have not finished diagnosing. Say we are
                                // still looking; the verdict arms below replace
                                // this within the same iteration.
                                *bind_error.lock() = Some(format!(
                                    "port {INTERCEPT_PORT} is in use; identifying what holds it"
                                ));
                                // Identity-gated: only ever kills a process
                                // running this exact executable, so a foreign
                                // holder or reserved range is untouched and
                                // falls through to the report below. Blocking
                                // shell-outs are fine here: bind failed, so
                                // nothing is being served on this runtime.
                                if !reclaim_attempted {
                                    reclaim_attempted = true;
                                    if crate::tool_manager::reclaim_stranded_intercept_holder(
                                        INTERCEPT_PORT,
                                    ) {
                                        log::info!(
                                            "[proxy_intercept] reclaimed stranded instance on port {INTERCEPT_PORT}; retrying bind"
                                        );
                                    } else if !orphans_reaped {
                                        orphans_reaped = true;
                                        reap_orphans_holding_intercept();
                                    }
                                    // Diagnose on the next pass, never on
                                    // `probe`: it predates the reclaim, which
                                    // can kill our stranded instance without
                                    // the port coming free inside its 3s
                                    // (Windows TIME_WAIT, RUST-7M), and that
                                    // stale probe read as a live stranger.
                                    continue;
                                }
                                // Who actually holds it decides whether this
                                // is worth a report. `listener_process` only
                                // ever names a socket in LISTENING state, so
                                // `None` here means bind says in-use while
                                // nothing is listening -- on Windows that is
                                // the previous instance's accepted connections
                                // draining through TIME_WAIT, because Rust
                                // sets SO_REUSEADDR on Unix but not there.
                                // RUST-7M was exactly this: one event per
                                // update relaunch, Windows-only, every one of
                                // them self-healing. Reporting it filed an
                                // error at the user that named no cause they
                                // could act on and that fixed itself minutes
                                // later. `Some` is the opposite case -- a live
                                // foreign listener, which does not clear on
                                // its own and which we can name.
                                let occupant =
                                    crate::tool_manager::listener_process(INTERCEPT_PORT);
                                let key = os_error_key(&e);
                                if occupant.is_some() {
                                    listener_seen_at = tokio::time::Instant::now();
                                }
                                let verdict = classify_held_port(
                                    occupant,
                                    probe,
                                    listener_seen_at.elapsed(),
                                    DRAIN_GRACE,
                                );
                                // Nothing listening means the only thing
                                // holding the port is sockets draining, so the
                                // next attempt can take it back now instead of
                                // waiting out TcpTimedWaitDelay.
                                if verdict_permits_reuse(&verdict) {
                                    reuse_addr = true;
                                }
                                let stranger = verdict_unwires_clients(
                                    &verdict,
                                    crate::tool_manager::pid_is_same_user_headroom_desktop,
                                );
                                let confirmed = stranger_confirmed(&mut stranger_streak, stranger);
                                // Every wired client still sends this user's
                                // bearer and prompts to that listener. Unwire
                                // them; `run` wires them back once the port
                                // is ours.
                                if confirmed
                                    && crate::client_adapters::unwire_clients_for_port_holder()
                                {
                                    log::warn!(
                                        "[proxy_intercept] unwired clients from the holder of port {INTERCEPT_PORT}"
                                    );
                                }
                                match verdict {
                                    // Unconfirmed, so the banner keeps saying
                                    // we are identifying the holder rather
                                    // than that the tools connect directly.
                                    _ if stranger && !confirmed => {
                                        log::info!(
                                            "[proxy_intercept] port {INTERCEPT_PORT} looks held by a stranger ({verdict:?}); confirming on the next retry ({e})"
                                        );
                                    }
                                    HeldPortVerdict::Draining => {
                                        // Still a real outage from the user's
                                        // side, so the banner stays -- but it
                                        // says what is happening instead of
                                        // the bare OS string, which reads as
                                        // "the runtime is broken".
                                        *bind_error.lock() = Some(format!(
                                            "port {INTERCEPT_PORT} is still being released after a restart; reconnecting"
                                        ));
                                        log::info!(
                                            "[proxy_intercept] port {INTERCEPT_PORT} in use but nothing is listening {}s after launch (a previous instance's sockets draining looks exactly like this); retrying in 15s ({e})",
                                            launched_at.elapsed().as_secs()
                                        );
                                    }
                                    HeldPortVerdict::Stuck => {
                                        // Past the longest drain Windows can
                                        // be configured for, so "it will
                                        // clear itself" has stopped being
                                        // true. Nothing to name, but worth
                                        // knowing about. The phrase is what
                                        // `state::intercept_bind_hint` keys
                                        // on to say "reboot" instead of "quit
                                        // whatever holds the port".
                                        *bind_error.lock() = Some(format!(
                                            "port {INTERCEPT_PORT} stuck in use with nothing listening ({}s)",
                                            launched_at.elapsed().as_secs()
                                        ));
                                        log::warn!(
                                            "[proxy_intercept] port {INTERCEPT_PORT} still in use with nothing listening after {}s; retrying in 15s ({e})",
                                            launched_at.elapsed().as_secs()
                                        );
                                        if reported_errors.insert(format!("stuck:{key}")) {
                                            // What is left on the port, since
                                            // nothing is listening: RUST-JY
                                            // arrived with no way to tell a
                                            // leaked socket from a holder
                                            // netstat cannot see.
                                            #[cfg(windows)]
                                            let port_sockets =
                                                crate::tool_manager::port_socket_rows(
                                                    INTERCEPT_PORT,
                                                );
                                            sentry::with_scope(
                                                |scope| {
                                                    #[cfg(windows)]
                                                    scope.set_extra(
                                                        "port_sockets",
                                                        port_sockets.into(),
                                                    );
                                                    scope.set_extra(
                                                        "os_error", e.to_string().into());
                                                    scope.set_extra(
                                                        "held_secs",
                                                        launched_at.elapsed().as_secs().into());
                                                    scope.set_fingerprint(Some(&[
                                                        "proxy_intercept_bind_failed",
                                                        "stuck",
                                                        key.as_str(),
                                                    ]));
                                                },
                                                || {
                                                    sentry::capture_message(
                                                        &format!(
                                                            "proxy_intercept bind failed: {key} (port {INTERCEPT_PORT} in use with no listener past the drain window; retrying)"
                                                        ),
                                                        sentry::Level::Error,
                                                    );
                                                },
                                            );
                                        }
                                    }
                                    HeldPortVerdict::Foreign { name, pid } => {
                                        // Actionable: the user can quit this.
                                        // Reclaim already declined it, so it
                                        // is not this install. Not unwiring
                                        // means it is another copy of this
                                        // user's Headroom, and the hint must
                                        // not say the tools connect directly.
                                        log::warn!(
                                            "[proxy_intercept] port {INTERCEPT_PORT} is held by {name} (pid {pid}); retrying in 15s ({e})"
                                        );
                                        let holder = if stranger {
                                            name.as_str()
                                        } else {
                                            OTHER_HEADROOM_COPY
                                        };
                                        *bind_error.lock() = Some(format!(
                                            "port {INTERCEPT_PORT} is held by {holder} (pid {pid})"
                                        ));
                                        // Paseo is known and its hint has the fix.
                                        if !is_paseo(&name)
                                            && reported_errors.insert(format!("foreign:{key}:{name}"))
                                        {
                                            sentry::with_scope(
                                                |scope| {
                                                    scope.set_extra(
                                                        "os_error", e.to_string().into());
                                                    scope.set_extra("occupant_pid", pid.into());
                                                    // The occupant's name is in
                                                    // the message, so one
                                                    // condition opened an issue
                                                    // per squatter: RUST-EC
                                                    // (`python3.1` on macOS) and
                                                    // RUST-B0/B1 (the Windows
                                                    // 10048 wordings) are all
                                                    // "something else holds
                                                    // 6767". Group on the OS
                                                    // code; keep the name as a
                                                    // tag so it aggregates.
                                                    scope.set_tag("occupant", name.as_str());
                                                    scope.set_fingerprint(Some(&[
                                                        "proxy_intercept_bind_failed",
                                                        "foreign",
                                                        key.as_str(),
                                                    ]));
                                                },
                                                || {
                                                    sentry::capture_message(
                                                        &format!(
                                                            "proxy_intercept bind failed: {key} (port {INTERCEPT_PORT} held by {name}; retrying)"
                                                        ),
                                                        sentry::Level::Error,
                                                    );
                                                },
                                            );
                                        }
                                    }
                                    HeldPortVerdict::Unidentified => {
                                        log::warn!(
                                            "[proxy_intercept] port {INTERCEPT_PORT} has a live listener that could not be identified; retrying in 15s ({e})"
                                        );
                                        *bind_error.lock() = Some(format!(
                                            "port {INTERCEPT_PORT} is held by {}",
                                            unidentified_holder()
                                        ));
                                        if reported_errors.insert(format!("unidentified:{key}")) {
                                            sentry::with_scope(
                                                |scope| {
                                                    scope.set_extra(
                                                        "os_error", e.to_string().into());
                                                    scope.set_extra(
                                                        "probe", format!("{probe:?}").into());
                                                    scope.set_fingerprint(Some(&[
                                                        "proxy_intercept_bind_failed",
                                                        "unidentified",
                                                        key.as_str(),
                                                    ]));
                                                },
                                                || {
                                                    sentry::capture_message(
                                                        &format!(
                                                            "proxy_intercept bind failed: {key} (port {INTERCEPT_PORT} held by a listener that could not be identified; retrying)"
                                                        ),
                                                        sentry::Level::Error,
                                                    );
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            consecutive_failures += 1;
                            if consecutive_failures == 1 {
                                log::info!(
                                    "[proxy_intercept] error on the first bind attempt: {e}; retrying"
                                );
                            } else {
                                *bind_error.lock() = Some(e.to_string());
                                log::warn!("[proxy_intercept] error: {e}; retrying");
                                let key = os_error_key(&e);
                                // WSAEACCES does not clear on a retry: a
                                // reserved port range or another account's
                                // socket holds 6767, and every wired client
                                // failed against it until Headroom quit
                                // (RUST-EQ). Unwire them as from any stranger;
                                // `run` wires them back once the port is ours.
                                let mut probe = None;
                                if crate::is_loopback_socket_denied_signal(&e.to_string()) {
                                    let twin = match denied_by_twin {
                                        Some(twin) => twin,
                                        None => {
                                            let found = probe_port(INTERCEPT_PORT).await;
                                            probe = Some(found);
                                            let twin = held_by_our_other_window(found, || {
                                                crate::tool_manager::port_held_by_desktop_twin(
                                                    INTERCEPT_PORT,
                                                )
                                            });
                                            denied_by_twin = Some(twin);
                                            twin
                                        }
                                    };
                                    if twin {
                                        *bind_error.lock() = Some(format!(
                                            "port {INTERCEPT_PORT} is served by another Headroom instance"
                                        ));
                                    } else if crate::client_adapters::unwire_clients_for_port_holder()
                                    {
                                        log::warn!(
                                            "[proxy_intercept] unwired clients: Windows refused port {INTERCEPT_PORT}"
                                        );
                                    }
                                }
                                if reported_errors.insert(key.clone()) {
                                    sentry::with_scope(
                                        |scope| {
                                            scope.set_extra("os_error", e.to_string().into());
                                            // Refused = nothing listens (a
                                            // reserved range); anything else
                                            // is another account's listener.
                                            if let Some(probe) = probe {
                                                scope.set_extra(
                                                    "probe",
                                                    format!("{probe:?}").into(),
                                                );
                                            }
                                            scope.set_fingerprint(Some(&[
                                                "proxy_intercept_bind_failed",
                                                "error",
                                                key.as_str(),
                                            ]));
                                        },
                                        || {
                                            // WSAEACCES is the machine's socket
                                            // policy, not a fault of ours: no
                                            // release changes it, the bind loop
                                            // keeps retrying, and
                                            // `intercept_bind_hint` already
                                            // hands the user both causes and the
                                            // command that tells them apart
                                            // (RUST-EQ). Same Warning the
                                            // runtime's own 10013 gets in
                                            // `capture_headroom_start_failure`.
                                            let level = if crate::is_loopback_socket_denied_signal(
                                                &e.to_string(),
                                            ) {
                                                sentry::Level::Warning
                                            } else {
                                                sentry::Level::Error
                                            };
                                            sentry::capture_message(
                                                &format!("proxy_intercept error: {key} (retrying)"),
                                                level,
                                            );
                                        },
                                    );
                                }
                            }
                        }
                    }
                    // Retry fast at first: a relaunch overlap clears within a
                    // second or two of the old process finally exiting, and a
                    // flat 15s kept the app's front door shut for that whole
                    // window after every single update. Settle back to 15s once
                    // the holder looks like a genuine squatter rather than the
                    // instance we just replaced.
                    let backoff = match consecutive_failures {
                        0..=3 => 1,
                        4..=8 => 3,
                        _ => 15,
                    };
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                }
            });
        })
}

/// A dead app's listener can outlive it in an orphaned child: see
/// `state::reap_orphaned_venv_processes`. Returns whether a reap ran (Windows
/// only), so the caller retries the plain bind before any SO_REUSEADDR one.
fn reap_orphans_holding_intercept() -> bool {
    if !cfg!(windows) {
        return false;
    }
    let runtime =
        crate::tool_manager::ManagedRuntime::bootstrap_root(&crate::storage::app_data_dir());
    crate::state::reap_orphaned_venv_processes(&runtime.venv_dir);
    log::info!(
        "[proxy_intercept] reaped orphaned venv processes that could hold port {INTERCEPT_PORT}; retrying bind"
    );
    true
}

#[allow(clippy::too_many_arguments)]
/// Bind the intercept port on Windows with `SO_REUSEADDR` set.
///
/// Rust sets `SO_REUSEADDR` for you on Unix but not on Windows, so a listener
/// there cannot rebind a port whose previous owner left connections in
/// TIME_WAIT -- which is every update relaunch, for up to `TcpTimedWaitDelay`
/// (120s by default, 300s at most). That wait was RUST-7M.
///
/// Only ever reached from the `Draining` verdict, and that is load-bearing.
/// `SO_REUSEADDR` on Windows also lets a bind succeed over a socket that is
/// actively LISTENING, so using it unconditionally would let a second Headroom
/// bind 6767 alongside the first and split traffic between two proxies -- the
/// spectator branch relies on that bind failing. `Draining` is only reached
/// when `listener_process` found nothing in LISTENING state AND the probe's
/// connect was refused, which rules out both another Headroom and a foreign
/// holder, leaving the kernel's TIME_WAIT reservation as the only thing this
/// can bind over.
#[cfg(windows)]
fn reuse_bound_std_listener(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    // Matches the backlog tokio's own `TcpListener::bind` requests.
    socket.listen(1024)?;
    let listener: std::net::TcpListener = socket.into();
    // tokio's reactor requires this; `from_std` documents it as the caller's job.
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Plain bind, or a `SO_REUSEADDR` bind when the caller has established that
/// nothing is listening and the port is only held by draining sockets.
///
/// `reuse_addr` is inert off Windows: Unix already sets the option, so the
/// plain path there is the reuse path.
async fn bind_intercept(addr: SocketAddr, reuse_addr: bool) -> std::io::Result<TcpListener> {
    #[cfg(windows)]
    if reuse_addr {
        return TcpListener::from_std(reuse_bound_std_listener(addr)?);
    }
    #[cfg(not(windows))]
    let _ = reuse_addr;
    TcpListener::bind(addr).await
}

#[allow(clippy::too_many_arguments)]
async fn run(
    bind_addr: SocketAddr,
    reuse_addr: bool,
    token_slot: SharedToken,
    codex_slot: CodexRateLimitSlot,
    codex_plan_slot: CodexPlanSlot,
    bypass: BypassFlag,
    claude_only_bypass: BypassFlag,
    codex_bypass: BypassFlag,
    fresh_bearer_tx: FreshBearerNotifier,
    upstream_base: Arc<String>,
    bind_error: BindErrorSlot,
) -> std::io::Result<()> {
    let listener = bind_intercept(bind_addr, reuse_addr).await?;
    // Serving again: clear whatever the previous attempt recorded so a
    // recovered port stops showing a stale cause in the UI.
    *bind_error.lock() = None;
    SPECTATING_TWIN.store(false, Ordering::Release);
    // And wire back any clients the bind loop unwired from another holder of
    // this port. Off this single-threaded runtime, which must accept; tests
    // bind other ports and never reach it.
    if bind_addr.port() == INTERCEPT_PORT {
        std::thread::spawn(crate::client_adapters::rewire_clients_after_port_reclaimed);
    }

    accept_connections(
        listener,
        token_slot,
        codex_slot,
        codex_plan_slot,
        bypass,
        claude_only_bypass,
        codex_bypass,
        fresh_bearer_tx,
        upstream_base,
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn accept_connections(
    listener: TcpListener,
    token_slot: SharedToken,
    codex_slot: CodexRateLimitSlot,
    codex_plan_slot: CodexPlanSlot,
    bypass: BypassFlag,
    claude_only_bypass: BypassFlag,
    codex_bypass: BypassFlag,
    fresh_bearer_tx: FreshBearerNotifier,
    upstream_base: Arc<String>,
) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let slot = token_slot.clone();
                let codex_slot = codex_slot.clone();
                let codex_plan_slot = codex_plan_slot.clone();
                let bypass = bypass.clone();
                let claude_only_bypass = claude_only_bypass.clone();
                let codex_bypass = codex_bypass.clone();
                let upstream_base = upstream_base.clone();
                let tx = fresh_bearer_tx.clone();
                tokio::spawn(handle(
                    client,
                    slot,
                    codex_slot,
                    codex_plan_slot,
                    bypass,
                    claude_only_bypass,
                    codex_bypass,
                    tx,
                    upstream_base,
                ));
            }
            Err(e) => {
                // EMFILE/ENFILE/ECONNABORTED are transient — log and keep serving
                // so the proxy self-heals once FDs free up, instead of dying.
                log::warn!("[proxy_intercept] accept error: {e}");
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
            }
        }
    }
}

/// Returns `true` when `candidate` differs from whatever fresh bearer is
/// already in `slot`. An empty slot or a slot whose previous bearer has
/// aged out of `BEARER_TOKEN_TTL` both count as "changed" — the worker
/// should re-confirm identity in either case.
fn bearer_value_changed(slot: &SharedToken, candidate: &str) -> bool {
    let lock = slot.lock();
    lock.as_ref()
        .and_then(|t| t.value_if_fresh(BEARER_TOKEN_TTL))
        .map(|v| v != candidate)
        .unwrap_or(true)
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    mut client: TcpStream,
    token_slot: SharedToken,
    codex_slot: CodexRateLimitSlot,
    codex_plan_slot: CodexPlanSlot,
    bypass: BypassFlag,
    claude_only_bypass: BypassFlag,
    codex_bypass: BypassFlag,
    fresh_bearer_tx: FreshBearerNotifier,
    upstream_base: Arc<String>,
) {
    // Re-read the backend port on each connection. `tool_manager` selects the
    // port (and may switch to a fallback) when the proxy spawn runs, which
    // happens after this thread is already accepting; reading per-connection
    // means existing clients pick up the chosen port without restarting.
    // Unselected means tool_manager has not vetted the port yet, and whatever
    // listens on 6768 (Orca, a dev server) is not known to be our backend:
    // treat it as down. Loaded before the port, see `backend_port::selected`.
    let backend_selected = backend_port::selected();
    let backend_addr: SocketAddr = ([127, 0, 0, 1], backend_port::get()).into();
    let accepted_at = std::time::Instant::now();
    CONNECTIONS_ACCEPTED.fetch_add(1, Ordering::Relaxed);
    // Read only through the end of the HTTP headers. We only need headers to
    // capture the bearer token, and forwarding early avoids deadlocks with
    // `Expect: 100-continue` request flows.
    let mut buf = Vec::with_capacity(4096);
    match tokio::time::timeout(
        HEADER_READ_TIMEOUT,
        read_http_headers(&mut client, &mut buf),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            note_head_read_failure(Some(&e), buf.len(), accepted_at.elapsed());
            return;
        }
        Err(_) => {
            note_head_read_failure(None, buf.len(), accepted_at.elapsed());
            return;
        }
    }
    let head_read = accepted_at.elapsed();

    // Reject requests that didn't target the loopback listener or that carry
    // a browser Origin other than our own. This blocks DNS-rebinding attacks
    // where an attacker page resolves its hostname to 127.0.0.1 and drives
    // the intercept from a user's browser; CLI clients never set Origin and
    // always send a loopback Host.
    if !request_is_loopback_safe(&buf) {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }

    alias_unversioned_messages_path(&mut buf);

    // Whether this is a Codex request. Parsed once here and reused for the
    // Codex plan capture, Codex-only bypass, counters, and response handling.
    let parsed_head = find_header_end(&buf).and_then(|end| parse_request_head(&buf[..end + 4]));
    let is_codex = parsed_head.as_ref().is_some_and(is_codex_request_head);
    let is_local_backend_path = parsed_head
        .as_ref()
        .is_some_and(|head| is_local_proxy_path(&head.path));
    // OpenCode is classified by User-Agent, not path: it speaks both API
    // shapes (`/v1/messages` and `/v1/responses`), so path-based
    // classification would split it between the Claude and Codex buckets.
    // Both of its @ai-sdk transports send `opencode/<version> ...` (verified
    // against opencode 1.18.5), matching the backend's CLIENT_UA_MAP prefix.
    let is_opencode =
        extract_header_value(&buf, "user-agent").is_some_and(|ua| ua.starts_with("opencode/"));
    // Grok Build posts OpenAI-format chat completions, so path classification
    // says Codex; the UA disambiguates. Current builds send `grok-shell/`
    // (verified against grok 0.2.112); the backend's own UA map expects the
    // older `grok/`, so match both and rely on the explicit X-Client stamp
    // below for backend classification.
    let is_grok = is_grok_request(&buf);

    // One classification for the process counters, the per-day usage
    // counters, and the 429 sniffers below. Same keys as
    // `intercept_request_counts`.
    let client_key: &'static str = if is_opencode {
        "opencode"
    } else if is_grok {
        "grok-build"
    } else if is_codex {
        "codex"
    } else {
        "claude-code"
    };

    // Count provider-bound requests only: local proxy paths (/readyz, /stats,
    // ...) are probes, not client traffic, and unparseable heads can't be
    // attributed to an agent.
    let counted = parsed_head.as_ref().is_some_and(is_counted_request);
    if let Some(head) = parsed_head.as_ref() {
        if !is_local_proxy_path(&head.path) {
            match client_key {
                "opencode" => INTERCEPT_OPENCODE_REQUESTS.fetch_add(1, Ordering::AcqRel),
                "grok-build" => INTERCEPT_GROK_REQUESTS.fetch_add(1, Ordering::AcqRel),
                "codex" => INTERCEPT_CODEX_REQUESTS.fetch_add(1, Ordering::AcqRel),
                _ => INTERCEPT_CLAUDE_REQUESTS.fetch_add(1, Ordering::AcqRel),
            };
        }
        if counted {
            crate::usage_counters::record_request(client_key);
            // Telemetry-only subset of `claude-code`, to size which Claude
            // Code surface the fleet actually uses: the VS Code panel renders
            // no custom statusLine (its webview bundle has no statusline code
            // at all), the terminal TUI does, so a statusLine feature is
            // invisible to VS Code users and we have no fleet number for that
            // split.
            //
            // Recorded as an EXTRA key rather than by splitting `claude-code`
            // in two. That bucket feeds `requests_since_yesterday`, which
            // feeds `client_ran_unrouted`: a VS Code-only user reading zero
            // requests there would trip the false "ran without Headroom"
            // alert, which is exactly the 0.9.11 regression. So
            // `claude-code-vscode` is a SUBSET of `claude-code`, never a
            // sibling - never sum this map. The intercept atomics above are a
            // separate store and stay disjoint, so `.values().sum()` on them
            // is unaffected.
            if client_key == "claude-code"
                && extract_header_value(&buf, "user-agent")
                    .is_some_and(|ua| is_vscode_claude_ua(&ua))
            {
                crate::usage_counters::record_request("claude-code-vscode");
            }
        }
    }

    // Route Grok through the backend's per-request upstream selection: the
    // backend's OpenAI handler honours `x-headroom-base-url`, so grok traffic
    // gets the full compression pipeline and the correct upstream from the
    // shared backend instance. Stamped BEFORE the bypass branches below so the
    // direct forwarder sends grok there too: forwarding an xAI key to
    // api.openai.com is the exact misroute this connector was blocked on.
    if is_grok {
        let upstream = grok_upstream_header(extract_bearer(&buf).as_deref());
        stamp_request_header(&mut buf, "x-headroom-base-url", upstream);
        stamp_client_header(&mut buf, b"X-Client: grok_build\r\n");
        // Only inference needs the backend. Its other routes ignore
        // `x-headroom-base-url`: GET /v1/models went to api.openai.com with
        // the grok token (401 invalid_issuer), so grok fell back to a built-in
        // model list without its default model. Everything else goes where
        // the CLI sends it without Headroom.
        if !parsed_head
            .as_ref()
            .is_some_and(|head| is_grok_inference_path(&head.path))
        {
            forward_direct_to_anthropic(client, buf, &upstream_base).await;
            return;
        }
    }

    // Scan headers for a Bearer token and capture it. When the token's
    // value differs from what was previously in the slot — or the slot was
    // empty / its previous token has aged out of the TTL — signal the
    // identity-pusher worker so it can re-confirm the user's Claude
    // identity with headroom-web. The send is non-blocking; the actual
    // OAuth-profile fetch happens off the request hot path.
    if let Some(token) = extract_bearer(&buf) {
        // For Codex requests the bearer is an OpenAI OAuth JWT carrying the
        // ChatGPT plan; decode it so the Codex gate can recommend a tier. It
        // must never land in the Claude bearer slot: pricing would send it to
        // Anthropic's OAuth profile/usage endpoints (cross-provider credential
        // transmission) where it only earns 401s.
        if is_codex && !is_opencode && !is_grok {
            if let Some(tier) = decode_codex_plan_tier(&token) {
                *codex_plan_slot.lock() = Some(tier);
            }
        } else if !is_codex
            && !is_opencode
            && !is_grok
            && token.starts_with(ANTHROPIC_CREDENTIAL_PREFIX)
        {
            // OpenCode/Grok bearers are the user's own provider keys (or
            // OAuth tokens for a possibly different account); landing them in
            // the Claude identity slot would transmit them to Anthropic's
            // OAuth endpoints and flap pricing/identity. Grok matters here
            // because its non-completion endpoints (/v1/api-key, ...) are not
            // path-classified as Codex. The prefix check does the same for
            // Claude Code on a configured upstream or cc-switch relay, whose
            // bearer is that provider's key.
            let changed = bearer_value_changed(&token_slot, &token);
            *token_slot.lock() = Some(BearerToken::new(token));
            if changed {
                let _ = fresh_bearer_tx.send(());
            }
        }
    }

    // The current Codex WS handshake no longer carries `x-codex-*` response
    // headers, so `splice_with_codex_capture` below comes up empty. Fetch the
    // live subscription window from the dedicated usage endpoint instead.
    // Throttled and fire-and-forget, so the request hot path is untouched.
    if is_codex && !is_opencode && !is_grok {
        maybe_spawn_codex_usage_poll(&buf, &codex_slot);
        // Codex stamps `X-OpenAI-Internal-Codex-Responses-Lite` on the
        // `/responses` WS handshake. OpenAI tightened enforcement on 2026-06-26
        // for gpt-5.5/gpt-5.4/gpt-5.4-mini, so the same Codex setup fails through
        // Headroom with "This model is not supported ..." while succeeding when
        // bypassed. Drop the header before any forwarding branch (backend/direct).
        //
        // STOPGAP: redundant with upstream headroom PR #1543, which strips this
        // in the backend's `handle_openai_responses_ws` (covers OSS-direct users
        // too). Remove this line once the bundled package includes that fix.
        strip_request_header(&mut buf, "X-OpenAI-Internal-Codex-Responses-Lite");
        // Codex's WebSocket handshake goes to the backend like any request, and
        // `splice_with_codex_capture` relays the 101 and the frames. Refusing it
        // (426, 0.9.2x-0.9.65) kept Codex on HTTPS, where OpenAI answers each
        // turn slower: no prewarm, no incremental turns, a fresh TLS connection
        // per request. Through Headroom that took a 5-step task from 13.7s to
        // 18-20s (user 3319, 2026-11-18). The direct forwarder still answers
        // Codex Responses upgrades with 426 to keep its HTTP fallback.
    }

    // Ollama's placeholder key reached OpenAI once Headroom owned Codex's
    // `openai_base_url`, so every turn of an `ollama launch chatgpt` setup
    // 401'd (RUST-T6). Relay it to Ollama uncompressed: the backend refuses
    // loopback upstreams.
    if extract_bearer(&buf).as_deref() == Some(OLLAMA_CODEX_KEY) {
        forward_direct_to_anthropic(client, buf, &upstream_base).await;
        return;
    }

    // When the pricing gate has bypassed Headroom, the Python proxy on
    // `backend_addr` is intentionally stopped. Forward direct to the provider
    // so already-running sessions stay alive while optimization is off. The
    // forwarder picks the upstream from the credential: Claude Code to its
    // configured upstream (Anthropic by default), API-key Codex to
    // api.openai.com, ChatGPT-subscription Codex to chatgpt.com's Codex
    // backend (the only place its OAuth token is valid). OpenCode's transport
    // plugin routes third-party providers (Google, custom gateways) here with
    // the real upstream in `x-headroom-base-url`, and the forwarder sends them
    // there, like Grok. They used to get 503-retry, which a watchdog give-up
    // (bypass for as long as the backend stays down) turned into an outage.
    if bypass.load(Ordering::Acquire) {
        if !is_local_backend_path {
            record_gated_bypass(&buf);
        }
        forward_direct_to_anthropic(client, buf, &upstream_base).await;
        return;
    }

    // Claude-only bypass: the pricing gate paused Claude optimization but Codex
    // is still enabled, so the Python backend is kept alive for Codex. Forward
    // only Claude (non-Codex) traffic direct; Codex falls through to the backend
    // below. This keeps a Claude overage from pausing Codex optimization.
    // OpenCode is exempt: it runs on the user's own API keys, so a Claude
    // plan gate has nothing to do with its billing — keep it optimized.
    // !is_grok: a grok request on a non-OpenAI path must not be direct-
    // forwarded to api.anthropic.com with its xAI bearer; the backend stays
    // alive whenever grok is enabled, so falling through is always routable.
    // Local backend paths (/stats, /readyz, ...) also fall through: the backend
    // is alive here (it is serving Codex), but the direct forwarder dead-ends
    // them in its local-path 503 guard, so the dashboard lost the layers a
    // live backend was ready to serve for the whole claude-only window.
    if !is_codex
        && !is_opencode
        && !is_grok
        && !is_local_backend_path
        && claude_only_bypass.load(Ordering::Acquire)
    {
        record_gated_bypass(&buf);
        forward_direct_to_anthropic(client, buf, &upstream_base).await;
        return;
    }

    // Codex-only gate: keep Codex routed through the Python backend so it can
    // preserve the correct upstream for either ChatGPT OAuth or an API key,
    // but tell it to skip optimization for this request. The account wall
    // counts too: the Codex gate reads a signed-out user as ungated (no
    // account), which the frontend used to cover by disconnecting Codex.
    if is_codex
        && !is_opencode
        && !is_grok
        && (codex_bypass.load(Ordering::Acquire) || account_gate())
    {
        record_gated_bypass(&buf);
        stamp_headroom_bypass_header(&mut buf);
    }

    // Codex's streaming zstd frame has no decoded-size header. Count output
    // without retaining it, then forward the original compressed bytes direct
    // if the Python backend would reject them before remote compaction. Keep
    // the existing 100 MiB wire bound: this path buffers one compressed body.
    if is_codex && !is_opencode && !is_grok {
        if let Some(total) = parsed_head.as_ref().and_then(codex_zstd_body_len) {
            let probe_permit = CODEX_BODY_PROBES.acquire().await.expect("never closed");
            let head_end = find_header_end(&buf).expect("parsed request has headers") + 4;
            let buffered = buf.len().saturating_sub(head_end);
            if buffered < total {
                buf.resize(head_end + total, 0);
                if !matches!(
                    tokio::time::timeout(
                        BODY_READ_TIMEOUT,
                        client.read_exact(&mut buf[head_end + buffered..]),
                    )
                    .await,
                    Ok(Ok(_))
                ) {
                    return;
                }
            } else {
                buf.truncate(head_end + total);
            }
            let decoded_limit = MAX_CODEX_DECODED_BODY;
            let measured = tokio::task::spawn_blocking(move || {
                let over = zstd_body_exceeds_limit(&buf[head_end..], decoded_limit);
                (buf, over)
            })
            .await;
            let Ok((returned, over)) = measured else {
                return;
            };
            buf = returned;
            if over == Some(true) {
                log::info!(
                    "[proxy_intercept] Codex zstd body over backend decoded limit: wire_bytes={total} decoded_bytes>{decoded_limit}; forwarding compressed body direct"
                );
                strip_request_header(&mut buf, "x-headroom-bypass");
                forward_direct_with_body_permit(client, buf, &upstream_base, probe_permit).await;
                return;
            }
            drop(probe_permit);
        }
    }

    // OpenCode / Grok honor the account wall the same way: Python stays up
    // (it owns their upstream routing) but is told to pass the request
    // through untouched.
    if (is_opencode || is_grok) && account_gate() {
        record_gated_bypass(&buf);
        stamp_headroom_bypass_header(&mut buf);
    }

    // Bound concurrent backend forwards. The bypass/direct paths above return
    // before this point, so only backend-bound traffic is throttled. When the
    // permit pool is exhausted, fail fast with 503 + Retry-After instead of
    // connecting and holding another FD pair — a client that gets an immediate
    // 503 retries transparently; a hung/dropped connect kills the turn. The
    // permit is held in `_permit` until `handle` returns (through the splice).
    let Ok(_permit) = backend_inflight().clone().try_acquire_owned() else {
        if is_codex && !is_opencode && !is_grok {
            // Codex surfaces a 503 as a dropped connection, so it goes
            // unoptimized to its provider instead, the backend-down fallback.
            log::info!("[proxy_intercept] backend in-flight cap reached; forwarding Codex direct");
            if should_report_throttled(&CODEX_INFLIGHT_503_LAST_REPORTED) {
                report_inflight_cap_reached("codex");
            }
            forward_direct_to_anthropic(client, buf, &upstream_base).await;
            return;
        }
        log::info!("[proxy_intercept] backend in-flight cap reached; returning 503");
        let _ = client
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    };

    // Forward to the headroom backend.
    let backend = if backend_selected {
        TcpStream::connect(backend_addr).await.ok()
    } else {
        None
    };
    let Some(mut backend) = backend else {
        // Backend down or mid-restart (crash, gate transition, post-update
        // cold boot — which deliberately holds the bypass flags off for up to
        // 10 minutes): fall back per-request to the native provider. That now
        // includes ChatGPT-authenticated Codex, which the forwarder sends to
        // chatgpt.com's Codex backend where its OAuth token is valid. It used
        // to get a 503 here and retry until the backend returned, which on a
        // first launch (model download, a minute or more) meant the setup
        // wizard's "send a test message" produced an error in Codex while
        // Claude Code passed through unnoticed: Codex users reached savings
        // at 55-66% against ~90% for Claude Code on both platforms.
        // info, not warn: warn would ship to Sentry per request; the watchdog's
        // capture_watchdog_give_up already reports genuine down episodes.
        note_backend_reachability(false, backend_addr);
        forward_direct_to_anthropic(client, buf, &upstream_base).await;
        return;
    };
    note_backend_reachability(true, backend_addr);

    // We've committed to forwarding this request to Headroom's backend (it's
    // reachable and connected) -- i.e. it will actually be optimized, not passed
    // straight through to the provider. This is the honest "Headroom is working"
    // funnel signal: it can't fire on bypass/direct-to-provider or before the
    // backend is up (e.g. during bootstrap). Once per process; server is
    // first-write-wins so an extra send is cheap.
    //
    // `!is_local_backend_path` is load-bearing, not a tidy-up: the desktop
    // probes its own front door through this listener (`127.0.0.1:6767/readyz`;
    // `/stats` did too until RUST-86 moved it to the backend port), so
    // without the guard the app fired this beacon at itself on the first
    // successful poll after bootstrap -- landing in the same second as
    // `bootstrap_completed`, before any client was even configured, and
    // overstating the funnel step past the number of installs that finished
    // bootstrapping. Same exclusion the per-client counters above already make.
    // Note it also gates the `swap`: a local poll must not burn the one-shot.
    if !is_local_backend_path && !FIRST_OPTIMIZED_REQUEST_REPORTED.swap(true, Ordering::AcqRel) {
        crate::pricing::report_funnel_step_device_only("first_optimized_request");
    }
    if parsed_head.as_ref().is_some_and(is_prompt_request_head)
        && !FIRST_PROMPT_REQUEST_REPORTED.swap(true, Ordering::AcqRel)
    {
        crate::pricing::report_funnel_step_device_only("first_prompt_request");
    }

    // Codex GUI/IDE clients don't send a `codex-cli/` User-Agent, so the
    // backend's UA-based classifier can't tell they're Codex and treats a
    // compression timeout as a fail-closed HTTP 413 instead of taking the
    // codex fail-open path. Codex treats that 413 as a hard connection failure
    // and stops connecting. We already know by request path that this is Codex
    // traffic, so stamp `X-Client: codex` (which the backend honours over the
    // User-Agent) to keep Codex GUI and Codex CLI on the same backend path.
    if is_opencode {
        // OpenCode already self-identifies by UA, but its OpenAI-path traffic
        // would otherwise be stamped codex below; an explicit X-Client wins
        // over every downstream heuristic (backend honours it over the UA).
        stamp_client_header(&mut buf, b"X-Client: opencode\r\n");
    } else if is_codex {
        stamp_codex_client_header(&mut buf);
    }

    // Force one request per connection so every request gets the full
    // interception path above — see force_connection_close. WebSocket
    // handshakes are exempt: the upgrade needs `Connection: Upgrade`, and an
    // upgraded socket carries no further HTTP request heads to miss.
    if !request_has_header(&buf, "upgrade") {
        force_connection_close(&mut buf);
    }

    if backend.write_all(&buf).await.is_err() {
        return;
    }

    // For Codex (OpenAI) requests, sniff the backend response head so we can
    // capture the `x-codex-*` rate-limit headers that feed the usage gauge.
    // Codex always streams, so the Python backend's own capture (non-streaming
    // only) never fires for it — this proxy is the only component left in the
    // response path that sees those headers. Every other client (Claude) keeps
    // the untouched zero-copy splice.
    let upgrade = request_has_header(&buf, "upgrade");
    let relay_path = parsed_head
        .as_ref()
        .map(|head| head.path.clone())
        .unwrap_or_default();
    let activity = Arc::new(AtomicU64::new(now_epoch_millis()));
    // 0 until the backend sends its first byte, so a /readyz stall can tell a
    // backend that has not answered from an answer lost in this relay.
    let backend_activity = Arc::new(AtomicU64::new(0));
    let client = Touched {
        inner: client,
        last: Arc::clone(&activity),
    };
    let backend = Touched {
        inner: backend,
        last: Arc::clone(&backend_activity),
    };
    let req_bytes = parsed_head.as_ref().and_then(|p| p.content_length);
    let relay = async {
        if is_codex && !is_opencode && !is_grok {
            let req_path = parsed_head
                .as_ref()
                .map(|p| p.path.clone())
                .unwrap_or_default();
            let prompt = parsed_head.as_ref().is_some_and(is_prompt_request_head);
            splice_with_codex_capture(
                client,
                backend,
                &codex_slot,
                &req_path,
                req_bytes,
                prompt,
                counted,
            )
            .await;
        } else {
            // Same shape as copy_bidirectional, split so the backend->client half
            // can stamp traffic liveness for the watchdog.
            let (mut client_rd, mut client_wr) = tokio::io::split(client);
            let (backend_rd, mut backend_wr) = tokio::io::split(backend);
            let upstream = async {
                let _ = tokio::io::copy(&mut client_rd, &mut backend_wr).await;
                let _ = backend_wr.shutdown().await;
            };
            let downstream = async {
                // Local proxy paths (/stats, /readyz probes) are our own traffic;
                // a 404 there is the squatter case (RUST-87), not a client error.
                // Client reachability probes are expected noise, see
                // is_client_probe_path.
                let error_path = parsed_head
                    .as_ref()
                    .filter(|head| {
                        is_provider_api_path(&head.path)
                            && !is_local_proxy_path(&head.path)
                            && !is_client_probe_path(&head.path)
                    })
                    .map(|head| head.path.clone());
                let savings_session = parsed_head
                    .as_ref()
                    .filter(|head| client_key == "claude-code" && is_prompt_request_head(head))
                    .and_then(|_| extract_header_value(&buf, "x-claude-code-session-id"))
                    .filter(|id| is_claude_session_id(id));
                // The request is with the backend now: statusline "compressing".
                if let Some(id) = savings_session.as_deref() {
                    crate::claude_statusline::record_request(id);
                }
                // The same two kinds of noise must not hold off the idle update.
                let client_traffic = !parsed_head.as_ref().is_some_and(|head| {
                    is_local_proxy_path(&head.path) || is_client_probe_path(&head.path)
                });
                let mut stamped = ResponseSniffer::new(
                    StampReader(backend_rd, client_traffic),
                    client_key,
                    error_path,
                )
                .with_savings_session(savings_session);
                stamped.request_bytes = req_bytes;
                stamped.count_failures &= counted;
                let copied = tokio::io::copy(&mut stamped, &mut client_wr).await;
                let _ = client_wr.shutdown().await;
                copied
            };
            let relay = relay_until_response_done(upstream, downstream);
            let is_readyz = parsed_head
                .as_ref()
                .is_some_and(|head| head.path == "/readyz" || head.path.starts_with("/readyz?"));
            if !is_readyz {
                let _ = relay.await;
                return;
            }
            // The app's status probe gives up after READYZ_RELAY_STALL, so a relay
            // still running then is a failure even if it never ends. Watch it
            // without cutting it short, up to READYZ_RELAY_LIMIT.
            let relay = async {
                tokio::time::timeout(READYZ_RELAY_LIMIT, relay)
                    .await
                    .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
            };
            tokio::pin!(relay);
            let mut stalled = false;
            let copied = tokio::select! {
                copied = &mut relay => copied,
                () = tokio::time::sleep(READYZ_RELAY_STALL) => {
                    if backend_activity.load(Ordering::Relaxed) == 0 {
                        // The backend has not answered: its event loop is
                        // starved (a busy or booting runtime, RUST-NG's stalls
                        // 2026-10-10..15), which its own port shows too. Not
                        // an answer this relay lost, so neither a failure nor
                        // a relay for the share.
                        let _ = relay.await;
                        return;
                    }
                    stalled = true;
                    relay.await
                }
            };
            let socket_reset = !stalled
                && copied
                    .as_ref()
                    .err()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::ConnectionReset);
            let failure = match copied {
                _ if stalled => Some("stalled".to_string()),
                Ok(0) => Some("backend sent nothing".to_string()),
                Ok(_) => None,
                Err(e) => Some(describe_io_error(&e)),
            };
            note_readyz_relay(failure, socket_reset, head_read, accepted_at.elapsed());
        }
    };
    if upgrade {
        relay.await;
        return;
    }
    tokio::pin!(relay);
    let mut last_check = now_epoch_millis();
    let mut slept = false;
    loop {
        tokio::select! {
            () = &mut relay => return,
            () = tokio::time::sleep(RELAY_IDLE_CHECK) => {
                let now = now_epoch_millis();
                slept |= idle_check_slept(last_check, now);
                last_check = now;
                let last = activity
                    .load(Ordering::Relaxed)
                    .max(backend_activity.load(Ordering::Relaxed));
                let idle = now.saturating_sub(last);
                if u128::from(idle) >= RELAY_IDLE_LIMIT.as_millis() {
                    note_idle_relay_closed(
                        client_key,
                        &relay_path,
                        accepted_at.elapsed(),
                        backend_activity.load(Ordering::Relaxed) != 0,
                        slept,
                    );
                    return;
                }
            }
        }
    }
}

/// The in-flight cap turned a Codex request away from the backend (it went
/// direct). Before the idle-relay close existed this fired with Codex already
/// in its reconnect loop (RUST-GY); now it says the cap filled despite it.
fn report_inflight_cap_reached(client: &'static str) {
    sentry::with_scope(
        |scope| {
            scope.set_tag("relay_client", client);
            scope.set_extra(
                "idle_relays_closed_this_run",
                (IDLE_RELAYS_CLOSED.load(Ordering::Relaxed) as i64).into(),
            );
            scope.set_fingerprint(Some(&["intercept-inflight-cap-direct"]));
        },
        || {
            sentry::capture_message(
                "backend in-flight cap reached; Codex forwarded direct",
                sentry::Level::Warning,
            );
        },
    );
}

/// Splice client <-> backend while sniffing the backend's response head for
/// `x-codex-*` rate-limit headers. Only the response head is read up-front (the
/// body/SSE bytes that follow are spliced through verbatim), so streaming
/// responses are neither buffered nor delayed beyond their header block. On any
/// read error before the head completes, whatever was read is still forwarded,
/// so the response is never corrupted.
async fn splice_with_codex_capture<S: AsyncRead + AsyncWrite + Unpin>(
    client: S,
    backend: S,
    codex_slot: &CodexRateLimitSlot,
    req_path: &str,
    req_bytes: Option<usize>,
    prompt: bool,
    counted: bool,
) {
    let (client_rd, mut client_wr) = tokio::io::split(client);
    let (mut backend_rd, mut backend_wr) = tokio::io::split(backend);

    // Set once the client stops sending — EOF or error on its read half. When
    // that happens *before* the backend finishes streaming, the client walked
    // away (Codex cancels a turn with ESC) and the truncated SSE stream is the
    // consequence, not a Headroom fault. See the terminal-event check below.
    let client_gone = Arc::new(AtomicBool::new(false));

    // Set before the backend's 101 reaches the client, so its first frame
    // already finds it.
    let switched = Arc::new(AtomicBool::new(false));

    // client -> backend: opaque copy (request body / pipelined requests, or a
    // WebSocket's frames once the backend switched protocols).
    let upstream = {
        let client_gone = Arc::clone(&client_gone);
        let mut client_rd = CodexWsFrames {
            inner: client_rd,
            switched: Arc::clone(&switched),
            frames: ClientWsFrameHeaders::default(),
            counted: false,
        };
        async move {
            let _ = tokio::io::copy(&mut client_rd, &mut backend_wr).await;
            client_gone.store(true, Ordering::Relaxed);
            let _ = backend_wr.shutdown().await;
        }
    };

    // backend -> client: capture the response head, then stream the remainder.
    let downstream = async {
        // No deadline on the head: the backend sends it only after compressing
        // the request, which can take well over 10s on a long session, and the
        // copy below waits on the same stream unbounded anyway. A 10s timeout
        // here dropped the status of every slow prompt, so it was tallied as
        // `no_response` by `note_codex_prompt_outcome` (RUST-KG) and its
        // rate-limit headers were never read.
        let mut head = Vec::with_capacity(4096);
        let head_started = std::time::Instant::now();
        let read_head = read_http_headers(&mut backend_rd, &mut head).await;
        let head_failure = read_head
            .as_ref()
            .err()
            .map(|err| (err.kind(), head_started.elapsed()));

        if read_head.is_ok() {
            stamp_backend_traffic(true);
            if let Some(snapshot) = parse_codex_rate_limit_headers(&head) {
                *codex_slot.lock() = Some(snapshot);
            }
            match parse_response_status(&head) {
                Some(429) => crate::usage_counters::record_429("codex"),
                Some(101)
                    if extract_header_value(&head, "upgrade")
                        .is_some_and(|value| value.eq_ignore_ascii_case("websocket")) =>
                {
                    switched.store(true, Ordering::Release);
                }
                _ => {}
            }
        }

        // Forward the head bytes we read first (full head on success, partial
        // on timeout/EOF — `read_http_headers` may also include leading body
        // bytes it over-read). The error-body peek below must never sit in
        // front of this write: it used to delay the client's status line by up
        // to 3s when the backend dallied after the head.
        if client_wr.write_all(&head).await.is_err() {
            return;
        }
        let status = parse_response_status(&head);
        let mut error_body = Vec::new();
        // On an upstream error status, peek one bounded chunk of the error
        // body for a Sentry report and forward it immediately. Codex error
        // responses are small JSON (not the SSE stream), so the streaming
        // happy path never takes this branch.
        if let Some(status) = status.filter(is_reportable_upstream_error) {
            let mut chunk = vec![0u8; MAX_ERROR_BODY];
            let n = match tokio::time::timeout(ERROR_BODY_READ_TIMEOUT, backend_rd.read(&mut chunk))
                .await
            {
                Ok(Ok(n)) => n,
                _ => 0,
            };
            chunk.truncate(n);
            if client_wr.write_all(&chunk).await.is_err() {
                return;
            }
            report_upstream_error("codex", status, req_path, req_bytes, &head, &chunk);
            if let Some(end) = find_header_end(&head) {
                error_body.extend_from_slice(&head[(end + 4).min(head.len())..]);
            }
            error_body.extend_from_slice(&chunk);
        }
        let monitor_terminal = is_codex_sse_response(&head, req_path);
        let mut streamed = CodexTerminalReader::new(backend_rd);
        if monitor_terminal {
            let body_start = find_header_end(&head)
                .map(|end| end + 4)
                .unwrap_or(head.len());
            streamed.observe(&head[body_start..]);
        }
        let copy_result = tokio::io::copy(&mut streamed, &mut client_wr).await;
        // A cancelled turn reaches here with `copy_result == Ok`: the client
        // closed first, the backend then EOF'd the stream, and our writes to the
        // half-dead socket never errored. Without the `client_gone` guard every
        // ESC produced a RUST-5N event (276 in 7 days, streamed_bytes scattered
        // from 5 KB to 140 KB — the signature of arbitrary user aborts, not a
        // buffer-boundary truncation). A client that half-closes its write side
        // while still reading will now be missed too; a canary that only fires
        // on real truncation is worth that.
        if monitor_terminal
            && copy_result.is_ok()
            && !client_gone.load(Ordering::Relaxed)
            && !streamed.saw_terminal()
            && should_report_throttled(&CODEX_STREAM_NO_TERMINAL_LAST_REPORTED)
        {
            report_codex_stream_without_terminal(req_path, copy_result.unwrap_or(0));
        }
        // Report only: a 2xx outcome never reads the body (codex_prompt_failed).
        if status.is_some_and(|s| (200..300).contains(&s)) && streamed.failed() {
            error_body = streamed.failure_body();
            // Local only (info never reaches Sentry): the one trace a provider
            // failure the canary skips leaves.
            log::info!(
                "codex stream failed in-band on {req_path}: {}",
                codex_error_summary(&error_body)
            );
        }
        let failed = match status {
            Some(status) => {
                is_failed_request_status(status)
                    || ((200..300).contains(&status) && streamed.failed())
            }
            None => !client_gone.load(Ordering::Relaxed),
        };
        if failed && counted && is_provider_api_path(req_path) {
            crate::usage_counters::record_failure(
                "codex",
                &with_unreachable_cause(codex_failure_kind(status, &error_body)),
            );
        }
        if prompt {
            note_codex_prompt_outcome(
                status,
                streamed.failed(),
                client_gone.load(Ordering::Relaxed),
                req_path,
                &error_body,
                head_failure,
            );
        }
        let _ = client_wr.shutdown().await;
    };

    relay_until_response_done(upstream, downstream).await;
}

/// Both halves of a relay, ending the client->backend one `RESPONSE_DONE_GRACE`
/// after the backend->client one finishes. Returns the latter's output.
async fn relay_until_response_done<T>(
    upstream: impl std::future::Future<Output = ()>,
    downstream: impl std::future::Future<Output = T>,
) -> T {
    tokio::pin!(upstream, downstream);
    tokio::select! {
        () = &mut upstream => downstream.await,
        out = &mut downstream => {
            let _ = tokio::time::timeout(RESPONSE_DONE_GRACE, upstream).await;
            out
        }
    }
}

/// Whether a Codex prompt failed in a way the user saw: `Some(true)` failed,
/// `Some(false)` succeeded, `None` says nothing either way. A 4xx belongs to
/// `report_upstream_error`, which reports the ones we cause (missing bearer, a
/// body we built) and drops the user's account (invalid key, plan, rate
/// limit); counting them here filed RUST-KN as a second issue for RUST-C1's
/// missing-bearer 401s. A response that never started because the client left
/// first is a cancel. A 5xx the provider wrote itself is its outage, which
/// Headroom neither caused nor can fix: RUST-KN escalated on 2026-10-04 for
/// OpenAI's `cave_upstream_unreachable` 502s and a Cloudflare 502 page. The
/// same holds for a 200 stream the provider failed in-band with one of its own
/// codes (`provider_failed_turn`, RUST-NY).
fn codex_prompt_failed(
    status: Option<u16>,
    stream_failed: bool,
    client_gone: bool,
    error_body: &[u8],
) -> Option<bool> {
    match status {
        Some(200..=299) if !stream_failed => Some(false),
        Some(200..=299)
            if provider_failed_turn(error_body) || backend_could_not_reach_provider(error_body) =>
        {
            None
        }
        Some(200..=299) => Some(true),
        Some(400..=499) => None,
        Some(_) if provider_wrote_error(error_body) => None,
        Some(_) if backend_could_not_reach_provider(error_body) => None,
        Some(_) => Some(true),
        None if client_gone => None,
        None => Some(true),
    }
}

/// Whether an error body came from the provider rather than from Headroom: its
/// JSON error object, or any non-JSON page. Headroom's own 5xx are the
/// intercept's empty bodies, the backend's error objects (`HEADROOM_ERROR_IDS`)
/// and a bare framework 500, and stay counted, as does a `{` the bounded peek
/// cut short and the backend's own stream errors: an `event: error` SSE frame
/// on a 502 (the residual-CCR fail-closed; a `connection_error` one is
/// `backend_could_not_reach_provider`'s), chunked behind a size line, so never
/// JSON. Anything else non-JSON was written past the backend.
fn provider_wrote_error(body: &[u8]) -> bool {
    let body = body.trim_ascii();
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(json) => json.get("error").is_some_and(|err| {
            err.is_object()
                && !["type", "code"].iter().any(|key| {
                    err.get(*key)
                        .and_then(|id| id.as_str())
                        .is_some_and(|id| HEADROOM_ERROR_IDS.contains(&id))
                })
        }),
        Err(_) => {
            !body.is_empty()
                && !body.starts_with(b"{")
                && body != b"Internal Server Error"
                && !body
                    .windows(BACKEND_SSE_ERROR.len())
                    .any(|w| w == BACKEND_SSE_ERROR)
        }
    }
}

/// The backend's streaming error frame, chunked by uvicorn so never JSON.
const BACKEND_SSE_ERROR: &[u8] = b"event: error\ndata: ";

/// Whether a 200 stream's failure (`CodexTerminalReader::failure_body`) is the
/// provider's verdict on the turn: an OpenAI error code from
/// `response.failed`'s `response.error`, or from its in-band `error` event
/// (`{"type":"error","error":{"type":"server_error","code":"request_timeout"}}`,
/// openai/codex#51886). RUST-NY: 46 hosts on every release from 0.9.27 to
/// 0.9.36 hit ten failed streams in a row from the same minute (2026-10-07
/// 21:06 UTC), OpenAI's Codex incident day. The backend's own frames
/// (`api_error`, the residual-CCR one) carry no code, and `invalid_prompt`
/// could be a body we built, so those keep counting. OpenAI's codeless
/// `service_unavailable_error` ("Unable to verify model access right now",
/// RUST-V3) is a type the backend never writes, so it is the provider's too.
fn provider_failed_turn(body: &[u8]) -> bool {
    /// The codes Codex itself classifies (codex-api `responses_error.rs`) as
    /// overload, rate limit, quota, context window or content policy, plus
    /// OpenAI's generic `server_error` and the backend's stream `request_timeout`.
    const PROVIDER_CODES: &[&str] = &[
        "server_error",
        "server_is_overloaded",
        "slow_down",
        "rate_limit_exceeded",
        "request_timeout",
        "insufficient_quota",
        "credit_balance_exhausted",
        "organization_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "usage_not_included",
        "context_length_exceeded",
        "cyber_policy",
        "bio_policy",
        "misalignment_policy_violation",
    ];
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|json| {
        json["error"]["code"]
            .as_str()
            .or(json["code"].as_str())
            .is_some_and(|code| PROVIDER_CODES.contains(&code))
            || json["error"]["type"] == "service_unavailable_error"
    })
}

/// The backend could not reach the provider at all: wheel 0.39.0's
/// `connection_error`, on its passthrough JSON 502 or its streaming
/// `event: error` frame, for any httpx transport failure (DNS, refused or
/// reset connections, timeouts). That is the user's network, not Headroom, so
/// it neither counts toward a failing run nor breaks one (Garm, 2026-10-06;
/// RUST-KN's 151/163/187-byte bodies were all this). A TLS-intercepting proxy
/// is the exception: it fails only Headroom's own trust store, so it counts.
fn backend_could_not_reach_provider(body: &[u8]) -> bool {
    error_body_json(body).is_some_and(|v| v["error"]["type"] == "connection_error")
        && !is_tls_interception_error(body)
}

/// An error body's JSON: the body itself, or the `data:` line of the backend's
/// `event: error` SSE frame.
fn error_body_json(body: &[u8]) -> Option<serde_json::Value> {
    let body = body.trim_ascii();
    let json = match body
        .windows(BACKEND_SSE_ERROR.len())
        .position(|w| w == BACKEND_SSE_ERROR)
    {
        Some(at) => body[at + BACKEND_SSE_ERROR.len()..]
            .split(|&b| b == b'\n')
            .next()
            .unwrap_or_default(),
        None => body,
    };
    serde_json::from_slice(json).ok()
}

/// The `HEADROOM_ERROR_IDS` entry a backend error body carries, `code` before
/// `type`: since 0.40.0 the `code` is the public vocabulary
/// (`upstream_protocol_error` = the connection broke mid-reply,
/// `upstream_unreachable`/`upstream_timeout` = never reached, `internal_error`
/// = ours) while the Anthropic `type` folds those into two values.
fn backend_error_code(body: &[u8]) -> Option<&'static str> {
    let json = error_body_json(body)?;
    ["code", "type"].iter().find_map(|key| {
        let id = json["error"][*key].as_str()?;
        HEADROOM_ERROR_IDS
            .iter()
            .copied()
            .find(|known| *known == id)
    })
}

/// The `type`/`code` of every 5xx error object the backend writes on the
/// Responses and passthrough paths (wheel `handlers/openai.py`; since 0.40.0's
/// #3851 the codes come from `public_errors`, whose `internal_error` replaced
/// `backend_error`), plus the `shutdown` 503 a retry backoff gets when the
/// backend stops (`_shutdown_retry_response`), which read as `503:provider`.
const HEADROOM_ERROR_IDS: &[&str] = &[
    "proxy_error",
    "backend_error",
    "connection_error",
    "upstream_protocol_error",
    "upstream_unreachable",
    "upstream_timeout",
    "upstream_tls_error",
    "internal_error",
    "shutdown",
];

/// Report a Codex user who cannot get any prompt through. Codex retries a 5xx
/// or a dropped stream on its own and, once that budget is spent, shows a bare
/// "System error" in the ChatGPT app. Each of those classes stays out of Sentry
/// per request on purpose (5xx is provider noise, see `report_upstream_error`;
/// an in-band `response.failed` rides a 200), which left a user whose every
/// prompt failed with no trace at all (user 3277, 2026-09-29: one RUST-KC,
/// then nothing). An unbroken run is the signal: report once when the run
/// reaches the threshold, and the next success re-arms it.
///
/// `head_failure` is how the backend dropped a `no_response` prompt and after
/// how long: an instant `UnexpectedEof` is the backend closing it, a reset
/// after a long wait is a stalled backend the watchdog killed (RUST-KG's
/// first post-fix event came from a Windows host whose feed pulls through
/// 6767 were failing at the same time, the RUST-86 stall shape).
fn note_codex_prompt_outcome(
    status: Option<u16>,
    stream_failed: bool,
    client_gone: bool,
    req_path: &str,
    error_body: &[u8],
    head_failure: Option<(std::io::ErrorKind, Duration)>,
) {
    match codex_prompt_failed(status, stream_failed, client_gone, error_body) {
        None => return,
        Some(false) => {
            CODEX_PROMPT_FAILURE_STREAK.store(0, Ordering::Relaxed);
            return;
        }
        Some(true) => {}
    }
    if CODEX_PROMPT_FAILURE_STREAK.fetch_add(1, Ordering::AcqRel) + 1
        != CODEX_FAILURE_STREAK_REPORT_AT
    {
        return;
    }
    let kind = match status {
        None => "no_response",
        Some(200..=299) => "stream_error",
        Some(_) => "status",
    };
    let [err_type, err_code] = codex_error_class(error_body);
    // Starlette's plain-text 500 is an exception the backend's handler did not
    // catch (RUST-R7). uvicorn logs its traceback to stderr, which only the
    // spawn's capture in the runtime logs dir holds, not `proxy-<port>.log`.
    let bare_500 = status == Some(500) && error_body == b"Internal Server Error";
    let backend_traceback = bare_500
        .then(|| {
            let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(
                &crate::storage::app_data_dir(),
            );
            crate::tool_manager::newest_proxy_log_path(&runtime.logs_dir())
                .and_then(|log| crate::log_text_since(&log, 0))
                .as_deref()
                .and_then(newest_traceback)
        })
        .flatten();
    let fingerprint =
        codex_failure_fingerprint(kind, &err_type, &err_code, backend_traceback.as_deref());
    let class = match fingerprint.get(4) {
        Some(exception) => format!("{kind}, {exception}"),
        None if err_type == "-" && err_code == "-" => kind.to_string(),
        None => format!("{kind}, {err_type}/{err_code}"),
    };
    sentry::with_scope(
        |scope| {
            scope.set_tag("codex_failure_kind", kind);
            if let Some(status) = status {
                scope.set_tag("upstream_status", status);
            }
            scope.set_tag("upstream_request_path", req_path);
            if bare_500 {
                // Under a key already in the project's safeFields: sent as
                // `backend_traceback`, the server scrubber turned every 0.9.69
                // event into [Filtered]. `newest_traceback` keeps only file
                // basenames, functions and the exception class, so nothing
                // here needs the scrubber.
                scope.set_extra(
                    "stderr_tail_redacted",
                    backend_traceback
                        .as_deref()
                        .unwrap_or("no traceback in proxy log")
                        .into(),
                );
            }
            if !error_body.is_empty() {
                scope.set_tag("upstream_error_shape", codex_error_shape_tag(error_body));
                scope.set_extra("error_body", codex_error_summary(error_body).into());
            }
            if let Some(message) = (kind == "stream_error")
                .then(|| codex_inband_message(error_body))
                .flatten()
            {
                scope.set_extra("error_message", message.into());
            }
            if let Some((err_kind, waited)) = head_failure {
                scope.set_extra("head_error", format!("{err_kind:?}").into());
                scope.set_extra("head_wait_ms", (waited.as_millis() as u64).into());
            }
            scope.set_fingerprint(Some(&fingerprint));
        },
        || {
            sentry::capture_message(
                &format!(
                    "Codex prompts failing: {CODEX_FAILURE_STREAK_REPORT_AT} in a row ({class})"
                ),
                sentry::Level::Warning,
            );
        },
    );
}

/// Sentry key for a failing-Codex streak. A bare 500's uncaught exception
/// class joins it, so each wheel bug files apart: RUST-R7 held them all, and
/// fixing one could never resolve it. Every other streak keeps its old key.
fn codex_failure_fingerprint<'a>(
    kind: &'a str,
    err_type: &'a str,
    err_code: &'a str,
    traceback: Option<&'a str>,
) -> Vec<&'a str> {
    let mut key = vec!["codex-prompts-failing", kind, err_type, err_code];
    // `newest_traceback` ends its block with the exception class.
    key.extend(traceback.and_then(|t| t.lines().last()));
    key
}

/// Extract filenames, frame locations and the exception class. Python can
/// include request data in exception messages and source excerpts.
fn newest_traceback(log: &str) -> Option<String> {
    const HEADER: &str = "Traceback (most recent call last):";
    let lines: Vec<_> = log.lines().collect();
    let from = lines
        .iter()
        .rposition(|line| line.trim().trim_start_matches("| ") == HEADER)?;
    let mut block = String::from(HEADER);
    for &line in &lines[from + 1..] {
        let line = line.trim_start().strip_prefix("| ").unwrap_or(line);
        if let Some(frame) = traceback_frame(line) {
            block.push('\n');
            block.push_str(&frame);
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let name = line.split_once(':').map_or(line, |(name, _)| name);
        if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            && name.chars().any(|c| c.is_ascii_lowercase())
        {
            block.push('\n');
            block.push_str(name);
            return Some(crate::tail_bytes_for_sentry(&block, 4096));
        }
        break;
    }
    None
}

fn traceback_frame(line: &str) -> Option<String> {
    let (path, location) = line.strip_prefix("  File \"")?.split_once("\", line ")?;
    let (number, function) = location.split_once(", in ")?;
    let file = path.rsplit(['/', '\\']).next()?;
    if file.is_empty()
        || !file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.<>-".contains(&b))
        || number.parse::<u32>().is_err()
        || function.is_empty()
        || !function
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.<>".contains(&b))
    {
        return None;
    }
    Some(format!("  File \"{file}\", line {number}, in {function}"))
}

/// A status the user saw as a failed request, for the per-day
/// `failed_requests` counter: any 4xx or 5xx but a 429, which has its own.
/// Nothing is excused here (unlike `codex_prompt_failed`); headroom-web
/// separates provider outages from Headroom bugs by comparing versions.
fn is_failed_request_status(status: u16) -> bool {
    status >= 400 && status != 429
}

/// `failure_kinds` kind for a failed response: its status, plus the content-free
/// label of a known Anthropic error ("400:prompt_too_long"). Sentry keeps one
/// warning per host per day, so a stuck host's mail could only say "400 x262"
/// (users 3312 and 4543, 2026-10-19, ~29% of their Claude Code requests).
/// A 5xx also says who wrote it: the backend's own code
/// ("502:upstream_protocol_error"), "provider", or bare for the intercept's
/// empty one, since Sentry keeps no 5xx and user 3400's 2,366 bare 502s on
/// 2026-10-19 could have been any of them.
fn failure_kind(status: u16, body: &[u8]) -> String {
    let origin =
        || backend_error_code(body).or_else(|| provider_wrote_error(body).then_some("provider"));
    match anthropic_error_shape(body).or_else(|| (status >= 500).then(origin).flatten()) {
        Some(label) => format!("{status}:{label}"),
        None => status.to_string(),
    }
}

/// `failure_kinds` key for a failed Codex request: a 2xx failed in-band, no
/// status is a dropped response, a 5xx says who wrote it (`failure_kind`).
fn codex_failure_kind(status: Option<u16>, body: &[u8]) -> String {
    match status {
        Some(status) if (200..300).contains(&status) => "stream".into(),
        Some(status) if status >= 500 => failure_kind(status, body),
        Some(status) => status.to_string(),
        None => "dropped".into(),
    }
}

/// `kind` plus the cause the backend logged when it is `upstream_unreachable`,
/// a code the wheel gives httpx's PoolTimeout (its own connection pool ran
/// dry: ours) and every connect failure (the user's network) alike. Only the
/// wheel log tells them apart, so four stuck-host mails in a row (2026-10-26..29,
/// users 895 and 2457) ended at "ask for proxy-6768.log".
fn with_unreachable_cause(kind: String) -> String {
    if !kind.ends_with(":upstream_unreachable") {
        return kind;
    }
    let log = crate::client_adapters::home_dir()
        .join(".headroom")
        .join("logs")
        .join(format!("proxy-{}.log", crate::backend_port::get()));
    let cause = POOL_TIMEOUTS.observe(|| {
        let from = std::fs::metadata(&log).map_or(0, |m| m.len().saturating_sub(64 * 1024));
        crate::log_text_since(&log, from)
    });
    format!("{kind}:{cause}")
}

static POOL_TIMEOUTS: PoolTimeoutLog = PoolTimeoutLog::new();

pub(crate) fn pool_timeout_count() -> u64 {
    POOL_TIMEOUTS.count.load(Ordering::Relaxed)
}

struct PoolTimeoutLog {
    last_line: parking_lot::Mutex<Option<String>>,
    count: AtomicU64,
}

impl PoolTimeoutLog {
    const fn new() -> Self {
        Self {
            last_line: parking_lot::Mutex::new(None),
            count: AtomicU64::new(0),
        }
    }

    fn observe(&self, read_tail: impl FnOnce() -> Option<String>) -> &'static str {
        // Keep the tail read in order with the previous observation. The
        // watchdog reads the count independently of this disk I/O.
        let mut last_line = self.last_line.lock();
        let tail = read_tail();
        let Some((line, cause)) = tail.as_deref().and_then(latest_unreachable_cause) else {
            return "unlogged";
        };
        // The newest line can belong to another request. A single logged
        // timeout must not earn a watchdog strike for every 502 that sees it.
        if cause == "pool_timeout" && last_line.as_deref() != Some(line) {
            *last_line = Some(line.to_owned());
            self.count.fetch_add(1, Ordering::Relaxed);
        }
        cause
    }
}

/// The cause on the newest connect-failure line of a wheel log tail: the
/// streaming and passthrough handlers' and the buffered path's `Request
/// failed`. httpx's timeouts carry no message: the sites that log a repr name
/// the class, the passthrough and retry sites' `{e}` leaves the line ending at
/// its colon, a pool or connect timeout this cannot tell apart ("timeout").
/// shortcut: the newest line can be a concurrent request's; fine for a
/// per-day tally, read the log itself before acting on a single failure.
fn latest_unreachable_cause(log_tail: &str) -> Option<(&str, &'static str)> {
    const LINES: &[&str] = &[
        "Connection error to upstream API",
        "failed before upstream response",
        "Request failed",
    ];
    const CAUSES: &[(&str, &str)] = &[
        ("PoolTimeout", "pool_timeout"),
        ("ConnectTimeout", "connect_timeout"),
        ("timed out", "connect_timeout"),
        ("nodename nor servname", "dns"),
        ("Name or service not known", "dns"),
        ("name resolution", "dns"),
        ("getaddrinfo failed", "dns"),
        ("refused", "refused"),
        ("reset", "reset"),
        ("forcibly closed", "reset"),
    ];
    let line = log_tail
        .lines()
        .rev()
        .find(|line| LINES.iter().any(|marker| line.contains(marker)))?;
    let cause = CAUSES
        .iter()
        .find(|(needle, _)| line.contains(needle))
        .map_or_else(
            || {
                if line.trim_end().ends_with(':') {
                    "timeout"
                } else {
                    "other"
                }
            },
            |(_, cause)| cause,
        );
    Some((line, cause))
}

/// Bound on the error-body slice we peek for a Sentry report (and forward).
const MAX_ERROR_BODY: usize = 8192;
const ERROR_BODY_READ_TIMEOUT: Duration = Duration::from_secs(3);

fn is_codex_sse_response(head: &[u8], req_path: &str) -> bool {
    req_path.starts_with("/v1/responses")
        && parse_response_status(head).is_some_and(|status| (200..300).contains(&status))
        && extract_header_value(head, "content-type")
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        && extract_header_value(head, "content-encoding").is_none()
}

fn report_codex_stream_without_terminal(req_path: &str, streamed_bytes: u64) {
    sentry::with_scope(
        |scope| {
            scope.set_tag("codex_reconnect_cause", "stream_ended_without_terminal");
            scope.set_tag("codex_request_path", req_path);
            scope.set_tag("codex_transport", "http_sse");
            scope.set_extra("streamed_bytes", (streamed_bytes as i64).into());
            scope.set_fingerprint(Some(&[
                "codex-reconnecting",
                "stream-ended-without-terminal",
            ]));
        },
        || {
            sentry::capture_message(
                "Codex response stream ended without a terminal event",
                sentry::Level::Warning,
            );
        },
    );
}

/// Parse the status code from an HTTP response head's status line
/// (`HTTP/1.1 400 Bad Request` -> `400`).
fn parse_response_status(head: &[u8]) -> Option<u16> {
    // Status line only: `head` may carry over-read body bytes (or, in the
    // sniffer, a partial header) ending mid-character.
    let end = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    let first = std::str::from_utf8(&head[..end]).ok()?;
    first.split_whitespace().nth(1)?.parse().ok()
}

/// Whether an upstream status is worth peeking the error body for a possible
/// Sentry event. 429 (rate limit) is routine and excluded outright, as is 402:
/// the provider's billing state (no credits, no payment method) is a property
/// of the user's account, never of the request we built, and no release of
/// ours changes it (RUST-CP: opencode 402 on /v1/chat/completions). 401 gets
/// the peek but is only reported when the body says NO auth header was sent at
/// all (a setup bug on our side: the 2026-09-03 Windows case, where a Codex
/// provider block written before `codex login` omitted `requires_openai_auth`
/// and every request 401'd invisibly) -- an invalid/expired key 401 stays
/// unreported (RUST-46), see [`report_upstream_error`].
fn is_reportable_upstream_error(status: &u16) -> bool {
    *status >= 400 && !matches!(status, 402 | 429)
}

fn is_transient_upstream_status(status: u16) -> bool {
    status == 408 || (500..600).contains(&status)
}

/// True when a 401 body says the request carried no credentials at all. That
/// means the CLIENT attached nothing -- a configuration bug we likely caused --
/// as opposed to an invalid or expired key, which only the user can fix.
/// Matches the providers' static message strings via the structural
/// `error.message` field; no free text is kept:
/// - OpenAI: "Missing bearer or basic authentication in header"
/// - Anthropic: "Could not resolve authentication method. Expected either
///   x-api-key or authorization header to be provided."
fn is_missing_auth_error(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let err = json.get("error").unwrap_or(&json);
    err.get("message")
        .and_then(|v| v.as_str())
        .map(|m| m.to_ascii_lowercase())
        .is_some_and(|m| {
            m.contains("missing bearer") || m.contains("could not resolve authentication")
        })
}

/// Report an upstream error to Sentry with the client, status, request path and
/// a structural summary of the error body (never the raw body: provider 400s
/// frequently echo request fields, so raw attachment would leak prompt
/// fragments into Sentry). `client` is one of the `client_key` values
/// ("claude-code", "codex", "opencode", "grok-build").
fn report_upstream_error(
    client: &'static str,
    status: u16,
    req_path: &str,
    // The request's declared Content-Length, so a body-limit 413 says how big
    // the request was (RUST-WR: a huge conversation or a pruning gap).
    req_bytes: Option<usize>,
    head: &[u8],
    chunk: &[u8],
) {
    let head_body = find_header_end(head)
        .map(|e| &head[(e + 4).min(head.len())..])
        .unwrap_or(&[]);
    let mut body: Vec<u8> = Vec::with_capacity(head_body.len() + chunk.len());
    body.extend_from_slice(head_body);
    body.extend_from_slice(chunk);
    let snippet = codex_error_summary(&body);
    let path = req_path.to_string();
    // The raw body stays on-device: the local log keeps full debugging detail
    // (provider 400s often quote request fields, so only the structural summary
    // above may leave the machine via Sentry). The "<client> upstream error"
    // prefix is what the logging.rs bridge skip rule keys on (RUST-5Q) -- the
    // explicit capture below is the only Sentry path.
    let raw_snippet: String = String::from_utf8_lossy(&body).chars().take(2000).collect();
    log::warn!("{client} upstream error {status} on {path}: {raw_snippet}");
    if is_headroom_body_limit_error(&body) {
        report_headroom_body_limit(client, "backend", status, req_bytes);
        return;
    }
    // Upstream 5xx is a provider-side transient (502/503/504/500 proxy_error)
    // that Headroom neither caused nor can fix, and so is a 408 (RUST-KM:
    // Anthropic `timeout_error`), which the SDKs retry just like a 5xx. Capturing every one just burns
    // Sentry quota (RUST-46/4G/4T were all this). Keep full detail in the local
    // log::warn! above; only forward non-5xx classes (4xx auth/challenge, novel
    // statuses) that can indicate an actionable request-construction bug.
    // Except the backend's own 502 for a certificate it cannot verify: that is
    // the user's network (TLS inspection), fixable on our side (OS trust store,
    // CA bundle env) and it churned a Windows 11 user on 2026-09-14 as "does
    // not work" because nothing surfaced it. Remembered for the dashboard hint
    // and captured under its own fingerprint so the fleet count is visible.
    let tls_interception = is_tls_interception_error(&body);
    if tls_interception {
        UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(now_epoch_secs(), Ordering::Relaxed);
    }
    if is_transient_upstream_status(status) && !tls_interception {
        return;
    }
    // A geo-block is a property of where the user is, not of anything we sent:
    // OpenAI refuses the request before it is ever evaluated, and no release we
    // ship can change the outcome. Same reasoning that already excludes 401 and
    // 429 above, applied one level deeper because the status alone does not say
    // it -- a 403 can also be an org-verification challenge, which IS
    // actionable, so the body's `code` is what splits them. RUST-4H collected
    // 139 of these from hosts in unsupported regions. Anthropic's edge does the
    // same for claude-code. The raw body still reaches the local log::warn! above.
    if is_geo_blocked_codex_error(&body)
        || (client == "claude-code" && is_geo_blocked_anthropic_error(&body))
        || (client == "opencode" && is_geo_blocked_opencode_error(&body))
        || is_quota_exhausted_error(&body)
    {
        return;
    }
    // xAI's cli-chat-proxy answers an outdated Grok CLI 426 ("Your Grok CLI
    // version ... is outdated"), and the CLI shows that line itself; only
    // `grok update` fixes it (RUST-WS). OpenCode Zen does the same for an
    // opencode below its version floor (`UpgradeRequired`, RUST-MG).
    if status == 426
        && (client == "grok-build" || (client == "opencode" && is_outdated_opencode_error(&body)))
    {
        return;
    }
    // 401 splits on the body, like the geo-block above: "Missing bearer" means
    // the client sent NO credentials -- a setup bug (ours to fix, and worth an
    // issue: the 2026-09-03 flagless-provider-block loop was invisible in
    // Sentry precisely because 401 was excluded wholesale). Any other 401 is an
    // invalid/expired key, which is the user's to fix (RUST-46 noise).
    if status == 401 && !is_missing_auth_error(&body) {
        return;
    }
    // Provider size caps refuse the body the client built; a Headroom release
    // cannot raise them. The backend's own cap was classified and reported
    // above. Keep reporting a backend 413 when its OWN compression failed.
    // RUST-55 (codex), RUST-F7 (claude-code) and RUST-K6 (opencode) were
    // provider caps, one hand-archived issue per client.
    if status == 413 && !is_compression_refused_error(&body) {
        return;
    }
    // A 404 on the backend's own CCR retrieve route never came from a
    // provider: the entry outlived the wheel's CCR TTL, or the in-memory store
    // was lost to a backend restart. The model gets the miss in its tool
    // result and nothing on our side brings the entry back. Half of RUST-BS
    // (100 events, 45 hosts in a week) was this, filed as "upstream error".
    if status == 404 && is_ccr_retrieve_path(&path) {
        return;
    }
    // Codex sent no bearer: the flagless provider block. Repair it now (own
    // thread: this runs on the forwarding task) rather than within the hour;
    // the user is failing every prompt until it lands. Before the Sentry
    // throttle so a retry storm still gets exactly one repair per interval.
    // The slot is claimed HERE, on this task, because it is a bare mutex:
    // spawning first and throttling inside the thread cost one OS thread per
    // 401, and in this state every prompt 401s and Codex retries.
    if status == 401
        && client == "codex"
        && crate::client_adapters::claim_codex_missing_bearer_slot()
    {
        std::thread::spawn(|| {
            if crate::client_adapters::repair_codex_missing_bearer_now() {
                log::info!("codex missing-bearer 401: provider block repaired");
            }
        });
    }
    // After the drop filters, so a discarded class never claims the slot of a
    // reportable one; before the capture, so a retry loop costs one event per
    // interval instead of one per request (RUST-BT).
    if !should_report_upstream_error(client, status) {
        return;
    }
    // No bearer although config.toml already carries `requires_openai_auth`:
    // Codex reads its config when it starts, so this is a Codex process from
    // before the block was fixed (RUST-C1's only post-0.9.28 event came 66s
    // after the same host's 0.9.26 one). Restarting Codex fixes it and no
    // release of ours does. A flagless block that the repair above rewrote
    // before this check still reaches Sentry, as that repair's own report.
    // After the throttle, so a retry loop reads config.toml once per interval.
    if status == 401
        && client == "codex"
        && crate::client_adapters::codex_provider_block_matches().unwrap_or(false)
    {
        log::info!(
            "codex 401 without a bearer while config.toml asks for one: \
             this Codex process predates the config; restart Codex"
        );
        return;
    }
    let fingerprint = upstream_error_fingerprint(client, status, tls_interception, &body);
    // Tags, not extras: an extra can only be read one event at a time, so the
    // shape RUST-4V's 578 events shared was never visible from the issue view.
    // All values are bounded and content-free, so they stay aggregatable.
    // Anthropic's tool-search 400s stream as SSE (event: error\ndata: {...}), so
    // codex_error_shape_tag's JSON parse yields "non-json" and the RUST-BT bucket
    // ("claude-code 400 on /v1/messages?beta=true") can't tell a tool_reference
    // 400 from any other. Classify by signature first so we can measure what the
    // ENABLE_TOOL_SEARCH rollout is actually costing (the tag value is a fixed
    // classification string, never the tool name).
    let shape = if tls_interception {
        "tls_interception".to_string()
    } else {
        anthropic_error_shape(&body)
            .map(str::to_string)
            .unwrap_or_else(|| codex_error_shape_tag(&body))
    };
    let content_type = response_content_type(head);
    // Default vs user-configured Anthropic upstream, never the URL itself. A
    // relay that lacks a route answers with a bare 405 (RUST-C4: 64 empty-body
    // 405s on /v1/messages/count_tokens from two hosts) and nothing on the
    // event said whether api.anthropic.com or the user's relay sent it.
    let upstream_base = if crate::upstream_override::get()
        .configured_upstream()
        .is_some()
    {
        "custom"
    } else {
        "default"
    };
    sentry::with_scope(
        |scope| {
            scope.set_tag("upstream_client", client);
            scope.set_tag("upstream_status", status);
            scope.set_tag("upstream_request_path", &path);
            scope.set_tag("upstream_error_shape", &shape);
            scope.set_tag("upstream_base", upstream_base);
            if let Some(content_type) = content_type.as_deref() {
                scope.set_tag("upstream_response_content_type", content_type);
            }
            scope.set_extra("error_body", snippet.clone().into());
            let fingerprint: Vec<&str> = fingerprint.iter().map(String::as_str).collect();
            scope.set_fingerprint(Some(&fingerprint));
        },
        || {
            sentry::capture_message(
                &format!("{client} upstream error {status} on {path}"),
                sentry::Level::Warning,
            );
        },
    );
}

/// Group by client and status so each upstream failure class is its own
/// Sentry issue. Without an explicit fingerprint, Sentry parameterizes the
/// message and collapses 401 noise, 403 challenges and real 502/503
/// connection errors into one un-triageable bucket that regresses the moment
/// any sibling status reappears (RUST-46). Codex keeps its historical
/// fingerprint so existing issues and their triage state carry over.
fn upstream_error_fingerprint(
    client: &str,
    status: u16,
    tls_interception: bool,
    body: &[u8],
) -> Vec<String> {
    if tls_interception {
        return vec!["upstream-tls-interception".into(), client.into()];
    }
    if client == "codex" {
        return vec!["codex-upstream-error".into(), status.to_string()];
    }
    let mut fingerprint = vec!["upstream-error".into(), client.into(), status.to_string()];
    // A 403's body class says whose refusal it is (Zen's FreeTierError, a
    // gateway's provider_permission_denied, GitHub's org policy); one bucket
    // for all of them made RUST-G5 a grab-bag any new provider re-escalated.
    if status == 403 {
        fingerprint.extend(codex_error_class(body));
    }
    fingerprint
}

/// True when an upstream error body carries OpenAI's unsupported-region code.
/// Only the structural `code` field is read; no free text is inspected or kept.
fn is_geo_blocked_codex_error(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let err = json.get("error").unwrap_or(&json);
    err.get("code").and_then(|v| v.as_str()) == Some("unsupported_country_region_territory")
}

/// True when Anthropic refused a request for the country it came from: its edge
/// answers with `error.type` `forbidden` ("Request not allowed"), a type the API
/// reference never lists. RUST-TN (Hong Kong) and RUST-C5's two `forbidden`
/// events (Russia) were all this. Account refusals are `permission_error` and
/// stay reported.
fn is_geo_blocked_anthropic_error(body: &[u8]) -> bool {
    error_body_json(body).is_some_and(|v| v["error"]["type"] == "forbidden")
}

/// True when OpenCode Zen refused the request for the user's region: a 403
/// whose top-level `type` is `RegionError` (RUST-TS, 4 hosts in 4 days).
fn is_geo_blocked_opencode_error(body: &[u8]) -> bool {
    codex_error_class(body)[0] == "RegionError"
}

/// True when the body says the user's provider account is out of quota or
/// credit: the billing state 402 is skipped for, sent under another status
/// (RUST-YA: an OpenAI-compatible provider answered opencode 433).
fn is_quota_exhausted_error(body: &[u8]) -> bool {
    matches!(
        codex_error_class(body)[1].as_str(),
        "insufficient_quota" | "credit_balance_exhausted"
    )
}

/// True when OpenCode Zen refused an opencode older than its version floor:
/// a 426 whose top-level `type` is `UpgradeRequired`. Only updating opencode
/// fixes it.
fn is_outdated_opencode_error(body: &[u8]) -> bool {
    error_body_json(body).is_some_and(|v| v["type"] == "UpgradeRequired")
}

/// True when a 413 is the backend refusing to forward after its own compression
/// failed (`compression_refused`, handlers/openai.py) rather than a size cap on
/// the client's body. Substring match: FastAPI nests it under `detail`.
fn is_compression_refused_error(body: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"\"compression_refused\"";
    body.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

/// Only the proxy's own fixed error messages qualify; provider size caps stay
/// out of Sentry because changing Headroom cannot raise a provider's limit.
fn is_headroom_body_limit_error(body: &[u8]) -> bool {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = &json["error"];
    let kind = error["type"].as_str().unwrap_or_default();
    let code = &error["code"];
    let message = error["message"].as_str().unwrap_or_default();
    // Anthropic's handlers omit `code` and put the wire-size refusal in
    // `type`; OpenAI's handlers use invalid_request_error plus a code. Both
    // call the same reader and return the same fixed size-limit messages.
    (kind == "invalid_request_error"
        && (code.is_null() || code == "invalid_json")
        && message == "Invalid request body: too large")
        || (((kind == "invalid_request_error" && code == "request_too_large")
            || (kind == "request_too_large" && code.is_null()))
            && message.starts_with("Request body too large. Maximum size is ")
            && message.ends_with("MB"))
}

fn report_headroom_body_limit(
    client: &'static str,
    source: &'static str,
    status: u16,
    bytes: Option<usize>,
) {
    if !should_report_throttled(&HEADROOM_BODY_LIMIT_LAST_REPORTED) {
        return;
    }
    sentry::with_scope(
        |scope| {
            scope.set_tag("upstream_client", client);
            scope.set_tag("body_limit_source", source);
            scope.set_tag("upstream_status", status);
            if let Some(bytes) = bytes {
                scope.set_extra("request_bytes", (bytes as u64).into());
            }
            // Per source: the direct path cannot prune images, so its 413 must
            // not reopen the backend's Codex image-history fix (RUST-VZ).
            scope.set_fingerprint(Some(&["headroom-body-limit", client, source]));
        },
        || {
            sentry::capture_message(
                &format!("Headroom request body limit rejected {client} traffic"),
                sentry::Level::Warning,
            );
        },
    );
}

/// The backend's CCR retrieve route (`/v1/retrieve`, `/v1/retrieve/<hash>`,
/// `/v1/retrieve/tool_call`), which the backend answers itself.
fn is_ccr_retrieve_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path == "/v1/retrieve" || path.starts_with("/v1/retrieve/")
}

/// The response's media type with any parameters (`; charset=...`) stripped, so
/// it stays a low-cardinality tag. Distinguishes a JSON error from an HTML
/// gateway page or an SSE frame without reading a byte of the body.
fn response_content_type(head: &[u8]) -> Option<String> {
    let value = extract_header_value(head, "content-type")?;
    let media_type = value.split(';').next()?.trim().to_ascii_lowercase();
    (!media_type.is_empty()).then_some(media_type)
}

/// Reduce an upstream error body to structural fields safe for Sentry:
/// `error.type` / `error.code` / `error.param`, never free-text (the
/// `message` field and raw bodies can quote request content).
fn codex_error_summary(body: &[u8]) -> String {
    match error_body_json(body) {
        Some(json) => {
            let err = json.get("error").unwrap_or(&json);
            let field = |key: &str| err.get(key).and_then(|v| v.as_str());
            let (kind, code, param) = (field("type"), field("code"), field("param"));
            // All three absent means the body parsed but carried none of the
            // schema we know how to read, and "type=- code=- param=-" then
            // says only "something failed" -- RUST-4V collected 578 events
            // that were all exactly that string and stayed untriageable for
            // two months. Describe the shape instead, so the next one is a
            // lead rather than another tally mark.
            if kind.is_none() && code.is_none() && param.is_none() {
                let mut summary = format!(
                    "no structural error fields; shape={} ({} bytes)",
                    codex_error_body_shape(&json),
                    body.len()
                );
                if let Some(detail) = safe_detail_text(&json) {
                    summary.push_str(" detail=");
                    summary.push_str(&detail);
                }
                // `{success, error, errorType}` gateways (RUST-FD, opencode)
                // put the class in `errorType` beside a free-text `error`.
                // An identifier-shaped value is schema, like a key name.
                if let Some(kind) = json
                    .get("errorType")
                    .and_then(|v| v.as_str())
                    .filter(|v| is_safe_shape_key(v))
                {
                    summary.push_str(" errorType=");
                    summary.push_str(kind);
                }
                return summary;
            }
            format!(
                "type={} code={} param={}",
                kind.unwrap_or("-"),
                code.unwrap_or("-"),
                param.unwrap_or("-")
            )
        }
        // Truncated (peek is bounded) or non-JSON body — report size only.
        None => format!("unparseable error body ({} bytes)", body.len()),
    }
}

/// chatgpt.com's Codex backend answers 400 as `{"detail": "<sentence>"}` and
/// nothing else, so the shape alone ("object{detail}", RUST-4V: 23 hosts in
/// the week of 2026-09-14) never says what was wrong. Keep the sentence when it
/// is plainly a server-generated one: short, printable ASCII, and free of the
/// quote/bracket characters an echoed request fragment would carry. Anything
/// else is dropped, so the "no free text to Sentry" rule bends only for a
/// bounded, structure-free string.
///
/// `@` is on the blocklist with the brackets: an auth error is exactly where a
/// backend names the account it rejected, and `scrub_event` only knows how to
/// redact `$HOME` paths, so an address in here would reach Sentry verbatim.
fn safe_detail_text(json: &serde_json::Value) -> Option<String> {
    const MAX_LEN: usize = 120;
    let detail = json.get("detail")?.as_str()?.trim();
    (detail.len() <= MAX_LEN && plain_server_text(detail)).then(|| detail.to_string())
}

/// The opening words of an in-band stream failure's `message`, for the
/// `codex-prompts-failing` report. RUST-NY held the web_search compaction
/// failure ("response protection is unavailable") as a bare
/// `type=internal_error`, indistinguishable from an outage. Only a failure
/// the provider raised while serving an accepted turn is read: a 4xx
/// `message` describes the request and can quote it (`codex_error_summary`
/// never reads one). 80 chars name the failure and stop short of where
/// providers quote; `plain_server_text` drops anything that could be an echo.
fn codex_inband_message(body: &[u8]) -> Option<String> {
    let json = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let err = json.get("error").filter(|e| e.is_object()).unwrap_or(&json);
    let message: String = err
        .get("message")?
        .as_str()?
        .trim()
        .chars()
        .take(80)
        .collect();
    plain_server_text(&message).then_some(message)
}

/// Whether `text` is plainly a server-generated sentence: non-empty printable
/// ASCII without the quote, bracket or `@` characters an echoed request
/// fragment or account name would carry (see `safe_detail_text`).
fn plain_server_text(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|c| {
            c.is_ascii_graphic()
                && !matches!(
                    c,
                    '"' | '\'' | '{' | '}' | '[' | ']' | '<' | '>' | '\\' | '@'
                )
                || c == ' '
        })
}

/// `error.type` and `error.code` of an error body (or the body's own when it
/// has no `error` object), `-` when absent or not identifier-shaped. They key
/// the `codex-prompts-failing` issue, so a Headroom-caused `internal_error`
/// run is not resolved together with a provider's `server_error` outage, as
/// both were inside RUST-NY. The backend's streaming `event: error` frame too:
/// read as bare JSON, every one keyed `-/-` (RUST-R7 held a TLS-intercepted
/// `upstream_tls_error` run with a plain-text 500).
fn codex_error_class(body: &[u8]) -> [String; 2] {
    let json = error_body_json(body).unwrap_or_default();
    let err = json.get("error").filter(|e| e.is_object()).unwrap_or(&json);
    ["type", "code"].map(|key| {
        err.get(key)
            .and_then(|v| v.as_str())
            .filter(|v| is_safe_shape_key(v))
            .unwrap_or("-")
            .to_string()
    })
}

/// Content-free descriptor of an error body's JSON shape.
///
/// Key NAMES are schema; only values can quote the request, and none are read
/// here. Top-level keys of an HTTP error body are chosen by the API, not by the
/// user, so naming them cannot leak prompt content even when a 400 echoes
/// request fields. `is_safe_shape_key` is the belt-and-braces: anything that
/// does not look like an identifier is dropped rather than forwarded.
fn codex_error_body_shape(json: &serde_json::Value) -> String {
    use serde_json::Value;
    match json {
        Value::Object(map) => {
            let mut keys: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|key| is_safe_shape_key(key))
                .collect();
            keys.sort_unstable();
            keys.truncate(SHAPE_MAX_KEYS);
            format!("object{{{}}}", keys.join(","))
        }
        Value::Array(_) => "array".to_string(),
        Value::String(_) => "string".to_string(),
        Value::Number(_) => "number".to_string(),
        Value::Bool(_) => "bool".to_string(),
        Value::Null => "null".to_string(),
    }
}

/// Cap on keys named in a shape descriptor. Bounds both the message length and
/// the cardinality of the `codex_error_shape` tag built from it.
const SHAPE_MAX_KEYS: usize = 8;

/// Whether a JSON key is safe to forward as schema: a short, identifier-shaped
/// name. Rejects anything long or punctuated, which is what a key carrying
/// user content would look like.
fn is_safe_shape_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// The shape descriptor as a Sentry TAG value.
///
/// Deliberately a tag and not an extra: extras cannot be aggregated or
/// searched, so `error_body` could only ever be read one event at a time --
/// which is why RUST-4V's 578 events never revealed that they shared one
/// shape. A tag makes "which shapes are these?" a single query.
fn codex_error_shape_tag(body: &[u8]) -> String {
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(json) => codex_error_body_shape(&json),
        Err(_) if body.is_empty() => "empty".to_string(),
        Err(_) => "non-json".to_string(),
    }
}

/// Classify an Anthropic 4xx by its message's signature, so known causes stop
/// hiding inside the generic RUST-BT (400) and RUST-BS (404) buckets: 78 and 58
/// hosts in the week to 2026-10-18, every event a bare `invalid_request_error`
/// or `not_found_error`, which left stuck host 743 (59 of 161 failed) with no
/// lead. Substring match on the raw bytes because some stream as SSE (JSON
/// parse fails). Returns a fixed, content-free classification (never the
/// message, a tool name or a model id), or None when the body is not one of
/// these shapes (fall back to the codex classifier).
fn anthropic_error_shape(body: &[u8]) -> Option<&'static str> {
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        needle.len() <= haystack.len() && haystack.windows(needle.len()).any(|w| w == needle)
    }
    if contains(body, b"not_found_error") && contains(body, b"model: ") {
        Some("model_not_found")
    } else if contains(body, b"prompt is too long") {
        Some("prompt_too_long")
    } else if contains(body, b"unexpected `tool_use_id` found in `tool_result`") {
        Some("orphan_tool_result")
    } else if contains(body, b"latest assistant message cannot be modified") {
        Some("thinking_block_modified")
    } else if contains(body, b"signature` in `thinking` block") {
        Some("thinking_signature_invalid")
    } else if contains(body, b"Extra inputs are not permitted") {
        // A field the API does not accept, usually one the proxy added (0.9.39-rc.1
        // forwarded a stream-only `estimated_tokens` on thinking blocks).
        Some("extra_input_field")
    } else if contains(body, b"text content blocks must")
        || contains(body, b"cannot be set for empty text blocks")
    {
        Some("empty_text_block")
    } else if contains(body, b"blocks with cache_control") {
        Some("too_many_cache_breakpoints")
    } else if contains(body, b"image exceeds") || contains(body, b"image dimensions exceed") {
        Some("image_too_large")
    } else if contains(body, b"Could not process image") {
        Some("image_unprocessable")
    } else if contains(body, b"roles must alternate") {
        Some("roles_must_alternate")
    } else if contains(body, b"maximum allowed number of output tokens") {
        Some("max_tokens_too_large")
    } else if contains(body, b"credit balance is too low") {
        Some("credit_balance_low")
    } else if contains(body, b"not found in available tools") {
        Some("tool_reference_not_found")
    } else if contains(body, b"All tools cannot be deferred") {
        Some("all_tools_deferred")
    } else if contains(body, b"ids were found without `tool_result` blocks") {
        // A tool_use turn whose tool_results do not lead the next message
        // (Claude Code: "400 due to tool use concurrency issues"); the wheel's
        // CCR history repair produced it (HEADROOM_CCR_REPAIR_ORDER).
        Some("tool_use_without_result")
    } else {
        None
    }
}

/// The `anthropic-ratelimit-unified-*` windows Claude Code itself reads for
/// /usage and its statusline: utilization 0-1, reset in epoch seconds.
fn parse_claude_plan_usage(head: &[u8]) -> Option<ClaudePlanUsage> {
    let window = |name: &str| {
        let header = |field: &str| {
            extract_header_value(head, &format!("anthropic-ratelimit-unified-{name}-{field}"))
        };
        // Rust parses "NaN"/"inf"; serde_json writes them as null, which
        // claude-statusline.json then fails to load and is reset.
        let utilization = header("utilization")?
            .parse::<f64>()
            .ok()
            .filter(|u| u.is_finite())?;
        Some(PlanWindow {
            // To hundredths of a percent: 0.29 * 100.0 is 28.999..., which the
            // readers' truncation would show as 28.
            used_percent: (utilization * 10_000.0).round() / 100.0,
            resets_at: header("reset")?.parse().ok()?,
        })
    };
    let usage = ClaudePlanUsage {
        five_hour: window("5h"),
        seven_day: window("7d"),
    };
    (usage != ClaudePlanUsage::default()).then_some(usage)
}

/// Parse the `x-codex-*` rate-limit headers out of a raw HTTP response head
/// (status line + headers up to the blank line). Mirrors the schema in upstream
/// `headroom/subscription/codex_rate_limits.py`. Returns `None` when there is no
/// usable signal (no windows and no credits balance).
fn parse_codex_rate_limit_headers(head: &[u8]) -> Option<CodexRateLimitSnapshot> {
    // Head only: `read_http_headers` over-reads into the SSE body.
    let end = find_header_end(head).unwrap_or(head.len());
    let text = std::str::from_utf8(&head[..end]).ok()?;

    let mut headers: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break; // end of header block
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let parse_window = |prefix: &str| -> Option<CodexUsageWindow> {
        let used_percent: f64 = headers
            .get(&format!("x-codex-{prefix}-used-percent"))?
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite())?;
        let window_minutes = headers
            .get(&format!("x-codex-{prefix}-window-minutes"))
            .and_then(|v| v.parse::<i64>().ok());
        let reset_at = headers
            .get(&format!("x-codex-{prefix}-reset-at"))
            .and_then(|v| v.parse::<i64>().ok());
        Some(CodexUsageWindow {
            used_percent,
            window_label: window_minutes.map(codex_window_label),
            window_minutes,
            seconds_until_reset: reset_at.map(|r| (r - now).max(0)),
        })
    };

    let primary = parse_window("primary");
    let secondary = parse_window("secondary");
    let credits_balance = headers
        .get("x-codex-credits-balance")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let credits_unlimited = headers
        .get("x-codex-credits-unlimited")
        .map(|v| v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false);
    let limit_name = headers
        .get("x-codex-limit-name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if primary.is_none() && secondary.is_none() && credits_balance.is_none() {
        return None;
    }

    Some(CodexRateLimitSnapshot {
        limit_name,
        primary,
        secondary,
        credits_balance,
        credits_unlimited,
        captured_at: now,
    })
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Extract a single request header value (case-insensitive) from raw HTTP bytes.
/// `read_http_headers` over-reads in 4KB chunks, so `buf` can carry the start
/// of the body past the header terminator — slice to the head before UTF-8
/// validation or a multi-byte character split at the chunk boundary makes the
/// whole lookup fail (same guard as `extract_bearer`).
fn extract_header_value(buf: &[u8], name: &str) -> Option<String> {
    let head_end = find_header_end(buf).unwrap_or(buf.len());
    let text = std::str::from_utf8(&buf[..head_end]).ok()?;
    for line in text.lines() {
        if line.is_empty() {
            break; // end of header block
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case(name) {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

// Subset of the `GET /wham/usage` JSON body we map onto a snapshot. Unknown
// fields are ignored by serde.
#[derive(serde::Deserialize)]
struct UsageWindowJson {
    used_percent: Option<f64>,
    limit_window_seconds: Option<i64>,
    reset_at: Option<i64>,
}

#[derive(serde::Deserialize)]
struct UsageRateLimitJson {
    primary_window: Option<UsageWindowJson>,
    secondary_window: Option<UsageWindowJson>,
}

#[derive(serde::Deserialize)]
struct UsageCreditsJson {
    has_credits: Option<bool>,
    unlimited: Option<bool>,
    balance: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct UsagePayloadJson {
    rate_limit: Option<UsageRateLimitJson>,
    credits: Option<UsageCreditsJson>,
    rate_limit_reached_type: Option<String>,
}

fn balance_to_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn codex_window_from_usage(win: &UsageWindowJson, now: i64) -> Option<CodexUsageWindow> {
    let used_percent = win.used_percent?;
    if used_percent.is_nan() {
        return None;
    }
    // Round window seconds up to whole minutes, matching codex-rs.
    let window_minutes = win
        .limit_window_seconds
        .filter(|s| *s > 0)
        .map(|s| (s + 59) / 60);
    Some(CodexUsageWindow {
        used_percent,
        window_label: window_minutes.map(codex_window_label),
        window_minutes,
        seconds_until_reset: win.reset_at.map(|r| (r - now).max(0)),
    })
}

/// Map a parsed `GET /wham/usage` body onto a [`CodexRateLimitSnapshot`].
/// Mirrors `parse_codex_usage_payload` in upstream `codex_rate_limits.py` and
/// the header parser above. Returns `None` when there is no usable signal.
fn codex_snapshot_from_usage_payload(payload: &UsagePayloadJson) -> Option<CodexRateLimitSnapshot> {
    let now = now_epoch_secs() as i64;
    let rate_limit = payload.rate_limit.as_ref();
    let primary = rate_limit
        .and_then(|r| r.primary_window.as_ref())
        .and_then(|w| codex_window_from_usage(w, now));
    let secondary = rate_limit
        .and_then(|r| r.secondary_window.as_ref())
        .and_then(|w| codex_window_from_usage(w, now));

    let (credits_balance, credits_unlimited) = match payload.credits.as_ref() {
        Some(c) => {
            let has_credits = c.has_credits.unwrap_or(false);
            // Only surface a balance when the account has credits; a "0"
            // balance on a no-credits plan is noise to the gauge.
            let balance = if has_credits {
                c.balance
                    .as_ref()
                    .and_then(balance_to_string)
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            (balance, c.unlimited.unwrap_or(false))
        }
        None => (None, false),
    };

    let limit_name = payload
        .rate_limit_reached_type
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if primary.is_none() && secondary.is_none() && credits_balance.is_none() {
        return None;
    }

    Some(CodexRateLimitSnapshot {
        limit_name,
        primary,
        secondary,
        credits_balance,
        credits_unlimited,
        captured_at: now,
    })
}

/// GET the live Codex usage window (blocking; runs on a `spawn_blocking` thread).
fn fetch_codex_usage_snapshot(
    token: &str,
    account_id: &str,
    user_agent: &str,
) -> Option<CodexRateLimitSnapshot> {
    // proxy-ok: api.openai.com auth probe, not loopback
    let client = reqwest::blocking::Client::builder()
        .timeout(CODEX_USAGE_POLL_TIMEOUT)
        .build()
        .ok()?;
    let resp = client
        .get(CODEX_USAGE_URL)
        .bearer_auth(token)
        .header("ChatGPT-Account-Id", account_id)
        .header("User-Agent", user_agent)
        .header("Accept", "application/json")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let payload: UsagePayloadJson = resp.json().ok()?;
    codex_snapshot_from_usage_payload(&payload)
}

/// Fire-and-forget a throttled usage poll to refresh `codex_slot`.
///
/// Scoped to ChatGPT sessions by requiring both a bearer token and a
/// `ChatGPT-Account-Id` header (API-key Codex traffic carries neither), and
/// throttled to one live GET per `CODEX_USAGE_POLL_MIN_INTERVAL_SECS`.
fn maybe_spawn_codex_usage_poll(buf: &[u8], codex_slot: &CodexRateLimitSlot) {
    let Some(token) = extract_bearer(buf) else {
        return;
    };
    let Some(account_id) = extract_header_value(buf, "chatgpt-account-id") else {
        return;
    };

    let now = now_epoch_secs();
    let last = CODEX_USAGE_LAST_POLL.load(Ordering::Relaxed);
    if now.saturating_sub(last) < CODEX_USAGE_POLL_MIN_INTERVAL_SECS {
        return;
    }
    // Claim the slot; lose the race -> another connection is already polling.
    if CODEX_USAGE_LAST_POLL
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let user_agent =
        extract_header_value(buf, "user-agent").unwrap_or_else(|| "headroom-desktop".to_string());
    let slot = codex_slot.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(snapshot) = fetch_codex_usage_snapshot(&token, &account_id, &user_agent) {
            *slot.lock() = Some(snapshot);
        }
    });
}

/// Best-effort decode of one claim from the nested OpenAI auth object in a
/// Codex OAuth bearer JWT. No signature verification: callers use this only
/// to classify routing or show a local plan hint, never to grant access.
pub(crate) fn decode_codex_auth_claim(token: &str, claim: &str) -> Option<String> {
    let payload_b64 = token.split('.').nth(1)?;
    // JWT payloads are base64url without padding; tolerate either form.
    let trimmed = payload_b64.trim_end_matches('=');
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    json.get("https://api.openai.com/auth")
        .and_then(|auth| auth.get(claim))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Best-effort decode of the ChatGPT plan from a Codex OAuth bearer JWT.
fn decode_codex_plan_tier(token: &str) -> Option<CodexPlanTier> {
    decode_codex_auth_claim(token, "chatgpt_plan_type").map(|plan| CodexPlanTier::from_claim(&plan))
}

/// ChatGPT subscription OAuth and Platform API keys use different upstreams.
/// The account header is authoritative; the JWT claim covers clients that omit
/// it on a particular request.
fn request_uses_chatgpt_auth(buf: &[u8]) -> bool {
    extract_header_value(buf, "chatgpt-account-id").is_some()
        || extract_bearer(buf)
            .is_some_and(|token| decode_codex_auth_claim(&token, "chatgpt_account_id").is_some())
}

/// Window label derived from a minute count, matching upstream's
/// `CodexRateLimitWindow.window_label` (`<60` -> "Nm", else "Hh" / "HhMMm").
fn codex_window_label(window_minutes: i64) -> String {
    if window_minutes < 60 {
        return format!("{window_minutes}m");
    }
    let hours = window_minutes / 60;
    let mins = window_minutes % 60;
    if mins == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h{mins:02}m")
    }
}

static UPSTREAM_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
static LOOPBACK_UPSTREAM_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

// Connect timeout only: no overall timeout, since bypassed SSE streams
// legitimately run for minutes. Without it, a SYN-blackholed network hangs
// every bypass request until the client's own deadline.
const UPSTREAM_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The shared client for a bypass forward to `url`. Provider traffic takes
/// the same env/system proxy and OS trust store the backend's httpx does:
/// going around the proxy turned every gated request on a proxy-only network
/// into a 502. A loopback upstream override (a local LiteLLM or
/// claude-code-router) goes direct: hyper-util exempts no loopback address,
/// and a corporate proxy cannot reach the user's 127.0.0.1.
fn upstream_client(url: &str) -> &'static reqwest::Client {
    if url_is_loopback(url) {
        return LOOPBACK_UPSTREAM_CLIENT.get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
                .no_proxy()
                // roots-ok: built once, and a local gateway may serve https
                .build()
                .expect("reqwest client for loopback bypass forwarder")
        });
    }
    UPSTREAM_CLIENT.get_or_init(|| {
        // proxy-ok: direct-to-provider forwarder, not loopback
        let builder = reqwest::Client::builder().connect_timeout(UPSTREAM_CONNECT_TIMEOUT);
        // reqwest is built without its `socks` feature, so a socks env proxy
        // fails every send ("unsupported scheme"); go direct, as rc7 did.
        // ponytail: drop this once reqwest gets the `socks` feature.
        let builder = if env_proxy_for_is_socks(url) {
            builder.no_proxy() // roots-ok: provider https needs the OS trust store
        } else {
            builder
        };
        builder
            .build()
            .expect("reqwest client for bypass forwarder")
    })
}

/// True when the env proxy reqwest would pick for `url` is a socks proxy.
/// hyper-util's order: the first set of HTTPS_PROXY/https_proxy
/// (HTTP_PROXY/http_proxy for an http:// url), else ALL_PROXY/all_proxy.
/// ponytail: ignores the macOS System Settings HTTPS proxy hyper-util prefers
/// over ALL_PROXY; with a socks ALL_PROXY that pair goes direct, as rc7 did.
fn env_proxy_for_is_socks(url: &str) -> bool {
    let first = |names: [&str; 2]| names.iter().find_map(|name| std::env::var(name).ok());
    let is_http = url
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"));
    let scheme_proxy = if is_http {
        first(["HTTP_PROXY", "http_proxy"])
    } else {
        first(["HTTPS_PROXY", "https_proxy"])
    }
    .unwrap_or_default();
    let picked = if scheme_proxy.trim().is_empty() {
        first(["ALL_PROXY", "all_proxy"]).unwrap_or_default()
    } else {
        scheme_proxy
    };
    crate::tool_manager::is_socks_proxy_value(&picked)
}

/// Where direct-forwarded Claude traffic goes: the user's configured upstream
/// when there is one, else `default` (Anthropic). Read per request, because
/// the override changes without restarting this thread. The backend boots on
/// the same URL (ANTHROPIC_TARGET_API_URL) and trims a trailing `/v1` off it
/// (`_normalize_api_url`) before appending the request path, so this does too.
///
/// With no override, a key Anthropic never issued is a cc-switch relay's: the
/// backend's reconciler records the relay it captured
/// (`tool_manager::cc_switch_capture_path`), and the key goes there. None when
/// nothing is recorded, since forwarding would hand that relay's key and the
/// prompt to api.anthropic.com, where it would only earn a 401 anyway.
///
/// The reverse holds too: with a provider token stored, a request keyed only
/// with Anthropic credentials is not the override's traffic (OpenCode's native
/// anthropic provider also points here) and goes to `default`, not to GLM/Kimi.
fn claude_direct_base(default: &str, header_buf: &[u8]) -> Option<String> {
    let keys: Vec<String> = extract_bearer(header_buf)
        .into_iter()
        .chain(extract_header_value(header_buf, "x-api-key"))
        .filter(|key| !key.is_empty())
        .collect();
    let foreign_key = keys
        .iter()
        .any(|key| !key.starts_with(ANTHROPIC_CREDENTIAL_PREFIX));
    let trim = |url: &str| {
        let url = url.trim_end_matches('/');
        url.strip_suffix("/v1").unwrap_or(url).to_string()
    };
    let upstream = crate::upstream_override::get();
    if let Some(url) = upstream.configured_upstream() {
        if foreign_key || keys.is_empty() || !upstream.has_token {
            return Some(trim(url));
        }
    }
    if foreign_key {
        return crate::tool_manager::cc_switch_captured_upstream().map(|url| trim(&url));
    }
    Some(default.to_string())
}

/// A plugin-routed request's upstream: the origin OpenCode's transport plugin
/// put in `x-headroom-base-url` (the intercept stamps Grok's the same way), and
/// the provider's own path in `x-headroom-original-path` when the plugin
/// normalized it to /v1/chat/completions or /v1/responses. Takes both headers,
/// the 0.41.0 plugin's project and session-token headers, and our X-Client
/// stamp out of `buf`: they are for the backend (which strips every
/// `x-headroom-*` upstream), and the provider gets what the client would have
/// sent it without Headroom.
fn take_plugin_route(buf: &mut Vec<u8>) -> Option<(String, Option<String>)> {
    let origin = extract_header_value(buf, "x-headroom-base-url")?;
    let original_path = extract_header_value(buf, "x-headroom-original-path");
    for name in [
        "x-headroom-base-url",
        "x-headroom-original-path",
        "x-headroom-project",
        "x-headroom-session-token",
        "x-client",
    ] {
        strip_request_header(buf, name);
    }
    Some((origin, original_path))
}

/// The URL the client would have called without Headroom: the plugin's
/// origin, then the original path (an absolute one only, as the backend
/// accepts) with this request's query, else this request's path. https, or
/// plain http (a LAN Ollama or LiteLLM) to another host only, as the plugin
/// routes: http to a loopback or unspecified host could name this intercept
/// and loop.
fn plugin_direct_url(origin: &str, original_path: Option<&str>, path: &str) -> Option<String> {
    let origin = reqwest::Url::parse(origin.trim()).ok().filter(|url| {
        let Some(host) = url.host_str() else {
            return false;
        };
        match url.scheme() {
            "https" => true,
            "http" => {
                !url_is_loopback(url.as_str())
                    && !host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_unspecified())
            }
            _ => false,
        }
    })?;
    let path = match original_path {
        Some(original) if original.starts_with('/') && !original.starts_with("//") => {
            match path.split_once('?') {
                Some((_, query)) => format!("{original}?{query}"),
                None => original.to_string(),
            }
        }
        _ => path.to_string(),
    };
    Some(format!("{}{path}", origin.origin().ascii_serialization()))
}

async fn write_retryable_service_unavailable(client: &mut TcpStream) {
    let _ = client
        .write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
}

/// Forward the request that produced `header_buf` directly to the provider:
/// the Claude upstream from `claude_direct_base`, OpenAI/chatgpt.com for
/// Codex, or a plugin-routed request's own upstream (`plugin_direct_url`).
///
/// Used when the pricing gate has stopped the local Python proxy. The CC
/// session keeps speaking HTTP/1.1 to 127.0.0.1:6767; we re-issue the same
/// request to the real Anthropic endpoint over TLS with `reqwest`, then stream
/// the response back as HTTP/1.1 chunked transfer.
async fn forward_direct_to_anthropic(client: TcpStream, header_buf: Vec<u8>, upstream_base: &str) {
    forward_direct_with_optional_body_permit(client, header_buf, upstream_base, None).await;
}

async fn forward_direct_with_body_permit(
    client: TcpStream,
    header_buf: Vec<u8>,
    upstream_base: &str,
    permit: tokio::sync::SemaphorePermit<'static>,
) {
    forward_direct_with_optional_body_permit(client, header_buf, upstream_base, Some(permit)).await;
}

async fn forward_direct_with_optional_body_permit(
    mut client: TcpStream,
    mut header_buf: Vec<u8>,
    upstream_base: &str,
    body_permit: Option<tokio::sync::SemaphorePermit<'static>>,
) {
    let plugin_route = take_plugin_route(&mut header_buf);
    let header_end = match find_header_end(&header_buf) {
        Some(pos) => pos + 4,
        None => {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };
    let leftover_body = &header_buf[header_end..];

    let Some(parsed) = parse_request_head(&header_buf[..header_end]) else {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    };

    // Routed, just not compressed: without this a session whose first request
    // went direct (backend booting on first launch, in-flight cap full) reads
    // "not active in this session: restart Claude Code" until a request reaches
    // the backend, and restarting Claude Code changes nothing.
    if is_prompt_request_head(&parsed) {
        if let Some(id) =
            extract_header_value(&header_buf[..header_end], "x-claude-code-session-id")
                .filter(|id| is_claude_session_id(id))
        {
            crate::claude_statusline::record_routed(&id);
        }
    }

    // These paths are served by the local Python proxy, not Anthropic. In
    // bypass mode the proxy is intentionally down, so reply 503 instead of
    // forwarding upstream (which would either fail noisily or, worse, hit a
    // real Anthropic endpoint that happens to share the path).
    // Denylist (not allowlist) so future Anthropic API versions like /v2/*
    // continue to forward automatically without requiring a desktop update.
    if is_local_proxy_path(&parsed.path) {
        let _ = client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }

    // Preserve Codex's HTTP fallback in direct mode. Other clients and
    // provider routes still use the upgrade tunnel below.
    if parsed.path.split('?').next() == Some("/v1/responses")
        && plugin_route.is_none()
        && !extract_header_value(&header_buf, "user-agent")
            .is_some_and(|ua| ua.starts_with("opencode/"))
        && !is_grok_request(&header_buf)
        && request_head_has_header(&parsed, "upgrade")
    {
        let _ = client
            .write_all(
                b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }

    // Codex points OPENAI_BASE_URL at this intercept proxy, so in bypass mode
    // OpenAI traffic (e.g. /v1/responses) lands here too. Codex billing is
    // OpenAI's, separate from Headroom's Claude account gate, so don't break
    // Codex when the gate trips — forward Codex requests to OpenAI directly
    // rather than (wrongly) to api.anthropic.com.
    // Three upstreams, keyed on what the request carries: a ChatGPT OAuth
    // token is only valid at chatgpt.com's Codex backend, an API key at
    // api.openai.com, anything else is Claude Code on `upstream_base`.
    // A plugin-routed request (Grok, OpenCode's third-party providers) names
    // its own upstream, and goes there first: by path it looks like Codex.
    let chatgpt_codex = plugin_route.is_none()
        && is_codex_request_head(&parsed)
        && request_uses_chatgpt_auth(&header_buf);
    let url = if let Some((origin, original_path)) = &plugin_route {
        plugin_direct_url(origin, original_path.as_deref(), &parsed.path)
    } else if extract_bearer(&header_buf).as_deref() == Some(OLLAMA_CODEX_KEY) {
        let preserved = crate::client_adapters::preserved_codex_base_url();
        Some(format!(
            "{}{}",
            ollama_codex_direct_base(preserved.as_deref()),
            parsed.path
        ))
    } else if chatgpt_codex {
        Some(format!(
            "{}{}",
            chatgpt_codex_direct_base(),
            chatgpt_codex_direct_path(&parsed.path)
        ))
    } else if is_codex_request_head(&parsed) {
        Some(format!("{OPENAI_DIRECT_BASE}{}", parsed.path))
    } else {
        claude_direct_base(upstream_base, &header_buf).map(|base| format!("{base}{}", parsed.path))
    };
    let Some(url) = url else {
        write_retryable_service_unavailable(&mut client).await;
        return;
    };

    let header_value = |name: &str| {
        parsed
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };

    // The plain forward below drops hop-by-hop headers. Keep the handshake
    // and tunnel upgrades via hyper's connection takeover.
    if header_value("upgrade").is_some() {
        tunnel_upgrade_direct(client, &parsed, leftover_body, &url).await;
        return;
    }

    // A chunked body can't be reassembled here — body reading below tracks
    // Content-Length only, so forwarding would silently truncate the request.
    // The CLI clients always send Content-Length; answer 411 honestly for
    // anything that doesn't.
    if parsed.content_length.is_none()
        && header_value("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        let _ = client
            .write_all(b"HTTP/1.1 411 Length Required\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    }

    // Cap the client-declared body before it sizes the allocation below.
    if parsed.content_length.is_some_and(|n| n > MAX_DIRECT_BODY) {
        // Anthropic's Messages endpoint has a 32 MB cap (RUST-YQ). Other
        // endpoints (including Message Batches) and custom upstreams can have
        // higher limits, so on those routes this is Headroom's own refusal.
        let anthropic_messages = url
            .strip_prefix(ANTHROPIC_DIRECT_BASE)
            .and_then(|path| path.split('?').next())
            .is_some_and(|path| matches!(path, "/v1/messages" | "/v1/messages/count_tokens"));
        if anthropic_messages {
            log::info!(
                "direct path refused a {} byte request over the body cap",
                parsed.content_length.unwrap_or_default()
            );
            const TOO_LARGE: &str = r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#;
            let _ = client
                .write_all(
                    format!(
                        "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{TOO_LARGE}",
                        TOO_LARGE.len()
                    )
                    .as_bytes(),
                )
                .await;
        } else {
            let client_kind = if plugin_route.is_none() && is_codex_request_head(&parsed) {
                "codex"
            } else {
                "other"
            };
            report_headroom_body_limit(client_kind, "intercept", 413, parsed.content_length);
            let _ = client
                .write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
        return;
    }

    // Invite the upload only after accepting the declared size. A client
    // waiting for Continue can otherwise start sending a body we're closing on.
    if header_value("expect").is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
        && client
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .is_err()
    {
        return;
    }

    let body = match parsed.content_length {
        Some(total) if total > leftover_body.len() => {
            let mut body = Vec::with_capacity(total);
            body.extend_from_slice(leftover_body);
            let mut remaining = vec![0u8; total - leftover_body.len()];
            // Timeout like every other socket read in this file — a client
            // that stalls mid-body must not pin this task forever.
            match tokio::time::timeout(BODY_READ_TIMEOUT, client.read_exact(&mut remaining)).await {
                Ok(Ok(_)) => {}
                _ => return,
            }
            body.extend_from_slice(&remaining);
            body
        }
        Some(total) => leftover_body[..total.min(leftover_body.len())].to_vec(),
        None => leftover_body.to_vec(),
    };

    // Stale tool-search reference rescue, direct path only. Anthropic
    // validates every replayed tool_reference against this request's tools
    // array and 400s the whole request when one is missing — permanently,
    // since the client replays the same history every turn. The Python
    // backend sanitizes optimized traffic (headroomlabs-ai/headroom#2507),
    // but bypass/backend-down requests skip it — and a session that did CCR
    // while optimized references the proxy-injected headroom_retrieve tool,
    // so entering bypass would brick it exactly when Headroom pauses. The
    // rewrite is the API's own validation predicate: it only ever converts a
    // guaranteed 400 into a working request. Content-Length is hop-by-hop
    // here (reqwest recomputes it), so shrinking the body is safe.
    let body = if is_codex_request_head(&parsed) {
        body
    } else {
        sanitize_stale_tool_references(body, &parsed.path)
    };

    let method = match reqwest::Method::from_bytes(parsed.method.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };

    let mut req = upstream_client(&url).request(method, &url);
    // Same fallback the backend's `resolve_codex_routing` applies: a Codex
    // build that omits the account header on some request still carries the
    // account id in its JWT, and chatgpt.com wants it as a header.
    if chatgpt_codex && header_value("chatgpt-account-id").is_none() {
        if let Some(account) = extract_bearer(&header_buf)
            .and_then(|token| decode_codex_auth_claim(&token, "chatgpt_account_id"))
        {
            req = req.header("ChatGPT-Account-ID", account);
        }
    }
    for (name, value) in &parsed.headers {
        if is_hop_by_hop_request_header(name) {
            continue;
        }
        req = req.header(name, value);
    }
    if !body.is_empty() {
        req = req.body(body);
    }

    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            if is_untrusted_certificate_error(&e) {
                UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(now_epoch_secs(), Ordering::Relaxed);
            }
            log::warn!("proxy_intercept bypass forward failed: {e}");
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };
    // Large Codex bodies need the memory permit only through upload. A model
    // response can stream for minutes, during which no request body remains.
    drop(body_permit);
    // Plugin-routed 429s are OpenCode's or Grok's, not Codex's or Claude's.
    if resp.status().as_u16() == 429 && plugin_route.is_none() {
        if is_codex_request_head(&parsed) {
            crate::usage_counters::record_429("codex");
        } else {
            crate::usage_counters::record_429("claude-code");
            if resp
                .headers()
                .get("anthropic-ratelimit-unified-status")
                .is_some_and(|v| v.as_bytes() == b"rejected")
            {
                crate::usage_counters::record_429(
                    crate::usage_counters::CLAUDE_USAGE_LIMIT_429_KEY,
                );
            }
        }
    }

    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        resp.status().as_u16(),
        resp.status().canonical_reason().unwrap_or("")
    );
    for (name, value) in resp.headers().iter() {
        if is_hop_by_hop_response_header(name.as_str()) {
            continue;
        }
        if let Ok(v) = value.to_str() {
            head.push_str(&format!("{}: {}\r\n", name.as_str(), v));
        }
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    if client.write_all(head.as_bytes()).await.is_err() {
        return;
    }

    loop {
        match resp.chunk().await {
            Ok(Some(bytes)) if !bytes.is_empty() => {
                let header = format!("{:X}\r\n", bytes.len());
                if client.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                if client.write_all(&bytes).await.is_err() {
                    return;
                }
                if client.write_all(b"\r\n").await.is_err() {
                    return;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => {
                log::debug!("[proxy_intercept] bypass body stream error: {e}");
                return;
            }
        }
    }
    let _ = client.write_all(b"0\r\n\r\n").await;
}

/// Tunnel a WebSocket/upgrade handshake to the upstream through the shared
/// reqwest client. hyper keeps the connection on a 101 and hands it over via
/// `Response::upgrade()`, after which both sockets are spliced verbatim.
async fn tunnel_upgrade_direct(
    mut client: TcpStream,
    parsed: &ParsedRequestHead,
    leftover: &[u8],
    url: &str,
) {
    let method = match reqwest::Method::from_bytes(parsed.method.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };

    let mut req = upstream_client(url).request(method, url);
    for (name, value) in &parsed.headers {
        // Unlike the plain forward, Connection/Upgrade/Sec-WebSocket-* must
        // survive: hyper needs the upgrade intent to keep the connection for
        // takeover. Only strip what we rewrite ourselves.
        if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("accept-encoding") {
            continue;
        }
        req = req.header(name, value);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            if is_untrusted_certificate_error(&e) {
                UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(now_epoch_secs(), Ordering::Relaxed);
            }
            log::warn!("proxy_intercept bypass upgrade forward failed: {e}");
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };

    let status = resp.status();
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    );
    for (name, value) in resp.headers().iter() {
        if name.as_str().eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if let Ok(v) = value.to_str() {
            head.push_str(&format!("{}: {}\r\n", name.as_str(), v));
        }
    }
    head.push_str("\r\n");

    if status != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        // Handshake refused — relay the upstream's verdict and close.
        let body = resp.bytes().await.unwrap_or_default();
        if client.write_all(head.as_bytes()).await.is_ok() {
            let _ = client.write_all(&body).await;
        }
        return;
    }

    let mut upstream = match resp.upgrade().await {
        Ok(u) => u,
        Err(e) => {
            log::warn!("proxy_intercept bypass upgrade takeover failed: {e}");
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };
    if client.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    // Frames the client sent before the handshake completed.
    if !leftover.is_empty() && upstream.write_all(leftover).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

struct ParsedRequestHead {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    content_length: Option<usize>,
}

fn parse_request_head(buf: &[u8]) -> Option<ParsedRequestHead> {
    // Head only, same guard as `extract_header_value`: `buf` may carry
    // over-read body bytes ending mid-character.
    let end = find_header_end(buf).unwrap_or(buf.len());
    let text = std::str::from_utf8(&buf[..end]).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = Vec::new();
    let mut content_length = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        let name = name.trim().to_string();
        let value = value.trim().to_string();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().ok();
        }
        headers.push((name, value));
    }
    Some(ParsedRequestHead {
        method,
        path,
        headers,
        content_length,
    })
}

/// Drop replayed tool-search `tool_reference` entries whose `tool_name` is
/// absent from the request's `tools` array. Anthropic rejects the whole
/// request with `400 Tool reference '<name>' not found in available tools`
/// otherwise, and since the client replays the same history every turn the
/// session stays bricked. The filter is exactly the API's validation
/// predicate, so a resolvable reference is never touched and any change can
/// only turn a guaranteed 400 into a working request. Fails open: anything
/// unexpected (non-messages path, no marker substring, unparseable JSON)
/// returns the body unchanged.
fn sanitize_stale_tool_references(body: Vec<u8>, path: &str) -> Vec<u8> {
    if !path.starts_with("/v1/messages") {
        return body;
    }
    const NEEDLE: &[u8] = b"tool_search_tool_result";
    if !body.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let available: std::collections::HashSet<String> = value
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut dropped: Vec<String> = Vec::new();
    if let Some(messages) = value.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for message in messages {
            let Some(content) = message.get_mut("content").and_then(|c| c.as_array_mut()) else {
                continue;
            };
            for block in content {
                if block.get("type").and_then(|t| t.as_str()) != Some("tool_search_tool_result") {
                    continue;
                }
                // GA wire shape nests refs at content.tool_references (dict);
                // a list-shaped content is handled defensively.
                let refs = match block.get_mut("content") {
                    Some(serde_json::Value::Object(obj)) => obj.get_mut("tool_references"),
                    Some(list @ serde_json::Value::Array(_)) => Some(list),
                    _ => None,
                };
                let Some(serde_json::Value::Array(refs)) = refs else {
                    continue;
                };
                refs.retain(|r| {
                    let name = r.get("tool_name").and_then(|n| n.as_str());
                    let is_stale = r.get("type").and_then(|t| t.as_str()) == Some("tool_reference")
                        && name.is_some_and(|n| !available.contains(n));
                    if is_stale {
                        dropped.push(name.unwrap_or_default().to_owned());
                    }
                    !is_stale
                });
            }
        }
    }
    if dropped.is_empty() {
        return body;
    }
    match serde_json::to_vec(&value) {
        Ok(rewritten) => {
            log::warn!(
                "[proxy_intercept] dropped {} stale tool_search reference(s) {:?} from a direct-forwarded request — absent from the tools array, upstream would 400 the session permanently",
                dropped.len(),
                dropped
            );
            rewritten
        }
        Err(_) => body,
    }
}

fn is_hop_by_hop_request_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailers"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "upgrade"
            | "host"
            | "content-length"
            | "accept-encoding"
    )
}

fn is_hop_by_hop_response_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailers"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "upgrade"
            | "content-length"
            | "content-encoding"
    )
}

/// Connect to 127.0.0.1:`port` and ask `/health`. Only a completed connect
/// proves a live listener; an answer beginning `HTTP/` proves it speaks HTTP,
/// which our intercept does (200 or 502) and so does any other web server.
async fn probe_port(port: u16) -> PortProbe {
    let connect = TcpStream::connect(("127.0.0.1", port));
    let Ok(Ok(mut stream)) = tokio::time::timeout(PROBE_TIMEOUT, connect).await else {
        return PortProbe::Refused;
    };
    let req = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    if stream.write_all(req).await.is_err() {
        return PortProbe::NonHttp;
    }
    let mut buf = [0u8; 16];
    let Ok(Ok(n)) = tokio::time::timeout(PROBE_TIMEOUT, stream.read(&mut buf)).await else {
        return PortProbe::NonHttp;
    };
    if buf.get(..n).is_some_and(|b| b.starts_with(b"HTTP/")) {
        PortProbe::Http
    } else {
        PortProbe::NonHttp
    }
}

/// Read through the end of the HTTP headers from `stream` into `buf`.
///
/// Forwarding immediately after the header block is enough for token capture
/// and avoids hanging on protocols that wait for a `100 Continue` response
/// before sending the request body.
async fn read_http_headers<R>(stream: &mut R, buf: &mut Vec<u8>) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut tmp = [0u8; 4096];

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "client closed connection",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);

        if find_header_end(buf).is_some() {
            return Ok(());
        }

        if buf.len() > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers exceed maximum size",
            ));
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Case-insensitive check for a header field name in an HTTP request head.
/// `buf` is the full request including the `\r\n\r\n` terminator; only field
/// names (the text before the first `:` on each header line) are matched.
fn request_has_header(buf: &[u8], name: &str) -> bool {
    let end = find_header_end(buf).unwrap_or(buf.len());
    let Ok(text) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    text.split("\r\n")
        .skip(1) // request line
        .filter_map(|line| line.split_once(':'))
        .any(|(field, _)| field.trim().eq_ignore_ascii_case(name))
}

/// Remove a header line (case-insensitive field name) from an HTTP request
/// head, preserving the request line, every other header, the `\r\n\r\n`
/// terminator and the body. No-op if the header is absent or the terminator is
/// missing. `Content-Length` is unaffected: it counts body bytes, untouched here.
fn strip_request_header(buf: &mut Vec<u8>, name: &str) {
    let range = {
        let Some(end) = find_header_end(buf) else {
            return;
        };
        let Ok(head) = std::str::from_utf8(&buf[..end]) else {
            return;
        };
        let mut offset = match head.find("\r\n") {
            Some(p) => p + 2, // skip the request line
            None => return,
        };
        let mut found = None;
        while offset < head.len() {
            let rest = &head[offset..];
            let line_len = rest.find("\r\n").unwrap_or(rest.len());
            if rest[..line_len]
                .split_once(':')
                .map(|(field, _)| field.trim().eq_ignore_ascii_case(name))
                .unwrap_or(false)
            {
                found = Some(offset..offset + line_len + 2);
                break;
            }
            offset += line_len + 2;
        }
        found
    };
    if let Some(r) = range {
        let stop = r.end.min(buf.len());
        buf.splice(r.start..stop, std::iter::empty());
    }
}

/// Rewrite the request head to `Connection: close` so the backend closes the
/// connection after one response (and echoes the header, so the client opens
/// a fresh connection for its next request instead of reusing this one).
///
/// Everything this proxy does per request — origin check, bearer capture,
/// lite-header strip, `X-Client: codex` stamp — is applied only to the first
/// request head on a connection; after that the socket is an opaque splice,
/// so a keep-alive reuse would carry a second request past all of it. One
/// request per connection makes the interception complete by construction,
/// at the cost of a loopback TCP handshake per request. No-op if the header
/// terminator is missing.
fn force_connection_close(buf: &mut Vec<u8>) {
    if find_header_end(buf).is_none() {
        return;
    }
    while request_has_header(buf, "connection") {
        strip_request_header(buf, "connection");
    }
    let Some(end) = find_header_end(buf) else {
        return;
    };
    let insert_at = end + 2;
    buf.splice(insert_at..insert_at, *b"Connection: close\r\n");
}

/// Insert `X-Client: codex` into a request head so the Python backend's
/// `classify_client` identifies Codex traffic even when the client's
/// User-Agent isn't `codex-cli/` (e.g. the Codex GUI/IDE). A client that
/// already self-identified via `X-Client` is left untouched. No-op if the
/// header terminator is missing.
fn stamp_codex_client_header(buf: &mut Vec<u8>) {
    stamp_client_header(buf, b"X-Client: codex\r\n");
}

fn stamp_client_header(buf: &mut Vec<u8>, header_line: &'static [u8]) {
    stamp_request_header(buf, "x-client", header_line);
}

/// Whether a request came from Grok Build. The UA covers the CLI's own
/// requests; its OTel trace exporter sends `OTel-OTLP-Exporter-Rust/` with the
/// same xAI headers and the grok token, and was routed to Anthropic as Claude
/// Code (verified against grok 1.0.46).
fn is_grok_request(buf: &[u8]) -> bool {
    extract_header_value(buf, "user-agent")
        .is_some_and(|ua| ua.starts_with("grok-shell/") || ua.starts_with("grok/"))
        || request_has_header(buf, "x-grok-client-version")
        || request_has_header(buf, "x-xai-token-auth")
}

/// The grok endpoints the backend compresses (`api_backend` = responses,
/// chat_completions or messages). Exact paths: sub-resources go direct.
fn is_grok_inference_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/v1/responses" | "/v1/chat/completions" | "/v1/messages"
    )
}

/// The upstream a Grok Build request belongs to, keyed on its credential.
/// `grok login` stores an auth.x.ai OIDC session token (a JWT) and the CLI's
/// own default base for that mode is `cli-chat-proxy.grok.com/v1`; api.x.ai
/// only accepts `xai-` API keys and answers the session token 401, which the
/// CLI surfaces as "not signed in" (user report 2026-09-16: Grok worked only
/// with Headroom stopped). Anything that is not an API key takes the CLI's
/// default, so a missing bearer (the /v1/settings startup probe) does too.
fn grok_upstream_header(bearer: Option<&str>) -> &'static [u8] {
    if bearer.is_some_and(|t| t.starts_with("xai-")) {
        b"x-headroom-base-url: https://api.x.ai\r\n"
    } else {
        b"x-headroom-base-url: https://cli-chat-proxy.grok.com\r\n"
    }
}

/// The placeholder key `ollama launch chatgpt` writes for a Codex with no login
/// of its own. Only Ollama's Codex proxy accepts it; OpenAI answers 401.
const OLLAMA_CODEX_KEY: &str = "ollama-local-codex";

/// Where a request carrying [`OLLAMA_CODEX_KEY`] goes: the Ollama Codex proxy
/// the launcher set as `openai_base_url` before Headroom took it over, else
/// Ollama's default address. Without `/v1`, which the request path carries.
fn ollama_codex_direct_base(preserved: Option<&str>) -> String {
    preserved
        .map(|url| url.trim_end_matches('/'))
        .and_then(|url| url.strip_suffix("/v1"))
        .filter(|base| base.ends_with("/api/codex"))
        .unwrap_or("http://127.0.0.1:11434/api/codex")
        .to_string()
}

/// Rewrite a request line's `/messages...` path to `/v1/messages...`.
/// Clients built on @ai-sdk/anthropic (Kilo Code, stock OpenCode) read our
/// `ANTHROPIC_BASE_URL=http://127.0.0.1:6767` from the shell but expect the
/// base to end in `/v1`, so they post `/messages` and every request 404'd
/// (verified against Kilo CLI 7.11.2). Claude Code's own `/v1/messages` is
/// untouched.
fn alias_unversioned_messages_path(buf: &mut Vec<u8>) {
    let Some(space) = buf.iter().position(|&b| b == b' ') else {
        return;
    };
    let path_start = space + 1;
    let Some(rest) = buf[path_start..].strip_prefix(b"/messages") else {
        return;
    };
    // OpenCode's transport can name a gateway whose own route is /messages.
    // Preserve that path on both forwards. In particular, the wheel's
    // /v1/messages/batches handler ignores the caller's upstream entirely.
    if matches!(rest.first(), Some(b' ' | b'?' | b'/'))
        && !request_has_header(buf, "x-headroom-base-url")
    {
        buf.splice(path_start..path_start, b"/v1".iter().copied());
    }
}

/// Append `header_line` as the last request header unless a header named
/// `guard_name` is already present. No-op if the terminator is missing.
fn stamp_request_header(buf: &mut Vec<u8>, guard_name: &str, header_line: &'static [u8]) {
    if request_has_header(buf, guard_name) {
        return;
    }
    let Some(end) = find_header_end(buf) else {
        return;
    };
    // `end` points at the first `\r` of the `\r\n\r\n` terminator. Inserting at
    // `end + 2` (start of the blank line) appends a new last header line while
    // preserving the terminating CRLF.
    let insert_at = end + 2;
    buf.splice(insert_at..insert_at, header_line.iter().copied());
}

/// Tell the Python backend to preserve routing/auth handling but skip Headroom
/// optimization for this Codex request.
fn stamp_headroom_bypass_header(buf: &mut Vec<u8>) {
    if request_has_header(buf, "x-headroom-bypass") {
        return;
    }
    let Some(end) = find_header_end(buf) else {
        return;
    };
    let insert_at = end + 2;
    buf.splice(insert_at..insert_at, *b"X-Headroom-Bypass: true\r\n");
}

/// Paths served by the local Python proxy (not Anthropic). Matches the prefix
/// so sub-paths (e.g. `/transformations/feed`) and query strings are covered,
/// while preventing partial matches (e.g. `/healthcheck` does not match
/// `/health`).
/// Paths a client requests to check reachability, never to reach a provider.
/// The backend has no route for them, so the status is always an error and
/// never one a release of ours can change: /api/hello is Claude Code's
/// connectivity probe (backend 404s, Claude Code accepts any status as proof
/// of life: RUST-BS); the bare root draws the backend's 421 unrouted-path gate
/// (RUST-BY: 25 events across 7 hosts in 12h, every one on "/"); /v1/settings
/// is grok-build's startup config fetch, which api.x.ai answers 404 text/plain
/// with or without us (RUST-CG: 4 same-second events on one host). /mcp is not
/// a provider path at all: no client we support reaches a provider through it,
/// the backend has no route for it, and the one time it arrived (RUST-CV,
/// opencode, a JSON-RPC-shaped 405) it was an MCP client aimed at Headroom's
/// base URL, which nothing we ship answers. Deliberately NOT folded into
/// is_local_proxy_path: bypass mode must keep forwarding these upstream (where
/// /api/hello 200s), not answer 503.
fn is_client_probe_path(path: &str) -> bool {
    // Query stripped: the /mcp that keeps arriving (RUST-CV, two hosts)
    // carries `?tools=web_search_exa`, so the exact match never fired.
    let path = path.split('?').next().unwrap_or(path);
    matches!(path, "/" | "/api/hello" | "/v1/settings" | "/mcp")
}

/// Client traffic for the per-day `client_requests` / `failed_requests`
/// counters, which headroom-web's stuck-host alert divides, and for
/// `requests_since_yesterday` (the Home badge's "Active", the unrouted
/// detector). A prompt is a POST: the hourly `codex doctor` from Codex verify
/// probes `HEAD /v1/responses`, `GET /v1/models` and, since 0.9.48's `openai`
/// provider, a WebSocket handshake we refuse with 426, so counting GETs kept
/// every Codex badge "Active" with no Codex traffic at all. Not our own polls
/// (local proxy paths), and not the backend's CCR retrieve route (the headroom
/// MCP's own call, whose 404 is a CCR TTL miss, filed under `claude-code` even
/// for a Codex user).
fn is_counted_request(head: &ParsedRequestHead) -> bool {
    !is_local_proxy_path(&head.path)
        && head.method.eq_ignore_ascii_case("POST")
        && !is_ccr_retrieve_path(&head.path)
}

/// Every provider a supported client reaches through us lives under `/v1/`
/// (Anthropic /v1/messages, OpenAI /v1/responses and /v1/chat/completions,
/// x.ai /v1/...). Anything else on our port is a client's non-provider
/// traffic aimed at our base URL by mistake -- opencode fetching models.dev's
/// /api.json and GitHub's /repos/.../releases/latest through us (RUST-FD,
/// RUST-G5) -- and the "upstream error" it draws is our own backend's
/// unrouted-path rejection, not a provider's. Not worth an issue each.
fn is_provider_api_path(path: &str) -> bool {
    path.starts_with("/v1/")
}

fn is_local_proxy_path(path: &str) -> bool {
    const LOCAL_PREFIXES: &[&str] = &[
        "/readyz",
        "/livez",
        "/health",
        "/stats",
        // Needs its own entry: the boundary check below treats "-" as a new
        // path, so "/stats" does not cover it. Its absence made the desktop's
        // own savings poll count as client traffic — the first one after the
        // backend came up fired the first_optimized_request beacon in the same
        // second as bootstrap_completed, for every install, agent or not
        // (exactly the false positive 1abf148 fixed for /stats).
        "/stats-history",
        "/stats-lifetime",
        "/transformations",
        "/dashboard",
        // The dashboard loads its schema and posts Save/Apply outside
        // /dashboard. Never send local configuration to a provider.
        "/settings",
        "/debug",
        "/subscription-window",
        "/quota",
        "/metrics",
        "/cache",
    ];
    LOCAL_PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'))
    })
}

/// OpenAI-specific API paths used by the Codex CLI. These have no Anthropic
/// counterpart (Claude uses `/v1/messages` / `/v1/complete`), so matching by
/// path is unambiguous and lets bypass-mode forward Codex traffic to OpenAI.
fn is_openai_path(path: &str) -> bool {
    const OPENAI_PREFIXES: &[&str] = &[
        "/v1/responses",
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/embeddings",
        // Codex's image tool (the backend's images/generations + edits). Off
        // this list they went direct to api.anthropic.com with the ChatGPT
        // token whenever the backend was down, and counted as Claude Code
        // (user 3966 paged stuck on its OpenAI moderation 400s, 2026-10-23).
        "/v1/images",
    ];
    OPENAI_PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'))
    })
}

/// A real prompt carries the agent's multi-kilobyte system prompt; startup
/// noise (quota ping, models fetch, count_tokens probes) stays well under
/// 2 KB, so the threshold sits in a wide safe band between the two.
const PROMPT_REQUEST_MIN_BODY_BYTES: usize = 8 * 1024;

/// True for a "user actually prompted an agent" request, as opposed to
/// agent-startup noise: a POST to a completion endpoint with a prompt-sized
/// body. Subpaths are deliberately excluded (`/v1/messages/count_tokens`
/// carries a full conversation but is not a prompt); query strings count
/// (Claude Code posts `/v1/messages?beta=true`). Title-generation calls can
/// pass the size bar, but those only ever follow a real prompt, so the
/// funnel meaning holds. A chunked body (no Content-Length) is skipped; the
/// next prompt fires the once-per-process beacon instead.
fn is_prompt_request_head(head: &ParsedRequestHead) -> bool {
    const PROMPT_PATHS: &[&str] = &["/v1/messages", "/v1/responses", "/v1/chat/completions"];
    head.method.eq_ignore_ascii_case("POST")
        && PROMPT_PATHS.iter().any(|prefix| {
            head.path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('?'))
        })
        && head
            .content_length
            .is_some_and(|len| len >= PROMPT_REQUEST_MIN_BODY_BYTES)
}

fn request_head_has_header(head: &ParsedRequestHead, name: &str) -> bool {
    head.headers
        .iter()
        .any(|(field, _)| field.eq_ignore_ascii_case(name))
}

fn is_codex_models_fetch(head: &ParsedRequestHead) -> bool {
    head.method.eq_ignore_ascii_case("GET")
        && (head.path == "/v1/models" || head.path.starts_with("/v1/models?"))
        // `/v1/models` exists on both providers. Claude Code sends Anthropic
        // markers; Codex does not.
        && !request_head_has_header(head, "anthropic-version")
        && !request_head_has_header(head, "x-api-key")
}

fn is_codex_request_head(head: &ParsedRequestHead) -> bool {
    is_openai_path(&head.path) || is_codex_models_fetch(head)
}

fn codex_zstd_body_len(head: &ParsedRequestHead) -> Option<usize> {
    if !head.method.eq_ignore_ascii_case("POST")
        || !head.path.starts_with("/v1/responses")
        || request_head_has_header(head, "expect")
        || request_head_has_header(head, "transfer-encoding")
        || !head.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-encoding") && value.eq_ignore_ascii_case("zstd")
        })
    {
        return None;
    }
    head.content_length
        .filter(|&len| len > 0 && len <= MAX_DIRECT_BODY)
}

fn zstd_body_exceeds_limit(body: &[u8], limit: usize) -> Option<bool> {
    use std::io::Read;

    let decoder = zstd::stream::read::Decoder::new(body).ok()?;
    let mut bounded = decoder.take(limit as u64 + 1);
    let decoded = std::io::copy(&mut bounded, &mut std::io::sink()).ok()?;
    Some(decoded > limit as u64)
}

/// Return true if a Claude Code User-Agent came from the VS Code extension
/// rather than the terminal. Claude Code names its surface in the parenthesised
/// client list: `claude-cli/2.1.278 (external, claude-vscode, agent-sdk/0.3.278)`
/// for the panel, without `claude-vscode` for the terminal TUI.
///
/// Matches only the positive marker, never "absence means terminal": new
/// surfaces (a JetBrains plugin, say) must fall outside this subset rather than
/// be silently counted as VS Code.
fn is_vscode_claude_ua(user_agent: &str) -> bool {
    user_agent.contains("claude-vscode")
}

/// Claude Code's `x-claude-code-session-id` is a UUID. It becomes a key in a
/// file the statusline reads, so anything else (oversized, odd characters) is
/// refused rather than stored.
fn is_claude_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Return true if the request's Host header targets the loopback listener
/// and any browser Origin header names that same loopback origin. Protects
/// against DNS-rebinding attacks that aim the user's browser at 127.0.0.1 via
/// an attacker domain, and against cross-origin pages posting to us.
fn request_is_loopback_safe(buf: &[u8]) -> bool {
    // Head only: `read_http_headers` over-reads into the body, and a
    // multi-byte character cut at the read boundary must not fail the check.
    let end = find_header_end(buf).unwrap_or(buf.len());
    let Ok(text) = std::str::from_utf8(&buf[..end]) else {
        return false;
    };
    let mut host: Option<&str> = None;
    let mut origins: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("origin:") {
            origins.push(line["origin:".len()..].trim());
        }
        if host.is_none() && lower.starts_with("host:") {
            host = Some(line["host:".len()..].trim());
        }
    }
    let Some(host) = host.filter(|host| host_is_loopback(host)) else {
        return false;
    };
    // A browser sends Origin on every POST, same-origin ones too, so the
    // backend's own /dashboard/settings page could not save (GH #237). Only
    // a page from another origin is an attack; "null" never equals this.
    let same_origin = format!("http://{host}");
    origins
        .iter()
        .all(|origin| origin.eq_ignore_ascii_case(&same_origin))
}

/// Whether `url` names this machine: localhost, 127.0.0.0/8 or ::1, also
/// written IPv4-mapped (::ffff:127.0.0.1).
fn url_is_loopback(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url).ok().and_then(|url| {
        url.host_str()
            .map(|h| h.trim_matches(['[', ']']).to_string())
    }) else {
        return false;
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn host_is_loopback(host: &str) -> bool {
    let name = host
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim_start_matches('[')
        .trim_end_matches(']');
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// Extract the bearer token value from raw HTTP request bytes, if present.
/// Only the header block is scanned: `read_http_headers` over-reads, so `buf`
/// can carry the start of the body, and body bytes must never be able to
/// plant an Authorization line that poisons the captured token.
fn extract_bearer(buf: &[u8]) -> Option<String> {
    let end = find_header_end(buf).unwrap_or(buf.len());
    let text = std::str::from_utf8(&buf[..end]).ok()?;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("authorization:") {
            if rest.trim().strip_prefix("bearer ").is_some() {
                // Find "bearer " in the original line (case-insensitive) and
                // return the token with its original casing intact.
                let bearer_pos = lower.find("bearer ").unwrap_or(0) + 7;
                return Some(line[bearer_pos..].trim().to_string());
            }
            // x-api-key style — not usable for the OAuth usage endpoint.
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_bare_probe_is_not_a_lost_request() {
        use std::io::{Error, ErrorKind};
        let eof = Error::new(ErrorKind::UnexpectedEof, "client closed connection");
        // `__headroom_up`, the guard hooks, the crash guard: connect, close.
        assert!(super::is_bare_probe(Some(&eof), 0));
        // Lost on the way in: a partial head, a reset, a hang.
        assert!(!super::is_bare_probe(Some(&eof), 17));
        assert!(!super::is_bare_probe(
            Some(&Error::from(ErrorKind::ConnectionReset)),
            0
        ));
        assert!(!super::is_bare_probe(None, 0));
    }

    #[test]
    fn intercept_failures_count_only_when_common() {
        // A handful of bare probes, however early in the process.
        assert!(!super::intercept_failures_are_systemic(29, 29));
        // Plenty of failures, but a small share of a busy process.
        assert!(!super::intercept_failures_are_systemic(30, 121));
        assert!(super::intercept_failures_are_systemic(30, 120));
        // The ESET machine: two of every three connections.
        assert!(super::intercept_failures_are_systemic(40, 60));
    }

    /// RUST-NG: resets ~10ms after accept on most relays name a traffic filter.
    /// A slow backend that our own 1.5s probe gave up on, a stall, or an empty
    /// answer must not.
    #[test]
    #[serial]
    fn fast_readyz_resets_raise_the_traffic_filter_hint() {
        use std::sync::atomic::Ordering;
        let reset = || {
            super::READYZ_RELAYS.store(0, Ordering::Relaxed);
            super::READYZ_RELAY_FAILURES.store(0, Ordering::Relaxed);
            super::READYZ_RELAY_FAST_RESETS.store(0, Ordering::Relaxed);
            super::LOCAL_CONNECTION_FILTER_LAST_SEEN.store(0, Ordering::Relaxed);
            super::READYZ_RELAY_FAILURES_REPORTED.store(false, Ordering::Relaxed);
        };
        let reported = || super::READYZ_RELAY_FAILURES_REPORTED.load(Ordering::Relaxed);
        let relay = |failure: Option<&str>, socket_error: bool, total_ms: u64| {
            super::note_readyz_relay(
                failure.map(str::to_string),
                socket_error,
                Duration::from_millis(5),
                Duration::from_millis(total_ms),
            )
        };

        reset();
        for _ in 0..40 {
            relay(Some("ConnectionReset (os error 10054)"), true, 2_000);
            relay(Some("stalled"), false, 5_000);
            relay(Some("backend sent nothing"), false, 10);
        }
        assert!(super::local_connection_filter_hint().is_none());
        assert!(reported());

        reset();
        for _ in 0..30 {
            relay(Some("ConnectionReset (os error 10054)"), true, 12);
            relay(None, false, 3);
        }
        assert_eq!(
            super::local_connection_filter_hint(),
            Some(super::LOCAL_CONNECTION_FILTER_HINT)
        );
        assert!(
            !reported(),
            "a filter the dashboard names is not a Sentry event"
        );

        super::LOCAL_CONNECTION_FILTER_LAST_SEEN.store(
            super::now_epoch_secs() - super::LOCAL_CONNECTION_FILTER_HINT_TTL_SECS - 1,
            Ordering::Relaxed,
        );
        assert!(super::local_connection_filter_hint().is_none());
        // The reset share is still systemic (30 of 90), and an independent
        // failure can also become systemic on the same long-running process.
        for _ in 0..30 {
            relay(Some("stalled"), false, 5_000);
        }
        assert!(reported(), "fast resets must not hide a separate outage");
        reset();
    }

    use super::{
        accept_connections, alias_unversioned_messages_path, bearer_value_changed, bind_intercept,
        classify_held_port, codex_error_class, codex_error_shape_tag, codex_error_summary,
        codex_failure_fingerprint, codex_failure_kind, codex_inband_message, codex_prompt_failed,
        codex_snapshot_from_usage_payload, codex_window_label, decode_codex_plan_tier,
        extract_bearer, extract_header_value, find_header_end, grok_upstream_header,
        held_by_our_other_window, intercept_request_counts, is_ccr_retrieve_path,
        is_claude_session_id, is_client_probe_path, is_codex_request_head, is_codex_sse_response,
        is_compression_refused_error, is_counted_request, is_failed_request_status,
        is_geo_blocked_anthropic_error, is_geo_blocked_codex_error, is_geo_blocked_opencode_error,
        is_grok_inference_path, is_grok_request, is_hop_by_hop_request_header,
        is_hop_by_hop_response_header, is_local_proxy_path, is_missing_auth_error, is_openai_path,
        is_outdated_opencode_error, is_prompt_request_head, is_quota_exhausted_error,
        is_reportable_upstream_error, is_vscode_claude_ua, newest_traceback,
        ollama_codex_direct_base, os_error_key, parse_codex_rate_limit_headers, parse_request_head,
        parse_response_status, plugin_direct_url, probe_port, read_http_headers,
        request_has_header, request_is_loopback_safe, request_uses_chatgpt_auth,
        response_content_type, sanitize_stale_tool_references, should_report_throttled,
        should_report_upstream_error, stamp_client_header, stamp_codex_client_header,
        stamp_headroom_bypass_header, stamp_request_header, strip_request_header,
        take_plugin_route, verdict_permits_reuse, verdict_unwires_clients, with_unreachable_cause,
        BypassFlag, CodexTerminalReader, HeldPortVerdict, ParsedRequestHead, PortProbe,
        ResponseSniffer, SharedToken, FIRST_OPTIMIZED_REQUEST_REPORTED,
    };
    use crate::backend_port;
    use crate::bearer::BearerToken;
    use crate::models::CodexPlanTier;
    use base64::Engine;
    use parking_lot::Mutex;
    use serial_test::serial;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Arc;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// The whole point of the fix: the SAME bug on two differently-localized
    /// machines must produce one Sentry fingerprint, not two (RUST-7B Spanish
    /// vs RUST-7D English, both WSAEADDRINUSE).
    #[test]
    fn os_error_key_is_locale_invariant() {
        // Win32 10048 (WSAEADDRINUSE) as the OS reports it in two languages.
        let english = std::io::Error::from_raw_os_error(10048);
        let spanish = std::io::Error::from_raw_os_error(10048);
        assert_eq!(os_error_key(&english), os_error_key(&spanish));
        assert_eq!(os_error_key(&english), "os error 10048");

        // A different code must still be a different key.
        assert_ne!(
            os_error_key(&std::io::Error::from_raw_os_error(10048)),
            os_error_key(&std::io::Error::from_raw_os_error(10061))
        );

        // Non-OS errors have no code; fall back to the text so they stay distinct.
        let synthetic = std::io::Error::other("synthesized by a wrapper");
        assert_eq!(os_error_key(&synthetic), "synthesized by a wrapper");
    }

    const HELD_GRACE: std::time::Duration = std::time::Duration::from_secs(300);

    /// RUST-7M: Windows-only, one event per update relaunch, every one
    /// self-healing. Nothing is LISTENING because the port is held by the
    /// previous instance's connections in TIME_WAIT, so there is no pid to
    /// name and nothing for the user to do about it.
    #[test]
    fn a_listener_less_port_inside_the_grace_is_draining_not_an_error() {
        assert_eq!(
            classify_held_port(
                None,
                PortProbe::Refused,
                std::time::Duration::from_secs(120),
                HELD_GRACE
            ),
            HeldPortVerdict::Draining
        );
    }

    /// The 90s RELAUNCH_GRACE expires while Windows' TcpTimedWaitDelay (120s
    /// by default) is still running, which is exactly why RUST-7M reported at
    /// all. Past 90s but inside the drain window must stay quiet.
    #[test]
    fn the_relaunch_grace_alone_does_not_cover_the_windows_drain() {
        assert_eq!(
            classify_held_port(
                None,
                PortProbe::Refused,
                std::time::Duration::from_secs(91),
                HELD_GRACE
            ),
            HeldPortVerdict::Draining
        );
    }

    /// The safety boundary for the SO_REUSEADDR rebind. Draining is the only
    /// verdict that establishes nothing is listening, and on Windows
    /// SO_REUSEADDR binds over live listeners too -- so widening this to any
    /// other verdict would let a second Headroom bind 6767 alongside the
    /// first, or park us next to a foreign holder, instead of failing.
    #[test]
    fn only_a_draining_port_may_be_rebound_with_reuseaddr() {
        assert!(verdict_permits_reuse(&HeldPortVerdict::Draining));
        assert!(!verdict_permits_reuse(&HeldPortVerdict::Stuck));
        assert!(!verdict_permits_reuse(&HeldPortVerdict::Foreign {
            name: "Affinity".into(),
            pid: 54915
        }));
    }

    /// A foreign 6767 holder gets every wired client's bearer and prompts, so
    /// it unwires them the way an unidentified one does; another copy of this
    /// user's Headroom manages the same client files, so it is spared, and a
    /// port with nothing listening (a draining relaunch) never unwires.
    #[test]
    fn a_foreign_holder_unwires_the_clients_unless_it_is_this_users_headroom() {
        let squatter = HeldPortVerdict::Foreign {
            name: "Affinity".into(),
            pid: 54915,
        };
        let stranger = |_: u32| false;
        assert!(verdict_unwires_clients(&squatter, stranger));
        assert!(!verdict_unwires_clients(&squatter, |pid| pid == 54915));
        assert!(verdict_unwires_clients(
            &HeldPortVerdict::Unidentified,
            stranger
        ));
        assert!(!verdict_unwires_clients(
            &HeldPortVerdict::Draining,
            stranger
        ));
        assert!(!verdict_unwires_clients(&HeldPortVerdict::Stuck, stranger));
    }

    /// One diagnosis never unwires: a failed `ps` makes this user's second
    /// copy look like a stranger, and a holder the reclaim just killed can
    /// still be listed. Only a second stranger verdict in a row acts.
    #[test]
    fn a_stranger_verdict_unwires_only_when_the_next_diagnosis_agrees() {
        let mut streak = 0;
        assert!(!super::stranger_confirmed(&mut streak, true));
        assert!(!super::stranger_confirmed(&mut streak, false));
        assert!(!super::stranger_confirmed(&mut streak, true));
        assert!(super::stranger_confirmed(&mut streak, true));
        assert!(super::stranger_confirmed(&mut streak, true));
    }

    /// Off Windows the flag is inert (Unix already sets SO_REUSEADDR), so both
    /// paths must still produce a usable listener.
    #[tokio::test]
    async fn bind_intercept_binds_either_way() {
        for reuse in [false, true] {
            let listener = bind_intercept("127.0.0.1:0".parse().unwrap(), reuse)
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("local_addr");
            assert_ne!(addr.port(), 0);
            let joined = tokio::spawn(async move { listener.accept().await.is_ok() });
            let _client = TcpStream::connect(addr).await.expect("connect");
            assert!(joined.await.expect("join"));
        }
    }

    #[test]
    fn a_listener_less_port_past_the_grace_is_stuck() {
        assert_eq!(
            classify_held_port(
                None,
                PortProbe::Refused,
                std::time::Duration::from_secs(301),
                HELD_GRACE
            ),
            HeldPortVerdict::Stuck
        );
    }

    /// A named holder does not clear on its own, so the drain window is
    /// irrelevant to it -- report immediately rather than sitting on it 300s.
    #[test]
    fn a_live_listener_is_foreign_however_early_it_shows_up() {
        assert_eq!(
            classify_held_port(
                Some(("Affinity".into(), 54915)),
                PortProbe::Http,
                std::time::Duration::from_secs(1),
                HELD_GRACE
            ),
            HeldPortVerdict::Foreign {
                name: "Affinity".into(),
                pid: 54915
            }
        );
    }

    #[test]
    fn a_live_listener_past_the_grace_is_still_named_not_stuck() {
        assert_eq!(
            classify_held_port(
                Some(("node".into(), 99)),
                PortProbe::NonHttp,
                std::time::Duration::from_secs(9_999),
                HELD_GRACE
            ),
            HeldPortVerdict::Foreign {
                name: "node".into(),
                pid: 99
            }
        );
    }

    /// Finding 41: Bazarr's default port is 6767, and another signed-in
    /// user's Headroom answers HTTP exactly like ours. Only our own twin makes
    /// this window a spectator; any other HTTP holder goes to the diagnosis
    /// that names it.
    #[test]
    fn an_http_answer_alone_does_not_make_this_window_a_spectator() {
        assert!(!held_by_our_other_window(PortProbe::Http, || false));
        assert!(held_by_our_other_window(PortProbe::Http, || true));
        assert!(!held_by_our_other_window(PortProbe::NonHttp, || true));
        assert!(!held_by_our_other_window(PortProbe::Refused, || true));
    }

    /// Finding 131: a listener that accepted the probe but that netstat (or
    /// lsof, for another user's socket) could not name is still live, so it
    /// must never read as a draining port and turn on SO_REUSEADDR beside it.
    #[tokio::test]
    async fn an_unnamed_listener_that_accepted_the_probe_is_never_draining() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let _ = sock.write_all(b"SSH-2.0-OpenSSH\r\n").await;
        });
        let probe = probe_port(port).await;
        server.await.expect("server");
        assert_eq!(probe, PortProbe::NonHttp);
        let verdict =
            classify_held_port(None, probe, std::time::Duration::from_secs(1), HELD_GRACE);
        assert_eq!(verdict, HeldPortVerdict::Unidentified);
        assert!(!verdict_permits_reuse(&verdict));
        // A refused connect with nobody named is still draining.
        assert_eq!(probe_port(1).await, PortProbe::Refused);
    }
    use tokio::time::{timeout, Duration};

    #[test]
    #[serial]
    fn launch_time_unreachable_does_not_arm_the_down_timer() {
        use std::sync::atomic::Ordering;
        let addr: SocketAddr = "127.0.0.1:6768".parse().unwrap();
        super::BACKEND_REACHABILITY_STATE.store(0, Ordering::Release);
        *super::BACKEND_DOWN_SINCE.lock() = None;

        // Backend still booting when the first request lands: no down window.
        super::note_backend_reachability(false, addr);
        assert!(super::BACKEND_DOWN_SINCE.lock().is_none());

        // A later drop, once we have seen it up, is a real outage.
        super::note_backend_reachability(true, addr);
        super::note_backend_reachability(false, addr);
        assert!(super::BACKEND_DOWN_SINCE.lock().is_some());

        super::BACKEND_REACHABILITY_STATE.store(0, Ordering::Release);
        *super::BACKEND_DOWN_SINCE.lock() = None;
    }

    #[test]
    #[serial]
    fn backend_traffic_window_tracks_stamps() {
        use std::sync::atomic::Ordering;
        super::BACKEND_LAST_TRAFFIC_EPOCH.store(0, Ordering::Release);
        assert!(!super::backend_traffic_within(Duration::from_secs(10)));
        super::stamp_backend_traffic(true);
        assert!(super::backend_traffic_within(Duration::from_secs(10)));
        super::BACKEND_LAST_TRAFFIC_EPOCH.store(
            super::now_epoch_secs().saturating_sub(11),
            Ordering::Release,
        );
        assert!(!super::backend_traffic_within(Duration::from_secs(10)));
    }

    #[tokio::test]
    #[serial]
    async fn stamp_reader_stamps_on_backend_bytes() {
        use std::sync::atomic::Ordering;
        for client in [false, true] {
            super::BACKEND_LAST_TRAFFIC_EPOCH.store(0, Ordering::Release);
            super::CLIENT_LAST_TRAFFIC_EPOCH.store(0, Ordering::Release);
            let (mut writer, backend_side) = duplex(64);
            writer.write_all(b"data: chunk\n\n").await.unwrap();
            let mut reader = super::StampReader(backend_side, client);
            let mut buf = [0u8; 32];
            let n = reader.read(&mut buf).await.unwrap();
            assert_eq!(n, 13);
            assert!(super::backend_traffic_within(Duration::from_secs(10)));
            assert_eq!(
                super::client_traffic_within(Duration::from_secs(10)),
                client
            );
        }
    }

    #[test]
    fn finds_header_boundary() {
        let request = b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\n\r\n{\"x\":1}";
        assert_eq!(find_header_end(request), Some(43));
    }

    #[test]
    fn openai_paths_route_to_openai_in_bypass() {
        // Codex's Responses API and the OpenAI chat/completions family must be
        // recognized as OpenAI traffic so bypass mode forwards them to OpenAI,
        // not api.anthropic.com.
        assert!(is_openai_path("/v1/responses"));
        assert!(is_openai_path("/v1/responses/abc?stream=true"));
        assert!(is_openai_path("/v1/chat/completions"));
        assert!(is_openai_path("/v1/completions"));
        assert!(is_openai_path("/v1/embeddings"));
        assert!(is_openai_path("/v1/images/edits"));
        assert!(is_openai_path("/v1/images/generations"));
        // Anthropic paths must NOT be misrouted to OpenAI.
        assert!(!is_openai_path("/v1/messages"));
        assert!(!is_openai_path("/v1/complete"));
        assert!(!is_openai_path("/v1/models"));
        // Codex's own usage tracker endpoints stay local.
        assert!(is_local_proxy_path("/stats"));
        assert!(!is_openai_path("/stats"));
        // The desktop's own savings poll: "-" is not a path boundary, so this
        // needs its own prefix entry or it counts as client traffic and fires
        // the first_optimized_request beacon at bootstrap-complete.
        assert!(is_local_proxy_path("/stats-history"));
        assert!(is_local_proxy_path("/stats-history?limit=100"));
    }

    #[test]
    fn models_fetch_is_codex_only_without_anthropic_markers() {
        let codex =
            parse_request_head(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        assert!(is_codex_request_head(&codex));

        let anthropic = parse_request_head(
        b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nanthropic-version: 2023-06-01\r\nx-api-key: key\r\n\r\n",
    )
    .unwrap();
        assert!(!is_codex_request_head(&anthropic));
    }

    #[test]
    fn extracts_bearer_token_case_insensitively() {
        let request = b"POST / HTTP/1.1\r\nAuthorization: Bearer test-token\r\n\r\n";
        assert_eq!(extract_bearer(request).as_deref(), Some("test-token"));
    }

    /// The direct forwarder now sends ChatGPT-subscription Codex to
    /// chatgpt.com's Codex backend instead of answering 503. The path Codex
    /// sends is relative to our `/v1` provider base; chatgpt.com's is not.
    #[test]
    fn chatgpt_codex_direct_path_drops_our_v1_prefix_and_keeps_the_query() {
        use super::chatgpt_codex_direct_path as map;
        assert_eq!(map("/v1/responses"), "/responses");
        assert_eq!(map("/v1/responses?stream=true"), "/responses?stream=true");
        assert_eq!(map("/v1/responses/abc/compact"), "/responses/abc/compact");
        assert_eq!(
            map("/v1/models?client_version=1"),
            "/models?client_version=1"
        );
        assert_eq!(map("/v1"), "");
        // Not our prefix: never invent a mapping.
        assert_eq!(map("/v10/responses"), "/v10/responses");
        assert_eq!(map("/responses"), "/responses");
        assert_eq!(
            format!(
                "{}{}",
                super::CHATGPT_CODEX_DIRECT_BASE,
                map("/v1/responses")
            ),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn detects_chatgpt_codex_auth_from_header_or_jwt() {
        assert!(request_uses_chatgpt_auth(
            b"POST /v1/responses HTTP/1.1\r\nChatGPT-Account-Id: acct_1\r\n\r\n"
        ));

        let jwt = jwt_with_plan("plus");
        let request = format!("POST /v1/responses HTTP/1.1\r\nAuthorization: Bearer {jwt}\r\n\r\n");
        assert!(request_uses_chatgpt_auth(request.as_bytes()));

        assert!(!request_uses_chatgpt_auth(
            b"POST /v1/responses HTTP/1.1\r\nAuthorization: Bearer sk-platform-key\r\n\r\n"
        ));
    }

    #[test]
    fn extract_bearer_ignores_authorization_lines_in_the_body() {
        // read_http_headers over-reads, so the buffer can contain body bytes.
        // A body line that looks like an Authorization header must not be
        // captured as a credential.
        let request = b"POST / HTTP/1.1\r\nContent-Type: text/plain\r\n\r\nAuthorization: Bearer attacker-value\r\n";
        assert_eq!(extract_bearer(request), None);

        // A real header still wins with body bytes present.
        let request =
            b"POST / HTTP/1.1\r\nAuthorization: Bearer real\r\n\r\nAuthorization: Bearer fake\r\n";
        assert_eq!(extract_bearer(request).as_deref(), Some("real"));
    }

    #[test]
    fn bearer_value_changed_treats_empty_slot_as_changed() {
        let slot: SharedToken = Arc::new(Mutex::new(None));
        assert!(bearer_value_changed(&slot, "any-token"));
    }

    #[test]
    fn bearer_value_changed_skips_signal_when_value_matches() {
        let slot: SharedToken = Arc::new(Mutex::new(Some(BearerToken::new("token-A".into()))));
        assert!(!bearer_value_changed(&slot, "token-A"));
    }

    #[test]
    fn bearer_value_changed_signals_when_value_differs() {
        let slot: SharedToken = Arc::new(Mutex::new(Some(BearerToken::new("token-A".into()))));
        assert!(bearer_value_changed(&slot, "token-B"));
    }

    #[test]
    fn loopback_host_without_origin_is_accepted() {
        let req = b"POST / HTTP/1.1\r\nHost: 127.0.0.1:6767\r\n\r\n";
        assert!(request_is_loopback_safe(req));
        let req = b"POST / HTTP/1.1\r\nHost: localhost:6767\r\n\r\n";
        assert!(request_is_loopback_safe(req));
        let req = b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert!(request_is_loopback_safe(req));
    }

    #[test]
    fn non_loopback_host_is_rejected() {
        let req = b"POST / HTTP/1.1\r\nHost: evil.example.com\r\n\r\n";
        assert!(!request_is_loopback_safe(req));
        let req = b"POST / HTTP/1.1\r\nHost: 169.254.169.254\r\n\r\n";
        assert!(!request_is_loopback_safe(req));
    }

    #[test]
    fn origin_header_causes_rejection_even_on_loopback() {
        let req =
            b"POST / HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nOrigin: https://evil.example.com\r\n\r\n";
        assert!(!request_is_loopback_safe(req));
    }

    #[test]
    fn dashboard_requests_stay_local_and_out_of_client_counts() {
        for path in [
            "/settings/schema",
            "/settings",
            "/settings/apply?test=1",
            "/stats-lifetime",
        ] {
            assert!(is_local_proxy_path(path), "{path}");
            let request = format!("POST {path} HTTP/1.1\r\nHost: localhost:6767\r\n\r\n");
            assert!(!is_counted_request(
                &parse_request_head(request.as_bytes()).unwrap()
            ));
        }
        assert!(!is_local_proxy_path("/v1/settings"));
        assert!(!is_local_proxy_path("/settings-other"));
    }

    #[tokio::test]
    #[serial]
    async fn dashboard_apply_in_bypass_returns_local_503_without_metering_the_body() {
        let (addr, task) = spawn_direct_intercept(true, false).await;
        let before = super::gated_bypass_bytes();
        let request = format!(
            "POST /settings/apply HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        let response = send_to_intercept(addr, request.as_bytes()).await;
        task.abort();
        assert!(response.starts_with(b"HTTP/1.1 503"));
        assert_eq!(super::gated_bypass_bytes(), before);
    }

    #[test]
    fn same_origin_dashboard_post_is_accepted() {
        // What a browser sends when /dashboard/settings saves (GH #237).
        let req = b"POST /settings/apply HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nOrigin: http://127.0.0.1:6767\r\n\r\n";
        assert!(request_is_loopback_safe(req));
        let req = b"POST /settings HTTP/1.1\r\nHost: localhost:6767\r\norigin: http://LOCALHOST:6767\r\n\r\n";
        assert!(request_is_loopback_safe(req));
    }

    #[test]
    fn other_origins_on_loopback_are_rejected() {
        for origin in [
            "http://localhost:6767",  // another origin, even if loopback
            "http://127.0.0.1:3000",  // another local page
            "https://127.0.0.1:6767", // another scheme
            "null",                   // sandboxed iframe or file://
        ] {
            let req = format!(
                "POST /settings HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nOrigin: {origin}\r\n\r\n"
            );
            assert!(!request_is_loopback_safe(req.as_bytes()), "{origin}");
        }
        let req = b"POST /settings HTTP/1.1\r\nOrigin: http://127.0.0.1:6767\r\nOrigin: https://evil.example.com\r\nHost: 127.0.0.1:6767\r\n\r\n";
        assert!(!request_is_loopback_safe(req));
    }

    #[test]
    fn missing_host_header_is_rejected() {
        let req = b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        assert!(!request_is_loopback_safe(req));
    }

    /// What one 4096-byte `read_http_headers` chunk holds when non-ASCII body
    /// text straddles the read boundary: `head`, then body bytes ending on the
    /// lead byte of a two-byte character.
    fn over_read_with_split_char(head: &[u8]) -> Vec<u8> {
        let mut buf = head.to_vec();
        buf.resize(4095, b'x');
        buf.push(0xC3); // lead byte of U+00E9
        buf
    }

    #[test]
    fn loopback_check_ignores_a_character_split_at_the_read_boundary() {
        let req = over_read_with_split_char(
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nContent-Length: 9000\r\n\r\n{",
        );
        assert!(request_is_loopback_safe(&req));
        let req = over_read_with_split_char(
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nOrigin: https://evil.example.com\r\n\r\n{",
        );
        assert!(!request_is_loopback_safe(&req));
    }

    #[test]
    fn head_parsers_ignore_a_character_split_at_the_read_boundary() {
        let req = over_read_with_split_char(
            b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 9000\r\n\r\n{",
        );
        let parsed = parse_request_head(&req).expect("request head parses");
        assert_eq!(parsed.path, "/v1/responses");
        assert_eq!(parsed.content_length, Some(9000));

        let resp = over_read_with_split_char(
            b"HTTP/1.1 429 Too Many Requests\r\nx-codex-primary-used-percent: 99\r\n\r\ndata: ",
        );
        assert_eq!(parse_response_status(&resp), Some(429));
        let snapshot = parse_codex_rate_limit_headers(&resp).expect("rate-limit snapshot");
        assert_eq!(snapshot.primary.expect("primary").used_percent, 99.0);
    }

    #[tokio::test]
    async fn header_read_does_not_wait_for_continue_body() {
        let (mut client, mut server_stream) = duplex(1024);

        let writer = tokio::spawn(async move {
            client
                .write_all(
                    b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n",
                )
                .await
                .expect("write headers");
        });

        let mut buf = Vec::new();
        timeout(
            Duration::from_millis(250),
            read_http_headers(&mut server_stream, &mut buf),
        )
        .await
        .expect("headers should complete without waiting for body")
        .expect("header read succeeds");

        assert!(buf.windows(4).any(|window| window == b"\r\n\r\n"));
        writer.await.expect("writer task");
    }

    /// Bind a fresh `TcpListener` on an ephemeral port and return its address.
    async fn bind_ephemeral() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        (listener, addr)
    }

    /// Read header bytes from `stream` up through (and including) the `\r\n\r\n`
    /// boundary so the test can assert what the intercept forwarded.
    async fn read_until_header_end(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        for _ in 0..32 {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        buf
    }

    #[tokio::test]
    #[serial]
    async fn intercept_captures_bearer_and_forwards_headers_to_backend() {
        // Fake backend: accept one connection, read its header block, hold the
        // connection open long enough for the test to inspect what arrived.
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            let received = read_until_header_end(&mut sock).await;
            // Send a stub response so the client side of copy_bidirectional has
            // something to consume.
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            received
        });

        // Point the intercept's per-connection backend lookup at our fake
        // backend's ephemeral port. Serialized via #[serial] so tests that
        // mutate the global don't race. Deliberately the unnamed key: every
        // serial test in this crate shares it. A named group (#[serial(foo)])
        // is an INDEPENDENT lock, so it would let a backend-port test run
        // alongside an unnamed one and hand the loser a port pointing at
        // someone else's fixture. Do not reintroduce named groups here.
        backend_port::set(backend_addr.port());

        // Run the intercept on its own ephemeral port.
        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let slot_for_run = token_slot.clone();
        let bypass_for_run: BypassFlag = Arc::new(AtomicBool::new(false));
        // Unroutable on purpose. These tests assert on a local fake backend and
        // must never reach the real API: when a stale backend_port sent them down
        // the direct-to-provider fallback, they silently made live calls to
        // api.anthropic.com and failed on the resulting 401 body instead of saying
        // so. Port 1 on loopback refuses instantly, so a stray fallback is a fast,
        // legible failure rather than a network round trip.
        let upstream_base = Arc::new("http://127.0.0.1:1".to_string());
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                slot_for_run,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass_for_run,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base,
            )
            .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("intercept reachable");

        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer sk-ant-oat01-test-token-123\r\nContent-Length: 0\r\n\r\n",
            intercept_addr.port()
        );
        client
            .write_all(request.as_bytes())
            .await
            .expect("write request");

        let received = timeout(Duration::from_secs(2), backend_task)
            .await
            .expect("backend forwarded request in time")
            .expect("backend task ok");

        // Headers should have been forwarded verbatim — including the Bearer.
        let received_str = std::str::from_utf8(&received).expect("utf8");
        assert!(
            received_str.contains("POST /v1/messages HTTP/1.1"),
            "request line forwarded: {received_str:?}"
        );
        assert!(
            received_str.contains("Authorization: Bearer sk-ant-oat01-test-token-123"),
            "bearer header forwarded: {received_str:?}"
        );

        // The bearer token should have been captured into the shared slot.
        let captured = token_slot.lock().clone();
        let bearer = captured.expect("bearer captured");
        // BearerToken stores its value but doesn't expose it directly — verify
        // via value_if_fresh with a generous TTL.
        assert_eq!(
            bearer
                .value_if_fresh(Duration::from_secs(60))
                .map(|s| s.to_string()),
            Some("sk-ant-oat01-test-token-123".to_string())
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    /// The desktop probes its own front door through this listener
    /// (`127.0.0.1:6767/readyz`), so a local path reaching a live backend must
    /// not fire the `first_optimized_request` funnel beacon -- it is supposed to
    /// mean "a coding tool sent a request", and self-polling made it fire in the
    /// same second bootstrap finished, before any client was configured.
    ///
    /// Only the negative case is asserted: letting the beacon fire would spawn a
    /// thread POSTing to the real headroom-web.
    #[tokio::test]
    #[serial]
    async fn local_backend_path_does_not_fire_first_optimized_request() {
        use std::sync::atomic::Ordering;

        let (backend_listener, backend_addr) = bind_ephemeral().await;
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            read_until_header_end(&mut sock).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        });
        backend_port::set(backend_addr.port());

        // Other tests in this serial group may have flipped the one-shot; clear
        // it so the assertion below is about this request and not test order.
        FIRST_OPTIMIZED_REQUEST_REPORTED.store(false, Ordering::Release);

        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        // Unroutable on purpose -- see the sibling test: a stray direct fallback
        // must fail fast locally instead of calling api.anthropic.com.
        let upstream_base = Arc::new("http://127.0.0.1:1".to_string());
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base,
            )
            .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(stream) = TcpStream::connect(intercept_addr).await {
                client = Some(stream);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("connect to intercept");
        client
            .write_all(b"GET /stats HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write stats probe");

        // The backend task completing proves the request was forwarded, so the
        // beacon's fire site was reached and the guard is what held it back.
        backend_task.await.expect("backend served the stats probe");

        assert!(
            !FIRST_OPTIMIZED_REQUEST_REPORTED.load(Ordering::Acquire),
            "/stats is the app polling itself, not client traffic"
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    /// Watching a `/readyz` relay must not change it: the answer still reaches
    /// the client, a delivered one is not counted as a failure, and an answer
    /// the backend never sent is. A stall is a failure only once the backend
    /// has started answering; before that it is the backend's latency.
    #[tokio::test]
    #[serial]
    async fn readyz_relay_is_delivered_and_an_empty_answer_counts_as_failed() {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncReadExt;

        let (backend_listener, backend_addr) = bind_ephemeral().await;
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            read_until_header_end(&mut sock).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            drop(sock);
            // Second probe: the backend hangs up without answering.
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            read_until_header_end(&mut sock).await;
            drop(sock);
            // Third: the backend answers only after the stall deadline.
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            read_until_header_end(&mut sock).await;
            tokio::time::sleep(super::READYZ_RELAY_STALL * 2).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            drop(sock);
            // Fourth: the answer starts in time and stalls in the relay.
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            read_until_header_end(&mut sock).await;
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n").await;
            tokio::time::sleep(super::READYZ_RELAY_STALL * 2).await;
            let _ = sock.write_all(b"Content-Length: 0\r\n\r\n").await;
        });
        backend_port::set(backend_addr.port());

        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                Arc::new("http://127.0.0.1:1".to_string()),
            )
            .await;
        });

        let probe = || async move {
            let mut client = None;
            for _ in 0..50 {
                if let Ok(stream) = TcpStream::connect(intercept_addr).await {
                    client = Some(stream);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let mut client = client.expect("connect to intercept");
            client
                .write_all(b"GET /readyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .expect("write readyz probe");
            let _ = client.shutdown().await;
            let mut answer = Vec::new();
            let _ = client.read_to_end(&mut answer).await;
            answer
        };
        let settled = |relays: u64| async move {
            for _ in 0..100 {
                if super::READYZ_RELAYS.load(Ordering::Acquire) >= relays {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("relay {relays} was never recorded");
        };

        let relays = super::READYZ_RELAYS.load(Ordering::Acquire);
        let failures = super::READYZ_RELAY_FAILURES.load(Ordering::Acquire);
        super::BACKEND_LAST_TRAFFIC_EPOCH.store(0, Ordering::Release);
        super::CLIENT_LAST_TRAFFIC_EPOCH.store(0, Ordering::Release);

        let answer = probe().await;
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{answer:?}");
        settled(relays + 1).await;
        // The watchdog still sees the answer; the idle update applier, fed the
        // tray's 5s /readyz poll, never went idle before this distinction.
        assert!(super::backend_traffic_within(Duration::from_secs(10)));
        assert!(!super::client_traffic_within(Duration::from_secs(10)));
        assert_eq!(
            super::READYZ_RELAY_FAILURES.load(Ordering::Acquire),
            failures
        );

        assert!(probe().await.is_empty());
        settled(relays + 2).await;
        assert_eq!(
            super::READYZ_RELAY_FAILURES.load(Ordering::Acquire),
            failures + 1
        );

        assert!(probe().await.starts_with(b"HTTP/1.1 200"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(super::READYZ_RELAYS.load(Ordering::Acquire), relays + 2);
        assert_eq!(
            super::READYZ_RELAY_FAILURES.load(Ordering::Acquire),
            failures + 1
        );

        assert!(probe().await.starts_with(b"HTTP/1.1 200"));
        settled(relays + 3).await;
        assert_eq!(
            super::READYZ_RELAY_FAILURES.load(Ordering::Acquire),
            failures + 2
        );

        backend_task.await.expect("backend served every probe");
        run_task.abort();
        backend_port::reset_for_tests();
    }

    /// Starts the intercept on a free port against the current backend port
    /// and `upstream_base`; returns its address and the task to abort.
    async fn start_intercept(upstream_base: String) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let addr = listener.local_addr().expect("intercept addr");
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let task = tokio::spawn(async move {
            accept_connections(
                listener,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                Arc::new(upstream_base),
            )
            .await;
        });
        for _ in 0..50 {
            if TcpStream::connect(addr).await.is_ok() {
                return (addr, task);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("intercept never came up");
    }

    /// RUST-GY: a backend that takes a request and never answers used to hold
    /// its in-flight permit forever. Once the relay has been idle for
    /// `RELAY_IDLE_LIMIT` the intercept closes both sides and the permit
    /// returns.
    #[tokio::test]
    #[serial]
    async fn idle_backend_relay_is_closed_and_frees_its_permit() {
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        let permits = super::backend_inflight().available_permits();

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(
                b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
            )
            .await
            .expect("write request");
        // The backend reads the request and then says nothing, ever.
        let (mut held, _) = timeout(Duration::from_secs(5), backend_listener.accept())
            .await
            .expect("forwarded to the backend")
            .expect("accept");
        let mut request = [0u8; 1024];
        let _ = held.read(&mut request).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            super::backend_inflight().available_permits(),
            permits - 1,
            "the relay holds a permit while it waits"
        );

        let mut response = Vec::new();
        timeout(Duration::from_secs(8), client.read_to_end(&mut response))
            .await
            .expect("the idle relay is closed")
            .expect("read to end");
        assert!(
            response.is_empty(),
            "{}",
            String::from_utf8_lossy(&response)
        );
        let backend_eof = timeout(Duration::from_secs(2), held.read(&mut request))
            .await
            .expect("the backend side is closed too");
        assert!(matches!(backend_eof, Ok(0) | Err(_)));
        assert_eq!(super::backend_inflight().available_permits(), permits);

        task.abort();
        backend_port::reset_for_tests();
    }

    /// RUST-QA: a `/readyz` answer whose backend close never arrives ends at
    /// `READYZ_RELAY_LIMIT`, before the idle limit, and is a stalled relay.
    #[tokio::test]
    #[serial]
    async fn readyz_relay_without_a_backend_close_ends_at_its_limit() {
        use std::sync::atomic::Ordering;

        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        let permits = super::backend_inflight().available_permits();
        let idle_closed = super::IDLE_RELAYS_CLOSED.load(Ordering::Acquire);
        let failures = super::READYZ_RELAY_FAILURES.load(Ordering::Acquire);

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write readyz probe");
        let _ = client.shutdown().await;
        // The backend answers and keeps its socket open.
        let (mut held, _) = timeout(Duration::from_secs(5), backend_listener.accept())
            .await
            .expect("forwarded to the backend")
            .expect("accept");
        read_until_header_end(&mut held).await;
        held.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("answer");

        let mut answer = Vec::new();
        timeout(super::RELAY_IDLE_LIMIT, client.read_to_end(&mut answer))
            .await
            .expect("the relay ends before the idle limit")
            .expect("read to end");
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{answer:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(super::backend_inflight().available_permits(), permits);
        assert_eq!(
            super::IDLE_RELAYS_CLOSED.load(Ordering::Acquire),
            idle_closed
        );
        assert_eq!(
            super::READYZ_RELAY_FAILURES.load(Ordering::Acquire),
            failures + 1
        );

        drop(held);
        task.abort();
        backend_port::reset_for_tests();
    }

    /// RUST-QA: a sleep showed as a long-open idle relay on Windows. Only a
    /// check that came over a minute late reads as a sleep.
    #[test]
    fn idle_check_reads_only_a_late_check_as_a_sleep() {
        let check = super::RELAY_IDLE_CHECK.as_millis() as u64;
        assert!(!super::idle_check_slept(1_000, 1_000 + check));
        assert!(!super::idle_check_slept(1_000, 1_000 + check + 59_000));
        assert!(super::idle_check_slept(1_000, 1_000 + check + 61_000));
        // A wall clock stepped back is not a sleep.
        assert!(!super::idle_check_slept(100_000, 1_000));
    }

    /// A relay quiet for less than `RELAY_IDLE_LIMIT` is never closed, even
    /// when the quiet spell straddles two second boundaries. Stamped in whole
    /// seconds, a 1.5s stall that began just before a boundary read as 2s idle
    /// and the relay was cut mid-answer.
    #[tokio::test]
    #[serial]
    async fn a_relay_quiet_for_less_than_the_idle_limit_is_not_closed() {
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(
                b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
            )
            .await
            .expect("write request");
        let (mut backend, _) = timeout(Duration::from_secs(5), backend_listener.accept())
            .await
            .expect("forwarded to the backend")
            .expect("accept");
        let mut request = [0u8; 1024];
        let _ = backend.read(&mut request).await;
        // Start the stall 50-100ms before a wall-clock second ends.
        let into_second = super::now_epoch_millis() % 1000;
        let wait = (1900 - into_second) % 1000;
        tokio::time::sleep(Duration::from_millis(wait)).await;
        backend
            .write_all(b"HTTP/1.1 200 OK\r\n")
            .await
            .expect("first line");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let _ = backend
            .write_all(b"Content-Length: 2\r\nConnection: close\r\n\r\nok")
            .await;
        drop(backend);

        let mut response = Vec::new();
        timeout(Duration::from_secs(8), client.read_to_end(&mut response))
            .await
            .expect("relay finished")
            .expect("read to end");
        assert!(
            response.ends_with(b"\r\n\r\nok"),
            "{}",
            String::from_utf8_lossy(&response)
        );

        task.abort();
        backend_port::reset_for_tests();
    }

    /// A client that never closes after a complete response (its close lost
    /// on the host, RUST-GY) gets the response and its permit back within
    /// `RESPONSE_DONE_GRACE`, not the idle limit.
    #[tokio::test]
    #[serial]
    async fn a_finished_response_frees_its_permit_though_the_client_stays_open() {
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        let permits = super::backend_inflight().available_permits();

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(
                b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
            )
            .await
            .expect("write request");
        let (mut backend, _) = timeout(Duration::from_secs(5), backend_listener.accept())
            .await
            .expect("forwarded to the backend")
            .expect("accept");
        let mut request = [0u8; 1024];
        let _ = backend.read(&mut request).await;
        backend
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .expect("respond");
        drop(backend);

        // The client keeps its socket open and never sends EOF.
        let mut response = Vec::new();
        timeout(Duration::from_secs(1), client.read_to_end(&mut response))
            .await
            .expect("the response ends")
            .expect("read to end");
        assert!(
            response.ends_with(b"ok"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(
            super::backend_inflight().available_permits(),
            permits,
            "the permit returns well before the idle limit"
        );

        task.abort();
        backend_port::reset_for_tests();
    }

    /// The same for a Codex models fetch, whose lite-flag rewrite splice is
    /// separate from the plain one.
    #[tokio::test]
    #[serial]
    async fn a_finished_models_fetch_frees_its_permit_though_the_client_stays_open() {
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        let permits = super::backend_inflight().available_permits();

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write request");
        let (mut backend, _) = timeout(Duration::from_secs(5), backend_listener.accept())
            .await
            .expect("forwarded to the backend")
            .expect("accept");
        let mut request = [0u8; 1024];
        let _ = backend.read(&mut request).await;
        backend
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"models\":[]}",
            )
            .await
            .expect("respond");
        drop(backend);

        let mut response = Vec::new();
        timeout(Duration::from_secs(1), client.read_to_end(&mut response))
            .await
            .expect("the response ends")
            .expect("read to end");
        assert!(
            response.ends_with(b"{\"models\":[]}"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(
            super::backend_inflight().available_permits(),
            permits,
            "the permit returns well before the idle limit"
        );

        task.abort();
        backend_port::reset_for_tests();
    }

    /// With the in-flight cap full, Codex goes direct to its provider instead
    /// of getting the 503 it shows as "Reconnecting... n/5"; Claude Code, which
    /// retries a 503 transparently, still gets one.
    #[tokio::test]
    #[serial]
    async fn a_full_inflight_cap_sends_codex_direct() {
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (upstream_listener, upstream_addr) = bind_ephemeral().await;
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        let (addr, task) =
            start_intercept(format!("http://127.0.0.1:{}", upstream_addr.port())).await;
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() =
            Some(format!("http://127.0.0.1:{}", upstream_addr.port()));
        let inflight = super::backend_inflight();
        let all = inflight
            .clone()
            .try_acquire_many_owned(inflight.available_permits() as u32)
            .expect("take every permit");

        let send = |request: &'static [u8]| async move {
            let mut client = TcpStream::connect(addr).await.expect("connect");
            client.write_all(request).await.expect("write");
            let mut response = Vec::new();
            let _ = timeout(Duration::from_secs(5), client.read_to_end(&mut response)).await;
            String::from_utf8_lossy(&response).into_owned()
        };
        let codex = send(
            b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nChatGPT-Account-Id: acct_1\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let claude =
            send(b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n")
                .await;
        drop(all);
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = None;

        assert!(codex.starts_with("HTTP/1.1 200"), "codex: {codex:?}");
        assert!(claude.starts_with("HTTP/1.1 503"), "claude: {claude:?}");
        assert!(
            timeout(Duration::from_millis(200), backend_listener.accept())
                .await
                .is_err(),
            "nothing reaches the saturated backend"
        );

        task.abort();
        backend_port::reset_for_tests();
    }

    #[test]
    fn codex_zstd_size_probe_is_bounded_and_tolerates_bad_frames() {
        let body = zstd::stream::encode_all(&b"image history"[..], 1).unwrap();
        assert_eq!(super::zstd_body_exceeds_limit(&body, 13), Some(false));
        assert_eq!(super::zstd_body_exceeds_limit(&body, 12), Some(true));
        assert_eq!(super::zstd_body_exceeds_limit(b"not zstd", 12), None);
        let another = zstd::stream::encode_all(&b"more images"[..], 1).unwrap();
        let joined = [body, another].concat();
        assert_eq!(super::zstd_body_exceeds_limit(&joined, 13), Some(true));
    }

    #[tokio::test]
    #[serial]
    async fn fitting_zstd_codex_body_stays_on_backend() {
        let compressed = zstd::stream::encode_all(&b"small image history"[..], 1).unwrap();
        let expected_len = compressed.len();
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            let mut received = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = sock.read(&mut tmp).await.expect("read backend request");
                assert!(n > 0, "request ended before its body");
                received.extend_from_slice(&tmp[..n]);
                if let Some(end) = find_header_end(&received) {
                    if received.len() >= end + 4 + expected_len {
                        break;
                    }
                }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("respond backend");
            received
        });
        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = Some("http://127.0.0.1:1".to_string());
        let mut client = TcpStream::connect(addr).await.expect("connect intercept");
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nChatGPT-Account-Id: acct_1\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        );
        client.write_all(head.as_bytes()).await.expect("send head");
        client.write_all(&compressed).await.expect("send body");
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut response))
            .await
            .expect("backend response completes")
            .expect("read backend response");
        let received = timeout(Duration::from_secs(1), backend_task)
            .await
            .expect("backend completed")
            .expect("backend task");
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = None;

        let end = find_header_end(&received).expect("backend headers");
        let forwarded_head = String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
        assert!(forwarded_head.contains("x-client: codex"));
        assert_eq!(&received[end + 4..], compressed.as_slice());
        assert!(response.starts_with(b"HTTP/1.1 200"));

        task.abort();
        backend_port::reset_for_tests();
    }

    /// A Codex request that would cross the Python decoder's 1 GiB ceiling
    /// goes to the account's Codex upstream with its zstd bytes unchanged.
    #[tokio::test]
    #[serial]
    async fn oversized_decoded_codex_body_bypasses_backend_without_reencoding() {
        use std::io::Write;

        // Streaming encoding matches Codex's size-unknown zstd frame. The
        // compressed body stays tiny, so this test does not allocate 1 GiB.
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        let chunk = [b'x'; 64 * 1024];
        for _ in 0..=(super::MAX_CODEX_DECODED_BODY / chunk.len()) {
            encoder.write_all(&chunk).unwrap();
        }
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < 64 * 1024);

        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let (upstream_listener, upstream_addr) = bind_ephemeral().await;
        let upstream_task = tokio::spawn(async move {
            let (mut sock, _) = upstream_listener.accept().await.expect("upstream accept");
            let mut received = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.expect("read upstream request");
                assert!(n > 0, "request ended before its body");
                received.extend_from_slice(&tmp[..n]);
                if let Some(end) = find_header_end(&received) {
                    let head = String::from_utf8_lossy(&received[..end]);
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::to_string)
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .expect("forwarded content length");
                    if received.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .expect("respond upstream");
            received
        });

        let (addr, task) = start_intercept("http://127.0.0.1:1".to_string()).await;
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() =
            Some(format!("http://127.0.0.1:{}", upstream_addr.port()));
        let mut client = TcpStream::connect(addr).await.expect("connect intercept");
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nChatGPT-Account-Id: acct_1\r\nContent-Encoding: zstd\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        );
        client.write_all(head.as_bytes()).await.expect("send head");
        client.write_all(&compressed).await.expect("send zstd body");
        let mut response = Vec::new();
        timeout(Duration::from_secs(10), client.read_to_end(&mut response))
            .await
            .expect("direct response completes")
            .expect("read direct response");
        let received = timeout(Duration::from_secs(1), upstream_task)
            .await
            .expect("upstream completed")
            .expect("upstream task");
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = None;

        let end = find_header_end(&received).expect("upstream headers");
        let forwarded_head = String::from_utf8_lossy(&received[..end]).to_ascii_lowercase();
        assert!(forwarded_head.starts_with("post /responses http/1.1"));
        assert!(forwarded_head.contains("content-encoding: zstd"));
        assert!(forwarded_head.contains("chatgpt-account-id: acct_1"));
        assert_eq!(&received[end + 4..], compressed.as_slice());
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(
            timeout(Duration::from_millis(200), backend_listener.accept())
                .await
                .is_err(),
            "oversized decoded body must not reach Headroom backend"
        );

        task.abort();
        backend_port::reset_for_tests();
    }

    /// Start the intercept on a free port with no gates armed.
    async fn start_plain_intercept() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                Arc::new("http://127.0.0.1:1".to_string()),
            )
            .await;
        });
        (intercept_addr, run_task)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn intercept_fixture_reserves_its_address_before_serving() {
        let (addr, run_task) = start_plain_intercept().await;
        // The task cannot poll until this test yields. A second process can
        // claim the fixture's port here if startup released the listener.
        let competitor = std::net::TcpListener::bind(addr);
        run_task.abort();
        assert!(competitor.is_err(), "{addr} was released before serving");
    }

    async fn connect_with_retry(addr: SocketAddr) -> TcpStream {
        for _ in 0..50 {
            if let Ok(stream) = TcpStream::connect(addr).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("connect to intercept");
    }

    const CODEX_WS_HANDSHAKE: &[u8] = b"GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";

    /// Codex's WebSocket reaches the backend, which compresses each turn's
    /// frame. Control frames can arrive together, and a real message can be
    /// shorter than one ping and split across reads.
    #[tokio::test]
    #[serial]
    async fn codex_websocket_handshake_is_relayed_to_the_backend() {
        let codex_requests_today = || {
            let today = crate::storage::user_day(chrono::Local::now())
                .format("%Y-%m-%d")
                .to_string();
            crate::usage_counters::recent_days()
                .get(&today)
                .and_then(|d| d.client_requests.get("codex").copied())
                .unwrap_or(0)
        };
        let codex_before = codex_requests_today();
        let mut ping = [0u8; 131];
        ping[..2].copy_from_slice(&[0x89, 0x80 | 125]);
        let pings = [ping, ping].concat();
        let mut pong = [0u8; 127];
        pong[..2].copy_from_slice(&[0x8a, 125]);
        let payload = br#"{"type":"response.create","input":"hi"}"#;
        let turn = [
            &[0x81, 0x80 | payload.len() as u8, 0, 0, 0, 0],
            &payload[..],
        ]
        .concat();
        let expected_pings = pings.clone();
        let expected_turn = turn.clone();
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        backend_port::set(backend_addr.port());
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            let head = read_until_header_end(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .await
            .expect("backend 101");
            let mut received = vec![0u8; expected_pings.len()];
            sock.read_exact(&mut received)
                .await
                .expect("pings from client");
            assert_eq!(received, expected_pings);
            sock.write_all(&pong).await.expect("pong to client");
            let mut received = vec![0u8; expected_turn.len()];
            sock.read_exact(&mut received[..1])
                .await
                .expect("first byte");
            sock.write_all(&pong).await.expect("confirm first byte");
            sock.read_exact(&mut received[1..])
                .await
                .expect("rest of turn");
            assert_eq!(received, expected_turn);
            sock.read_exact(&mut received).await.expect("second turn");
            assert_eq!(received, expected_turn);
            head
        });
        let (intercept_addr, run_task) = start_plain_intercept().await;

        let mut client = connect_with_retry(intercept_addr).await;
        client
            .write_all(CODEX_WS_HANDSHAKE)
            .await
            .expect("write handshake");
        let head = timeout(Duration::from_secs(5), read_until_header_end(&mut client))
            .await
            .expect("101 arrives");
        assert!(
            head.starts_with(b"HTTP/1.1 101 "),
            "{}",
            String::from_utf8_lossy(&head)
        );
        client.write_all(&pings).await.expect("pings");
        let mut echoed = [0u8; 127];
        timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
            .await
            .expect("pong relayed back")
            .expect("read pong");
        assert_eq!(echoed, pong);
        assert_eq!(
            codex_requests_today(),
            codex_before,
            "handshake and coalesced pings"
        );
        client.write_all(&turn[..1]).await.expect("first byte");
        timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
            .await
            .expect("first byte reached the backend")
            .expect("read pong");
        client.write_all(&turn[1..]).await.expect("rest of turn");
        client.write_all(&turn).await.expect("second turn");

        let forwarded = String::from_utf8_lossy(&backend_task.await.expect("backend task"))
            .to_ascii_lowercase();
        assert!(forwarded.starts_with("get /v1/responses "), "{forwarded}");
        assert!(forwarded.contains("upgrade: websocket"), "{forwarded}");
        assert!(forwarded.contains("x-client: codex"), "{forwarded}");
        assert_eq!(
            codex_requests_today(),
            codex_before + 1,
            "one socket, one request"
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    /// With the backend down the handshake would go direct, which cannot relay
    /// an upgrade: 426 moves the Codex session to HTTPS instead.
    #[tokio::test]
    #[serial]
    async fn codex_websocket_handshake_gets_426_when_it_would_go_direct() {
        // Port 1: see intercept_falls_back_direct_when_backend_is_unreachable.
        backend_port::set(1);
        let (intercept_addr, run_task) = start_plain_intercept().await;

        let mut client = connect_with_retry(intercept_addr).await;
        client
            .write_all(CODEX_WS_HANDSHAKE)
            .await
            .expect("write handshake");
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut response))
            .await
            .expect("intercept answers and closes")
            .expect("read response");
        assert!(
            response.starts_with(b"HTTP/1.1 426 "),
            "{}",
            String::from_utf8_lossy(&response)
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    #[tokio::test]
    #[serial]
    async fn non_codex_websocket_handshake_is_tunneled_to_the_direct_upstream() {
        backend_port::reset_for_tests();
        let (upstream, upstream_addr) = bind_ephemeral().await;
        let upstream_task = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.expect("upstream accept");
            let head = read_until_header_end(&mut socket).await;
            assert!(head.starts_with(b"GET /v1/messages "));
            socket.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .expect("upstream 101");
            let mut frame = [0; 5];
            socket.read_exact(&mut frame).await.expect("client frame");
            socket.write_all(&frame).await.expect("echo client frame");
        });
        let (intercept_addr, run_task) = start_intercept(format!("http://{upstream_addr}")).await;
        let mut client = TcpStream::connect(intercept_addr).await.expect("intercept");
        client.write_all(
            b"GET /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await
        .expect("write handshake");
        let head = timeout(Duration::from_secs(5), read_until_header_end(&mut client))
            .await
            .expect("upgrade response");
        assert!(head.starts_with(b"HTTP/1.1 101 "), "{head:?}");
        client.write_all(b"frame").await.expect("write frame");
        let mut echoed = [0; 5];
        timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
            .await
            .expect("echo response")
            .expect("read echo");
        assert_eq!(&echoed, b"frame");

        upstream_task.await.expect("upstream task");
        run_task.abort();
    }

    #[tokio::test]
    #[serial]
    async fn intercept_falls_back_direct_when_backend_is_unreachable() {
        // A backend port nothing listens on. Port 1, not a freed ephemeral
        // port: under nextest a parallel test process's bind(0) can take that
        // port back, and its listener then answers in place of the fallback.
        backend_port::set(1);

        // Mock upstream: answers 200 to whatever arrives. API traffic must
        // land here (per-request direct fallback) instead of getting a 502.
        let (upstream_listener, upstream_addr) = bind_ephemeral().await;
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let slot_for_run = token_slot.clone();
        let bypass_for_run: BypassFlag = Arc::new(AtomicBool::new(false));
        let upstream_base = Arc::new(format!("http://127.0.0.1:{}", upstream_addr.port()));
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                slot_for_run,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass_for_run,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base,
            )
            .await;
        });

        let read_response = |mut client: TcpStream| async move {
            let mut response = Vec::new();
            let mut tmp = [0u8; 256];
            let _ = timeout(Duration::from_secs(5), async {
                loop {
                    let n = client.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    response.extend_from_slice(&tmp[..n]);
                    if response.len() >= 16 {
                        break;
                    }
                }
            })
            .await;
            response
        };

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("intercept reachable");

        let counts_before = intercept_request_counts();

        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n\r\n",
            intercept_addr.port()
        );
        client
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let response = read_response(client).await;
        let response_str = std::str::from_utf8(&response).unwrap_or("");
        assert!(
            response_str.starts_with("HTTP/1.1 200"),
            "expected direct-to-upstream 200 fallback, got: {response_str:?}"
        );

        // The passthrough forward must still count as provider-bound traffic
        // (paywall-first setup verification relies on this with no backend).
        let counts_after_api = intercept_request_counts();
        assert_eq!(
            counts_after_api["claude-code"] - counts_before["claude-code"],
            1,
            "claude-code counter should increment on passthrough forward"
        );
        assert_eq!(
            counts_after_api["codex"], counts_before["codex"],
            "codex counter should not move for an Anthropic-path request"
        );

        // ChatGPT-authenticated Codex forwards to chatgpt.com's Codex backend,
        // where its OAuth token is valid. It used to be answered 503 and left
        // to retry until the Python backend returned, which on a first launch
        // is a minute or more of the setup wizard's test message failing in
        // Codex while Claude Code passed through direct and looked fine.
        // Pointed at the local mock: a test must never call the real host.
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() =
            Some(format!("http://127.0.0.1:{}", upstream_addr.port()));
        let mut codex_client = TcpStream::connect(intercept_addr)
            .await
            .expect("codex connect");
        codex_client
            .write_all(
                b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nChatGPT-Account-Id: acct_1\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .expect("write codex request");
        let response = read_response(codex_client).await;
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = None;
        let response_str = std::str::from_utf8(&response).unwrap_or("");
        assert!(
            response_str.starts_with("HTTP/1.1 200"),
            "expected ChatGPT Codex to forward direct, got: {response_str:?}"
        );
        let counts_after_codex = intercept_request_counts();
        assert_eq!(
            counts_after_codex["codex"] - counts_after_api["codex"],
            1,
            "codex counter should increment on retryable fallback"
        );
        assert_eq!(
            counts_after_codex["claude-code"], counts_after_api["claude-code"],
            "claude-code counter should not move for Codex request"
        );

        // Codex's image calls are Codex: forwarded to chatgpt.com, counted
        // as codex, never sent to Anthropic or counted as Claude Code.
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() =
            Some(format!("http://127.0.0.1:{}", upstream_addr.port()));
        let mut images_client = TcpStream::connect(intercept_addr)
            .await
            .expect("images connect");
        images_client
            .write_all(
                b"POST /v1/images/edits HTTP/1.1\r\nHost: 127.0.0.1\r\nChatGPT-Account-Id: acct_1\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .expect("write images request");
        let response = read_response(images_client).await;
        *super::CHATGPT_CODEX_BASE_OVERRIDE.lock() = None;
        assert!(
            std::str::from_utf8(&response)
                .unwrap_or("")
                .starts_with("HTTP/1.1 200"),
            "expected the image call to forward direct to ChatGPT"
        );
        let counts_after_images = intercept_request_counts();
        assert_eq!(
            counts_after_images["codex"] - counts_after_codex["codex"],
            1,
            "an OpenAI image call should count as codex"
        );
        assert_eq!(
            counts_after_images["claude-code"], counts_after_codex["claude-code"],
            "an OpenAI image call must not count as claude-code"
        );

        // Local proxy paths (health probes, stats) must NOT leak upstream on
        // fallback: the boot-time readyz poll would otherwise flap green and
        // real probes would generate provider traffic every 250ms.
        let mut probe_client = TcpStream::connect(intercept_addr)
            .await
            .expect("probe connect");
        probe_client
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write probe");
        let response = read_response(probe_client).await;
        let response_str = std::str::from_utf8(&response).unwrap_or("");
        assert!(
            response_str.starts_with("HTTP/1.1 503"),
            "expected local 503 for /readyz on fallback, got: {response_str:?}"
        );

        // Probes are not client traffic: local paths must not count.
        let counts_after_probe = intercept_request_counts();
        assert_eq!(
            counts_after_probe["claude-code"], counts_after_api["claude-code"],
            "/readyz probe must not increment the claude-code counter"
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    #[tokio::test]
    #[serial]
    async fn grok_sends_only_inference_to_the_backend() {
        // The backend's /v1/models route ignores x-headroom-base-url and sent
        // grok's catalog fetch to api.openai.com with the grok token.
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = backend_listener.accept().await {
                let seen_tx = seen_tx.clone();
                tokio::spawn(async move {
                    let head = read_until_header_end(&mut sock).await;
                    let line = String::from_utf8_lossy(&head);
                    let _ = seen_tx.send(line.lines().next().unwrap_or("").to_string());
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        backend_port::set(backend_addr.port());

        // A loopback upstream, which the direct forwarder refuses (503), so the
        // direct path is observable without touching the network.
        let send = |request: &'static [u8]| async move {
            let (intercept_listener, intercept_addr) = bind_ephemeral().await;
            let mut client = TcpStream::connect(intercept_addr)
                .await
                .expect("client connect");
            let (accepted, _) = intercept_listener.accept().await.expect("accept");
            let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
            tokio::spawn(super::handle(
                accepted,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                Arc::new("https://api.anthropic.com".to_string()),
            ));
            client.write_all(request).await.expect("write request");
            let mut response = Vec::new();
            let _ = timeout(Duration::from_secs(5), client.read_to_end(&mut response)).await;
            response
        };

        let models = send(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: grok-shell/1.0.46 (windows; x86_64)\r\nx-headroom-base-url: http://127.0.0.1:9\r\n\r\n").await;
        let traces = send(b"POST /v1/traces HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: OTel-OTLP-Exporter-Rust/0.32.0\r\nx-xai-token-auth: xai-grok-cli\r\nx-headroom-base-url: http://127.0.0.1:9\r\nContent-Length: 0\r\n\r\n").await;
        let inference = send(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: grok-shell/1.0.46 (windows; x86_64)\r\nx-headroom-base-url: http://127.0.0.1:9\r\nContent-Length: 0\r\n\r\n").await;
        backend_port::reset_for_tests();

        assert!(
            models.starts_with(b"HTTP/1.1 503"),
            "{}",
            String::from_utf8_lossy(&models)
        );
        assert!(
            traces.starts_with(b"HTTP/1.1 503"),
            "{}",
            String::from_utf8_lossy(&traces)
        );
        assert!(
            inference.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&inference)
        );
        let mut seen = Vec::new();
        while let Ok(line) = seen_rx.try_recv() {
            seen.push(line);
        }
        assert_eq!(seen, vec!["POST /v1/responses HTTP/1.1".to_string()]);
    }

    #[tokio::test]
    #[serial]
    async fn intercept_goes_direct_until_the_backend_port_is_selected() {
        // Something already listens where the backend port points (Orca's
        // mobile server, a dev server on 6768) before tool_manager has probed
        // and selected the port. It is not our backend: the request must go
        // direct and never reach it.
        // Records what reaches it; other tests' health probes may land here
        // too (the port is global), so only the client request counts.
        let (foreign_listener, foreign_addr) = bind_ephemeral().await;
        let foreign_got_request = Arc::new(AtomicBool::new(false));
        let got_request = foreign_got_request.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = foreign_listener.accept().await {
                let got_request = got_request.clone();
                tokio::spawn(async move {
                    let head = read_until_header_end(&mut sock).await;
                    if head.starts_with(b"POST /v1/messages") {
                        got_request.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });
        backend_port::point_unselected_for_tests(foreign_addr.port());

        let (upstream_listener, upstream_addr) = bind_ephemeral().await;
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = upstream_listener.accept().await {
                tokio::spawn(async move {
                    let _ = read_until_header_end(&mut sock).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let (intercept_listener, intercept_addr) = bind_ephemeral().await;
        let mut client = TcpStream::connect(intercept_addr)
            .await
            .expect("client connect");
        let (accepted, _) = intercept_listener.accept().await.expect("accept");
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        tokio::spawn(super::handle(
            accepted,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            fresh_bearer_tx,
            Arc::new(format!("http://127.0.0.1:{}", upstream_addr.port())),
        ));
        client
            .write_all(
                b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .expect("write request");
        let mut response = Vec::new();
        let mut tmp = [0u8; 256];
        let _ = timeout(Duration::from_secs(5), async {
            while response.len() < 16 {
                let n = client.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                response.extend_from_slice(&tmp[..n]);
            }
        })
        .await;
        backend_port::reset_for_tests();

        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "expected the direct 200, got: {response:?}"
        );
        assert!(
            !foreign_got_request.load(std::sync::atomic::Ordering::SeqCst),
            "the request reached a listener on the unselected backend port"
        );
    }

    #[test]
    fn parse_request_head_extracts_method_path_and_content_length() {
        let buf = b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nAuthorization: Bearer abc\r\nContent-Length: 42\r\n\r\n";
        let parsed = parse_request_head(buf).expect("parsed");
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.path, "/v1/messages");
        assert_eq!(parsed.content_length, Some(42));
        assert!(parsed
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer abc"));
    }

    #[test]
    fn parse_request_head_handles_missing_content_length() {
        let buf = b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let parsed = parse_request_head(buf).expect("parsed");
        assert_eq!(parsed.method, "GET");
        assert_eq!(parsed.path, "/v1/models");
        assert_eq!(parsed.content_length, None);
    }

    #[test]
    fn parse_request_head_returns_none_for_garbage() {
        // Only one token before \r\n -> no path -> None.
        let buf = b"NOTHTTP\r\n\r\n";
        assert!(parse_request_head(buf).is_none());
    }

    #[test]
    fn prompt_request_head_matches_real_prompts_only() {
        let head = |method: &str, path: &str, content_length: Option<usize>| ParsedRequestHead {
            method: method.into(),
            path: path.into(),
            headers: Vec::new(),
            content_length,
        };
        // Real prompts: prompt-sized completion POSTs, query string allowed.
        assert!(is_prompt_request_head(&head(
            "POST",
            "/v1/messages?beta=true",
            Some(20_000)
        )));
        assert!(is_prompt_request_head(&head(
            "POST",
            "/v1/messages",
            Some(8192)
        )));
        assert!(is_prompt_request_head(&head(
            "POST",
            "/v1/responses",
            Some(30_000)
        )));
        assert!(is_prompt_request_head(&head(
            "POST",
            "/v1/chat/completions",
            Some(9000)
        )));
        // Startup noise: tiny quota ping, models fetch.
        assert!(!is_prompt_request_head(&head(
            "POST",
            "/v1/messages",
            Some(500)
        )));
        assert!(!is_prompt_request_head(&head("GET", "/v1/models", None)));
        // count_tokens carries a full conversation but is not a prompt.
        assert!(!is_prompt_request_head(&head(
            "POST",
            "/v1/messages/count_tokens?beta=true",
            Some(50_000)
        )));
        // Chunked body (no Content-Length): skip, next prompt fires it.
        assert!(!is_prompt_request_head(&head("POST", "/v1/messages", None)));
    }

    #[test]
    fn stamp_codex_client_header_inserts_last_header() {
        let mut buf =
            b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nUser-Agent: codex_vscode/1.0\r\n\r\n"
                .to_vec();
        stamp_codex_client_header(&mut buf);
        let parsed = parse_request_head(&buf).expect("still a valid request head");
        assert_eq!(parsed.path, "/v1/responses");
        assert!(
            parsed
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-client") && v == "codex"),
            "X-Client: codex should be present: {:?}",
            parsed.headers
        );
        // Header block stays well-formed (single blank-line terminator).
        assert!(buf.ends_with(b"X-Client: codex\r\n\r\n"));
        assert_eq!(buf.windows(4).filter(|w| *w == b"\r\n\r\n").count(), 1);
    }

    #[test]
    fn stamp_client_header_stamps_opencode() {
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\n\r\n".to_vec();
        stamp_client_header(&mut buf, b"X-Client: opencode\r\n");
        assert!(buf.ends_with(b"X-Client: opencode\r\n\r\n"));
        // Second stamp (e.g. the codex path-based branch) must not double up.
        stamp_codex_client_header(&mut buf);
        assert_eq!(
            buf.windows(b"X-Client".len())
                .filter(|w| *w == b"X-Client")
                .count(),
            1
        );
    }

    #[test]
    fn intercept_request_counts_exposes_all_agent_keys() {
        let counts = intercept_request_counts();
        for key in ["claude-code", "codex", "opencode", "grok-build"] {
            assert!(counts.contains_key(key), "missing agent key {key}");
        }
    }

    #[test]
    fn grok_trace_exporter_is_grok_and_only_inference_reaches_the_backend() {
        // Grok 1.0.46's OTel exporter: no grok UA, but the xAI headers and the
        // grok token, which went to Anthropic as Claude Code.
        let traces = b"POST /v1/traces HTTP/1.1\r\nUser-Agent: OTel-OTLP-Exporter-Rust/0.32.0\r\nx-xai-token-auth: xai-grok-cli\r\nx-grok-client-version: 1.0.46\r\nAuthorization: Bearer eyJ0eXAiOiJhdCtqd3QifQ.x.y\r\n\r\n";
        assert!(is_grok_request(traces));
        // The interactive TUI prefixes its client name, so a `grok-shell/`
        // prefix check sent its inference to OpenAI (401 invalid_issuer,
        // user report 2026-10-06). Headers as captured from grok 1.0.46.
        assert!(is_grok_request(
            b"POST /v1/responses HTTP/1.1\r\nUser-Agent: grok-pager/1.0.46 grok-shell/1.0.46 (windows; x86_64)\r\nx-grok-client-version: 1.0.46\r\nx-grok-client-mode: interactive\r\nx-xai-token-auth: xai-grok-cli\r\n\r\n"
        ));
        assert!(is_grok_request(
            b"GET /v1/models HTTP/1.1\r\nUser-Agent: grok-shell/1.0.46 (windows; x86_64)\r\n\r\n"
        ));
        assert!(!is_grok_request(
            b"POST /v1/messages HTTP/1.1\r\nUser-Agent: claude-cli/2.1.289 (external, cli)\r\n\r\n"
        ));

        for path in [
            "/v1/responses",
            "/v1/chat/completions",
            "/v1/messages?beta=true",
        ] {
            assert!(is_grok_inference_path(path), "{path}");
        }
        for path in [
            "/v1/models",
            "/v1/models/grok-4.7",
            "/v1/traces",
            "/v1/settings",
            "/v1/responses/compact",
        ] {
            assert!(!is_grok_inference_path(path), "{path}");
        }
    }

    #[test]
    fn grok_upstream_follows_the_credential_kind() {
        // `grok login` session token (auth.x.ai JWT): the CLI's own default.
        assert_eq!(
            grok_upstream_header(Some("eyJ0eXAiOiJhdCtqd3QifQ.x.y")),
            b"x-headroom-base-url: https://cli-chat-proxy.grok.com\r\n"
        );
        // No bearer (startup /v1/settings probe): same default.
        assert_eq!(
            grok_upstream_header(None),
            b"x-headroom-base-url: https://cli-chat-proxy.grok.com\r\n"
        );
        // xAI API key: the public API.
        assert_eq!(
            grok_upstream_header(Some("xai-abc123")),
            b"x-headroom-base-url: https://api.x.ai\r\n"
        );
    }

    #[test]
    fn ollama_codex_key_goes_to_the_launchers_proxy() {
        // The launcher's URL on a custom OLLAMA_HOST is kept.
        assert_eq!(
            ollama_codex_direct_base(Some("http://10.0.0.5:11434/api/codex/v1/")),
            "http://10.0.0.5:11434/api/codex"
        );
        // Nothing preserved, or a gateway that is not Ollama's: the default.
        for preserved in [None, Some("https://gateway.example/v1")] {
            assert_eq!(
                ollama_codex_direct_base(preserved),
                "http://127.0.0.1:11434/api/codex"
            );
        }
    }

    #[test]
    fn alias_unversioned_messages_path_adds_v1_only_to_messages_paths() {
        let rewrite = |line: &str| {
            let mut buf = format!("{line}\r\nHost: 127.0.0.1\r\n\r\n").into_bytes();
            alias_unversioned_messages_path(&mut buf);
            String::from_utf8(buf).unwrap()
        };
        // The Kilo Code / @ai-sdk/anthropic shapes.
        assert!(rewrite("POST /messages HTTP/1.1").starts_with("POST /v1/messages HTTP/1.1\r\n"));
        assert!(rewrite("POST /messages?beta=true HTTP/1.1")
            .starts_with("POST /v1/messages?beta=true HTTP/1.1\r\n"));
        assert!(rewrite("POST /messages/count_tokens HTTP/1.1")
            .starts_with("POST /v1/messages/count_tokens HTTP/1.1\r\n"));
        // Already versioned, or only sharing the prefix: unchanged.
        for line in [
            "POST /v1/messages?beta=true HTTP/1.1",
            "POST /messagesx HTTP/1.1",
            "GET /readyz HTTP/1.1",
        ] {
            assert!(rewrite(line).starts_with(&format!("{line}\r\n")), "{line}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn messages_alias_preserves_explicit_gateway_routes() {
        let (backend, address) = bind_ephemeral().await;
        backend_port::set(address.port());
        let (intercept, task) = start_plain_intercept().await;
        let gateway = "X-Headroom-Base-URL: https://127.0.0.1:1\r\n";
        let cases = [
            ("/messages?beta=true", "", "/v1/messages?beta=true"),
            ("/messages?beta=true", gateway, "/messages?beta=true"),
            ("/messages/batches", gateway, "/messages/batches"),
        ];
        let received = timeout(Duration::from_secs(5), async {
            let mut requests = Vec::new();
            for (path, route, _) in cases {
                let mut client = TcpStream::connect(intercept).await.unwrap();
                let request = format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: kilo/test\r\n{route}Content-Length: 2\r\n\r\n{{}}"
                );
                client.write_all(request.as_bytes()).await.unwrap();
                // Other tests can probe the process-wide backend port.
                let (mut socket, mut buf) = loop {
                    let (mut socket, _) = backend.accept().await.unwrap();
                    let buf = read_until_header_end(&mut socket).await;
                    if extract_header_value(&buf, "user-agent").as_deref() == Some("kilo/test") {
                        break (socket, buf);
                    }
                };
                let end = find_header_end(&buf).unwrap() + 4;
                let buffered = buf.len();
                buf.resize(end + 2, 0);
                socket.read_exact(&mut buf[buffered..]).await.unwrap();
                requests.push(buf);
            }
            requests
        }).await;
        task.abort();
        backend_port::reset_for_tests();
        for ((_, route, expected), mut buf) in cases.into_iter().zip(received.unwrap()) {
            assert!(buf.ends_with(b"\r\n\r\n{}"));
            let parsed = parse_request_head(&buf).unwrap();
            assert_eq!(parsed.path, expected);
            assert_eq!(parsed.content_length, Some(2));
            if !route.is_empty() {
                let (base, original) = take_plugin_route(&mut buf).unwrap();
                assert_eq!(
                    plugin_direct_url(&base, original.as_deref(), &parsed.path),
                    Some(format!("https://127.0.0.1:1{expected}"))
                );
            }
        }
    }

    #[test]
    fn stamp_request_header_grok_base_url_and_client() {
        let mut buf =
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nUser-Agent: grok-shell/0.2.112 (macos; aarch64)\r\nAuthorization: Bearer eyJ0eXAiOiJhdCtqd3QifQ.x.y\r\n\r\n{}"
                .to_vec();
        let upstream = grok_upstream_header(extract_bearer(&buf).as_deref());
        stamp_request_header(&mut buf, "x-headroom-base-url", upstream);
        stamp_client_header(&mut buf, b"X-Client: grok_build\r\n");
        assert!(request_has_header(&buf, "x-headroom-base-url"));
        assert_eq!(
            extract_header_value(&buf, "x-headroom-base-url").as_deref(),
            Some("https://cli-chat-proxy.grok.com")
        );
        assert!(request_has_header(&buf, "x-client"));
        assert!(buf.ends_with(b"\r\n\r\n{}"), "body preserved");
        // Re-stamping must not duplicate either header.
        stamp_request_header(
            &mut buf,
            "x-headroom-base-url",
            b"x-headroom-base-url: https://api.x.ai\r\n",
        );
        stamp_codex_client_header(&mut buf);
        assert_eq!(
            buf.windows(b"x-headroom-base-url".len())
                .filter(|w| *w == b"x-headroom-base-url")
                .count(),
            1
        );
        assert_eq!(
            buf.windows(b"X-Client".len())
                .filter(|w| *w == b"X-Client")
                .count(),
            1
        );
    }

    #[test]
    fn stamp_codex_client_header_preserves_body_bytes() {
        // The proxy only buffers the head, but a request may arrive with the
        // body already appended; the insertion must not corrupt it.
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        stamp_codex_client_header(&mut buf);
        assert!(buf.ends_with(b"\r\n\r\nhello"));
    }

    #[test]
    fn stamp_codex_client_header_respects_explicit_client() {
        let original = b"POST /v1/responses HTTP/1.1\r\nX-Client: aider\r\n\r\n".to_vec();
        let mut buf = original.clone();
        stamp_codex_client_header(&mut buf);
        assert_eq!(buf, original, "an explicit X-Client must be left untouched");
    }

    #[test]
    fn stamp_codex_client_header_noop_without_terminator() {
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nHost: x".to_vec();
        let original = buf.clone();
        stamp_codex_client_header(&mut buf);
        assert_eq!(buf, original);
    }

    #[test]
    fn stamp_headroom_bypass_header_inserts_once_and_preserves_body() {
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        stamp_headroom_bypass_header(&mut buf);
        stamp_headroom_bypass_header(&mut buf);

        let parsed = parse_request_head(&buf).expect("still a valid request head");
        assert_eq!(
            parsed
                .headers
                .iter()
                .filter(|(k, v)| {
                    k.eq_ignore_ascii_case("x-headroom-bypass") && v.eq_ignore_ascii_case("true")
                })
                .count(),
            1
        );
        assert!(buf.ends_with(b"\r\n\r\nhello"));
    }

    #[test]
    fn codex_terminal_reader_detects_split_terminal_events() {
        let mut reader = CodexTerminalReader::new(tokio::io::empty());
        reader.observe(b"data: {\"type\":\"response.com");
        assert!(!reader.saw_terminal());
        reader.observe(b"pleted\"}\n\n");
        assert!(reader.saw_terminal());

        let mut missing = CodexTerminalReader::new(tokio::io::empty());
        missing.observe(b"data: {\"type\":\"response.output_text.delta\"}\n\n");
        assert!(!missing.saw_terminal());

        // A mid-stream `event: error` frame is a terminal signal (RUST-5N).
        let mut errored = CodexTerminalReader::new(tokio::io::empty());
        errored.observe(b"data: {\"type\":\"response.output_text.delta\"}\n\n");
        assert!(!errored.saw_terminal());
        errored.observe(b"event: error\ndata: {\"type\":\"error\"}\n\n");
        assert!(errored.saw_terminal());
        assert!(errored.failed());
        assert!(!reader.failed(), "response.completed is not a failure");
    }

    #[test]
    fn codex_terminal_reader_keeps_the_failure_code_only() {
        // RUST-NY: a split `response.failed` frame reduces to its error code;
        // the echoed instructions and the message never reach the summary.
        let mut failed = CodexTerminalReader::new(tokio::io::empty());
        failed.observe(b"data: {\"type\":\"response.output_text.delta\"}\n\nevent: response.fa");
        failed
            .observe(b"iled\ndata: {\"type\":\"response.failed\",\"response\":{\"instructions\":");
        failed.observe(
            b"\"secret prompt\",\"error\":{\"code\":\"server_error\",\"message\":\"m\"}}}\n\n",
        );
        failed.observe(b"data: {\"type\":\"later\"}\n\n");
        assert!(failed.failed());
        let body = failed.failure_body();
        assert_eq!(
            codex_error_summary(&body),
            "type=- code=server_error param=-"
        );
        assert_eq!(codex_error_shape_tag(&body), "object{error}");

        // The backend's own frame keeps its type.
        let mut errored = CodexTerminalReader::new(tokio::io::empty());
        errored.observe(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"x\"}}\n\n");
        assert_eq!(
            codex_error_summary(&errored.failure_body()),
            "type=api_error code=- param=-"
        );

        // OpenAI's in-band error event carries its code at the top level.
        let mut inband = CodexTerminalReader::new(tokio::io::empty());
        inband.observe(b"event: error\ndata: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\",\"message\":\"x\",\"param\":null}\n\n");
        assert_eq!(
            codex_error_summary(&inband.failure_body()),
            "type=error code=rate_limit_exceeded param=-"
        );

        // The backend streams chunked, one HTTP chunk per upstream read, so a
        // long data line carries `\r\n<size>\r\n`, and a read can end on the
        // CRLF before the size line.
        let mut chunked = CodexTerminalReader::new(tokio::io::empty());
        chunked.observe(b"1f\r\nevent: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"instructions\":\"x\"");
        chunked.observe(b"\r\n");
        chunked
            .observe(b"2a\r\n,\"error\":{\"code\":\"server_error\",\"message\":\"m\"}}}\n\n\r\n");
        chunked.observe(b"0\r\n\r\n");
        assert_eq!(
            codex_error_summary(&chunked.failure_body()),
            "type=- code=server_error param=-"
        );
    }

    #[test]
    fn codex_prompt_outcome_counts_only_what_the_user_saw_fail() {
        // The classes the per-request capture drops are exactly the ones counted:
        // a 5xx Headroom wrote (the intercept's empty body, the backend's
        // proxy_error, a bare framework 500), stream errors and no response.
        let proxy_error = br#"{"error":{"type":"server_error","code":"proxy_error"}}"#;
        assert_eq!(
            codex_prompt_failed(Some(502), false, false, b""),
            Some(true)
        );
        assert_eq!(
            codex_prompt_failed(Some(502), false, false, proxy_error),
            Some(true)
        );
        assert_eq!(
            codex_prompt_failed(Some(500), false, false, b"Internal Server Error"),
            Some(true)
        );
        // The backend's own passthrough failures, which carry no proxy_error code.
        for body in [
            &br#"{"error":{"type":"upstream_protocol_error","message":"closed"}}"#[..],
            br#"{"error":{"type":"api_error","code":"backend_error","message":"x"}}"#,
            // Wheel 0.41.0's public_errors bodies.
            br#"{"error":{"message":"The proxy could not complete the request.","type":"api_error","code":"internal_error"}}"#,
            br#"{"error":{"message":"Could not establish a trusted TLS connection to the upstream API. Headroom could not verify the TLS certificate for chatgpt.com (unable to get local issuer certificate).","type":"connection_error","code":"upstream_tls_error"}}"#,
        ] {
            assert_eq!(
                codex_prompt_failed(Some(502), false, false, body),
                Some(true)
            );
        }
        assert_eq!(codex_prompt_failed(Some(200), true, false, b""), Some(true));
        assert_eq!(codex_prompt_failed(None, false, false, b""), Some(true));
        // Success re-arms; a 4xx (report_upstream_error's) and cancels say nothing.
        assert_eq!(
            codex_prompt_failed(Some(200), false, false, b""),
            Some(false)
        );
        assert_eq!(codex_prompt_failed(Some(429), false, false, b""), None);
        assert_eq!(codex_prompt_failed(Some(402), false, false, b""), None);
        assert_eq!(codex_prompt_failed(Some(401), false, false, b""), None);
        assert_eq!(codex_prompt_failed(Some(400), false, false, b""), None);
        assert_eq!(codex_prompt_failed(None, false, true, b""), None);
        // A provider's own 5xx is its outage (RUST-KN, 2026-10-04): OpenAI's
        // gateway error object and its edge's HTML 502 page.
        let gateway =
            br#"{"error":{"type":"cave_gateway_error","code":"cave_upstream_unreachable"}}"#;
        assert_eq!(codex_prompt_failed(Some(502), false, false, gateway), None);
        let edge =
            b"<html><head><title>502 Bad Gateway</title></head><body>cloudflare</body></html>";
        assert_eq!(codex_prompt_failed(Some(502), false, false, edge), None);
        // Nor a gateway's plain-text 502 (RUST-KN, 0.9.34). A cut-short JSON
        // body is anyone's, so it stays counted.
        let text = b"upstream connect error or disconnect/reset before headers";
        assert_eq!(codex_prompt_failed(Some(502), false, false, text), None);
        let cut = br#"{"error":{"type":"connection_error","message":"Fail"#;
        assert_eq!(
            codex_prompt_failed(Some(502), false, false, cut),
            Some(true)
        );
        // The backend could not reach the provider: the user's network, on
        // the passthrough JSON 502 and on the stream error chunked as uvicorn
        // sends it (this exact 187-byte body was RUST-KN's 0.9.34 event).
        let offline = br#"{"error":{"type":"connection_error","message":"Failed to connect"}}"#;
        assert_eq!(codex_prompt_failed(Some(502), false, false, offline), None);
        let event = br#"{"type": "error", "error": {"type": "connection_error", "message": "Failed to connect to upstream API: [Errno 8] nodename nor servname provided, or not known"}}"#;
        let sse = [b"event: error\ndata: ".as_slice(), event, b"\n\n"].concat();
        let chunked = [format!("{:x}\r\n", sse.len()).as_bytes(), &sse, b"\r\n"].concat();
        assert_eq!(chunked.len(), 187);
        assert_eq!(codex_prompt_failed(Some(502), false, false, &chunked), None);
        // Unless only Headroom's trust store fails it: a TLS-intercepting proxy.
        let intercepted = b"event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"connection_error\", \"message\": \"Failed to connect to upstream API: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: self-signed certificate in certificate chain (_ssl.c:1010)\"}}\n\n";
        assert_eq!(
            codex_prompt_failed(Some(502), false, false, intercepted),
            Some(true)
        );
        // The backend's other stream errors stay counted: the residual-CCR
        // fail-closed.
        let residual = b"6f\r\nevent: error\ndata: {\"type\": \"error\", \"error\": {\"message\": \"Unable to safely complete streamed CCR retrieval.\"}}\n\n\r\n0\r\n\r\n";
        assert_eq!(
            codex_prompt_failed(Some(502), false, false, residual),
            Some(true)
        );
    }

    #[test]
    fn codex_in_band_provider_failures_are_not_headroom_failures() {
        // RUST-NY: a 200 stream OpenAI failed with its own code is its outage,
        // read from the frame the terminal reader keeps.
        let outcome = |frame: &[u8]| {
            let mut reader = CodexTerminalReader::new(tokio::io::empty());
            reader.observe(b"data: {\"type\":\"response.output_text.delta\"}\n\n");
            reader.observe(frame);
            assert!(reader.failed());
            codex_prompt_failed(Some(200), true, false, &reader.failure_body())
        };
        let failed = |code: &str| {
            format!("event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"instructions\":\"x\",\"error\":{{\"code\":\"{code}\",\"message\":\"m\"}}}}}}\n\n")
        };
        for code in [
            "server_error",
            "rate_limit_exceeded",
            "context_length_exceeded",
        ] {
            assert_eq!(outcome(failed(code).as_bytes()), None, "{code}");
        }
        // The Codex backend's in-band error event (openai/codex#51886).
        assert_eq!(
            outcome(b"event: error\ndata: {\"type\":\"error\",\"sequence_number\":29810,\"error\":{\"type\":\"server_error\",\"code\":\"request_timeout\",\"message\":\"m\",\"param\":null}}\n\n"),
            None
        );
        // RUST-V3, verbatim: OpenAI's codeless in-band 503.
        assert_eq!(
            outcome(b"event: error\ndata: {\"type\":\"error\",\"sequence_number\":3,\"error\":{\"type\":\"service_unavailable_error\",\"code\":null,\"message\":\"Unable to verify model access right now. Please retry.\",\"param\":null}}\n\n"),
            None
        );
        // The backend could not reach OpenAI mid-stream: the user's network.
        assert_eq!(
            outcome(b"event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"connection_error\", \"message\": \"Failed to connect\"}}\n\n"),
            None
        );

        // Still Headroom's, or anyone's: the backend's own stream error, a
        // prompt OpenAI rejected (could be a body we built), an unknown code,
        // a failure with no code, and a frame cut before its data line.
        assert_eq!(
            outcome(b"event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"api_error\", \"message\": \"peer closed\"}}\n\n"),
            Some(true)
        );
        for code in ["invalid_prompt", "something_new"] {
            assert_eq!(outcome(failed(code).as_bytes()), Some(true), "{code}");
        }
        assert_eq!(
            outcome(
                b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{}}\n\n"
            ),
            Some(true)
        );
        assert_eq!(outcome(b"event: response.failed\n"), Some(true));
    }

    #[test]
    fn provider_timeouts_and_5xx_are_transient() {
        assert!(super::is_transient_upstream_status(408));
        assert!(super::is_transient_upstream_status(502));
        assert!(!super::is_transient_upstream_status(400));
        assert!(!super::is_transient_upstream_status(401));
    }

    #[test]
    fn upstream_error_reports_are_throttled_per_client_and_status() {
        // Unique keys: the table is process-global and other tests share it.
        assert!(should_report_upstream_error("throttle-test", 498));
        assert!(!should_report_upstream_error("throttle-test", 498));
        // A different status on the same client is its own class.
        assert!(should_report_upstream_error("throttle-test", 497));
        // Same status on another client too: the fingerprint keys on both.
        assert!(should_report_upstream_error("throttle-test-2", 498));
    }

    #[test]
    fn sniffer_books_the_head_saving_against_the_claude_conversation() {
        // Head split across reads, the saving arriving in the second chunk:
        // the sniffer must read on past the status line to the head's end.
        let mut ok = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()))
            .with_savings_session(Some("sess-ok".into()));
        ok.observe(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n");
        assert_eq!(crate::claude_statusline::recorded("sess-ok"), None);
        ok.observe(b"x-headroom-tokens-saved: 15000\r\n\r\nevent: message_start\n");
        assert_eq!(
            crate::claude_statusline::recorded("sess-ok"),
            Some((15_000, 15_000))
        );
        assert!(ok.done && ok.buf.is_empty());

        // An upstream error books nothing, even with the header present.
        let mut err = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()))
            .with_savings_session(Some("sess-err".into()));
        err.observe(b"HTTP/1.1 400 Bad Request\r\nx-headroom-tokens-saved: 9\r\n\r\n{}");
        assert_eq!(crate::claude_statusline::recorded("sess-err"), None);

        // A 2xx with no saving header (wheel without the vendor) is harmless.
        let mut bare = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()))
            .with_savings_session(Some("sess-bare".into()));
        bare.observe(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n");
        assert!(bare.done);
        assert_eq!(crate::claude_statusline::recorded("sess-bare"), None);
    }

    /// The 429 at the cap carries the plan usage too, and is the response
    /// that matters most: without it the tray stuck at the last 2xx figure.
    /// A response with nothing to capture stops once the head is read.
    #[test]
    fn sniffer_reads_plan_usage_from_every_status_of_a_claude_conversation() {
        let usage_limit_429s = || {
            let today = crate::storage::user_day(chrono::Local::now())
                .format("%Y-%m-%d")
                .to_string();
            crate::usage_counters::recent_days()
                .get(&today)
                .and_then(|d| {
                    d.rate_limit_429s
                        .get(crate::usage_counters::CLAUDE_USAGE_LIMIT_429_KEY)
                        .copied()
                })
                .unwrap_or(0)
        };
        let limit_429s_before = usage_limit_429s();
        let mut capped = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()))
            .with_savings_session(Some("sess-capped".into()));
        capped.observe(
            b"HTTP/1.1 429 Too Many Requests\r\nanthropic-ratelimit-unified-5h-utilization: 1.0\r\n",
        );
        capped.observe(
            b"anthropic-ratelimit-unified-status: rejected\r\nanthropic-ratelimit-unified-reset: 4102444800\r\nanthropic-ratelimit-unified-overage-in-use: true\r\n",
        );
        capped.observe(
            b"anthropic-ratelimit-unified-5h-reset: 4102444800\r\n\r\n{\"type\":\"error\"}",
        );
        // The same head feeds the Activity tips (tip_signals.rs).
        let signals = crate::tip_signals::observed();
        assert!(signals.usage_limit_hit && signals.extra_usage_in_use);
        assert_eq!(signals.usage_limit_resets_at, Some(4_102_444_800));
        // ...and the synced counter that tells a plan limit from throttling.
        assert_eq!(usage_limit_429s(), limit_429s_before + 1);
        let five = crate::claude_statusline::plan_usage()
            .and_then(|u| u.five_hour)
            .expect("5h window from the 429");
        assert_eq!((five.used_percent, five.resets_at), (100.0, 4_102_444_800));
        // A 429 is not a reported error: nothing more to keep.
        assert!(capped.done && capped.buf.is_empty());

        // A reported error keeps its slice for the capture.
        let mut failed = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()))
            .with_savings_session(Some("sess-failed".into()));
        failed.observe(b"HTTP/1.1 500 Internal Server Error\r\n\r\n{}");
        assert!(!failed.done && !failed.buf.is_empty());

        // Not a reportable error and no saving: done once the head is read.
        let mut quiet = ResponseSniffer::new((), "claude-code", None)
            .with_savings_session(Some("sess-quiet".into()));
        quiet.observe(b"HTTP/1.1 304 Not Modified\r\n");
        assert!(!quiet.done, "stopped before the head ended");
        quiet.observe(b"etag: x\r\n\r\n");
        assert!(quiet.done && quiet.buf.is_empty());
    }

    #[test]
    fn claude_session_ids_are_validated_before_they_become_file_keys() {
        assert!(is_claude_session_id("bc293782-c551-4c05-ad7a-b7b49201f545"));
        assert!(!is_claude_session_id(""));
        assert!(!is_claude_session_id("../../etc"));
        assert!(!is_claude_session_id("a\"b"));
        assert!(!is_claude_session_id(&"a".repeat(65)));
    }

    #[test]
    fn vscode_claude_ua_is_detected_from_the_real_user_agent_shapes() {
        // Captured from ~/.headroom/logs/proxy.log on 2026-09-22.
        assert!(is_vscode_claude_ua(
            "claude-cli/2.1.278 (external, claude-vscode, agent-sdk/0.3.278)"
        ));
        assert!(is_vscode_claude_ua(
            "claude-cli/2.1.259 (external, claude-vscode, agent-sdk/0.3.259)"
        ));
        // Terminal TUI, and any future surface, must fall outside the subset.
        assert!(!is_vscode_claude_ua("claude-cli/2.1.278 (external, cli)"));
        assert!(!is_vscode_claude_ua(
            "claude-cli/2.1.278 (external, claude-jetbrains)"
        ));
        assert!(!is_vscode_claude_ua("opencode/1.18.5"));
    }

    #[test]
    fn client_probe_paths_are_excluded_from_error_capture_but_not_local() {
        for probe in [
            "/",
            "/api/hello",
            "/v1/settings",
            "/mcp",
            // RUST-CV verbatim: the query is part of the request target.
            "/mcp?tools=web_search_exa",
        ] {
            assert!(is_client_probe_path(probe), "{probe}");
            assert!(
                !is_local_proxy_path(probe),
                "{probe} must still forward in bypass"
            );
        }
        for real in [
            "/v1/messages",
            "/v1/messages?beta=true",
            "/v1/responses",
            "/api/hello/x",
        ] {
            assert!(!is_client_probe_path(real), "{real}");
        }
    }

    #[test]
    fn codex_failure_kinds_name_the_status_a_dropped_response_or_an_in_band_failure() {
        assert_eq!(codex_failure_kind(Some(401), b""), "401");
        assert_eq!(codex_failure_kind(Some(502), b""), "502");
        let unreachable = br#"{"error":{"message":"Failed to connect to upstream API.","type":"connection_error","code":"upstream_unreachable"}}"#;
        assert_eq!(
            codex_failure_kind(Some(502), unreachable),
            "502:upstream_unreachable"
        );
        assert_eq!(codex_failure_kind(Some(200), b""), "stream");
        assert_eq!(codex_failure_kind(None, b""), "dropped");
    }

    #[test]
    fn newest_traceback_keeps_only_the_last_block() {
        let log = "2026-11-30 08:00:00,000 - headroom.proxy - INFO - early\n\
            Traceback (most recent call last):\n  File \"a.py\", line 1, in a\nKeyError: 'old'\n\
            2026-11-30 08:00:01,000 - headroom.proxy - INFO - messages=[{\"content\": \"my prompt\"}]\n\
            ERROR:    Exception in ASGI application\n\
            Traceback (most recent call last):\n  File \"b.py\", line 2, in b\n    call(\"sk-ant-abc123\")\n\
            pydantic_core.ValidationError: 1 validation error for Body\n\
            input\n  Field required [input_value={'prompt': 'hello'}]\n";
        assert_eq!(
            newest_traceback(log).as_deref(),
            Some(
                "Traceback (most recent call last):\n  File \"b.py\", line 2, in b\npydantic_core.ValidationError"
            )
        );
        // An exception group indents its own exception line; the next record is not one.
        let group = "    | Traceback (most recent call last):\n    |   File \"c.py\", line 3, in c\n    \
            | OSError: boom\n    +------\nINFO:     127.0.0.1:5000 - \"POST /v1/responses HTTP/1.1\" 500\n";
        assert!(!newest_traceback(group).unwrap().contains("INFO"));
        assert_eq!(newest_traceback("2026-11-30 - INFO - fine\n"), None);
    }

    #[test]
    fn codex_failure_fingerprint_files_each_uncaught_exception_apart() {
        // RUST-R7 on 0.9.72: a soft-limit passthrough whose send raised ReadError.
        let log = "ERROR:    Exception in ASGI application\n\
            Traceback (most recent call last):\n  \
            File \"/venv/headroom/proxy/handlers/openai.py\", line 12584, in handle_passthrough\n    \
            response = await passthrough_client.send(_upstream_request, stream=True)\n\
            httpx.ReadError\n";
        let traceback = newest_traceback(log);
        assert_eq!(
            codex_failure_fingerprint("status", "-", "-", traceback.as_deref()),
            [
                "codex-prompts-failing",
                "status",
                "-",
                "-",
                "httpx.ReadError"
            ]
        );
        // No traceback found, and every non-500 streak: the key they always had.
        assert_eq!(
            codex_failure_fingerprint("stream_error", "api_error", "x", None),
            ["codex-prompts-failing", "stream_error", "api_error", "x"]
        );
    }

    #[test]
    fn newest_traceback_omits_request_data_from_exception_messages() {
        for prefix in ["", "    | "] {
            let log = format!(
                "{prefix}Traceback (most recent call last):\n\
                 {prefix}  File \"/Users/private-folder/b.py\", line 2, in handler\n\
                 {prefix}    raise ValueError(f'Bad prompt: {{prompt}}')\n\
                 {prefix}ValueError: Bad prompt: confidential project details\n\
                 {prefix}    More confidential details\n"
            );
            assert_eq!(
                newest_traceback(&log).as_deref(),
                Some("Traceback (most recent call last):\n  File \"b.py\", line 2, in handler\nValueError")
            );
        }
    }

    /// Line shapes from wheel 0.41.0's streaming, passthrough and buffered paths.
    #[test]
    fn unreachable_cause_names_what_the_backend_logged_last() {
        let unreachable_cause = |tail: &str| {
            super::latest_unreachable_cause(tail).map_or("unlogged", |(_, cause)| cause)
        };
        let line = |text: &str| format!("2026-10-29 10:28:40,123 - headroom.proxy - {text}\n");
        let pool = line("ERROR - [hr_1] Connection error to upstream API: PoolTimeout('')");
        let retry = line("WARNING - [hr_1] Connection error to upstream API (attempt 1/3): ConnectTimeout(''); retrying in 900ms");
        let dns = line("ERROR - [hr_2] Request failed: ConnectError: [Errno 8] nodename nor servname provided, or not known");
        let refused = line("WARNING - Streaming passthrough failed before upstream response: POST /v1/responses -> https://chatgpt.com/backend-api/codex/responses: [Errno 61] Connection refused");
        let noise =
            line("INFO - event=proxy_inbound_response method=POST path=/v1/responses status=502");
        let odd =
            line("ERROR - [hr_3] Connection error to upstream API: All connection attempts failed");

        assert_eq!(unreachable_cause(&pool), "pool_timeout");
        assert_eq!(unreachable_cause(&retry), "connect_timeout");
        assert_eq!(unreachable_cause(&dns), "dns");
        assert_eq!(unreachable_cause(&refused), "refused");
        assert_eq!(
            unreachable_cause(&format!("{dns}{pool}{noise}")),
            "pool_timeout"
        );
        assert_eq!(unreachable_cause(&odd), "other");
        // `{e}` of an httpx PoolTimeout/ConnectTimeout is empty (httpcore wraps
        // a bare TimeoutError): the passthrough and retry lines end at the colon.
        let passthrough_timeout = line("WARNING - Streaming passthrough failed before upstream response: POST /v1/responses -> https://chatgpt.com/backend-api/codex/responses: ");
        let retry_timeout = line("WARNING - Request failed (attempt 1), retrying in 900ms: ");
        assert_eq!(unreachable_cause(&passthrough_timeout), "timeout");
        assert_eq!(unreachable_cause(&retry_timeout), "timeout");
        assert_eq!(unreachable_cause(&noise), "unlogged");
        assert_eq!(
            with_unreachable_cause("502:provider".into()),
            "502:provider"
        );
    }

    #[test]
    fn pool_timeout_log_does_not_count_one_line_for_multiple_responses() {
        let timeouts = super::PoolTimeoutLog::new();
        let first =
            "2026-12-08 10:28:40,123 - headroom.proxy - ERROR - [hr_1] Request failed: PoolTimeout";
        assert_eq!(timeouts.observe(|| Some(first.into())), "pool_timeout");
        assert_eq!(timeouts.observe(|| None), "unlogged");
        assert_eq!(timeouts.observe(|| Some(first.into())), "pool_timeout");
        assert_eq!(timeouts.observe(|| Some(first.into())), "pool_timeout");
        assert_eq!(timeouts.count.load(std::sync::atomic::Ordering::Relaxed), 1);
        let next =
            "2026-12-08 10:29:00,123 - headroom.proxy - ERROR - [hr_5] Request failed: PoolTimeout";
        assert_eq!(timeouts.observe(|| Some(next.into())), "pool_timeout");
        assert_eq!(timeouts.count.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn codex_doctor_probes_and_ccr_retrieves_are_not_counted_client_requests() {
        let counted = |head: &[u8]| is_counted_request(&parse_request_head(head).unwrap());
        // `codex doctor`'s probes, as codex 0.160 sends them through 6767
        // (2026-10-23): counted, they kept the Codex badge "Active" alone.
        assert!(!counted(
            b"HEAD /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\n\r\n"
        ));
        assert!(!counted(
            b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:6767\r\n\r\n"
        ));
        assert!(!counted(
            b"GET /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nUpgrade: websocket\r\n\
              Authorization: Bearer x\r\n\r\n"
        ));
        // The headroom MCP's retrieve, a 404 on a CCR TTL miss.
        assert!(!counted(
            b"POST /v1/retrieve HTTP/1.1\r\nContent-Length: 2\r\n\r\n"
        ));
        assert!(!counted(b"GET /v1/retrieve/f2ac2682a439 HTTP/1.1\r\n\r\n"));
        assert!(!counted(b"GET /stats HTTP/1.1\r\n\r\n"));
        assert!(counted(
            b"POST /v1/responses HTTP/1.1\r\nContent-Length: 2\r\n\r\n"
        ));
        assert!(counted(
            b"POST /v1/messages?beta=true HTTP/1.1\r\nContent-Length: 2\r\n\r\n"
        ));
    }

    #[test]
    fn reconnect_reports_are_throttled_per_cause() {
        let slot = AtomicU64::new(0);
        assert!(should_report_throttled(&slot));
        assert!(!should_report_throttled(&slot));
    }

    #[test]
    fn codex_sse_monitor_only_tracks_uncompressed_responses_streams() {
        let sse = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        assert!(is_codex_sse_response(sse, "/v1/responses"));
        assert!(!is_codex_sse_response(sse, "/v1/models"));
        assert!(!is_codex_sse_response(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/event-stream\r\n\r\n",
            "/v1/responses"
        ));
        assert!(!is_codex_sse_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Encoding: gzip\r\n\r\n",
            "/v1/responses"
        ));
    }

    #[test]
    fn parse_response_status_reads_status_line() {
        assert_eq!(
            parse_response_status(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n"),
            Some(400)
        );
        assert_eq!(parse_response_status(b"HTTP/1.1 200 OK\r\n\r\n"), Some(200));
        assert_eq!(parse_response_status(b"garbage"), None);
    }

    #[test]
    fn is_reportable_upstream_error_excludes_2xx_402_and_429() {
        assert!(is_reportable_upstream_error(&400));
        assert!(is_reportable_upstream_error(&500));
        assert!(!is_reportable_upstream_error(&200));
        assert!(!is_reportable_upstream_error(&429));
        // RUST-CP: 402 is the user's provider billing state, not our request.
        assert!(!is_reportable_upstream_error(&402));
        assert!(is_reportable_upstream_error(&403));
        // 401 gets the body peek; report_upstream_error drops the
        // invalid-key kind and keeps only the missing-auth-header kind.
        assert!(is_reportable_upstream_error(&401));
    }

    #[test]
    fn tls_interception_is_detected_in_backend_502_bodies_and_hinted_with_a_ttl() {
        use super::{is_tls_interception_error, upstream_tls_interception_hint};
        // DESKTOP-CTEE verbatim (Claude path: SSE frame from the backend).
        assert!(is_tls_interception_error(
            b"event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"connection_error\", \"message\": \"Failed to connect to upstream API: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed: self-signed certificate in certificate chain (_ssl.c:1010)\"}}\n\n"
        ));
        assert!(is_tls_interception_error(
            br#"{"error":{"message":"self signed certificate in certificate chain"}}"#
        ));
        // Wheel 0.41.0: public_errors' sentence plus tls_diagnostics' hint, no
        // exception text, and the usual Zscaler reason.
        assert!(is_tls_interception_error(
            br#"{"error":{"message":"Could not establish a trusted TLS connection to the upstream API. Headroom could not verify the TLS certificate for api.anthropic.com (unable to get local issuer certificate).","type":"connection_error","code":"upstream_tls_error"}}"#
        ));
        // The same code without the hint is a handshake failure, not inspection.
        assert!(!is_tls_interception_error(
            br#"{"error":{"message":"Could not establish a trusted TLS connection to the upstream API.","type":"connection_error","code":"upstream_tls_error"}}"#
        ));
        // A provider-side 502 stays a transient.
        assert!(!is_tls_interception_error(b"<html>502 Bad Gateway</html>"));
        assert!(!is_tls_interception_error(b""));

        super::UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(upstream_tls_interception_hint().is_none());
        super::UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(
            super::now_epoch_secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
        assert!(upstream_tls_interception_hint().is_some_and(|h| h.contains("HEADROOM_CA_BUNDLE")));
        super::UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(
            super::now_epoch_secs() - super::UPSTREAM_TLS_INTERCEPTION_HINT_TTL_SECS - 1,
            std::sync::atomic::Ordering::Relaxed,
        );
        assert!(
            upstream_tls_interception_hint().is_none(),
            "hint must expire"
        );
        super::UPSTREAM_TLS_INTERCEPTION_LAST_SEEN.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// The bypass forwarder's own handshake failure is the same diagnosis as
    /// the backend's CERTIFICATE_VERIFY_FAILED body, and used to leave the
    /// user with a bare 502. rustls says it through an io::Error inside the
    /// reqwest error, so the check walks the source chain.
    #[test]
    fn bypass_certificate_rejection_is_recognised_through_the_error_chain() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error sending request for url (https://api.anthropic.com/v1/messages)")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let rejected = Outer(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid peer certificate: UnknownIssuer",
        ));
        assert!(super::is_untrusted_certificate_error(&rejected));
        let refused = Outer(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(!super::is_untrusted_certificate_error(&refused));
    }

    /// Gated and backend-down traffic goes direct through `upstream_client`.
    /// It ignored every proxy, so on a network whose only way out is the proxy
    /// each Claude Code and Codex request got a 502 for as long as the gate
    /// held, while the backend's httpx used that proxy fine. Child process:
    /// HTTPS_PROXY would reroute every other test's internet clients.
    #[test]
    fn direct_forwarder_goes_through_the_configured_proxy() {
        if std::env::var_os("HEADROOM_TEST_PROXY_CHILD").is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            // The fake proxy refuses the tunnel, so this errors either way;
            // the parent checks where the connection went.
            let url = "https://upstream.invalid/v1/messages";
            let _ = rt.block_on(super::upstream_client(url).get(url).send());
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = std::io::Write::write_all(&mut stream, b"HTTP/1.1 403 Forbidden\r\n\r\n");
        });
        let mut child = crate::proc::command(std::env::current_exe().expect("test binary"));
        child.args([
            "proxy_intercept::tests::direct_forwarder_goes_through_the_configured_proxy",
            "--exact",
            "--test-threads=1",
        ]);
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            child.env_remove(name);
        }
        let out = child
            .env("HEADROOM_TEST_PROXY_CHILD", "1")
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{port}"))
            .output()
            .expect("run child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let seen = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_default();
        assert!(
            seen.starts_with("CONNECT upstream.invalid:443"),
            "direct forward bypassed the proxy; proxy saw {seen:?}"
        );
    }

    /// reqwest is built without its `socks` feature, so a socks env proxy
    /// made every direct forward fail on "unsupported scheme socks5" (a 502)
    /// before connecting anywhere, where rc7, which ignored proxies here, went
    /// direct. A direct send fails on resolving upstream.invalid ("dns
    /// error"). Only the proxy reqwest would pick counts: a socks ALL_PROXY
    /// behind an HTTP HTTPS_PROXY, or a socks HTTP_PROXY for an https
    /// upstream, is never used, and the HTTP proxy must still be (a refused
    /// connect to 127.0.0.1:1, "tcp connect error"). Child process, as above.
    #[test]
    fn direct_forwarder_skips_only_a_socks_proxy_it_would_pick() {
        if let Some(expect) = std::env::var_os("HEADROOM_TEST_SOCKS_CHILD") {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let url = std::env::var("HEADROOM_TEST_SOCKS_URL").expect("url");
            let err = rt
                .block_on(super::upstream_client(&url).get(&url).send())
                .expect_err("upstream.invalid does not resolve");
            let mut chain = err.to_string();
            let mut source = std::error::Error::source(&err);
            while let Some(inner) = source {
                chain.push_str(&format!(": {inner}"));
                source = inner.source();
            }
            let expect = expect.to_string_lossy();
            assert!(chain.contains(&*expect), "expected {expect}: {chain}");
            return;
        }
        let https = "https://upstream.invalid/v1/messages";
        let socks = "socks5://127.0.0.1:1";
        let http = "http://127.0.0.1:1";
        for (url, envs, expect) in [
            (https, vec![("ALL_PROXY", socks)], "dns error"),
            (
                https,
                vec![("HTTPS_PROXY", http), ("ALL_PROXY", socks)],
                "tcp connect error",
            ),
            (
                https,
                vec![("HTTP_PROXY", socks), ("ALL_PROXY", http)],
                "tcp connect error",
            ),
            (
                "http://upstream.invalid/v1/messages",
                vec![("HTTP_PROXY", socks)],
                "dns error",
            ),
        ] {
            let mut child = crate::proc::command(std::env::current_exe().expect("test binary"));
            child.args([
                "proxy_intercept::tests::direct_forwarder_skips_only_a_socks_proxy_it_would_pick",
                "--exact",
                "--test-threads=1",
            ]);
            for name in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
                "NO_PROXY",
                "no_proxy",
            ] {
                child.env_remove(name);
            }
            let out = child
                .envs(envs.iter().copied())
                .env("HEADROOM_TEST_SOCKS_CHILD", expect)
                .env("HEADROOM_TEST_SOCKS_URL", url)
                .output()
                .expect("run child test");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{url} {envs:?}: child failed:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The upstream override can be a gateway on this machine (a local
    /// LiteLLM or claude-code-router at http://127.0.0.1:3456). hyper-util
    /// exempts no loopback address from an env or system proxy, and a
    /// corporate proxy cannot reach the user's 127.0.0.1, so each gated or
    /// backend-down request to it got a 502. The proxy here is a closed port:
    /// only a direct send reaches the fake gateway. Child process, as above.
    #[test]
    fn loopback_upstream_skips_the_configured_proxy() {
        if std::env::var_os("HEADROOM_TEST_LOOPBACK_CHILD").is_some() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut buf = [0u8; 1024];
                    let _ = std::io::Read::read(&mut stream, &mut buf);
                    let _ = std::io::Write::write_all(
                        &mut stream,
                        b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                }
            });
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let url = format!("http://127.0.0.1:{port}/v1/messages");
            let status = rt
                .block_on(super::upstream_client(&url).get(&url).send())
                .map(|resp| resp.status());
            assert_eq!(status.ok(), Some(reqwest::StatusCode::OK));
            return;
        }
        let mut child = crate::proc::command(std::env::current_exe().expect("test binary"));
        child.args([
            "proxy_intercept::tests::loopback_upstream_skips_the_configured_proxy",
            "--exact",
            "--test-threads=1",
        ]);
        for name in ["NO_PROXY", "no_proxy"] {
            child.env_remove(name);
        }
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            child.env(name, "http://127.0.0.1:1");
        }
        let out = child
            .env("HEADROOM_TEST_LOOPBACK_CHILD", "1")
            .output()
            .expect("run child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "loopback upstream went through the proxy:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for url in [
            "http://127.0.0.1:3456",
            "http://127.0.0.2:3456/v1",
            "http://LOCALHOST:4000",
            "https://[::1]:8443/v1",
            "http://[::ffff:127.0.0.1]:3456",
        ] {
            assert!(super::url_is_loopback(url), "{url}");
        }
        for url in [
            "https://api.anthropic.com",
            "http://localhost.example.com",
            "https://10.0.0.5:4000",
            "not a url",
        ] {
            assert!(!super::url_is_loopback(url), "{url}");
        }
    }

    #[test]
    fn is_missing_auth_error_splits_setup_bugs_from_bad_keys() {
        // The 2026-09-03 Windows loop: client sent NO auth header at all.
        assert!(is_missing_auth_error(
            br#"{"error":{"message":"Missing bearer or basic authentication in header","type":"invalid_request_error","param":null,"code":null}}"#
        ));
        // Anthropic's no-credentials variant (Claude client sent no header).
        assert!(is_missing_auth_error(
            br#"{"type":"error","error":{"type":"authentication_error","message":"Could not resolve authentication method. Expected either x-api-key or authorization header to be provided."}}"#
        ));
        // Invalid/expired key is the user's problem, not reportable (RUST-46).
        assert!(!is_missing_auth_error(
            br#"{"error":{"message":"Incorrect API key provided: sk-abc...","type":"invalid_request_error","code":"invalid_api_key"}}"#
        ));
        assert!(!is_missing_auth_error(
            br#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
        ));
        assert!(!is_missing_auth_error(b"<html>401</html>"));
        assert!(!is_missing_auth_error(b""));
    }

    #[test]
    fn only_provider_api_paths_draw_upstream_error_reports() {
        use super::is_provider_api_path;
        for path in [
            "/v1/messages",
            "/v1/messages?beta=true",
            "/v1/responses",
            "/v1/chat/completions",
            "/v1/models",
        ] {
            assert!(is_provider_api_path(path), "{path}");
        }
        // RUST-FD (models.dev), RUST-G5 (GitHub), RUST-CV (an MCP client):
        // never a provider, always our backend's own rejection.
        for path in [
            "/api.json",
            "/repos/anomalyco/opencode/releases/latest",
            "/mcp?tools=web_search_exa",
            "/",
        ] {
            assert!(!is_provider_api_path(path), "{path}");
        }
    }

    #[test]
    fn failure_kind_labels_known_anthropic_errors_and_keeps_the_rest_bare() {
        let too_long = br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 215023 tokens > 200000 maximum"},"request_id":"req_1"}"#;
        assert_eq!(super::failure_kind(400, too_long), "400:prompt_too_long");
        let unknown = br#"{"type":"error","error":{"type":"invalid_request_error","message":"something new"}}"#;
        assert_eq!(super::failure_kind(400, unknown), "400");
        assert_eq!(super::failure_kind(502, b""), "502");
        // A 5xx names its writer: the backend's public code (plain JSON or its
        // SSE frame, `code` over the folded `type`), else the provider.
        let cut = br#"{"type":"error","error":{"type":"api_error","message":"Upstream API closed the connection or sent a malformed response.","code":"upstream_protocol_error"}}"#;
        assert_eq!(super::failure_kind(502, cut), "502:upstream_protocol_error");
        let frame = b"9a\r\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"connection_error\",\"message\":\"Upstream API did not respond in time.\",\"code\":\"upstream_timeout\"}}\n\n\r\n";
        assert_eq!(super::failure_kind(502, frame), "502:upstream_timeout");
        let stopping = br#"{"error":{"type":"shutdown","message":"Proxy is shutting down; retry backoff cancelled."}}"#;
        assert_eq!(super::failure_kind(503, stopping), "503:shutdown");
        let anthropic = br#"{"type":"error","error":{"type":"api_error","message":"Internal server error"},"request_id":"req_1"}"#;
        assert_eq!(super::failure_kind(502, anthropic), "502:provider");
        assert_eq!(
            super::failure_kind(502, b"<html>502 Bad Gateway</html>"),
            "502:provider"
        );
        // A 4xx never gets an origin label.
        assert_eq!(super::failure_kind(400, cut), "400");
    }

    #[test]
    fn response_sniffer_captures_reportable_errors_only() {
        // 200: nothing buffered, nothing to report on drop.
        let mut ok = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()));
        ok.observe(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: x");
        assert!(ok.done && ok.buf.is_empty() && ok.status == Some(200));

        // 400 on a client path: bounded capture retained for the Drop report.
        let mut err = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()));
        err.observe(b"HTTP/1.1 400 Bad Request\r\n");
        err.observe(b"Content-Type: application/json\r\n\r\n{\"error\":{}}");
        assert_eq!(err.status, Some(400));
        assert!(!err.done, "keeps observing until the cap");
        assert!(err.buf.ends_with(b"{\"error\":{}}"), "body slice captured");
        // Neutralize the Drop report: unit tests must not emit Sentry events.
        err.capture_path = None;

        // Local proxy path (capture disabled): 404 is the RUST-87 squatter
        // case, not a client error.
        let mut local = ResponseSniffer::new((), "claude-code", None);
        local.observe(b"HTTP/1.1 404 Not Found\r\n\r\n");
        assert!(local.done && local.buf.is_empty());

        // 429 is counted, never captured.
        let mut limited = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()));
        limited.observe(b"HTTP/1.1 429 Too Many Requests\r\n\r\n");
        assert!(limited.done && limited.buf.is_empty());

        // Non-HTTP stream: stops looking at the cap.
        let mut raw = ResponseSniffer::new((), "claude-code", Some("/v1/messages".into()));
        raw.observe(&[0u8; 128]);
        assert!(raw.done && raw.status.is_none() && raw.buf.is_empty());
    }

    #[test]
    fn strip_request_header_removes_lite_header_and_preserves_body() {
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:6767\r\nX-OpenAI-Internal-Codex-Responses-Lite: 1\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        strip_request_header(&mut buf, "X-OpenAI-Internal-Codex-Responses-Lite");
        assert!(!request_has_header(
            &buf,
            "X-OpenAI-Internal-Codex-Responses-Lite"
        ));
        // Surrounding headers, terminator and body intact.
        assert!(request_has_header(&buf, "host"));
        assert!(request_has_header(&buf, "content-length"));
        assert!(buf.ends_with(b"\r\n\r\nhello"));
        assert_eq!(buf.windows(4).filter(|w| *w == b"\r\n\r\n").count(), 1);
    }

    #[test]
    fn strip_request_header_noop_when_absent() {
        let mut buf = b"POST /v1/responses HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        let original = buf.clone();
        strip_request_header(&mut buf, "X-OpenAI-Internal-Codex-Responses-Lite");
        assert_eq!(buf, original);
    }

    #[test]
    fn force_connection_close_replaces_keep_alive_and_preserves_body() {
        let mut buf =
            b"POST /v1/messages HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\r\n{\"a\":1}"
                .to_vec();
        super::force_connection_close(&mut buf);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Connection: close\r\n"));
        assert!(!text.contains("keep-alive"));
        assert!(
            text.ends_with("\r\n\r\n{\"a\":1}"),
            "body preserved: {text}"
        );
        assert_eq!(text.matches("Connection:").count(), 1);
    }

    #[test]
    fn force_connection_close_inserts_when_no_connection_header() {
        let mut buf = b"GET /v1/models HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        super::force_connection_close(&mut buf);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Connection: close\r\n"));
        // Still exactly one header terminator, at the end.
        assert!(text.ends_with("\r\n\r\n"));
        assert_eq!(text.matches("\r\n\r\n").count(), 1);
    }

    #[test]
    fn force_connection_close_noop_without_terminator() {
        let mut buf = b"GET / HTTP/1.1\r\nHost: x\r\n".to_vec();
        let original = buf.clone();
        super::force_connection_close(&mut buf);
        assert_eq!(buf, original);
    }

    #[test]
    fn hop_by_hop_request_header_recognises_canonical_names() {
        for name in [
            "Connection",
            "keep-alive",
            "TRANSFER-ENCODING",
            "te",
            "trailers",
            "Proxy-Authorization",
            "Upgrade",
            "Host",
            "Content-Length",
            "Accept-Encoding",
        ] {
            assert!(
                is_hop_by_hop_request_header(name),
                "{name} should be hop-by-hop on the request side"
            );
        }
        // Headers we want to forward must NOT be flagged.
        for name in [
            "Authorization",
            "anthropic-version",
            "x-api-key",
            "Content-Type",
        ] {
            assert!(
                !is_hop_by_hop_request_header(name),
                "{name} must be forwarded"
            );
        }
    }

    #[test]
    fn hop_by_hop_response_header_recognises_canonical_names() {
        for name in [
            "Connection",
            "Keep-Alive",
            "transfer-encoding",
            "Content-Length",
            "Content-Encoding",
        ] {
            assert!(
                is_hop_by_hop_response_header(name),
                "{name} should be hop-by-hop on the response side"
            );
        }
        for name in [
            "Content-Type",
            "anthropic-ratelimit-requests-remaining",
            "x-request-id",
        ] {
            assert!(
                !is_hop_by_hop_response_header(name),
                "{name} must be forwarded"
            );
        }
    }

    /// Drive the bypass branch end-to-end: intercept on :6767 with bypass=true
    /// forwards a request to a fake upstream, then streams the upstream's
    /// response back to the client as HTTP/1.1 chunked transfer.
    #[tokio::test]
    #[serial]
    async fn bypass_forwards_request_to_upstream_and_streams_response_back() {
        let (upstream_listener, upstream_addr) = bind_ephemeral().await;
        let upstream_base = format!("http://127.0.0.1:{}", upstream_addr.port());

        let upstream_task = tokio::spawn(async move {
            let (mut sock, _) = upstream_listener.accept().await.expect("upstream accept");
            // Read until headers + content-length body have arrived.
            let mut received = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length: usize = 0;
            for _ in 0..256 {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = find_header_end(&received) {
                        header_end = Some(pos + 4);
                        let header_text = std::str::from_utf8(&received[..pos]).unwrap_or("");
                        for line in header_text.lines() {
                            let lower = line.to_ascii_lowercase();
                            if let Some(rest) = lower.strip_prefix("content-length:") {
                                content_length = rest.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if received.len() >= end + content_length {
                        break;
                    }
                }
            }
            // Reply with a small SSE-style payload over Content-Length so
            // reqwest can fully consume the response.
            let body = b"event: message\ndata: hi\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nx-request-id: req-test-1\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(body).await;
            let _ = sock.shutdown().await;
            received
        });

        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let bypass: BypassFlag = Arc::new(AtomicBool::new(true));
        // Bypass means we never actually contact the backend; pin to an
        // unused loopback port so any accidental connect would fail fast.
        backend_port::set(1);
        let upstream_base_arc = Arc::new(upstream_base);
        let token_for_run = token_slot.clone();
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                token_for_run,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base_arc,
            )
            .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("intercept reachable");

        let req_body = br#"{"model":"claude"}"#;
        let request_head = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer sk-ant-oat01-test-bypass-token\r\nContent-Type: application/json\r\nAccept-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            intercept_addr.port(),
            req_body.len()
        );
        client
            .write_all(request_head.as_bytes())
            .await
            .expect("write headers");
        client.write_all(req_body).await.expect("write body");

        let received = timeout(Duration::from_secs(5), upstream_task)
            .await
            .expect("upstream got request in time")
            .expect("upstream task ok");
        let received_str = std::str::from_utf8(&received).expect("utf8");

        assert!(
            received_str.starts_with("POST /v1/messages HTTP/1.1"),
            "request line forwarded verbatim: {received_str:?}"
        );
        let received_lower = received_str.to_ascii_lowercase();
        assert!(
            received_lower.contains("authorization: bearer sk-ant-oat01-test-bypass-token"),
            "Authorization forwarded: {received_str:?}"
        );
        assert!(
            received_lower.contains("content-type: application/json"),
            "Content-Type forwarded: {received_str:?}"
        );
        // Hop-by-hop request headers must be stripped before reaching upstream.
        assert!(
            !received_lower.contains("accept-encoding:"),
            "Accept-Encoding must be stripped: {received_str:?}"
        );
        // Body forwarded.
        assert!(
            received_str.contains(r#"{"model":"claude"}"#),
            "request body forwarded: {received_str:?}"
        );
        // Bearer captured into the shared slot.
        assert!(token_slot.lock().is_some(), "bearer was captured");

        // Now read the response the intercept relayed back to the client.
        let mut response = Vec::new();
        let mut tmp = [0u8; 4096];
        let _ = timeout(Duration::from_secs(5), async {
            for _ in 0..256 {
                let n = client.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                response.extend_from_slice(&tmp[..n]);
                // Stop once the chunked terminator has arrived.
                if response.windows(5).any(|w| w == b"0\r\n\r\n") {
                    break;
                }
            }
        })
        .await;
        let response_str = std::str::from_utf8(&response).expect("utf8");

        assert!(
            response_str.starts_with("HTTP/1.1 200"),
            "response status forwarded: {response_str:?}"
        );
        let response_lower = response_str.to_ascii_lowercase();
        assert!(
            response_lower.contains("transfer-encoding: chunked"),
            "intercept rewrote response as chunked: {response_str:?}"
        );
        // Content-Length must have been stripped — replaced by chunked framing.
        assert!(
            !response_lower.contains("content-length:"),
            "Content-Length stripped on response: {response_str:?}"
        );
        // Forwarded response headers preserved.
        assert!(
            response_lower.contains("x-request-id: req-test-1"),
            "non-hop-by-hop response header forwarded: {response_str:?}"
        );
        // Body present somewhere in the chunked stream.
        assert!(
            response_str.contains("event: message"),
            "response body forwarded: {response_str:?}"
        );
        assert!(
            response_str.contains("data: hi"),
            "response body forwarded: {response_str:?}"
        );
        // Chunked terminator at the end.
        assert!(
            response_str.contains("0\r\n\r\n"),
            "chunked terminator written: {response_str:?}"
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    #[tokio::test]
    #[serial]
    async fn bypass_returns_502_when_upstream_unreachable() {
        // Port 1, for the reason in intercept_falls_back_direct_when_backend_is_unreachable.
        let upstream_base = "http://127.0.0.1:1".to_string();

        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let bypass: BypassFlag = Arc::new(AtomicBool::new(true));
        backend_port::set(1);
        let upstream_base_arc = Arc::new(upstream_base);
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                token_slot,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base_arc,
            )
            .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("intercept reachable");
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n\r\n",
            intercept_addr.port()
        );
        client
            .write_all(request.as_bytes())
            .await
            .expect("write request");

        let mut response = Vec::new();
        let mut tmp = [0u8; 256];
        let _ = timeout(Duration::from_secs(5), async {
            loop {
                let n = client.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                response.extend_from_slice(&tmp[..n]);
                if response.len() >= 16 {
                    break;
                }
            }
        })
        .await;
        let response_str = std::str::from_utf8(&response).unwrap_or("");
        assert!(
            response_str.starts_with("HTTP/1.1 502"),
            "expected 502 when upstream unreachable, got: {response_str:?}"
        );

        run_task.abort();
        backend_port::reset_for_tests();
    }

    #[test]
    #[serial]
    fn claude_direct_base_follows_the_configured_upstream() {
        use crate::state::{UpstreamOverride, UpstreamOverrideMode};
        let _data = TempDataDir::new();
        let glm = b"POST /v1/messages HTTP/1.1\r\nAuthorization: Bearer glm.key\r\n\r\n";
        let kimi = b"POST /v1/messages HTTP/1.1\r\nx-api-key: sk-kimi\r\n\r\n";
        let oauth = b"POST /v1/messages HTTP/1.1\r\nAuthorization: Bearer sk-ant-oat01-x\r\n\r\n";
        let base = |buf: &[u8]| super::claude_direct_base("https://api.anthropic.com", buf);

        crate::upstream_override::publish(UpstreamOverride::default());
        assert_eq!(base(oauth).as_deref(), Some("https://api.anthropic.com"));
        // A relay nothing recorded (no cc-switch capture): no direct target.
        assert_eq!(base(glm), None);
        assert_eq!(base(kimi), None);
        // The relay the reconciler recorded; Anthropic keys never go there.
        let capture = crate::tool_manager::cc_switch_capture_path();
        std::fs::create_dir_all(capture.parent().expect("config dir")).expect("mkdir");
        std::fs::write(
            &capture,
            r#"{"url":"https://open.bigmodel.cn/api/anthropic/"}"#,
        )
        .expect("write capture");
        assert_eq!(
            base(kimi).as_deref(),
            Some("https://open.bigmodel.cn/api/anthropic")
        );
        assert_eq!(base(oauth).as_deref(), Some("https://api.anthropic.com"));
        crate::tool_manager::clear_cc_switch_capture();

        // The backend's `_normalize_api_url` drops a trailing `/v1`.
        crate::upstream_override::publish(UpstreamOverride {
            mode: UpstreamOverrideMode::Fallback,
            base_url: "http://open.bigmodel.cn/api/anthropic/v1".into(),
            ..Default::default()
        });
        assert_eq!(
            base(glm).as_deref(),
            Some("http://open.bigmodel.cn/api/anthropic")
        );

        // With the provider's token stored, an Anthropic-keyed request (e.g.
        // OpenCode's native anthropic provider) is not the override's traffic:
        // its sk-ant- key must not reach the provider.
        crate::upstream_override::publish(UpstreamOverride {
            mode: UpstreamOverrideMode::Override,
            base_url: "https://api.z.ai/api/anthropic".into(),
            has_token: true,
            ..Default::default()
        });
        assert_eq!(base(oauth).as_deref(), Some("https://api.anthropic.com"));
        assert_eq!(base(glm).as_deref(), Some("https://api.z.ai/api/anthropic"));
        crate::upstream_override::publish(UpstreamOverride::default());
    }

    /// Every direct-forward branch sends Claude traffic to the configured
    /// upstream (path prefix kept), answers 503-retry for a third-party key it
    /// has no upstream for, and never captures that key as the Claude bearer.
    #[tokio::test]
    #[serial]
    async fn direct_forward_never_sends_a_third_party_key_to_anthropic() {
        use crate::state::{UpstreamOverride, UpstreamOverrideMode};
        // No cc-switch capture recorded, whatever the real profile holds.
        let _data = TempDataDir::new();
        // Dead backend: the third branch falls back direct because of it.
        backend_port::set(1);
        for (branch, bypass, claude_only) in [
            ("bypass", true, false),
            ("claude-only bypass", false, true),
            ("backend unreachable", false, false),
        ] {
            let (upstream_listener, upstream_addr) = bind_ephemeral().await;
            let upstream_task = tokio::spawn(async move {
                let (mut sock, _) = upstream_listener.accept().await.expect("upstream accept");
                let received = read_until_header_end(&mut sock).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
                received
            });
            let (intercept_listener, intercept_addr) = bind_ephemeral().await;
            let token_slot: SharedToken = Arc::new(Mutex::new(None));
            let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
            let run_task = tokio::spawn(accept_connections(
                intercept_listener,
                token_slot.clone(),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(AtomicBool::new(bypass)),
                Arc::new(AtomicBool::new(claude_only)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                // Stands in for api.anthropic.com; refuses instantly.
                Arc::new("http://127.0.0.1:1".to_string()),
            ));
            let request = b"POST /v1/messages?beta=true HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer glm.key\r\nContent-Length: 0\r\n\r\n";
            let send = || async {
                for _ in 0..50 {
                    if let Ok(mut c) = TcpStream::connect(intercept_addr).await {
                        c.write_all(request).await.expect("write request");
                        return read_until_header_end(&mut c).await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("intercept unreachable");
            };

            crate::upstream_override::publish(UpstreamOverride {
                mode: UpstreamOverrideMode::Override,
                base_url: format!("http://127.0.0.1:{}/api/anthropic", upstream_addr.port()),
                ..Default::default()
            });
            let response = send().await;
            let received = timeout(Duration::from_secs(5), upstream_task)
                .await
                .expect("upstream got request in time")
                .expect("upstream task ok");
            let received = String::from_utf8_lossy(&received);
            assert!(
                received.starts_with("POST /api/anthropic/v1/messages?beta=true HTTP/1.1"),
                "{branch}: {received:?}"
            );
            assert!(
                response.starts_with(b"HTTP/1.1 200"),
                "{branch}: {:?}",
                String::from_utf8_lossy(&response)
            );

            crate::upstream_override::publish(UpstreamOverride::default());
            let response = send().await;
            assert!(
                response.starts_with(b"HTTP/1.1 503"),
                "{branch}: {:?}",
                String::from_utf8_lossy(&response)
            );
            assert!(
                token_slot.lock().is_none(),
                "{branch}: a provider key landed in the Claude bearer slot"
            );
            run_task.abort();
        }
        backend_port::reset_for_tests();
    }

    /// Points HEADROOM_DATA_DIR at a fresh temp dir while alive, so the
    /// cc-switch capture `claude_direct_base` reads is never the real profile's.
    struct TempDataDir {
        _dir: tempfile::TempDir,
        prev: Option<std::ffi::OsString>,
    }

    impl TempDataDir {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp data dir");
            let prev = std::env::var_os("HEADROOM_DATA_DIR");
            std::env::set_var("HEADROOM_DATA_DIR", dir.path());
            Self { _dir: dir, prev }
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(v) => std::env::set_var("HEADROOM_DATA_DIR", v),
                None => std::env::remove_var("HEADROOM_DATA_DIR"),
            }
        }
    }

    /// An intercept on an ephemeral port with the given bypass flags, whose
    /// default Claude upstream refuses instantly.
    async fn spawn_direct_intercept(
        bypass: bool,
        claude_only: bool,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let (intercept_listener, intercept_addr) = bind_ephemeral().await;
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(accept_connections(
            intercept_listener,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(bypass)),
            Arc::new(AtomicBool::new(claude_only)),
            Arc::new(AtomicBool::new(false)),
            fresh_bearer_tx,
            Arc::new("http://127.0.0.1:1".to_string()),
        ));
        (intercept_addr, run_task)
    }

    async fn send_to_intercept(addr: SocketAddr, request: &[u8]) -> Vec<u8> {
        for _ in 0..50 {
            if let Ok(mut c) = TcpStream::connect(addr).await {
                c.write_all(request).await.expect("write request");
                return read_until_header_end(&mut c).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("intercept unreachable");
    }

    /// A cc-switch relay key got 503-retry on every direct path (full bypass,
    /// claude-only bypass, backend down), because only the stopped backend
    /// knew the relay: a lapsed trial left Claude Code failing, not merely
    /// unoptimized. The backend records its capture for the desktop, so the
    /// forwarder sends the key there, trimming `/v1` like the override.
    #[tokio::test]
    #[serial]
    async fn direct_forward_sends_a_cc_switch_relay_key_to_the_captured_relay() {
        let _data = TempDataDir::new();
        crate::upstream_override::publish(crate::state::UpstreamOverride::default());
        backend_port::set(1);
        for (branch, bypass, claude_only) in [
            ("bypass", true, false),
            ("claude-only bypass", false, true),
            ("backend unreachable", false, false),
        ] {
            let (upstream_listener, upstream_addr) = bind_ephemeral().await;
            let upstream_task = tokio::spawn(async move {
                let (mut sock, _) = upstream_listener.accept().await.expect("upstream accept");
                let received = read_until_header_end(&mut sock).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
                received
            });
            let capture = crate::tool_manager::cc_switch_capture_path();
            std::fs::create_dir_all(capture.parent().expect("config dir")).expect("mkdir");
            std::fs::write(
                &capture,
                format!(
                    r#"{{"url":"http://127.0.0.1:{}/api/anthropic/v1/"}}"#,
                    upstream_addr.port()
                ),
            )
            .expect("write capture");
            let (intercept_addr, run_task) = spawn_direct_intercept(bypass, claude_only).await;

            let response = send_to_intercept(
                intercept_addr,
                b"POST /v1/messages?beta=true HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer glm.key\r\nContent-Length: 0\r\n\r\n",
            )
            .await;
            assert!(
                response.starts_with(b"HTTP/1.1 200"),
                "{branch}: {:?}",
                String::from_utf8_lossy(&response)
            );
            let received = timeout(Duration::from_secs(5), upstream_task)
                .await
                .expect("relay got the request in time")
                .expect("relay task ok");
            let received = String::from_utf8_lossy(&received);
            assert!(
                received.starts_with("POST /api/anthropic/v1/messages?beta=true HTTP/1.1"),
                "{branch}: {received:?}"
            );
            run_task.abort();
        }
        backend_port::reset_for_tests();
    }

    /// Plugin-routed requests (OpenCode's third-party providers, and Grok, whose
    /// upstream the intercept stamps) got 503-retry for the whole of a bypass
    /// or backend outage, so a watchdog give-up left them failing until the
    /// backend came back. They go direct to the origin the plugin named.
    #[tokio::test]
    #[serial]
    async fn plugin_routed_requests_go_direct_to_their_own_upstream() {
        // The provider's own URL, without Headroom's headers (the 0.41.0
        // plugin adds the project and, when set, a session token).
        let mut buf = b"POST /v1/chat/completions?alt=sse HTTP/1.1\r\nHost: 127.0.0.1\r\nx-headroom-base-url: https://generativelanguage.googleapis.com\r\nx-headroom-original-path: /v1beta/openai/chat/completions\r\nx-headroom-project: /Users/u/secret-repo\r\nx-headroom-session-token: hst_1\r\nX-Client: grok_build\r\nContent-Length: 2\r\n\r\n{}".to_vec();
        let (origin, original) = take_plugin_route(&mut buf).expect("plugin-routed");
        assert_eq!(
            plugin_direct_url(&origin, original.as_deref(), "/v1/chat/completions?alt=sse")
                .as_deref(),
            Some(
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions?alt=sse"
            )
        );
        for name in [
            "x-headroom-base-url",
            "x-headroom-original-path",
            "x-headroom-project",
            "x-headroom-session-token",
            "x-client",
        ] {
            assert!(
                !request_has_header(&buf, name),
                "{name} reached the provider"
            );
        }
        assert!(buf.ends_with(b"Content-Length: 2\r\n\r\n{}"));
        let mut claude = b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec();
        assert!(take_plugin_route(&mut claude).is_none());
        // Grok: the origin the intercept stamped, on the client's own path.
        assert_eq!(
            plugin_direct_url("https://api.x.ai", None, "/v1/chat/completions").as_deref(),
            Some("https://api.x.ai/v1/chat/completions")
        );
        // Plain http to a LAN gateway (Ollama, LiteLLM) goes direct too, but
        // never to this machine, which could name this intercept and loop;
        // and a relative original path is ignored like the backend ignores it.
        assert_eq!(
            plugin_direct_url("http://192.168.1.20:11434", None, "/v1/chat/completions").as_deref(),
            Some("http://192.168.1.20:11434/v1/chat/completions")
        );
        for origin in [
            "http://127.0.0.1:6767",
            "http://0.0.0.0:6767",
            "http://[::]:6767",
            "http://[::ffff:127.0.0.1]:6767",
            "http://localhost:6767",
            "ftp://h.example",
        ] {
            assert_eq!(plugin_direct_url(origin, None, "/v1/x"), None, "{origin}");
        }
        assert_eq!(plugin_direct_url("not a url", None, "/v1/x"), None);
        assert_eq!(
            plugin_direct_url("https://h.example", Some("evil.example/x"), "/v1/responses")
                .as_deref(),
            Some("https://h.example/v1/responses")
        );

        backend_port::set(1);
        for (branch, bypass) in [("bypass", true), ("backend unreachable", false)] {
            // Plain TCP: a TLS ClientHello reaching it proves the forwarder
            // dialed the plugin's origin; the handshake then fails (502).
            let (tls_listener, tls_addr) = bind_ephemeral().await;
            let dialed = tokio::spawn(async move {
                let (mut sock, _) = tls_listener.accept().await.expect("origin accept");
                let mut first = [0u8; 1];
                sock.read_exact(&mut first).await.ok().map(|_| first[0])
            });
            let (intercept_addr, run_task) = spawn_direct_intercept(bypass, false).await;
            let request = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: opencode/1.18.5\r\nx-headroom-base-url: https://127.0.0.1:{}\r\nx-headroom-original-path: /v1beta/openai/chat/completions\r\nContent-Length: 0\r\n\r\n",
                tls_addr.port()
            );
            let response = send_to_intercept(intercept_addr, request.as_bytes()).await;
            assert!(
                response.starts_with(b"HTTP/1.1 502"),
                "{branch}: {:?}",
                String::from_utf8_lossy(&response)
            );
            let first = timeout(Duration::from_secs(5), dialed)
                .await
                .expect("the plugin's origin was dialed in time")
                .expect("origin task ok");
            assert_eq!(first, Some(0x16), "{branch}: no TLS handshake reached it");
            run_task.abort();
        }
        backend_port::reset_for_tests();
    }

    /// New: the intercept must read the backend port per connection so that
    /// when `tool_manager` selects a fallback port mid-launch, in-flight
    /// clients get routed to the new backend without a thread restart.
    #[tokio::test]
    #[serial]
    async fn intercept_picks_up_backend_port_changes_between_connections() {
        let (first_listener, first_addr) = bind_ephemeral().await;
        let (second_listener, second_addr) = bind_ephemeral().await;

        let first_task = tokio::spawn(async move {
            let (mut sock, _) = first_listener.accept().await.expect("first accept");
            let _ = read_until_header_end(&mut sock).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            "first"
        });
        let second_task = tokio::spawn(async move {
            let (mut sock, _) = second_listener.accept().await.expect("second accept");
            let _ = read_until_header_end(&mut sock).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            "second"
        });

        backend_port::set(first_addr.port());

        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let bypass_for_run: BypassFlag = Arc::new(AtomicBool::new(false));
        // Unroutable on purpose. These tests assert on a local fake backend and
        // must never reach the real API: when a stale backend_port sent them down
        // the direct-to-provider fallback, they silently made live calls to
        // api.anthropic.com and failed on the resulting 401 body instead of saying
        // so. Port 1 on loopback refuses instantly, so a stray fallback is a fast,
        // legible failure rather than a network round trip.
        let upstream_base = Arc::new("http://127.0.0.1:1".to_string());
        let token_for_run = token_slot.clone();
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                token_for_run,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass_for_run,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base,
            )
            .await;
        });

        // Send the first request to the original backend.
        let mut first_client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                first_client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut first_client = first_client.expect("intercept reachable");
        let req = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n\r\n",
            intercept_addr.port()
        );
        first_client
            .write_all(req.as_bytes())
            .await
            .expect("write first req");

        let routed_first = timeout(Duration::from_secs(2), first_task)
            .await
            .expect("first backend received request")
            .expect("first task ok");
        assert_eq!(routed_first, "first");

        // Switch the global to the second backend; next connection routes there.
        backend_port::set(second_addr.port());

        let mut second_client = TcpStream::connect(intercept_addr)
            .await
            .expect("connect second");
        second_client
            .write_all(req.as_bytes())
            .await
            .expect("write second req");

        let routed_second = timeout(Duration::from_secs(2), second_task)
            .await
            .expect("second backend received request")
            .expect("second task ok");
        assert_eq!(routed_second, "second");

        run_task.abort();
        backend_port::reset_for_tests();
    }

    // ── codex rate-limit header parsing ─────────────────────────────────────

    #[test]
    fn parse_codex_headers_decodes_primary_secondary_credits() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let head = format!(
            "HTTP/1.1 200 OK\r\n\
             content-type: text/event-stream\r\n\
             x-codex-limit-name: gpt-5.2-codex\r\n\
             x-codex-primary-used-percent: 42.5\r\n\
             x-codex-primary-window-minutes: 300\r\n\
             x-codex-primary-reset-at: {}\r\n\
             x-codex-secondary-used-percent: 12\r\n\
             x-codex-secondary-window-minutes: 10080\r\n\
             x-codex-secondary-reset-at: {}\r\n\
             x-codex-credits-balance: $5.00\r\n\
             x-codex-credits-unlimited: false\r\n\
             \r\n",
            now + 7200,
            now + 86400,
        );
        let snap = parse_codex_rate_limit_headers(head.as_bytes()).expect("snapshot");
        assert_eq!(snap.limit_name.as_deref(), Some("gpt-5.2-codex"));
        let primary = snap.primary.expect("primary");
        assert_eq!(primary.used_percent, 42.5);
        assert_eq!(primary.window_minutes, Some(300));
        assert_eq!(primary.window_label.as_deref(), Some("5h"));
        // Reset is ~7200s out; allow a couple seconds of clock slack.
        let secs = primary.seconds_until_reset.expect("reset");
        assert!((7195..=7200).contains(&secs), "got {secs}");
        let secondary = snap.secondary.expect("secondary");
        assert_eq!(secondary.window_label.as_deref(), Some("168h"));
        assert_eq!(snap.credits_balance.as_deref(), Some("$5.00"));
        assert!(!snap.credits_unlimited);
    }

    #[test]
    fn parse_codex_headers_case_insensitive_and_clamps_past_reset() {
        let head = "HTTP/1.1 429 Too Many Requests\r\n\
             X-Codex-Primary-Used-Percent: 99\r\n\
             X-Codex-Primary-Window-Minutes: 45\r\n\
             X-Codex-Primary-Reset-At: 100\r\n\
             \r\n";
        let snap = parse_codex_rate_limit_headers(head.as_bytes()).expect("snapshot");
        let primary = snap.primary.expect("primary");
        assert_eq!(primary.used_percent, 99.0);
        assert_eq!(primary.window_label.as_deref(), Some("45m"));
        // reset-at is in the distant past -> clamped to 0.
        assert_eq!(primary.seconds_until_reset, Some(0));
    }

    #[test]
    fn parse_codex_headers_absent_returns_none() {
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n";
        assert!(parse_codex_rate_limit_headers(head.as_bytes()).is_none());
    }

    #[test]
    fn parse_codex_headers_partial_head_returns_none() {
        // No header terminator / garbage — must not panic, no signal.
        let head = "HTTP/1.1 200 OK\r\nx-codex-limit-name: codex";
        assert!(parse_codex_rate_limit_headers(head.as_bytes()).is_none());
    }

    // A faithful GET /wham/usage body (shape captured from a live Plus account).
    const USAGE_BODY: &str = r#"{
        "plan_type": "plus",
        "rate_limit": {
            "allowed": true,
            "limit_reached": false,
            "primary_window": {"used_percent": 23, "limit_window_seconds": 18000, "reset_at": 1781276043},
            "secondary_window": {"used_percent": 6, "limit_window_seconds": 604800, "reset_at": 1781622947}
        },
        "credits": {"has_credits": false, "unlimited": false, "balance": "0"},
        "rate_limit_reached_type": null,
        "promo": null
    }"#;

    #[test]
    fn usage_payload_maps_to_snapshot() {
        let payload = serde_json::from_str(USAGE_BODY).expect("json");
        let snap = codex_snapshot_from_usage_payload(&payload).expect("snapshot");
        let primary = snap.primary.expect("primary");
        assert_eq!(primary.used_percent, 23.0);
        assert_eq!(primary.window_minutes, Some(300)); // 18000s rounded up
        let secondary = snap.secondary.expect("secondary");
        assert_eq!(secondary.used_percent, 6.0);
        assert_eq!(secondary.window_minutes, Some(10080)); // 604800s
                                                           // has_credits=false -> "0" balance must not surface as noise.
        assert_eq!(snap.credits_balance, None);
        assert!(!snap.credits_unlimited);
    }

    #[test]
    fn usage_window_minutes_rounds_up() {
        let payload = serde_json::from_str(
            r#"{"rate_limit":{"primary_window":{"used_percent":1,"limit_window_seconds":61}}}"#,
        )
        .expect("json");
        let snap = codex_snapshot_from_usage_payload(&payload).expect("snapshot");
        assert_eq!(snap.primary.expect("primary").window_minutes, Some(2));
    }

    #[test]
    fn usage_credits_balance_kept_when_has_credits() {
        let payload = serde_json::from_str(
            r#"{"rate_limit":{"primary_window":{"used_percent":5}},"credits":{"has_credits":true,"unlimited":false,"balance":"$5.00"}}"#,
        )
        .expect("json");
        let snap = codex_snapshot_from_usage_payload(&payload).expect("snapshot");
        assert_eq!(snap.credits_balance.as_deref(), Some("$5.00"));
    }

    #[test]
    fn usage_empty_payload_returns_none() {
        let payload = serde_json::from_str("{}").expect("json");
        assert!(codex_snapshot_from_usage_payload(&payload).is_none());
        let payload = serde_json::from_str(r#"{"rate_limit":{}}"#).expect("json");
        assert!(codex_snapshot_from_usage_payload(&payload).is_none());
    }

    #[test]
    fn usage_window_missing_used_percent_skipped() {
        let payload = serde_json::from_str(
            r#"{"rate_limit":{"primary_window":{"limit_window_seconds":60}}}"#,
        )
        .expect("json");
        assert!(codex_snapshot_from_usage_payload(&payload).is_none());
    }

    #[test]
    fn extract_header_value_is_case_insensitive() {
        let req = b"GET /v1/responses HTTP/1.1\r\nHost: x\r\nChatGPT-Account-Id: acct_9\r\n\r\n";
        assert_eq!(
            extract_header_value(req, "chatgpt-account-id").as_deref(),
            Some("acct_9")
        );
        assert!(extract_header_value(req, "x-missing").is_none());
    }

    fn jwt_with_plan(plan: &str) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
        let payload_json = format!(
            "{{\"https://api.openai.com/auth\":{{\"chatgpt_plan_type\":\"{plan}\",\"chatgpt_account_id\":\"acct_1\"}}}}"
        );
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn decode_codex_plan_tier_reads_chatgpt_plan_type() {
        assert_eq!(
            decode_codex_plan_tier(&jwt_with_plan("plus")),
            Some(CodexPlanTier::Plus)
        );
        assert_eq!(
            decode_codex_plan_tier(&jwt_with_plan("pro")),
            Some(CodexPlanTier::Pro)
        );
        // Unrecognized claim value still decodes, mapped to Unknown.
        assert_eq!(
            decode_codex_plan_tier(&jwt_with_plan("mystery")),
            Some(CodexPlanTier::Unknown)
        );
    }

    #[test]
    fn decode_codex_plan_tier_rejects_malformed_tokens() {
        assert!(decode_codex_plan_tier("not-a-jwt").is_none());
        assert!(decode_codex_plan_tier("only.two").is_none());
        // Valid JWT shape but no auth claim.
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"sub\":\"x\"}");
        assert!(decode_codex_plan_tier(&format!("h.{payload}.s")).is_none());
    }

    #[test]
    fn claude_plan_usage_reads_the_unified_rate_limit_headers() {
        let head = b"HTTP/1.1 200 OK\r\n\
            anthropic-ratelimit-unified-5h-utilization: 0.345\r\n\
            anthropic-ratelimit-unified-5h-reset: 1790870400\r\n\
            Anthropic-Ratelimit-Unified-7d-Utilization: 1.02\r\n\
            anthropic-ratelimit-unified-7d-reset: 1791216000\r\n\r\nevent: message_start\n";
        let usage = super::parse_claude_plan_usage(head).expect("usage");
        let five = usage.five_hour.expect("5h");
        assert!((five.used_percent - 34.5).abs() < 1e-9);
        assert_eq!(five.resets_at, 1_790_870_400);
        assert_eq!(usage.seven_day.expect("7d").resets_at, 1_791_216_000);
        // 0.29 * 100.0 is 28.999...; the readers truncate, so it must land on 29.
        let head = b"HTTP/1.1 200 OK\r\n\
            anthropic-ratelimit-unified-5h-utilization: 0.29\r\n\
            anthropic-ratelimit-unified-5h-reset: 1790870400\r\n\
            anthropic-ratelimit-unified-7d-utilization: NaN\r\n\
            anthropic-ratelimit-unified-7d-reset: 1791216000\r\n\r\n";
        let usage = super::parse_claude_plan_usage(head).expect("usage");
        assert_eq!(usage.five_hour.expect("5h").used_percent.trunc(), 29.0);
        // A non-finite value would persist as null and reset the statusline file.
        assert_eq!(usage.seven_day, None);
        // API-key traffic carries none of them.
        assert_eq!(
            super::parse_claude_plan_usage(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            ),
            None
        );
    }

    #[test]
    fn codex_window_label_formats() {
        assert_eq!(codex_window_label(45), "45m");
        assert_eq!(codex_window_label(300), "5h");
        assert_eq!(codex_window_label(10080), "168h");
        assert_eq!(codex_window_label(90), "1h30m");
    }

    #[tokio::test]
    #[serial]
    async fn intercept_passes_codex_models_catalog_through() {
        // Codex's catalog reaches it as OpenAI served it. Flipping
        // `use_responses_lite` to false (0.5.9-0.9.65) changed Codex's prompt
        // format, so every new thread's first request missed OpenAI's warm
        // prefix: 3,712 tokens cached instead of 13,696 (2026-11-18).
        let models_json = br#"{"models":[{"slug":"gpt-5.5","use_responses_lite":true}]}"#.to_vec();
        let (backend_listener, backend_addr) = bind_ephemeral().await;
        let backend_task = tokio::spawn(async move {
            let (mut sock, _) = backend_listener.accept().await.expect("backend accept");
            let _ = read_until_header_end(&mut sock).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                models_json.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.write_all(&models_json).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        backend_port::set(backend_addr.port());

        let token_slot: SharedToken = Arc::new(Mutex::new(None));
        let intercept_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("intercept bind");
        let intercept_addr = intercept_listener.local_addr().expect("intercept addr");
        let slot_for_run = token_slot.clone();
        let bypass_for_run: BypassFlag = Arc::new(AtomicBool::new(false));
        // Unroutable on purpose. These tests assert on a local fake backend and
        // must never reach the real API: when a stale backend_port sent them down
        // the direct-to-provider fallback, they silently made live calls to
        // api.anthropic.com and failed on the resulting 401 body instead of saying
        // so. Port 1 on loopback refuses instantly, so a stray fallback is a fast,
        // legible failure rather than a network round trip.
        let upstream_base = Arc::new("http://127.0.0.1:1".to_string());
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
        let run_task = tokio::spawn(async move {
            accept_connections(
                intercept_listener,
                slot_for_run,
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                bypass_for_run,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
                fresh_bearer_tx,
                upstream_base,
            )
            .await;
        });

        let mut client = None;
        for _ in 0..50 {
            if let Ok(c) = TcpStream::connect(intercept_addr).await {
                client = Some(c);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut client = client.expect("intercept reachable");

        let request = format!(
            "GET /v1/models?client_version=0.167.0 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            intercept_addr.port()
        );
        client
            .write_all(request.as_bytes())
            .await
            .expect("write request");

        let mut response = Vec::new();
        let mut tmp = [0u8; 4096];
        // Generous: the loop exits the moment the body parses, and 2s timed out
        // with no response head at all under a loaded full-suite run.
        let read_completed = timeout(Duration::from_secs(10), async {
            loop {
                match client.read(&mut tmp).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        response.extend_from_slice(&tmp[..n]);
                        if let Some(end) = find_header_end(&response) {
                            if serde_json::from_slice::<serde_json::Value>(&response[end + 4..])
                                .is_ok()
                            {
                                break;
                            }
                        }
                    }
                }
            }
        })
        .await;

        let end = find_header_end(&response).expect("response head complete");
        let raw = &response[end + 4..];
        // Self-diagnosing on failure: this test is flaky under parallel load
        // and "json body: trailing characters" alone cannot distinguish a
        // read that ran out of time from a body whose framing is wrong.
        // Truncation would report "EOF while parsing"; "trailing characters"
        // means the slice did not start where we think it did.
        let body: serde_json::Value = serde_json::from_slice(raw).unwrap_or_else(|e| {
            panic!(
                "json body: {e}\n  read loop finished within budget: {}\n  {} body bytes, \
                 first 80: {:?}",
                read_completed.is_ok(),
                raw.len(),
                String::from_utf8_lossy(&raw[..raw.len().min(80)])
            )
        });
        assert_eq!(
            body["models"][0]["use_responses_lite"],
            serde_json::Value::Bool(true),
            "Codex models catalog must pass through unrewritten: {body}"
        );

        run_task.abort();
        backend_task.abort();
        backend_port::reset_for_tests();
    }

    #[test]
    fn codex_error_summary_extracts_structural_fields_only() {
        let body = br#"{"error":{"message":"Invalid prompt: SECRET user content here","type":"invalid_request_error","param":"messages","code":"invalid_prompt"}}"#;
        let summary = codex_error_summary(body);
        assert_eq!(
            summary,
            "type=invalid_request_error code=invalid_prompt param=messages"
        );
        assert!(
            !summary.contains("SECRET"),
            "free-text message must never reach Sentry: {summary}"
        );
    }

    #[test]
    fn codex_streak_report_keys_on_error_class_and_keeps_an_inband_message() {
        // OpenAI's in-band error event, the shape RUST-NY's 0.9.37 events had.
        let inband = br#"{"type":"error","error":{"type":"internal_error","message":"response protection is unavailable"}}"#;
        assert_eq!(codex_error_class(inband), ["internal_error", "-"]);
        assert_eq!(
            codex_inband_message(inband).as_deref(),
            Some("response protection is unavailable")
        );
        let outage = br#"{"error":{"type":"server_error","code":"server_is_overloaded"}}"#;
        assert_eq!(
            codex_error_class(outage),
            ["server_error", "server_is_overloaded"]
        );
        assert_eq!(codex_error_class(b""), ["-", "-"]);
        assert_eq!(codex_error_class(b"event: error\ndata: {"), ["-", "-"]);
        // RUST-R7: the backend's streaming 502 keys on its code, not `-/-`.
        let tls = b"event: error\ndata: {\"error\":{\"message\":\"m\",\"type\":\"connection_error\",\"code\":\"upstream_tls_error\"}}\n\n";
        assert_eq!(
            codex_error_class(tls),
            ["connection_error", "upstream_tls_error"]
        );
        assert_eq!(
            codex_error_summary(tls),
            "type=connection_error code=upstream_tls_error param=-"
        );
        // A value shaped like content never becomes a fingerprint key.
        assert_eq!(
            codex_error_class(br#"{"error":{"type":"my secret prompt"}}"#),
            ["-", "-"]
        );
        // Cut at 80 chars, and dropped whole when its opening words quote.
        let long = format!(r#"{{"error":{{"message":"{}"}}}}"#, "ab ".repeat(40));
        assert_eq!(
            codex_inband_message(long.as_bytes()).map(|m| m.len()),
            Some(80)
        );
        assert_eq!(
            codex_inband_message(br#"{"error":{"message":"Invalid value: 'my secret prompt'"}}"#),
            None
        );
    }

    #[test]
    fn failed_request_status_counts_every_error_but_429() {
        assert!([400, 401, 413, 500, 502, 529]
            .into_iter()
            .all(is_failed_request_status));
        assert!(![200, 204, 304, 429]
            .into_iter()
            .any(is_failed_request_status));
    }

    #[test]
    fn codex_error_summary_handles_non_json() {
        assert_eq!(
            codex_error_summary(b"<html>gateway error</html>"),
            "unparseable error body (26 bytes)"
        );
    }

    #[test]
    fn codex_error_summary_describes_shape_when_fields_are_absent() {
        // The RUST-4V case: valid JSON, none of type/code/param, which used to
        // render as the useless "type=- code=- param=-".
        let summary = codex_error_summary(br#"{"detail":"nope","status":400}"#);
        assert_eq!(
            summary,
            "no structural error fields; shape=object{detail,status} (30 bytes) detail=nope"
        );
        // A detail that could be echoing request content (quotes, brackets,
        // too long) is dropped; the shape still reports.
        assert_eq!(
            codex_error_summary(br#"{"detail":"bad input: {\"x\": 1}"}"#),
            "no structural error fields; shape=object{detail} (34 bytes)"
        );
        // RUST-FD: the class rides in `errorType`; the free-text `error` never does.
        assert_eq!(
            codex_error_summary(
                br#"{"success":false,"error":"SECRET prompt","errorType":"invalid_request"}"#
            ),
            "no structural error fields; shape=object{error,errorType,success} (71 bytes) \
             errorType=invalid_request"
        );
        assert!(!codex_error_summary(br#"{"errorType":"has spaces SECRET"}"#).contains("SECRET"));
        let long = format!(r#"{{"detail":"{}"}}"#, "a".repeat(121));
        assert!(!codex_error_summary(long.as_bytes()).contains("detail="));
        // An auth error naming the rejected account is the likeliest way a
        // real address ends up here, and extras are only scrubbed for $HOME.
        assert!(!codex_error_summary(
            br#"{"detail":"user jeremy@example.com is not authorized for this org"}"#
        )
        .contains("detail="));
        // `{"error": "..."}` — error present but a string, so no fields resolve.
        assert_eq!(
            codex_error_summary(br#"{"error":"boom"}"#),
            "no structural error fields; shape=object{error} (16 bytes)"
        );
        // An empty object and a bare null are both distinguishable now.
        assert_eq!(
            codex_error_summary(b"{}"),
            "no structural error fields; shape=object{} (2 bytes)"
        );
        assert_eq!(
            codex_error_summary(b"null"),
            "no structural error fields; shape=null (4 bytes)"
        );
    }

    #[test]
    fn codex_error_summary_still_prefers_structural_fields() {
        // A partially-populated body must keep the field rendering, not fall
        // through to the shape branch.
        assert_eq!(
            codex_error_summary(br#"{"error":{"code":"invalid_prompt"}}"#),
            "type=- code=invalid_prompt param=-"
        );
    }

    #[test]
    fn upstream_403_fingerprint_splits_by_error_class() {
        use super::upstream_error_fingerprint as fp;
        // RUST-G5's two latest opencode 403s: Zen's free-tier gate and a gateway.
        let zen = br#"{"type":"error","error":{"type":"FreeTierError","message":"m"}}"#;
        let gateway =
            br#"{"error":{"type":"invalid_request_error","code":"provider_permission_denied"}}"#;
        assert_eq!(
            fp("opencode", 403, false, zen),
            ["upstream-error", "opencode", "403", "FreeTierError", "-"]
        );
        assert_eq!(
            fp("opencode", 403, false, gateway),
            [
                "upstream-error",
                "opencode",
                "403",
                "invalid_request_error",
                "provider_permission_denied"
            ]
        );
        // Every other status, and codex, keep the grouping their issues carry.
        assert_eq!(
            fp("opencode", 400, false, gateway),
            ["upstream-error", "opencode", "400"]
        );
        assert_eq!(
            fp("codex", 403, false, zen),
            ["codex-upstream-error", "403"]
        );
        assert_eq!(
            fp("opencode", 502, true, zen),
            ["upstream-tls-interception", "opencode"]
        );
    }

    #[test]
    fn codex_error_shape_tag_stays_low_cardinality_and_content_free() {
        assert_eq!(
            codex_error_shape_tag(br#"{"error":{"code":"x"}}"#),
            "object{error}"
        );
        assert_eq!(codex_error_shape_tag(b"<html>502</html>"), "non-json");
        assert_eq!(codex_error_shape_tag(b""), "empty");
        assert_eq!(codex_error_shape_tag(b"[]"), "array");

        // Keys are sorted (stable tag value) and capped at SHAPE_MAX_KEYS.
        let many = (0..20)
            .map(|i| format!("\"k{i:02}\":1"))
            .collect::<Vec<_>>()
            .join(",");
        let tag = codex_error_shape_tag(format!("{{{many}}}").as_bytes());
        assert_eq!(tag, "object{k00,k01,k02,k03,k04,k05,k06,k07}");

        // A key shaped like user content is dropped rather than forwarded.
        let leaky = br#"{"Summarise this: my password is hunter2":1,"detail":2}"#;
        let tag = codex_error_shape_tag(leaky);
        assert_eq!(tag, "object{detail}");
        assert!(!tag.contains("hunter2"), "{tag}");
    }

    #[test]
    fn anthropic_error_shape_classifies_tool_search_400s_content_free() {
        // Streams as SSE, so it must match on the raw framed bytes.
        let sse = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Tool reference 'mcp__headroom__headroom_compress' not found in available tools\"}}\n\n";
        assert_eq!(
            super::anthropic_error_shape(sse),
            Some("tool_reference_not_found")
        );
        // The classification never carries the offending tool name.
        assert!(!super::anthropic_error_shape(sse)
            .unwrap()
            .contains("headroom"));

        let deferred = br#"{"error":{"message":"At least one tool must have defer_loading=false. All tools cannot be deferred."}}"#;
        assert_eq!(
            super::anthropic_error_shape(deferred),
            Some("all_tools_deferred")
        );

        // The CCR-repair adjacency 400 ("API Error: 400 due to tool use
        // concurrency issues"), counted by release without its ids or index.
        let adjacency = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages.255: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_012Zqt7AE3Xy4ctFGWSjAPw7. Each `tool_use` block must have a corresponding `tool_result` block in the next message.\"}}\n\n";
        let tag = super::anthropic_error_shape(adjacency);
        assert_eq!(tag, Some("tool_use_without_result"));
        assert!(!tag.unwrap().contains("toolu_") && !tag.unwrap().contains("255"));

        // The RUST-BT/BS messages, each to a label that carries no request
        // content: no token counts, indexes, model ids or image sizes.
        for (body, label) in [
            (&br#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-opus-9"},"request_id":"req_1"}"#[..], "model_not_found"),
            (br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 215023 tokens > 200000 maximum"}}"#, "prompt_too_long"),
            (b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages.4.content.0: unexpected `tool_use_id` found in `tool_result` blocks: toolu_01A. Each `tool_result` block must have a corresponding `tool_use` block in the previous message.\"}}\n\n", "orphan_tool_result"),
            (br#"{"error":{"type":"invalid_request_error","message":"messages.9.content.0: `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified. These blocks must remain as they were in the original response."}}"#, "thinking_block_modified"),
            (br#"{"error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#, "thinking_signature_invalid"),
            (br#"{"error":{"type":"invalid_request_error","message":"messages.21.content.0.thinking.estimated_tokens: Extra inputs are not permitted"}}"#, "extra_input_field"),
            (br#"{"error":{"type":"invalid_request_error","message":"messages.3.content.1: text content blocks must be non-empty"}}"#, "empty_text_block"),
            (br#"{"error":{"type":"invalid_request_error","message":"A maximum of 4 blocks with cache_control may be provided. Found 5."}}"#, "too_many_cache_breakpoints"),
            (br#"{"error":{"type":"invalid_request_error","message":"messages.7.content.2.image.source.base64: image exceeds 5 MB maximum: 6291456 bytes > 5242880 bytes"}}"#, "image_too_large"),
            (br#"{"error":{"type":"invalid_request_error","message":"Could not process image"}}"#, "image_unprocessable"),
        ] {
            let tag = super::anthropic_error_shape(body);
            assert_eq!(tag, Some(label), "{}", String::from_utf8_lossy(body));
            assert!(!tag.unwrap().chars().any(|c| c.is_ascii_digit()), "{label}");
        }
        // A 404 that names no model is not a model miss.
        assert_eq!(
            super::anthropic_error_shape(
                br#"{"error":{"type":"not_found_error","message":"Not Found"}}"#
            ),
            None
        );

        // Unrelated bodies fall through to the codex classifier.
        assert_eq!(
            super::anthropic_error_shape(br#"{"error":"overloaded"}"#),
            None
        );
        assert_eq!(super::anthropic_error_shape(b""), None);
    }

    #[test]
    fn response_content_type_strips_parameters() {
        let head =
            b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json; charset=utf-8\r\n\r\n";
        assert_eq!(
            response_content_type(head).as_deref(),
            Some("application/json")
        );
        let sse = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        assert_eq!(
            response_content_type(sse).as_deref(),
            Some("text/event-stream")
        );
        assert_eq!(response_content_type(b"HTTP/1.1 400 Bad\r\n\r\n"), None);
    }

    #[test]
    fn geo_blocked_codex_error_detects_unsupported_region() {
        // The exact shape RUST-4H captured 139 times.
        let body = br#"{"error":{"message":"Country, region, or territory not supported","type":"request_forbidden","code":"unsupported_country_region_territory","param":null}}"#;
        assert!(is_geo_blocked_codex_error(body));
    }

    #[test]
    fn geo_blocked_codex_error_ignores_other_403s() {
        // An org-verification 403 IS actionable and must still reach Sentry.
        let body =
            br#"{"error":{"type":"request_forbidden","code":"organization_must_be_verified"}}"#;
        assert!(!is_geo_blocked_codex_error(body));
        // Unrelated shapes must not be mistaken for a geo-block.
        assert!(!is_geo_blocked_codex_error(
            br#"{"error":{"type":"invalid_request_error","code":"invalid_prompt"}}"#
        ));
        assert!(!is_geo_blocked_codex_error(b"<html>gateway error</html>"));
        assert!(!is_geo_blocked_codex_error(b""));
        // A null code must not panic or match.
        assert!(!is_geo_blocked_codex_error(br#"{"error":{"code":null}}"#));
    }

    #[test]
    fn geo_blocked_anthropic_error_is_the_forbidden_type_only() {
        // RUST-TN's region block, as JSON and as the backend's SSE error frame.
        let body =
            br#"{"type":"error","error":{"type":"forbidden","message":"Request not allowed"}}"#;
        assert!(is_geo_blocked_anthropic_error(body));
        let mut sse = b"event: error\ndata: ".to_vec();
        sse.extend_from_slice(body);
        assert!(is_geo_blocked_anthropic_error(&sse));
        // An account-level refusal (RUST-TH) must still reach Sentry.
        assert!(!is_geo_blocked_anthropic_error(
            br#"{"type":"error","error":{"type":"permission_error","message":"m"}}"#
        ));
        assert!(!is_geo_blocked_anthropic_error(b"<html>forbidden</html>"));
        assert!(!is_geo_blocked_anthropic_error(b""));
    }

    #[test]
    fn quota_exhausted_error_reads_the_code_whatever_the_status() {
        // RUST-YA's body, sent with a 433.
        assert!(is_quota_exhausted_error(
            br#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"m"}}"#
        ));
        assert!(is_quota_exhausted_error(
            br#"{"error":{"type":"invalid_request_error","code":"credit_balance_exhausted"}}"#
        ));
        assert!(!is_quota_exhausted_error(
            br#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded"}}"#
        ));
        assert!(!is_quota_exhausted_error(b""));
    }

    #[test]
    fn geo_blocked_opencode_error_is_zens_region_type_only() {
        // RUST-TS's body shape, `object{error,type}`.
        assert!(is_geo_blocked_opencode_error(
            br#"{"type":"RegionError","error":"m"}"#
        ));
        // Zen's free-tier refusal (RUST-G5's split) must still reach Sentry.
        assert!(!is_geo_blocked_opencode_error(
            br#"{"type":"FreeTierError","error":"m"}"#
        ));
        assert!(!is_geo_blocked_opencode_error(b""));
    }

    #[test]
    fn outdated_opencode_error_is_zens_upgrade_type_only() {
        // RUST-MG's body shape, `object{error,type}`.
        assert!(is_outdated_opencode_error(
            br#"{"type":"UpgradeRequired","error":"m"}"#
        ));
        assert!(!is_outdated_opencode_error(
            br#"{"type":"FreeTierError","error":"m"}"#
        ));
        assert!(!is_outdated_opencode_error(
            br#"{"error":{"type":"UpgradeRequired","message":"m"}}"#
        ));
        assert!(!is_outdated_opencode_error(b""));
    }

    #[test]
    fn only_the_zen_version_refusal_is_excluded_from_upstream_reporting() {
        #[derive(Default)]
        struct Capture(Mutex<Vec<String>>);
        impl sentry::Transport for Capture {
            fn send_envelope(&self, envelope: sentry::Envelope) {
                if let Some(message) = envelope.event().and_then(|event| event.message.clone()) {
                    self.0.lock().push(message);
                }
            }
        }

        let capture = Arc::new(Capture::default());
        let sentry_client = sentry::Client::from(sentry::ClientOptions {
            dsn: Some("https://public@sentry.invalid/1".parse().unwrap()),
            transport: Some(Arc::new(capture.clone())),
            ..Default::default()
        });
        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::new(sentry_client)),
            Arc::default(),
        ));
        let zen = br#"{"error":"m","type":"UpgradeRequired"}"#;
        let other = br#"{"error":{"message":"m","type":"UpgradeRequired"}}"#;
        let report = |status, path, body: &[u8]| {
            let head = format!("HTTP/1.1 {status} Test response\r\n\r\n");
            super::report_upstream_error("opencode", status, path, None, head.as_bytes(), body);
        };
        sentry::Hub::run(hub, || {
            report(426, "/zen", zen);
            report(426, "/other", other);
            report(409, "/conflict", zen);
        });
        super::UPSTREAM_ERROR_LAST_REPORTED
            .lock()
            .retain(|((client, status), _)| *client != "opencode" || !matches!(status, 409 | 426));
        assert_eq!(
            *capture.0.lock(),
            [
                "opencode upstream error 426 on /other",
                "opencode upstream error 409 on /conflict",
            ]
        );
    }

    #[test]
    fn compression_refused_splits_our_413_from_size_caps() {
        // The backend's fail-closed refusal after its own compression failed.
        assert!(is_compression_refused_error(
            br#"{"detail":{"error":{"type":"compression_refused","message":"headroom: compression timeout on a 9000000-byte request"}}}"#
        ));
        // RUST-K6 (opencode gateway), RUST-55 (codex), RUST-F7 (claude-code).
        assert!(!is_compression_refused_error(
            br#"{"error":{"type":"gateway_error","message":"payload too large"}}"#
        ));
        assert!(!is_compression_refused_error(
            br#"{"error":{"type":"invalid_request_error","code":"request_too_large"}}"#
        ));
        assert!(!is_compression_refused_error(
            br#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#
        ));
        assert!(!is_compression_refused_error(b""));
    }

    #[test]
    fn headroom_body_limit_errors_are_distinct_from_provider_caps() {
        assert!(super::is_headroom_body_limit_error(
            br#"{"error":{"message":"Invalid request body: too large","type":"invalid_request_error","code":"invalid_json"}}"#
        ));
        assert!(super::is_headroom_body_limit_error(
            br#"{"error":{"message":"Request body too large. Maximum size is 100MB","type":"invalid_request_error","code":"request_too_large"}}"#
        ));
        assert!(!super::is_headroom_body_limit_error(
            br#"{"error":{"type":"invalid_request_error","code":"request_too_large"}}"#
        ));
        assert!(!super::is_headroom_body_limit_error(
            br#"{"error":{"type":"gateway_error","message":"payload too large"}}"#
        ));
        assert!(!super::is_headroom_body_limit_error(b""));
    }

    #[test]
    fn headroom_body_limit_errors_include_anthropic_handler_shapes() {
        // The pinned wheel's /v1/messages and /v1/messages/count_tokens
        // handlers omit OpenAI's error.code, for both size rejection paths.
        assert!(super::is_headroom_body_limit_error(
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"Invalid request body: too large"}}"#
        ));
        assert!(super::is_headroom_body_limit_error(
            br#"{"type":"error","error":{"type":"request_too_large","message":"Request body too large. Maximum size is 100MB"}}"#
        ));
        // Provider errors of the same types still stay in their own buckets.
        for body in [
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long"}}"#.as_slice(),
            br#"{"type":"error","error":{"type":"request_too_large","message":"request exceeds provider limit"}}"#,
            br#"{"error":{"type":"invalid_request_error","code":"other_error","message":"Invalid request body: too large"}}"#,
        ] {
            assert!(!super::is_headroom_body_limit_error(body));
        }
    }

    #[tokio::test]
    #[serial]
    async fn backend_body_limit_report_carries_claude_request_size() {
        use sentry::SentryFutureExt;
        use std::sync::atomic::Ordering;

        #[derive(Default)]
        struct Capture(Mutex<Option<sentry::protocol::Event<'static>>>);
        impl sentry::Transport for Capture {
            fn send_envelope(&self, envelope: sentry::Envelope) {
                *self.0.lock() = envelope.event().cloned();
            }
        }

        let capture = Arc::new(Capture::default());
        let sentry_client = sentry::Client::from(sentry::ClientOptions {
            dsn: Some("https://public@sentry.invalid/1".parse().unwrap()),
            transport: Some(Arc::new(capture.clone())),
            ..Default::default()
        });
        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::new(sentry_client)),
            Arc::default(),
        ));
        let (backend, backend_addr) = bind_ephemeral().await;
        let (intercept, intercept_addr) = bind_ephemeral().await;
        let mut client = TcpStream::connect(intercept_addr).await.unwrap();
        let (accepted, _) = intercept.accept().await.unwrap();
        let (fresh_bearer_tx, _fresh_bearer_rx) = std::sync::mpsc::channel();

        // This test exercises the relay without sending onboarding beacons.
        let optimized = FIRST_OPTIMIZED_REQUEST_REPORTED.swap(true, Ordering::AcqRel);
        let prompt = super::FIRST_PROMPT_REQUEST_REPORTED.swap(true, Ordering::AcqRel);
        backend_port::set(backend_addr.port());
        let result = timeout(Duration::from_secs(5), async {
            let relay = super::handle(
                accepted,
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::default(),
                Arc::default(),
                fresh_bearer_tx,
                Arc::new("http://127.0.0.1:9".to_string()),
            )
            .bind_hub(hub);
            let backend_reply = async {
                let (mut socket, _) = backend.accept().await.unwrap();
                read_until_header_end(&mut socket).await;
                socket.write_all(b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\n\r\n{\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Invalid request body: too large\"}}").await.unwrap();
            };
            let request = async {
                client.write_all(b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: claude-cli/test\r\nContent-Length: 110000000\r\n\r\n").await.unwrap();
                let mut response = Vec::new();
                client.read_to_end(&mut response).await.unwrap();
                response
            };
            tokio::join!(relay, backend_reply, request).2
        }).await;
        backend_port::reset_for_tests();
        FIRST_OPTIMIZED_REQUEST_REPORTED.store(optimized, Ordering::Release);
        super::FIRST_PROMPT_REQUEST_REPORTED.store(prompt, Ordering::Release);

        assert!(result.unwrap().starts_with(b"HTTP/1.1 413"));
        let event = capture.0.lock().take().expect("backend 413 Sentry event");
        assert_eq!(event.tags["body_limit_source"], "backend");
        assert_eq!(event.extra.get("request_bytes"), Some(&110_000_000.into()));
    }

    #[tokio::test]
    #[serial]
    async fn direct_body_cap_reports_headrooms_own_refusals() {
        use sentry::SentryFutureExt;
        use std::sync::atomic::Ordering;

        #[derive(Default)]
        struct Capture(Mutex<Vec<sentry::protocol::Event<'static>>>);
        impl sentry::Transport for Capture {
            fn send_envelope(&self, envelope: sentry::Envelope) {
                self.0.lock().extend(envelope.event().cloned());
            }
        }

        // RUST-YQ: a 163 MiB Claude request on the direct path is past
        // Anthropic's 32 MB cap, so it is the client's to see, not Sentry's.
        let capture = Arc::new(Capture::default());
        crate::upstream_override::publish(Default::default());
        for (path, headers, upstream, reported_client) in [
            (
                "/v1/messages?beta=true",
                "",
                super::ANTHROPIC_DIRECT_BASE,
                None,
            ),
            (
                "/v1/responses",
                "",
                super::ANTHROPIC_DIRECT_BASE,
                Some("codex"),
            ),
            ("/v1/messages", "", "http://127.0.0.1:9", Some("other")),
            (
                "/v1/messages/batches",
                "",
                super::ANTHROPIC_DIRECT_BASE,
                Some("other"),
            ),
            (
                "/v1/chat/completions",
                "x-headroom-base-url: https://provider.example\r\n",
                super::ANTHROPIC_DIRECT_BASE,
                Some("other"),
            ),
        ] {
            let head = format!(
                "POST {path} HTTP/1.1\r\n{headers}Content-Length: 171349377\r\nExpect: 100-continue\r\n\r\n"
            );
            super::HEADROOM_BODY_LIMIT_LAST_REPORTED.store(0, Ordering::Relaxed);
            capture.0.lock().clear();
            let hub = Arc::new(sentry::Hub::new(
                Some(Arc::new(sentry::Client::from(sentry::ClientOptions {
                    dsn: Some("https://public@sentry.invalid/1".parse().unwrap()),
                    transport: Some(Arc::new(capture.clone())),
                    ..Default::default()
                }))),
                Arc::default(),
            ));
            let (intercept, intercept_addr) = bind_ephemeral().await;
            let mut client = TcpStream::connect(intercept_addr).await.unwrap();
            let (accepted, _) = intercept.accept().await.unwrap();
            super::forward_direct_to_anthropic(accepted, head.into_bytes(), upstream)
                .bind_hub(hub)
                .await;
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.unwrap();
            let response = String::from_utf8(response).unwrap();
            // The final refusal must arrive before the client starts uploading.
            assert!(response.starts_with("HTTP/1.1 413"), "{response}");
            assert!(response.contains("\r\nConnection: close\r\n"), "{response}");
            assert_eq!(
                response.contains("\"request_too_large\""),
                reported_client.is_none(),
                "{path} at {upstream}: {response}"
            );
            let events = capture.0.lock();
            assert_eq!(events.len(), usize::from(reported_client.is_some()));
            assert_eq!(
                events
                    .first()
                    .map(|event| event.tags["upstream_client"].as_str()),
                reported_client
            );
        }
        // Unthrottle, or the backend 413 test sees its report dropped.
        super::HEADROOM_BODY_LIMIT_LAST_REPORTED.store(0, Ordering::Relaxed);
    }

    #[test]
    fn ccr_retrieve_path_matches_only_the_backends_route() {
        assert!(is_ccr_retrieve_path("/v1/retrieve"));
        assert!(is_ccr_retrieve_path(
            "/v1/retrieve/f2ac2682a439084659cd6201"
        ));
        assert!(is_ccr_retrieve_path("/v1/retrieve/tool_call?x=1"));
        assert!(!is_ccr_retrieve_path("/v1/retrieved"));
        assert!(!is_ccr_retrieve_path("/v1/messages?beta=true"));
    }

    #[tokio::test]
    async fn inflight_semaphore_fails_fast_when_exhausted() {
        // A saturated pool must reject via try_acquire_owned so `handle` takes
        // the 503 branch instead of connecting and holding another FD pair.
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let held = sem.clone().try_acquire_owned().expect("first permit");
        assert!(
            sem.clone().try_acquire_owned().is_err(),
            "should be saturated"
        );
        drop(held);
        assert!(sem.try_acquire_owned().is_ok(), "permit released on drop");
    }

    // Exact GA wire shape captured from a live bricked session: content is a
    // dict holding tool_references.
    fn tool_search_body(ref_names: &[&str], tool_names: &[&str]) -> Vec<u8> {
        let refs: Vec<serde_json::Value> = ref_names
            .iter()
            .map(|n| serde_json::json!({"type": "tool_reference", "tool_name": n}))
            .collect();
        let tools: Vec<serde_json::Value> = tool_names
            .iter()
            .map(|n| serde_json::json!({"name": n, "input_schema": {"type": "object"}}))
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "tools": tools,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "searching"},
                    {"type": "tool_search_tool_result",
                     "tool_use_id": "srvtoolu_x",
                     "content": {"type": "tool_search_tool_search_result",
                                 "tool_references": refs}}
                ]}
            ]
        }))
        .unwrap()
    }

    fn reference_names(body: &[u8]) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap();
        v["messages"][1]["content"][1]["content"]["tool_references"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["tool_name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn sanitize_drops_only_the_stale_reference() {
        let body = tool_search_body(
            &["headroom_retrieve", "mcp__headroom__headroom_retrieve"],
            &["mcp__headroom__headroom_retrieve"],
        );
        let out = sanitize_stale_tool_references(body, "/v1/messages?beta=true");
        assert_eq!(
            reference_names(&out),
            vec!["mcp__headroom__headroom_retrieve"]
        );
    }

    #[test]
    fn sanitize_noop_returns_identical_bytes() {
        let body = tool_search_body(&["kept"], &["kept"]);
        let out = sanitize_stale_tool_references(body.clone(), "/v1/messages");
        assert_eq!(out, body, "resolvable references must be byte-untouched");
    }

    #[test]
    fn sanitize_all_stale_leaves_empty_reference_list() {
        // An empty tool_references list is accepted upstream (observed in a
        // live transcript), so the block itself must survive.
        let body = tool_search_body(&["gone_a", "gone_b"], &["other"]);
        let out = sanitize_stale_tool_references(body, "/v1/messages");
        assert!(reference_names(&out).is_empty());
    }

    #[test]
    fn sanitize_skips_non_messages_paths_and_bad_json() {
        let body = tool_search_body(&["gone"], &[]);
        let out = sanitize_stale_tool_references(body.clone(), "/v1/complete");
        assert_eq!(out, body, "non-messages path must be untouched");

        let junk = b"tool_search_tool_result but not json".to_vec();
        let out = sanitize_stale_tool_references(junk.clone(), "/v1/messages");
        assert_eq!(out, junk, "unparseable body must fail open");
    }

    #[test]
    fn sanitize_handles_list_shaped_content() {
        let body = serde_json::to_vec(&serde_json::json!({
            "tools": [{"name": "kept"}],
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_search_tool_result", "content": [
                    {"type": "tool_reference", "tool_name": "gone"},
                    {"type": "tool_reference", "tool_name": "kept"}
                ]}
            ]}]
        }))
        .unwrap();
        let out = sanitize_stale_tool_references(body, "/v1/messages");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let refs = v["messages"][0]["content"][0]["content"]
            .as_array()
            .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["tool_name"], "kept");
    }

    /// RUST-N9: a tokio I/O driver panic used to end the intercept thread for
    /// good. The supervisor must bring the server back after a panic and stop
    /// once it exits cleanly.
    #[test]
    fn intercept_supervisor_restarts_after_a_runtime_panic() {
        let mut runs = 0;
        super::supervise_intercept(
            || {
                runs += 1;
                let first = runs == 1;
                std::thread::Builder::new().spawn(move || {
                    if first {
                        panic!("unexpected error when polling the I/O driver");
                    }
                })
            },
            std::time::Duration::from_millis(1),
        );
        assert_eq!(runs, 2);
    }
}
