use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Datelike, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::activity_facts::{ActivityFacts, WeeklyTotals};
use crate::bearer::{BearerToken, BEARER_TOKEN_TTL};
use crate::client_adapters::{
    detect_clients, ensure_rtk_integrations, is_rtk_disabled, rtk_integration_status,
};
use crate::models::{
    ActivityEvent, BootstrapFailureReport, BootstrapProgress, ClaudeAccountProfile,
    ClaudeCodeProject, ClientStatus, CodexAccountProfile, CodexRateLimitSnapshot,
    DailySavingsPoint, DashboardState, HeadroomLearnPrereqStatus, HeadroomLearnStatus,
    HourlySavingsPoint, LaunchExperience, RtkRuntimeStatus, RuntimeStatus, RuntimeUpgradeFailure,
    RuntimeUpgradeProgress, TransformationFeedEvent, UpgradeFailurePhase, UsageEvent,
};
use crate::pricing;
use crate::storage::{app_data_dir, config_file, ensure_data_dirs, telemetry_file};
use crate::tool_manager::{
    BootstrapStepUpdate, HeadroomRelease, ManagedRuntime, RtkGainSummary, RuntimeMaintenanceKind,
    ToolManager,
};

/// After this many consecutive failed auto-attempts at the same app version,
/// we stop auto-retrying and surface a persistent banner with a Retry button.
pub const MAX_UPGRADE_AUTO_RETRIES: u32 = 2;

/// Current Terms-of-Service version the user must have accepted to use the app.
/// BUMP THIS whenever the terms on extraheadroom.com/terms change: a release
/// shipping a higher value forces every user to re-accept on first launch,
/// because their locally-stored `accepted_terms_version` will be lower.
pub const REQUIRED_TERMS_VERSION: u32 = 1;

/// Canonical Terms-of-Service URL opened from the acceptance gate.
pub const TERMS_URL: &str = "https://extraheadroom.com/terms";

/// Absolute maximum time we'll wait for the new proxy to come up during
/// boot validation, regardless of observed activity. Bounded so an
/// indefinitely-hung process is still detected eventually. Adaptive stall
/// detection (below) normally fires long before this.
pub const RUNTIME_UPGRADE_BOOT_MAX_SECS: u64 = 600;

/// Hard ceiling that overrides the soft cap above *only* while the HF model
/// cache is still actively growing — i.e. a first-run model download is in
/// flight. A slow connection legitimately needs longer than 600s to pull the
/// multi-GB ONNX weights; failing the upgrade at the soft cap rolled back a
/// download that was still progressing and spammed an Error-level Sentry event
/// (RUST-4A). The stall guard (silence window below) still catches a genuinely
/// idle process long before this. `TimedOut` past this ceiling means the
/// download itself is pathologically slow, not that the proxy hung.
pub const RUNTIME_UPGRADE_BOOT_HARD_MAX_SECS: u64 = 1800;

/// Once this much wall-time has elapsed without /livez success, start
/// checking the proxy log's mtime (and the HF cache size) for progress.
/// Before this, we stay quiet — most fast boots finish well under this
/// threshold.
pub const RUNTIME_UPGRADE_STALL_GRACE_SECS: u64 = 60;

/// If neither the proxy log nor the HF cache has grown in this long
/// (AND we're past the grace period), the proxy is considered stalled
/// and we roll back. Bumped from 45s → 90s after a real first-run upgrade
/// failed: the python process printed its banner, then went silent for
/// ~50s while loading multi-GB ONNX models from the freshly-downloaded
/// HF cache. The log was idle but the proxy was making progress.
pub const RUNTIME_UPGRADE_STALL_SILENCE_SECS: u64 = 90;

enum RuntimeMaintenancePlan {
    Upgrade(HeadroomRelease),
    RequirementsRepair,
}

#[derive(Debug, Default, Clone)]
pub struct PendingMilestones {
    pub token: Vec<u64>,
}

#[derive(Debug, Default, Clone)]
pub struct ActivityObservation {
    #[allow(dead_code)] // read by tests; production callers discard observations
    pub fresh: Vec<ActivityEvent>,
}

/// Emit the runtime upgrade progress event on the given AppHandle.
pub fn emit_runtime_upgrade_progress(app: &tauri::AppHandle, state: &AppState) {
    use tauri::Emitter;
    let _ = app.emit("runtime_upgrade_progress", state.runtime_upgrade_progress());
}

/// Escape hatch: set `HEADROOM_SKIP_RUNTIME_UPGRADE=1` to boot past a
/// persistently-failing upgrade without editing disk state.
pub fn runtime_upgrade_disabled_by_env() -> bool {
    matches!(
        std::env::var("HEADROOM_SKIP_RUNTIME_UPGRADE")
            .ok()
            .as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// One-shot probe of the new proxy. Hits `/livez` on the backend port
/// directly first (bypasses the intercept layer on 6767). Falls back to
/// `/health` for older headroom-ai versions that don't expose `/livez`, then
/// through the intercept layer on 6767 as a last resort — which also succeeds
/// if the proxy is alive but too CPU-saturated to answer a direct probe
/// quickly, since the intercept has its own retry + longer timeout path.
fn probe_proxy_livez(client: &reqwest::blocking::Client) -> bool {
    let backend = crate::backend_port::get();
    let urls = [
        format!("http://127.0.0.1:{backend}/livez"),
        format!("http://127.0.0.1:{backend}/health"),
        "http://127.0.0.1:6767/livez".to_string(),
        "http://127.0.0.1:6767/health".to_string(),
    ];
    for url in &urls {
        if client
            .get(url)
            .send()
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// HuggingFace hub cache path — where transformers/huggingface_hub write
/// downloaded model weights. Returns None if we can't resolve the path or it
/// doesn't exist yet (first-run pre-download).
fn hf_hub_cache_dir() -> Option<std::path::PathBuf> {
    crate::tool_manager::hf_hub_cache_dir().filter(|path| path.exists())
}

/// Total byte size of every regular file under ``path``. Used as a
/// "is the proxy downloading models right now" signal: HF model
/// downloads land in this tree and grow it monotonically, even when
/// the python process is otherwise quiet (no log writes). Errors
/// during the walk are swallowed — a partial sum is still a useful
/// signal, and a zero sum just means we miss this tick of evidence.
///
/// Bounded by ``max_entries`` to keep cost predictable on a warm
/// cache that already has tens of thousands of files.
fn total_dir_size_bytes(path: &std::path::Path, max_entries: usize) -> u64 {
    let mut total: u64 = 0;
    let mut visited: usize = 0;
    let mut stack: Vec<std::path::PathBuf> = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if visited >= max_entries {
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= max_entries {
                break;
            }
            let file_type = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                // HF cache uses symlinks under ``snapshots/`` pointing into
                // ``blobs/``. Counting the blobs is enough; following the
                // symlink would double-count.
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                // fs::metadata: see newest_proxy_log_mtime (a blob being
                // downloaded kept its directory-entry size on Windows).
                if let Ok(meta) = std::fs::metadata(entry.path()) {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

/// Whether log mtime advanced since the last poll. Counts the
/// transition None → Some(t) (first observation after the proxy
/// began writing) as advancement; a Some → None transition does not
/// (logs don't disappear during a healthy boot).
fn log_mtime_advanced(
    prev: Option<std::time::SystemTime>,
    current: Option<std::time::SystemTime>,
) -> bool {
    current.is_some() && current != prev
}

/// Whether the HF cache grew since the last poll. The first
/// observation (no prev) counts as growth iff the directory has
/// any content — that handles the "cache appeared partway through
/// boot" case where the dir didn't exist when we started but does
/// now. A shrink (which can happen if HF prunes its cache during
/// boot — rare but possible) is *not* growth.
fn hf_cache_grew(prev: Option<u64>, current: u64) -> bool {
    match prev {
        Some(p) => current > p,
        None => current > 0,
    }
}

/// Whether the proxy is bound to its loopback port. Activity-only
/// signal — does NOT imply reachability. The kernel still completes
/// `accept()` even when uvicorn's event loop is held by an in-flight
/// upstream call (e.g. a forwarded `POST /v1/messages` retrying
/// against a 429-ing Anthropic), so a successful TCP connect proves
/// the python process is alive and bound, even when no HTTP endpoint
/// (`/livez`, `/health`, `/stats`) answers within the probe window.
/// 1s timeout is enough for a localhost SYN/SYN-ACK and short enough
/// not to dominate the 500ms loop tick if the OS is mid-bind.
fn tcp_port_accepts_connection(addr: std::net::SocketAddr, timeout: std::time::Duration) -> bool {
    std::net::TcpStream::connect_timeout(&addr, timeout).is_ok()
}

/// Probe the proxy's loopback port with a 1s timeout. See
/// [`tcp_port_accepts_connection`] for semantics. The backend port is
/// normally 6768 but may have been switched to a fallback by `backend_port`.
pub(crate) fn proxy_port_accepts_connection() -> bool {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], crate::backend_port::get()).into();
    tcp_port_accepts_connection(addr, std::time::Duration::from_secs(1))
}

/// Parse the `ps -p PID -o time=` accumulated CPU time format.
/// macOS `ps` emits this as `MM:SS.ss`, `HH:MM:SS`, or `D-HH:MM:SS`
/// depending on duration. Returns whole seconds; sub-second precision
/// is dropped (we only care about per-tick advancement, which is
/// always >=1s of CPU work to register).
#[cfg_attr(windows, allow(dead_code))]
fn parse_ps_cpu_time(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (days, rest) = match trimmed.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0u64, trimmed),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let (h, m, s_raw) = match parts.as_slice() {
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        [m, s] => (0u64, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };
    // Drop fractional seconds.
    let s_whole = s_raw.split('.').next()?.parse::<u64>().ok()?;
    Some(days * 86400 + h * 3600 + m * 60 + s_whole)
}

/// Read accumulated CPU time (seconds) for ``pid`` via macOS `ps`.
/// Returns None if the process is gone or `ps` fails. Cheap enough
/// to call on a 500ms boot-validation tick — fork+exec of a tiny
/// system binary, no I/O beyond the kernel proc table.
pub(crate) fn tracked_process_cpu_time_secs(pid: u32) -> Option<u64> {
    // Windows has no `ps`, and the tracked pid is the idle `headroom.exe`
    // launcher rather than the python doing the work. The proxy job's CPU
    // total covers the whole tree; callers only ever ask whether it grew.
    #[cfg(windows)]
    {
        let _ = pid;
        crate::winproc::proxy_job_cpu_time_secs()
    }
    #[cfg(not(windows))]
    {
        let output = crate::proc::command("ps")
            .args(["-p", &pid.to_string(), "-o", "time="])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_ps_cpu_time(&String::from_utf8_lossy(&output.stdout))
    }
}

/// Whether the tracked process's accumulated CPU time advanced since
/// the previous observation. Catches the "alive but silent" case —
/// e.g. ONNX graph compile, model load, any synchronous CPU-bound
/// work in the proxy's lifespan startup that produces no log writes,
/// no HF cache growth, and doesn't yet bind :6768. Treats the first
/// observation (None → Some(>0)) as growth so a process that's
/// already burned cycles before we started polling counts as active;
/// None → Some(0) is "just spawned, not yet doing work" and is NOT
/// growth (matches `hf_cache_grew` semantics).
fn cpu_time_advanced(prev: Option<u64>, current: Option<u64>) -> bool {
    match (prev, current) {
        (Some(p), Some(c)) => c > p,
        (None, Some(c)) => c > 0,
        _ => false,
    }
}

/// Pure decision function for the boot-validation stall guard.
/// Extracted from the polling loop so it can be tested without
/// mocking the filesystem, the network, and a clock.
///
/// Returns true iff we have waited past the grace window AND
/// nothing has refreshed the activity timer for the silence window.
/// Boundaries are strict (>) so consts read intuitively as
/// "starts checking after grace, fires after silence."
fn boot_validation_stalled(
    elapsed: std::time::Duration,
    activity_age: std::time::Duration,
    grace: std::time::Duration,
    silence: std::time::Duration,
) -> bool {
    elapsed > grace && activity_age > silence
}

/// Pure decision for the boot-validation absolute timeout. The soft cap
/// (`max`) applies normally, but while a first-run model download is still
/// growing the HF cache we wait up to `hard_max` instead — a slow download is
/// not a failed boot (Sentry RUST-4A). Extracted from the polling loop so the
/// ceiling logic is testable without a clock or filesystem.
fn boot_validation_timed_out(
    elapsed: std::time::Duration,
    max: std::time::Duration,
    hard_max: std::time::Duration,
    download_active: bool,
) -> bool {
    let ceiling = if download_active { hard_max } else { max };
    elapsed >= ceiling
}

/// Newest mtime of any `headroom-proxy*.log` file in the logs directory, as
/// a "is the proxy doing anything" signal. Returns None if no logs yet.
pub(crate) fn newest_proxy_log_mtime(logs_dir: &std::path::Path) -> Option<std::time::SystemTime> {
    let entries = std::fs::read_dir(logs_dir).ok()?;
    let mut newest: Option<std::time::SystemTime> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("headroom-proxy") || !name_str.ends_with(".log") {
            continue;
        }
        // fs::metadata, not DirEntry::metadata: on Windows the latter is
        // the directory entry's cached copy, which NTFS updates lazily
        // for a file still held open for writing, so a live log (or a
        // model download in progress) looked frozen to this signal.
        if let Ok(meta) = std::fs::metadata(entry.path()) {
            if let Ok(mtime) = meta.modified() {
                newest = Some(match newest {
                    Some(prev) if prev > mtime => prev,
                    _ => mtime,
                });
            }
        }
    }
    newest
}

/// User-facing message shown during boot validation. Evolves with elapsed
/// time and whether the proxy log is actively being written to. Cycles
/// through a rotating set of sub-messages per phase so the UI never looks
/// frozen even when all phases last a while.
fn boot_validation_message(elapsed_secs: u64, active: bool) -> String {
    let prefix = if elapsed_secs < 10 {
        "Launching Headroom".to_string()
    } else if elapsed_secs < 30 {
        if active {
            "Warming up Headroom's runtime".to_string()
        } else {
            "Launching Headroom".to_string()
        }
    } else if elapsed_secs < 90 {
        // Rotate across a few descriptive phrasings so the line changes
        // every ~10 seconds instead of repeating identically.
        let rotation = (elapsed_secs / 10) % 3;
        match rotation {
            0 => "Preparing Headroom's ML subsystems".to_string(),
            1 => "Loading optimization pipeline".to_string(),
            _ => "Initializing caches and request handlers".to_string(),
        }
    } else if elapsed_secs < 240 {
        let rotation = (elapsed_secs / 15) % 3;
        match rotation {
            0 => "Downloading Headroom's ML models (first-run only)".to_string(),
            1 => "Fetching model weights from Hugging Face".to_string(),
            _ => "Preparing model caches for first-time use".to_string(),
        }
    } else {
        "Finishing the first-run download. Slow connections can take a few more minutes".to_string()
    };

    let hint = if active {
        " · activity detected"
    } else if elapsed_secs > 60 {
        " · this is normal for a first-time upgrade"
    } else {
        ""
    };

    format!("{prefix}… ({}s elapsed{})", elapsed_secs, hint)
}

/// Reasons `ensure_headroom_running` may have returned `Ok(())` without
/// actually spawning a tracked child. Captured immediately after the call so
/// a "Stalled" / "NotStarted" Sentry event can attribute the silent no-op.
#[derive(Debug, Clone)]
struct PostSpawnSnapshot {
    tracked_child: bool,
    /// `ToolManager::missing_runtime_marker`; `None` is "installed".
    missing_runtime: Option<&'static str>,
    proxy_bypass: bool,
    pricing_allows_optimization: bool,
    runtime_paused: bool,
    proxy_reachable: bool,
    ensure_error: Option<String>,
}

/// Outcome of the boot-validation loop.
#[derive(Debug)]
pub enum BootValidationOutcome {
    /// Proxy reachable via /livez within the max timeout.
    Reachable,
    /// Proxy process exited before becoming reachable.
    ProcessExited,
    /// No log activity for long enough that we consider the proxy stalled.
    Stalled,
    /// Hit the absolute max without reachability or obvious failure.
    TimedOut,
    /// `ensure_headroom_running` short-circuited or errored — there is no
    /// tracked child to wait on AND no externally-reachable proxy on :6768.
    /// Reported instead of `Stalled` so we don't burn ~120s waiting for a
    /// process that was never going to start.
    NotStarted,
    /// The backend port is held by a named process that is not ours, so the
    /// freshly spawned child can never bind it. That squatter's accept()
    /// keeps the TCP activity signal green, which is how RUST-4A burned the
    /// full 600s boot budget; bail as soon as the occupant is identified.
    ForeignPortOccupant,
}

impl BootValidationOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, BootValidationOutcome::Reachable)
    }
    pub fn label(&self) -> &'static str {
        match self {
            BootValidationOutcome::Reachable => "reachable",
            BootValidationOutcome::ProcessExited => "process_exited",
            BootValidationOutcome::Stalled => "stalled",
            BootValidationOutcome::TimedOut => "timed_out",
            BootValidationOutcome::NotStarted => "not_started",
            BootValidationOutcome::ForeignPortOccupant => "foreign_port_occupant",
        }
    }
}

pub struct AppState {
    pub tool_manager: ToolManager,
    pub recent_usage: Mutex<Vec<UsageEvent>>,
    pub headroom_process: Mutex<Option<Child>>,
    lifecycle_lock: Mutex<()>,
    /// Held for the full duration of a runtime upgrade. A second call to
    /// `run_upgrade_with_ui` tries `try_lock` and bails if already held.
    upgrade_lock: Mutex<()>,
    pub runtime_paused: Mutex<bool>,
    /// True when the watchdog auto-paused the runtime after giving up on
    /// restarting a wedged/unreachable proxy — as opposed to a deliberate
    /// user pause (`runtime_paused` with this false). Drives the self-heal
    /// auto-resume loop (only auto-paused runtimes are retried) and the
    /// "stopped unexpectedly" banner. Cleared by any successful resume and by
    /// an explicit user pause.
    pub runtime_auto_paused: AtomicBool,
    pub runtime_starting: Mutex<bool>,
    /// True while an atomic runtime upgrade is running (install + boot validation).
    /// Gates the watchdog from auto-pausing during the ~minutes-long upgrade.
    pub runtime_upgrade_in_progress: Mutex<bool>,
    /// True only while an upgrade's pip install / rollback mutates the live
    /// venv (the proxy is down on purpose). Unlike `runtime_upgrade_in_progress`,
    /// which relaxes the gates so boot validation can spawn, this refuses every
    /// spawn: a tray open or gate flip mid-install started a proxy off the
    /// half-replaced venv, which locked Scripts\headroom.exe against pip and
    /// served /stats 500s (RUST-29, RUST-JP). A count, not a flag: guards
    /// from different threads (launch recovery, a "Retry update" click) can
    /// overlap, and the first to finish must not clear the other's.
    pub runtime_upgrade_installing: std::sync::atomic::AtomicUsize,
    pub runtime_upgrade_progress: Mutex<RuntimeUpgradeProgress>,
    pub last_startup_error: Mutex<Option<String>>,
    /// Exit status of the last tracked child that died on its own (not via
    /// `stop_headroom`). Every `runtime_status` poll reaps an exited child and
    /// used to discard the status, so a crash-looping backend reached the
    /// watchdog give-up capture as "still_alive_or_untracked" with no exit
    /// code (Sentry RUST-53). Cleared on each successful spawn.
    pub last_child_natural_exit: Mutex<Option<String>>,
    /// Caller of the last `stop_headroom` since the upgrade's boot validation
    /// spawned its child. RUST-R3 (0.9.42, two Windows hosts) ended with no
    /// tracked child and no recorded exit, so something stopped it, and the
    /// event could not say what.
    pub stop_during_validation: Mutex<Option<&'static std::panic::Location<'static>>>,
    pub bootstrap_progress: Mutex<BootstrapProgress>,
    /// Cause class and technical detail of the most recent bootstrap failure,
    /// captured at the failure site where pip's stderr tail is still in hand.
    /// The install screen has no other route to those -- it renders only the
    /// friendly message -- so a user report would otherwise repeat back copy
    /// we wrote and name nothing actionable. `None` until a bootstrap fails.
    pub bootstrap_failure_report: Mutex<Option<BootstrapFailureReport>>,
    pub headroom_learn_state: Mutex<HeadroomLearnRuntimeState>,
    /// Last Claude AI OAuth bearer token seen passing through the proxy intercept.
    /// Only populated when the user runs Claude Code authenticated via Claude AI (not API key).
    /// Wrapped in Arc so the proxy_intercept task can share it without going through AppState.
    pub claude_bearer_token: Arc<Mutex<Option<BearerToken>>>,
    /// Latest Codex (OpenAI) rate-limit snapshot captured by the proxy intercept
    /// from `x-codex-*` response headers. Wrapped in Arc so the proxy_intercept
    /// task can update it without going through AppState; read by
    /// `pricing::fetch_codex_usage` to drive the Codex usage gauge.
    pub codex_rate_limits: Arc<Mutex<Option<CodexRateLimitSnapshot>>>,
    /// Latest Claude usage windows in the identity-touch wire shape
    /// ("five_hour=NN@300;seven_day=NN@10080"), set by the pricing refresh.
    pub claude_usage_windows: Arc<Mutex<Option<String>>>,
    /// OpenAI/ChatGPT plan decoded from the latest Codex OAuth bearer JWT seen by
    /// the proxy intercept (`proxy_intercept::decode_codex_plan_tier`). Read by
    /// `pricing::fetch_codex_usage` to pick the recommended upgrade tier.
    pub codex_plan_tier: Arc<Mutex<Option<crate::models::CodexPlanTier>>>,
    /// Why the always-on intercept is not listening on 6767, written by
    /// `proxy_intercept::spawn`. Separate from `last_startup_error` (which the
    /// Python runtime's start path clears) because the two fail independently.
    pub intercept_bind_error: crate::proxy_intercept::BindErrorSlot,
    /// When true, the Rust intercept on :6767 forwards traffic directly to
    /// api.anthropic.com instead of the Python proxy on :6768. Flipped on by
    /// `enforce_pricing_gate` once a Pro/Max user crosses the disable threshold
    /// without a Headroom subscription, so existing CC sessions stay alive
    /// while optimization is genuinely off.
    pub proxy_bypass: Arc<AtomicBool>,
    /// Codex-only parallel to `proxy_bypass`: when true, the intercept forwards
    /// OpenAI-path (Codex) traffic directly to api.openai.com while leaving the
    /// Python proxy up for Claude. Flipped by `apply_codex_pricing_gate_status`
    /// once a free user crosses the weekly Codex disable threshold, so Codex
    /// gating never pauses Claude optimization for mixed users.
    pub codex_bypass: Arc<AtomicBool>,
    /// Set when the Claude pricing gate trips but Codex is still enabled, so the
    /// Python backend is kept alive for Codex. The intercept forwards only
    /// non-Codex (Claude) traffic direct in this mode; Codex keeps routing
    /// through the backend. Mutually exclusive with `proxy_bypass` (which tears
    /// the backend down and forwards everything direct). This keeps a Claude
    /// overage from pausing Codex optimization for mixed users, the symmetric
    /// counterpart to `codex_bypass`.
    pub claude_only_bypass: Arc<AtomicBool>,
    /// Debounce window for `codex_bypass`, mirroring `pricing_gate_first_gated_at`.
    codex_gate_first_gated_at: Arc<Mutex<Option<Instant>>>,
    /// When the current run of gated `apply_pricing_gate_status` readings
    /// began while bypass was off. The ungated->gated flip only fires once a
    /// gated reading lands `PRICING_GATE_DEBOUNCE_MIN_SPAN` after it (see
    /// `gated_reading_confirms`); any ungated reading clears it. Prevents a
    /// single bad pricing read (network blip, brief utilization spike) from
    /// flipping the gate off and back on within minutes.
    pricing_gate_first_gated_at: Arc<Mutex<Option<Instant>>>,
    /// Per-session rising-edge latches so the weekly-limit nudge is reported to
    /// the server at most once per condition while it holds, instead of on every
    /// 60s pricing poll. They reset to `false` on any non-gated poll and on app
    /// restart; the server throttles to ~one email per weekly window, so a
    /// re-report after restart is harmless.
    weekly_limit_reached_reported: Arc<AtomicBool>,
    weekly_limit_approaching_reported: Arc<AtomicBool>,
    launch_profile: Mutex<LaunchProfile>,
    launch_profile_path: Option<std::path::PathBuf>,
    last_known_good_plan: Mutex<Option<LastKnownGoodPlan>>,
    last_known_good_plan_path: std::path::PathBuf,
    savings_tracker: Mutex<SavingsTracker>,
    pub(crate) savings_reporter: Mutex<pricing::SavingsReporter>,
    activity_facts: Mutex<ActivityFacts>,
    cached_clients: Mutex<Option<(Vec<ClientStatus>, Instant)>>,
    /// `(stats, fetched_at, hold)`: `hold` is how long this poll's outcome
    /// stands, which depends on how it failed; see `polled_headroom_stats`.
    cached_headroom_stats: Mutex<Option<(Option<HeadroomDashboardStats>, Instant, Duration)>>,
    /// Last `/stats` payload that actually arrived, with the time it did.
    /// Kept apart from `cached_headroom_stats` so the miss backoff and the
    /// retention window measure different things: that cache stamps the last
    /// FETCH (and must expire fast on success, slowly on failure), this one
    /// stamps the last real ANSWER.
    last_good_headroom_stats: Mutex<Option<(HeadroomDashboardStats, Instant)>>,
    /// Fetch time of the newest `/stats` payload the savings tracker has
    /// observed; see `record_savings_snapshot`.
    last_recorded_stats_at: Mutex<Option<Instant>>,
    /// Set while a `/stats` fetch is in flight; see `polled_headroom_stats`.
    headroom_stats_fetch_in_flight: AtomicBool,
    /// `(history, fetched_at, hold)`. After a failed fetch `history` is the
    /// retained last-good value and `hold` says when to re-probe; see
    /// `cached_headroom_history`.
    cached_headroom_history:
        Mutex<Option<(Option<HeadroomSavingsHistoryResponse>, Instant, Duration)>>,
    /// Set while a `/stats-history` fetch is in flight; see `cached_headroom_history`.
    headroom_history_fetch_in_flight: AtomicBool,
    cached_rtk_gain_summary: Mutex<Option<(Option<RtkGainSummary>, Instant)>>,
    cached_rtk_today_stats: Mutex<Option<(Option<crate::models::RtkTodayStats>, Instant)>>,
    cached_claude_profile: Mutex<Option<(Option<String>, ClaudeAccountProfile, Instant)>>,
    /// TTL-cached Codex identity profile, the Codex analog of
    /// `cached_claude_profile`. Built by `pricing::detect_codex_profile` from
    /// `~/.codex/auth.json` + the live `codex_plan_tier` slot; no network fetch,
    /// so the cache is a plain value + timestamp.
    cached_codex_profile: Mutex<Option<(Option<CodexAccountProfile>, Instant)>>,
    /// The current run of transient profile-fetch failures, as (start, last
    /// failure) on the wall clock (`pricing::extend_failure_run`). Set the
    /// first time we suppress a transient error (and serve the last good
    /// profile), cleared on the next successful fetch. Once the run exceeds
    /// `STALE_PROFILE_ESCALATE_AFTER` we stop suppressing and surface the
    /// banner — the token-rotation gap has lasted long enough to be real.
    stale_profile_since: Mutex<Option<(DateTime<Utc>, DateTime<Utc>)>>,
    /// Last `IdentityFingerprint` we successfully posted to
    /// `desktop/grace/start`. Used by the bearer-triggered identity-pusher
    /// worker to skip redundant posts when the same Claude account/plan is
    /// already on file with headroom-web.
    last_pushed_identity_fingerprint: Mutex<Option<crate::pricing::IdentityFingerprint>>,
    /// When we most recently completed a fresh OAuth profile fetch that
    /// returned a *complete* identity (UUID + email + non-Unknown plan
    /// tier). The identity-pusher worker uses this to throttle further
    /// `/api/oauth/profile` calls to ~once per 24 h once we already know
    /// who the user is. `Instant`, so it resets on app restart — first
    /// post-restart bearer always triggers a fresh fetch.
    last_complete_identity_fetch_at: Mutex<Option<Instant>>,
    /// Cached stdout of `headroom memory export`. Shared by every OptimizePanel
    /// that mounts at once — without it, N panels = N Python cold-starts.
    cached_memory_export: Mutex<Option<(String, Instant)>>,
    /// Cached result of `list_claude_code_projects`. Scanning the projects dir,
    /// reading session files, and computing per-project learn metadata is the
    /// main cost of opening the Optimize tab. TTL is short enough that
    /// just-finished learn runs appear promptly once their explicit
    /// invalidation fires.
    cached_claude_code_projects: Mutex<Option<(Vec<ClaudeCodeProject>, Instant)>>,
    /// Bumped by `invalidate_claude_code_projects_cache`. A scan that started
    /// before an invalidation may hold a project's pre-learn state, so it only
    /// caches its result when the generation is unchanged.
    claude_projects_cache_gen: std::sync::atomic::AtomicU64,
    /// Cached `detect_headroom_learn_prereq_status`. The Claude CLI location
    /// can't change without explicit user action during a session, and the
    /// fallback shell probe can take up to 2s, so we keep this sticky and
    /// expose an invalidator for the user's "Re-check" button.
    cached_headroom_learn_prereq: Mutex<Option<HeadroomLearnPrereqStatus>>,
    /// Cached `claude_cli_available`, cleared with the prereq cache.
    cached_claude_cli_available: Mutex<Option<bool>>,
    /// Cached `runtime_status()` output. The tray-icon updater, proxy
    /// watchdog, and frontend pollers all ask for runtime status on tight
    /// intervals; each uncached call hits `is_headroom_proxy_reachable`
    /// (blocking HTTP) plus a handful of file stats. A short TTL dedupes
    /// the work across all those callers without any visible lag.
    cached_runtime_status: Mutex<Option<(RuntimeStatus, Instant)>>,
    /// Held while `runtime_status()` refills the cache, so callers that miss
    /// together share one `/readyz` instead of each sending their own.
    runtime_status_refill: Mutex<()>,
    /// Set once we've kicked off (or skipped) the one-shot Kompress model
    /// prefetch for this app launch, so `maybe_prefetch_kompress` never fires
    /// the ~260MB download more than once per process.
    kompress_prefetch_attempted: AtomicBool,
    /// Latched true the first time native savings history loads this process.
    /// Drives the Home chart's startup loading state so the sparse tracker-only
    /// layer is never shown before the full history merges in.
    savings_history_loaded: AtomicBool,
}

#[derive(Debug, Clone)]
pub struct HeadroomLearnRuntimeState {
    running: bool,
    project_path: Option<String>,
    started_at: Option<chrono::DateTime<Utc>>,
    finished_at: Option<chrono::DateTime<Utc>>,
    success: Option<bool>,
    summary: String,
    error: Option<String>,
    output_tail: Vec<String>,
    /// Live one-liner for the run in progress, from the CLI's own stage output.
    /// A scan spawns a headless agent session that fires the user's hooks, so a
    /// bare timer reads as a black box; this is what the row shows instead.
    current_step: Option<String>,
}

impl AppState {
    pub fn new() -> Result<Self> {
        Self::new_in(app_data_dir())
    }

    pub(crate) fn new_in(base_dir: PathBuf) -> Result<Self> {
        ensure_data_dirs(&base_dir)?;

        let runtime = ManagedRuntime::bootstrap_root(&base_dir);
        let tool_manager = ToolManager::new(runtime);
        let (launch_profile, launch_profile_path) = LaunchProfile::load_or_create(&base_dir)?;
        // The proxy spawn reads the override through the module-level cache
        // (no AppState in hand there, same as the backend port), so a launch
        // has to publish what it just loaded or the first spawn of the session
        // would boot at the default upstream. Not under test: the slot is
        // process-global, and dozens of parallel `new_in` calls would reset
        // it under the serial tests that route by it.
        #[cfg(not(test))]
        crate::upstream_override::publish(launch_profile.upstream_override.clone());
        let (last_known_good_plan, last_known_good_plan_path) = LastKnownGoodPlan::load(&base_dir);
        let savings_tracker = SavingsTracker::load_or_create(&base_dir)?;
        let activity_facts = ActivityFacts::load_or_create(&base_dir)?;

        let state = Self {
            tool_manager,
            recent_usage: Mutex::new(Vec::new()),
            headroom_process: Mutex::new(None),
            lifecycle_lock: Mutex::new(()),
            upgrade_lock: Mutex::new(()),
            runtime_paused: Mutex::new(false),
            runtime_auto_paused: AtomicBool::new(false),
            runtime_starting: Mutex::new(false),
            runtime_upgrade_in_progress: Mutex::new(false),
            runtime_upgrade_installing: std::sync::atomic::AtomicUsize::new(0),
            runtime_upgrade_progress: Mutex::new(RuntimeUpgradeProgress {
                running: false,
                complete: false,
                failed: false,
                current_step: "Idle".into(),
                message: String::new(),
                overall_percent: 0,
                from_version: None,
                to_version: None,
            }),
            last_startup_error: Mutex::new(None),
            last_child_natural_exit: Mutex::new(None),
            stop_during_validation: Mutex::new(None),
            bootstrap_progress: Mutex::new(BootstrapProgress {
                running: false,
                complete: false,
                failed: false,
                current_step: "Idle".into(),
                message: "Installer has not started.".into(),
                current_step_eta_seconds: 0,
                overall_percent: 0,
            }),
            bootstrap_failure_report: Mutex::new(None),
            claude_bearer_token: Arc::new(Mutex::new(None)),
            codex_rate_limits: Arc::new(Mutex::new(None)),
            claude_usage_windows: Arc::new(Mutex::new(None)),
            codex_plan_tier: Arc::new(Mutex::new(None)),
            intercept_bind_error: Arc::new(Mutex::new(None)),
            proxy_bypass: Arc::new(AtomicBool::new(false)),
            claude_only_bypass: Arc::new(AtomicBool::new(false)),
            codex_bypass: Arc::new(AtomicBool::new(false)),
            codex_gate_first_gated_at: Arc::new(Mutex::new(None)),
            pricing_gate_first_gated_at: Arc::new(Mutex::new(None)),
            weekly_limit_reached_reported: Arc::new(AtomicBool::new(false)),
            weekly_limit_approaching_reported: Arc::new(AtomicBool::new(false)),
            headroom_learn_state: Mutex::new(HeadroomLearnRuntimeState {
                running: false,
                project_path: None,
                started_at: None,
                finished_at: None,
                success: None,
                summary: "Select a project to run headroom learn.".into(),
                error: None,
                output_tail: Vec::new(),
                current_step: None,
            }),
            launch_profile: Mutex::new(launch_profile),
            launch_profile_path,
            last_known_good_plan: Mutex::new(last_known_good_plan),
            last_known_good_plan_path,
            savings_tracker: Mutex::new(savings_tracker),
            savings_reporter: Mutex::default(),
            activity_facts: Mutex::new(activity_facts),
            cached_clients: Mutex::new(None),
            cached_headroom_stats: Mutex::new(None),
            last_good_headroom_stats: Mutex::new(None),
            last_recorded_stats_at: Mutex::new(None),
            headroom_stats_fetch_in_flight: AtomicBool::new(false),
            cached_headroom_history: Mutex::new(None),
            headroom_history_fetch_in_flight: AtomicBool::new(false),
            cached_rtk_gain_summary: Mutex::new(None),
            cached_rtk_today_stats: Mutex::new(None),
            cached_claude_profile: Mutex::new(None),
            cached_codex_profile: Mutex::new(None),
            stale_profile_since: Mutex::new(None),
            last_pushed_identity_fingerprint: Mutex::new(None),
            last_complete_identity_fetch_at: Mutex::new(None),
            cached_memory_export: Mutex::new(None),
            cached_claude_code_projects: Mutex::new(None),
            claude_projects_cache_gen: std::sync::atomic::AtomicU64::new(0),
            cached_headroom_learn_prereq: Mutex::new(None),
            cached_claude_cli_available: Mutex::new(None),
            cached_runtime_status: Mutex::new(None),
            runtime_status_refill: Mutex::new(()),
            kompress_prefetch_attempted: AtomicBool::new(false),
            savings_history_loaded: AtomicBool::new(false),
        };

        Ok(state)
    }

    pub fn warm_runtime_on_launch(&self, app: &tauri::AppHandle) {
        // Always check for a mid-upgrade interrupt first. If the last app
        // run was killed between move-aside and commit, the venv.backup/
        // dir holds the real working environment and the live venv is a
        // partial install. Restore before doing anything else.
        self.recover_interrupted_upgrade();

        if !self.tool_manager.python_runtime_installed() {
            // First run waits for the wizard's start_bootstrap; a lost base
            // (discarded by an earlier session's restart) does not.
            self.redownload_lost_base_interpreter(app);
            return;
        }

        self.set_runtime_starting(true);
        self.enforce_pricing_gate();
        self.stop_python_if_gated();

        // App-version-triggered atomic runtime upgrade. Runs here — right after
        // the (local, cached) pricing gate and BEFORE the rtk GitHub refresh
        // below — because this is the work the user clicked "Restart now" for,
        // and the decision is a local receipt-vs-pin comparison with no network.
        // ensure_rtk_current() hits GitHub Releases and can stall for seconds on
        // a slow link; keeping the upgrade ahead of it means the "Preparing
        // update" progress UI appears within milliseconds of launch instead of
        // after that network round-trip, so the app no longer looks dead while a
        // slow connection resolves rtk. The pricing gate stays ahead of the
        // upgrade on purpose: run_upgrade_with_ui reads the gate flags at the end
        // of boot validation to decide whether to stop the validation Python.
        // Replaces the old receipt-vs-pinned drift path.
        if self.should_run_runtime_upgrade(app) {
            // Auto-trigger never forces rebuild — that's reserved for the
            // user-facing "Retry with full rebuild" recovery flow.
            self.run_upgrade_with_ui(app, false);
        } else {
            // No Python maintenance needed, but the desktop app version may
            // still have moved (cosmetic-only release on the same headroom-ai
            // pin). Without this stamp the launch profile drifts: every
            // version in the chain that ships the same headroom-ai never
            // gets recorded, and `previous_app_version` reads back as
            // whatever desktop version most recently changed the Python pin
            // — which can be many releases stale.
            let current_app_version = app.package_info().version.to_string();
            if self.can_stamp_no_maintenance(&current_app_version) {
                self.stamp_app_version(&current_app_version);
            }
        }

        // rtk is pinned to a specific version in source. On an app upgrade the
        // bundled binary on disk can be stale because bootstrap only runs on
        // first-run. Reinstall if the receipt's version doesn't match the
        // pinned version. install_rtk hits GitHub Releases, so this needs
        // network — failure here is logged and we move on. Ordered AFTER the
        // runtime upgrade so a slow GitHub round-trip can't delay the upgrade UI.
        match self.tool_manager.ensure_rtk_current() {
            Ok(true) => log::info!("rtk refreshed to pinned version on launch"),
            Ok(false) => {}
            Err(err) => log::warn!("rtk version check on launch failed: {err}"),
        }

        if let Err(err) = ensure_rtk_integrations(
            &self.tool_manager.rtk_entrypoint(),
            &self.tool_manager.managed_python(),
        ) {
            // RUST-ZN: Windows denied replacing the hook script; the old one stays.
            log::log!(
                crate::client_adapters::user_file_failure_level(&err),
                "RTK integrations failed during warm_runtime_on_launch: {err:#}"
            );
        }

        // Before the proxy starts: venvs that got markitdown[all] before
        // 0.9.49 (or kept olefile after uninstalling it) still hold olefile.
        self.tool_manager.remove_olefile();
        self.tool_manager.restore_missing_lock_pins();

        // Pre-wrapper installs still have a bare symlink shim; refresh it so
        // the conversion counter starts recording without a reinstall.
        if self.tool_manager.markitdown_installed() {
            if let Err(err) = self.tool_manager.ensure_markitdown_shim() {
                log::warn!("markitdown shim refresh failed during warm_runtime_on_launch: {err:#}");
            }
            if let Err(err) = crate::client_adapters::refresh_markitdown_integration(
                &self.tool_manager.markitdown_entrypoint(),
                &self.tool_manager.markitdown_shim_path(),
                &self.tool_manager.legacy_markitdown_shim_paths(),
                &self.tool_manager.managed_python(),
            ) {
                // This refresh also reads Codex's AGENTS.md and Claude's hooks.
                log::log!(
                    crate::client_adapters::user_file_failure_level(&err),
                    "markitdown hook refresh failed during warm_runtime_on_launch: {err:#}"
                );
            }
        }
        self.tool_manager.ensure_codex_skill_nudges();
        self.tool_manager.hide_ponytail_band_once();

        // Heals installs already in the field: older installs and pre-fix venv
        // swaps never vendored the MSVC runtime DLLs, so on a redist-less
        // Windows box torch/onnxruntime cannot load (RUST-7W/8V/8W). Runs
        // before the proxy starts; a stat-only no-op everywhere else.
        if let Err(err) = self.tool_manager.ensure_msvc_runtime_dlls() {
            log::warn!("MSVC runtime DLL vendoring failed during warm_runtime_on_launch: {err:#}");
        }

        // Independent of the upgrade: if MCP is not configured (e.g. it failed
        // during a prior install), retry it now.
        // Under the install guard: when the MCP install hits a corrupt venv it
        // self-heals with a requirements repair (pip into the live venv), and
        // a tray open racing that must not start a proxy off it.
        let mcp_result = {
            let _mcp_guard = UpgradeInstallGuard::engage(self);
            self.tool_manager.ensure_mcp_configured()
        };
        if let Err(err) = mcp_result {
            // install_headroom_mcp captures rich structured data to Sentry
            // at the failure site; log to file only to avoid a duplicate
            // (and stripped) Sentry event from the FileLogger forwarder.
            log::info!("headroom MCP configuration failed: {err:#}");
        }

        // These helpers and the MCP refresh above rewrite the same agent
        // configs. Start them in sequence, off-thread since npm can take a minute.
        let tools = self.tool_manager.clone();
        std::thread::spawn(move || {
            tools.ensure_context7_registration();
            tools.ensure_serena_registration();
        });

        // Seed the output-shaper savings baseline BEFORE starting the proxy.
        // This is the launch path for already-installed users (start_bootstrap
        // only runs the first-install wizard), so without it the seeding never
        // runs after an app update. It must precede proxy start: the recorder
        // loads the baseline once at boot and clobbers a later-written one on
        // flush, so seeding first is what lets the number appear without an app
        // relaunch. Idempotent and bounded; we are already on a background
        // thread, so the one-time scan does not block the UI.
        self.tool_manager.seed_verbosity_baseline_if_needed();

        // Which wheel this host actually runs. Every sitecustomize vendor is
        // exact-pin gated, so a runtime that missed its upgrade is silently
        // unvendored; this tag is what tells that host from one where the
        // vendor bound and the fault lies elsewhere (RUST-86 on 0.9.16).
        let wheel = self
            .tool_manager
            .installed_headroom_version()
            .unwrap_or_else(|| "unknown".into());
        sentry::configure_scope(|scope| scope.set_tag("headroom.wheel", wheel));

        match self.ensure_headroom_running() {
            Ok(()) => {
                crate::port_conflict::note_proxy_started();
            }
            Err(err) => {
                log::debug!("failed to auto-start headroom during app launch: {err}");
                let handled = crate::port_conflict::note_proxy_failed(&err, true);
                if !handled {
                    crate::capture_headroom_start_failure(
                        "headroom auto-start failed during launch",
                        &err,
                    );
                }
                // The start path discards a base that lost a stdlib file.
                self.redownload_lost_base_interpreter(app);
            }
        }

        // Hold `starting` until the probe `runtime_status()` uses
        // (`is_headroom_proxy_reachable` → 6767/readyz) actually returns true.
        // `wait_for_boot_validation` accepts /livez, which can flip green
        // before /readyz does; clearing `starting` on livez alone opens a
        // window where the UI poller sees !running && !starting and fires
        // the "Headroom isn't running" notification while readiness is still
        // loading.
        //
        // 5-minute ceiling: cold-boot in the Python proxy synchronously warms
        // an ONNX embedder (hf_hub_download of all-MiniLM-L6-v2), which on
        // first launch or with a slow network can hold /readyz at 503 for
        // 30s+. The old 60s deadline cleared `starting` before /readyz came
        // up, letting the watchdog auto-pause a process that was about to
        // recover — see Sentry `proxy_unreachable_post_boot`. The loop breaks
        // immediately on reachability, so a longer ceiling has no cost in the
        // happy path; this only changes behavior for genuinely slow boots.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while std::time::Instant::now() < deadline {
            if is_headroom_proxy_reachable() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }

        self.set_runtime_starting(false);
    }

    /// A finished install that lost only its base interpreter (the start path
    /// discards one missing a stdlib file, RUST-SM; disk cleanup, RUST-8E):
    /// re-download it now. A login launch has no window, so waiting for an
    /// Install click left the machine unoptimized until the user noticed.
    /// info!, not warn!: the log bridge files every warn! in Sentry.
    pub(crate) fn redownload_lost_base_interpreter(&self, app: &tauri::AppHandle) {
        if !self.tool_manager.base_interpreter_lost() {
            return;
        }
        log::info!("base interpreter missing on an installed runtime; re-downloading it");
        if let Err(err) = crate::start_bootstrap(app.clone()) {
            log::info!("re-downloading the base interpreter did not start: {err}");
        }
    }

    fn runtime_maintenance_plan_for_app_version(
        &self,
        current_app_version: &str,
    ) -> Option<RuntimeMaintenancePlan> {
        if runtime_upgrade_disabled_by_env() {
            log::debug!("HEADROOM_SKIP_RUNTIME_UPGRADE is set — skipping runtime upgrade check.");
            return None;
        }
        let profile = self.launch_profile.lock();
        let version_matches = profile
            .last_launched_app_version
            .as_deref()
            .map(|v| v == current_app_version)
            .unwrap_or(false);
        if version_matches {
            return None;
        }
        if let Some(failure) = profile.last_runtime_upgrade_failure.as_ref() {
            if failure.app_version == current_app_version
                && failure.attempts >= MAX_UPGRADE_AUTO_RETRIES
            {
                return None;
            }
        }
        drop(profile);
        if let Some(release) = self.tool_manager.check_headroom_upgrade() {
            return Some(RuntimeMaintenancePlan::Upgrade(release));
        }
        if self.tool_manager.requirements_are_stale() {
            return Some(RuntimeMaintenancePlan::RequirementsRepair);
        }
        None
    }

    /// Returns true if the app version changed since the last successful
    /// launch AND an actual upgrade is needed (either headroom-ai version
    /// mismatch or requirements lock drift). Also gates on the retry budget
    /// from any prior upgrade failure, and on `HEADROOM_SKIP_RUNTIME_UPGRADE`.
    pub fn should_run_runtime_upgrade(&self, app: &tauri::AppHandle) -> bool {
        self.runtime_maintenance_plan_for_app_version(&app.package_info().version.to_string())
            .is_some()
    }

    /// Run a full atomic runtime upgrade with UI progress + boot validation.
    ///
    /// Acquires `upgrade_lock` to guard against concurrent launches. Stops
    /// the proxy, runs `atomic_upgrade_headroom`, then validates the new
    /// runtime by waiting for proxy reachability. On boot-validation failure,
    /// rolls back to the previous venv and records a failure so the UI can
    /// render a retry banner.
    ///
    /// `force_rebuild` skips the in-place upgrade attempt and goes straight
    /// to atomic rebuild. Set by the user-facing "Retry with full rebuild"
    /// flow when an in-place upgrade installed cleanly but the proxy
    /// failed to boot — typically an ABI mismatch in native deps that pip
    /// can't detect.
    pub fn run_upgrade_with_ui(&self, app: &tauri::AppHandle, force_rebuild: bool) {
        let _guard = match self.upgrade_lock.try_lock() {
            Some(g) => g,
            None => {
                log::debug!("run_upgrade_with_ui: upgrade already running; skipping");
                return;
            }
        };

        let current_app_version = app.package_info().version.to_string();
        let maintenance_plan =
            match self.runtime_maintenance_plan_for_app_version(&current_app_version) {
                Some(plan) => plan,
                // A rebuild of a runtime with no maintenance due: the watchdog's
                // last resort for one that keeps dying at startup, which no
                // plan ever sees (the lock sha and the wheel both still match).
                // Without this, force_rebuild did nothing here at all.
                None if force_rebuild && !runtime_upgrade_disabled_by_env() => {
                    match crate::tool_manager::pinned_headroom_release() {
                        Ok(release) => RuntimeMaintenancePlan::Upgrade(release),
                        Err(err) => {
                            log::warn!("run_upgrade_with_ui: no release to rebuild from: {err:#}");
                            return;
                        }
                    }
                }
                None => {
                    // App version changed but no runtime maintenance is actually
                    // needed: stamp the version, under the launch path's guard
                    // (a Retry after a failed rollback lands here too).
                    if self.can_stamp_no_maintenance(&current_app_version) {
                        self.stamp_app_version(&current_app_version);
                    }
                    return;
                }
            };
        let maintenance_kind = match &maintenance_plan {
            RuntimeMaintenancePlan::Upgrade(_) => RuntimeMaintenanceKind::Upgrade,
            RuntimeMaintenancePlan::RequirementsRepair => {
                RuntimeMaintenanceKind::RequirementsRepair
            }
        };
        let target_version = match &maintenance_plan {
            RuntimeMaintenancePlan::Upgrade(release) => release.version().to_string(),
            RuntimeMaintenancePlan::RequirementsRepair => self
                .tool_manager
                .installed_headroom_version()
                .unwrap_or_else(|| "unknown".into()),
        };
        let installed_version = self.tool_manager.installed_headroom_version();

        // User-facing from/to are the app versions — headroom-ai versions are
        // an implementation detail tracked in the failure record only.
        let previous_app_version = self.launch_profile.lock().last_launched_app_version.clone();

        // Snapshot the newest proxy log mtime BEFORE we stop the old proxy and
        // install the new one. At failure time we compare against this to tell
        // "the new proxy wrote some logs (so it at least started python)" from
        // "the new proxy never produced any log activity (likely failed to
        // spawn or crashed pre-import)".
        let pre_upgrade_log_mtime = newest_proxy_log_mtime(&self.tool_manager.logs_dir());

        *self.runtime_upgrade_in_progress.lock() = true;
        self.invalidate_runtime_status_cache();

        // Clear the flag on EVERY exit, including a panic anywhere in the
        // ~500-line body below. This runs on a bare spawned thread with no
        // catch_unwind and parking_lot mutexes don't poison, so without this
        // guard a panic would leave the flag stuck true for the process
        // lifetime — which disables the watchdog auto-pause and suppresses
        // the pricing gate (see ensure_headroom_running) until app restart.
        struct UpgradeFlagGuard<'a>(&'a AppState);
        impl Drop for UpgradeFlagGuard<'_> {
            fn drop(&mut self) {
                *self.0.runtime_upgrade_in_progress.lock() = false;
                self.0.invalidate_runtime_status_cache();
            }
        }
        let _upgrade_flag_guard = UpgradeFlagGuard(self);

        // Set up progress state + emit initial event.
        self.set_upgrade_progress(|p| {
            p.running = true;
            p.complete = false;
            p.failed = false;
            p.current_step = "Preparing update".into();
            p.message = "Wrapping up the Headroom update.".into();
            p.overall_percent = 0;
            p.from_version = previous_app_version.clone();
            p.to_version = Some(current_app_version.clone());
        });
        emit_runtime_upgrade_progress(app, self);

        // Before the stop, so a spawn already queued on the lifecycle lock
        // re-reads it after the stop and stands down.
        let install_guard = UpgradeInstallGuard::engage(self);
        // Barrier: wait out a start already inside ensure_headroom_running
        // (tray click, watchdog restart). stop_headroom gives up on the lock
        // after 2s and spares that start's child as a sibling's, and the
        // start's own repair branch then ran a second pip into this venv
        // beside ours. Every start after this sees the flag and stands down.
        drop(self.lifecycle_lock.lock());
        self.stop_headroom();

        let start = std::time::Instant::now();
        let app_for_progress = app.clone();
        // The callees only require FnMut (no 'static/Send), so capturing
        // &self directly is fine and keeps the borrow checker in play.
        let progress = move |step: BootstrapStepUpdate| {
            self.set_upgrade_progress(|p| {
                p.current_step = step.step.to_string();
                p.message = step.message.clone();
                p.overall_percent = step.percent;
            });
            emit_runtime_upgrade_progress(&app_for_progress, self);
        };

        use crate::tool_manager::UpgradeOutcome;
        let needs_commit_or_rollback = matches!(maintenance_kind, RuntimeMaintenanceKind::Upgrade);
        // Ok carries the pip-output tail captured during install — empty
        // string for RequirementsRepair (no pip ran in our wrapper) and for
        // any path that didn't request a capture. Held across the
        // install→boot-validation boundary so a later boot-validation
        // failure can attach it to the Sentry event.
        let install_result: Result<String, (bool, anyhow::Error)> = match maintenance_plan {
            RuntimeMaintenancePlan::Upgrade(release) => {
                match self
                    .tool_manager
                    .atomic_upgrade_headroom(&release, progress, force_rebuild)
                {
                    UpgradeOutcome::InstalledPendingValidation { pip_output_tail } => {
                        Ok(pip_output_tail)
                    }
                    UpgradeOutcome::InstallFailed { restored, error } => Err((restored, error)),
                }
            }
            RuntimeMaintenancePlan::RequirementsRepair => self
                .tool_manager
                .repair_stale_requirements_with_progress(progress)
                .map(|()| String::new())
                .map_err(|error| (false, error)),
        };
        // pip is done (and any install-phase rollback with it): from here the
        // upgrade itself restarts the proxy, on either branch below.
        drop(install_guard);
        let install_pip_output_tail: String = match install_result {
            Err((restored, error)) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                log::warn!(
                    "run_upgrade_with_ui: install failed after {duration_ms}ms (restored={restored}): {error:#}"
                );
                let restarted = self.restart_after_failed_maintenance();
                self.stop_python_if_any_gate();
                let hint = crate::classify_upgrade_error(&error);
                let fallback_hint = match maintenance_kind {
                    RuntimeMaintenanceKind::Upgrade if restored && restarted => {
                        Some("Restarted Headroom with the previous runtime.".into())
                    }
                    RuntimeMaintenanceKind::Upgrade if restored => {
                        Some("Restored the previous runtime, but Headroom still needs a manual restart.".into())
                    }
                    RuntimeMaintenanceKind::Upgrade => {
                        Some("Headroom update failed and the previous runtime could not be restored automatically.".into())
                    }
                    RuntimeMaintenanceKind::RequirementsRepair if restarted => {
                        Some("Restarted Headroom with the existing runtime.".into())
                    }
                    RuntimeMaintenanceKind::RequirementsRepair => {
                        Some("Dependency repair failed and Headroom could not be restarted automatically.".into())
                    }
                };
                self.record_upgrade_failure(RuntimeUpgradeFailure {
                    app_version: current_app_version.clone(),
                    target_headroom_version: target_version.clone(),
                    fallback_headroom_version: installed_version.clone(),
                    failure_phase: UpgradeFailurePhase::Install,
                    attempts: 0, // filled in by record_upgrade_failure
                    first_attempt_at: Utc::now(),
                    last_attempt_at: Utc::now(),
                    error_message: format!("{error:#}"),
                    error_hint: hint.or(fallback_hint),
                    rollback_restored: restored || restarted,
                });
                crate::capture_upgrade_failure(
                    &error,
                    restored,
                    "install",
                    None,
                    Some(duration_ms),
                    Some(target_version.as_str()),
                    installed_version.as_deref(),
                    None,
                    None,
                );
                self.set_upgrade_progress(|p| {
                    p.running = false;
                    p.complete = false;
                    p.failed = true;
                    p.current_step = "Install failed".into();
                    p.message = match maintenance_kind {
                        RuntimeMaintenanceKind::Upgrade if restored && restarted => {
                            "Headroom update couldn't install. The previous runtime was restored and restarted.".into()
                        }
                        RuntimeMaintenanceKind::Upgrade if restored => {
                            "Headroom update couldn't install. The previous runtime was restored, but it still needs a restart.".into()
                        }
                        RuntimeMaintenanceKind::Upgrade => {
                            "Headroom update couldn't install, and the previous runtime could not be restored automatically.".into()
                        }
                        RuntimeMaintenanceKind::RequirementsRepair if restarted => {
                            "Headroom dependency repair failed. Restarted Headroom with the existing runtime.".into()
                        }
                        RuntimeMaintenanceKind::RequirementsRepair => {
                            "Headroom dependency repair failed, and Headroom could not be restarted automatically.".into()
                        }
                    };
                    p.overall_percent = 100;
                });
                emit_runtime_upgrade_progress(app, self);
                return;
            }
            Ok(tail) => tail,
        };

        // Boot validation: start the proxy and wait for reachability.
        self.set_upgrade_progress(|p| {
            p.current_step = "Verifying update".into();
            p.message =
                "Launching the updated Headroom. This can take a minute if it needs to download new models.".into();
            p.overall_percent = 97;
        });
        emit_runtime_upgrade_progress(app, self);

        // The upgrade's own pre-install stop is not the one we are after.
        *self.stop_during_validation.lock() = None;
        let ensure_err = self
            .ensure_headroom_running()
            .err()
            .map(|err| format!("{err:#}"));
        if let Some(err) = ensure_err.as_deref() {
            crate::log_headroom_start_failure(
                "run_upgrade_with_ui: new proxy failed to spawn",
                err,
            );
        }
        // Snapshot the conditions that gate ensure_headroom_running so a
        // silent short-circuit ("we returned Ok(()) but never spawned") is
        // attributable in Sentry instead of surfacing as a blank "Stalled".
        let post_spawn = PostSpawnSnapshot {
            tracked_child: self.headroom_process.lock().is_some(),
            missing_runtime: self.tool_manager.missing_runtime_marker(),
            proxy_bypass: self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire),
            pricing_allows_optimization: self.pricing_allows_optimization(),
            runtime_paused: self.runtime_is_paused(),
            proxy_reachable: is_headroom_proxy_reachable(),
            ensure_error: ensure_err,
        };
        log::info!(
            "run_upgrade_with_ui: post-spawn tracked_child={} missing_runtime={:?} \
             proxy_bypass={} pricing_allows_optimization={} runtime_paused={} \
             proxy_reachable={} ensure_error={:?}",
            post_spawn.tracked_child,
            post_spawn.missing_runtime,
            post_spawn.proxy_bypass,
            post_spawn.pricing_allows_optimization,
            post_spawn.runtime_paused,
            post_spawn.proxy_reachable,
            post_spawn.ensure_error,
        );

        let outcome = if !post_spawn.tracked_child && !post_spawn.proxy_reachable {
            // No child to wait on AND nothing already listening on :6768.
            // wait_for_boot_validation would burn ~120s of grace+silence
            // here for nothing — bail with a distinct outcome so the
            // failure path knows it's a non-start, not a hang.
            log::warn!(
                "run_upgrade_with_ui: skipping boot validation: no tracked child and no reachable proxy"
            );
            BootValidationOutcome::NotStarted
        } else {
            let app_for_progress = app.clone();
            self.wait_for_boot_validation(move |elapsed, active| {
                let elapsed_secs = elapsed.as_secs();
                let message = boot_validation_message(elapsed_secs, active);
                // Gently creep 97 → 99.5 over the max budget so the bar keeps
                // moving — the user sees *something* happen during long waits.
                let percent = 97
                    + ((elapsed_secs as u128 * 250 / RUNTIME_UPGRADE_BOOT_MAX_SECS as u128).min(250)
                        as u8)
                        / 100;
                self.set_upgrade_progress(|p| {
                    p.message = message;
                    p.overall_percent = percent.min(99);
                });
                emit_runtime_upgrade_progress(&app_for_progress, self);
            })
        };
        let boot_ok = outcome.is_ok();
        let outcome_label = outcome.label();
        let duration_ms = start.elapsed().as_millis() as u64;
        log::debug!(
            "run_upgrade_with_ui: boot validation {outcome_label} after {}s",
            duration_ms / 1000
        );

        if boot_ok {
            if needs_commit_or_rollback {
                if let Err(err) = self.tool_manager.commit_headroom_upgrade() {
                    log::warn!("commit_headroom_upgrade: non-fatal: {err:#}");
                }
            }
            self.stamp_app_version(&current_app_version);
            self.clear_upgrade_failure();
            self.set_upgrade_progress(|p| {
                p.running = false;
                p.complete = true;
                p.failed = false;
                p.current_step = "Done".into();
                p.message = match maintenance_kind {
                    RuntimeMaintenanceKind::Upgrade => {
                        format!("Headroom updated to {}.", current_app_version)
                    }
                    RuntimeMaintenanceKind::RequirementsRepair => {
                        "Headroom runtime repair completed.".into()
                    }
                };
                p.overall_percent = 100;
            });
            emit_runtime_upgrade_progress(app, self);
            crate::logging::set_sentry_headroom_ai_version(
                self.tool_manager.installed_headroom_version(),
            );
            self.stop_python_if_any_gate();
            return;
        }

        // Boot validation failed — roll back to the previous venv when we have
        // one, otherwise leave the repaired runtime in place and surface the
        // failure so the next launch can retry.
        log::warn!(
            "run_upgrade_with_ui: boot validation failed ({}); rolling back to {:?}",
            outcome_label,
            installed_version
        );
        // Diagnostics for Sentry — capture before stop_headroom() tears down
        // the tracked child and the proxy port. These three booleans
        // distinguish the failure modes that all surface as "Stalled":
        //   tracked_child=false → ensure_headroom_running silently no-op'd
        //   new_proxy_log_written=false → spawn happened but python never
        //                                 reached the logging setup
        //   proxy_port_bound=false → uvicorn never reached its bind() call
        let new_proxy_log_written = log_mtime_advanced(
            pre_upgrade_log_mtime,
            newest_proxy_log_mtime(&self.tool_manager.logs_dir()),
        );
        let boot_diagnostics = crate::UpgradeBootDiagnostics {
            tracked_child: self.headroom_process.lock().is_some(),
            spawned_child: post_spawn.tracked_child,
            stopped_by: self
                .stop_during_validation
                .lock()
                .map(|at| format!("{}:{}", at.file(), at.line())),
            new_proxy_log_written,
            proxy_port_bound: proxy_port_accepts_connection(),
            port_occupant: crate::tool_manager::describe_proxy_port_occupant(
                crate::backend_port::get(),
            ),
            python_installed: post_spawn.missing_runtime.is_none(),
            proxy_bypass: post_spawn.proxy_bypass,
            pricing_allows_optimization: post_spawn.pricing_allows_optimization,
            runtime_paused: post_spawn.runtime_paused,
            ensure_error: post_spawn.ensure_error.clone(),
            pip_output_tail: install_pip_output_tail.clone(),
        };

        // Capture the tail of the proxy log BEFORE stop_headroom runs — for
        // a process that crashed on its own, we want what was written right
        // before the exit. Skip when no fresh writes happened during this
        // validation window: the on-disk log is from a previous run and is
        // actively misleading (the May 2026 incident showed 30 lines from a
        // healthy proxy 16h before the failure).
        let log_tail = if new_proxy_log_written {
            crate::tool_manager::newest_proxy_log_path(&self.tool_manager.logs_dir())
                .map(|path| crate::tool_manager::tail_log_file(&path, 30))
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        let rollback_guard = UpgradeInstallGuard::engage(self);
        drop(self.lifecycle_lock.lock());
        self.stop_headroom();
        let rollback_result = if needs_commit_or_rollback {
            self.tool_manager.rollback_headroom_upgrade()
        } else {
            Ok(())
        };
        drop(rollback_guard);
        let rollback_restored = needs_commit_or_rollback && rollback_result.is_ok();
        if let Err(err) = rollback_result {
            log::error!("run_upgrade_with_ui: rollback failed: {err:#}");
        }
        crate::logging::set_sentry_headroom_ai_version(
            self.tool_manager.installed_headroom_version(),
        );
        let restarted = self.restart_after_failed_maintenance();
        self.stop_python_if_any_gate();

        let runtime_note = post_spawn
            .missing_runtime
            .map(|marker| format!("\n\n(managed runtime missing after maintenance: {marker})"))
            .unwrap_or_default();
        let err_msg = match log_tail.as_deref() {
            Some(tail) => format!(
                "Headroom maintenance for app {} failed boot validation ({}, ran {}ms; internal headroom-ai target: {}, fallback: {:?}).{runtime_note}\n\n--- last proxy log lines ---\n{}",
                current_app_version,
                outcome_label,
                duration_ms,
                target_version,
                installed_version,
                tail
            ),
            None => format!(
                "Headroom maintenance for app {} failed boot validation ({}, ran {}ms; internal headroom-ai target: {}, fallback: {:?}).{runtime_note}\n\n(no new proxy log lines written during validation window)",
                current_app_version,
                outcome_label,
                duration_ms,
                target_version,
                installed_version
            ),
        };
        // Info-level: capture_upgrade_failure below fires a fully-tagged
        // Level::Error Sentry event with target/fallback versions, log tail,
        // boot diagnostics, and pip output. A warn! here would just produce
        // a duplicate, less informative event.
        log::info!("run_upgrade_with_ui: {err_msg}");
        let err = anyhow::anyhow!("{}", err_msg);
        // The rollback restores the bundled headroom-ai Python package, not the
        // desktop app itself — so user-facing rollback strings reference the
        // Python target/fallback versions (e.g. 0.20.15 → 0.19.0) rather than
        // the desktop app version (which never reverts).
        let fallback_pkg_label = installed_version
            .clone()
            .unwrap_or_else(|| "the previous version".into());
        // When the fallback did not come back either, the new venv's spawn
        // error is the best explanation we have of why: a host that refuses
        // every runtime (RUST-2Z's regression was a WinError 10013 socket
        // verdict that failed 0.35.0 exactly as it failed 0.37.0) otherwise
        // reads "Reverted to headroom-ai 0.35.0." under a banner while
        // nothing is running.
        let startup_hint = if restarted {
            None
        } else if !self.tool_manager.python_runtime_installed() {
            Some(RUNTIME_MISSING_HINT.to_string())
        } else {
            post_spawn
                .ensure_error
                .as_deref()
                .and_then(classify_startup_error)
        };
        let error_hint = boot_validation_error_hint(
            maintenance_kind,
            rollback_restored,
            restarted,
            &fallback_pkg_label,
            startup_hint.as_deref(),
        );
        self.record_upgrade_failure(RuntimeUpgradeFailure {
            app_version: current_app_version.clone(),
            target_headroom_version: target_version.clone(),
            fallback_headroom_version: installed_version.clone(),
            failure_phase: if maintenance_kind == RuntimeMaintenanceKind::Upgrade {
                UpgradeFailurePhase::BootValidation
            } else {
                UpgradeFailurePhase::Install
            },
            attempts: 0,
            first_attempt_at: Utc::now(),
            last_attempt_at: Utc::now(),
            error_message: err_msg.clone(),
            error_hint,
            rollback_restored: rollback_restored || restarted,
        });
        crate::capture_upgrade_failure(
            &err,
            rollback_restored || restarted,
            if maintenance_kind == RuntimeMaintenanceKind::Upgrade {
                "boot_validation"
            } else {
                "requirements_repair_boot_validation"
            },
            Some(outcome_label),
            Some(duration_ms),
            Some(target_version.as_str()),
            installed_version.as_deref(),
            log_tail.as_deref(),
            Some(boot_diagnostics),
        );
        // Reuse the headroom-ai labels constructed above for the error_hint —
        // same rationale: rollback is about the Python package, not the app.
        let target_pkg_label = target_version.clone();
        self.set_upgrade_progress(|p| {
            p.running = false;
            p.complete = false;
            p.failed = true;
            p.current_step = "Update didn't start".into();
            p.message = match maintenance_kind {
                RuntimeMaintenanceKind::Upgrade if rollback_restored && restarted => {
                    format!(
                        "headroom-ai {} installed but didn't start. Reverted to headroom-ai {} and restarted it.",
                        target_pkg_label, fallback_pkg_label
                    )
                }
                RuntimeMaintenanceKind::Upgrade if rollback_restored => {
                    format!(
                        "headroom-ai {} installed but didn't start. Reverted to headroom-ai {}.",
                        target_pkg_label, fallback_pkg_label
                    )
                }
                RuntimeMaintenanceKind::Upgrade => format!(
                    "headroom-ai {} installed but didn't start, and rollback failed. Reinstall from the Dashboard.",
                    target_pkg_label
                ),
                RuntimeMaintenanceKind::RequirementsRepair if restarted => {
                    "Headroom runtime repair finished, but startup validation still failed after restart.".into()
                }
                RuntimeMaintenanceKind::RequirementsRepair => {
                    "Headroom runtime repair finished, but startup validation failed. Reinstall from the Dashboard.".into()
                }
            };
            p.overall_percent = 100;
        });
        emit_runtime_upgrade_progress(app, self);
    }

    /// User-initiated retry of a previously-failed runtime upgrade. Resets
    /// the attempts counter so `should_run_runtime_upgrade` lets it through,
    /// then invokes `run_upgrade_with_ui` directly.
    ///
    /// `force_rebuild` is the "Retry with full rebuild" path — skips the
    /// in-place attempt and runs atomic rebuild from scratch. Use when the
    /// previous attempt installed cleanly but the proxy never booted (the
    /// ABI-mismatch failure mode).
    pub fn retry_runtime_upgrade(&self, app: &tauri::AppHandle, force_rebuild: bool) {
        {
            let mut profile = self.launch_profile.lock();
            if let Some(failure) = profile.last_runtime_upgrade_failure.as_mut() {
                failure.attempts = 0;
            }
            persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
        }
        // A failed rollback leaves its marker and a receipt that already reads
        // the pin, so the plan finds no work and Retry did nothing. Recover as
        // launch does: the old receipt comes back and the upgrade replans.
        let recovery_stopped_python = self.recover_interrupted_upgrade();
        self.run_upgrade_with_ui(app, force_rebuild);
        if recovery_stopped_python {
            // run_upgrade_with_ui restarts Python only when it ran; a recovery
            // that failed again (still offline) left nothing to run. Gates apply.
            let _ = self.ensure_headroom_running();
        }
    }

    /// Restore the pre-upgrade runtime when an upgrade marker is on disk (an
    /// upgrade died mid-install, or its rollback failed). Returns true when a
    /// marker was found, which stopped Python, whether or not recovery worked.
    fn recover_interrupted_upgrade(&self) -> bool {
        // A running upgrade wrote the marker itself: never recover under it.
        let Some(_upgrade) = self.upgrade_lock.try_lock() else {
            return false;
        };
        if !self.tool_manager.upgrade_interrupted() {
            return false;
        }
        // Recovery pip-reinstalls or renames the live venv, so it gets the
        // upgrade's protection: no spawn may start mid-recovery, a start
        // already in flight is waited out, the proxy is stopped, and
        // kill_venv_lock_holders clears the rest: on Windows whatever runs
        // from the venv (the updater's orphan proxy, Claude Code's MCP
        // servers), on Unix only a previous instance's orphaned pip. Only
        // when a marker exists: the Windows sweep on every launch would kill
        // the user's MCP servers for nothing.
        let _recovery_guard = UpgradeInstallGuard::engage(self);
        drop(self.lifecycle_lock.lock());
        self.stop_headroom();
        kill_venv_lock_holders(&self.tool_manager.venv_dir());
        let _ = self.tool_manager.recover_from_interrupted_upgrade();
        true
    }

    pub fn runtime_upgrade_in_progress(&self) -> bool {
        *self.runtime_upgrade_in_progress.lock()
    }

    /// Returns true if the tracked Headroom process has DEFINITIVELY exited.
    ///
    /// Only reports exited on `Ok(Some(status))` — i.e., the OS told us the
    /// child reaped — or on a natural death recorded by an earlier reap
    /// (`last_child_natural_exit`; the runtime_status pollers race this call
    /// and clear the handle first). A bare `None` handle with no recorded
    /// death is NOT treated as exited, because `ensure_headroom_running`
    /// intentionally skips spawning when the intercept layer already reports
    /// the proxy reachable; in that case there's a live proxy we just don't
    /// own the Child handle for. `Err` (child was reaped by someone else) is
    /// also not treated as exited — the OS-level process may well still be
    /// serving traffic.
    pub(crate) fn headroom_process_exited(&self) -> Option<String> {
        let mut guard = self.headroom_process.lock();
        match guard.as_mut() {
            None => self.last_child_natural_exit.lock().clone(),
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => {
                    let status = format!("{status}");
                    *self.last_child_natural_exit.lock() = Some(status.clone());
                    Some(status)
                }
                Ok(None) => None,
                Err(err) => {
                    log::warn!(
                        "headroom_process_exited: try_wait returned Err (treating as still alive): {err}"
                    );
                    None
                }
            },
        }
    }

    /// True iff we own a tracked proxy child that has not yet exited.
    /// Distinguishes "alive (possibly still cold-booting)" from both
    /// "exited/crashed" and "no tracked child at all". `headroom_process_exited`
    /// collapses the latter two into `None`, but the watchdog needs to tell
    /// them apart: an unreachable backend whose tracked child is still alive is
    /// a download-in-progress worth waiting on, whereas a missing or exited
    /// child is a genuine failure to auto-pause immediately.
    pub(crate) fn tracked_child_alive(&self) -> bool {
        let mut guard = self.headroom_process.lock();
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Adaptive boot validation loop. Probes `/livez` on the backend port
    /// (default 6768; may be a fallback in 6769..=6790) until the proxy
    /// responds, the proxy process exits, the log goes silent past the
    /// stall threshold, or `RUNTIME_UPGRADE_BOOT_MAX_SECS` elapses. On each
    /// pass through the loop, emits a progress update via `on_progress`.
    ///
    /// "Activity" is the union of four signals: (1) a write to any
    /// ``headroom-proxy*.log`` file, (2) growth in the HuggingFace hub
    /// cache, (3) a successful TCP connect to the backend loopback port,
    /// and (4) advancement of the tracked child's accumulated CPU time.
    /// Any one resets the silence timer. The HF signal is what keeps
    /// slow-but-progressing first-run downloads from being killed —
    /// when transformers/huggingface_hub is silently pulling multi-GB
    /// model weights, the python process writes nothing to its log,
    /// but the cache directory grows monotonically. The TCP signal
    /// covers the case where the proxy is alive and bound but its
    /// asyncio event loop is held by an in-flight forwarded request
    /// (e.g. a `POST /v1/messages` retrying against a 429-ing
    /// upstream) — the kernel still completes ``accept()`` even when
    /// uvicorn isn't draining the socket, so a successful connect
    /// proves the python process is alive even though no HTTP
    /// endpoint answers. The CPU-time signal covers a fourth case
    /// that all three above miss: lifespan-phase work that's neither
    /// writing logs nor downloading models nor yet bound to the port,
    /// e.g. ONNX graph compilation or eager-loading already-cached
    /// models. As long as the python process is burning CPU, it's
    /// not deadlocked.
    pub(crate) fn wait_for_boot_validation<F>(&self, mut on_progress: F) -> BootValidationOutcome
    where
        F: FnMut(std::time::Duration, bool),
    {
        use std::time::{Duration, Instant};

        // 5s is generous: /livez is a cheap endpoint, but the proxy event
        // loop can be held by the GIL while the pipeline chews through a
        // large Claude request (tokenization, ONNX inference, etc). The
        // previous 1.5s timeout false-fired during those bursts.
        let client = match reqwest::blocking::Client::builder()
            .no_proxy()
            .tls_built_in_root_certs(false)
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(_) => return BootValidationOutcome::TimedOut,
        };

        let logs_dir = self.tool_manager.logs_dir();
        let hf_cache = hf_hub_cache_dir();
        // Cap the walk so a warm cache (post-install: ~3-5 GB across tens
        // of thousands of files) doesn't dominate the 500ms loop tick.
        // 50k entries is well above any healthy first-run install.
        const HF_CACHE_WALK_CAP: usize = 50_000;

        // Capture the tracked PID once at loop entry. If `headroom_process`
        // is None now (e.g. ensure_headroom_running short-circuited or the
        // spawn errored), it stays None for the duration — capturing once
        // avoids re-acquiring the lock every 500ms.
        let tracked_pid: Option<u32> = self.headroom_process.lock().as_ref().map(|c| c.id());

        let mut start = Instant::now();
        let mut last_tick = start;
        let mut last_log_activity = start;
        let mut last_seen_mtime = newest_proxy_log_mtime(&logs_dir);
        let mut last_hf_size = hf_cache
            .as_deref()
            .map(|p| total_dir_size_bytes(p, HF_CACHE_WALK_CAP));
        // Last time the HF cache actually grew — the download-in-progress
        // signal that lifts the soft timeout to the hard ceiling.
        let mut last_hf_growth_at: Option<Instant> = None;
        let mut last_cpu_secs: Option<u64> = tracked_pid.and_then(tracked_process_cpu_time_secs);
        let mut last_progress = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(Instant::now);

        let mut foreign_checked = false;
        let max = Duration::from_secs(RUNTIME_UPGRADE_BOOT_MAX_SECS);
        let hard_max = Duration::from_secs(RUNTIME_UPGRADE_BOOT_HARD_MAX_SECS);
        let grace = Duration::from_secs(RUNTIME_UPGRADE_STALL_GRACE_SECS);
        let silence = Duration::from_secs(RUNTIME_UPGRADE_STALL_SILENCE_SECS);
        let progress_interval = Duration::from_secs(2);

        loop {
            if probe_proxy_livez(&client) {
                return BootValidationOutcome::Reachable;
            }

            if let Some(exit_status) = self.headroom_process_exited() {
                log::warn!(
                    "wait_for_boot_validation: tracked proxy child exited with status {exit_status}"
                );
                return BootValidationOutcome::ProcessExited;
            }

            // Windows counts a sleep in `Instant`: without this the first tick
            // after wake read the sleep as silence and rolled back a good
            // upgrade. Checked after the probe so a sleep inside it counts.
            if let Some(gap) = crate::proc::suspend_gap(&mut last_tick) {
                start = crate::proc::past_suspend(start, gap);
                last_log_activity = crate::proc::past_suspend(last_log_activity, gap);
                last_hf_growth_at = last_hf_growth_at.map(|at| crate::proc::past_suspend(at, gap));
            }

            // A download is "active" if the HF cache grew within the silence
            // window. `last_hf_growth_at` reflects the previous tick's HF
            // observation (refreshed ~500ms below); the silence tolerance
            // absorbs that staleness.
            let download_active = last_hf_growth_at.is_some_and(|at| at.elapsed() < silence);
            let elapsed = start.elapsed();
            if boot_validation_timed_out(elapsed, max, hard_max, download_active) {
                return BootValidationOutcome::TimedOut;
            }

            // Refresh log activity observation.
            let current_mtime = newest_proxy_log_mtime(&logs_dir);
            if log_mtime_advanced(last_seen_mtime, current_mtime) {
                last_seen_mtime = current_mtime;
                last_log_activity = Instant::now();
            }

            // Refresh HF cache observation. Growth in this tree means the
            // proxy is downloading model weights — the most common
            // not-actually-stuck cause of log silence on first-run installs.
            if let Some(cache_path) = hf_cache.as_deref() {
                let current_size = total_dir_size_bytes(cache_path, HF_CACHE_WALK_CAP);
                if hf_cache_grew(last_hf_size, current_size) {
                    last_log_activity = Instant::now();
                    last_hf_growth_at = Some(Instant::now());
                }
                last_hf_size = Some(current_size);
            }

            // Refresh TCP-bound observation. If the kernel accepts a
            // connection on :6768, the python process is alive and
            // listening — even if the asyncio loop is currently held
            // by an in-flight forwarded request and no HTTP endpoint
            // answers. This is the load-bearing signal that keeps a
            // busy-but-alive proxy from being killed as "stalled".
            let port_bound = proxy_port_accepts_connection();
            if port_bound {
                last_log_activity = Instant::now();
            }

            // A bound port that never answers /livez may be a foreign
            // squatter whose accept() keeps the activity signal green for
            // the whole boot budget (RUST-4A: 625s against a port the child
            // could never bind). Identify the occupant once, after the grace
            // window; unknown/unowned shapes keep waiting, since that is the
            // updater-relaunch race the settle logic absorbs (RUST-7F).
            if port_bound && !foreign_checked && elapsed > grace {
                foreign_checked = true;
                if let Some(detail) = crate::tool_manager::proxy_port_held_by_named_foreign(
                    crate::backend_port::get(),
                ) {
                    log::warn!(
                        "wait_for_boot_validation: backend port held by foreign process ({detail}); failing fast"
                    );
                    return BootValidationOutcome::ForeignPortOccupant;
                }
            }

            // Refresh CPU-time observation. Catches lifespan-phase work
            // that's invisible to the three signals above — e.g. ONNX
            // graph compile or eager-loading pre-cached models, which
            // can sit silent for >90s while the python process is hot
            // on a CPU. Only fires for the tracked child; if we don't
            // own a Child handle (rare — ensure_headroom_running
            // short-circuited or errored), this signal is unavailable
            // and we lean on the other three.
            let mut cpu_advanced = false;
            if let Some(pid) = tracked_pid {
                let current_cpu_secs = tracked_process_cpu_time_secs(pid);
                if cpu_time_advanced(last_cpu_secs, current_cpu_secs) {
                    last_log_activity = Instant::now();
                    cpu_advanced = true;
                }
                last_cpu_secs = current_cpu_secs;
            }

            let activity_age = last_log_activity.elapsed();
            let has_recent_activity = activity_age < silence
                && (current_mtime.is_some()
                    || last_hf_size.unwrap_or(0) > 0
                    || port_bound
                    || cpu_advanced);

            // Past grace period and nothing has moved in either signal
            // for the silence window → treat as stalled.
            if boot_validation_stalled(elapsed, activity_age, grace, silence) {
                return BootValidationOutcome::Stalled;
            }

            if last_progress.elapsed() >= progress_interval {
                on_progress(elapsed, has_recent_activity);
                last_progress = Instant::now();
            }

            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn runtime_upgrade_progress(&self) -> RuntimeUpgradeProgress {
        self.runtime_upgrade_progress.lock().clone()
    }

    pub fn runtime_upgrade_failure(&self) -> Option<RuntimeUpgradeFailure> {
        self.launch_profile
            .lock()
            .last_runtime_upgrade_failure
            .clone()
    }

    fn set_upgrade_progress<F>(&self, mutate: F)
    where
        F: FnOnce(&mut RuntimeUpgradeProgress),
    {
        let mut p = self.runtime_upgrade_progress.lock();
        mutate(&mut p);
    }

    fn stamp_app_version(&self, version: &str) {
        let mut profile = self.launch_profile.lock();
        profile.last_launched_app_version = Some(version.to_string());
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
    }

    /// True when the launch-profile stamp can be safely advanced to
    /// `current_app_version` from `warm_runtime_on_launch` even though no
    /// runtime maintenance ran.
    ///
    /// Refuses to stamp when:
    /// - the stamp already matches (no work; avoids a redundant disk write), or
    /// - there's an unresolved upgrade failure for this exact app version
    ///   (stamping would mask the failure record the retry banner relies on), or
    /// - an upgrade marker is still on disk: the receipt may read the pin only
    ///   because rollback failed, and the next recovery restores the old one,
    ///   which a stamped version would then never upgrade again.
    fn can_stamp_no_maintenance(&self, current_app_version: &str) -> bool {
        if self.tool_manager.upgrade_interrupted() {
            return false;
        }
        let profile = self.launch_profile.lock();
        if profile.last_launched_app_version.as_deref() == Some(current_app_version) {
            return false;
        }
        if let Some(failure) = profile.last_runtime_upgrade_failure.as_ref() {
            if failure.app_version == current_app_version {
                return false;
            }
        }
        true
    }

    fn clear_upgrade_failure(&self) {
        let mut profile = self.launch_profile.lock();
        profile.last_runtime_upgrade_failure = None;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
    }

    /// A bootstrap that left the runtime current and serving (launch recovery after a
    /// failed signed-runtime repair, or Install) finished what the recorded
    /// failure set out to do. Without this, Home kept "Headroom update didn't
    /// finish" over a working runtime, undismissable since rollback_restored
    /// was false (win-mini, 0.9.63-rc.13). A runtime still due maintenance
    /// keeps the record and its retry budget.
    pub(crate) fn clear_upgrade_failure_after_bootstrap(&self, proxy_reachable: bool) {
        if proxy_reachable
            && self.runtime_upgrade_failure().is_some()
            && self.tool_manager.check_headroom_upgrade().is_none()
            && !self.tool_manager.requirements_are_stale()
        {
            log::info!("runtime is current and serving after bootstrap; clearing the recorded upgrade failure");
            self.clear_upgrade_failure();
            self.invalidate_runtime_status_cache();
        }
    }

    pub fn dismiss_upgrade_failure(&self) {
        self.clear_upgrade_failure();
        self.invalidate_runtime_status_cache();
    }

    fn record_upgrade_failure(&self, mut failure: RuntimeUpgradeFailure) {
        let mut profile = self.launch_profile.lock();
        let attempts = match profile.last_runtime_upgrade_failure.as_ref() {
            Some(prev) if prev.app_version == failure.app_version => {
                prev.attempts.saturating_add(1)
            }
            _ => 1,
        };
        failure.attempts = attempts;
        if let Some(prev) = profile.last_runtime_upgrade_failure.as_ref() {
            if prev.app_version == failure.app_version {
                failure.first_attempt_at = prev.first_attempt_at;
            }
        }
        profile.last_runtime_upgrade_failure = Some(failure);
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
    }

    /// Saves the profile `AppState::new` loaded, launch_count bumped. Only the
    /// primary calls it, once a second launch would have been handed off.
    pub fn record_launch(&self) {
        self.launch_profile
            .lock()
            .persist_loaded(self.launch_profile_path.as_deref());
    }

    pub fn setup_wizard_complete(&self) -> bool {
        self.launch_profile.lock().setup_wizard_complete
    }

    pub fn setup_wizard_satisfied(&self) -> bool {
        let profile = self.launch_profile.lock().clone();
        setup_wizard_satisfied_for_profile(&profile, configured_client_present())
    }

    pub fn mark_setup_wizard_complete(&self) {
        let mut profile = self.launch_profile.lock();
        if profile.setup_wizard_complete {
            return;
        }
        profile.setup_wizard_complete = true;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
    }

    /// One-shot gate for the "setup finished but no traffic ever" recovery
    /// notification. True at most once per install. Flips and persists the
    /// flag on the call that returns true.
    pub fn try_mark_onboarding_recovery_notified(&self) -> bool {
        let mut profile = self.launch_profile.lock();
        if !onboarding_recovery_nudge_due(&profile) {
            return false;
        }
        profile.onboarding_recovery_notified = true;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
        true
    }

    /// One-shot gate for the evidence-based "coding around Headroom" nudge.
    /// Unlike the generic recovery nudge it does not require a return launch:
    /// the evidence (Claude sessions grew during THIS run while the proxy
    /// forwarded nothing) is exactly as strong on the install-day launch.
    /// Firing also consumes the generic nudge's flag — both say "restart your
    /// terminal", and a second notification with the same advice is a nag,
    /// not a reminder. The reverse does NOT hold: the generic nudge having
    /// fired earlier does not block this one, because the evidence copy names
    /// what actually happened and is worth one more attempt.
    pub fn try_mark_unrouted_usage_notified(&self) -> bool {
        let mut profile = self.launch_profile.lock();
        if !unrouted_usage_nudge_due(&profile) {
            return false;
        }
        profile.unrouted_usage_notified = true;
        profile.onboarding_recovery_notified = true;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
        true
    }

    /// One-shot gate for the first-savings celebration notification: returns
    /// true exactly once per install, persisted like the recovery nudge flag.
    pub fn try_mark_first_savings_notified(&self) -> bool {
        let mut profile = self.launch_profile.lock();
        if profile.first_savings_notified {
            return false;
        }
        profile.first_savings_notified = true;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
        true
    }

    /// The version the identity push reports. 0 while the profile is unreadable:
    /// that session assumes acceptance (`load_or_create`), and the server would
    /// record it for a user who closed the terms gate on their first launch.
    pub fn accepted_terms_version(&self) -> u32 {
        if self.launch_profile_path.is_none() {
            return 0;
        }
        self.launch_profile.lock().accepted_terms_version
    }

    pub fn mark_terms_accepted(&self, version: u32) {
        let mut profile = self.launch_profile.lock();
        if profile.accepted_terms_version >= version {
            return;
        }
        profile.accepted_terms_version = version;
        persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
    }

    pub fn upstream_override(&self) -> UpstreamOverride {
        self.launch_profile.lock().upstream_override.clone()
    }

    /// Persist the override and publish it for the next proxy spawn. The token
    /// is handled separately (keychain); this only records whether one exists.
    pub fn set_upstream_override(&self, next: UpstreamOverride) {
        {
            let mut profile = self.launch_profile.lock();
            if profile.upstream_override == next {
                return;
            }
            profile.upstream_override = next.clone();
            persist_launch_profile(self.launch_profile_path.as_deref(), &profile);
        }
        crate::upstream_override::publish(next);
    }

    pub fn cached_clients(&self) -> Vec<ClientStatus> {
        const TTL: Duration = Duration::from_secs(8);
        let mut cache = self.cached_clients.lock();
        if let Some((ref clients, at)) = *cache {
            if at.elapsed() < TTL {
                return clients.clone();
            }
        }
        let clients = detect_clients();
        *cache = Some((clients.clone(), Instant::now()));
        clients
    }

    pub fn cached_memory_export(&self) -> Option<String> {
        // Long TTL is safe because:
        //   - live-learning deletion explicitly calls `invalidate_memory_export_cache`
        //   - the activity observer background thread keeps the cache warm on an
        //     independent cadence, so cache misses rarely land on the IPC path
        const TTL: Duration = Duration::from_secs(60);
        let cache = self.cached_memory_export.lock();
        if let Some((ref s, at)) = *cache {
            if at.elapsed() < TTL {
                return Some(s.clone());
            }
        }
        None
    }

    pub fn store_memory_export(&self, stdout: String) {
        *self.cached_memory_export.lock() = Some((stdout, Instant::now()));
    }

    pub fn invalidate_memory_export_cache(&self) {
        *self.cached_memory_export.lock() = None;
    }

    /// Returns the captured Claude bearer token if it is still within its TTL.
    /// Returns `None` if no token has been captured or the last capture is
    /// stale — in either case the caller should prompt the user to send a
    /// fresh request through the proxy.
    pub fn current_bearer_token(&self) -> Option<String> {
        self.claude_bearer_token
            .lock()
            .as_ref()
            .and_then(|token| token.value_if_fresh(BEARER_TOKEN_TTL).map(str::to_string))
    }

    pub fn cached_claude_profile(&self) -> ClaudeAccountProfile {
        const TTL: Duration = Duration::from_secs(300);
        // How long a run of transient profile-fetch failures may suppress the
        // banner before we surface it. Comfortably longer than a normal token
        // rotation gap, short enough that a genuinely expired/revoked token
        // still gets the user's attention.
        const STALE_PROFILE_ESCALATE_AFTER: Duration = Duration::from_secs(15 * 60);

        let current_token = self.current_bearer_token();

        {
            let cache = self.cached_claude_profile.lock();
            if let Some((cached_token, profile, at)) = &*cache {
                if *cached_token == current_token && at.elapsed() < TTL {
                    return profile.clone();
                }
            }
        }

        let detection = pricing::detect_claude_profile_uncached(self);
        let profile = detection.profile;
        if pricing::is_identity_complete(&profile) {
            self.record_complete_identity_fetch();
            *self.stale_profile_since.lock() = None;
        }

        // During a token-rotation gap the captured bearer is briefly stale and
        // Anthropic rejects the profile fetch (401/403, or a 5xx/network blip).
        // Rather than flashing an alarming "sign out" banner, keep serving the
        // last identity-complete profile until a fresh bearer flows through and
        // the next fetch succeeds. We re-key it to the current token so repeated
        // UI polls within this gap don't re-hit Anthropic with the stale token.
        //
        // If the failures persist past STALE_PROFILE_ESCALATE_AFTER the gap is
        // no longer a momentary rotation blip, so we stop suppressing and let
        // the real error (and its banner) through.
        if detection.error_is_transient && !pricing::is_identity_complete(&profile) {
            let escalate =
                pricing::extend_failure_run(&mut self.stale_profile_since.lock(), Utc::now())
                    >= STALE_PROFILE_ESCALATE_AFTER;
            if !escalate {
                let mut cache = self.cached_claude_profile.lock();
                if let Some((_, prev, _)) = cache.as_ref() {
                    if pricing::is_identity_complete(prev) {
                        let good = prev.clone();
                        *cache = Some((current_token, good.clone(), Instant::now()));
                        return good;
                    }
                }
            }
        }

        let mut cache = self.cached_claude_profile.lock();
        *cache = Some((current_token, profile.clone(), Instant::now()));
        profile
    }

    /// Test hook: serve `profile` from the Claude profile cache without a fetch.
    #[cfg(test)]
    pub(crate) fn seed_claude_profile_for_test(&self, profile: ClaudeAccountProfile) {
        *self.cached_claude_profile.lock() =
            Some((self.current_bearer_token(), profile, Instant::now()));
    }

    /// True iff a `desktop/grace/start` post with this exact set of Claude
    /// fields has already been recorded as successful in this session.
    /// Identity-pusher worker uses this to skip repeat posts when the bearer
    /// rotates but the underlying account/plan has not changed.
    pub fn identity_fingerprint_already_pushed(
        &self,
        fp: &crate::pricing::IdentityFingerprint,
    ) -> bool {
        self.last_pushed_identity_fingerprint
            .lock()
            .as_ref()
            .map(|prev| prev == fp)
            .unwrap_or(false)
    }

    /// Mark the given fingerprint as the most recent one we've pushed to
    /// `desktop/grace/start`. Called by the worker after a successful post,
    /// and by the sign-in / activation paths that send the same payload.
    pub fn record_pushed_identity_fingerprint(&self, fp: crate::pricing::IdentityFingerprint) {
        *self.last_pushed_identity_fingerprint.lock() = Some(fp);
    }

    /// True iff a fresh OAuth profile fetch returned a *complete* identity
    /// (UUID + email + non-Unknown plan tier) within `max_age`. The
    /// identity-pusher worker uses this to throttle further OAuth calls.
    pub fn complete_identity_fetched_within(&self, max_age: Duration) -> bool {
        self.last_complete_identity_fetch_at
            .lock()
            .as_ref()
            .map(|at| at.elapsed() < max_age)
            .unwrap_or(false)
    }

    /// Record that we just successfully fetched a complete OAuth identity.
    /// Called from `cached_claude_profile()` whenever a fresh fetch returns
    /// a fully populated profile, so every code path that re-warms the
    /// profile cache contributes to the throttle window.
    fn record_complete_identity_fetch(&self) {
        *self.last_complete_identity_fetch_at.lock() = Some(Instant::now());
    }

    /// The most recent classifier output that was something other than
    /// `Unknown`. Used by the pricing gate to keep applying real thresholds
    /// when a transient OAuth-profile fetch returns sparse fields and the
    /// live classifier returns Unknown.
    pub fn last_known_good_plan_tier(&self) -> Option<crate::models::ClaudePlanTier> {
        self.last_known_good_plan
            .lock()
            .as_ref()
            .map(|p| p.plan_tier.clone())
    }

    /// Persist a classifier result if it carries real signal. Unknown is
    /// silently ignored — it's "we don't know yet", never an authoritative
    /// downgrade.
    pub fn record_known_good_plan_tier(&self, tier: &crate::models::ClaudePlanTier) {
        if matches!(tier, crate::models::ClaudePlanTier::Unknown) {
            return;
        }
        let entry = LastKnownGoodPlan {
            plan_tier: tier.clone(),
            recorded_at: Utc::now(),
        };
        {
            let mut cache = self.last_known_good_plan.lock();
            if let Some(existing) = cache.as_ref() {
                // Same tier as before — skip the disk write to avoid touching
                // the file on every classification refresh.
                if matches!(
                    (&existing.plan_tier, tier),
                    (
                        crate::models::ClaudePlanTier::Free,
                        crate::models::ClaudePlanTier::Free
                    ) | (
                        crate::models::ClaudePlanTier::Pro,
                        crate::models::ClaudePlanTier::Pro
                    ) | (
                        crate::models::ClaudePlanTier::Max5x,
                        crate::models::ClaudePlanTier::Max5x
                    ) | (
                        crate::models::ClaudePlanTier::Max20x,
                        crate::models::ClaudePlanTier::Max20x
                    ) | (
                        crate::models::ClaudePlanTier::Api,
                        crate::models::ClaudePlanTier::Api
                    )
                ) {
                    return;
                }
            }
            *cache = Some(entry.clone());
        }
        persist_last_known_good_plan(&self.last_known_good_plan_path, &entry);
    }

    /// How long a last-good `/stats` payload may stand in for a failed fetch.
    ///
    /// The layers only `/stats` reports (output shaping, tool schema) describe
    /// configuration, which does not move between polls, so serving the
    /// previous answer through a transient timeout is honest -- and blanking
    /// them is the entire harm the warning names ("dashboard loses the
    /// layers"). Bounded so a backend that is starved for good eventually
    /// shows absent layers rather than an ever-staler snapshot presented as
    /// live.
    const HEADROOM_STATS_RETAIN_LAST_GOOD: Duration = Duration::from_secs(10 * 60);

    /// The payload and when it was fetched.
    fn cached_headroom_stats(&self) -> Option<(HeadroomDashboardStats, Instant)> {
        match self.polled_headroom_stats() {
            Some((stats, fetched_at)) => {
                *self.last_good_headroom_stats.lock() = Some((stats.clone(), fetched_at));
                Some((stats, fetched_at))
            }
            // Retain the previous good payload rather than blanking the
            // dashboard on one timeout. The stamp is the age of the DATA, not
            // of the failed fetch, so the window counts from the last real
            // answer and repeated failures cannot extend it.
            None => self
                .last_good_headroom_stats
                .lock()
                .as_ref()
                .filter(|(_, at)| at.elapsed() < Self::HEADROOM_STATS_RETAIN_LAST_GOOD)
                .cloned(),
        }
    }

    /// The raw poll behind [`Self::cached_headroom_stats`]: cache lookup, then
    /// a live fetch on miss. Returns `None` for "this poll had no answer",
    /// which the caller may still cover with a retained payload.
    fn polled_headroom_stats(&self) -> Option<(HeadroomDashboardStats, Instant)> {
        // Dashboard polls at 5s; a 4s TTL caused every poll to miss and
        // re-fetch from the proxy. 12s gives at least one cache hit between
        // dashboard refreshes while keeping session savings visibly fresh.
        const TTL: Duration = Duration::from_secs(12);
        // A failed request is held far longer than a success, deliberately: the
        // dominant failure here is a `/stats` rebuild that outruns its 15s
        // timeout on a backend busy serving a session. Re-probing that every
        // 12s keeps a 15s blocking request in flight essentially all the
        // time, so the poll itself becomes part of the starvation it is
        // reporting -- RUST-86 shipped 1601 events that way. At 60s the probe
        // still recovers within a few seconds of the backend freeing up, at a
        // fifth of the load, and the retained payload above covers the gap.
        const MISS_TTL: Duration = Duration::from_secs(60);
        // But only a request that was SENT: a proxy that is not up yet (cold
        // start, restart) was never asked for a rebuild, so there is nothing
        // to back off from, and holding that miss 60s left the `/stats`-only
        // fields blank for up to a minute after the backend began serving.
        const UNREACHABLE_TTL: Duration = Duration::from_secs(3);
        {
            let cache = self.cached_headroom_stats.lock();
            if let Some((stats, at, hold)) = cache.as_ref() {
                if at.elapsed() < *hold {
                    return stats.clone().map(|stats| (stats, *at));
                }
            }
        }
        // Fetch with the guard dropped: holding it across the network call
        // (readyz probe + stats request, several seconds when the proxy is
        // down) serialized every concurrent dashboard builder behind one
        // stalled fetch. But only ONE fetch at a time: the cache is written
        // when a fetch returns, so during a stall every poll (tray updater,
        // dashboard) used to start its own. The backend single-flights its
        // snapshot build, so those all waited on the same slow rebuild and
        // timed out with it, and the second timeout read as a repeat and got
        // past `lone_stats_stall` (RUST-86 on 0.9.26: secs_since_last_ok 35,
        // zero requests). A caller arriving mid-fetch gets a miss, which the
        // retained last-good payload covers.
        if self
            .headroom_stats_fetch_in_flight
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return None;
        }
        let _in_flight = InFlight(&self.headroom_stats_fetch_in_flight);
        let (stats, hold) = match backend_data_port().filter(|_| is_headroom_proxy_reachable()) {
            Some(port) => {
                let stats = fetch_headroom_dashboard_stats(port);
                let hold = if stats.is_some() { TTL } else { MISS_TTL };
                (stats, hold)
            }
            None => (None, UNREACHABLE_TTL),
        };
        let fetched_at = Instant::now();
        *self.cached_headroom_stats.lock() = Some((stats.clone(), fetched_at, hold));
        stats.map(|stats| (stats, fetched_at))
    }

    fn cached_headroom_history(&self) -> Option<HeadroomSavingsHistoryResponse> {
        // Lifetime history moves slowly — the daily/hourly buckets that drive
        // the Home charts only change a handful of times per minute under
        // active traffic. A 30s TTL absorbs most dashboard polls while still
        // updating the chart's most-recent bucket within one full refresh.
        // A request that was sent and failed is held as long: the build it
        // asked for already ran on the backend's event loop, and re-asking
        // every poll turned that 30s cadence into ~20% of the loop.
        const TTL: Duration = Duration::from_secs(30);
        // A proxy that is not up yet (cold start, or paused) is re-probed
        // briefly so the chart resolves/recovers within a few seconds, instead
        // of holding the startup loading state or stale data for a full 30s.
        const UNREACHABLE_TTL: Duration = Duration::from_secs(3);
        {
            let cache = self.cached_headroom_history.lock();
            if let Some((history, at, hold)) = cache.as_ref() {
                if at.elapsed() < *hold {
                    return history.clone();
                }
            }
        }
        // One fetch at a time, guard dropped across it, as for `/stats`: with
        // a 15s timeout the 5s dashboard poll and the tray updater would
        // otherwise stack fetches on one slow build. A caller arriving
        // mid-fetch gets the retained value.
        if self
            .headroom_history_fetch_in_flight
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return self
                .cached_headroom_history
                .lock()
                .as_ref()
                .and_then(|(history, _, _)| history.clone());
        }
        let _in_flight = InFlight(&self.headroom_history_fetch_in_flight);
        let (fetched, hold) = match backend_data_port().filter(|_| is_headroom_proxy_reachable()) {
            Some(port) => (fetch_headroom_savings_history(port), TTL),
            None => (None, UNREACHABLE_TTL),
        };
        // A miss retains the last good history so a transient proxy pause
        // doesn't revert the Home chart to the sparse tracker-only layer.
        let mut cache = self.cached_headroom_history.lock();
        let history = fetched.or_else(|| cache.as_ref().and_then(|(h, _, _)| h.clone()));
        *cache = Some((history.clone(), Instant::now(), hold));
        history
    }

    fn cached_rtk_gain_summary(&self) -> Option<RtkGainSummary> {
        const TTL: Duration = Duration::from_secs(10);
        let mut cache = self.cached_rtk_gain_summary.lock();
        if let Some((stats, at)) = cache.as_ref() {
            if at.elapsed() < TTL {
                return stats.clone();
            }
        }
        // Disabled means Headroom runs no rtk at all.
        let stats = if crate::client_adapters::is_rtk_disabled() {
            None
        } else {
            self.tool_manager.rtk_gain_summary()
        };
        *cache = Some((stats.clone(), Instant::now()));
        stats
    }

    fn cached_rtk_today_stats(&self) -> Option<crate::models::RtkTodayStats> {
        const TTL: Duration = Duration::from_secs(10);
        let mut cache = self.cached_rtk_today_stats.lock();
        if let Some((stats, at)) = cache.as_ref() {
            if at.elapsed() < TTL {
                return stats.clone();
            }
        }
        // Disabled means Headroom runs no rtk at all.
        let stats = if crate::client_adapters::is_rtk_disabled() {
            None
        } else {
            self.tool_manager.rtk_today_stats()
        };
        *cache = Some((stats.clone(), Instant::now()));
        stats
    }

    pub fn dashboard(&self) -> DashboardState {
        // Callers that take this read-only path (bootstrap finalize, account
        // activation) must NOT drain pending milestones — doing so silently
        // consumes crossings before `report_pending_milestones` (lib.rs) can
        // post them.
        self.build_dashboard(false).0
    }

    /// Observe a batch of transformations into ActivityFacts (for feed
    /// synthetic-event detection: new-model / daily-record / all-time-record),
    /// persist any changes, and return the emitted synthetic events plus the
    /// current bounded history of recent synthetic events.
    pub fn observe_activity_from_transformations(
        &self,
        transformations: &[TransformationFeedEvent],
    ) -> ActivityObservation {
        let mut facts = self.activity_facts.lock();
        let mut fresh: Vec<ActivityEvent> = Vec::new();
        let mut ordered: Vec<&TransformationFeedEvent> = transformations.iter().collect();
        // Feed arrives newest-first; observe oldest-first so records update in order.
        ordered.sort_by(|a, b| {
            a.timestamp
                .clone()
                .unwrap_or_default()
                .cmp(&b.timestamp.clone().unwrap_or_default())
        });
        for transformation in ordered {
            let observed_at = transformation
                .timestamp
                .as_deref()
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(Utc::now);
            fresh.extend(facts.observe_transformation(transformation, observed_at));
        }

        let _ = facts.save_if_dirty();
        ActivityObservation { fresh }
    }

    pub fn observe_learnings_today(
        &self,
        patterns_today: u32,
        project_inputs: Vec<crate::activity_facts::LearningsProjectInput>,
        active_project_path: Option<&str>,
    ) -> crate::models::LearningsMilestoneEvent {
        let mut facts = self.activity_facts.lock();
        let event = facts.observe_learnings_today(
            patterns_today,
            project_inputs,
            active_project_path,
            Utc::now(),
        );
        let _ = facts.save_if_dirty();
        event
    }

    /// Scan the Claude Code project list for candidates that should be
    /// prompted to run Train. Delegates the decision logic and bookkeeping
    /// (fire-once for never-trained, 7-day cooldown for stale) to
    /// `ActivityFacts::observe_train_suggestions`.
    pub fn observe_train_suggestions(&self, projects: &[ClaudeCodeProject]) -> Vec<ActivityEvent> {
        let mut facts = self.activity_facts.lock();
        let events = facts.observe_train_suggestions(projects, Utc::now());
        let _ = facts.save_if_dirty();
        events
    }

    /// Feed the tips what the intercept, plan usage and transcripts show.
    /// Runs every observer tick before the feed batch (see observe_signal_tips).
    pub fn observe_tip_signals(&self) {
        // The transcript scan reads up to 10 session files per project, at most
        // every 6h: each project gets its own heavy-startup tip, and a showing
        // one leaves once its project starts light.
        static LAST_STARTUP_SCAN: Mutex<Option<Instant>> = Mutex::new(None);
        const STARTUP_SCAN_EVERY: Duration = Duration::from_secs(6 * 3600);

        let observed = crate::tip_signals::observed();
        let startup_medians = {
            let mut last = LAST_STARTUP_SCAN.lock();
            if last.is_some_and(|at| at.elapsed() < STARTUP_SCAN_EVERY) {
                Vec::new()
            } else {
                *last = Some(Instant::now());
                drop(last);
                startup_medians(std::time::SystemTime::now())
            }
        };
        // Read while the tip shows too, so turning it on in /config takes it down.
        let auto_continue_tip = self
            .activity_facts
            .lock()
            .showing_tip(crate::models::TipKind::AutoContinue);
        let signals = crate::activity_facts::TipSignals {
            extra_usage_in_use: observed.extra_usage_in_use,
            usage_limit_hit: observed.usage_limit_hit,
            auto_continue_on: (observed.usage_limit_hit || auto_continue_tip)
                && claude_auto_continue_on(),
            idle_resume_at: observed
                .idle_resume_at_ms
                .and_then(DateTime::from_timestamp_millis),
            usage_limit_resets_at: observed
                .usage_limit_resets_at
                .and_then(|at| DateTime::from_timestamp(at, 0)),
            claude_usage: crate::claude_statusline::plan_usage(),
            codex_usage: crate::claude_statusline::codex_plan_usage().unwrap_or_default(),
            claude_in_use: crate::usage_counters::requests_since_yesterday("claude-code") > 0,
            codex_in_use: crate::usage_counters::requests_since_yesterday("codex") > 0,
            startup_medians,
        };
        let mut facts = self.activity_facts.lock();
        facts.observe_signal_tips(&signals, Utc::now());
        let _ = facts.save_if_dirty();
    }

    /// Drives the unread dot on the Activity tab and the menu bar icon.
    pub fn tip_unseen(&self) -> bool {
        self.activity_facts.lock().tip_unseen()
    }

    /// The kinds of the tips this marked seen.
    pub fn mark_tips_seen(&self) {
        let mut facts = self.activity_facts.lock();
        facts.mark_tips_seen();
        let _ = facts.save_if_dirty();
    }

    pub fn dismiss_tip(&self, kind: crate::models::TipKind) {
        let mut facts = self.activity_facts.lock();
        facts.dismiss_tip(kind);
        let _ = facts.save_if_dirty();
    }

    /// Request ids behind the large-compression and record tiles: the only
    /// requests whose bodies the desktop holds (`capture_tile_bodies`).
    pub fn activity_tile_request_ids(&self) -> Vec<String> {
        let snapshot = self.activity_facts.lock().activity_feed_snapshot();
        [
            snapshot.transformation.and_then(|t| t.request_id),
            snapshot.record.and_then(|r| r.request_id),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Read-only snapshot of the latest-of-kind slots. The `get_activity_feed`
    /// IPC command wraps this straight into the response; observation runs on
    /// a backend timer and is the sole writer.
    pub fn activity_feed_snapshot(&self) -> crate::models::ActivityFeedSnapshot {
        let mut snapshot = self.activity_facts.lock().activity_feed_snapshot();
        snapshot.rtk_today = self.cached_rtk_today_stats();
        // No state-level cache like rtk's: both serena sources already sit
        // behind their own 60s caches inside ToolManager.
        snapshot.serena_today = self.tool_manager.serena_today_stats();
        snapshot
    }

    /// Local day keys (ascending) of every day with savings activity.
    pub fn active_day_keys(&self) -> Vec<String> {
        self.savings_tracker.lock().active_day_keys()
    }

    /// Emit a weekly recap rolling up the 7 days ending last Sunday.
    /// Previously Monday-only; now runs on any day whose check is due so the
    /// first launch after an upgrade catches up on last week's recap if it
    /// was missed. Two gates: `weekly_recap_check_due` (once per 24h) and
    /// the per-week key inside `maybe_record_weekly_recap`.
    pub fn maybe_emit_weekly_recap(&self) -> Option<ActivityEvent> {
        let now = Utc::now();
        // Cheap pre-check — skip aggregation entirely if we've already
        // checked within 24h. The callee re-checks defensively.
        if !self.activity_facts.lock().weekly_recap_check_due(now) {
            return None;
        }

        let today = Local::now().date_naive();
        let recap_monday = most_recent_monday(today);
        let start = recap_monday.checked_sub_days(chrono::Days::new(7))?;
        let end = recap_monday.pred_opt()?;

        let totals = self.savings_tracker.lock().weekly_totals(start, end);

        let mut facts = self.activity_facts.lock();
        let event = facts.maybe_record_weekly_recap(recap_monday, totals, now);
        let _ = facts.save_if_dirty();
        event
    }

    pub fn dashboard_with_pending_milestones(&self) -> (DashboardState, PendingMilestones) {
        self.build_dashboard(true)
    }

    fn build_dashboard(
        &self,
        drain_pending_milestones: bool,
    ) -> (DashboardState, PendingMilestones) {
        let tools = self.tool_manager.list_tools();
        let clients = self.cached_clients();
        let recent_usage = self.recent_usage.lock().clone();
        let (mut snapshot, mut daily_savings, mut hourly_savings) = {
            let tracker = self.savings_tracker.lock();
            (
                tracker.snapshot(),
                tracker.daily_savings(),
                tracker.hourly_savings(),
            )
        };
        let mut pending_milestones = PendingMilestones::default();

        // 6767 not ours (another OS user's Headroom holds it, or a relaunch
        // overlap) means `/stats` and `/stats-history` describe THAT
        // instance's traffic: ingesting them would persist it here and report
        // it as this account's savings. The tracker's own record stands in.
        let spectator = self.intercept_bind_failed();
        let polled = (!spectator).then(|| self.cached_headroom_stats()).flatten();
        let (stats, stats_fetched_at) = match polled {
            Some((stats, at)) => (Some(stats), Some(at)),
            None => (None, None),
        };
        let history = (!spectator)
            .then(|| self.cached_headroom_history())
            .flatten();
        if history.is_some() {
            self.savings_history_loaded
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        if let (Some(stats), Some(fetched_at)) = (stats.as_ref(), stats_fetched_at) {
            if let Some((updated, updated_daily, updated_hourly)) =
                self.record_savings_snapshot(stats, fetched_at)
            {
                snapshot = updated;
                daily_savings = updated_daily;
                hourly_savings = updated_hourly;
            }
        }

        if let Some(stats) = stats.as_ref() {
            if let Some(requests) = stats.session_requests {
                snapshot.session_requests = requests;
            }
            if let Some(saved_usd) = stats.session_estimated_savings_usd {
                snapshot.session_estimated_savings_usd = saved_usd;
            }
            if let Some(saved_tokens) = stats.session_estimated_tokens_saved {
                snapshot.session_estimated_tokens_saved = saved_tokens;
            }
            if let Some(savings_pct) = stats.session_savings_pct {
                snapshot.session_savings_pct = savings_pct;
            }
        }

        let mut savings_breakdown = history.as_ref().and_then(|h| h.lifetime.clone());

        // Recomputed from the shaper's own ledger rather than taken from
        // `/stats`, which credits strata the baseline never observed against a
        // global mean and flips to the A/B number on a single sample per arm.
        // See `output_savings`. The backend's figure is a fallback ONLY when
        // the ledger carries no evidence at all (missing, mid-write, or no
        // shaped traffic yet), so a torn read never blanks the tile. A
        // readable ledger that scores nothing shows nothing: falling back
        // there put the credited number on exactly the machines the recompute
        // refuses to score (all-codex traffic vs a claude-seeded baseline
        // read as "Output -100%" on Windows, 0.9.7-rc.7).
        let ledger_read = crate::output_savings::estimate();
        let backend_output_fallback_allowed = matches!(
            ledger_read,
            crate::output_savings::LedgerEstimate::NoEvidence
        );
        let ledger_estimate = ledger_read.scored();
        // An addon shaping replies too (Chisle, Caveman, Ponytail) leaves only
        // the holdout honest: the estimate and the backend's figure both book
        // the addon's savings as Headroom's. Until the holdout is ready the
        // tile shows the estimate with `alongside_addon` set and says it
        // includes the addon; the server report drops that combined figure
        // (lib.rs). The lifetime dollar row below stays on the estimate either
        // way (audit #50).
        let reply_addon = self.tool_manager.active_reply_addon();
        let output_reduction = ledger_estimate
            .as_ref()
            .map(|e| crate::models::OutputReduction {
                method: e.method.to_string(),
                reduction_percent: e.reduction_percent,
                ci_low_percent: e.ci_low_percent,
                ci_high_percent: e.ci_high_percent,
                requests: e.requests,
                coverage_percent: Some(e.coverage_percent),
                publishable: e.covers_enough(),
                alongside_addon: reply_addon.clone(),
            })
            .or_else(|| {
                if !backend_output_fallback_allowed || reply_addon.is_some() {
                    return None;
                }
                stats
                    .as_ref()
                    .and_then(|s| s.output_reduction.as_ref())
                    .map(|o| crate::models::OutputReduction {
                        method: o.method.clone(),
                        reduction_percent: o.reduction_percent,
                        ci_low_percent: o.ci_low_percent,
                        ci_high_percent: o.ci_high_percent,
                        requests: o.requests,
                        coverage_percent: None,
                        publishable: true,
                        alongside_addon: None,
                    })
            });

        let learner_progress = stats.as_ref().and_then(|s| s.learner_progress.clone());

        if let Some(history) = history.as_ref() {
            let cutoff_date = savings_history_cutoff_date();
            let cutoff_hour = format!("{cutoff_date}T00:00");
            // Both drops target the same bucket -- the rollup's leading delta,
            // measured from a zero baseline -- from different evidence, so only
            // one may run. The parser's is exact (it can see the point cap was
            // hit); this one is the fallback for an untrimmed history whose
            // series still starts after the local tracker, e.g. a reset backend
            // data dir. Running both ate a real day, and with only two buckets
            // in the window it left nothing at all.
            let (native_daily, native_hourly) = if history.backfill_bucket_dropped {
                (history.daily_savings(), history.hourly_savings())
            } else {
                (
                    settle_rollup_backfill(
                        history.daily_savings(),
                        daily_savings.iter().map(|p| p.date.as_str()).min(),
                        history.ring_start.as_ref(),
                        |p| p.date.as_str(),
                    ),
                    settle_rollup_backfill(
                        history.hourly_savings(),
                        hourly_savings.iter().map(|p| p.hour.as_str()).min(),
                        history.ring_start.as_ref(),
                        |p| p.hour.as_str(),
                    ),
                )
            };

            let utc_today_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
            // Lock the backend's authoritative settled rollups into the local
            // archive so they survive its history trimming and fill gaps from
            // periods the app wasn't running.
            {
                let today_key = local_day_key(Local::now());
                let mut tracker = self.savings_tracker.lock();
                // Before ingest: a native overwrite of the live bucket already
                // contains this delta, so it must land first and be superseded.
                let sampled = history
                    .lifetime_output
                    .is_some_and(|reading| tracker.sample_backend_output(reading));
                let ingested = tracker.ingest_native_rollups(
                    &native_daily,
                    &native_hourly,
                    &cutoff_date,
                    &today_key,
                    &utc_today_key,
                );
                if sampled || ingested {
                    let _ = tracker.persist_state();
                }
            }

            daily_savings =
                merge_daily_savings(daily_savings, native_daily, &cutoff_date, &utc_today_key);
            hourly_savings = merge_hourly_savings(hourly_savings, native_hourly, &cutoff_hour);
        }

        // Overlay the locally-sampled output series onto the merged points.
        // Neither merge source carries it: backend rollups have no baseline
        // dimension and tracker buckets predate the sampler. Daily joins on
        // UTC date keys, hourly on local hour keys — matching each list.
        // Output dollars stay the backend's per-bucket figures, as in rc7:
        // repricing them from the samples (audit finding #50, see
        // /Users/garmlucassen/Code/headroom-audit-2026-09-29/findings.json)
        // is held back as a product decision, not a stability fix.
        //
        // Cache fields overlay from the archive too, and the archive wins:
        // the history points carry a fresh derivation from the backend's
        // sliding compacted checkpoint ring, which drifts poll to poll for
        // settled periods (a settled day's Input % visibly wandered on
        // 2026-08-18). Ingest ran just above, so settled buckets are frozen
        // and the live UTC day's archive equals this poll's derivation;
        // live local-day hours are never ingested, keep None here, and so
        // fall through to the fresh derivation.
        {
            let tracker = self.savings_tracker.lock();
            for point in daily_savings.iter_mut() {
                if let Some(sample) = tracker.output_daily_samples.get(&point.date) {
                    point.output_sampled_tokens_saved = Some(sample.saved_tokens);
                    point.output_baseline_tokens = Some(sample.baseline_tokens);
                }
                if let Some(sample) = tracker.output_ab_daily_samples.get(&point.date) {
                    point.output_ab_tokens_saved = Some(sample.saved_tokens);
                    point.output_ab_baseline_tokens = Some(sample.baseline_tokens);
                }
                if let Some(bucket) = tracker.daily_savings.get(&point.date) {
                    (
                        point.cache_read_tokens,
                        point.cache_savings_usd,
                        point.cache_read_cost_usd,
                    ) = pick_cache_fields(
                        (
                            point.cache_read_tokens,
                            point.cache_savings_usd,
                            point.cache_read_cost_usd,
                        ),
                        (
                            bucket.cache_read_tokens,
                            bucket.cache_savings_usd,
                            bucket.cache_read_cost_usd,
                        ),
                        false,
                    );
                }
                if let Some(tokens) = tracker.tool_schema_daily_samples.get(&point.date) {
                    point.tool_schema_tokens_saved = *tokens;
                    point.tool_schema_savings_usd = bucket_tool_schema_usd(
                        point.estimated_savings_usd,
                        point.estimated_tokens_saved,
                        *tokens,
                    );
                }
            }
            for point in hourly_savings.iter_mut() {
                if let Some(sample) = tracker.output_hourly_samples.get(&point.hour) {
                    point.output_sampled_tokens_saved = Some(sample.saved_tokens);
                    point.output_baseline_tokens = Some(sample.baseline_tokens);
                }
                if let Some(sample) = tracker.output_ab_hourly_samples.get(&point.hour) {
                    point.output_ab_tokens_saved = Some(sample.saved_tokens);
                    point.output_ab_baseline_tokens = Some(sample.baseline_tokens);
                }
                if let Some(bucket) = tracker.hourly_savings.get(&point.hour) {
                    (
                        point.cache_read_tokens,
                        point.cache_savings_usd,
                        point.cache_read_cost_usd,
                    ) = pick_cache_fields(
                        (
                            point.cache_read_tokens,
                            point.cache_savings_usd,
                            point.cache_read_cost_usd,
                        ),
                        (
                            bucket.cache_read_tokens,
                            bucket.cache_savings_usd,
                            bucket.cache_read_cost_usd,
                        ),
                        false,
                    );
                }
                if let Some(tokens) = tracker.tool_schema_hourly_samples.get(&point.hour) {
                    point.tool_schema_tokens_saved = *tokens;
                    point.tool_schema_savings_usd = bucket_tool_schema_usd(
                        point.estimated_savings_usd,
                        point.estimated_tokens_saved,
                        *tokens,
                    );
                }
            }
        }

        let (launch_experience, accepted_terms_version) = {
            let profile = self.launch_profile.lock();
            (
                profile.launch_experience.clone(),
                profile.accepted_terms_version,
            )
        };

        // Lifetime totals are derived from the same per-day buckets the history
        // chart renders, so the headline card and the chart can never disagree
        // on compression. Output shaping is the one exception -- see
        // `lifetime_output_savings_usd`.
        let lifetime_compression_savings_usd: f64 = daily_savings
            .iter()
            .map(|point| point.estimated_savings_usd)
            .sum();
        let (lifetime_tool_schema_tokens_saved, cached_output_estimator_tokens) = {
            let tracker = self.savings_tracker.lock();
            (
                tracker.lifetime_tool_schema_tokens_saved,
                tracker.last_output_estimator_tokens_saved,
            )
        };
        // Until the backend is reachable (cold start), price the output layer
        // off the last persisted estimator reading instead of the bucket sum,
        // so the headline doesn't dip by hundreds of dollars for the first
        // minutes and then jump back up.
        // Priced off the synthetic-control estimate even when the tile shows
        // the holdout: Garm kept output dollars as they were on 2026-10-12,
        // when the holdout first promoted (-8.7% on one machine), pending
        // audit #50.
        // Kept as in rc7 on purpose: audit finding #50 (price the ledger
        // total, $0 when it scores nothing, never floored by the credited
        // buckets) visibly drops the lifetime headline on update, so it is
        // held back for a product decision. See
        // /Users/garmlucassen/Code/headroom-audit-2026-09-29/findings.json.
        let lifetime_output_savings_usd = lifetime_output_savings_usd(
            &daily_savings,
            crate::output_savings::estimated()
                .scored()
                .map(|e| e.tokens_saved)
                .or_else(|| {
                    // Same gate as the tile above: the backend's token total
                    // carries the global-mean credit, so it may only stand in
                    // when the ledger itself has nothing to say.
                    if !backend_output_fallback_allowed {
                        return None;
                    }
                    stats
                        .as_ref()
                        .and_then(|s| s.output_reduction.as_ref())
                        .map(|r| r.tokens_saved)
                })
                .or(cached_output_estimator_tokens),
        );
        let lifetime_tool_schema_savings_usd =
            tool_schema_savings_usd(&daily_savings, lifetime_tool_schema_tokens_saved);
        // All three Headroom layers. Deferral was excluded while the chart had
        // no per-bucket record of it -- the headline then claimed savings no
        // bar could show. The chart gained that segment on 2026-09-02, so the
        // headline, the chart and the drill-down now count the same layers,
        // and the drill-down rows genuinely sum to this figure. Expect a
        // one-time step on upgrade: the lifetime deferral counter reaches back
        // to 0.7.5. The token total and the reported daily rows stay
        // layer-unchanged (see the milestone comment below and
        // recent_savings_days in lib.rs).
        let lifetime_estimated_savings_usd = lifetime_compression_savings_usd
            + lifetime_output_savings_usd
            + lifetime_tool_schema_savings_usd;
        warn_once_if_savings_rate_implausible(
            &daily_savings,
            savings_breakdown
                .as_ref()
                .map(|b| b.model_rates.as_slice())
                .unwrap_or_default(),
            || self.tool_manager.installed_headroom_version(),
        );
        // Tokens stay input-only: this total drives the milestone
        // notifications, which must not jump when a new savings layer starts
        // reporting, and the telemetry reports. The "Total tokens saved" card
        // adds output shaping in the frontend, from these same buckets.
        let lifetime_estimated_tokens_saved: u64 = daily_savings
            .iter()
            .map(|point| point.estimated_tokens_saved)
            .sum();

        // The drill-down has to add up to the headline it explains, so the
        // Headroom rows come from those same buckets rather than the backend's
        // `lifetime` block. That block is stitched differently (it counts the
        // rollup's backfill bucket for a period the tracker also covers), and
        // its output figure is process-scoped besides: it restarts at zero on
        // every backend restart, reporting $0.72 against $105 of daily deltas
        // on 2026-08-06. Cache and spend rows below stay as reported -- they are
        // context, never summed into a Headroom total.
        if let Some(breakdown) = savings_breakdown.as_mut() {
            breakdown.compression_savings_usd = lifetime_compression_savings_usd;
            breakdown.output_savings_usd = lifetime_output_savings_usd;
            breakdown.tool_schema_savings_usd = lifetime_tool_schema_savings_usd;
            breakdown.tool_schema_tokens_saved = lifetime_tool_schema_tokens_saved;
        }

        // Token milestones fire off the displayed lifetime total via a persisted
        // high-water mark, so they can't double-fire when a day's bucket is
        // re-rolled downward by the backend.
        if drain_pending_milestones {
            let mut tracker = self.savings_tracker.lock();
            let crossed = tracker.note_lifetime_token_total(lifetime_estimated_tokens_saved);
            if !crossed.is_empty() {
                let _ = tracker.persist_state();
                pending_milestones.token.extend(crossed);
            }
        }

        (
            DashboardState {
                app_version: env!("CARGO_PKG_VERSION").into(),
                launch_experience,
                bootstrap_complete: self.tool_manager.python_runtime_installed(),
                python_runtime_installed: self.tool_manager.python_runtime_installed(),
                lifetime_requests: snapshot.lifetime_requests,
                first_prompt_request_seen: crate::proxy_intercept::first_prompt_request_seen(),
                lifetime_estimated_savings_usd,
                lifetime_estimated_tokens_saved,
                session_requests: snapshot.session_requests,
                session_estimated_savings_usd: snapshot.session_estimated_savings_usd,
                session_estimated_tokens_saved: snapshot.session_estimated_tokens_saved,
                session_savings_pct: snapshot.session_savings_pct,
                output_reduction,
                output_shaper_active: stats.as_ref().and_then(|s| s.output_shaper_active),
                output_warmup: crate::output_savings::warmup_progress(),
                learner_progress,
                reread_tokens: stats.as_ref().and_then(|s| s.reread_tokens),
                reread_compressed_tokens: stats.as_ref().and_then(|s| s.reread_compressed_tokens),
                ccr_retrievals: stats.as_ref().and_then(|s| s.ccr_retrievals),
                savings_breakdown,
                daily_savings,
                hourly_savings,
                savings_history_loaded: self
                    .savings_history_loaded
                    .load(std::sync::atomic::Ordering::Relaxed),
                tools,
                clients,
                recent_usage,
                required_terms_version: REQUIRED_TERMS_VERSION,
                accepted_terms_version,
                terms_url: TERMS_URL.to_string(),
                tip_unseen: self.tip_unseen(),
            },
            pending_milestones,
        )
    }

    /// Cache TTL for `list_claude_code_projects`. Long enough that rapid tab
    /// switches and pre-warms hit the cache instead of re-scanning the
    /// projects directory. A dedicated background thread
    /// (`spawn_claude_projects_warmer`) keeps this fresh at ~75s cadence so
    /// most Optimize opens still avoid a cold filesystem scan.
    /// Learn runs never wait for it: the app's own invalidate via
    /// `invalidate_claude_code_projects_cache`, and a terminal scan changes a
    /// project's last run, which `cached_claude_code_projects_fresh` checks.
    const CLAUDE_PROJECTS_CACHE_TTL: Duration = Duration::from_secs(90);

    pub fn list_claude_code_projects(&self) -> Result<Vec<ClaudeCodeProject>> {
        if let Some(cached) = self.cached_claude_code_projects_fresh() {
            return Ok(cached);
        }
        let generation = self
            .claude_projects_cache_gen
            .load(std::sync::atomic::Ordering::Acquire);
        let projects = self.list_claude_code_projects_uncached()?;
        self.store_claude_code_projects(generation, &projects);
        Ok(projects)
    }

    /// Caches a scan that started at `generation`, unless an invalidation
    /// landed while it ran: that scan may have read a project before its
    /// learn run finished, and caching it would pin the stale row for the
    /// whole TTL. The next reader rescans instead.
    fn store_claude_code_projects(&self, generation: u64, projects: &[ClaudeCodeProject]) {
        let mut cache = self.cached_claude_code_projects.lock();
        if self
            .claude_projects_cache_gen
            .load(std::sync::atomic::Ordering::Acquire)
            == generation
        {
            *cache = Some((projects.to_vec(), Instant::now()));
        }
    }

    fn cached_claude_code_projects_fresh(&self) -> Option<Vec<ClaudeCodeProject>> {
        let projects = {
            let cache = self.cached_claude_code_projects.lock();
            let (projects, at) = cache.as_ref()?;
            if at.elapsed() >= Self::CLAUDE_PROJECTS_CACHE_TTL {
                return None;
            }
            projects.clone()
        };
        projects
            .iter()
            .all(|project| {
                self.tool_manager
                    .headroom_learn_last_run_at(&project.project_path)
                    == project.last_learn_ran_at
            })
            .then_some(projects)
    }

    pub fn invalidate_claude_code_projects_cache(&self) {
        let mut cache = self.cached_claude_code_projects.lock();
        self.claude_projects_cache_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *cache = None;
    }

    pub fn headroom_learn_prereq_status(&self) -> HeadroomLearnPrereqStatus {
        if let Some(cached) = self.cached_headroom_learn_prereq.lock().clone() {
            return cached;
        }
        let status = crate::detect_headroom_learn_prereq_status();
        *self.cached_headroom_learn_prereq.lock() = Some(status.clone());
        status
    }

    /// The Claude half of the prereqs alone, for the background observer. It
    /// runs from launch, before sign-in, and the full probe ran `codex
    /// --version`: on a Codex build Apple's XProtect flags, macOS put "Malware
    /// Blocked: codex" over Headroom's sign-in screen (a customer, 2026-11-12).
    pub fn claude_cli_available(&self) -> bool {
        if let Some(cached) = self.cached_headroom_learn_prereq.lock().as_ref() {
            return cached.claude_cli_available;
        }
        *self
            .cached_claude_cli_available
            .lock()
            .get_or_insert_with(|| crate::claude_cli::detect_claude_cli().is_some())
    }

    pub fn invalidate_headroom_learn_prereq_cache(&self) {
        *self.cached_headroom_learn_prereq.lock() = None;
        *self.cached_claude_cli_available.lock() = None;
    }

    fn list_claude_code_projects_uncached(&self) -> Result<Vec<ClaudeCodeProject>> {
        let projects_dir = claude_projects_dir();
        if !projects_dir.exists() {
            return Ok(Vec::new());
        }

        let mut grouped_projects = BTreeMap::<String, ClaudeProjectScan>::new();
        let entries = std::fs::read_dir(&projects_dir)
            .with_context(|| format!("reading {}", projects_dir.display()))?;

        for entry in entries.filter_map(|item| item.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }

            let folder_name = entry
                .file_name()
                .to_str()
                .map(|value| value.to_string())
                .unwrap_or_default();
            if folder_name.is_empty() || folder_name.starts_with('.') {
                continue;
            }

            let session_files = list_session_jsonl_files(&path);
            if session_files.is_empty() {
                continue;
            }

            let latest_file = session_files
                .iter()
                .max_by_key(|file| {
                    std::fs::metadata(file)
                        .and_then(|meta| meta.modified())
                        .ok()
                })
                .cloned();
            let Some(latest_file) = latest_file else {
                continue;
            };

            let Some(modified) = std::fs::metadata(&latest_file)
                .and_then(|meta| meta.modified())
                .ok()
            else {
                continue;
            };

            let project_path = extract_cwd_from_session_file(&latest_file)
                .unwrap_or_else(|| decode_project_folder_name(&folder_name));
            // Skip ghost projects: `~/.claude/projects/` holds session files
            // for folders that have since been moved or deleted. Falling back
            // to the raw (non-canonical) path surfaces these as live projects,
            // triggers Train suggestions that can never resolve, and — when a
            // ghost shares a basename with a real project — makes the Activity
            // tile look like it's nagging about the working copy.
            let project_path = match std::fs::canonicalize(&project_path) {
                Ok(p) => main_worktree_root(&p).unwrap_or(p),
                Err(_) => continue,
            };
            let project_path =
                strip_extended_length_prefix(project_path.to_string_lossy().into_owned());
            if project_path.trim().is_empty() {
                continue;
            }
            let scan = grouped_projects.entry(project_path).or_default();
            scan.last_worked_at = scan.last_worked_at.max(Some(modified));
            scan.add_session_files(session_files);
        }

        let mut projects = Vec::new();
        for (project_path, scan) in grouped_projects {
            let Some(project) = build_claude_code_project(&self.tool_manager, project_path, scan)
            else {
                continue;
            };
            projects.push(project);
        }

        projects.sort_by(|left, right| right.last_worked_at.cmp(&left.last_worked_at));
        Ok(projects)
    }

    /// `is_path` is true only for a Claude run, whose key is the project
    /// directory. Codex, OpenCode and Grok are keyed on a fixed id ("codex"),
    /// which a path check would resolve against the app's cwd and refuse.
    pub fn begin_headroom_learn_run(
        &self,
        project_path: &str,
        is_path: bool,
    ) -> Result<(), String> {
        if project_path.trim().is_empty() {
            return Err("Select a project before running headroom learn.".into());
        }
        if !self.tool_manager.python_runtime_installed() {
            return Err("Install Headroom runtime before running headroom learn.".into());
        }
        if !self.tool_manager.headroom_entrypoint().exists() {
            return Err("Headroom runtime is not available yet.".into());
        }
        let project = Path::new(project_path);
        if is_path && !project.exists() {
            return Err(format!(
                "Project path does not exist: {}",
                project.display()
            ));
        }
        if is_path && !project.is_dir() {
            return Err(format!(
                "Project path is not a directory: {}",
                project.display()
            ));
        }

        let mut state = self.headroom_learn_state.lock();
        if state.running {
            return Err("headroom learn is already running.".into());
        }

        state.running = true;
        state.project_path = Some(project_path.to_string());
        state.started_at = Some(Utc::now());
        state.finished_at = None;
        state.success = None;
        state.summary = format!(
            "Running headroom learn for {}.",
            project
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(project_path)
        );
        state.error = None;
        state.output_tail = Vec::new();
        state.current_step = None;
        Ok(())
    }

    /// Test hook: flip the run flag without the runtime and project prereqs
    /// that `begin_headroom_learn_run` enforces.
    #[cfg(test)]
    pub(crate) fn mark_headroom_learn_running_for_test(&self) {
        self.headroom_learn_state.lock().running = true;
    }

    /// Record what the running scan is doing. Ignored when no run is active, so
    /// a line arriving after completion cannot leave a stale step on screen.
    pub fn set_headroom_learn_step(&self, step: String) {
        let mut state = self.headroom_learn_state.lock();
        if state.running {
            state.current_step = Some(step);
        }
    }

    pub fn complete_headroom_learn_run(
        &self,
        success: bool,
        summary: String,
        error: Option<String>,
        output_tail: Vec<String>,
    ) {
        let mut state = self.headroom_learn_state.lock();
        state.running = false;
        state.finished_at = Some(Utc::now());
        state.success = Some(success);
        state.summary = summary;
        state.error = error;
        state.output_tail = output_tail;
        state.current_step = None;
        drop(state);
        // A completed run rewrites CLAUDE.md / MEMORY.md and updates the learn
        // log's mtime, so the cached project list (which depends on both) is
        // now stale — force a fresh scan on the next read.
        self.invalidate_claude_code_projects_cache();
    }

    pub fn headroom_learn_status(
        &self,
        selected_project_path: Option<&str>,
    ) -> HeadroomLearnStatus {
        let state = self.headroom_learn_state.lock().clone();

        let current_project_path = state.project_path.clone();
        let lookup_project_path = selected_project_path
            .map(|path| path.to_string())
            .or_else(|| current_project_path.clone());
        let project_display_name = current_project_path.as_deref().map(project_display_name);
        let last_run_at = lookup_project_path
            .as_deref()
            .and_then(|path| self.tool_manager.headroom_learn_last_run_at(path));
        let started_at = state.started_at.map(|value| value.to_rfc3339());
        let finished_at = state.finished_at.map(|value| value.to_rfc3339());
        let elapsed_seconds = if state.running {
            state
                .started_at
                .map(|started| (Utc::now() - started).num_seconds().max(0) as u64)
        } else {
            match (state.started_at, state.finished_at) {
                (Some(started), Some(finished)) => {
                    Some((finished - started).num_seconds().max(0) as u64)
                }
                _ => None,
            }
        };
        let progress_percent = if state.running {
            let elapsed = elapsed_seconds.unwrap_or(0) as f64;
            (8.0 + (1.0 - (-elapsed / 36.0).exp()) * 84.0).round() as u8
        } else if state.finished_at.is_some() {
            100
        } else {
            0
        };

        HeadroomLearnStatus {
            running: state.running,
            project_path: current_project_path,
            project_display_name,
            started_at,
            finished_at,
            elapsed_seconds,
            progress_percent,
            summary: state.summary,
            success: state.success,
            error: state.error,
            last_run_at,
            output_tail: state.output_tail,
            current_step: state.current_step,
        }
    }

    fn record_savings_snapshot(
        &self,
        stats: &HeadroomDashboardStats,
        fetched_at: Instant,
    ) -> Option<(
        SavingsTotalsSnapshot,
        Vec<DailySavingsPoint>,
        Vec<HourlySavingsPoint>,
    )> {
        let mut tracker = self.savings_tracker.lock();
        // Concurrent builders (tray updater, dashboard poll) can finish out of
        // order: one holding a retained or cached payload records after
        // another recorded a newer fetch. `observe` reads the older session
        // totals as a backend restart and re-banks the whole session, so a
        // payload older than the last one observed is skipped. Checked under
        // the tracker lock so the check and the observe are one step.
        {
            let mut last = self.last_recorded_stats_at.lock();
            if last.is_some_and(|last| fetched_at < last) {
                return None;
            }
            *last = Some(fetched_at);
        }
        let snapshot = tracker.observe(stats)?;
        let daily_savings = tracker.daily_savings();
        let hourly_savings = tracker.hourly_savings();
        Some((snapshot, daily_savings, hourly_savings))
    }

    pub fn should_present_on_launch(&self) -> bool {
        true
    }

    pub fn bootstrap_progress(&self) -> BootstrapProgress {
        self.bootstrap_progress.lock().clone()
    }

    /// `None` joins a running bootstrap. Otherwise returns whether the
    /// runtime is already installed and the worker can skip installation.
    pub fn begin_bootstrap(&self) -> Option<bool> {
        let mut progress = self.bootstrap_progress.lock();
        let python_installed = self.tool_manager.python_runtime_installed();
        let (next, start) = begin_bootstrap_transition(&progress, python_installed);
        *progress = next;
        start
    }

    pub fn update_bootstrap_step(&self, step: BootstrapStepUpdate) {
        let mut progress = self.bootstrap_progress.lock();
        // The success-path install otherwise writes no timeline to the app log
        // at all (pip lines go only to the failure-time capture, updates only
        // to the frontend), which left a 6m35s dependency step forensically
        // blank. Dedup against the previous update; the raw download counter
        // rewrites its message ~4x/s and is skipped.
        if (progress.current_step != step.step || progress.message != step.message)
            && !step.message.starts_with("Downloading ")
        {
            log::info!("bootstrap step: {} - {}", step.step, step.message);
        }
        *progress = apply_bootstrap_step(&progress, step);
    }

    pub fn mark_bootstrap_proxy_starting(&self) {
        *self.bootstrap_progress.lock() = bootstrap_proxy_starting_state();
    }

    pub fn mark_bootstrap_complete(&self) {
        let mut progress = self.bootstrap_progress.lock();
        *progress = bootstrap_complete_state();
    }

    pub fn mark_bootstrap_failed<S: Into<String>>(&self, message: S) {
        let mut progress = self.bootstrap_progress.lock();
        *progress = bootstrap_failed_state(&progress, message.into());
    }

    /// See `runtime_upgrade_installing`. Ok-and-skip, like the gate short-
    /// circuits: the upgrade restarts the proxy itself once pip is done.
    fn upgrade_install_blocks_spawn(&self) -> bool {
        let installing = self
            .runtime_upgrade_installing
            .load(std::sync::atomic::Ordering::Acquire)
            > 0;
        if installing {
            log::info!(
                "ensure_headroom_running: runtime upgrade is installing; not starting proxy"
            );
        }
        installing
    }

    /// Restart after a failed runtime maintenance. `ensure_headroom_running`
    /// returns Ok without spawning when the runtime is gone, so Ok alone told
    /// the user "restarted" while nothing ran (RUST-MA).
    fn restart_after_failed_maintenance(&self) -> bool {
        self.ensure_headroom_running().is_ok() && self.tool_manager.python_runtime_installed()
    }

    pub fn ensure_headroom_running(&self) -> Result<()> {
        // Exit teardown is in progress: stop_headroom has run (or is about
        // to), and a proxy spawned now would be orphaned when the process
        // exits moments later, holding the port against the next launch.
        // Unconditional — even mid-upgrade-validation, quit wins.
        if crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::Acquire) {
            log::info!("ensure_headroom_running: app is shutting down; not starting proxy");
            return Ok(());
        }
        if self.upgrade_install_blocks_spawn() {
            return Ok(());
        }
        if !self.tool_manager.python_runtime_installed() {
            return Ok(());
        }

        // Suppress the gate guards while a runtime upgrade is mid-validation.
        // The post-install boot validation in `run_upgrade_with_ui` calls
        // back into this function to bring the new venv up; if any of the
        // three gates below fires there, we silent-Ok-exit, the post-spawn
        // snapshot finds nothing running, and a perfectly good upgrade gets
        // rolled back as `not_started`. Routing isn't affected: client-side
        // configuration (`disable_client_setup`/`clear_client_setups`) is
        // mutated by whoever asserted the gate, so Claude Code is already
        // pointed direct-to-Anthropic regardless of whether Python is
        // bound on :6768. Every exit of `run_upgrade_with_ui` that started
        // Python (validation success, install failure, rollback) calls
        // `stop_python_if_any_gate` so we don't leave that Python running
        // where the user expected it down.
        let in_upgrade_validation = *self.runtime_upgrade_in_progress.lock();

        if !in_upgrade_validation {
            // When the pricing gate has flipped on `proxy_bypass`, Python is
            // intentionally down — the Rust intercept is routing direct to
            // Anthropic. Don't restart Python here; that would just defeat the
            // gate and (via the watchdog's failure path) eventually auto-pause
            // the runtime.
            if self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire) {
                log::debug!("ensure_headroom_running: short-circuit (proxy_bypass active)");
                return Ok(());
            }

            if !self.pricing_allows_optimization() {
                self.enforce_pricing_gate();
                self.stop_python_if_gated();
                // Only the FULL gate declines the spawn. Under the Claude-only
                // gate (Codex enabled) Python must keep running for Codex, so
                // fall through and spawn (RUST-53: returning Ok here left
                // gated Codex users with no backend at all — the watchdog's
                // restarts silently no-opped until auto-pause, and the
                // self-heal loop re-declined forever). Mirrors
                // `stop_python_if_gated`'s codex carve-out.
                if !crate::client_adapters::any_gate_exempt_client_enabled() {
                    return Ok(());
                }
            }

            if self.runtime_is_paused() {
                return Ok(());
            }
        }

        // Tear down any orphan proxy from an older desktop build BEFORE taking
        // the lifecycle lock, since `stop_headroom` acquires the same lock.
        // The orphan check: a proxy is reachable, but its argv is missing flags
        // this build relies on (e.g. --no-rate-limit, --learn). Without this we
        // would happily reuse a v0.2.x proxy that pre-dates the Activity feed.
        if is_headroom_proxy_reachable()
            && !crate::tool_manager::running_proxy_matches_expected_args()
        {
            log::debug!(
                "headroom proxy is reachable but its argv predates this build; restarting it"
            );
            self.stop_headroom();
        }

        // Serialize lifecycle transitions so launch warm-up, tray open, and the
        // watchdog cannot race into concurrent proxy spawns before the backend
        // port is reachable and `headroom_process` has been recorded.
        let _lifecycle_guard = self.lifecycle_lock.lock();

        // Re-read: a caller that passed the check above can wait here on the
        // upgrade's own stop_headroom, then must not spawn into its install.
        // Likewise a quit that stopped the backend while we waited.
        if crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::Acquire)
            || self.upgrade_install_blocks_spawn()
        {
            return Ok(());
        }
        // Another caller may have brought the runtime up while we waited.
        if !self.tool_manager.python_runtime_installed() {
            return Ok(());
        }
        // Same upgrade-validation suppression as above. Re-read the flag
        // because the upgrade could have completed between the two reads
        // (lifecycle_lock can block for the duration of another spawn).
        if !*self.runtime_upgrade_in_progress.lock() {
            if !self.pricing_allows_optimization() {
                self.enforce_pricing_gate();
                // Same Claude-only carve-out as the pre-lock check above.
                if !crate::client_adapters::any_gate_exempt_client_enabled() {
                    // Full gate: Python must come down, and enforce_pricing_gate
                    // just set proxy_bypass, which makes the pricing poll's
                    // swap-edge stop a no-op — so the teardown is owed HERE.
                    // (Codex flipped off between the two checks; skipping the
                    // stop would leave Python running under full bypass until
                    // the gate exits.) stop takes lifecycle_lock: release ours
                    // first.
                    drop(_lifecycle_guard);
                    self.stop_python_if_gated();
                    return Ok(());
                }
            }
            if self.runtime_is_paused() {
                return Ok(());
            }
        }

        // If the proxy is already live (e.g. started externally, or by us under
        // the lifecycle lock just above), treat runtime as healthy without
        // forcing another launcher.
        //
        // `is_headroom_proxy_reachable` probes 6767, the INTERCEPT, but the
        // question here is whether the BACKEND needs spawning. Those come apart
        // when the intercept is wedged over a healthy backend (a Windows
        // failure mode, see the 6767 bind history): the intercept probe says
        // "down", we fall through to spawn, 6768 is still held by that healthy
        // backend, and `reclaim_orphan_proxy` refuses to kill a healthy
        // occupant and bails -- every launch, until reboot. Three of those in a
        // row auto-pauses the runtime, which BYPASSES it, so the user keeps
        // coding and silently saves nothing. That is Sentry RUST-6J into
        // RUST-5C, and the largest Windows cluster we have.
        //
        // Asking the backend directly closes it. The argv check is the gate
        // against adopting a backend from an OLDER app build, which would
        // silently run a mismatched wheel and quietly disable the exact-pin
        // prefix-floor vendor: a mismatched argv falls through to the
        // teardown-and-respawn path unchanged. Know its limit: argv is read
        // through `ps`, so on Windows it is unreadable and the check fails
        // OPEN (see `running_proxy_matches_expected_args`), leaving the
        // /readyz probe as the only gate there. What bounds that: an orphan
        // is this machine's own venv, and `stop_headroom`'s sweep reaps it at
        // the next quit or upgrade (verified on Windows 2026-09-06).
        let intercept_reachable = is_headroom_proxy_reachable();
        // Each probe below only runs when it can change the answer: the
        // backend probe is a request, the argv check shells out.
        let backend_serving = !intercept_reachable
            && crate::tool_manager::probe_backend_readyz_ok(crate::backend_port::get());
        let backend_argv_is_current =
            backend_serving && crate::tool_manager::running_proxy_matches_expected_args();
        if runtime_already_serving(
            intercept_reachable,
            backend_serving,
            backend_argv_is_current,
            *self.runtime_upgrade_in_progress.lock(),
        ) {
            if !intercept_reachable {
                // The one line that says this path fired. Verified on Windows
                // 2026-09-06 by backend pid identity; the field signal is
                // RUST-6J / RUST-5C going quiet.
                log::info!(
                    "ensure_headroom_running: adopting healthy backend on port {} behind an unreachable intercept; not spawning",
                    crate::backend_port::get()
                );
                // Vetted (/readyz plus this build's argv), so select it: the
                // intercept treats an unselected port as down, and nothing
                // else selects a backend this process did not spawn.
                crate::backend_port::set(crate::backend_port::get());
            }
            *self.last_startup_error.lock() = None;
            return Ok(());
        }

        {
            let mut process = self.headroom_process.lock();

            if let Some(existing) = process.as_mut() {
                match existing.try_wait() {
                    Ok(None) => return Ok(()),
                    Ok(Some(status)) => {
                        *self.last_child_natural_exit.lock() = Some(format!("{status}"));
                        *process = None;
                    }
                    Err(_) => {
                        *process = None;
                    }
                }
            }
        } // release lock before the blocking start

        self.set_runtime_starting(true);
        let reclaim_healthy_orphan = should_reclaim_healthy_backend(
            *self.runtime_upgrade_in_progress.lock(),
            backend_serving,
            backend_argv_is_current,
        );
        let started = self
            .tool_manager
            .start_headroom_background(reclaim_healthy_orphan);
        self.set_runtime_starting(false);

        match started {
            Ok(child) => {
                *self.headroom_process.lock() = Some(child);
                *self.last_startup_error.lock() = None;
                // Fresh child: a death recorded for its predecessor is no
                // longer diagnostic of the current episode.
                *self.last_child_natural_exit.lock() = None;
                // A full-bypass gate flip that raced this spawn timed out on
                // the lifecycle lock we hold and, lock-less, reaped only
                // orphans, so the child just recorded would otherwise run for
                // the whole gated period. Its teardown is owed here. Same for
                // a quit that began mid-spawn: exit stops the backend once,
                // before this child existed, so it would outlive the app.
                let shutting_down = crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::Acquire);
                if shutting_down
                    || (self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire)
                        && !*self.runtime_upgrade_in_progress.lock())
                {
                    drop(_lifecycle_guard);
                    log::info!(
                        "ensure_headroom_running: {} set during spawn; stopping the new backend",
                        if shutting_down {
                            "shutdown"
                        } else {
                            "proxy_bypass"
                        }
                    );
                    self.stop_headroom();
                }
                Ok(())
            }
            // The backend turned healthy between the 800ms probe above and
            // the reclaim's own (a busy one answers /readyz slowly), and the
            // reclaim leaves a healthy backend alone: adopt it as that probe
            // would have, under the same argv gate (RUST-6J on 0.9.56). The
            // gate reads 6768 itself: the selected port can still be a dead
            // fallback, whose missing listener would fail it open.
            Err(err)
                if crate::tool_manager::reclaim_found_healthy_backend(&err)
                    && crate::tool_manager::running_proxy_matches_expected_args_on(
                        crate::backend_port::DEFAULT_BACKEND_PORT,
                    ) =>
            {
                log::info!(
                    "ensure_headroom_running: backend on port {} became healthy during the start; adopting it",
                    crate::backend_port::DEFAULT_BACKEND_PORT
                );
                crate::backend_port::set(crate::backend_port::DEFAULT_BACKEND_PORT);
                *self.last_startup_error.lock() = None;
                Ok(())
            }
            Err(err) => {
                *self.last_startup_error.lock() = Some(format!("{err:#}"));
                Err(err)
            }
        }
    }

    pub fn runtime_status(&self) -> RuntimeStatus {
        // Multiple pollers (tray icon updater at 260ms, proxy watchdog at 5s,
        // frontend interval at 3s, ad-hoc pre-warms) all land here and each
        // uncached call does a blocking HTTP `/readyz` plus several file
        // stats. A short TTL collapses them into one fetch without any
        // perceptible staleness — the longest-cadence caller is 5s, so 2s
        // TTL gives each poll a fresh read while deduping within bursts.
        const TTL: Duration = Duration::from_secs(2);
        let fresh = || {
            self.cached_runtime_status
                .lock()
                .as_ref()
                .filter(|(_, at)| at.elapsed() < TTL)
                .map(|(status, _)| status.clone())
        };
        if let Some(status) = fresh() {
            return status;
        }
        // The tray and watchdog loops both tick every 5s and stay in step, so
        // they missed together and each sent a /readyz: 9.8k of one user's
        // 23k a day were same-millisecond pairs (proxy log, 2026-10-27).
        let _refill = self.runtime_status_refill.lock();
        if let Some(status) = fresh() {
            return status;
        }
        let status = self.compute_runtime_status();
        *self.cached_runtime_status.lock() = Some((status.clone(), Instant::now()));
        status
    }

    fn compute_runtime_status(&self) -> RuntimeStatus {
        let installed = self.tool_manager.python_runtime_installed();
        let paused = self.runtime_is_paused();
        let auto_paused = self.runtime_is_auto_paused();
        // Tolerant probe: this feeds the Runtime / Proxy dots and the
        // "not hooked up" banner. The tight 1.5s probe flapped both red
        // under heavy multi-agent load while /readyz was healthy (Windows
        // report, 2026-09-16); the watchdog already re-probes with 5s.
        let (proxy_reachable, readyz) = headroom_proxy_readyz();
        let mcp_configured = self.tool_manager.headroom_mcp_configured();
        let mcp_error = self.tool_manager.headroom_mcp_error();
        let ml_installed = self.tool_manager.headroom_ml_installed();
        let platform = current_platform();
        let support_tier = current_platform_support_tier();
        let headroom_learn_disabled_reason = headroom_learn_platform_message();
        let kompress_enabled = if installed && proxy_reachable {
            self.tool_manager.headroom_kompress_state(readyz.as_ref())
        } else {
            None
        };
        let rtk_installed = self.tool_manager.rtk_installed();
        let rtk_version = self.tool_manager.installed_rtk_version();
        let (rtk_path_configured, rtk_hook_configured) =
            rtk_integration_status().unwrap_or((false, false));
        let rtk_gain_summary = self.cached_rtk_gain_summary();
        let headroom_pid = {
            let mut process = self.headroom_process.lock();
            if let Some(existing) = process.as_mut() {
                match existing.try_wait() {
                    Ok(None) => Some(existing.id()),
                    Ok(Some(status)) => {
                        // Keep the status: this poller runs every few seconds
                        // and reaps a crashed child before the watchdog's
                        // give-up capture can ask how it died (RUST-53).
                        *self.last_child_natural_exit.lock() = Some(format!("{status}"));
                        *process = None;
                        None
                    }
                    Err(_) => {
                        *process = None;
                        None
                    }
                }
            } else {
                None
            }
        };

        let effective_running = installed && !paused && proxy_reachable;

        let startup_error = self.last_startup_error.lock().clone();
        // A failed intercept bind outranks any backend startup error: every
        // client is hard-configured to 127.0.0.1:6767, so nothing routes no
        // matter how healthy the Python runtime is, and the backend's own
        // error (if any) is downstream noise. Without this the banner reports
        // "runtime offline, proxy unreachable" and points the user at the
        // runtime, while the actual cause is that the port never opened.
        let startup_error_hint = self
            .intercept_bind_error
            .lock()
            .as_deref()
            .map(intercept_bind_hint)
            .or_else(|| startup_error.as_deref().and_then(classify_startup_error));

        RuntimeStatus {
            platform: platform.into(),
            support_tier: support_tier.into(),
            installed,
            running: effective_running,
            starting: self.runtime_is_starting() && !effective_running,
            paused,
            auto_paused,
            bypassed: self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire),
            proxy_reachable,
            headroom_pid,
            mcp_configured,
            mcp_error,
            ml_installed,
            kompress_enabled,
            headroom_learn_supported: headroom_learn_disabled_reason.is_none(),
            headroom_learn_disabled_reason,
            startup_error,
            startup_error_hint,
            // The spectator verdict is not a failure for the banner: another
            // Headroom holds 6767 and its traffic still flows.
            intercept_bind_failed: self
                .intercept_bind_error
                .lock()
                .as_deref()
                .is_some_and(|e| !e.contains("served by another Headroom instance")),
            upstream_tls_interception_hint: crate::proxy_intercept::upstream_tls_interception_hint(
            )
            .map(str::to_string),
            local_connection_filter_hint: crate::proxy_intercept::local_connection_filter_hint()
                .map(str::to_string),
            environment_issues: crate::env_fault::active_issues(),
            runtime_upgrade_failure: self.runtime_upgrade_failure(),
            rtk: RtkRuntimeStatus {
                installed: rtk_installed,
                enabled: !is_rtk_disabled(),
                version: rtk_version,
                path_configured: rtk_path_configured,
                hook_configured: rtk_hook_configured,
                total_commands: rtk_gain_summary.as_ref().map(|stats| stats.total_commands),
                total_saved: rtk_gain_summary.as_ref().map(|stats| stats.total_saved),
                avg_savings_pct: rtk_gain_summary.as_ref().map(|stats| stats.avg_savings_pct),
            },
        }
    }

    pub fn set_runtime_paused(&self, paused: bool) {
        let mut runtime_paused = self.runtime_paused.lock();
        *runtime_paused = paused;
        drop(runtime_paused);
        self.invalidate_runtime_status_cache();
    }

    pub fn runtime_is_paused(&self) -> bool {
        *self.runtime_paused.lock()
    }

    /// True while the intercept's bind loop is still failing, i.e. 6767 is not
    /// ours right now. Every client is hard-configured to that port, so this
    /// means nothing CAN route through Headroom whatever the clients' configs
    /// say -- which is why the unrouted-client detector and the transformations
    /// feed canary both stand down on it instead of filing a second, blinder
    /// issue for the same machine (RUST-EQ, RUST-DT).
    pub fn intercept_bind_failed(&self) -> bool {
        self.intercept_bind_error.lock().is_some()
    }

    pub fn set_runtime_auto_paused(&self, auto_paused: bool) {
        self.runtime_auto_paused
            .store(auto_paused, std::sync::atomic::Ordering::Release);
        self.invalidate_runtime_status_cache();
    }

    pub fn runtime_is_auto_paused(&self) -> bool {
        self.runtime_auto_paused
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_runtime_starting(&self, starting: bool) {
        let mut runtime_starting = self.runtime_starting.lock();
        *runtime_starting = starting;
        drop(runtime_starting);
        self.invalidate_runtime_status_cache();
    }

    /// Drops the cached `RuntimeStatus` so the next call recomputes. Wired
    /// into every path that mutates visible runtime state (pause, resume,
    /// starting, upgrade phase) so user-initiated changes show up on the
    /// tray icon and settings UI within one tray-updater tick instead of
    /// waiting out the 2s TTL.
    pub fn invalidate_runtime_status_cache(&self) {
        *self.cached_runtime_status.lock() = None;
    }

    pub fn runtime_is_starting(&self) -> bool {
        *self.runtime_starting.lock()
    }

    pub fn resume_runtime(&self) -> Result<()> {
        self.set_runtime_paused(false);
        // Any successful resume clears the auto-pause flag so the self-heal
        // loop stops retrying and the banner drops the "stopped unexpectedly"
        // framing.
        self.set_runtime_auto_paused(false);
        // User explicitly resuming = "go back to optimizing." Clear bypass
        // so `ensure_headroom_running` doesn't short-circuit on the bypass
        // check (state.rs ~2247). If pricing still says we're gated, the
        // next pricing poll will re-set bypass; if not, Python comes up
        // and traffic flows through optimization again.
        self.proxy_bypass
            .store(false, std::sync::atomic::Ordering::Release);
        self.claude_only_bypass
            .store(false, std::sync::atomic::Ordering::Release);
        self.ensure_headroom_running()
    }

    /// Ask the backend to dump all Python thread stacks into its own log
    /// (SIGUSR1 handler registered by the desktop-injected sitecustomize.py),
    /// then give it a moment to flush. Called by the watchdog right before a
    /// wedge force-kill so a silent hang leaves evidence of where the event
    /// loop was stuck. Blocking sleep is fine: only the watchdog thread calls
    /// this, once per down episode.
    pub fn dump_backend_stacks(&self) {
        // No SIGUSR1 on Windows: the call did nothing there and still cost
        // the watchdog a 1.5s sleep per wedge.
        if !cfg!(unix) {
            return;
        }
        let Some(pid) = self.headroom_process.lock().as_ref().map(|c| c.id()) else {
            return;
        };
        let _ = crate::proc::command("/bin/kill")
            .arg("-USR1")
            .arg(pid.to_string())
            .status();
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }

    /// A pool timeout is a reason to stop the backend we observed, provided
    /// another lifecycle transition has not already taken over.
    pub(crate) fn stop_headroom_for_pool_wedge(&self, observed_pid: Option<u32>) -> bool {
        let Some(_lifecycle_guard) = self.lifecycle_lock.try_lock() else {
            return false;
        };
        use std::sync::atomic::Ordering::Acquire;
        if crate::SHUTTING_DOWN.load(Acquire)
            || self.runtime_is_paused()
            || self.runtime_is_starting()
            || self.runtime_upgrade_in_progress()
            || self.upgrade_install_blocks_spawn()
            || self.proxy_bypass.load(Acquire)
            || self.headroom_process.lock().as_ref().map(Child::id) != observed_pid
        {
            return false;
        }
        self.stop_headroom_inner(true);
        true
    }

    #[track_caller]
    pub fn stop_headroom(&self) {
        if *self.runtime_upgrade_in_progress.lock() {
            *self.stop_during_validation.lock() = Some(std::panic::Location::caller());
        }
        // `ensure_headroom_running` holds this lock across a blocking backend
        // start, so a launch racing this stop can hold it for the length of that
        // spawn. Quit must not wait on it: `restart_app` calls us before it can
        // post the exit request, so a lock held here leaves the app alive with
        // its window stuck on "Restarting..." and no relaunch - and it is the
        // only unbounded wait on that path (the child wait below is capped at
        // 2s, the analytics flush at 3s). Stop unguarded rather than never: the
        // caller has already set SHUTTING_DOWN, and the pkill sweep at the end
        // reaps whatever a racing spawn manages to leave behind.
        let _lifecycle_guard = self
            .lifecycle_lock
            .try_lock_for(STOP_LIFECYCLE_LOCK_TIMEOUT)
            .or_else(|| {
                log::warn!(
                    "stop_headroom: lifecycle lock still held after {}s; stopping without it",
                    STOP_LIFECYCLE_LOCK_TIMEOUT.as_secs()
                );
                None
            });
        self.stop_headroom_inner(_lifecycle_guard.is_some());
    }

    fn stop_headroom_inner(&self, lock_held: bool) {
        // Without the lock, another lifecycle transition in THIS app is mid-
        // spawn, and its child is exactly what the sweep below would match:
        // it has our pid as parent and has not bound the port yet. Reap only
        // true orphans in that case (see kill_processes_by_command_pattern).
        // Except on the way out: the spawn's own teardown runs only once the
        // child binds its port, after this process is gone, so a quit or an
        // update restart during a backend boot left that child running. The
        // next instance adopted it as a healthy backend and served the old
        // version's sitecustomize until its next restart (0.9.28-rc.6 ran
        // rc.5's backend without the keepalive vendor).
        // ponytail: a child spawned after this sweep (the spawn loop's next
        // variant) still escapes; it has ~100ms before exit to get there. A
        // SHUTTING_DOWN bail before `command.spawn()` closes it, once start
        // failures during quit stop reporting to Sentry.
        let reap_own_children =
            lock_held || crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::Acquire);
        // `starting` belongs to the transition holding the lifecycle lock. An
        // unguarded stop clearing it mid-spawn told the watchdog the runtime
        // should be up, so 15s later it hung-killed the spawn it should have
        // been waiting for (RUST-CD: three stops in 12s, then 0xffffffff).
        if lock_held {
            self.set_runtime_starting(false);
        }
        let mut process = self.headroom_process.lock();

        if let Some(mut child) = process.take() {
            let pid = child.id() as i32;
            terminate_process_tree(pid, false);
            // Bounded wait: a backend that ignores SIGTERM (mid-request, stuck
            // shutdown) must not block this caller forever. stop_headroom runs
            // on the UI thread during restart_app, so an unbounded child.wait()
            // freezes the app ("not responding"). Give it ~2s, then SIGKILL the
            // process group and reap.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            terminate_process_tree(pid, true);
                            // The group kill only reaches the child if the child
                            // is actually in that group, and `child.wait()` is
                            // unbounded when it isn't: rc15 sat here for the
                            // eight seconds between its logged -KILL and the
                            // relauncher force-killing the app. Signal the pid we
                            // hold a handle to as well - the kernel cannot recycle
                            // it before we reap, so this one always lands.
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }

        // Also clean up detached/orphaned Headroom-managed headroom proxies
        // so quitting the UI cannot leave the background listener behind.
        // We deliberately drop the port number from the match pattern: the
        // proxy may have fallen back to 6769..=6790 if 6768 was foreign-held,
        // and the python module path / entrypoint subcommand is unique enough
        // to identify our proxies regardless of port.
        let managed_python = self.tool_manager.managed_python();
        let headroom_entrypoint = self.tool_manager.headroom_entrypoint();
        for (exe, args_pattern) in backend_command_patterns(&managed_python, &headroom_entrypoint) {
            log::info!(
                "stop_headroom: pkill -f {:?}",
                format!("{} {args_pattern}", exe.display())
            );
            if let Err(err) = kill_processes_by_command_pattern(
                exe,
                args_pattern,
                SweepParents::Orphans {
                    own_children: reap_own_children,
                },
            ) {
                // `:#` prints the whole context chain: a spawn failure's io
                // error (RUST-6H's 0.9.5 wave) is invisible without it.
                let detail = format!("{err:#}");
                log::warn!("failed to clean detached headroom proxy processes: {detail}");
                // The CIM query is the same for every pattern, so once it
                // throws the remaining patterns only file the same verdict
                // again. One capture per stop under a fixed fingerprint: the
                // bridged warn carried each pattern's exe and args, so one
                // host's one broken WMI opened RUST-9A, FH, FJ and FK at once
                // (the bridge now drops that twin).
                // ponytail: no Get-Process fallback -- Windows PowerShell 5.1
                // exposes no parent pid outside CIM/WMI, and a sweep that
                // cannot check the parent would kill a relaunching instance's
                // proxy (RUST-CA/CB). The next launch's reclaim_orphan_proxy
                // reaps by port instead.
                if detail.contains("could not enumerate processes") {
                    sentry::with_scope(
                        |scope| {
                            scope.set_fingerprint(Some(&["proxy_sweep_enumeration_failed"]));
                        },
                        || {
                            sentry::capture_message(
                                "stop_headroom: powershell could not enumerate processes (Win32_Process query failed); sweep skipped",
                                sentry::Level::Warning,
                            );
                        },
                    );
                    break;
                }
                // A wedged WMI wedges every pattern's query alike: stop after
                // the first timeout instead of paying it once per pattern on
                // the quit path.
                if detail.contains("powershell sweep timed out") {
                    sentry::with_scope(
                        |scope| {
                            scope.set_fingerprint(Some(&["proxy_sweep_timed_out"]));
                        },
                        || {
                            sentry::capture_message(
                                "stop_headroom: powershell process sweep timed out; sweep skipped",
                                sentry::Level::Warning,
                            );
                        },
                    );
                    break;
                }
                // powershell.exe refused to start (RUST-PX/PY/PZ, os error 5):
                // every pattern fails the same way. Not reported, see
                // logging::skip_sentry.
                if detail.contains("running powershell kill") {
                    break;
                }
            }
        }
        #[cfg(unix)]
        reap_orphaned_multiprocessing_helpers(&managed_python);
        log::info!("stop_headroom: done");
    }

    /// One-shot, best-effort prefetch of the Kompress ML model on a fresh
    /// install. Blocks (run on a background thread) — downloads the ~260MB
    /// model the proxy would otherwise fetch lazily on first request, so a new
    /// user has ML compression ready before any traffic and never sees a
    /// lingering "Kompress disabled" banner.
    ///
    /// Skips immediately (no work) when: already attempted this launch, the
    /// runtime isn't installed/reachable, the `[ml]` extras aren't installed,
    /// the model is already cached, or Kompress already reports enabled.
    ///
    /// On a successful download, if the proxy has been idle (no recent
    /// proxy-log activity) it does one graceful restart so startup eager-load
    /// re-reports `Kompress: ENABLED`. If the proxy is actively serving, it
    /// skips the restart — `headroom_kompress_enabled` detects the lazy-load
    /// marker on the next request instead, so the status still flips on its own.
    pub fn maybe_prefetch_kompress(&self) {
        // One-shot guard: claim the attempt; bail if another call already did.
        if self
            .kompress_prefetch_attempted
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }

        if !self.tool_manager.python_runtime_installed() || !is_headroom_proxy_reachable() {
            return;
        }
        // Only meaningful when the ML extras are present but the model isn't
        // loaded yet. If ml isn't installed, prefetch can't help; if Kompress
        // already reports enabled, there's nothing to do.
        if self.tool_manager.headroom_ml_installed() != Some(true) {
            return;
        }
        if self.tool_manager.kompress_model_cached()
            || self.tool_manager.headroom_kompress_enabled() == Some(true)
        {
            return;
        }

        log::info!("kompress prefetch: downloading model on fresh install");
        match self.tool_manager.prefetch_kompress_model() {
            Ok(crate::tool_manager::KompressPrefetchOutcome::Downloaded) => {}
            Ok(crate::tool_manager::KompressPrefetchOutcome::Failed { cause }) => {
                // Explicit per-category fingerprint: message-based grouping
                // lumped every cause (network blip, ModuleNotFoundError, disk
                // full) into one grab-bag issue (RUST-3C/RUST-45), so resolving
                // one shape regressed when a sibling reappeared. The log::warn
                // is local-only (skip_sentry rule) to avoid double-reporting.
                let category = cause
                    .strip_prefix('[')
                    .and_then(|rest| rest.split_once(']'))
                    .map(|(cat, _)| cat)
                    .unwrap_or("other");
                sentry::with_scope(
                    |scope| {
                        scope.set_fingerprint(Some(&["kompress-prefetch-download", category]));
                    },
                    || {
                        sentry::capture_message(
                            &format!("kompress prefetch download error: {cause}"),
                            sentry::Level::Warning,
                        );
                    },
                );
                log::warn!("kompress prefetch download error: {cause}");
                return;
            }
            Err(err) => {
                log::warn!("kompress prefetch failed: {err:#}");
                return;
            }
        }
        log::info!("kompress prefetch: model cached");

        // Invalidate the runtime-status cache so the freshly-cached state is
        // reflected on the next poll regardless of the restart decision.
        *self.cached_runtime_status.lock() = None;

        // Surface "enabled" proactively only when safe: a restart drops any
        // in-flight request, so we require the proxy to be idle first.
        if self.runtime_is_paused() || self.runtime_is_starting() {
            return;
        }
        // Onboarding in progress: the launcher's "test your setup" step passes
        // the idle heuristic (no traffic yet), but a restart here takes the
        // backend down for the model-load boot exactly when the user sends
        // their first test prompt. Lazy-load detection covers enablement.
        // Must be the pure completion flag: `setup_wizard_satisfied()` flips
        // true mid-onboarding via its legacy heuristic (launch_count > 1 +
        // clients configured) the moment the client-setup step writes configs
        // — exactly the state during the test step. Legacy installs that
        // never ran the wizard keep the flag false forever; for them the
        // restart stays deferred and Kompress enables via lazy-load instead.
        if !self.setup_wizard_complete() {
            log::info!(
                "kompress prefetch: onboarding in progress, deferring restart to lazy-load detection"
            );
            return;
        }
        let idle = newest_proxy_log_mtime(&self.tool_manager.logs_dir())
            .and_then(|mtime| std::time::SystemTime::now().duration_since(mtime).ok())
            .map(|age| age >= std::time::Duration::from_secs(20))
            .unwrap_or(true);
        if !idle {
            log::info!("kompress prefetch: proxy busy, deferring restart to lazy-load detection");
            return;
        }

        log::info!("kompress prefetch: restarting proxy to load cached model");
        self.stop_headroom();
        if let Err(err) = self.ensure_headroom_running() {
            crate::log_headroom_start_failure(
                "kompress prefetch: restart after download failed",
                &format!("{err:#}"),
            );
        }
        *self.cached_runtime_status.lock() = None;
    }

    fn pricing_allows_optimization(&self) -> bool {
        pricing::get_pricing_status(self)
            .map(|status| status.optimization_allowed)
            .unwrap_or(true)
    }

    /// Flip the bypass flag based on current pricing. Safe to call while
    /// holding `lifecycle_lock` — this never tries to acquire it. Stopping
    /// the Python proxy is `stop_python_if_gated`'s job (it does take the
    /// lock) and must be invoked separately.
    ///
    /// Does NOT touch `client-setup.json`, `~/.claude/settings.json`, or
    /// shell blocks. Those are durable user setup, not runtime state — the
    /// bypass flag alone is enough to make the Rust intercept pass traffic
    /// straight through to api.anthropic.com while Python is down.
    fn enforce_pricing_gate(&self) {
        self.enforce_pricing_status(pricing::get_pricing_status(self));
    }

    fn enforce_pricing_status(
        &self,
        status: std::result::Result<crate::models::HeadroomPricingStatus, String>,
    ) {
        use std::sync::atomic::Ordering::Release;
        match status {
            // Same guard as apply_pricing_gates: a failed account sync
            // evaluates as allowed but is no verdict.
            Ok(status) if Self::is_error_reading(&status) => {
                log::info!(
                    "enforce_pricing_gate: account sync failed; leaving gate flags untouched"
                );
            }
            Ok(status) if !status.optimization_allowed => {
                // Gated. When Codex is still enabled, use the Claude-only
                // bypass (Python stays up for Codex) instead of the full
                // bypass, so a Claude overage doesn't pause Codex. Mirrors
                // `apply_pricing_gate_status`. Python lifecycle is handled by
                // `stop_python_if_gated` / `ensure_headroom_running` — this
                // only flips the flags (lock-safe). Not debounced: this runs at
                // launch and before a spawn, where it keeps a gated user from
                // getting a free poll interval of optimization per relaunch.
                let keep_alive = crate::client_adapters::any_gate_exempt_client_enabled();
                if !self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire)
                    && !self
                        .claude_only_bypass
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    log::info!(
                        "enforce_pricing_gate: entering {} bypass (gate_reason={:?})",
                        if keep_alive { "claude-only" } else { "full" },
                        status.gate_reason
                    );
                }
                if keep_alive {
                    self.claude_only_bypass.store(true, Release);
                    self.proxy_bypass.store(false, Release);
                } else {
                    self.proxy_bypass.store(true, Release);
                    self.claude_only_bypass.store(false, Release);
                }
            }
            Ok(_) => {
                self.proxy_bypass.store(false, Release);
                self.claude_only_bypass.store(false, Release);
            }
            // Leave the flags on their last known value: a pricing lookup that
            // failed is not evidence the user became gated, and flipping
            // bypass on a transient error would drop them to unoptimized
            // traffic. Deliberately fail-open, but NOT silent -- if this
            // starts failing persistently the gate freezes on whatever it last
            // decided and nothing else in the app would ever say so. warn!
            // bridges to Sentry, so a sustained outage surfaces instead of
            // looking like a healthy ungated fleet.
            Err(err) => {
                log::warn!("enforce_pricing_gate: pricing status unavailable, leaving gate flags unchanged: {err}");
            }
        }
    }

    /// Every exit of `run_upgrade_with_ui` that (re)started Python ends here.
    /// ensure_headroom_running's gate guards are suppressed while the upgrade
    /// runs so a gated user's new venv can be validated (otherwise we'd commit
    /// untested or roll back a perfectly good install) and so a failure can
    /// prove the fallback still boots. Nothing stops that Python later (the
    /// watchdog skips under bypass, the pricing poll acts only on edges), so
    /// restore the gate state here. Client-side routing is already pointed
    /// direct by whoever asserted the gate, so that Python got no traffic.
    /// Claude-only gate (Codex enabled) keeps Python up for Codex -- same
    /// carve-out as stop_python_if_gated / ensure_headroom_running (RUST-53);
    /// without it every upgrade bounces the backend for gated Codex users
    /// (stop here, watchdog respawn ~5-10s later).
    /// Acquires `lifecycle_lock`, so callers MUST NOT already hold it.
    fn stop_python_if_any_gate(&self) {
        let gate_wants_python_down = self.proxy_bypass.load(std::sync::atomic::Ordering::Acquire)
            || (!self.pricing_allows_optimization()
                && !crate::client_adapters::any_gate_exempt_client_enabled())
            || self.runtime_is_paused();
        if gate_wants_python_down {
            log::info!(
                "run_upgrade_with_ui: stopping the upgrade's Python because a gate is active"
            );
            self.stop_headroom();
        }
    }

    /// Stop the Python proxy when pricing currently disallows optimization.
    /// Acquires `lifecycle_lock`, so callers MUST NOT already hold it.
    fn stop_python_if_gated(&self) {
        // Only tear Python down on a FULL bypass. When Codex is enabled the gate
        // is Claude-only and Python must stay up to keep optimizing Codex.
        if !self.pricing_allows_optimization()
            && !crate::client_adapters::any_gate_exempt_client_enabled()
        {
            self.stop_headroom();
        }
    }

    /// Reconcile the runtime against a freshly evaluated pricing status.
    /// Detects gated→ungated and ungated→gated transitions and runs the
    /// matching side-effects (start/stop the Python proxy, flip the bypass
    /// flag). Idempotent on no-op cases — safe to call from every pricing
    /// poll.
    ///
    /// The ungated→gated transition is debounced: the bypass flip only
    /// fires once `optimization_allowed=false` has been observed on readings
    /// `PRICING_GATE_DEBOUNCE_MIN_SPAN` apart. The gated→ungated
    /// direction has no debounce — recovery should be immediate.
    ///
    /// Acquires `lifecycle_lock` (via `stop_headroom` / `ensure_headroom_running`),
    /// so callers MUST NOT already hold it.
    /// `codex_keep_alive` tells the gate that Codex is still enabled and
    /// entitled, so a Claude overage must not pause Codex optimization. When
    /// set, a tripped Claude gate enters `claude_only_bypass` (Python stays up,
    /// only Claude traffic forwards direct) instead of the full `proxy_bypass`
    /// (Python torn down, everything direct). Computed at the call site via
    /// `client_adapters::is_codex_enabled()` so this method stays pure for tests.
    /// True for a poll that carries no verdict: signed in, but the account
    /// sync failed and there is no account to evaluate. The evaluator keeps
    /// optimization enabled on that reading so a blip never pauses a paying
    /// user, which also meant every blip LIFTED an active gate (exit ->
    /// Python restart -> up to two poll intervals optimized before the
    /// re-gate debounce). Measured 2026-09-08: 25 of 163 lapsed trials with
    /// the app alive kept saving after the wall. An error reading must leave
    /// the flags exactly where they are.
    pub fn is_error_reading(status: &crate::models::HeadroomPricingStatus) -> bool {
        status.authenticated && status.account.is_none() && status.account_sync_error.is_some()
    }

    /// Reconcile both gates with one evaluated status. The single entry
    /// point for every trigger (frontend poll, deep link, sign-in, the
    /// background pricing loop), so the error-reading guard cannot be
    /// skipped by a caller.
    pub fn apply_pricing_gates(&self, status: &crate::models::HeadroomPricingStatus) {
        if Self::is_error_reading(status) {
            log::info!("pricing_gate: account sync failed; leaving gate flags untouched");
            return;
        }
        self.apply_pricing_gate_status(
            status,
            crate::client_adapters::any_gate_exempt_client_enabled(),
        );
        self.apply_codex_pricing_gate_status(status.codex.as_ref());
    }

    pub fn apply_pricing_gate_status(
        &self,
        status: &crate::models::HeadroomPricingStatus,
        codex_keep_alive: bool,
    ) {
        use std::sync::atomic::Ordering::Acquire;
        let was_bypassed = self.proxy_bypass.load(Acquire) || self.claude_only_bypass.load(Acquire);
        let should_bypass = !status.optimization_allowed;
        // Account wall (trial ended / sign-in required) vs plan-usage metering:
        // only the wall is shared with OpenCode and Grok.
        let account_wall = should_bypass
            && matches!(
                status.gate_reason,
                Some(
                    crate::models::PricingGateReason::TrialEnded
                        | crate::models::PricingGateReason::SignInRequired
                )
            );

        if should_bypass {
            if !was_bypassed {
                // Debounce the ungated → gated transition.
                if !gated_reading_confirms(&self.pricing_gate_first_gated_at, "pricing_gate") {
                    return;
                }
                log::info!(
                    "pricing_gate: entering {} bypass (gate_reason={:?}, account_wall={account_wall})",
                    if codex_keep_alive { "claude-only" } else { "full" },
                    status.gate_reason
                );
            }
            // Enter (or re-sync) the Claude gate. Idempotent: the swap guards
            // below only fire stop_headroom/ensure_headroom_running on a real
            // mode transition, so calling this on every gated poll is cheap and
            // also flips us between full and Claude-only bypass if Codex's
            // enable state changed while already gated.
            self.enter_claude_gate(codex_keep_alive);
            crate::proxy_intercept::set_account_gate(account_wall);
            crate::claude_statusline::set_paused(Some(crate::claude_statusline::paused_notice(
                status.gate_reason.as_ref(),
            )));
        } else {
            // Any ungated reading clears the debounce window so a later
            // gated reading starts it over.
            *self.pricing_gate_first_gated_at.lock() = None;
            crate::proxy_intercept::set_account_gate(false);
            crate::claude_statusline::set_paused(None);
            if was_bypassed {
                log::info!("pricing_gate: leaving bypass (optimization allowed)");
                self.exit_claude_gate();
            }
        }
    }

    /// Fire-and-forget weekly-limit reporting to headroom-web on the rising edge
    /// of each condition. The server emails free-plan users, ignores subscribers,
    /// and throttles to ~one per weekly window; the per-session latches here just
    /// avoid re-posting on every 60s poll while the condition holds.
    pub fn report_weekly_limit_transitions(&self, status: &crate::models::HeadroomPricingStatus) {
        use std::sync::atomic::Ordering::Relaxed;
        match crate::pricing::weekly_limit_signal(status) {
            Some(nudge) if nudge.status == "reached" => {
                if !self.weekly_limit_reached_reported.swap(true, Relaxed) {
                    crate::pricing::report_weekly_limit(nudge.status, nudge.cap_percent);
                }
            }
            Some(nudge) if nudge.status == "approaching" => {
                if !self.weekly_limit_approaching_reported.swap(true, Relaxed) {
                    crate::pricing::report_weekly_limit(nudge.status, nudge.cap_percent);
                }
            }
            _ => {
                self.weekly_limit_reached_reported.store(false, Relaxed);
                self.weekly_limit_approaching_reported.store(false, Relaxed);
            }
        }
    }

    /// Apply the gated state. `codex_keep_alive=false` → full bypass: tear Python
    /// down and forward everything direct. `true` → Claude-only bypass: keep
    /// Python up for Codex, forward only Claude traffic direct. Idempotent.
    fn enter_claude_gate(&self, codex_keep_alive: bool) {
        use std::sync::atomic::Ordering::{AcqRel, Release};
        if codex_keep_alive {
            self.claude_only_bypass.store(true, Release);
            // If we had fully torn Python down before Codex became eligible,
            // bring it back so Codex keeps getting optimized.
            if self.proxy_bypass.swap(false, AcqRel) {
                if let Err(err) = self.ensure_headroom_running() {
                    // Local only: the capture below is the Sentry path, and a bridged
                    // warn filed the same failure twice (RUST-WA beside RUST-6J).
                    log::info!("enter_claude_gate: ensure_headroom_running failed: {err:#}");
                    crate::capture_headroom_start_failure("enter_claude_gate", &err);
                }
            }
        } else {
            self.claude_only_bypass.store(false, Release);
            // Flip bypass FIRST so the intercept passes new requests straight
            // through while we tear Python down — otherwise there's a window
            // where 6767 → 6768 connect fails and Claude Code sees 502.
            if !self.proxy_bypass.swap(true, AcqRel) {
                self.stop_headroom();
            }
        }
    }

    /// Transition: gated → ungated (user upgraded, or weekly usage rolled over).
    /// Clear both bypass flags and, if Python was torn down, bring it back. No
    /// client_setups restore needed — gating never tore them down.
    fn exit_claude_gate(&self) {
        use std::sync::atomic::Ordering::{AcqRel, Release};
        self.claude_only_bypass.store(false, Release);
        if self.proxy_bypass.swap(false, AcqRel) {
            if let Err(err) = self.ensure_headroom_running() {
                // Local only, as in enter_claude_gate (RUST-WA).
                log::info!("exit_claude_gate: ensure_headroom_running failed: {err:#}");
                crate::capture_headroom_start_failure("exit_claude_gate", &err);
            }
        }
    }

    pub fn codex_plan_tier(&self) -> crate::models::CodexPlanTier {
        (*self.codex_plan_tier.lock()).unwrap_or(crate::models::CodexPlanTier::Unknown)
    }

    /// TTL-cached Codex identity profile, the Codex analog of
    /// `cached_claude_profile`. Reads `$CODEX_HOME/auth.json` at most once per TTL.
    /// `None` when nothing is known yet (no auth.json and no live capture).
    pub fn cached_codex_profile(&self) -> Option<CodexAccountProfile> {
        const TTL: Duration = Duration::from_secs(300);
        {
            let cache = self.cached_codex_profile.lock();
            if let Some((profile, at)) = &*cache {
                if at.elapsed() < TTL {
                    return profile.clone();
                }
            }
        }
        let profile = pricing::detect_codex_profile(self);
        *self.cached_codex_profile.lock() = Some((profile.clone(), Instant::now()));
        profile
    }

    /// Codex-only parallel to `apply_pricing_gate_status`. Flips `codex_bypass`
    /// from the Codex gate's `optimization_allowed`, debounced the same way.
    /// Unlike the Claude gate this NEVER stops the Python backend — enforcement
    /// is per-request in the intercept (OpenAI-path traffic forwards direct),
    /// so a Codex overage can't pause Claude optimization for a mixed user.
    pub fn apply_codex_pricing_gate_status(&self, codex: Option<&crate::models::CodexUsage>) {
        let was_bypassed = self.codex_bypass.load(std::sync::atomic::Ordering::Acquire);
        // `None` is no gate verdict, which allows: Codex disabled, or Ungated/
        // Metered with no snapshot yet (a hard block always carries a reading,
        // and error polls never get here, see `is_error_reading`). Keeping the
        // flag left a user who paid after a trial-ended block on API-key Codex,
        // which never yields a snapshot, bypassed until relaunch.
        let should_bypass = codex.is_some_and(|codex| !codex.optimization_allowed);

        if should_bypass {
            if was_bypassed {
                return;
            }
            if !gated_reading_confirms(&self.codex_gate_first_gated_at, "codex_gate") {
                return;
            }
            log::info!(
                "codex_gate: entering bypass (gate_reason={:?})",
                codex.and_then(|codex| codex.gate_reason.as_ref())
            );
            self.codex_bypass
                .store(true, std::sync::atomic::Ordering::Release);
        } else {
            *self.codex_gate_first_gated_at.lock() = None;
            if was_bypassed {
                log::info!("codex_gate: leaving bypass (optimization allowed)");
                self.codex_bypass
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
    }

    /// Test hook: pretend the pending debounce windows opened long enough ago
    /// for the next gated reading to confirm them.
    #[cfg(test)]
    fn age_gate_debounce(&self) {
        for first in [
            &self.pricing_gate_first_gated_at,
            &self.codex_gate_first_gated_at,
        ] {
            if let Some(at) = first.lock().as_mut() {
                *at -= PRICING_GATE_DEBOUNCE_MIN_SPAN;
            }
        }
    }
}

/// How far apart the first and the confirming gated reading must be before
/// the gate flips on. It counts time, not calls: every trigger (frontend
/// poll, deep link, sign-in, the background loop) evaluates the same cached
/// status, so two of them milliseconds apart are one observation, and a call
/// counter let that pair flip the gate on a single reading. At or under the
/// 60s focused poll, so a real gate still engages on the second poll; the
/// blurred (600s) cadence and the background loop are slower anyway.
const PRICING_GATE_DEBOUNCE_MIN_SPAN: Duration = Duration::from_secs(45);

/// Debounce step for one gated reading taken while its gate is off. True once
/// a gated reading lands `PRICING_GATE_DEBOUNCE_MIN_SPAN` after the first one
/// (the window then resets, so a gate cleared behind our back re-debounces);
/// callers clear `first_gated_at` on every ungated reading.
fn gated_reading_confirms(first_gated_at: &Mutex<Option<Instant>>, gate: &str) -> bool {
    let mut first = first_gated_at.lock();
    match *first {
        None => {
            *first = Some(Instant::now());
            log::info!("{gate}: gated reading 1/2 - debouncing before bypass flip");
            false
        }
        Some(at) if at.elapsed() < PRICING_GATE_DEBOUNCE_MIN_SPAN => false,
        Some(_) => {
            *first = None;
            true
        }
    }
}

pub(crate) fn current_platform() -> &'static str {
    std::env::consts::OS
}

pub(crate) fn current_platform_support_tier() -> &'static str {
    support_tier_for_platform(current_platform())
}

pub(crate) fn support_tier_for_platform(os: &str) -> &'static str {
    match os {
        "linux" => "experimental",
        _ => "stable",
    }
}

/// Platform kill switch for Headroom Learn. Linux was gated here through
/// 0.8.4-rc.4; Learn is the same Python backend on every platform, so nothing
/// is gated now. Return a message here to disable Learn on a platform again.
pub(crate) fn headroom_learn_platform_message() -> Option<String> {
    None
}

impl Drop for AppState {
    fn drop(&mut self) {
        let mut process = self.headroom_process.lock();
        if let Some(mut child) = process.take() {
            let pid = child.id() as i32;
            terminate_process_tree(pid, false);
            // Bounded like stop_headroom: an unbounded wait on a child that
            // ignores the stop hung teardown forever.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while matches!(child.try_wait(), Ok(None)) {
                if std::time::Instant::now() >= deadline {
                    terminate_process_tree(pid, true);
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn user_home_dir() -> PathBuf {
    crate::client_adapters::home_dir()
}

fn claude_projects_dir() -> PathBuf {
    user_home_dir().join(".claude").join("projects")
}

#[derive(Debug, Default)]
struct ClaudeProjectScan {
    last_worked_at: Option<std::time::SystemTime>,
    session_files: Vec<PathBuf>,
    seen_session_files: HashSet<PathBuf>,
}

impl ClaudeProjectScan {
    fn add_session_files(&mut self, session_files: Vec<PathBuf>) {
        for session_file in session_files {
            let dedupe_key = canonical_session_file_path(&session_file);
            if self.seen_session_files.insert(dedupe_key) {
                self.session_files.push(session_file);
            }
        }
    }
}

fn build_claude_code_project(
    tool_manager: &ToolManager,
    project_path: String,
    scan: ClaudeProjectScan,
) -> Option<ClaudeCodeProject> {
    let last_worked_at: chrono::DateTime<Utc> = scan.last_worked_at?.into();
    let session_count = scan.session_files.len();
    let mut hasher = Sha256::new();
    hasher.update(project_path.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    let id = digest[..12].to_string();
    let display_name = Path::new(&project_path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.to_string())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| project_path.clone());

    let learn_summary = tool_manager.headroom_learn_project_summary(&project_path);
    let last_learn_ran_at = learn_summary.last_run_at;
    let has_persisted_learnings = learn_summary.has_persisted_learnings;
    let last_learn_pattern_count = learn_summary.pattern_count;
    let learn_time = last_learn_ran_at
        .as_ref()
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|ts| ts.with_timezone(&Utc));
    // Local days, not UTC: both counters are user-facing ("sessions today" ranks
    // the Home screen's most-active project, "active days" drives the Train
    // nudge), and a UTC bucket resets them mid-afternoon for US users. See the
    // Persistence Rules in CLAUDE.md.
    let today = crate::storage::user_day(Utc::now());
    let mut days_since_learn: HashSet<chrono::NaiveDate> = HashSet::new();
    let mut sessions_today: usize = 0;
    for file in &scan.session_files {
        let Ok(meta) = std::fs::metadata(file) else {
            continue;
        };
        let Ok(m) = meta.modified() else {
            continue;
        };
        let t: chrono::DateTime<Utc> = m.into();
        if crate::storage::user_day(t) == today {
            sessions_today += 1;
        }
        if let Some(learn_time) = learn_time {
            if t > learn_time {
                days_since_learn.insert(crate::storage::user_day(t));
            }
        }
    }
    let active_days_since_last_learn = if learn_time.is_some() {
        days_since_learn.len()
    } else {
        0
    };

    Some(ClaudeCodeProject {
        id,
        project_path,
        display_name,
        last_worked_at: last_worked_at.to_rfc3339(),
        session_count,
        sessions_today,
        last_learn_ran_at,
        has_persisted_learnings,
        active_days_since_last_learn,
        last_learn_pattern_count,
    })
}

fn list_session_jsonl_files(project_dir: &Path) -> Vec<PathBuf> {
    let mut files = std::fs::read_dir(project_dir)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(|entry| entry.ok()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    // Cached: each mtime is read once. sort_by_key re-reads the key on every
    // comparison, and these are live transcripts, appended to (or briefly
    // locked, on Windows) mid-sort, so one file could compare both older and
    // newer than another and the sort panicked "does not correctly implement
    // a total order" (RUST-P3).
    files.sort_by_cached_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    });
    files
}

/// Claude Code's own setting to wait out a usage limit and resume the task.
fn claude_auto_continue_on() -> bool {
    // Claude Code reads the setting as `?? true` (2.1.303): absent is on.
    std::fs::read(user_home_dir().join(".claude").join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_none_or(|settings| settings["autoContinueAtUsageLimit"] != Value::Bool(false))
}

/// Each project's median token count before the first prompt, as (folder
/// name, median), over its newest interactive Claude Code sessions of the last
/// 7 days, when it has at least 5. Reads each session's first usage line;
/// never content.
fn startup_medians(now: std::time::SystemTime) -> Vec<(String, u64)> {
    const RECENT: Duration = Duration::from_secs(7 * 24 * 3600);
    let Some(cutoff) = now.checked_sub(RECENT) else {
        return Vec::new();
    };
    let Ok(dirs) = std::fs::read_dir(claude_projects_dir()) else {
        return Vec::new();
    };
    dirs.flatten()
        .filter_map(|dir| project_startup_median(&dir.path(), cutoff))
        .collect()
}

/// `startup_medians` for one project folder of `~/.claude/projects`.
fn project_startup_median(dir: &Path, cutoff: std::time::SystemTime) -> Option<(String, u64)> {
    let recent: Vec<PathBuf> = list_session_jsonl_files(dir)
        .into_iter()
        .filter(|file| {
            std::fs::metadata(file)
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified >= cutoff)
        })
        .collect();
    // Oldest first, so the newest ten interactive ones. Headless runs drop out
    // before the cap: a project whose newest ten were `claude -p` was never
    // measured.
    // shortcut: tries the newest 100 sessions, raise it if automation outruns that.
    let starts: Vec<(String, u64)> = recent
        .iter()
        .rev()
        .take(100)
        .filter_map(|file| session_start_tokens(file))
        .take(10)
        .collect();
    if starts.len() < 5 {
        return None;
    }
    let mut tokens: Vec<u64> = starts.iter().map(|(_, tokens)| *tokens).collect();
    tokens.sort_unstable();
    let name = Path::new(&starts[0].0)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&starts[0].0)
        .to_string();
    Some((name, tokens[tokens.len() / 2]))
}

/// (cwd, prompt tokens) of a session's first main-thread reply: what Claude
/// Code loads before work starts, plus the first prompt (the median absorbs a
/// long one). None for headless runs (`claude -p`, the SDK, Headroom's own
/// learn scans), which are not the user's sessions.
fn session_start_tokens(path: &Path) -> Option<(String, u64)> {
    use std::io::{BufRead, BufReader, Read};
    let reader = BufReader::new(std::fs::File::open(path).ok()?.take(4 * 1024 * 1024));
    for line in reader.split(b'\n').take(400) {
        let line = line.ok()?;
        const NEEDLE: &[u8] = b"\"usage\"";
        if !line.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
            continue;
        }
        let Ok(entry) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if entry["type"] != "assistant" || entry["isSidechain"] == Value::Bool(true) {
            continue;
        }
        if entry["entrypoint"]
            .as_str()
            .is_none_or(|e| e.starts_with("sdk"))
        {
            return None;
        }
        let usage = &entry["message"]["usage"];
        let tokens = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|field| usage[field].as_u64())
        .sum::<u64>();
        return (tokens > 0).then(|| {
            (
                entry["cwd"].as_str().unwrap_or_default().to_string(),
                tokens,
            )
        });
    }
    None
}

/// On Windows, `std::fs::canonicalize` returns extended-length paths
/// (`\\?\C:\...`). This string leaves the app as `headroom learn --project
/// <path>`, where the pinned Python CLI matches it against transcript `cwd`
/// values by literal `Path` equality -- the prefix made every match fail, so
/// learn runs completed in half a second with "No project data found" and
/// exit 0 (observed on the 0.9.1-rc.4 Windows smoke). Strip it back to the
/// plain form; no-op on Unix, where the prefix never occurs.
fn strip_extended_length_prefix(path: String) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path
    }
}

/// The main checkout of the linked git worktree `path` sits in, or None for
/// anything else. Claude Code files every worktree's sessions under its own
/// `~/.claude/projects` folder, but a worktree (a Conductor workspace,
/// `.claude/worktrees/*`) is ephemeral: its learnings belong to the repo. The
/// sitecustomize learn worktree-merge vendor resolves the same root for
/// `headroom learn`, so a Train run on the repo scans every worktree's sessions.
fn main_worktree_root(path: &Path) -> Option<PathBuf> {
    let dir = path.ancestors().find(|dir| dir.join(".git").exists())?;
    // A main checkout's .git is a directory, so the read fails there.
    let text = std::fs::read_to_string(dir.join(".git")).ok()?;
    let gitdir = dir.join(text.trim().strip_prefix("gitdir:")?.trim());
    // Only a linked worktree's gitdir has `commondir` (a submodule's does not).
    let rel = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = std::fs::canonicalize(gitdir.join(rel.trim())).ok()?;
    // A bare repo has no checkout to merge into.
    if common.file_name()? != ".git" {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

fn canonical_session_file_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn extract_cwd_from_session_file(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);
    use std::io::BufRead;

    for line in reader.lines().map_while(|line| line.ok()).take(300) {
        if !line.contains("\"cwd\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(cwd) = value.get("cwd").and_then(|item| item.as_str()) {
            if !cwd.trim().is_empty() {
                return Some(cwd.to_string());
            }
        }
    }

    None
}

fn decode_project_folder_name(folder_name: &str) -> String {
    // Claude Code's folder-name convention is lossy: it maps '/' to '-' without
    // escaping existing hyphens, so paths like `/a/b-c` and `/a/b/c` produce the
    // same folder. We mirror that convention here and accept the ambiguity --
    // the primary resolver (`extract_cwd_from_session_file`) reads the real cwd
    // from session JSONL, so this fallback only runs when that fails.
    if !folder_name.starts_with('-') {
        return folder_name.to_string();
    }
    let rebuilt = format!("/{}", folder_name.trim_start_matches('-').replace('-', "/"));
    if rebuilt.trim().is_empty() {
        folder_name.to_string()
    } else {
        rebuilt
    }
}

fn project_display_name(project_path: &str) -> String {
    Path::new(project_path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.to_string())
        .unwrap_or_else(|| project_path.to_string())
}

pub fn tail_lines(text: &str, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(|line| line.to_string()).collect();
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    lines
}

/// How an explicitly configured upstream interacts with a cc-switch capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamOverrideMode {
    /// Nothing configured: the runtime default, or whatever cc-switch captures.
    #[default]
    Off,
    /// Boot with the configured upstream, but let a later cc-switch capture
    /// win. This is what the proxy does natively -- ANTHROPIC_TARGET_API_URL
    /// sets the boot default and the reconciler overwrites it at runtime.
    Fallback,
    /// The configured upstream wins, including over a cc-switch capture. The
    /// reconciler still rewrites the client's base_url back to the intercept,
    /// it just does not get to move the upstream.
    Override,
}

/// A user-configured Anthropic-compatible upstream (GLM, Kimi, DeepSeek).
///
/// The token is deliberately NOT a field here: it lives in the OS keychain and
/// `has_token` only records that one exists, so launch-profile.json never
/// carries a credential. Everything in this struct is safe to log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamOverride {
    pub mode: UpstreamOverrideMode,
    /// Normalized by `normalize_upstream_base_url`; empty when unset.
    pub base_url: String,
    pub has_token: bool,
    /// Id of the preset in `client_adapters::PROVIDER_PRESETS` this came from,
    /// or empty for a hand-entered endpoint. Only the dropdown reads it: the
    /// URL and model below are already resolved.
    pub provider: String,
    /// Model id the provider serves, written to every big `ANTHROPIC_DEFAULT_*_MODEL`
    /// slot. Empty when unset, which leaves the provider to map Claude ids.
    pub model: String,
    /// Model id written to the cheap `ANTHROPIC_DEFAULT_HAIKU_MODEL` slot. Kept
    /// as written so clearing the provider still recognises it after an app
    /// update changes the preset.
    pub small_model: String,
    /// Context window in tokens for `CLAUDE_CODE_AUTO_COMPACT_WINDOW`. Kept as
    /// a string because empty means unset; digits are validated on save.
    pub context_window: String,
    /// The user's own `~/.claude/settings.json` env values that saving a
    /// provider overwrote, put back when it is turned off. Never the token: a
    /// replaced credential waits in the keychain instead.
    pub replaced_env: BTreeMap<String, String>,
}

impl UpstreamOverride {
    /// The upstream to boot with, or None when nothing usable is configured.
    /// A mode without a URL is not an upstream, so it is treated as unset
    /// rather than booting the proxy at an empty target.
    pub fn configured_upstream(&self) -> Option<&str> {
        if self.mode == UpstreamOverrideMode::Off || self.base_url.is_empty() {
            return None;
        }
        Some(self.base_url.as_str())
    }

    /// Whether the configured upstream must survive a cc-switch capture.
    pub fn pins_upstream(&self) -> bool {
        self.mode == UpstreamOverrideMode::Override && self.configured_upstream().is_some()
    }
}

/// Accept only what can safely become `ANTHROPIC_TARGET_API_URL` and be written
/// into a user's settings.json: an absolute http(s) URL, no whitespace, no
/// trailing slash (the reconciler's loop guard compares stripped URLs, so a
/// trailing slash there would make every tick rewrite).
pub fn normalize_upstream_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter the provider's base URL.".into());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("The base URL cannot contain spaces.".into());
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("The base URL must start with http:// or https://".into());
    }
    let stripped = trimmed.trim_end_matches('/');
    let host = stripped
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
        .unwrap_or("");
    if host.is_empty() {
        return Err("That base URL has no host.".into());
    }
    Ok(stripped.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct LaunchProfile {
    launch_count: u64,
    launch_experience: LaunchExperience,
    lifetime_requests: usize,
    lifetime_estimated_savings_usd: f64,
    lifetime_estimated_tokens_saved: u64,
    #[serde(default)]
    setup_wizard_complete: bool,
    #[serde(default)]
    last_launched_app_version: Option<String>,
    #[serde(default)]
    last_runtime_upgrade_failure: Option<RuntimeUpgradeFailure>,
    /// Highest Terms-of-Service version the user has accepted. Defaults to 0
    /// for profiles written before this field existed, so existing users are
    /// re-prompted by the acceptance gate when `REQUIRED_TERMS_VERSION` > 0.
    #[serde(default)]
    accepted_terms_version: u32,
    /// User-configured Anthropic-compatible upstream. Off/empty for everyone
    /// who has not set one, which is the pre-existing behaviour.
    #[serde(default)]
    upstream_override: UpstreamOverride,
    /// One-shot: the "setup finished but no traffic ever" recovery
    /// notification has fired. Persisted so it can never nag twice.
    #[serde(default)]
    onboarding_recovery_notified: bool,
    /// One-shot: the first-savings celebration notification has fired.
    /// Persisted because lifetime savings derive from retained per-day buckets
    /// and can fall back to zero after long inactivity — without this a
    /// returning user could be re-congratulated on "first" savings.
    #[serde(default)]
    first_savings_notified: bool,
    /// One-shot: the evidence-based "coding around Headroom" nudge has fired
    /// (Claude Code sessions grew during a run that forwarded nothing).
    #[serde(default)]
    unrouted_usage_notified: bool,
}

/// Parse a launch profile, resetting every top-level field that does not
/// deserialize and keeping the rest. Returns the profile and, for each field
/// reset, `name (cause)`. RUST-D7: a hand-edited `upstream_override.mode:
/// "custom"` threw away the whole profile, launch count and lifetime savings
/// included, where resetting that one field would have done. Field by field
/// because `#[serde(default)]` only covers a MISSING field; one that is present
/// and unreadable fails the container. Not JSON at all is still an error: the
/// caller backs the file up and starts fresh.
/// ponytail: top-level fields only, so a bad nested value resets its whole
/// parent object; split the parent if that ever loses something worth keeping.
fn parse_launch_profile_salvaging(bytes: &[u8]) -> Result<(LaunchProfile, Vec<String>)> {
    if let Ok(profile) = serde_json::from_slice::<LaunchProfile>(bytes) {
        return Ok((profile, Vec::new()));
    }
    let mut map: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(bytes)?;
    let dropped: Vec<String> = map
        .iter()
        .filter_map(|(key, value)| {
            let one = serde_json::Map::from_iter([(key.clone(), value.clone())]);
            serde_json::from_value::<LaunchProfile>(serde_json::Value::Object(one))
                .err()
                .map(|err| format!("{key} ({err})"))
        })
        .collect();
    for entry in &dropped {
        map.remove(entry.split(' ').next().unwrap_or_default());
    }
    let profile = serde_json::from_value::<LaunchProfile>(serde_json::Value::Object(map))?;
    Ok((profile, dropped))
}

/// `None` when the profile on disk could not be read this launch: the session
/// then runs on defaults and must never write them over the real file.
fn persist_launch_profile(path: Option<&std::path::Path>, profile: &LaunchProfile) {
    let Some(path) = path else {
        return;
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(profile) {
        let _ = crate::client_adapters::atomic_write(path, &bytes);
    }
}

/// Read one of Headroom's own state files, retrying once after a short
/// backoff. A read error on an EXISTING file (ENFILE, EIO) says nothing about
/// its bytes, so a caller may reset or move aside only a file it actually
/// parsed: conflating the two lost real state in RUST-5T (see
/// `load_setup_state`). NotFound is returned at once, unretried. The outcome
/// feeds `env_fault`; a machine fault keeps its kind and gains `env_fault::NOTE`
/// in its message.
pub(crate) fn read_state_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let read = std::fs::read(path).or_else(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            return Err(err);
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
        std::fs::read(path)
    });
    let note = crate::env_fault::note(path, crate::env_fault::Op::Read, &read);
    read.map_err(|err| {
        if note.is_empty() {
            err
        } else {
            std::io::Error::new(err.kind(), format!("{err}{note}"))
        }
    })
}

impl Default for LaunchProfile {
    fn default() -> Self {
        Self::fresh()
    }
}

impl LaunchProfile {
    fn fresh() -> Self {
        LaunchProfile {
            launch_count: 0,
            launch_experience: LaunchExperience::FirstRun,
            lifetime_requests: 0,
            lifetime_estimated_savings_usd: 0.0,
            lifetime_estimated_tokens_saved: 0,
            setup_wizard_complete: false,
            last_launched_app_version: None,
            last_runtime_upgrade_failure: None,
            accepted_terms_version: 0,
            upstream_override: UpstreamOverride::default(),
            onboarding_recovery_notified: false,
            first_savings_notified: false,
            unrouted_usage_notified: false,
        }
    }

    /// The path is `None` when an existing profile could not be read: see
    /// `persist_launch_profile`.
    fn load_or_create(base_dir: &std::path::Path) -> Result<(Self, Option<std::path::PathBuf>)> {
        let path = config_file(base_dir, "launch-profile.json");
        let mut persist_path = Some(path.clone());

        // A corrupt or truncated profile (0-byte file from a crash mid-write,
        // RUST-1P) must not crash startup — that's an unrecoverable launch
        // loop until the user manually deletes the file. Degrade to a fresh
        // profile; the warn still reaches Sentry for visibility. A profile
        // that is valid JSON with one unreadable field keeps every other
        // field (RUST-D7).
        let previous = match read_state_file(&path) {
            Ok(bytes) => parse_launch_profile_salvaging(&bytes)
                .map(|(profile, dropped)| {
                    if !dropped.is_empty() {
                        log::warn!(
                            "launch profile at {} had unreadable field(s) {}; reset those to default and kept the rest (backup: .json.salvaged)",
                            path.display(),
                            dropped.join(", ")
                        );
                        let _ = std::fs::copy(&path, path.with_extension("json.salvaged"));
                    }
                    profile
                })
                .unwrap_or_else(|err| {
                    log::warn!(
                        "launch profile at {} unreadable ({err}); backing up and starting fresh",
                        path.display()
                    );
                    let _ = crate::client_adapters::move_aside(&path, &path.with_extension("json.corrupt"));
                    Self::fresh()
                }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::fresh(),
            // Unread is not corrupt: moving the file aside or persisting the
            // defaults over it would lose onboarding, accepted terms and the
            // upstream override for good. This session runs on defaults and
            // the next launch reads the file intact.
            Err(err) => {
                log::warn!(
                    "launch profile at {} could not be read ({err}); running this session on defaults and leaving the file untouched",
                    path.display()
                );
                persist_path = None;
                // The file exists, so terms and setup were done on an earlier
                // launch. Fresh defaults showed the terms gate and setup again,
                // which could not save and hid Home's data-folder banner
                // (win-test, 0.9.45-rc.13). The flags keep one-shot notices quiet.
                LaunchProfile {
                    launch_count: 1,
                    setup_wizard_complete: true,
                    accepted_terms_version: REQUIRED_TERMS_VERSION,
                    onboarding_recovery_notified: true,
                    first_savings_notified: true,
                    unrouted_usage_notified: true,
                    ..Self::fresh()
                }
            }
        };

        let mut current = previous;
        current.launch_count += 1;

        // Migrate legacy seeded demo totals to true zero-based tracking.
        if current.lifetime_requests == 138
            && (current.lifetime_estimated_savings_usd - 31.72).abs() < f64::EPSILON
            && current.lifetime_estimated_tokens_saved == 512_844
        {
            current.lifetime_requests = 0;
            current.lifetime_estimated_savings_usd = 0.0;
            current.lifetime_estimated_tokens_saved = 0;
        }

        if current.launch_count == 1 {
            current.launch_experience = LaunchExperience::FirstRun;
        } else {
            current.launch_experience = LaunchExperience::Resume;
        }

        // Not saved here: AppState::new runs before the single-instance
        // hand-off, so every second launch (a shortcut clicked while Headroom
        // runs) saved its bumped launch_count and then exited. The primary
        // saves it with `AppState::record_launch`.
        Ok((current, persist_path))
    }

    /// Best-effort persist: a failed write here (e.g. EPERM from locked-down
    /// Application Support perms, RUST-1P) must not crash startup. The profile
    /// is telemetry; degrade to the in-memory copy and continue.
    fn persist_loaded(&self, path: Option<&std::path::Path>) {
        if let (Some(path), Ok(bytes)) = (path, serde_json::to_vec_pretty(self)) {
            if let Err(e) = crate::client_adapters::atomic_write(path, &bytes) {
                log::warn!("could not persist {}: {e:#}", path.display());
            }
        }
    }
}

fn configured_client_present() -> bool {
    crate::client_adapters::is_claude_code_enabled()
        || crate::client_adapters::any_gate_exempt_client_enabled()
}

fn setup_wizard_satisfied_for_profile(
    profile: &LaunchProfile,
    legacy_clients_configured: bool,
) -> bool {
    profile.setup_wizard_complete || (profile.launch_count > 1 && legacy_clients_configured)
}

/// Whether the "setup finished but no traffic ever" nudge may still fire:
/// wizard finished, this is a return launch (the install session itself is
/// excluded so the nudge can't race the wizard), and it never fired before.
fn onboarding_recovery_nudge_due(profile: &LaunchProfile) -> bool {
    !profile.onboarding_recovery_notified
        && profile.setup_wizard_complete
        && profile.launch_count >= 2
}

/// Whether the evidence-based unrouted-usage nudge may still fire: wizard
/// finished (during the wizard the verify screen owns this moment) and it
/// never fired before. No return-launch requirement — see
/// `try_mark_unrouted_usage_notified`.
fn unrouted_usage_nudge_due(profile: &LaunchProfile) -> bool {
    !profile.unrouted_usage_notified && profile.setup_wizard_complete
}

/// Last classification that returned a non-Unknown tier. Persisted so the
/// pricing gate can keep applying the right thresholds when Anthropic's
/// OAuth profile transiently comes back sparse and the live classifier
/// returns Unknown.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LastKnownGoodPlan {
    plan_tier: crate::models::ClaudePlanTier,
    recorded_at: DateTime<Utc>,
}

impl LastKnownGoodPlan {
    fn load(base_dir: &std::path::Path) -> (Option<Self>, std::path::PathBuf) {
        let path = config_file(base_dir, "last-known-good-plan.json");
        let value = if path.exists() {
            std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
        } else {
            None
        };
        (value, path)
    }
}

fn persist_last_known_good_plan(path: &std::path::Path, plan: &LastKnownGoodPlan) {
    if let Ok(bytes) = serde_json::to_vec_pretty(plan) {
        let _ = crate::client_adapters::atomic_write(path, &bytes);
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SavingsTotalsSnapshot {
    session_requests: usize,
    session_estimated_savings_usd: f64,
    session_estimated_tokens_saved: u64,
    session_savings_pct: f64,
    lifetime_requests: usize,
}

const FIRST_LIFETIME_TOKEN_MILESTONES: [u64; 3] = [100_000, 1_000_000, 5_000_000];
const REPEATING_LIFETIME_TOKEN_MILESTONE_STEP: u64 = 10_000_000;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct SavingsRecord {
    /// Schema version for forward-compatibility and migration detection.
    /// v0 = legacy (USD derived from tokens/10000)
    /// v2 = day-scoped deltas
    /// v3 = session-scoped deltas matching Headroom /stats
    /// v4 = session-scoped deltas plus actual usage totals
    /// v5 = v4 plus hour-scoped bucket keys
    /// v6 = v5 plus spend metrics sourced from /stats actual-input fields only
    /// v7 = v6 plus spend backfills distributed across session history
    schema_version: u8,
    id: String,
    observed_at: chrono::DateTime<Utc>,
    day_key: String,
    hour_key: String,
    session_requests: usize,
    session_estimated_savings_usd: f64,
    session_estimated_tokens_saved: u64,
    session_actual_cost_usd: f64,
    session_total_tokens_sent: u64,
    delta_requests: usize,
    delta_estimated_savings_usd: f64,
    delta_estimated_tokens_saved: u64,
    delta_actual_cost_usd: f64,
    delta_total_tokens_sent: u64,
    source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavingsObservation {
    observed_at: chrono::DateTime<Utc>,
    last_activity_at: Option<chrono::DateTime<Utc>>,
    session_requests: usize,
    session_estimated_savings_usd: f64,
    session_estimated_tokens_saved: u64,
    session_actual_cost_usd: f64,
    session_total_tokens_sent: u64,
    /// Basis of `session_total_tokens_sent` (see
    /// `HeadroomDashboardStats::session_sent_is_forwarded`). `None` on
    /// observations persisted before the field existed: basis unknown, so no
    /// basis switch is inferred from them.
    #[serde(default)]
    sent_is_forwarded: Option<bool>,
}

impl SavingsObservation {
    fn last_activity_at(&self) -> chrono::DateTime<Utc> {
        self.last_activity_at.unwrap_or(self.observed_at)
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct DailySavingsBucket {
    estimated_savings_usd: f64,
    estimated_tokens_saved: u64,
    actual_cost_usd: f64,
    total_tokens_sent: u64,
    // New-input tokens (uncached + cache-write) inside the bucket, written
    // only by the session sampler. Remote rollups and buckets persisted by
    // older builds carry `total_tokens_sent` on the FULL-FORWARDED basis
    // (cache-polluted), so they leave this 0 = "no coverage" and the
    // new-input rate skips them instead of mixing denominators.
    new_input_tokens: u64,
    // Output-shaping layer, added after the compression fields existed: buckets
    // persisted by older builds must keep parsing, hence container `default`.
    output_savings_usd: f64,
    output_tokens_saved: u64,
    // Provider cache reads inside the bucket, copied from the backend-derived
    // deltas at ingest. The backend's raw history is a point-capped ring, so
    // the derivation goes None once a period's checkpoints age out; this
    // archived copy is what keeps the compressible-input rate computable
    // (and its chip visible) for old periods. None for buckets archived
    // before this field existed or observed only by the local tracker.
    cache_read_tokens: Option<u64>,
    cache_savings_usd: Option<f64>,
    // The reads' actual cost, from the backend rollup. Set only together with
    // the two fields above from that same rollup (see `pick_cache_fields`);
    // None for buckets archived before it existed, which keep the old
    // discount-derived estimate.
    cache_read_cost_usd: Option<f64>,
    // The key is a UTC date: ingest archived a backend daily rollup here.
    // False for the tracker's own LOCAL-day buckets, for every hourly bucket
    // (hourly keys are local on every path), and for rollups archived before
    // the field existed.
    utc_keyed: bool,
}

impl DailySavingsBucket {
    /// The "active day" definition shared by the weekly recap and the AppSumo
    /// tier-mismatch grace.
    fn is_active(&self) -> bool {
        self.estimated_tokens_saved > 0 || self.estimated_savings_usd > 0.0
    }
}

/// A bucket's cache reads, read discount and read cost. The three always come
/// from ONE source: a rollup-priced read cost is only meaningful against the
/// reads and discount that rollup produced, never against a discount
/// re-derived from the compacted checkpoint ring.
type CacheFields = (Option<u64>, Option<f64>, Option<f64>);

/// Choose a bucket's cache fields between a fresh poll and the archive.
/// Exact coverage (a rollup-priced read cost) wins, fresh before archived: the
/// rollup is recomputed from the backend's full per-request ring, so unlike the
/// compacted derivation it does not drift for a settled period. Without exact
/// coverage on either side this is the pre-existing field-wise preference,
/// `fresh_first` for the live day and archive-first for settled periods.
fn pick_cache_fields(fresh: CacheFields, archived: CacheFields, fresh_first: bool) -> CacheFields {
    if fresh.2.is_some() {
        return fresh;
    }
    if archived.2.is_some() {
        return archived;
    }
    let (first, second) = if fresh_first {
        (fresh, archived)
    } else {
        (archived, fresh)
    };
    (first.0.or(second.0), first.1.or(second.1), None)
}

/// One bucket of the locally-sampled output-shaper series: poll-over-poll
/// deltas of the estimator's durable cumulative `tokens_saved` and
/// `baseline_tokens`. The backend's rollups carry no per-bucket baseline, so
/// this local series is the only source of a window-scoped output reduction.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct OutputSampleBucket {
    /// Signed: a bucket whose shaped replies ran longer than their baseline
    /// is a net-negative stretch, and flooring it would inflate every window
    /// that contains it. Readers clamp the window total, not the bucket.
    saved_tokens: i64,
    baseline_tokens: u64,
}

/// Adds one poll's output sample to the bucket of this moment. Daily keys are
/// UTC to join the backend's UTC-bucketed daily rollups; hourly keys are local
/// to join the local-keyed hourly points.
fn record_output_sample(
    daily: &mut BTreeMap<String, OutputSampleBucket>,
    hourly: &mut BTreeMap<String, OutputSampleBucket>,
    saved_tokens: i64,
    baseline_tokens: u64,
) {
    let now_utc = Utc::now();
    let day_key = now_utc.format("%Y-%m-%d").to_string();
    let hour_key = local_hour_key(now_utc.with_timezone(&Local));
    for (map, key) in [(daily, day_key), (hourly, hour_key)] {
        let entry = map.entry(key).or_default();
        entry.saved_tokens += saved_tokens;
        entry.baseline_tokens += baseline_tokens;
    }
}

/// Semantics version of the sampled output series. The samples are deltas of
/// `crate::output_savings::estimated()`, so a sample is only comparable to
/// others taken under the same estimator rules. Bump this when those rules
/// change: the persisted *watermark pair* is then dropped once on load, so the
/// next poll reseeds against the new cumulative instead of parking above it
/// (the new number is smaller, and a mark left at the old one silences the
/// sampler until it re-climbs the difference — weeks, on a real ledger).
///
/// Recorded BUCKETS are deliberately kept across a bump. They are the history
/// the chart draws, and a percentage measured honestly under the rules of its
/// day is worth more than a gap: v1 dropped them and simply erased two weeks
/// of a user's output history. Only the seed pair is unit-sensitive.
/// Version history: 0 = pre-field (prefix-fallback lookup), 1 = exact-stratum
/// lookup with MIN_BASELINE_N (2026-08-22), 2 = synthetic control only, never
/// the holdout, which used to be sampled once it promoted (2026-10-12).
const OUTPUT_SAMPLE_SERIES_VERSION: u8 = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PersistedSavingsState {
    // Container-level `default`: a field added (or removed) by another release
    // must never fail the whole parse — that used to silently wipe all
    // daily/hourly history and lifetime counters on upgrade/downgrade.
    schema_version: u8,
    session_requests: usize,
    session_estimated_savings_usd: f64,
    session_estimated_tokens_saved: u64,
    session_savings_pct: f64,
    lifetime_requests: usize,
    /// High-water mark of the lifetime token total (summed from `daily_savings`)
    /// at which token milestones were last fired. `None` on profiles written
    /// before this field existed, so milestones for already-earned savings are
    /// seeded (suppressed) on first load rather than firing all at once.
    lifetime_token_milestone_high_water: Option<u64>,
    /// Running total of tool-definition tokens the proxy deferred, accumulated
    /// from the poll-over-poll delta of a process-cumulative `/stats` counter
    /// the backend never persists itself.
    lifetime_tool_schema_tokens_saved: u64,
    last_observation: Option<SavingsObservation>,
    display_session_baseline: Option<SavingsObservation>,
    session_savings_history: Vec<HeadroomSavingsHistoryPoint>,
    /// Cumulative new-input (uncached + cache-write) sampled once per stats
    /// poll. Same shape as `session_savings_history`, but the `u64` holds
    /// tokens SENT, not saved. Diffed per hour to give the chart a real
    /// per-bucket denominator instead of smearing the session total across
    /// hours in proportion to savings.
    session_new_input_history: Vec<HeadroomSavingsHistoryPoint>,
    session_hourly_buckets: BTreeMap<String, DailySavingsBucket>,
    daily_savings: BTreeMap<String, DailySavingsBucket>,
    hourly_savings: BTreeMap<String, DailySavingsBucket>,
    /// Locally-sampled output-shaper deltas. Daily keys are UTC dates (they
    /// join onto the backend's UTC-bucketed daily rollups); hourly keys are
    /// local (`local_hour_key`, joining the local-keyed hourly points).
    output_daily_samples: BTreeMap<String, OutputSampleBucket>,
    output_hourly_samples: BTreeMap<String, OutputSampleBucket>,
    /// The same buckets scored by the A/B holdout instead of the synthetic
    /// control (`SavingsTracker::sample_output_holdout`), same keys.
    output_ab_daily_samples: BTreeMap<String, OutputSampleBucket>,
    output_ab_hourly_samples: BTreeMap<String, OutputSampleBucket>,
    /// Locally-sampled tool-schema deferral deltas, keyed exactly like the
    /// output samples above. The backend exposes tool-schema savings ONLY as a
    /// lifetime cumulative counter: it is absent from the `history`
    /// checkpoints, from `series.hourly`, and from that series' `by_model`
    /// entries (verified against a 0.37.0 wheel, 2026-09-02). Sampling the
    /// deltas here is therefore the only per-bucket record of this layer that
    /// can exist, and it necessarily starts empty -- there is nothing to
    /// backfill from, so any chart that adds the layer steps up on the day
    /// sampling began and must say so rather than imply a real jump.
    tool_schema_daily_samples: BTreeMap<String, u64>,
    tool_schema_hourly_samples: BTreeMap<String, u64>,
    /// See [`OUTPUT_SAMPLE_SERIES_VERSION`]. Container default (0) marks a
    /// file written before the field existed, whose series is in old units.
    output_sample_series_version: u8,
    /// Last reading of the output shaper's durable estimator total. Cached so
    /// the lifetime headline can price this layer while the backend is still
    /// starting: without it, cold start falls back to the (understating)
    /// bucket sum and the total visibly dips for the first minutes.
    last_output_estimator_tokens_saved: Option<u64>,
    /// Companion baseline for the reading above. Persisted only so the next
    /// launch can seed its sampling watermark as a *pair* -- see
    /// `sample_output_reduction`.
    last_output_estimator_baseline_tokens: Option<u64>,
}

struct SavingsTracker {
    records_path: std::path::PathBuf,
    /// `None` when savings-state.json exists but could not be read this
    /// launch: the session is kept in memory only (see `load_or_create`).
    state_path: Option<std::path::PathBuf>,
    session_requests: usize,
    session_estimated_savings_usd: f64,
    session_estimated_tokens_saved: u64,
    session_savings_pct: f64,
    lifetime_requests: usize,
    /// High-water mark of the lifetime token total at which token milestones
    /// were last fired. Seeded from the current bucket sum on first load after
    /// upgrade so already-earned savings don't re-fire every milestone.
    lifetime_token_milestone_high_water: u64,
    /// See `PersistedSavingsState::lifetime_tool_schema_tokens_saved`.
    lifetime_tool_schema_tokens_saved: u64,
    /// Last raw reading of the backend's process-cumulative counter. `None`
    /// until the first poll seeds it: that first reading is a baseline, never a
    /// delta, so a backend that outlived the app can't be counted twice. A
    /// later reading below the watermark means a restart, which reseeds the
    /// same way. Deliberately not persisted -- it describes a backend process,
    /// not the user's history.
    tool_schema_process_total: Option<u64>,
    /// Last (output_tokens_saved, output_savings_usd) reading of the backend's
    /// lifetime output-shaping counters. See `sample_backend_output`. Not
    /// persisted, for the same reason as `tool_schema_process_total`.
    backend_output_watermark: Option<(u64, f64)>,
    last_observation: Option<SavingsObservation>,
    display_session_baseline: Option<SavingsObservation>,
    session_savings_history: Vec<HeadroomSavingsHistoryPoint>,
    session_new_input_history: Vec<HeadroomSavingsHistoryPoint>,
    session_hourly_buckets: BTreeMap<String, DailySavingsBucket>,
    daily_savings: BTreeMap<String, DailySavingsBucket>,
    hourly_savings: BTreeMap<String, DailySavingsBucket>,
    /// See `PersistedSavingsState::output_daily_samples`.
    output_daily_samples: BTreeMap<String, OutputSampleBucket>,
    output_hourly_samples: BTreeMap<String, OutputSampleBucket>,
    /// See `PersistedSavingsState::output_ab_daily_samples`.
    output_ab_daily_samples: BTreeMap<String, OutputSampleBucket>,
    output_ab_hourly_samples: BTreeMap<String, OutputSampleBucket>,
    /// Shaped `(replies, tokens)` per holdout-scored stratum at the last poll.
    /// Not persisted: the first reading of a launch only seeds, like
    /// `output_sample_watermark`.
    output_ab_watermark: Option<HashMap<String, (u64, f64)>>,
    /// See `PersistedSavingsState::tool_schema_daily_samples`.
    tool_schema_daily_samples: BTreeMap<String, u64>,
    tool_schema_hourly_samples: BTreeMap<String, u64>,
    /// High-water (tokens_saved, baseline_tokens) of the shaper's durable
    /// estimator. Not persisted directly: the first post-launch reading seeds
    /// it (never emitting a delta, so a closed-app gap isn't billed to the
    /// launch bucket), and it only ever advances -- see
    /// `sample_output_reduction` for why a dip must not move it down.
    output_sample_watermark: Option<(u64, u64)>,
    /// See `PersistedSavingsState::last_output_estimator_tokens_saved`.
    last_output_estimator_tokens_saved: Option<u64>,
    /// See `PersistedSavingsState::last_output_estimator_baseline_tokens`.
    last_output_estimator_baseline_tokens: Option<u64>,
    // Write throttle — only flush to disk at most once per minute
    last_written_at: Option<std::time::Instant>,
    /// Bytes of the last successful savings-state write. Every dashboard poll
    /// persists, and most change nothing: an identical state skips the
    /// fsync'd rewrite.
    last_persisted: Vec<u8>,
}

impl SavingsTracker {
    fn load_or_create(base_dir: &Path) -> Result<Self> {
        let records_path = telemetry_file(base_dir, "savings-records.jsonl");
        let state_path = config_file(base_dir, "savings-state.json");
        if !records_path.exists() {
            // Telemetry only — a full disk or locked Application Support must
            // not abort AppState::new() and crash-loop launch (Sentry RUST-1P).
            if let Err(err) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&records_path)
            {
                log::warn!(
                    "creating {} failed ({err}); savings records disabled",
                    records_path.display()
                );
            }
        }

        // An unusable file is backed up and its history salvaged inside
        // `load_persisted_savings_state`. An Err here means the file exists
        // but could not be READ, which says nothing about its bytes (ENFILE,
        // the RUST-5T shape): leave it alone, run this session in memory,
        // and never persist over it, so the next launch reads it intact.
        let (persisted_state, readable) = match load_persisted_savings_state(&state_path) {
            Ok(state) => (state, true),
            Err(err) => {
                log::warn!(
                    "savings-state.json unreadable ({err:#}); leaving it untouched and not persisting this session"
                );
                (None, false)
            }
        };
        // Last resort when nothing was salvaged (or the file is missing):
        // savings-records.jsonl. It holds little more than each backend
        // session's first-poll backfill, so this restores only a fraction of
        // the history; the backend's rollups refill the days its ring covers.
        let persisted_state = persisted_state.or_else(|| {
            let rebuilt = readable
                .then(|| rebuild_persisted_savings_from_records(&records_path))
                .flatten();
            if rebuilt.is_some() {
                log::warn!(
                    "savings-state.json missing or unsalvageable; rebuilt history from savings-records.jsonl"
                );
            }
            rebuilt
        });

        // Seed the milestone high-water from the persisted value, or (on first
        // load after upgrade) from the current bucket sum so already-earned
        // savings don't re-fire every milestone at once. A session that could
        // not read the history fires none: its total is only what the backend
        // rollups refill, and every milestone under it was already earned.
        let lifetime_token_milestone_high_water = persisted_state
            .as_ref()
            .and_then(|state| state.lifetime_token_milestone_high_water)
            .or((!readable).then_some(u64::MAX))
            .unwrap_or_else(|| {
                persisted_state.as_ref().map_or(0, |state| {
                    state
                        .daily_savings
                        .values()
                        .map(|bucket| bucket.estimated_tokens_saved)
                        .sum()
                })
            });

        // Sampled series recorded under older estimator semantics (see
        // OUTPUT_SAMPLE_SERIES_VERSION): completed days stay -- they are the
        // user's history -- but the watermark seed pair is dropped so the
        // first poll reseeds against the new, smaller cumulative.
        //
        // The bucket covering the moment of the bump is the exception. It is a
        // part-day of OLD-units samples that new-units samples are about to be
        // added to, so it represents nothing: on 2026-08-22 it left the day
        // chip reading 93% (pure pre-bump ping artifacts) while every other
        // number had moved to the new estimator. Dropping just that bucket
        // costs the current day's partial figure -- which the all-time
        // fallback covers -- and keeps every completed day.
        let output_series_current = persisted_state.as_ref().is_some_and(|state| {
            state.output_sample_series_version >= OUTPUT_SAMPLE_SERIES_VERSION
        });
        // Daily keys are UTC dates, hourly keys are local (see the field docs),
        // so the seam has to be named in each series' own timezone.
        let seam_day_utc = Utc::now().format("%Y-%m-%d").to_string();
        let seam_day_local = local_day_key(Local::now());
        if persisted_state.is_some() && !output_series_current {
            log::info!(
                "sampled output series predates estimator semantics v{OUTPUT_SAMPLE_SERIES_VERSION}; reseeding the watermark, dropping the {seam_day_utc} seam bucket, keeping completed days"
            );
        }

        let mut tracker = Self {
            records_path,
            state_path: readable.then_some(state_path),
            session_requests: 0,
            session_estimated_savings_usd: 0.0,
            session_estimated_tokens_saved: 0,
            session_savings_pct: 0.0,
            lifetime_requests: persisted_state
                .as_ref()
                .map_or(0, |state| state.lifetime_requests),
            lifetime_token_milestone_high_water,
            lifetime_tool_schema_tokens_saved: persisted_state
                .as_ref()
                .map_or(0, |state| state.lifetime_tool_schema_tokens_saved),
            tool_schema_process_total: None,
            backend_output_watermark: None,
            last_observation: persisted_state
                .as_ref()
                .and_then(|state| state.last_observation.clone()),
            display_session_baseline: persisted_state
                .as_ref()
                .and_then(|state| state.display_session_baseline.clone()),
            session_savings_history: persisted_state
                .as_ref()
                .map_or_else(Vec::new, |state| state.session_savings_history.clone()),
            session_new_input_history: persisted_state
                .as_ref()
                .map_or_else(Vec::new, |state| state.session_new_input_history.clone()),
            session_hourly_buckets: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| state.session_hourly_buckets.clone()),
            daily_savings: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| state.daily_savings.clone()),
            hourly_savings: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| state.hourly_savings.clone()),
            output_daily_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| {
                    let mut samples = state.output_daily_samples.clone();
                    if !output_series_current {
                        samples.remove(&seam_day_utc);
                    }
                    samples
                }),
            output_hourly_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| {
                    let mut samples = state.output_hourly_samples.clone();
                    if !output_series_current {
                        samples.retain(|key, _| !key.starts_with(&seam_day_local));
                    }
                    samples
                }),
            output_ab_daily_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| state.output_ab_daily_samples.clone()),
            output_ab_hourly_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| {
                    state.output_ab_hourly_samples.clone()
                }),
            output_ab_watermark: None,
            tool_schema_daily_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| {
                    state.tool_schema_daily_samples.clone()
                }),
            tool_schema_hourly_samples: persisted_state
                .as_ref()
                .map_or_else(BTreeMap::new, |state| {
                    state.tool_schema_hourly_samples.clone()
                }),
            output_sample_watermark: None,
            last_output_estimator_tokens_saved: persisted_state
                .as_ref()
                .filter(|_| output_series_current)
                .and_then(|state| state.last_output_estimator_tokens_saved),
            last_output_estimator_baseline_tokens: persisted_state
                .as_ref()
                .filter(|_| output_series_current)
                .and_then(|state| state.last_output_estimator_baseline_tokens),
            last_written_at: None,
            last_persisted: Vec::new(),
        };
        // Best-effort: persistence failing (ENOSPC/EACCES) degrades to
        // in-memory stats; it is retried on every observe tick anyway.
        if let Err(err) = tracker.persist_state() {
            // `{err:#}`: persist_state returns an anyhow chain, so plain Display
            // would bridge only the outer context to Sentry and hide the cause.
            log::warn!("initial savings-state persist failed: {err:#}");
        }
        Ok(tracker)
    }

    fn snapshot(&self) -> SavingsTotalsSnapshot {
        let baseline = self.display_session_baseline.as_ref();
        let session_requests = baseline.map_or(self.session_requests, |baseline| {
            self.session_requests
                .saturating_sub(baseline.session_requests)
        });
        let session_estimated_savings_usd =
            baseline.map_or(self.session_estimated_savings_usd, |baseline| {
                (self.session_estimated_savings_usd - baseline.session_estimated_savings_usd)
                    .max(0.0)
            });
        let session_estimated_tokens_saved =
            baseline.map_or(self.session_estimated_tokens_saved, |baseline| {
                self.session_estimated_tokens_saved
                    .saturating_sub(baseline.session_estimated_tokens_saved)
            });
        let session_savings_pct = if let Some(baseline) = baseline {
            let total_tokens_sent = self
                .last_observation
                .as_ref()
                .map(|observation| observation.session_total_tokens_sent)
                .unwrap_or(0)
                .saturating_sub(baseline.session_total_tokens_sent);
            let total_before = session_estimated_tokens_saved.saturating_add(total_tokens_sent);
            if total_before > 0 {
                session_estimated_tokens_saved as f64 / total_before as f64 * 100.0
            } else {
                0.0
            }
        } else {
            self.session_savings_pct
        };

        SavingsTotalsSnapshot {
            session_requests,
            session_estimated_savings_usd,
            session_estimated_tokens_saved,
            session_savings_pct,
            lifetime_requests: self.lifetime_requests,
        }
    }

    fn daily_savings(&self) -> Vec<DailySavingsPoint> {
        self.daily_savings
            .iter()
            .map(|(date, bucket)| DailySavingsPoint {
                date: date.clone(),
                estimated_savings_usd: bucket.estimated_savings_usd,
                estimated_tokens_saved: bucket.estimated_tokens_saved,
                tool_schema_savings_usd: 0.0,
                tool_schema_tokens_saved: 0,
                actual_cost_usd: bucket.actual_cost_usd,
                total_tokens_sent: bucket.total_tokens_sent,
                new_input_tokens: bucket.new_input_tokens,
                output_savings_usd: bucket.output_savings_usd,
                output_tokens_saved: bucket.output_tokens_saved,
                // Archived from the backend-derived deltas at ingest; None for
                // buckets the local tracker observed on its own.
                cache_read_tokens: bucket.cache_read_tokens,
                cache_savings_usd: bucket.cache_savings_usd,
                cache_read_cost_usd: bucket.cache_read_cost_usd,
                // Filled by the sampler overlay in build_dashboard.
                output_sampled_tokens_saved: None,
                output_baseline_tokens: None,
                output_ab_tokens_saved: None,
                output_ab_baseline_tokens: None,
                utc_keyed: bucket.utc_keyed,
            })
            .collect()
    }

    /// From the hourly map, not `daily_savings`: that one also holds the
    /// backend's UTC-dated rollups, so an evening crossing UTC midnight would
    /// count the next (idle) local day as active. Hourly keys are local on
    /// every path and kept 30 days, past the 14-day tier-mismatch cap.
    fn active_day_keys(&self) -> Vec<String> {
        let mut days: Vec<String> = self
            .hourly_savings
            .iter()
            .filter(|(_, bucket)| bucket.is_active())
            .map(|(hour, _)| day_key_from_hour_key(hour))
            .collect();
        days.dedup(); // BTreeMap order: sorted, so dedup is enough
        days
    }

    /// Weekly recap totals for the local days `start..=end`. From the hourly
    /// map for the reason `active_day_keys` gives: `daily_savings` holds the
    /// backend's UTC-dated rollups, which shift a UTC-west Sunday evening into
    /// the next week.
    fn weekly_totals(&self, start: chrono::NaiveDate, end: chrono::NaiveDate) -> WeeklyTotals {
        aggregate_weekly_totals(&self.hourly_savings, start, end)
    }

    fn hourly_savings(&self) -> Vec<HourlySavingsPoint> {
        self.hourly_savings
            .iter()
            .map(|(hour, bucket)| HourlySavingsPoint {
                hour: hour.clone(),
                estimated_savings_usd: bucket.estimated_savings_usd,
                estimated_tokens_saved: bucket.estimated_tokens_saved,
                tool_schema_savings_usd: 0.0,
                tool_schema_tokens_saved: 0,
                actual_cost_usd: bucket.actual_cost_usd,
                total_tokens_sent: bucket.total_tokens_sent,
                new_input_tokens: bucket.new_input_tokens,
                output_savings_usd: bucket.output_savings_usd,
                output_tokens_saved: bucket.output_tokens_saved,
                cache_read_tokens: bucket.cache_read_tokens,
                cache_savings_usd: bucket.cache_savings_usd,
                cache_read_cost_usd: bucket.cache_read_cost_usd,
                output_sampled_tokens_saved: None,
                output_baseline_tokens: None,
                output_ab_tokens_saved: None,
                output_ab_baseline_tokens: None,
                // The local pre-cutoff tracker has no provider dimension.
                by_provider: Vec::new(),
            })
            .collect()
    }

    /// Fold the backend's authoritative rollups into the local archive so they
    /// survive its history trimming and fill gaps from periods the app wasn't
    /// running. Only settled days in `[cutoff_date, today_key)` are written:
    /// today's live buckets are left to `observe`, and pre-cutoff days are
    /// skipped (pre-v6 schema drift). Native values overwrite the tracker's own
    /// observed values for those keys, mirroring the display-time merge.
    /// Returns true if any bucket changed (caller should persist).
    fn ingest_native_rollups(
        &mut self,
        daily: &[DailySavingsPoint],
        hourly: &[HourlySavingsPoint],
        cutoff_date: &str,
        today_key: &str,
        utc_today_key: &str,
    ) -> bool {
        let cutoff_hour = format!("{cutoff_date}T00:00");
        let mut changed = false;
        for point in daily {
            // Daily rollups are UTC-day keyed; hourly keys below stay local and
            // are guarded by the local today_key.
            //
            // The live UTC day is archived too, as it accumulates. Waiting for
            // it to settle loses it outright at heavy volume: the backend keeps
            // 5000 history points, which can be under 24h, so by UTC midnight
            // the day's rollup has become the buffer's first (backfill) bucket
            // and drop_rollup_backfill discards it before we get here. That is
            // how 2026-08-13 collapsed from the backend's real total to the
            // $3.44 of traffic the local tracker had happened to observe.
            if point.date.as_str() < cutoff_date || point.date.as_str() > utc_today_key {
                continue;
            }
            // Only ever grow the live bucket. The tracker keys its own deltas by
            // LOCAL day, so ahead of UTC it already holds hours the backend's
            // UTC bucket has not reached; a mid-day snapshot must not shrink it.
            if point.date.as_str() == utc_today_key {
                if let Some(existing) = self.daily_savings.get(&point.date) {
                    if point.total_tokens_sent <= existing.total_tokens_sent {
                        continue;
                    }
                }
            }
            // A desynced backend rollup (compression savings but zero
            // tokens/cost, because its cost counter lags the savings
            // accumulator; see RUST-4S/3S/3V) must not clobber a local bucket
            // that recorded real spend that day. The display-time fallback in
            // merge_daily_savings relies on the tracker still holding that
            // ground truth; overwriting it here made the fallback fail and the
            // zero-spend anomaly probe fire.
            let history_desynced = point.estimated_savings_usd > 0.000_001
                && point.actual_cost_usd == 0.0
                && point.total_tokens_sent == 0;
            if history_desynced {
                if let Some(existing) = self.daily_savings.get(&point.date) {
                    if existing.total_tokens_sent > 0 {
                        continue;
                    }
                }
            }
            // Cache deltas are re-derived every poll from the backend's
            // point-capped (and compacted) checkpoint ring, so a settled day's
            // re-derivation only ever loses coverage relative to what was
            // archived while the day was live and complete: freeze at the
            // first archived value. The live UTC day keeps taking the fresh
            // derivation, which grows with the day.
            let archived = self.daily_savings.get(&point.date).copied();
            let live_day = point.date.as_str() == utc_today_key;
            let (cache_read_tokens, cache_savings_usd, cache_read_cost_usd) = pick_cache_fields(
                (
                    point.cache_read_tokens,
                    point.cache_savings_usd,
                    point.cache_read_cost_usd,
                ),
                archived.map_or((None, None, None), |b| {
                    (
                        b.cache_read_tokens,
                        b.cache_savings_usd,
                        b.cache_read_cost_usd,
                    )
                }),
                live_day,
            );
            let bucket = DailySavingsBucket {
                estimated_savings_usd: point.estimated_savings_usd,
                estimated_tokens_saved: point.estimated_tokens_saved,
                actual_cost_usd: point.actual_cost_usd,
                total_tokens_sent: point.total_tokens_sent,
                // Remote rollups carry no new-input dimension; keep whatever
                // the local session sampler banked for this bucket.
                new_input_tokens: archived.map_or(0, |b| b.new_input_tokens),
                output_savings_usd: point.output_savings_usd,
                output_tokens_saved: point.output_tokens_saved,
                cache_read_tokens,
                cache_savings_usd,
                cache_read_cost_usd,
                utc_keyed: true,
            };
            if archived.as_ref() != Some(&bucket) {
                self.daily_savings.insert(point.date.clone(), bucket);
                changed = true;
            }
        }
        for point in hourly {
            if point.hour.as_str() < cutoff_hour.as_str()
                || day_key_from_hour_key(&point.hour).as_str() >= today_key
            {
                continue;
            }
            // Hourly ingest only ever sees settled hours, so freeze cache
            // coverage at the first archived value (see the daily loop above).
            let archived = self.hourly_savings.get(&point.hour).copied();
            let (cache_read_tokens, cache_savings_usd, cache_read_cost_usd) = pick_cache_fields(
                (
                    point.cache_read_tokens,
                    point.cache_savings_usd,
                    point.cache_read_cost_usd,
                ),
                archived.map_or((None, None, None), |b| {
                    (
                        b.cache_read_tokens,
                        b.cache_savings_usd,
                        b.cache_read_cost_usd,
                    )
                }),
                false,
            );
            let bucket = DailySavingsBucket {
                estimated_savings_usd: point.estimated_savings_usd,
                estimated_tokens_saved: point.estimated_tokens_saved,
                actual_cost_usd: point.actual_cost_usd,
                total_tokens_sent: point.total_tokens_sent,
                // Remote rollups carry no new-input dimension; keep whatever
                // the local session sampler banked for this bucket.
                new_input_tokens: archived.map_or(0, |b| b.new_input_tokens),
                output_savings_usd: point.output_savings_usd,
                output_tokens_saved: point.output_tokens_saved,
                cache_read_tokens,
                cache_savings_usd,
                cache_read_cost_usd,
                utc_keyed: false,
            };
            if archived.as_ref() != Some(&bucket) {
                self.hourly_savings.insert(point.hour.clone(), bucket);
                changed = true;
            }
        }
        changed
    }

    /// Advance the milestone high-water mark to `total` and return any lifetime
    /// token milestones crossed in the process. Never fires on a decrease, so a
    /// backend re-roll that lowers a day's bucket can't double-fire.
    fn note_lifetime_token_total(&mut self, total: u64) -> Vec<u64> {
        if total <= self.lifetime_token_milestone_high_water {
            return Vec::new();
        }
        let crossed =
            lifetime_token_milestones_crossed(self.lifetime_token_milestone_high_water, total);
        self.lifetime_token_milestone_high_water = total;
        crossed
    }

    /// Fold this poll's reading of the backend's process-cumulative
    /// tool-schema counter into the lifetime total.
    ///
    /// The backend reports this layer in `/stats` but never writes it to the
    /// rollups, so unlike compression there is no durable server-side total to
    /// read -- accumulating the deltas here is the only record of it. The first
    /// reading of any backend process is a baseline, so a backend that was
    /// already running (or that restarted and reset its counter) contributes
    /// only what it does from that point on. That under-counts by at most one
    /// poll interval, which is the safe direction.
    fn accumulate_tool_schema_tokens(&mut self, reading: u64) {
        let delta = match self.tool_schema_process_total {
            Some(previous) => reading.saturating_sub(previous),
            None => 0,
        };
        self.tool_schema_process_total = Some(reading);
        self.lifetime_tool_schema_tokens_saved =
            self.lifetime_tool_schema_tokens_saved.saturating_add(delta);
        if delta > 0 {
            // Same keying as the output samples: UTC day (joins the backend's
            // UTC daily rollups), local hour (joins the local-keyed hourly
            // points). Attributed to the moment of observation, so a delta
            // spanning a bucket edge lands wholly in the later bucket -- the
            // same approximation the output sampler makes.
            let now_utc = Utc::now();
            let day_key = now_utc.format("%Y-%m-%d").to_string();
            let hour_key = local_hour_key(now_utc.with_timezone(&Local));
            *self.tool_schema_daily_samples.entry(day_key).or_insert(0) += delta;
            *self.tool_schema_hourly_samples.entry(hour_key).or_insert(0) += delta;
        }
    }

    /// Bank the poll-over-poll delta of the backend's lifetime output-shaping
    /// counters into this local hour's and day's buckets. Per-hour output
    /// otherwise comes only from the rollup series, which the backend derives
    /// from a 5000-point checkpoint ring: at heavy volume that ring spans about
    /// an hour (2026-09-29: ~70 min), so every earlier hour fell back to a
    /// tracker bucket with no output and its chart bar vanished while its
    /// input bar stayed. Rollups still win wherever they cover a bucket
    /// (`merge_hourly_savings`, `ingest_native_rollups`); this only fills the
    /// buckets they have lost.
    ///
    /// Watermark rules match `sample_output_reduction`: the first reading
    /// seeds, a shallow dip (restart onto a lagging checkpoint) holds the mark
    /// so the catch-up is not counted twice, and a wipe rebases it. Returns
    /// true when a delta was banked.
    fn sample_backend_output(&mut self, current: (u64, f64)) -> bool {
        let Some((prev_tokens, prev_usd)) = self.backend_output_watermark else {
            self.backend_output_watermark = Some(current);
            return false;
        };
        if current.0 < prev_tokens || current.1 < prev_usd {
            if current.0 < prev_tokens / 2 {
                self.backend_output_watermark = Some(current);
            }
            return false;
        }
        self.backend_output_watermark = Some(current);
        let delta_tokens = current.0 - prev_tokens;
        let delta_usd = current.1 - prev_usd;
        if delta_tokens == 0 && delta_usd <= 0.0 {
            return false;
        }
        // Local keys on both maps, same as the tracker's own input deltas.
        let hour_key = local_hour_key(Local::now());
        let day_key = day_key_from_hour_key(&hour_key);
        // Not into an archived UTC rollup that shares this local date: west of
        // UTC in the evening the output belongs to the NEXT UTC day, whose
        // rollup already carries it, so adding it here counted it twice.
        let day_is_utc_rollup = self
            .daily_savings
            .get(&day_key)
            .is_some_and(|bucket| bucket.utc_keyed);
        let mut targets = vec![(&mut self.hourly_savings, hour_key)];
        if !day_is_utc_rollup {
            targets.push((&mut self.daily_savings, day_key));
        }
        for (map, key) in targets {
            let entry = map.entry(key).or_default();
            entry.output_tokens_saved = entry.output_tokens_saved.saturating_add(delta_tokens);
            entry.output_savings_usd += delta_usd;
        }
        true
    }

    fn observe(&mut self, stats: &HeadroomDashboardStats) -> Option<SavingsTotalsSnapshot> {
        if let Some(reading) = stats.tool_schema_tokens_saved {
            self.accumulate_tool_schema_tokens(reading);
        }
        // Sampled from the locally recomputed synthetic control ONLY, never
        // the holdout (an all-time figure: see `output_savings::estimated`)
        // and never the backend's `/stats` figure: its global-mean credit is
        // what the recompute exists to remove, and sampling it as a fallback booked an
        // Opus-mean "reduction" into the daily buckets of exactly the machines
        // the recompute refuses to score (read as "Output -100%" on an
        // all-codex Windows machine, 0.9.7-rc.7). A ledger with no evidence
        // just skips this poll's sample; a readable ledger that scores nothing
        // also convicts every sample the retired fallback recorded -- see
        // `drop_unscoreable_output_samples`.
        match crate::output_savings::estimated() {
            crate::output_savings::LedgerEstimate::Scored(e) => {
                self.sample_output_reduction(Some((e.tokens_saved, e.baseline_tokens)));
            }
            crate::output_savings::LedgerEstimate::Unscored => {
                self.drop_unscoreable_output_samples();
            }
            crate::output_savings::LedgerEstimate::NoEvidence => {}
        }
        self.sample_output_holdout(crate::output_savings::holdout_strata());
        let session_tokens_saved = stats.session_estimated_tokens_saved?;
        let session_savings_usd = stats.session_estimated_savings_usd.unwrap_or(0.0).max(0.0);
        let session_requests = stats.session_requests.unwrap_or(0);
        let session_total_tokens_sent = stats.session_total_tokens_sent;
        let session_actual_cost_usd = stats.session_actual_cost_usd.map(|value| value.max(0.0));
        let first_observation = self.last_observation.is_none();
        let previous = self.last_observation.clone();
        let requests_went_back = previous.as_ref().is_some_and(|prev| {
            stats.session_requests.is_some() && session_requests < prev.session_requests
        });
        // Sent moved between the forwarded fallback and new input: the two
        // readings are on different scales, so neither a drop nor a delta
        // between them means anything. A real restart still shows in the
        // requests and saved checks.
        let sent_basis_changed = session_total_tokens_sent.is_some()
            && previous.as_ref().is_some_and(|prev| {
                prev.sent_is_forwarded
                    .is_some_and(|was| was != stats.session_sent_is_forwarded)
            });
        let reset_detected = previous.as_ref().is_some_and(|prev| {
            session_tokens_saved < prev.session_estimated_tokens_saved
                || session_total_tokens_sent.is_some_and(|value| {
                    !sent_basis_changed
                        && prev.session_total_tokens_sent > 0
                        && value < prev.session_total_tokens_sent
                })
                || session_actual_cost_usd.is_some_and(|value| {
                    prev.session_actual_cost_usd > 0.0
                        && value + 0.000_001 < prev.session_actual_cost_usd
                })
                || requests_went_back
        });
        let rollover_display_session = previous.as_ref().is_some_and(|prev| {
            should_rollover_display_session(prev.last_activity_at(), Utc::now())
        });

        let (
            delta_requests,
            delta_usd,
            delta_tokens,
            delta_actual_cost_usd,
            delta_total_tokens_sent,
        ) = if let Some(prev) = previous.as_ref() {
            if reset_detected {
                (
                    session_requests,
                    session_savings_usd,
                    session_tokens_saved,
                    session_actual_cost_usd.unwrap_or(0.0),
                    session_total_tokens_sent.unwrap_or(0),
                )
            } else {
                (
                    session_requests.saturating_sub(prev.session_requests),
                    (session_savings_usd - prev.session_estimated_savings_usd).max(0.0),
                    session_tokens_saved.saturating_sub(prev.session_estimated_tokens_saved),
                    session_actual_cost_usd.map_or(0.0, |value| {
                        if prev.session_actual_cost_usd > 0.0 {
                            (value - prev.session_actual_cost_usd).max(0.0)
                        } else {
                            0.0
                        }
                    }),
                    session_total_tokens_sent.map_or(0, |value| {
                        if prev.session_total_tokens_sent > 0 && !sent_basis_changed {
                            value.saturating_sub(prev.session_total_tokens_sent)
                        } else {
                            0
                        }
                    }),
                )
            }
        } else {
            (
                session_requests,
                session_savings_usd,
                session_tokens_saved,
                session_actual_cost_usd.unwrap_or(0.0),
                session_total_tokens_sent.unwrap_or(0),
            )
        };
        if reset_detected {
            self.session_savings_history.clear();
        }
        if reset_detected || sent_basis_changed {
            // Re-seed the sent series on the new basis: its old points would
            // hold the new readings below them forever.
            self.session_new_input_history.clear();
        }
        self.session_savings_history =
            merge_session_savings_history(&self.session_savings_history, &stats.savings_history);
        // Sample the cumulative new-input scalar into its own series, pinned to
        // the proxy's latest request timestamp so it buckets alongside the saved
        // series. One point per poll: between polls the proxy may have handled
        // several requests, so a hop across an hour boundary lumps that gap's
        // sent tokens into the later hour (sub-poll fuzz; the saved numerator
        // stays exact because the proxy reports it per request).
        if let Some(sent_total) = session_total_tokens_sent {
            let sampled_at = stats
                .savings_history
                .last()
                .map(|point| point.timestamp)
                .unwrap_or_else(Utc::now);
            self.session_new_input_history = merge_session_savings_history(
                &self.session_new_input_history,
                &[HeadroomSavingsHistoryPoint {
                    timestamp: sampled_at,
                    total_tokens_saved: sent_total,
                }],
            );
        }

        let mut current_session_hourly_buckets = derive_session_hourly_buckets(
            stats,
            &self.session_savings_history,
            &self.session_new_input_history,
        );
        // `persist_state` prunes hours past retention from the diff baseline
        // while the session history still derives them, so every later poll
        // read them as new and added them to their day again. Drop them from
        // both sides with one cutoff: days already banked stay as they are.
        if !first_observation && !reset_detected {
            if let Some(cutoff) = self.hourly_cutoff(&current_session_hourly_buckets) {
                current_session_hourly_buckets.retain(|(key, _)| key.as_str() >= cutoff.as_str());
                self.session_hourly_buckets
                    .retain(|key, _| key.as_str() >= cutoff.as_str());
            }
        }
        let previous_session_hourly_buckets = self.session_hourly_buckets.clone();
        let current_session_hourly_buckets_map = current_session_hourly_buckets
            .iter()
            .cloned()
            .collect::<BTreeMap<_, _>>();
        let session_buckets_changed = !current_session_hourly_buckets.is_empty()
            && current_session_hourly_buckets_map != previous_session_hourly_buckets;
        let delta_hourly_buckets = if first_observation || reset_detected {
            current_session_hourly_buckets.clone()
        } else {
            diff_hourly_buckets(
                &previous_session_hourly_buckets,
                &current_session_hourly_buckets,
            )
        };

        self.session_requests = session_requests;
        self.session_estimated_savings_usd = session_savings_usd;
        self.session_estimated_tokens_saved = session_tokens_saved;
        self.session_savings_pct = stats.session_savings_pct.unwrap_or(0.0);
        if reset_detected || sent_basis_changed {
            self.display_session_baseline = None;
        } else if rollover_display_session {
            self.display_session_baseline = previous.clone();
        }

        let changed = delta_requests > 0
            || delta_tokens > 0
            || delta_total_tokens_sent > 0
            || delta_usd > 0.000_001
            || delta_actual_cost_usd > 0.000_001
            || session_buckets_changed;
        if delta_requests > 0 || delta_tokens > 0 || delta_usd > 0.0 {
            self.lifetime_requests = self.lifetime_requests.saturating_add(delta_requests);
        }

        let baseline_hourly_buckets = if (first_observation || reset_detected)
            && (session_requests > 0
                || session_tokens_saved > 0
                || session_savings_usd > 0.0
                || session_total_tokens_sent.unwrap_or(0) > 0
                || session_actual_cost_usd.unwrap_or(0.0) > 0.0)
        {
            self.ingest_hourly_buckets(&current_session_hourly_buckets);
            current_session_hourly_buckets.clone()
        } else {
            Vec::new()
        };
        if !first_observation && !reset_detected && session_buckets_changed {
            self.replace_session_hourly_buckets(
                &previous_session_hourly_buckets,
                &current_session_hourly_buckets,
            );
        }
        if first_observation || reset_detected || session_buckets_changed {
            self.session_hourly_buckets = current_session_hourly_buckets_map;
        }
        if reset_detected && current_session_hourly_buckets.is_empty() {
            self.session_hourly_buckets.clear();
        }

        self.last_observation = Some(SavingsObservation {
            session_requests,
            session_estimated_savings_usd: session_savings_usd,
            session_estimated_tokens_saved: session_tokens_saved,
            // Held on an idle poll so it serializes unchanged and
            // `persist_state` can skip the rewrite. Nothing reads it as a
            // poll clock: it is only the pre-`last_activity_at` fallback.
            observed_at: if changed {
                Utc::now()
            } else {
                previous
                    .as_ref()
                    .map_or_else(Utc::now, |prev| prev.observed_at)
            },
            last_activity_at: Some(if changed {
                Utc::now()
            } else {
                previous
                    .as_ref()
                    .map(|prev| prev.last_activity_at())
                    .unwrap_or_else(Utc::now)
            }),
            session_actual_cost_usd: session_actual_cost_usd.unwrap_or(
                previous
                    .as_ref()
                    .map_or(0.0, |prev| prev.session_actual_cost_usd),
            ),
            session_total_tokens_sent: session_total_tokens_sent.unwrap_or(
                previous
                    .as_ref()
                    .map_or(0, |prev| prev.session_total_tokens_sent),
            ),
            sent_is_forwarded: if session_total_tokens_sent.is_some() {
                Some(stats.session_sent_is_forwarded)
            } else {
                previous.as_ref().and_then(|prev| prev.sent_is_forwarded)
            },
        });

        let now = std::time::Instant::now();
        let has_any_value = session_requests > 0
            || session_tokens_saved > 0
            || session_savings_usd > 0.0
            || session_total_tokens_sent.unwrap_or(0) > 0
            || session_actual_cost_usd.unwrap_or(0.0) > 0.0;
        let should_write = has_any_value
            && (first_observation
                || reset_detected
                || (changed
                    && self
                        .last_written_at
                        .is_none_or(|t| now.duration_since(t).as_secs() >= 60)));
        if should_write {
            self.last_written_at = Some(now);
            if first_observation || reset_detected {
                for record in build_hourly_backfill_records(
                    &baseline_hourly_buckets,
                    session_requests,
                    session_savings_usd,
                    session_tokens_saved,
                    session_actual_cost_usd.unwrap_or(0.0),
                    session_total_tokens_sent.unwrap_or(0),
                ) {
                    let _ = self.append_record(&record);
                }
            } else {
                if baseline_hourly_buckets.is_empty()
                    && delta_requests == 0
                    && delta_hourly_buckets.is_empty()
                {
                } else if baseline_hourly_buckets.is_empty() {
                    let record = SavingsRecord {
                        schema_version: 7,
                        id: Uuid::new_v4().to_string(),
                        observed_at: Utc::now(),
                        day_key: local_day_key(Local::now()),
                        hour_key: local_hour_key(Local::now()),
                        session_requests,
                        session_estimated_savings_usd: session_savings_usd,
                        session_estimated_tokens_saved: session_tokens_saved,
                        session_actual_cost_usd: session_actual_cost_usd.unwrap_or(0.0),
                        session_total_tokens_sent: session_total_tokens_sent.unwrap_or(0),
                        delta_requests,
                        delta_estimated_savings_usd: 0.0,
                        delta_estimated_tokens_saved: 0,
                        delta_actual_cost_usd: 0.0,
                        delta_total_tokens_sent: 0,
                        source: "headroom_dashboard".into(),
                    };
                    let _ = self.append_record(&record);
                } else {
                    for record in build_hourly_delta_records(
                        &baseline_hourly_buckets,
                        session_requests,
                        session_savings_usd,
                        session_tokens_saved,
                        session_actual_cost_usd.unwrap_or(0.0),
                        session_total_tokens_sent.unwrap_or(0),
                        delta_requests,
                    ) {
                        let _ = self.append_record(&record);
                    }
                }
            }
        }
        let _ = self.persist_state();

        Some(self.snapshot())
    }

    fn ingest_hourly_buckets(&mut self, buckets: &[(String, DailySavingsBucket)]) {
        for (hour_key, bucket) in buckets {
            self.add_hourly_delta(
                hour_key,
                bucket.estimated_savings_usd,
                bucket.estimated_tokens_saved,
                bucket.actual_cost_usd,
                bucket.total_tokens_sent,
                bucket.new_input_tokens,
            );
            self.add_daily_delta(
                &day_key_from_hour_key(hour_key),
                bucket.estimated_savings_usd,
                bucket.estimated_tokens_saved,
                bucket.actual_cost_usd,
                bucket.total_tokens_sent,
                bucket.new_input_tokens,
            );
        }
    }

    fn replace_session_hourly_buckets(
        &mut self,
        previous: &BTreeMap<String, DailySavingsBucket>,
        current: &[(String, DailySavingsBucket)],
    ) {
        for (hour_key, bucket) in previous {
            self.subtract_hourly_delta(
                hour_key,
                bucket.estimated_savings_usd,
                bucket.estimated_tokens_saved,
                bucket.actual_cost_usd,
                bucket.total_tokens_sent,
                bucket.new_input_tokens,
            );
            self.subtract_daily_delta(
                &day_key_from_hour_key(hour_key),
                bucket.estimated_savings_usd,
                bucket.estimated_tokens_saved,
                bucket.actual_cost_usd,
                bucket.total_tokens_sent,
                bucket.new_input_tokens,
            );
        }
        self.ingest_hourly_buckets(current);
    }

    fn add_daily_delta(
        &mut self,
        day_key: &str,
        usd: f64,
        tokens: u64,
        actual_cost_usd: f64,
        total_tokens_sent: u64,
        new_input_tokens: u64,
    ) {
        if usd <= 0.0 && tokens == 0 && actual_cost_usd <= 0.0 && total_tokens_sent == 0 {
            return;
        }
        let entry = self.daily_savings.entry(day_key.to_string()).or_default();
        entry.estimated_savings_usd += usd.max(0.0);
        entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_add(tokens);
        entry.actual_cost_usd += actual_cost_usd.max(0.0);
        entry.total_tokens_sent = entry.total_tokens_sent.saturating_add(total_tokens_sent);
        entry.new_input_tokens = entry.new_input_tokens.saturating_add(new_input_tokens);
    }

    fn subtract_daily_delta(
        &mut self,
        day_key: &str,
        usd: f64,
        tokens: u64,
        actual_cost_usd: f64,
        total_tokens_sent: u64,
        new_input_tokens: u64,
    ) {
        let mut should_remove = false;
        if let Some(entry) = self.daily_savings.get_mut(day_key) {
            entry.estimated_savings_usd = (entry.estimated_savings_usd - usd.max(0.0)).max(0.0);
            entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_sub(tokens);
            entry.actual_cost_usd = (entry.actual_cost_usd - actual_cost_usd.max(0.0)).max(0.0);
            entry.total_tokens_sent = entry.total_tokens_sent.saturating_sub(total_tokens_sent);
            entry.new_input_tokens = entry.new_input_tokens.saturating_sub(new_input_tokens);
            should_remove = entry.estimated_savings_usd <= 0.0
                && entry.estimated_tokens_saved == 0
                && entry.actual_cost_usd <= 0.0
                && entry.total_tokens_sent == 0
                && entry.output_tokens_saved == 0
                && entry.output_savings_usd <= 0.0;
        }
        if should_remove {
            self.daily_savings.remove(day_key);
        }
    }

    fn add_hourly_delta(
        &mut self,
        hour_key: &str,
        usd: f64,
        tokens: u64,
        actual_cost_usd: f64,
        total_tokens_sent: u64,
        new_input_tokens: u64,
    ) {
        if usd <= 0.0 && tokens == 0 && actual_cost_usd <= 0.0 && total_tokens_sent == 0 {
            return;
        }
        let entry = self.hourly_savings.entry(hour_key.to_string()).or_default();
        entry.estimated_savings_usd += usd.max(0.0);
        entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_add(tokens);
        entry.actual_cost_usd += actual_cost_usd.max(0.0);
        entry.total_tokens_sent = entry.total_tokens_sent.saturating_add(total_tokens_sent);
        entry.new_input_tokens = entry.new_input_tokens.saturating_add(new_input_tokens);
    }

    fn subtract_hourly_delta(
        &mut self,
        hour_key: &str,
        usd: f64,
        tokens: u64,
        actual_cost_usd: f64,
        total_tokens_sent: u64,
        new_input_tokens: u64,
    ) {
        let mut should_remove = false;
        if let Some(entry) = self.hourly_savings.get_mut(hour_key) {
            entry.estimated_savings_usd = (entry.estimated_savings_usd - usd.max(0.0)).max(0.0);
            entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_sub(tokens);
            entry.actual_cost_usd = (entry.actual_cost_usd - actual_cost_usd.max(0.0)).max(0.0);
            entry.total_tokens_sent = entry.total_tokens_sent.saturating_sub(total_tokens_sent);
            entry.new_input_tokens = entry.new_input_tokens.saturating_sub(new_input_tokens);
            should_remove = entry.estimated_savings_usd <= 0.0
                && entry.estimated_tokens_saved == 0
                && entry.actual_cost_usd <= 0.0
                && entry.total_tokens_sent == 0
                && entry.output_tokens_saved == 0
                && entry.output_savings_usd <= 0.0;
        }
        if should_remove {
            self.hourly_savings.remove(hour_key);
        }
    }

    fn append_record(&self, record: &SavingsRecord) -> Result<()> {
        // Append-only and never read back, so unrotated it grows ~50-100 MB/yr
        // on heavy use. Rotate at 10 MB, keeping one generation for recovery.
        // ponytail: single .1 generation; add numbered rotation if the archive
        // ever gains a reader.
        const MAX_RECORDS_BYTES: u64 = 10 * 1024 * 1024;
        if std::fs::metadata(&self.records_path)
            .map(|m| m.len() > MAX_RECORDS_BYTES)
            .unwrap_or(false)
        {
            let rotated = self.records_path.with_extension("jsonl.1");
            // direct-write: rotates Headroom's own log; a rename, not a rewrite
            let _ = std::fs::rename(&self.records_path, rotated);
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.records_path)
            .with_context(|| format!("opening {}", self.records_path.display()))?;
        let serialized = serde_json::to_string(record).context("serializing savings record")?;
        use std::io::Write;
        file.write_all(serialized.as_bytes())
            .with_context(|| format!("writing {}", self.records_path.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("writing {}", self.records_path.display()))?;
        Ok(())
    }

    /// Bucket the poll-over-poll delta of the output shaper's durable
    /// cumulative counters into the local day/hour sample maps. Between polls
    /// several requests may land; the whole gap is attributed to the sampling
    /// moment (same tradeoff as `session_new_input_history`).
    ///
    /// The invariant is that a counter that goes backwards may cost us a
    /// sample but must never manufacture one. The baseline counter is the
    /// judge: it only grows with scored requests, so it going backwards means
    /// the ledger itself regressed. Two ways that happens:
    ///
    /// - The backend restarted onto a lagging durable checkpoint, so it
    ///   re-earns ground already banked. Holding the mark makes the catch-up
    ///   free, which is right — it was counted the first time.
    /// - The estimator was genuinely wiped and restarts near zero. Its climb
    ///   is real new work, so the mark has to rebase or the sampler goes
    ///   silent forever.
    ///
    /// `tokens_saved` falling while the baseline grows is neither: those
    /// requests produced more output than their baseline, and the negative
    /// delta is booked as-is. Holding the mark there went silent for the
    /// whole stretch, then billed all of its baseline to whichever hour saved
    /// climbed back past the mark (2026-09-30: 3.69M baseline tokens of an
    /// evening's traffic landed in one 02:00 bucket and read "Output -2%" for
    /// a day that scored 16%).
    ///
    /// Seeding matters as much as the dip. A fresh launch seeds from the
    /// higher of the live reading and the last persisted one: seeding on a
    /// regressed reading alone bills the backend's entire catch-up climb to
    /// the launch bucket (2026-08-17: 906k phantom saved tokens, ~2.8x, from
    /// one backend restart 15s after the app started).
    fn sample_output_reduction(&mut self, current: Option<(u64, u64)>) {
        let Some(current) = current else {
            return;
        };
        let previous = self.output_sample_watermark;
        // Read before the writes below clobber them: on the first poll of a
        // launch these still hold the *previous* run's last reading, which is
        // exactly what the seed needs.
        let persisted = (
            self.last_output_estimator_tokens_saved.unwrap_or(0),
            self.last_output_estimator_baseline_tokens.unwrap_or(0),
        );
        // Cache the raw reading as-is (not a high-water mark): the cold-start
        // fallback must mirror what the live path would show, including the
        // "re-seeded estimator below the bucket sum" case its caller guards.
        self.last_output_estimator_tokens_saved = Some(current.0);
        self.last_output_estimator_baseline_tokens = Some(current.1);

        let Some((prev_saved, prev_baseline)) = previous else {
            // First reading of this launch: seed, never emit. The gap since
            // the last run belongs to no bucket we can name.
            self.output_sample_watermark =
                Some((current.0.max(persisted.0), current.1.max(persisted.1)));
            return;
        };

        if current.1 < prev_baseline {
            // ponytail: "wiped" = fell below half the mark. A lagging
            // checkpoint dips by a poll's worth of work; a wipe drops to ~0.
            // Tighten if a real reset ever lands shallower than that.
            let wiped = current.1 < prev_baseline / 2;
            self.output_sample_watermark = Some(if wiped {
                current
            } else {
                (prev_saved, prev_baseline)
            });
            return;
        }

        self.output_sample_watermark = Some(current);
        let delta_saved = current.0 as i64 - prev_saved as i64;
        let delta_baseline = current.1 - prev_baseline;
        if delta_saved == 0 && delta_baseline == 0 {
            return;
        }
        record_output_sample(
            &mut self.output_daily_samples,
            &mut self.output_hourly_samples,
            delta_saved,
            delta_baseline,
        );
    }

    /// The A/B series behind the measured day chip: each poll's new shaped
    /// replies, per stratum the holdout scores, priced against that stratum's
    /// control mean of the moment, so a later control reply never re-prices a
    /// past day. The first reading of a launch, and a stratum's first
    /// scoreable reading, only seed; a stratum whose count fell (a wiped
    /// ledger) reseeds the same way.
    fn sample_output_holdout(
        &mut self,
        current: Option<HashMap<String, crate::output_savings::HoldoutStratum>>,
    ) {
        let Some(current) = current else {
            return;
        };
        let marks = current
            .iter()
            .map(|(key, s)| (key.clone(), (s.shaped_replies, s.shaped_tokens)))
            .collect();
        let Some(previous) = self.output_ab_watermark.replace(marks) else {
            return;
        };
        let (mut saved, mut baseline) = (0.0, 0.0);
        for (key, stratum) in &current {
            let Some(&(replies, tokens)) = previous.get(key) else {
                continue;
            };
            if stratum.shaped_replies <= replies {
                continue;
            }
            let new_replies = (stratum.shaped_replies - replies) as f64;
            saved += new_replies * stratum.control_mean - (stratum.shaped_tokens - tokens);
            baseline += new_replies * stratum.control_mean;
        }
        if baseline < 1.0 {
            return;
        }
        record_output_sample(
            &mut self.output_ab_daily_samples,
            &mut self.output_ab_hourly_samples,
            saved.round() as i64,
            baseline.round() as u64,
        );
    }

    /// A readable ledger that scores no strata convicts this machine's entire
    /// sampled output series. Scoreability only grows -- the verbosity
    /// baseline is seeded once and never relearned, control accumulators only
    /// accumulate, and the qualifying thresholds are constants -- so a machine
    /// unscoreable today was unscoreable when every existing bucket was
    /// recorded, and an unscoreable local estimate never emits samples. The
    /// only possible source is therefore the backend-figure fallback that
    /// shipped through 0.9.7-rc (global-mean credit; the Windows "Output
    /// -100%" chip), so the buckets are dropped rather than kept as history.
    /// The cold-start estimator cache and the watermark go with them: both
    /// were seeded from the same credited cumulative, and a mark parked at
    /// that larger figure would silence the sampler long after the control
    /// arm makes this machine scoreable. Runs every poll; a no-op once clean.
    fn drop_unscoreable_output_samples(&mut self) {
        if self.output_daily_samples.is_empty()
            && self.output_hourly_samples.is_empty()
            && self.last_output_estimator_tokens_saved.is_none()
            && self.last_output_estimator_baseline_tokens.is_none()
            && self.output_sample_watermark.is_none()
        {
            return;
        }
        log::info!(
            "output ledger scores no strata; dropping {} daily / {} hourly sampled buckets recorded by the retired backend-figure fallback",
            self.output_daily_samples.len(),
            self.output_hourly_samples.len()
        );
        self.output_daily_samples.clear();
        self.output_hourly_samples.clear();
        self.last_output_estimator_tokens_saved = None;
        self.last_output_estimator_baseline_tokens = None;
        self.output_sample_watermark = None;
    }

    fn persisted_state(&self) -> PersistedSavingsState {
        PersistedSavingsState {
            schema_version: 3,
            session_requests: self.session_requests,
            session_estimated_savings_usd: self.session_estimated_savings_usd,
            session_estimated_tokens_saved: self.session_estimated_tokens_saved,
            session_savings_pct: self.session_savings_pct,
            lifetime_requests: self.lifetime_requests,
            lifetime_token_milestone_high_water: Some(self.lifetime_token_milestone_high_water),
            lifetime_tool_schema_tokens_saved: self.lifetime_tool_schema_tokens_saved,
            last_observation: self.last_observation.clone(),
            display_session_baseline: self.display_session_baseline.clone(),
            session_savings_history: self.session_savings_history.clone(),
            session_new_input_history: self.session_new_input_history.clone(),
            session_hourly_buckets: self.session_hourly_buckets.clone(),
            daily_savings: self.daily_savings.clone(),
            hourly_savings: self.hourly_savings.clone(),
            output_daily_samples: self.output_daily_samples.clone(),
            output_hourly_samples: self.output_hourly_samples.clone(),
            output_ab_daily_samples: self.output_ab_daily_samples.clone(),
            output_ab_hourly_samples: self.output_ab_hourly_samples.clone(),
            tool_schema_daily_samples: self.tool_schema_daily_samples.clone(),
            tool_schema_hourly_samples: self.tool_schema_hourly_samples.clone(),
            last_output_estimator_tokens_saved: self.last_output_estimator_tokens_saved,
            last_output_estimator_baseline_tokens: self.last_output_estimator_baseline_tokens,
            output_sample_series_version: OUTPUT_SAMPLE_SERIES_VERSION,
        }
    }

    /// Drop hourly buckets older than this many days before persisting. The
    /// dashboard's hourly charts only look back days, not months, while the
    /// map otherwise grows by up to 24 keys/day forever — and the whole file
    /// is rewritten on every observe tick, so its size is a per-minute I/O
    /// cost. Daily buckets are kept indefinitely (365/year is nothing).
    const HOURLY_RETENTION_DAYS: i64 = 30;

    /// Oldest day key hourly retention keeps, counted over the hourly maps
    /// plus `extra` (hour keys about to join them). Shared by the prune and by
    /// `observe`, so the session diff baseline and the buckets derived from
    /// the session history always cover the same hours.
    fn hourly_cutoff(&self, extra: &[(String, DailySavingsBucket)]) -> Option<String> {
        // Anchor retention to the newest bucket rather than the wall clock so
        // a returning user's charts don't vanish before new data arrives.
        let latest_day = self
            .hourly_savings
            .keys()
            .chain(self.session_hourly_buckets.keys())
            .chain(extra.iter().map(|(key, _)| key))
            .filter_map(|key| key.get(..10))
            .max()
            .and_then(|day| chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok())?;
        Some(
            (latest_day - chrono::Duration::days(Self::HOURLY_RETENTION_DAYS))
                .format("%Y-%m-%d")
                .to_string(),
        )
    }

    fn prune_hourly_savings(&mut self) {
        let Some(cutoff) = self.hourly_cutoff(&[]) else {
            return;
        };
        // Keys are "YYYY-MM-DDTHH:00", so day-key prefix comparison is date order.
        self.hourly_savings
            .retain(|key, _| key.as_str() >= cutoff.as_str());
        self.session_hourly_buckets
            .retain(|key, _| key.as_str() >= cutoff.as_str());
        self.output_hourly_samples
            .retain(|key, _| key.as_str() >= cutoff.as_str());
        self.output_ab_hourly_samples
            .retain(|key, _| key.as_str() >= cutoff.as_str());
        self.tool_schema_hourly_samples
            .retain(|key, _| key.as_str() >= cutoff.as_str());
    }

    fn persist_state(&mut self) -> Result<()> {
        self.prune_hourly_savings();
        let Some(state_path) = &self.state_path else {
            return Ok(());
        };
        // Compact (not pretty) JSON: this is a machine-read file rewritten on
        // every observe tick that changes it; pretty-printing roughly doubled
        // the write.
        let serialized =
            serde_json::to_vec(&self.persisted_state()).context("serializing savings state")?;
        if serialized == self.last_persisted {
            return Ok(());
        }
        // Temp+rename: a crash/power loss mid-write used to leave truncated
        // JSON that the next launch silently replaced with a fresh tracker.
        crate::client_adapters::atomic_write(state_path, &serialized)
            .with_context(|| format!("writing {}", state_path.display()))?;
        self.last_persisted = serialized;
        Ok(())
    }
}

/// The Monday of the week that contains `d`, or `d` itself if it already is
/// a Monday. Used by the weekly recap: the recap for `d` covers the 7 days
/// ending the day before this Monday.
fn most_recent_monday(d: chrono::NaiveDate) -> chrono::NaiveDate {
    let days_past = d.weekday().num_days_from_monday() as u64;
    d.checked_sub_days(chrono::Days::new(days_past))
        .unwrap_or(d)
}

/// Sums local-hour-keyed buckets over the local days `start..=end`.
fn aggregate_weekly_totals(
    hourly_savings: &BTreeMap<String, DailySavingsBucket>,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
) -> WeeklyTotals {
    let start_key = format!("{}T00:00", start.format("%Y-%m-%d"));
    let end_key = format!("{}T23:59", end.format("%Y-%m-%d"));
    let mut total_tokens_saved: u64 = 0;
    let mut total_savings_usd: f64 = 0.0;
    let mut active_days = HashSet::new();
    for (hour_key, bucket) in hourly_savings.range(start_key..=end_key) {
        if bucket.is_active() {
            active_days.insert(day_key_from_hour_key(hour_key));
        }
        total_tokens_saved = total_tokens_saved.saturating_add(bucket.estimated_tokens_saved);
        total_savings_usd += bucket.estimated_savings_usd;
    }
    WeeklyTotals {
        total_tokens_saved,
        total_savings_usd,
        active_days: active_days.len() as u32,
    }
}

fn lifetime_token_milestones_crossed(previous_total: u64, current_total: u64) -> Vec<u64> {
    if current_total <= previous_total {
        return Vec::new();
    }

    let mut milestones = FIRST_LIFETIME_TOKEN_MILESTONES
        .into_iter()
        .filter(|threshold| previous_total < *threshold && current_total >= *threshold)
        .collect::<Vec<_>>();

    let first_repeating_index = previous_total / REPEATING_LIFETIME_TOKEN_MILESTONE_STEP + 1;
    let last_repeating_index = current_total / REPEATING_LIFETIME_TOKEN_MILESTONE_STEP;
    for index in first_repeating_index..=last_repeating_index {
        milestones.push(index.saturating_mul(REPEATING_LIFETIME_TOKEN_MILESTONE_STEP));
    }

    milestones
}

/// Rebuild a best-effort `PersistedSavingsState` from the append-only
/// savings-records.jsonl (current + one rotated generation) by summing each
/// record's observation deltas into day/hour buckets. Used only when
/// savings-state.json is missing or nothing could be salvaged from it: the
/// records hold little more than each backend session's first-poll backfill.
/// Session state is not recoverable (and doesn't matter across a restart);
/// the milestone high-water is seeded from the rebuilt total.
fn rebuild_persisted_savings_from_records(records_path: &Path) -> Option<PersistedSavingsState> {
    let mut daily: BTreeMap<String, DailySavingsBucket> = BTreeMap::new();
    let mut hourly: BTreeMap<String, DailySavingsBucket> = BTreeMap::new();
    let mut lifetime_requests: usize = 0;
    let mut any = false;

    // Rotated generation first (older records), then the live file.
    for path in [
        records_path.with_extension("jsonl.1"),
        records_path.to_path_buf(),
    ] {
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in contents.lines() {
            let Ok(record) = serde_json::from_str::<SavingsRecord>(line) else {
                continue; // tolerate a torn tail line or legacy garbage
            };
            // Pre-v5 records lack hour keys and use older delta semantics.
            if record.schema_version < 5 || record.day_key.is_empty() {
                continue;
            }
            any = true;
            lifetime_requests = lifetime_requests.saturating_add(record.delta_requests);
            let bucket = daily.entry(record.day_key.clone()).or_default();
            bucket.estimated_savings_usd += record.delta_estimated_savings_usd.max(0.0);
            bucket.estimated_tokens_saved = bucket
                .estimated_tokens_saved
                .saturating_add(record.delta_estimated_tokens_saved);
            bucket.actual_cost_usd += record.delta_actual_cost_usd.max(0.0);
            bucket.total_tokens_sent = bucket
                .total_tokens_sent
                .saturating_add(record.delta_total_tokens_sent);
            if !record.hour_key.is_empty() {
                let bucket = hourly.entry(record.hour_key.clone()).or_default();
                bucket.estimated_savings_usd += record.delta_estimated_savings_usd.max(0.0);
                bucket.estimated_tokens_saved = bucket
                    .estimated_tokens_saved
                    .saturating_add(record.delta_estimated_tokens_saved);
                bucket.actual_cost_usd += record.delta_actual_cost_usd.max(0.0);
                bucket.total_tokens_sent = bucket
                    .total_tokens_sent
                    .saturating_add(record.delta_total_tokens_sent);
            }
        }
    }

    if !any {
        return None;
    }
    let rebuilt_token_total: u64 = daily.values().map(|b| b.estimated_tokens_saved).sum();
    Some(PersistedSavingsState {
        schema_version: 3,
        lifetime_requests,
        lifetime_token_milestone_high_water: Some(rebuilt_token_total),
        daily_savings: daily,
        hourly_savings: hourly,
        ..Default::default()
    })
}

/// `Err` only when the file exists but could not be read (twice): the caller
/// must then leave it alone. Unparsable or schema-mismatched bytes are backed
/// up for recovery and their format-agnostic fields salvaged.
fn load_persisted_savings_state(path: &Path) -> Result<Option<PersistedSavingsState>> {
    let bytes = match read_state_file(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let backup = match serde_json::from_slice::<PersistedSavingsState>(&bytes) {
        Ok(persisted) if persisted.schema_version == 3 => return Ok(Some(persisted)),
        // Unknown schema (e.g. downgrade after a bad update): preserve the
        // file — the fresh tracker's first persist would otherwise overwrite
        // the user's entire savings history with zeros.
        Ok(persisted) => {
            log::warn!(
                "{} has schema {} (expected 3); backing up and salvaging its history",
                path.display(),
                persisted.schema_version
            );
            "json.schema-mismatch"
        }
        // A corrupt file must not brick launch, but it must also not be
        // silently replaced.
        Err(err) => {
            log::warn!(
                "{} unparsable ({err}); backing up and salvaging its history",
                path.display()
            );
            "json.corrupt"
        }
    };
    let _ = crate::client_adapters::move_aside(path, &path.with_extension(backup));
    Ok(salvage_persisted_savings_state(&bytes))
}

/// The format-agnostic part of a savings-state.json that cannot be used
/// whole: day/hour history, lifetime counters and the milestone high-water.
/// Each bucket is taken on its own, so one unreadable bucket costs only
/// itself. Session state and the version-sensitive output samples are
/// dropped. None for a pre-v3 file (older semantics) or when nothing is left.
fn salvage_persisted_savings_state(bytes: &[u8]) -> Option<PersistedSavingsState> {
    fn entries<T: serde::de::DeserializeOwned>(
        map: &serde_json::Map<String, serde_json::Value>,
        key: &str,
    ) -> BTreeMap<String, T> {
        map.get(key)
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), serde_json::from_value(v.clone()).ok()?)))
            .collect()
    }
    let serde_json::Value::Object(map) = serde_json::from_slice(bytes).ok()? else {
        return None;
    };
    let number = |key: &str| map.get(key).and_then(serde_json::Value::as_u64);
    if number("schemaVersion").unwrap_or(0) < 3 {
        return None;
    }
    let salvaged = PersistedSavingsState {
        schema_version: 3,
        lifetime_requests: number("lifetimeRequests").unwrap_or(0) as usize,
        lifetime_token_milestone_high_water: number("lifetimeTokenMilestoneHighWater"),
        lifetime_tool_schema_tokens_saved: number("lifetimeToolSchemaTokensSaved").unwrap_or(0),
        daily_savings: entries(&map, "dailySavings"),
        hourly_savings: entries(&map, "hourlySavings"),
        tool_schema_daily_samples: entries(&map, "toolSchemaDailySamples"),
        tool_schema_hourly_samples: entries(&map, "toolSchemaHourlySamples"),
        ..Default::default()
    };
    (!salvaged.daily_savings.is_empty() || salvaged.lifetime_requests > 0).then_some(salvaged)
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct HeadroomSavingsHistoryPoint {
    timestamp: chrono::DateTime<Utc>,
    total_tokens_saved: u64,
}

#[derive(Debug, Default, Clone)]
struct HeadroomDashboardStats {
    session_requests: Option<usize>,
    session_estimated_savings_usd: Option<f64>,
    session_estimated_tokens_saved: Option<u64>,
    session_savings_pct: Option<f64>,
    session_actual_cost_usd: Option<f64>,
    session_total_tokens_sent: Option<u64>,
    /// True when `session_total_tokens_sent` is the total-forwarded fallback
    /// because the backend reported no new input yet. Its first cache-active
    /// request switches the figure to the far smaller new-input sum, and
    /// `observe` must not read that drop as a backend restart.
    session_sent_is_forwarded: bool,
    savings_history: Vec<HeadroomSavingsHistoryPoint>,
    output_reduction: Option<OutputReduction>,
    /// Whether the wheel's rollout gate actually enabled the output shaper
    /// (`rollout.features[name=="proxy_output_shaper"].enabled`). The desktop
    /// requests the shaper via HEADROOM_OUTPUT_SHAPER=1, but a wheel's rollout
    /// registry can block it by channel (the 0.37.0 wheel gates it to beta,
    /// silently disabling it on stable). None on wheels without the block.
    output_shaper_active: Option<bool>,
    /// Tool-definition tokens the proxy kept out of the model's context by
    /// deferring heavy tool schemas. Process-cumulative (it resets when the
    /// backend restarts), and the backend never writes it to its rollups, so
    /// the tracker accumulates the poll-over-poll delta itself.
    tool_schema_tokens_saved: Option<u64>,
    /// Auto-learning progress (`/stats` `traffic_learner`); None on backends
    /// that predate the block or when learning is disabled.
    learner_progress: Option<crate::models::LearnerProgress>,
    /// Retrieval-churn gauges: tokens the client re-read (`waste_signals`,
    /// persisted by the backend) and explicit CCR retrieve hits
    /// (`compression.ccr_retrievals`, process-scoped). Reported to the server
    /// as latest-observed values, never accumulated here.
    reread_tokens: Option<u64>,
    reread_compressed_tokens: Option<u64>,
    ccr_retrievals: Option<u64>,
}

/// Counterfactual output-token reduction from the proxy's output shaper,
/// parsed from `/stats` (`savings.by_layer.output_shaping`). `method` is
/// "estimated" (synthetic control vs a learned baseline) or "measured" (A/B
/// holdout); the percentage always carries a 95% confidence band. Only
/// populated when the proxy reports `available: true` (i.e. a baseline exists).
#[derive(Debug, Clone)]
struct OutputReduction {
    method: String,
    reduction_percent: f64,
    ci_low_percent: f64,
    ci_high_percent: f64,
    requests: u64,
    /// Lifetime output tokens the shaper's durable estimator says were never
    /// emitted. Unlike the rollup's `output_tokens_saved_delta` this survives
    /// backend restarts and covers every request since the baseline was seeded,
    /// including the period before the rollups carried the layer at all.
    tokens_saved: u64,
    /// The estimator's durable cumulative baseline (what the model would have
    /// emitted unshaped). Nothing reads it at runtime -- the per-bucket series
    /// is built from `SavingsTracker`'s own baseline field, not this one. It is
    /// parsed solely so `stats_contract_pins_every_consumed_path` asserts it,
    /// which is what catches upstream silently redefining the field on a wheel
    /// bump (see the Wheel Bump Rules in CLAUDE.md). Do not delete.
    #[allow(dead_code)]
    baseline_tokens: u64,
}

/// One provider's slice of a rollup bucket's delta, parsed from the upstream
/// `by_provider` map (`anthropic` / `openai` / `unknown`). Field names mirror the
/// bucket total; `hourly_savings` maps these to the display `ProviderSavingsPoint`.
#[derive(Debug, Default, Clone)]
struct ProviderRollupDelta {
    provider: String,
    tokens_saved: u64,
    compression_savings_usd_delta: f64,
    total_input_tokens_delta: u64,
    total_input_cost_usd_delta: f64,
    // This provider's cache slice, set only when the rollup priced its reads
    // (see `rollup_cache_fields`).
    cache_savings_usd_delta: Option<f64>,
    cache_read_cost_usd_delta: Option<f64>,
}

#[derive(Debug, Default, Clone)]
struct HeadroomSavingsRollupPoint {
    timestamp: chrono::DateTime<Utc>,
    tokens_saved: u64,
    compression_savings_usd_delta: f64,
    total_input_tokens_delta: u64,
    total_input_cost_usd_delta: f64,
    // Output-shaping deltas; absent on backends older than the layer, which
    // then read as zero and simply contribute nothing to the bucket.
    output_savings_usd_delta: f64,
    output_tokens_saved_delta: u64,
    // Cache reads inside the bucket, derived from the payload's raw `history`
    // checkpoints (the rollup series has no cache dimension). None when no
    // checkpoint fell inside the bucket.
    cache_read_tokens_delta: Option<u64>,
    // The read discount earned inside the bucket, same derivation.
    cache_savings_usd_delta: Option<f64>,
    // What those reads cost. Only the backend rollup can price them (per
    // request, by model), so when it does, all three cache fields come from
    // the rollup instead of the checkpoint derivation. None otherwise.
    cache_read_cost_usd_delta: Option<f64>,
    by_provider: Vec<ProviderRollupDelta>,
}

#[derive(Debug, Default, Clone)]
struct HeadroomSavingsHistoryResponse {
    hourly: Vec<HeadroomSavingsRollupPoint>,
    daily: Vec<HeadroomSavingsRollupPoint>,
    /// The payload's top-level `lifetime` block, when present. Carries the
    /// compression / output-shaping / cache-discount decomposition shown in
    /// the savings drill-down.
    lifetime: Option<crate::models::SavingsBreakdown>,
    /// The upstream history was point-capped, so the parser already removed the
    /// spurious against-zero leading bucket. `drop_rollup_backfill` must then
    /// leave the series alone: applying both drops eats a real day, and with
    /// only two buckets in the window it emptied the series outright.
    backfill_bucket_dropped: bool,
    /// Cumulative counter totals at the oldest raw `history` checkpoint.
    /// The rollup's leading bucket diffs that checkpoint against a zero
    /// baseline, so these totals are exactly the pre-ring history folded into
    /// that bucket: ~zero for a data dir created at the series start (a
    /// genuine first day), large when counters survived a reset or trim.
    /// None when the payload carries no raw history.
    ring_start: Option<RingStartTotals>,
    /// (output_tokens_saved, output_savings_usd) from the `lifetime` block:
    /// the durable cumulative the rollup's output deltas are diffed from.
    lifetime_output: Option<(u64, f64)>,
}

impl HeadroomSavingsHistoryResponse {
    fn daily_savings(&self) -> Vec<DailySavingsPoint> {
        self.daily
            .iter()
            .map(|point| DailySavingsPoint {
                // The backend buckets daily rollups at UTC midnight, so the
                // bucket's identity is its UTC date. Converting to Local here
                // used to relabel every bucket as the *previous* local day for
                // users west of UTC, shifting the chart and overwriting
                // genuine local-day archive buckets with another period's
                // totals.
                // ponytail: labels are UTC days; exact local-day rollups need
                // backend-side local bucketing (or reconstruction from hourly).
                date: point.timestamp.format("%Y-%m-%d").to_string(),
                estimated_savings_usd: point.compression_savings_usd_delta,
                estimated_tokens_saved: point.tokens_saved,
                tool_schema_savings_usd: 0.0,
                tool_schema_tokens_saved: 0,
                actual_cost_usd: point.total_input_cost_usd_delta,
                total_tokens_sent: point.total_input_tokens_delta,
                // Backend history has no new-input dimension: this point's
                // sent tokens are full-forwarded (cache-polluted). 0 = no coverage.
                new_input_tokens: 0,
                output_savings_usd: point.output_savings_usd_delta,
                output_tokens_saved: point.output_tokens_saved_delta,
                cache_read_tokens: point.cache_read_tokens_delta,
                cache_savings_usd: point.cache_savings_usd_delta,
                cache_read_cost_usd: point.cache_read_cost_usd_delta,
                // Filled by the sampler overlay in build_dashboard.
                output_sampled_tokens_saved: None,
                output_baseline_tokens: None,
                output_ab_tokens_saved: None,
                output_ab_baseline_tokens: None,
                utc_keyed: true,
            })
            .collect()
    }

    fn hourly_savings(&self) -> Vec<HourlySavingsPoint> {
        self.hourly_savings_keyed(|at| local_hour_key(at.with_timezone(&Local)))
    }

    /// Relabelling UTC hours as local ones maps the two UTC hours of a DST
    /// fall-back onto one key. Every consumer inserts by key, so a second
    /// point overwrote the first; the repeated hour is summed instead.
    fn hourly_savings_keyed(
        &self,
        hour_key: impl Fn(DateTime<Utc>) -> String,
    ) -> Vec<HourlySavingsPoint> {
        let points = self.hourly.iter().map(|point| HourlySavingsPoint {
            hour: hour_key(point.timestamp),
            estimated_savings_usd: point.compression_savings_usd_delta,
            estimated_tokens_saved: point.tokens_saved,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            actual_cost_usd: point.total_input_cost_usd_delta,
            total_tokens_sent: point.total_input_tokens_delta,
            // Backend history has no new-input dimension: this point's
            // sent tokens are full-forwarded (cache-polluted). 0 = no coverage.
            new_input_tokens: 0,
            output_savings_usd: point.output_savings_usd_delta,
            output_tokens_saved: point.output_tokens_saved_delta,
            cache_read_tokens: point.cache_read_tokens_delta,
            cache_savings_usd: point.cache_savings_usd_delta,
            cache_read_cost_usd: point.cache_read_cost_usd_delta,
            output_sampled_tokens_saved: None,
            output_baseline_tokens: None,
            output_ab_tokens_saved: None,
            output_ab_baseline_tokens: None,
            by_provider: point
                .by_provider
                .iter()
                .map(|p| crate::models::ProviderSavingsPoint {
                    provider: p.provider.clone(),
                    estimated_savings_usd: p.compression_savings_usd_delta,
                    estimated_tokens_saved: p.tokens_saved,
                    actual_cost_usd: p.total_input_cost_usd_delta,
                    total_tokens_sent: p.total_input_tokens_delta,
                    cache_savings_usd: p.cache_savings_usd_delta,
                    cache_read_cost_usd: p.cache_read_cost_usd_delta,
                })
                .collect(),
        });
        let mut by_hour: BTreeMap<String, HourlySavingsPoint> = BTreeMap::new();
        for p in points {
            let Some(sum) = by_hour.get_mut(&p.hour) else {
                by_hour.insert(p.hour.clone(), p);
                continue;
            };
            sum.estimated_savings_usd += p.estimated_savings_usd;
            sum.estimated_tokens_saved += p.estimated_tokens_saved;
            sum.actual_cost_usd += p.actual_cost_usd;
            sum.total_tokens_sent += p.total_tokens_sent;
            sum.output_savings_usd += p.output_savings_usd;
            sum.output_tokens_saved += p.output_tokens_saved;
            // Coverage must hold for both hours, or the sum claims a partial one.
            sum.cache_read_tokens = sum
                .cache_read_tokens
                .zip(p.cache_read_tokens)
                .map(|(a, b)| a + b);
            sum.cache_savings_usd = sum
                .cache_savings_usd
                .zip(p.cache_savings_usd)
                .map(|(a, b)| a + b);
            sum.cache_read_cost_usd = sum
                .cache_read_cost_usd
                .zip(p.cache_read_cost_usd)
                .map(|(a, b)| a + b);
            sum.by_provider.extend(p.by_provider);
        }
        by_hour.into_values().collect()
    }
}

/// How often a failing `/stats` fetch may warn. Silence is what let a 500ms
/// timeout eat three days of output-shaping samples unnoticed, but the
/// dashboard retries every 12s and `log::warn!` bridges to Sentry, so an
/// unthrottled warn would flood it.
/// The window DOUBLES per consecutive warn up to `STATS_FETCH_WARN_MAX_INTERVAL`,
/// because some causes are permanent and unfixable by any release we ship:
/// RUST-87 is a single mac whose 6767 belongs to another app, and the flat
/// 15-minute window sent 96 identical events a day from that one host with no
/// end state. A first failure still speaks immediately; only the repeats decay.
/// A SUSTAINED run of successes clears the streak, so a condition that truly
/// heals and comes back is loud again. One success is NOT enough: the common
/// starved-backend shape flaps -- a cold `/stats` rebuild crosses 15s only
/// while the proxy is busy serving a session -- so clearing on the first
/// success reset the backoff between every pair of timeouts and the streak
/// never reached 2. That is how RUST-86 sent 97 events in 2 days from a single
/// host: the flat-window volume this backoff exists to prevent. The streak
/// clears only after `STATS_FETCH_RECOVERY_WINDOW` of unbroken successes; any
/// failure restarts that run.
/// ponytail: one global slot, not per-category -- a host has one cause at a
/// time in practice; key it by category if that stops being true.
const STATS_FETCH_WARN_INTERVAL: Duration = Duration::from_secs(900);
const STATS_FETCH_WARN_MAX_INTERVAL: Duration = Duration::from_secs(6 * 3600);
/// How long `/stats` must fetch cleanly before a recovery counts as real. The
/// dashboard polls every 12s, so this is ~25 consecutive good fetches -- long
/// enough that a busy-proxy flap cannot span it, short enough that a genuine
/// fix is loud again within one sitting.
const STATS_FETCH_RECOVERY_WINDOW: Duration = Duration::from_secs(300);
/// Per-request `/stats` and `/stats-history` timeout; see
/// `fetch_headroom_dashboard_stats` for why 15s.
const STATS_FETCH_TIMEOUT_SECS: u64 = 15;
static STATS_FETCH_WARNED_AT: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
/// When the current unbroken run of successful fetches began; `None` when the
/// last fetch failed or nothing has failed yet.
/// Lock order: take `STATS_FETCH_WARNED_AT` before this one.
static STATS_FETCH_RECOVERED_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// Last successful `/stats` fetch and the intercept's request total at that
/// moment. A timeout report carries the deltas, so the fleet can tell a
/// backend that stalls on an IDLE host (the build itself, e.g. an unvendored
/// `get_recent`) from one starved by traffic (RUST-86 residual on 0.9.16).
/// Never nested with the two locks above.
static STATS_FETCH_LAST_OK: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
/// When the previous `/stats` failure happened. Never nested with the locks above.
static STATS_FETCH_LAST_FAILED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether a `/stats` failure is a lone stall that is not worth a Sentry event.
///
/// The stall context above answered it: every RUST-86 event after the 0.9.17
/// feed fix was the FIRST poll to fail after a good one (27-39s since the last
/// success), 8 of 10 with zero proxied requests in between, spread across
/// eight hosts. The dashboard serves the last good payload across one miss, so
/// the user sees nothing, and nothing in the report can say what blocked the
/// backend loop. What still reports is a timeout
/// that recurs inside `STATS_FETCH_RECOVERY_WINDOW`: a stall that persists
/// or comes back is the one the dashboard actually shows.
fn lone_stats_stall(category: &str, since_previous_failure: Option<Duration>) -> bool {
    category == "timeout"
        && since_previous_failure.is_none_or(|gap| gap >= STATS_FETCH_RECOVERY_WINDOW)
}

fn total_intercept_requests() -> u64 {
    crate::proxy_intercept::intercept_request_counts()
        .values()
        .sum()
}

/// `(seconds, requests)` since the last good fetch; `-1` for both when none
/// has succeeded this process.
fn stats_fetch_stall_context(last_ok: Option<(Instant, u64)>, requests_now: u64) -> (i64, i64) {
    match last_ok {
        Some((at, requests_then)) => (
            at.elapsed().as_secs() as i64,
            requests_now.saturating_sub(requests_then) as i64,
        ),
        None => (-1, -1),
    }
}

/// Window a warn must clear before the `streak`-th consecutive one may speak:
/// 15m, 30m, 1h, 2h, 4h, then capped. `streak` is 1-based.
fn stats_fetch_warn_interval(streak: u32) -> Duration {
    STATS_FETCH_WARN_INTERVAL
        .saturating_mul(1u32 << streak.clamp(1, 6).saturating_sub(1))
        .min(STATS_FETCH_WARN_MAX_INTERVAL)
}

/// Coarse cause class for a `/stats` failure, used as the Sentry fingerprint.
///
/// The reason is interpolated into the message and Sentry groups bridged log
/// lines by message text, so a timeout and an HTTP 404 landed in one
/// un-resolvable grab-bag (RUST-6V: 53 timeouts + 47 404s under one issue).
/// They are different bugs -- a timeout is a starved backend, a 404 is a
/// foreign or ancient server answering on 6767 -- and each needs its own
/// lifecycle. Statuses stay separate from each other for the same reason.
fn stats_fetch_failure_category(reason: &str) -> String {
    if reason.starts_with("timed out") {
        "timeout".to_string()
    } else if let Some(rest) = reason.strip_prefix("HTTP ") {
        match rest.split_whitespace().next() {
            Some(code) => format!("http-{code}"),
            None => "http".to_string(),
        }
    } else if reason.starts_with("payload had no") {
        "payload".to_string()
    } else if reason.starts_with("no local host answered") {
        "unreachable".to_string()
    } else {
        "transport".to_string()
    }
}

fn warn_stats_fetch_failed(reason: &str) {
    let category = stats_fetch_failure_category(reason);
    let previous_failure = STATS_FETCH_LAST_FAILED_AT.lock().replace(Instant::now());
    if lone_stats_stall(&category, previous_failure.map(|at| at.elapsed())) {
        // Still breaks a recovery run, but does not arm the backoff, so the
        // repeat that makes it reportable is not throttled for 15 minutes.
        *STATS_FETCH_RECOVERED_AT.lock() = None;
        log::warn!("headroom /stats fetch failed ({reason}); lone stall, not reported");
        return;
    }
    let mut last = STATS_FETCH_WARNED_AT.lock();
    // Any failure breaks the recovery run -- including one this window
    // throttles, which is still evidence the condition has not healed.
    *STATS_FETCH_RECOVERED_AT.lock() = None;
    let streak = match *last {
        Some((at, streak)) => {
            if at.elapsed() < stats_fetch_warn_interval(streak) {
                return;
            }
            streak.saturating_add(1)
        }
        None => 1,
    };
    *last = Some((Instant::now(), streak));
    drop(last);
    // A 4xx means SOMETHING answered the backend port without the backend's
    // routes, and the readyz gate cannot tell it from an ancient-but-ours
    // proxy (a 404 there deliberately counts as reachable). The listener's identity is the
    // one fact that splits "foreign squatter" from "orphaned old Headroom" --
    // RUST-87 shipped three unattributable 404s before this. Throttled to one
    // lookup per 15-minute warn window, so the lsof subprocess is free here.
    // `foreign_holder` stays false when the lookup returns None: "we could not
    // resolve the listener" is not evidence that it is someone else's, and
    // guessing wrong here silently drops a real backend fault.
    let backend = crate::backend_port::get();
    let (held_by, foreign_holder) = if category.starts_with("http-4") {
        match crate::tool_manager::listener_identity_and_ownership(backend) {
            Some((who, is_ours)) => (format!("; port {backend} is held by {who}"), !is_ours),
            None => (String::new(), false),
        }
    } else {
        (String::new(), false)
    };
    let message = format!(
        "headroom /stats fetch failed ({reason}){held_by}; dashboard loses the layers \
         only this endpoint reports (output shaping, tool schema)"
    );
    // A 4xx answered by a process that is demonstrably not ours means another
    // application owns the port on this host. Nothing we ship changes that -- the
    // backoff above was added for exactly this case (RUST-87) and only slowed
    // the bleed: one mac still sent 129 events with no end state, because a
    // throttle cannot reach zero. The user-visible remedy is freeing the port,
    // which the local log states in full; Sentry gains nothing from a repeat.
    // Our OWN backend answering 4xx is a real fault and still reports.
    //
    // Same for a backend that is not READY. RUST-86's lone post-vendor event
    // (0.9.18-rc.1) landed 1.1s after "watchdog: proxy unreachable (failure
    // 1/3)": /stats stalling is a SYMPTOM of a backend that answers nothing,
    // and the watchdog already reports that episode with diagnostics this
    // message does not have. Probing costs one 800ms request per warn window,
    // the same budget the lsof lookup above already spends. What survives the
    // gate is the fault worth a Sentry event: /stats stalling while the
    // backend is demonstrably serving.
    let backend_ready = crate::tool_manager::probe_backend_readyz_ok(backend);
    if !foreign_holder && backend_ready {
        let (secs_since_ok, requests_since_ok) =
            stats_fetch_stall_context(*STATS_FETCH_LAST_OK.lock(), total_intercept_requests());
        let tasks =
            matches!(category.as_str(), "timeout" | "transport").then(|| backend_tasks(backend));
        let stall = recent_loop_stall(
            &crate::client_adapters::home_dir()
                .join(".headroom")
                .join("logs")
                .join("loop-stall.txt"),
            std::time::SystemTime::now(),
        );
        sentry::with_scope(
            |scope| {
                scope.set_fingerprint(Some(&["stats-fetch-failed", &category]));
                scope.set_extra("secs_since_last_ok", secs_since_ok.into());
                scope.set_extra("requests_since_last_ok", requests_since_ok.into());
                if let Some(tasks) = &tasks {
                    scope.set_extra("backend_tasks", tasks.clone().into());
                }
                if let Some((age, stacks)) = &stall {
                    scope.set_extra("loop_stall_age_secs", (*age).into());
                    scope.set_extra("loop_stall_stacks", stacks.clone().into());
                }
            },
            || {
                sentry::capture_message(&message, sentry::Level::Warning);
            },
        );
    }
    // Local only: the fingerprinted capture above is the Sentry path, and the
    // bridged warn would double-report it under the old flat grouping. The
    // readiness verdict rides along so a support log still says which half of
    // the gate suppressed the event.
    log::warn!("{message} (backend_ready={backend_ready})");
}

/// The newest event-loop stall dump the sitecustomize `loop_stall_dump` wrote,
/// with its age in seconds, when it is recent enough to be the stall this
/// `/stats` timeout hit. The `/debug/tasks` snapshot is taken after the stall
/// and cannot say what blocked the loop; this is faulthandler's dump of every
/// Python thread taken during it. The serving loop runs on the main thread,
/// which faulthandler prints last, so it goes first here: the blocker is in
/// its stack unless another thread held the GIL, which is why the rest follow.
pub(crate) fn recent_loop_stall(path: &Path, now: std::time::SystemTime) -> Option<(u64, String)> {
    const FRESH: Duration = Duration::from_secs(120);
    let age = now
        .duration_since(std::fs::metadata(path).ok()?.modified().ok()?)
        .unwrap_or_default();
    if age > FRESH {
        return None;
    }
    let dump = std::fs::read_to_string(path).ok()?;
    Some((age.as_secs(), stall_dump_stacks(&dump)?))
}

/// The newest faulthandler `dump_traceback_later` dump in `dump`, main thread
/// first and capped, or `None` when it holds none.
pub(crate) fn stall_dump_stacks(dump: &str) -> Option<String> {
    const MAX_CHARS: usize = 12_000;
    // Each dump opens with `Timeout (0:00:05)!`, then one block per thread.
    let newest = &dump[dump.rfind("Timeout (")?..];
    let mut threads: Vec<&str> = newest.split_once('\n')?.1.trim().split("\n\n").collect();
    let main = threads.pop()?;
    let stacks = std::iter::once(main)
        .chain(threads)
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(stacks.chars().take(MAX_CHARS).collect())
}

/// What is piled up on the backend when a `/stats` read just failed: requests
/// queued behind one slow build read as one large `RequestResponseCycle.run_asgi`
/// count on an otherwise idle host. Empty when it does not answer inside 2s.
fn backend_tasks(port: u16) -> String {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(Duration::from_secs(2))
        .build()
        .ok()
        .and_then(|client| {
            client
                .get(format!("http://127.0.0.1:{port}/debug/tasks"))
                .send()
                .ok()
        })
        .filter(|response| response.status().is_success())
        .and_then(|response| response.text().ok())
        .map(|body| summarize_backend_tasks(&body))
        .unwrap_or_default()
}

/// The backend's `/debug/tasks` as `qualname x count`, most frequent first.
fn summarize_backend_tasks(body: &str) -> String {
    let Ok(Value::Array(tasks)) = serde_json::from_str::<Value>(body) else {
        return String::new();
    };
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in tasks
        .iter()
        .filter_map(|task| task.get("coro_qualname").and_then(Value::as_str))
    {
        *counts.entry(name).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    counts
        .iter()
        .take(12)
        .map(|(name, count)| format!("{name} x{count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Record a successful `/stats` fetch, clearing the warn backoff only once the
/// successes have been unbroken for `STATS_FETCH_RECOVERY_WINDOW`.
///
/// The window is what makes the backoff hold under a FLAPPING cause. Resetting
/// on the first success meant a host alternating timeout/success re-armed an
/// immediate warn every poll, so the streak never advanced past 1 and the
/// 15m..6h decay never applied (RUST-86).
fn note_stats_fetch_success() {
    *STATS_FETCH_LAST_OK.lock() = Some((Instant::now(), total_intercept_requests()));
    let mut warned = STATS_FETCH_WARNED_AT.lock();
    let mut recovered = STATS_FETCH_RECOVERED_AT.lock();
    if warned.is_none() {
        // No outage to recover from; keep the marker clear so the next
        // failure's first warn still speaks immediately.
        *recovered = None;
        return;
    }
    match *recovered {
        // The run has spanned the window: the cause is really gone.
        Some(since) if since.elapsed() >= STATS_FETCH_RECOVERY_WINDOW => {
            *warned = None;
            *recovered = None;
        }
        // Run in progress but too short to trust yet.
        Some(_) => {}
        // First success after a failure: start timing the run.
        None => *recovered = Some(Instant::now()),
    }
}

// A structural failure signal from the proxy, not a savings-rate canary.
// Deserialize an allowlist so request text or arbitrary extras can never enter
// Sentry through this endpoint. Empty/old-wheel payloads are simply absent.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum CacheIntegrityKind {
    TrackerReset,
    PrefixRewrite,
}

// The three `*_tokens` fields deserialize the wheel's names and serialize
// scrub-proof ones: Sentry's data scrubber nulls any extra whose KEY contains
// "token", and it recurses into nested objects, so the only three numbers that
// SIZE a rewrite (how much cache was thrown away) arrived null on every
// RUST-DP event while the message indices next to them came through.
#[derive(Debug, Deserialize, Serialize)]
struct CacheIntegrityReport {
    boot_id: String,
    count: u64,
    kind: CacheIntegrityKind,
    stable_messages: u64,
    first_changed_message: u64,
    #[serde(rename(serialize = "previously_cached_toks"))]
    previously_cached_tokens: u64,
    #[serde(rename(serialize = "cache_read_toks"))]
    cache_read_tokens: u64,
    #[serde(rename(serialize = "cache_write_toks"))]
    cache_write_tokens: u64,
}

impl CacheIntegrityReport {
    fn from_stats(body: &str) -> Option<Self> {
        let stats: Value = serde_json::from_str(body).ok()?;
        let report: Self =
            serde_json::from_value(stats.get("prefix_cache")?.get("desktop_integrity")?.clone())
                .ok()?;
        (report.boot_id.len() == 32
            && report.boot_id.bytes().all(|c| c.is_ascii_hexdigit())
            && report.count > 0
            && report.first_changed_message < report.stable_messages
            && report.cache_read_tokens < report.previously_cached_tokens
            && report.cache_write_tokens > 0)
            .then_some(report)
    }
}

#[derive(Default)]
struct CacheIntegrityReporter {
    seen: Option<(String, u64)>,
    last_reported: Option<Instant>,
}

impl CacheIntegrityReporter {
    fn should_report(&mut self, report: &CacheIntegrityReport, now: Instant) -> bool {
        if self
            .seen
            .as_ref()
            .is_some_and(|(boot, count)| boot == &report.boot_id && *count >= report.count)
        {
            return false;
        }
        self.seen = Some((report.boot_id.clone(), report.count));
        // A broken loop should create one grouped issue, not an event per turn.
        // Proxy restarts do not bypass the desktop's one-hour throttle.
        if self
            .last_reported
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(3600))
        {
            return false;
        }
        self.last_reported = Some(now);
        true
    }
}

fn report_cache_integrity(body: &str) {
    static REPORTER: Mutex<CacheIntegrityReporter> = Mutex::new(CacheIntegrityReporter {
        seen: None,
        last_reported: None,
    });
    let Some(report) = CacheIntegrityReport::from_stats(body) else {
        return;
    };
    if !REPORTER.lock().should_report(&report, Instant::now()) {
        return;
    }
    let kind = match report.kind {
        CacheIntegrityKind::TrackerReset => "tracker_reset",
        CacheIntegrityKind::PrefixRewrite => "prefix_rewrite",
    };
    sentry::with_scope(
        |scope| {
            scope.set_fingerprint(Some(&["cache-prefix-integrity", kind]));
            scope.set_tag("cache_integrity_kind", kind);
            scope.set_tag("provider", "anthropic");
            scope.set_extra(
                "cache_integrity",
                serde_json::to_value(&report).unwrap_or_default(),
            );
        },
        || {
            sentry::capture_message(
                "Headroom rewrote an unchanged cached prefix",
                sentry::Level::Warning,
            );
        },
    );
    log::info!(
        "cache-prefix-integrity: {kind}, observation {}",
        report.count
    );
}

/// Clears a fetch's in-flight flag on every exit, panics included: a stuck
/// flag would stop that fetch for the process lifetime.
struct InFlight<'a>(&'a AtomicBool);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Callers probe `/readyz` first (see `polled_headroom_stats`).
fn fetch_headroom_dashboard_stats(port: u16) -> Option<HeadroomDashboardStats> {
    // 500ms was silently fatal: `/stats` rebuilds its whole payload per call
    // and crossed half a second as history grew, so every fetch timed out and
    // the dashboard lost the layers only this endpoint reports (output
    // shaping, tool schema) while `/stats-history` kept the rest looking live.
    // `?cached=1` is the backend's dashboard fast path, but its snapshot TTL
    // (5s) is shorter than our poll interval (12s), so in practice every
    // fetch is a cold rebuild: ~3s idle, past 5s while the proxy is busy
    // serving a session (RUST-6V). 15s turns those into slow successes; a
    // fetch that still times out means the backend is genuinely starved.
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(Duration::from_secs(STATS_FETCH_TIMEOUT_SECS))
        .build()
        .ok()?;

    let hosts = ["127.0.0.1", "localhost"];
    let mut last_failure: Option<String> = None;

    for host in hosts {
        let url = format!("http://{host}:{port}/stats?cached=1");
        let response = match client.get(&url).send() {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                last_failure = Some(format!("HTTP {}", response.status()));
                continue;
            }
            // A timeout means the listener accepted and then stalled. Both host
            // names resolve to that same listener, so retrying the other alias
            // only doubles the stall inside a dashboard build.
            Err(err) if err.is_timeout() => {
                warn_stats_fetch_failed(&format!("timed out after {STATS_FETCH_TIMEOUT_SECS}s"));
                return None;
            }
            // reqwest's own text stops at "error sending request for url";
            // whether the socket was refused, reset or closed early is in the
            // source chain, which RUST-CM never carried.
            Err(err) => {
                last_failure = Some(
                    std::iter::successors(Some(&err as &dyn std::error::Error), |e| e.source())
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(": "),
                );
                continue;
            }
        };

        let body = match response.text() {
            Ok(body) => body,
            Err(err) => {
                last_failure = Some(err.to_string());
                continue;
            }
        };

        if let Some(parsed) = parse_headroom_stats_from_json(&body) {
            report_cache_integrity(&body);
            // Same body, same pass: whether the savings this parse just turned
            // into a percentage can have come out of the input it divides by.
            crate::savings_canary::observe_basis(&body);
            // Whether compression ran at all. `/stats` cannot answer this --
            // the quarantine counters are Prometheus-only -- so this rides the
            // same poll on its own throttle.
            scrape_compression_quarantine(port);
            // Only a SUSTAINED recovery resets the backoff; a lone success
            // between two timeouts must not (see STATS_FETCH_RECOVERY_WINDOW).
            note_stats_fetch_success();
            return Some(parsed);
        }
        last_failure = Some("payload had no recognised savings fields".to_string());
    }

    warn_stats_fetch_failed(last_failure.as_deref().unwrap_or("no local host answered"));
    None
}

/// How often the `/metrics` scrape behind the compression-quarantine canary
/// runs. The counters are monotonic and the canary reports once per process,
/// so the `/stats` cadence (12s) would buy nothing; five minutes still catches
/// a starving backend inside one sitting. Deliberately cheap: the scrape
/// measured 15 KB at 1.45 ms backend-side on 2026-09-21, four orders off the
/// feed pull that caused RUST-86, but it lands on the same event loop and the
/// lesson there was that a poll's cost is what you pay, not what you read.
const QUARANTINE_SCRAPE_INTERVAL: Duration = Duration::from_secs(300);

/// Scrape `/metrics` and let the canary decide whether compression is being
/// starved. Silent on every failure: this is an observer, and a backend that
/// cannot answer a scrape has louder problems already reported elsewhere.
fn scrape_compression_quarantine(port: u16) {
    static LAST_SCRAPE: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST_SCRAPE.lock();
        if last.is_some_and(|at: Instant| at.elapsed() < QUARANTINE_SCRAPE_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }

    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return;
    };
    let Ok(response) = client
        .get(format!("http://127.0.0.1:{port}/metrics"))
        .send()
    else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    if let Ok(body) = response.text() {
        // `/health` carries the executor counters (queue wait, run seconds,
        // pool width) that say WHICH overrun this was; `/metrics` exports none
        // of them. Fetched only when the canary is about to fire, so the
        // every-five-minutes path stays exactly one scrape.
        let health = crate::savings_canary::detect_quarantine_starvation(&body)
            .and_then(|_| {
                client
                    .get(format!("http://127.0.0.1:{port}/health"))
                    .send()
                    .ok()
            })
            .filter(|response| response.status().is_success())
            .and_then(|response| response.text().ok());
        crate::savings_canary::observe_quarantine(&body, health.as_deref());
    }
}

/// Callers probe `/readyz` first (see `cached_headroom_history`).
fn fetch_headroom_savings_history(port: u16) -> Option<HeadroomSavingsHistoryResponse> {
    // Same budget as `/stats`: the backend builds this on its event loop in
    // 0.5-1.9s under ordinary traffic, so the 500ms this used to allow failed
    // most fetches and re-ran the build on every retry.
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(Duration::from_secs(STATS_FETCH_TIMEOUT_SECS))
        .build()
        .ok()?;

    let hosts = ["127.0.0.1", "localhost"];

    for host in hosts {
        let url = format!("http://{host}:{port}/stats-history");
        let response = match client.get(&url).send() {
            Ok(response) if response.status().is_success() => response,
            // Both host names reach the same listener, so retrying a stalled
            // build on the other alias only runs it twice.
            Err(err) if err.is_timeout() => return None,
            _ => continue,
        };

        let body = match response.text() {
            Ok(body) => body,
            Err(_) => continue,
        };

        if let Some(parsed) = parse_headroom_stats_history_from_json(&body) {
            return Some(parsed);
        }
    }

    None
}

/// Parse auto-learning progress from a `/stats` payload's `traffic_learner`
/// block (headroomlabs-ai/headroom#3104). Null/absent (older backend or
/// learning disabled) parses to `None`, so the UI falls back to static copy.
fn parse_learner_progress(root: &Value) -> Option<crate::models::LearnerProgress> {
    let node = value_at_path(root, &["traffic_learner"])?;
    if !node.is_object() {
        return None;
    }
    Some(crate::models::LearnerProgress {
        pending_patterns: node
            .get("pending_patterns")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        min_evidence: node
            .get("min_evidence")
            .and_then(Value::as_u64)
            .unwrap_or(5),
        patterns_saved: node
            .get("patterns_saved")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// Parse the output-shaper reduction estimate from a `/stats` payload. Lives
/// under `savings.by_layer.output_shaping`, with `tokens.output_reduction` as a
/// fallback. Returns `None` unless the proxy reports `available: true`, so the
/// dashboard hides the stat until a baseline has been seeded.
fn parse_output_reduction(root: &Value) -> Option<OutputReduction> {
    let node = value_at_path(root, &["savings", "by_layer", "output_shaping"])
        .or_else(|| value_at_path(root, &["tokens", "output_reduction"]))?;

    if !node
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }

    // A reduction is definitionally within [0, 100]. On a freshly-seeded
    // baseline the synthetic-control estimate divides by a near-zero baseline
    // and blows up (e.g. -6130%), which the dashboard renders as a
    // double-negative "Output −-6,130.7%". Treat an out-of-range estimate as
    // "baseline not ready yet" and hide the stat, same as available:false.
    // Wheel 0.38.0 (#3386) emits the block with `available: true` and
    // `method: "inactive"` when the shaper is off, so the ledger's stale
    // estimate is not advertised as a live layer. That is a non-claim, not a
    // zero-percent claim.
    if node.get("method").and_then(Value::as_str) == Some("inactive") {
        return None;
    }
    let reduction_percent = node
        .get("reduction_percent")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if !reduction_percent.is_finite() || !(0.0..=100.0).contains(&reduction_percent) {
        return None;
    }

    Some(OutputReduction {
        method: node
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("estimated")
            .to_string(),
        reduction_percent,
        ci_low_percent: node
            .get("ci_low_percent")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        ci_high_percent: node
            .get("ci_high_percent")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        requests: node.get("requests").and_then(Value::as_u64).unwrap_or(0),
        tokens_saved: node
            .get("tokens_saved")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        baseline_tokens: node
            .get("baseline_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

fn parse_headroom_stats_from_json(body: &str) -> Option<HeadroomDashboardStats> {
    let root = serde_json::from_str::<Value>(body).ok()?;

    let path_requests = value_at_path_u64(&root, &["requests", "total"])
        .and_then(|value| usize::try_from(value).ok());
    let path_tokens = value_at_path_u64(&root, &["tokens", "saved"])
        .or_else(|| value_at_path_u64(&root, &["tokens", "compression_saved"]))
        .or_else(|| value_at_path_u64(&root, &["compression", "tokens_saved"]));
    let path_usd = value_at_path_f64(&root, &["cost", "compression_savings_usd"])
        .or_else(|| value_at_path_f64(&root, &["cost", "compression_saved_usd"]))
        .or_else(|| value_at_path_f64(&root, &["compression", "savings_usd"]));
    let path_actual_cost_usd = value_at_path_f64(&root, &["cost", "total_input_cost_usd"])
        .or_else(|| value_at_path_f64(&root, &["cost", "cost_with_headroom_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "actual_input_cost_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "input_actual_cost_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "input_cost_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "actual_cost_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "actual_usd"]))
        .or_else(|| value_at_path_f64(&root, &["cost", "actual_input_usd"]));
    let path_savings_pct = value_at_path_f64(&root, &["tokens", "savings_percent"]);
    let requests = path_requests.or_else(|| {
        find_u64_key_recursive(
            &root,
            &["total_requests", "totalRequests", "requests_total"],
        )
        .and_then(|value| usize::try_from(value).ok())
    });

    let tokens = path_tokens.or_else(|| {
        find_u64_key_recursive(
            &root,
            &[
                "compressionTokensSaved",
                "compression_tokens_saved",
                "totalCompressionTokensSaved",
                "total_compression_tokens_saved",
            ],
        )
    });

    let usd = path_usd.or_else(|| {
        find_f64_key_recursive(
            &root,
            &[
                "compressionSavingsUsd",
                "compression_savings_usd",
                "compressionSavedUsd",
                "compression_saved_usd",
                "compressionCostSavedUsd",
                "compression_cost_saved_usd",
            ],
        )
    });
    // Denominator for the savings ratio = "new input" this turn only.
    // Claude Code re-sends the entire conversation every turn; the cached
    // prefix (cache_read tokens) is forwarded but Headroom deliberately never
    // compresses it -- doing so would bust the provider prefix cache for a net
    // loss. Counting those re-sent cached tokens in the denominator drove the
    // displayed ratio toward zero as sessions grew longer and caching got more
    // effective. Under provider prompt caching, genuinely-new content lands in
    // cache_write (1.25x), NOT in uncached_input -- which collapses to ~0 and
    // would blow the ratio up to ~100%. New input we can actually compress is
    // cache_write + uncached, so measure compression against that.
    let new_input_tokens = {
        let cache_write =
            value_at_path_u64(&root, &["prefix_cache", "totals", "cache_write_tokens"]);
        let uncached =
            value_at_path_u64(&root, &["prefix_cache", "totals", "uncached_input_tokens"]).or_else(
                || find_u64_key_recursive(&root, &["uncachedInputTokens", "uncached_input_tokens"]),
            );
        match (cache_write, uncached) {
            (None, None) => None,
            (write, uncached) => Some(write.unwrap_or(0).saturating_add(uncached.unwrap_or(0))),
        }
    };
    let total_after_compression = value_at_path_u64(&root, &["tokens", "input"])
        .or_else(|| value_at_path_u64(&root, &["cost", "total_input_tokens"]))
        .or_else(|| value_at_path_u64(&root, &["tokens", "actual_input_tokens"]))
        .or_else(|| value_at_path_u64(&root, &["tokens", "input_tokens"]))
        .or_else(|| value_at_path_u64(&root, &["tokens", "total_after_compression"]))
        .or_else(|| value_at_path_u64(&root, &["tokens", "after_compression"]))
        .or_else(|| value_at_path_u64(&root, &["tokens", "sent"]))
        .or_else(|| {
            find_u64_key_recursive(
                &root,
                &[
                    "actualInputTokens",
                    "actual_input_tokens",
                    "totalInputTokens",
                    "total_input_tokens",
                    "inputTokens",
                    "input_tokens",
                    "totalAfterCompression",
                    "total_after_compression",
                    "tokensSent",
                    "tokens_sent",
                    "totalTokensSent",
                    "total_tokens_sent",
                ],
            )
        });
    // Prefer new input (cache_write + uncached); fall back to total forwarded
    // tokens for proxy builds that do not report prefix-cache totals (back-compat).
    // Filter the primary to >0 *before* the fallback: new_input_tokens is
    // Some(0) on a fully-cached snapshot, and `.or` only fires on None -- without
    // this the Some(0) skips the fallback and is then dropped, losing a valid count.
    let new_input_tokens = new_input_tokens.filter(|value| *value > 0);
    let session_total_tokens_sent = new_input_tokens
        .or(total_after_compression)
        .filter(|value| *value > 0);
    let session_sent_is_forwarded =
        session_total_tokens_sent.is_some() && new_input_tokens.is_none();
    // `summary.compression` carries the process-cumulative counter. The
    // `savings.by_layer` block reports the same layer but only over the recent
    // request window, so it is a fallback for shape, not a preferred source.
    let tool_schema_tokens_saved = value_at_path_u64(
        &root,
        &["summary", "compression", "tool_schema_tokens_saved"],
    )
    .or_else(|| {
        value_at_path_u64(
            &root,
            &["savings", "by_layer", "tool_search", "tokens_saved"],
        )
    });
    // INVARIANT (set with Garm 2026-09-03; do NOT change the basis without
    // asking him first): every displayed input-savings figure is measured
    // against JUST the new input Headroom can compress, on both numerator and
    // denominator. See the banner on `newInputSavingsRate` in
    // dashboardHelpers.ts for the full rule. This denominator (new_input_tokens
    // below) is byte-identical at 0.9.2 and 0.9.4 -- the ~25%->~5% drop in that
    // era was compression collapsing on the wheel swap, NOT a denominator
    // change. A denominator change is a product decision: ask first.
    //
    // Ratio against new input: compression-only saved / (saved + new input).
    // `tokens.saved` is ALL-LAYERS -- it includes tool-schema deferral, which
    // is disjoint from the checkpoint series and never part of new input
    // (schemas ride the cached prefix) -- so subtract it; the wheel's own
    // `new_input_savings_percent` pairs compression-only the same way. The
    // proxy's `tokens.savings_percent` stays a last-resort fallback.
    let session_savings_pct = tokens
        .map(|saved| saved.saturating_sub(tool_schema_tokens_saved.unwrap_or(0)))
        .and_then(|saved| {
            session_total_tokens_sent.and_then(|sent| {
                let total_before = saved.saturating_add(sent);
                if total_before > 0 {
                    Some(saved as f64 / total_before as f64 * 100.0)
                } else {
                    None
                }
            })
        })
        .or(path_savings_pct);
    let actual_cost_usd = path_actual_cost_usd.or_else(|| {
        find_f64_key_recursive(
            &root,
            &[
                "totalInputCostUsd",
                "total_input_cost_usd",
                "costWithHeadroomUsd",
                "cost_with_headroom_usd",
                "actualInputCostUsd",
                "actual_input_cost_usd",
                "inputActualCostUsd",
                "input_actual_cost_usd",
                "inputCostUsd",
                "input_cost_usd",
                "actualCostUsd",
                "actual_cost_usd",
                "actualUsd",
                "actual_usd",
                "actualInputUsd",
                "actual_input_usd",
            ],
        )
    });
    let savings_history = value_at_path(&root, &["compression_savings_history"])
        .or_else(|| value_at_path(&root, &["compression", "savings_history"]))
        .or_else(|| value_at_path(&root, &["savings_history"]))
        .and_then(parse_savings_history)
        .unwrap_or_default();

    let output_reduction = parse_output_reduction(&root);
    // Rollout truth for the shaper: a ledger-recomputed reduction is only a
    // live claim while the wheel actually runs the shaper. Absent block => None
    // (older wheels), and the report gate stays open.
    let output_shaper_active = value_at_path(&root, &["rollout", "features"])
        .and_then(Value::as_array)
        .and_then(|features| {
            features
                .iter()
                .find(|f| f.get("name").and_then(Value::as_str) == Some("proxy_output_shaper"))
        })
        .and_then(|f| f.get("enabled").and_then(Value::as_bool));

    let learner_progress = parse_learner_progress(&root);

    // Retrieval-churn gauges. `waste_signals` is the backend's persisted
    // waste ledger; `reread_compressed` is the token volume of content a
    // client re-fetched after Headroom had compressed it away -- the direct
    // "context filled faster" churn signal. Absent on older backends.
    let reread_tokens = value_at_path_u64(&root, &["waste_signals", "reread"]);
    let reread_compressed_tokens =
        value_at_path_u64(&root, &["waste_signals", "reread_compressed"]);
    let ccr_retrievals = value_at_path_u64(&root, &["compression", "ccr_retrievals"]);

    if requests.is_none()
        && tokens.is_none()
        && usd.is_none()
        && session_total_tokens_sent.is_none()
        && actual_cost_usd.is_none()
        && output_reduction.is_none()
        && learner_progress.is_none()
    {
        None
    } else {
        Some(HeadroomDashboardStats {
            learner_progress,
            reread_tokens,
            reread_compressed_tokens,
            ccr_retrievals,
            session_requests: requests,
            session_estimated_savings_usd: usd,
            session_estimated_tokens_saved: tokens,
            session_savings_pct,
            session_actual_cost_usd: actual_cost_usd.map(|value| value.max(0.0)),
            session_total_tokens_sent,
            session_sent_is_forwarded,
            savings_history,
            output_reduction,
            output_shaper_active,
            tool_schema_tokens_saved,
        })
    }
}

/// True when the upstream stored history hit its point-count cap and older
/// checkpoints were trimmed away. In that state the oldest surviving rollup
/// bucket carries a spurious carried-over cumulative as its delta.
fn upstream_history_trimmed(root: &Value) -> bool {
    let stored = value_at_path_u64(root, &["history_summary", "stored_points"]);
    let cap = value_at_path_u64(root, &["retention", "max_history_points"]);
    matches!((stored, cap), (Some(stored), Some(cap)) if cap > 0 && stored >= cap)
}

/// Remove the oldest bucket (smallest timestamp) from a rollup series.
fn drop_oldest_rollup_bucket(series: &mut Vec<HeadroomSavingsRollupPoint>) {
    if let Some((idx, _)) = series
        .iter()
        .enumerate()
        .min_by_key(|(_, point)| point.timestamp)
    {
        series.remove(idx);
    }
}

/// Cumulative counter totals at the raw ring's oldest checkpoint. See the
/// field doc on `HeadroomSavingsHistoryResponse::ring_start`.
#[derive(Debug, Default, Clone, Copy)]
struct RingStartTotals {
    tokens_saved: u64,
    compression_savings_usd: f64,
    total_input_tokens: u64,
    total_input_cost_usd: f64,
    output_tokens_saved: u64,
    output_savings_usd: f64,
    cache_read_tokens: u64,
    cache_savings_usd: f64,
}

fn ring_start_totals(root: &Value) -> Option<RingStartTotals> {
    let Some(Value::Array(items)) = value_at_path(root, &["history"]) else {
        return None;
    };
    items
        .iter()
        .filter_map(|item| {
            let map = item.as_object()?;
            let timestamp = map
                .get("timestamp")
                .and_then(|value| value.as_str())
                .and_then(parse_history_timestamp)?;
            Some((timestamp, map))
        })
        .min_by_key(|(timestamp, _)| *timestamp)
        .map(|(_, map)| RingStartTotals {
            tokens_saved: map
                .get("total_tokens_saved")
                .and_then(parse_u64_value)
                .unwrap_or(0),
            compression_savings_usd: map
                .get("compression_savings_usd")
                .and_then(parse_f64_value)
                .unwrap_or(0.0),
            total_input_tokens: map
                .get("total_input_tokens")
                .and_then(parse_u64_value)
                .unwrap_or(0),
            total_input_cost_usd: map
                .get("total_input_cost_usd")
                .and_then(parse_f64_value)
                .unwrap_or(0.0),
            output_tokens_saved: map
                .get("output_tokens_saved")
                .and_then(parse_u64_value)
                .unwrap_or(0),
            output_savings_usd: map
                .get("output_savings_usd")
                .and_then(parse_f64_value)
                .unwrap_or(0.0),
            cache_read_tokens: map
                .get("cache_read_tokens")
                .and_then(parse_u64_value)
                .unwrap_or(0),
            cache_savings_usd: map
                .get("cache_savings_usd")
                .and_then(parse_f64_value)
                .unwrap_or(0.0),
        })
}

fn parse_headroom_stats_history_from_json(body: &str) -> Option<HeadroomSavingsHistoryResponse> {
    let root = serde_json::from_str::<Value>(body).ok()?;
    let mut hourly = value_at_path(&root, &["series", "hourly"])
        .and_then(parse_savings_rollup_series)
        .unwrap_or_default();
    let mut daily = value_at_path(&root, &["series", "daily"])
        .and_then(parse_savings_rollup_series)
        .unwrap_or_default();

    // The rollup series carries no cache dimension, but the payload's raw
    // `history` checkpoints do (cumulative, sampled per request) — diff them
    // into per-bucket cache-read deltas and attach to the rollup points.
    // Keys are UTC (same identity as the rollup buckets; see daily_savings).
    let (daily_cache_reads, hourly_cache_reads) = derive_cache_read_deltas(&root);
    // Rollups that priced their reads already carry exact cache fields; those
    // are never mixed with the derivation.
    for point in daily
        .iter_mut()
        .filter(|p| p.cache_read_cost_usd_delta.is_none())
    {
        let delta = daily_cache_reads.get(&point.timestamp.format("%Y-%m-%d").to_string());
        point.cache_read_tokens_delta = delta.map(|d| d.read_tokens);
        point.cache_savings_usd_delta = delta.map(|d| d.savings_usd);
    }
    for point in hourly
        .iter_mut()
        .filter(|p| p.cache_read_cost_usd_delta.is_none())
    {
        let delta = hourly_cache_reads.get(&point.timestamp.format("%Y-%m-%dT%H").to_string());
        point.cache_read_tokens_delta = delta.map(|d| d.read_tokens);
        point.cache_savings_usd_delta = delta.map(|d| d.savings_usd);
    }

    // When the upstream stored history has been trimmed (point-count cap
    // reached), the backend's rollup diffs the oldest surviving checkpoint from
    // a zero baseline, dumping its entire cumulative into the first bucket's
    // delta. That produces a huge spurious spike at the window's leading edge
    // that slides forward as old checkpoints age out. Drop that boundary bucket
    // so the chart shows real per-bucket savings. Untrimmed histories (new
    // users) keep their genuine first bucket. Lifetime totals are unaffected.
    let backfill_bucket_dropped = upstream_history_trimmed(&root);
    if backfill_bucket_dropped {
        drop_oldest_rollup_bucket(&mut daily);
        drop_oldest_rollup_bucket(&mut hourly);
    }

    let lifetime = parse_savings_breakdown(&root);

    if hourly.is_empty() && daily.is_empty() && lifetime.is_none() {
        None
    } else {
        Some(HeadroomSavingsHistoryResponse {
            hourly,
            daily,
            lifetime,
            backfill_bucket_dropped,
            ring_start: ring_start_totals(&root),
            lifetime_output: value_at_path_f64(&root, &["lifetime", "output_savings_usd"]).map(
                |usd| {
                    let tokens = value_at_path_u64(&root, &["lifetime", "output_tokens_saved"]);
                    (tokens.unwrap_or(0), usd)
                },
            ),
        })
    }
}

/// Parse the `/stats-history` top-level `lifetime` block into the savings
/// decomposition. Requires `compression_savings_usd` (schema v3+); everything
/// else defaults to zero so older backends missing a field still show the
/// rows they do report. Cache savings stay a separate labelled figure — they
/// are the client's provider-cache discount, never Headroom's claim.
fn parse_savings_breakdown(root: &Value) -> Option<crate::models::SavingsBreakdown> {
    let compression_savings_usd =
        value_at_path_f64(root, &["lifetime", "compression_savings_usd"])?;
    Some(crate::models::SavingsBreakdown {
        compression_savings_usd,
        // Overwritten at render time from the merged daily buckets (see
        // `dashboard_snapshot`); this process-scoped field resets with the
        // backend and is only the fallback when no rollups exist yet.
        output_savings_usd: value_at_path_f64(root, &["lifetime", "output_savings_usd"])
            .unwrap_or(0.0),
        // The backend has no lifetime figure for this layer at all -- it only
        // reports a process-cumulative counter, which the local tracker
        // accumulates. Filled in at render time, same as the row above.
        tool_schema_savings_usd: 0.0,
        tool_schema_tokens_saved: 0,
        cache_savings_usd: value_at_path_f64(root, &["lifetime", "cache_savings_usd"])
            .unwrap_or(0.0),
        cache_read_tokens: value_at_path_u64(root, &["lifetime", "cache_read_tokens"]).unwrap_or(0),
        total_input_tokens: value_at_path_u64(root, &["lifetime", "total_input_tokens"])
            .unwrap_or(0),
        total_input_cost_usd: value_at_path_f64(root, &["lifetime", "total_input_cost_usd"])
            .unwrap_or(0.0),
        model_rates: parse_model_rates(root),
    })
}

/// Below this many requests a model's rate says more about which handful of
/// prompts it happened to see than about how well compression works on it.
const MIN_MODEL_RATE_REQUESTS: u64 = 100;

/// Per-model compression rates from the `by_model` block, best rate first.
///
/// `passthrough:*` entries are dropped: they are token-count and model-list
/// probes that carry no compressible content, so they always sit at 0% and
/// would read as failures rather than as the non-events they are.
fn parse_model_rates(root: &Value) -> Vec<crate::models::ModelSavingsRate> {
    let Some(entries) = value_at_path(root, &["by_model"]).and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rates: Vec<_> = entries
        .iter()
        .filter(|(model, _)| !model.starts_with("passthrough:"))
        .filter_map(|(model, node)| {
            let requests = value_at_path_u64(node, &["requests"])?;
            if requests < MIN_MODEL_RATE_REQUESTS {
                return None;
            }
            Some(crate::models::ModelSavingsRate {
                model: model.clone(),
                requests,
                savings_percent: value_at_path_f64(node, &["savings_percent"])?,
            })
        })
        .collect();
    // Ties break on sample size so the sturdier row leads.
    rates.sort_by(|a, b| {
        b.savings_percent
            .partial_cmp(&a.savings_percent)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.requests.cmp(&a.requests))
    });
    rates
}

fn value_at_path_u64(root: &Value, path: &[&str]) -> Option<u64> {
    let value = value_at_path(root, path)?;
    parse_u64_value(value)
}

fn value_at_path_f64(root: &Value, path: &[&str]) -> Option<f64> {
    let value = value_at_path(root, path)?;
    parse_f64_value(value)
}

fn value_at_path<'a>(root: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut current = root;
    for segment in path {
        match current {
            Value::Object(map) => {
                current = map.get(*segment)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn parse_savings_history(value: &Value) -> Option<Vec<HeadroomSavingsHistoryPoint>> {
    let Value::Array(items) = value else {
        return None;
    };
    let points = items
        .iter()
        .filter_map(parse_savings_history_point)
        .collect::<Vec<_>>();
    Some(points)
}

/// One bucket's worth of cache deltas diffed from the raw `history`
/// checkpoints: read tokens, plus the read *discount* in dollars
/// (`cache_savings_usd` = what the reads would have cost at the full input
/// rate minus the ~0.1x they did cost, so actual read cost = discount / 9 —
/// provider-priced upstream, no client-side model-price guessing).
#[derive(Debug, Default, Clone, Copy)]
struct CacheDelta {
    read_tokens: u64,
    savings_usd: f64,
}

/// Per-UTC-day and per-UTC-hour cache deltas, diffed from the raw `history`
/// checkpoints (each carries the GLOBAL cumulative `cache_read_tokens` and
/// `cache_savings_usd` at the moment of one request). Each consecutive diff is
/// attributed to the later checkpoint's bucket. The first checkpoint has no
/// predecessor and is skipped — which also avoids dumping the whole cumulative
/// into the window's leading edge on trimmed histories, mirroring
/// `drop_oldest_rollup_bucket`. Diffs clamp at zero so a counter reset can
/// only lose a sample, never produce a negative or inflated bucket.
fn derive_cache_read_deltas(
    root: &Value,
) -> (
    std::collections::HashMap<String, CacheDelta>,
    std::collections::HashMap<String, CacheDelta>,
) {
    let mut daily: std::collections::HashMap<String, CacheDelta> = std::collections::HashMap::new();
    let mut hourly: std::collections::HashMap<String, CacheDelta> =
        std::collections::HashMap::new();
    let Some(Value::Array(items)) = value_at_path(root, &["history"]) else {
        return (daily, hourly);
    };
    let mut checkpoints: Vec<(chrono::DateTime<Utc>, u64, f64)> = items
        .iter()
        .filter_map(|item| {
            let map = item.as_object()?;
            let timestamp = map
                .get("timestamp")
                .and_then(|value| value.as_str())
                .and_then(parse_history_timestamp)?;
            let cache_read = map.get("cache_read_tokens").and_then(parse_u64_value)?;
            // Older backends may lack the dollar counter; carry zero so the
            // token dimension still works and the dollar delta reads as 0.
            let cache_savings_usd = map
                .get("cache_savings_usd")
                .and_then(parse_f64_value)
                .unwrap_or(0.0);
            Some((timestamp, cache_read, cache_savings_usd))
        })
        .collect();
    checkpoints.sort_by_key(|(timestamp, _, _)| *timestamp);
    for pair in checkpoints.windows(2) {
        let (_, previous_read, previous_usd) = pair[0];
        let (timestamp, current_read, current_usd) = pair[1];
        let delta = CacheDelta {
            read_tokens: current_read.saturating_sub(previous_read),
            savings_usd: (current_usd - previous_usd).max(0.0),
        };
        for (map, key) in [
            (&mut daily, timestamp.format("%Y-%m-%d").to_string()),
            (&mut hourly, timestamp.format("%Y-%m-%dT%H").to_string()),
        ] {
            let entry = map.entry(key).or_default();
            entry.read_tokens += delta.read_tokens;
            entry.savings_usd += delta.savings_usd;
        }
    }
    (daily, hourly)
}

fn parse_savings_rollup_series(value: &Value) -> Option<Vec<HeadroomSavingsRollupPoint>> {
    let Value::Array(items) = value else {
        return None;
    };
    let points = items
        .iter()
        .filter_map(parse_savings_rollup_point)
        .collect::<Vec<_>>();
    Some(points)
}

fn parse_savings_history_point(value: &Value) -> Option<HeadroomSavingsHistoryPoint> {
    match value {
        Value::Array(items) if items.len() >= 2 => {
            let timestamp = items.first()?.as_str().and_then(parse_history_timestamp)?;
            let total_tokens_saved = parse_u64_value(items.get(1)?)?;
            Some(HeadroomSavingsHistoryPoint {
                timestamp,
                total_tokens_saved,
            })
        }
        Value::Object(map) => {
            let timestamp = map
                .get("timestamp")
                .and_then(|value| value.as_str())
                .and_then(parse_history_timestamp)?;
            let total_tokens_saved = map
                .get("total_tokens_saved")
                .or_else(|| map.get("tokens_saved"))
                .and_then(parse_u64_value)?;
            Some(HeadroomSavingsHistoryPoint {
                timestamp,
                total_tokens_saved,
            })
        }
        _ => None,
    }
}

fn parse_savings_rollup_point(value: &Value) -> Option<HeadroomSavingsRollupPoint> {
    let Value::Object(map) = value else {
        return None;
    };

    let timestamp = map
        .get("timestamp")
        .and_then(|value| value.as_str())
        .and_then(parse_history_timestamp)?;

    // Rollups that price their reads carry all three cache fields; older
    // backends carry none, and those are attached afterwards from the raw
    // history checkpoints instead.
    let (cache_read_tokens_delta, cache_savings_usd_delta, cache_read_cost_usd_delta) =
        rollup_cache_fields(value);
    Some(HeadroomSavingsRollupPoint {
        timestamp,
        cache_read_tokens_delta,
        cache_savings_usd_delta,
        cache_read_cost_usd_delta,
        tokens_saved: map
            .get("tokens_saved")
            .and_then(parse_u64_value)
            .unwrap_or_default(),
        compression_savings_usd_delta: map
            .get("compression_savings_usd_delta")
            .and_then(parse_f64_value)
            .unwrap_or_default()
            .max(0.0),
        total_input_tokens_delta: map
            .get("total_input_tokens_delta")
            .and_then(parse_u64_value)
            .unwrap_or_default(),
        total_input_cost_usd_delta: map
            .get("total_input_cost_usd_delta")
            .and_then(parse_f64_value)
            .unwrap_or_default()
            .max(0.0),
        output_savings_usd_delta: map
            .get("output_savings_usd_delta")
            .and_then(parse_f64_value)
            .unwrap_or_default()
            .max(0.0),
        output_tokens_saved_delta: map
            .get("output_tokens_saved_delta")
            .and_then(parse_u64_value)
            .unwrap_or_default(),
        by_provider: parse_rollup_by_provider(map.get("by_provider"), map.get("by_model")),
    })
}

/// Parse the upstream `by_provider` map (`{ "anthropic": { tokens_saved, ... }, ... }`)
/// into a deterministically-ordered list. Missing/empty yields an empty Vec, so
/// pre-feature buckets carry no provider breakdown.
///
/// Grok Build is served by the backend's OpenAI handler, which records every
/// request as `openai`, so Grok showed as ChatGPT Codex (user report
/// 2026-10-06). The bucket's `by_model` map has the same fields, and grok
/// models are all `grok-*`: their slice moves from `openai` to `xai`, the key
/// the display already labels Grok Build. Skipped once the backend reports
/// `xai` itself, which would otherwise count it twice.
fn parse_rollup_by_provider(
    value: Option<&Value>,
    by_model: Option<&Value>,
) -> Vec<ProviderRollupDelta> {
    let Some(Value::Object(providers)) = value else {
        return Vec::new();
    };
    let mut out: Vec<ProviderRollupDelta> = providers
        .iter()
        .map(|(provider, entry)| parse_rollup_delta(provider, entry))
        .collect();
    if !providers.contains_key("xai") {
        if let Some(openai) = out.iter_mut().find(|p| p.provider == "openai") {
            let grok = grok_rollup_delta(by_model);
            if let Some(grok) =
                grok.filter(|g| g.total_input_tokens_delta > 0 || g.tokens_saved > 0)
            {
                openai.tokens_saved = openai.tokens_saved.saturating_sub(grok.tokens_saved);
                openai.compression_savings_usd_delta = (openai.compression_savings_usd_delta
                    - grok.compression_savings_usd_delta)
                    .max(0.0);
                openai.total_input_tokens_delta = openai
                    .total_input_tokens_delta
                    .saturating_sub(grok.total_input_tokens_delta);
                openai.total_input_cost_usd_delta =
                    (openai.total_input_cost_usd_delta - grok.total_input_cost_usd_delta).max(0.0);
                let minus =
                    |a: Option<f64>, b: Option<f64>| a.zip(b).map(|(a, b)| (a - b).max(0.0));
                openai.cache_savings_usd_delta =
                    minus(openai.cache_savings_usd_delta, grok.cache_savings_usd_delta);
                openai.cache_read_cost_usd_delta = minus(
                    openai.cache_read_cost_usd_delta,
                    grok.cache_read_cost_usd_delta,
                );
                // A bucket of grok traffic alone keeps no empty Codex row.
                let emptied = openai.total_input_tokens_delta == 0 && openai.tokens_saved == 0;
                out.push(grok);
                if emptied {
                    out.retain(|p| p.provider != "openai");
                }
            }
        }
    }
    out.sort_by(|a, b| a.provider.cmp(&b.provider));
    out
}

fn parse_rollup_delta(provider: &str, entry: &Value) -> ProviderRollupDelta {
    let get_u64 = |key: &str| entry.get(key).and_then(parse_u64_value).unwrap_or_default();
    let get_f64 = |key: &str| {
        entry
            .get(key)
            .and_then(parse_f64_value)
            .unwrap_or_default()
            .max(0.0)
    };
    let cache = rollup_cache_fields(entry);
    ProviderRollupDelta {
        provider: provider.to_string(),
        tokens_saved: get_u64("tokens_saved"),
        compression_savings_usd_delta: get_f64("compression_savings_usd_delta"),
        total_input_tokens_delta: get_u64("total_input_tokens_delta"),
        total_input_cost_usd_delta: get_f64("total_input_cost_usd_delta"),
        cache_savings_usd_delta: cache.1,
        cache_read_cost_usd_delta: cache.2,
    }
}

/// The bucket's `grok-*` models summed as one `xai` slice. Cache fields stay
/// exact only when every grok model priced its reads.
fn grok_rollup_delta(by_model: Option<&Value>) -> Option<ProviderRollupDelta> {
    let Some(Value::Object(models)) = by_model else {
        return None;
    };
    let mut rows = models
        .iter()
        .filter(|(model, _)| model.to_ascii_lowercase().starts_with("grok-"))
        .map(|(_, entry)| parse_rollup_delta("xai", entry));
    let first = rows.next()?;
    Some(rows.fold(first, |mut sum, row| {
        sum.tokens_saved += row.tokens_saved;
        sum.compression_savings_usd_delta += row.compression_savings_usd_delta;
        sum.total_input_tokens_delta += row.total_input_tokens_delta;
        sum.total_input_cost_usd_delta += row.total_input_cost_usd_delta;
        sum.cache_savings_usd_delta = sum
            .cache_savings_usd_delta
            .zip(row.cache_savings_usd_delta)
            .map(|(a, b)| a + b);
        sum.cache_read_cost_usd_delta = sum
            .cache_read_cost_usd_delta
            .zip(row.cache_read_cost_usd_delta)
            .map(|(a, b)| a + b);
        sum
    }))
}

/// A rollup entry's (bucket's or provider's) cache reads, read discount and
/// read cost -- all three, or none. The backend reports the read cost as null
/// when a model-less legacy checkpoint left the reads unpriceable, and omits
/// the fields entirely before it carried them; either way the entry has no
/// exact coverage and none of the three is taken from it.
fn rollup_cache_fields(entry: &Value) -> CacheFields {
    let Some(read_cost) = entry
        .get("cache_read_cost_usd_delta")
        .and_then(parse_f64_value)
    else {
        return (None, None, None);
    };
    (
        Some(
            entry
                .get("cache_read_tokens_delta")
                .and_then(parse_u64_value)
                .unwrap_or(0),
        ),
        Some(
            entry
                .get("cache_savings_usd_delta")
                .and_then(parse_f64_value)
                .unwrap_or(0.0)
                .max(0.0),
        ),
        Some(read_cost.max(0.0)),
    )
}

fn parse_history_timestamp(text: &str) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .and_then(|timestamp| Local.from_local_datetime(&timestamp).single())
                .map(|timestamp| timestamp.with_timezone(&Utc))
        })
}

fn local_day_key(timestamp: chrono::DateTime<Local>) -> String {
    crate::storage::user_day_key(timestamp)
}

// Boundary between local tracker (pre-cutoff, authoritative) and /stats-history
// (cutoff and later, authoritative). Release builds pin to the date the schema
// stabilized; debug builds track "today" so dev sessions never fall behind the
// history source while iterating.
fn savings_history_cutoff_date() -> String {
    if cfg!(debug_assertions) {
        local_day_key(Local::now())
    } else {
        "2026-06-02".to_string()
    }
}

fn local_hour_key(timestamp: chrono::DateTime<Local>) -> String {
    timestamp.format("%Y-%m-%dT%H:00").to_string()
}

fn day_key_from_hour_key(hour_key: &str) -> String {
    hour_key.split('T').next().unwrap_or(hour_key).to_string()
}

fn should_rollover_display_session(
    last_activity_at: chrono::DateTime<Utc>,
    now: chrono::DateTime<Utc>,
) -> bool {
    let last_local = last_activity_at.with_timezone(&Local);
    let now_local = now.with_timezone(&Local);
    now_local.date_naive() > last_local.date_naive()
        && now.signed_duration_since(last_activity_at) >= chrono::Duration::hours(1)
}

fn derive_session_buckets_with_key<F>(
    stats: &HeadroomDashboardStats,
    history: &[HeadroomSavingsHistoryPoint],
    sent_history: &[HeadroomSavingsHistoryPoint],
    bucket_key_for_timestamp: F,
) -> Vec<(String, DailySavingsBucket)>
where
    F: Fn(chrono::DateTime<Local>) -> String,
{
    let total_tokens = stats.session_estimated_tokens_saved.unwrap_or(0);
    let total_usd = stats.session_estimated_savings_usd.unwrap_or(0.0).max(0.0);
    let total_tokens_sent = stats.session_total_tokens_sent.unwrap_or(0);
    let total_actual_cost_usd = stats.session_actual_cost_usd.unwrap_or(0.0).max(0.0);
    if total_tokens == 0
        && total_usd <= 0.0
        && total_tokens_sent == 0
        && total_actual_cost_usd <= 0.0
    {
        return Vec::new();
    }

    // The session saved counter is all-layers while the checkpoint series and
    // `cost.compression_savings_usd` are compression-only ("bare message
    // figure", tool_search disjoint), so proportions over the raw session
    // total dropped the tool-schema share of sent, dollars and spend on the
    // floor even at full history coverage.
    let compression_total =
        total_tokens.saturating_sub(stats.tool_schema_tokens_saved.unwrap_or(0));

    let mut buckets = BTreeMap::<String, DailySavingsBucket>::new();
    let Some(first_point) = history.first().copied() else {
        return Vec::new();
    };
    let mut previous_total = first_point.total_tokens_saved;
    let mut history_total = 0u64;

    for point in history.iter().copied().skip(1) {
        let delta_tokens = point.total_tokens_saved.saturating_sub(previous_total);
        previous_total = point.total_tokens_saved;
        if delta_tokens == 0 {
            continue;
        }
        history_total = history_total.saturating_add(delta_tokens);
        let bucket_key = bucket_key_for_timestamp(point.timestamp.with_timezone(&Local));
        let entry = buckets.entry(bucket_key).or_default();
        entry.estimated_tokens_saved = entry.estimated_tokens_saved.saturating_add(delta_tokens);
    }

    if buckets.is_empty() || history_total == 0 || history_total > total_tokens {
        return Vec::new();
    }

    if compression_total > 0 && total_usd > 0.0 {
        let usd_per_token = total_usd / compression_total as f64;
        for bucket in buckets.values_mut() {
            bucket.estimated_savings_usd = bucket.estimated_tokens_saved as f64 * usd_per_token;
        }
    }

    // Per-hour denominator. Prefer the real thing: diff the cumulative
    // new-input series (sampled once per poll) the same way as saved above.
    // A single reading only carries the session cumulative, and the first
    // sample's baseline can't be attributed to an hour — so the sampled deltas
    // only cover sent that landed *after* the app started observing this proxy
    // session. When coverage is thin (cold start, attach-to-running-proxy,
    // rolling-window truncation) fall back to the old proportional smear rather
    // than under-report; once sampling accounts for ~all session sent, use it
    // and every hour shows its true ratio instead of the session-wide one.
    let mut sampled_sent: BTreeMap<String, u64> = BTreeMap::new();
    let mut sampled_total = 0u64;
    if let Some(first_sent) = sent_history.first().copied() {
        let mut previous_sent = first_sent.total_tokens_saved;
        for point in sent_history.iter().copied().skip(1) {
            let delta_sent = point.total_tokens_saved.saturating_sub(previous_sent);
            previous_sent = point.total_tokens_saved;
            if delta_sent == 0 {
                continue;
            }
            sampled_total = sampled_total.saturating_add(delta_sent);
            let bucket_key = bucket_key_for_timestamp(point.timestamp.with_timezone(&Local));
            *sampled_sent.entry(bucket_key).or_default() += delta_sent;
        }
    }
    // ponytail: coverage threshold. 0.9 = sampled deltas must account for >=90%
    // of session sent before we trust per-hour attribution. Raise if the chart
    // flickers between smear and real early in sessions; lower to switch sooner.
    let sampling_covers_session =
        total_tokens_sent > 0 && sampled_total as f64 >= 0.9 * total_tokens_sent as f64;

    if sampling_covers_session {
        // Real per-hour sent. A bucket may appear for an hour with no saved
        // delta — an honest 0%-savings hour.
        for (bucket_key, sent) in sampled_sent {
            let bucket = buckets.entry(bucket_key).or_default();
            bucket.total_tokens_sent = sent;
            bucket.new_input_tokens = sent;
        }
    } else if compression_total > 0 && total_tokens_sent > 0 {
        // Fallback: smear the session total across buckets in proportion to
        // savings. Every hour reads the session-wide ratio, but nothing is
        // dumped or under-counted while sampling coverage is still thin.
        let keys = buckets.keys().cloned().collect::<Vec<_>>();
        for key in keys.iter() {
            let bucket = buckets.get_mut(key).expect("bucket exists");
            // Proportions over the compression-only session total: this
            // preserves the unattributable-remainder design (history covering
            // a fraction of the session attributes only that fraction of
            // sent) without the tool-schema layer skewing the fraction.
            bucket.total_tokens_sent = ((bucket.estimated_tokens_saved as u128
                * total_tokens_sent as u128)
                / compression_total as u128) as u64;
            // Same new-input scale (the session cumulative IS the new-input
            // series), just smeared: window sums stay exact, only the
            // intra-window attribution is approximate.
            bucket.new_input_tokens = bucket.total_tokens_sent;
        }
    }

    if compression_total > 0 && total_actual_cost_usd > 0.0 {
        let keys = buckets.keys().cloned().collect::<Vec<_>>();
        for key in keys.iter() {
            let bucket = buckets.get_mut(key).expect("bucket exists");
            bucket.actual_cost_usd = total_actual_cost_usd
                * (bucket.estimated_tokens_saved as f64 / compression_total as f64);
        }
    }

    buckets.into_iter().collect()
}

fn merge_session_savings_history(
    existing: &[HeadroomSavingsHistoryPoint],
    incoming: &[HeadroomSavingsHistoryPoint],
) -> Vec<HeadroomSavingsHistoryPoint> {
    let mut merged = BTreeMap::new();
    for point in existing.iter().chain(incoming.iter()) {
        merged
            .entry(point.timestamp)
            .and_modify(|value: &mut u64| *value = (*value).max(point.total_tokens_saved))
            .or_insert(point.total_tokens_saved);
    }

    // Keep the first point (the baseline the first delta is taken from) and
    // the last point of each local hour. Hourly buckets diff consecutive
    // points into the later point's hour, so an interior point only splits
    // its hour's delta in two: dropping it keeps every hour exact, and the
    // persisted history grows per hour instead of per request. Points the
    // /stats window re-delivers are dropped again on the next merge.
    // ponytail: one point per hour for the backend process's lifetime (a
    // restart clears it); trim points past hourly retention if backends ever
    // routinely live for months.
    let mut normalized = Vec::with_capacity(merged.len());
    let mut previous_total = 0u64;
    let mut previous_hour = String::new();
    for (timestamp, total_tokens_saved) in merged {
        if !normalized.is_empty() && total_tokens_saved < previous_total {
            continue;
        }
        previous_total = total_tokens_saved;
        let hour = local_hour_key(timestamp.with_timezone(&Local));
        if normalized.len() > 1 && hour == previous_hour {
            normalized.pop();
        }
        previous_hour = hour;
        normalized.push(HeadroomSavingsHistoryPoint {
            timestamp,
            total_tokens_saved,
        });
    }
    normalized
}

fn derive_session_hourly_buckets(
    stats: &HeadroomDashboardStats,
    history: &[HeadroomSavingsHistoryPoint],
    sent_history: &[HeadroomSavingsHistoryPoint],
) -> Vec<(String, DailySavingsBucket)> {
    derive_session_buckets_with_key(stats, history, sent_history, local_hour_key)
}

fn diff_hourly_buckets(
    previous: &BTreeMap<String, DailySavingsBucket>,
    current: &[(String, DailySavingsBucket)],
) -> Vec<(String, DailySavingsBucket)> {
    current
        .iter()
        .filter_map(|(hour_key, bucket)| {
            let prior = previous.get(hour_key).copied().unwrap_or_default();
            let delta = DailySavingsBucket {
                estimated_savings_usd: (bucket.estimated_savings_usd - prior.estimated_savings_usd)
                    .max(0.0),
                estimated_tokens_saved: bucket
                    .estimated_tokens_saved
                    .saturating_sub(prior.estimated_tokens_saved),
                actual_cost_usd: (bucket.actual_cost_usd - prior.actual_cost_usd).max(0.0),
                total_tokens_sent: bucket
                    .total_tokens_sent
                    .saturating_sub(prior.total_tokens_sent),
                new_input_tokens: bucket
                    .new_input_tokens
                    .saturating_sub(prior.new_input_tokens),
                output_savings_usd: (bucket.output_savings_usd - prior.output_savings_usd).max(0.0),
                output_tokens_saved: bucket
                    .output_tokens_saved
                    .saturating_sub(prior.output_tokens_saved),
                // Session observations carry no cache dimension.
                ..Default::default()
            };
            if delta.estimated_savings_usd <= 0.0
                && delta.estimated_tokens_saved == 0
                && delta.actual_cost_usd <= 0.0
                && delta.total_tokens_sent == 0
            {
                None
            } else {
                Some((hour_key.clone(), delta))
            }
        })
        .collect()
}

fn build_hourly_backfill_records(
    buckets: &[(String, DailySavingsBucket)],
    session_requests: usize,
    session_savings_usd: f64,
    session_tokens_saved: u64,
    session_actual_cost_usd: f64,
    session_total_tokens_sent: u64,
) -> Vec<SavingsRecord> {
    if buckets.is_empty() {
        return vec![SavingsRecord {
            schema_version: 7,
            id: Uuid::new_v4().to_string(),
            observed_at: Utc::now(),
            day_key: local_day_key(Local::now()),
            hour_key: local_hour_key(Local::now()),
            session_requests,
            session_estimated_savings_usd: session_savings_usd,
            session_estimated_tokens_saved: session_tokens_saved,
            session_actual_cost_usd,
            session_total_tokens_sent,
            delta_requests: session_requests,
            delta_estimated_savings_usd: 0.0,
            delta_estimated_tokens_saved: 0,
            delta_actual_cost_usd: 0.0,
            delta_total_tokens_sent: 0,
            source: "headroom_dashboard_backfill".into(),
        }];
    }

    let latest_index = buckets.len() - 1;
    buckets
        .iter()
        .enumerate()
        .map(|(index, (hour_key, bucket))| SavingsRecord {
            schema_version: 7,
            id: Uuid::new_v4().to_string(),
            observed_at: Utc::now(),
            day_key: day_key_from_hour_key(hour_key),
            hour_key: hour_key.clone(),
            session_requests: if index == latest_index {
                session_requests
            } else {
                0
            },
            session_estimated_savings_usd: if index == latest_index {
                session_savings_usd
            } else {
                0.0
            },
            session_estimated_tokens_saved: if index == latest_index {
                session_tokens_saved
            } else {
                0
            },
            session_actual_cost_usd: if index == latest_index {
                session_actual_cost_usd
            } else {
                0.0
            },
            session_total_tokens_sent: if index == latest_index {
                session_total_tokens_sent
            } else {
                0
            },
            delta_requests: if index == latest_index {
                session_requests
            } else {
                0
            },
            delta_estimated_savings_usd: bucket.estimated_savings_usd,
            delta_estimated_tokens_saved: bucket.estimated_tokens_saved,
            delta_actual_cost_usd: bucket.actual_cost_usd,
            delta_total_tokens_sent: bucket.total_tokens_sent,
            source: "headroom_dashboard_backfill".into(),
        })
        .collect()
}

fn build_hourly_delta_records(
    buckets: &[(String, DailySavingsBucket)],
    session_requests: usize,
    session_savings_usd: f64,
    session_tokens_saved: u64,
    session_actual_cost_usd: f64,
    session_total_tokens_sent: u64,
    delta_requests: usize,
) -> Vec<SavingsRecord> {
    if buckets.is_empty() {
        return Vec::new();
    }

    let latest_index = buckets.len() - 1;
    buckets
        .iter()
        .enumerate()
        .filter(|(_, (_, bucket))| bucket.actual_cost_usd > 0.0)
        .map(|(index, (hour_key, bucket))| SavingsRecord {
            schema_version: 7,
            id: Uuid::new_v4().to_string(),
            observed_at: Utc::now(),
            day_key: day_key_from_hour_key(hour_key),
            hour_key: hour_key.clone(),
            session_requests: if index == latest_index {
                session_requests
            } else {
                0
            },
            session_estimated_savings_usd: if index == latest_index {
                session_savings_usd
            } else {
                0.0
            },
            session_estimated_tokens_saved: if index == latest_index {
                session_tokens_saved
            } else {
                0
            },
            session_actual_cost_usd: if index == latest_index {
                session_actual_cost_usd
            } else {
                0.0
            },
            session_total_tokens_sent: if index == latest_index {
                session_total_tokens_sent
            } else {
                0
            },
            delta_requests: if index == latest_index {
                delta_requests
            } else {
                0
            },
            delta_estimated_savings_usd: bucket.estimated_savings_usd,
            delta_estimated_tokens_saved: bucket.estimated_tokens_saved,
            delta_actual_cost_usd: bucket.actual_cost_usd,
            delta_total_tokens_sent: bucket.total_tokens_sent,
            source: "headroom_dashboard".into(),
        })
        .collect()
}

fn find_u64_key_recursive(value: &Value, keys: &[&str]) -> Option<u64> {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if keys
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                {
                    if let Some(parsed) = parse_u64_value(v) {
                        return Some(parsed);
                    }
                }
                if let Some(found) = find_u64_key_recursive(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_u64_key_recursive(item, keys)),
        _ => None,
    }
}

fn find_f64_key_recursive(value: &Value, keys: &[&str]) -> Option<f64> {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if keys
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                {
                    if let Some(parsed) = parse_f64_value(v) {
                        return Some(parsed);
                    }
                }
                if let Some(found) = find_f64_key_recursive(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| find_f64_key_recursive(item, keys)),
        _ => None,
    }
}

fn parse_u64_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(num) => num
            .as_u64()
            .or_else(|| {
                num.as_i64()
                    .and_then(|v| if v >= 0 { Some(v as u64) } else { None })
            })
            .or_else(|| {
                num.as_f64()
                    .and_then(|v| if v >= 0.0 { Some(v as u64) } else { None })
            }),
        Value::String(text) => parse_u64_from_text(text),
        _ => None,
    }
}

fn parse_f64_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(num) => num.as_f64(),
        Value::String(text) => parse_f64_from_text(text),
        _ => None,
    }
}

fn parse_u64_from_text(text: &str) -> Option<u64> {
    let mut numeric = String::new();
    let mut started = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            numeric.push(ch);
            started = true;
            continue;
        }
        if started && (ch == ',' || ch == '_') {
            continue;
        }
        if started {
            break;
        }
    }
    if numeric.is_empty() {
        None
    } else {
        numeric.parse::<u64>().ok()
    }
}

fn parse_f64_from_text(text: &str) -> Option<f64> {
    let mut numeric = String::new();
    let mut started = false;
    for ch in text.chars() {
        let is_numeric = ch.is_ascii_digit() || ch == '.' || ch == '-';
        if is_numeric {
            numeric.push(ch);
            started = true;
            continue;
        }
        if started && (ch == ',' || ch == '_' || ch == '$' || ch.is_ascii_whitespace()) {
            continue;
        }
        if started {
            break;
        }
    }
    if numeric.is_empty() || numeric == "-" || numeric == "." {
        None
    } else {
        numeric.parse::<f64>().ok()
    }
}

pub(crate) fn headroom_proxy_reachable() -> bool {
    headroom_proxy_readyz().0
}

/// [`headroom_proxy_reachable`] plus the `/readyz` body that answered it, so
/// the status poll reads Kompress off the same request rather than a second,
/// tighter one that times out under exactly this load.
pub(crate) fn headroom_proxy_readyz() -> (bool, Option<serde_json::Value>) {
    // Status/UI boundary: tolerant by design. The tight 1.5s probe flaps red
    // under load when the backend is busy with compression/embedding,
    // even though traffic still flows ("red light, works"). Use a 5s ceiling
    // matching the watchdog's tolerance — a healthy /readyz still answers in
    // milliseconds, so the dot stays responsive; the larger budget only bites
    // when the backend is genuinely slow.
    probe_proxy_readyz(local_proxy_port(), Duration::from_secs(5))
}

/// Runtime files vanished during maintenance (RUST-MA: AV on Windows). The
/// launcher's bootstrap reinstalls them; reopening Headroom routes there.
const RUNTIME_MISSING_HINT: &str = "Some of Headroom's runtime files were removed while it was \
     updating, usually by antivirus. Reopen Headroom to reinstall them. If this keeps happening, \
     allow Headroom's folder in your security software.";

/// The `error_hint` recorded for a boot-validation failure. `startup_hint` is
/// `classify_startup_error`'s reading of the new runtime's spawn error and is
/// only passed when the fallback did not restart either, so the banner can
/// say why nothing is running instead of just what was reverted.
pub(crate) fn boot_validation_error_hint(
    kind: RuntimeMaintenanceKind,
    rollback_restored: bool,
    restarted: bool,
    fallback_pkg_label: &str,
    startup_hint: Option<&str>,
) -> Option<String> {
    match kind {
        RuntimeMaintenanceKind::Upgrade if rollback_restored && restarted => Some(format!(
            "Reverted to headroom-ai {fallback_pkg_label} and restarted it."
        )),
        RuntimeMaintenanceKind::Upgrade if rollback_restored => Some(match startup_hint {
            Some(hint) => format!(
                "Reverted to headroom-ai {fallback_pkg_label}, but it didn't start either. {hint}"
            ),
            None => format!("Reverted to headroom-ai {fallback_pkg_label}."),
        }),
        RuntimeMaintenanceKind::Upgrade => startup_hint.map(str::to_string),
        RuntimeMaintenanceKind::RequirementsRepair if restarted => Some(
            "Headroom restarted with the repaired runtime, but validation still failed.".into(),
        ),
        RuntimeMaintenanceKind::RequirementsRepair => startup_hint.map(str::to_string),
    }
}

/// Turn a raw `last_startup_error` string (the anyhow chain from
/// `start_headroom_background`) into a short user-friendly explanation plus a
/// suggested next step. Returns `None` for shapes we don't recognize, in which
/// case the UI falls back to a generic "open logs" prompt.
pub(crate) fn classify_startup_error(raw: &str) -> Option<String> {
    // High-confidence endpoint protection signature: SIGKILL with no
    // app-side cause, dlopen-not-permitted, fresh-extension permission
    // denial, etc. Defer to the shared matcher in lib.rs so this list
    // doesn't drift from the install-time classifier.
    // App Control first: it is a subset with a specific setting to change.
    if crate::is_windows_app_control_block(raw) {
        return Some(crate::app_control_hint_runtime());
    }
    if crate::is_endpoint_protection_signal(raw) {
        return Some(crate::endpoint_protection_hint_runtime());
    }
    // WSAEACCES on the loopback socket asyncio needs before anything else
    // runs (RUST-CY): the chain also matches the generic exited-before-port
    // branch below, which would send the user to a traceback whose last line
    // is localized Windows prose. Two causes, two checks; the hint names both.
    if crate::is_loopback_socket_denied_signal(raw) {
        return Some(crate::loopback_socket_denied_hint());
    }
    if raw.contains("is occupied by a non-headroom process") {
        // Only reaches here when even the fallback port range was unavailable
        // (`tool_manager` scans 6768..=6790 before bailing). At that point the
        // user has 23 unrelated daemons in that range — a reboot is the only
        // realistic remediation, since common offenders like rapportd reset
        // their port at login.
        return Some(
            "A port Headroom needs is held by another app on your machine. \
             Reboot to clear stuck listeners, then relaunch Headroom."
                .into(),
        );
    }
    if raw.contains("headroom proxy already running on port") {
        return Some(
            "A previous Headroom proxy is still running in the background. \
             Quit and relaunch Headroom to reset it."
                .into(),
        );
    }
    if raw.contains("never opened port") {
        // RUST-P1: a Windows user was told about macOS Gatekeeper.
        let scan = if cfg!(target_os = "macos") {
            "On first launch, macOS Gatekeeper can scan the bundled Python runtime for ~1-2 minutes. "
        } else if cfg!(windows) {
            "On first launch, antivirus such as Microsoft Defender can scan the bundled Python \
             runtime for several minutes. "
        } else {
            ""
        };
        return Some(format!(
            "The Headroom runtime took too long to start. {scan}\
             Wait a moment and click Retry. If it keeps failing, open Headroom logs from Settings."
        ));
    }
    // Incomplete/corrupted runtime: a headroom.* module is missing from the
    // installed venv (interrupted upgrade or partial extraction left an import
    // dangling -- e.g. registry.py importing headroom.providers.claude that was
    // never laid down; see Sentry RUST-3Y). Must precede the generic
    // exited-before-port branch, whose message is vaguer. A full reinstall is
    // the reliable fix, so name it directly.
    // The backend prints its whole banner, then dies before binding: its
    // native deps (onnxruntime/torch) need the MSVC runtime, which a bare
    // Windows box does not ship (RUST-8V/8W, and RUST-7W for the non-fatal
    // prefetch half of the same cause). Without this branch the user gets the
    // generic "crashed at startup, read the logs" -- the log DOES name the
    // missing redistributable, three lines above the death, but nobody reads
    // that far. The warning text comes from onnxruntime's Python, so it is
    // English on every locale; do not match Windows' localized DLL errors.
    // Must precede the exited-before-port branch, which would swallow it.
    if raw.contains("Visual C++ Redistributable is not installed") {
        return Some(
            "Headroom's runtime needs the Microsoft Visual C++ Redistributable, \
             which is missing on this machine -- its native libraries fail to load without it. \
             Install it from https://aka.ms/vs/17/release/vc_redist.x64.exe, then relaunch Headroom."
                .into(),
        );
    }
    // macOS EBADARCH (RUST-XR): the start path already discarded the runtime
    // and bootstrap installs one for this Mac's processor.
    if raw.contains("Bad CPU type in executable") {
        return Some(
            "Headroom's runtime was built for a different processor, usually because it \
             came over from an older Mac. Headroom installs a fresh one for this Mac on its own."
                .into(),
        );
    }
    // One stdlib file gone from the base (RUST-SM: `linecache.py`). The start
    // path already discarded the base and re-downloads it on its own;
    // if the file keeps vanishing, the user's antivirus is the likely cause.
    // No screen shows a Retry button for a start error, so do not name one.
    if crate::tool_manager::is_corrupt_base_stdlib_signal(raw) {
        let folder = if cfg!(windows) {
            "%LOCALAPPDATA%\\Headroom"
        } else {
            "Headroom's data folder"
        };
        return Some(format!(
            "One of the Python files Headroom's runtime needs went missing, usually because \
             antivirus moved it to quarantine. Headroom downloads a fresh copy on its own. \
             If it happens again, add {folder} as an exclusion in your antivirus."
        ));
    }
    // `encodings` is the first stdlib module CPython imports; its absence is
    // the base runtime's `Lib` tree being gone while `python.exe` survived
    // (RUST-C8). Same remedy as a missing headroom.* module, and the
    // installed gate now routes the next launch to bootstrap's reinstall.
    if crate::is_missing_headroom_module_signal(raw)
        || raw.contains("No module named 'encodings'")
        || !crate::missing_dependency_modules(raw).is_empty()
    {
        return Some(
            "Headroom's runtime is missing some of its own files, so it can't start \
             -- the install looks incomplete or was interrupted. \
             Reinstall the runtime from Settings > Advanced to fix it."
                .into(),
        );
    }
    // WSAENOBUFS can mean a full socket queue, even with ample system RAM.
    if crate::is_socket_buffer_exhaustion_signal(raw) {
        return Some(
            "Windows could not allocate a socket while Headroom's runtime was starting. \
             Close some apps, then quit and reopen Headroom."
                .into(),
        );
    }
    // The log tail names it, three lines below the generic exit (RUST-BA).
    // Must precede the exited-before-port branch, which would swallow it.
    if crate::is_out_of_memory_signal(raw) {
        return Some(
            "Your computer ran out of memory while Headroom's runtime was starting. \
             Close some apps, then quit and reopen Headroom."
                .into(),
        );
    }
    if raw.contains("exited with status") && raw.contains("before opening port") {
        return Some(
            "The Headroom Python runtime crashed at startup. \
             Open Headroom logs from Settings to see the traceback, \
             or reinstall the runtime from Settings > Advanced."
                .into(),
        );
    }
    None
}

/// Explain a failed intercept bind in the terms the user can act on.
///
/// Deliberately does NOT assert a cause. WSAEADDRINUSE (os error 10048) has
/// several: a leftover Headroom still holding the socket, an unrelated app on
/// the port, or a reserved range (Hyper-V / WSL2 / Docker). An earlier version
/// of this text claimed the reserved range outright and told users to run
/// `net stop winnat`, which fails on any machine where winnat is not even
/// running -- confidently wrong advice is worse than none. Name the port, hand
/// over the command that identifies the holder, and let the user look.
/// The banner's explanation for a failed 6767 bind. `raw` is whatever the
/// intercept's bind loop wrote into `AppState::intercept_bind_error`: the OS
/// error while it is still working out who holds the port, or one of its own
/// verdict phrases once it knows (`is held by NAME (pid N)`, `still being
/// released`, `stuck in use`). Two sentences: the fact, then what to do. The
/// dashboard prefixes the first sentence with "Headroom is not hooked up right
/// now:" as the headline and shows the rest underneath, so the first sentence
/// states only the fact and stays short.
/// Where this platform's users end a program by hand: the 6767 hint named Task
/// Manager to Mac users too.
const PROCESS_MONITOR: &str = if cfg!(target_os = "macos") {
    "Activity Monitor"
} else if cfg!(windows) {
    "Task Manager"
} else {
    "your system monitor"
};

pub(crate) fn intercept_bind_hint(raw: &str) -> String {
    let port = crate::proxy_intercept::INTERCEPT_PORT;
    if let Some((_, holder)) = raw.split_once(" is held by ") {
        let holder = holder.trim_end_matches('.').replace("(pid ", "(PID ");
        // The bind loop unwires every client from any holder but another copy
        // of this user's Headroom (`proxy_intercept::verdict_unwires_clients`).
        let direct = if holder.starts_with(crate::proxy_intercept::OTHER_HEADROOM_COPY) {
            ""
        } else {
            "Your coding tools connect directly until the port is free. "
        };
        // Paseo's daemon defaults to 6767 and its users run it on purpose, so
        // "quit that program" is no remedy. Desktop reads config.json too.
        if crate::proxy_intercept::is_paseo(&holder) {
            let config = if cfg!(windows) {
                r"%USERPROFILE%\.paseo\config.json"
            } else {
                "~/.paseo/config.json"
            };
            return format!(
                "Port {port} is in use by {holder}. {direct}\
                 Paseo listens on {port} by default; move it by setting \
                 \"daemon\": {{\"listen\": \"127.0.0.1:6800\"}} in {config}, then quit and reopen Paseo. \
                 Headroom reconnects on its own."
            );
        }
        return format!(
            "Port {port} is in use by {holder}. {direct}\
             Quit that program, or end it in {PROCESS_MONITOR}, and Headroom reconnects on its own."
        );
    }
    // Two app instances (`restart_app`'s `open -n` relauncher bypasses
    // single-instance). Traffic is fine -- the OTHER window is optimizing it --
    // so this must not read as an outage, and the remedy is about the window,
    // not the port.
    if raw.contains("served by another Headroom instance") {
        return format!(
            "Another Headroom window already has port {port}, so this one is a spectator. \
             Your traffic is still being optimized by that window. \
             Quit this window; if you can't tell them apart, quit Headroom entirely and reopen it once."
        );
    }
    if raw.contains("still being released") {
        return format!(
            "Port {port} is still being released by the previous Headroom session. \
             Nothing to do: Headroom reconnects on its own within a few minutes."
        );
    }
    // The bind loop is mid-diagnosis: it knows the port is held but not by
    // whom, and it is still retrying. Naming a remedy here would be guessing.
    if raw.contains("identifying what holds it") {
        return format!(
            "Port {port} is in use and Headroom is checking what holds it. \
             Nothing to do yet: Headroom keeps retrying, and names the program \
             holding the port if this doesn't clear on its own."
        );
    }
    if raw.contains("stuck in use") {
        return format!(
            "Port {port} is in use, but no program is listening on it. \
             Reboot to clear it; if it comes back, check for a reserved port range with: \
             netsh int ipv4 show excludedportrange protocol=tcp"
        );
    }
    // WSAEACCES. Windows refused us the socket: a reserved port range, security
    // software, or another account's socket, none of which the user can "quit",
    // so both the fallback below and the 10048 arm's "in use by another
    // program" are wrong here. The bind loop has unwired the clients (RUST-EQ),
    // and the reserved range, the usual cause, gets its fix: freeing WinNAT's
    // claim and excluding 6767-6768 so it is not taken again.
    if crate::is_loopback_socket_denied_signal(raw) {
        return format!(
            "Port {port} was refused by Windows (WinError 10013), so your coding tools \
             connect directly for now. Usually a reserved port range (Hyper-V, WSL2, Docker) \
             covers it: if netsh int ipv4 show excludedportrange protocol=tcp lists it, run \
             net stop winnat; netsh int ipv4 add excludedportrange protocol=tcp \
             startport={port} numberofports=2; net start winnat in an admin PowerShell. \
             Otherwise allow Headroom in your antivirus or firewall's network protection. \
             Headroom reconnects on its own once the port opens."
        );
    }
    if raw.contains("os error 10048") {
        return format!(
            "Port {port} is in use by another program. \
             Headroom retries every few seconds; if this doesn't clear, \
             Get-NetTCPConnection -LocalPort {port} in PowerShell shows what holds the port."
        );
    }
    format!(
        "Headroom can't open port {port} ({raw}). \
         Quit whatever holds the port, or reboot to clear stuck listeners."
    )
}

fn is_headroom_proxy_reachable() -> bool {
    probe_proxy_readyz(local_proxy_port(), Duration::from_millis(1500)).0
}

/// The intercept port the local `/readyz` polls target. A test points its own
/// thread at a throwaway listener instead, since a dev machine has the real
/// Headroom answering on 6767.
fn local_proxy_port() -> u16 {
    #[cfg(test)]
    if let Some(port) = TEST_PROXY_PORT.with(std::cell::Cell::get) {
        return port;
    }
    crate::proxy_intercept::INTERCEPT_PORT
}

/// Where the app reads its own backend's data (`/stats`, `/stats-history`,
/// `/metrics`): the backend port itself, not the intercept. RUST-86/RUST-CM on
/// 0.9.28 carried hop probes taken right after each failure. The backend
/// answered `/stats` directly in 4-398ms every time (a warm snapshot, so it
/// had built the failed request), while the same read through 6767 timed out
/// or reset and one intercept `/readyz` failed outright. The relay is the
/// clients' front door on one runtime thread; the dashboard does not need it.
/// None until tool_manager has vetted the port (see `backend_port::selected`).
pub(crate) fn backend_data_port() -> Option<u16> {
    #[cfg(test)]
    if let Some(port) = TEST_BACKEND_PORT
        .with(std::cell::Cell::get)
        .or(TEST_PROXY_PORT.with(std::cell::Cell::get))
    {
        return Some(port);
    }
    crate::backend_port::selected().then(crate::backend_port::get)
}

#[cfg(test)]
thread_local! {
    static TEST_PROXY_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
    /// `backend_data_port` for this thread; unset, it follows TEST_PROXY_PORT.
    static TEST_BACKEND_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

/// Whether the runtime is already serving, so `ensure_headroom_running` can
/// return without spawning. Split out from the probes so the decision itself is
/// testable: the probes hit the network and shell out, this does not.
///
/// A reachable intercept is sufficient (the pre-existing rule). A healthy
/// backend alone is NOT: it must also be running this build's argv, or we would
/// adopt an older build's proxy and silently run a mismatched wheel. And never
/// during an upgrade's boot validation: the backend on the port then is the
/// OLD wheel that `stop_headroom` was meant to remove, and validating against
/// it would report the upgrade as working while nothing changed; the spawn
/// path force-reclaims it instead.
/// Whether the spawn pre-flight may take 6768 back from a backend that is
/// still answering `/readyz`.
///
/// Two reasons, and the second one is a deadlock fix. During upgrade boot
/// validation we are replacing the occupant, so leaving it alone strands the
/// new venv unable to bind and rolls the upgrade back as `not_started`. The
/// other is a backend whose argv is NOT this build's: `runtime_already_serving`
/// has just refused to adopt it for exactly that reason, and
/// `reclaim_orphan_proxy` refuses to kill a healthy occupant unless forced --
/// so without this every pass bails "headroom proxy already running on port
/// 6768", three of those auto-pause the runtime, and the user silently saves
/// nothing until reboot. That is RUST-6J into RUST-5C, the largest Windows
/// cluster we have. `first_backend_start` only forced the FIRST pass of an app
/// process; a watchdog restart or a tray open got nothing.
///
/// Safe direction on hosts we cannot introspect: `running_proxy_matches_expected_args`
/// fails OPEN, so an unreadable argv reads as current and nothing is killed.
fn should_reclaim_healthy_backend(
    upgrade_in_progress: bool,
    backend_serving: bool,
    backend_argv_is_current: bool,
) -> bool {
    upgrade_in_progress || (backend_serving && !backend_argv_is_current)
}

/// Never during an upgrade: it stopped our backend, so whatever answers is the
/// old wheel or not ours. A 6767 held by another process (WinError 10013 on
/// our bind) answered /readyz, nothing was spawned, and boot validation waited
/// out a child that never existed (RUST-R3).
fn runtime_already_serving(
    intercept_reachable: bool,
    backend_serving: bool,
    backend_argv_is_current: bool,
    upgrade_in_progress: bool,
) -> bool {
    !upgrade_in_progress && (intercept_reachable || (backend_serving && backend_argv_is_current))
}

/// Whether `/readyz` on `port` says the proxy is up, with the JSON body it
/// answered with (None when there was no answer or it was not JSON).
fn probe_proxy_readyz(port: u16, timeout: Duration) -> (bool, Option<serde_json::Value>) {
    let client = match reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(_) => return (false, None),
    };

    for host in ["127.0.0.1", "localhost"] {
        match client.get(format!("http://{host}:{port}/readyz")).send() {
            Ok(response) => return proxy_readyz_response_is_reachable(response),
            // Accepted but slow: the same server sits behind both names, so a
            // second leg only doubles the wait. Only a connect failure earns
            // the localhost retry.
            Err(err) if err.is_timeout() => return (false, None),
            Err(_) => continue,
        }
    }
    (false, None)
}

/// Whether a `/readyz` response means the proxy is up and serving.
///
/// 2xx / 404 are reachable via [`proxy_readyz_status_is_reachable`]. A 503 whose
/// *only* failing check is `upstream` is also reachable: the process is alive
/// and answering, and the upstream-connectivity probe is cached 30s and
/// self-heals on the next refresh. Counting it as down flaps the UI banner
/// "crashed" on every transient network blip even though nothing restarted
/// (mirrors the watchdog's `readyz_failure_is_upstream_only`). Any other 503 /
/// 5xx stays not-reachable so the watchdog keeps waiting / restarting.
fn proxy_readyz_response_is_reachable(
    response: reqwest::blocking::Response,
) -> (bool, Option<serde_json::Value>) {
    let status = response.status();
    // The status decides a 2xx/404, so a starved body read only loses the body.
    let body = response.text().ok();
    let reachable = proxy_readyz_status_is_reachable(status)
        || (status.as_u16() == 503
            && body
                .as_deref()
                .is_some_and(proxy_readyz_503_body_is_upstream_only));
    (
        reachable,
        body.and_then(|body| serde_json::from_str(&body).ok()),
    )
}

/// Whether a `/readyz` HTTP status alone means the proxy is up and serving.
///
/// 2xx is ready. A 404 means an older proxy build that predates the `/readyz`
/// route is answering -- it's up and serving traffic, just lacks the endpoint,
/// so it must count as reachable or the watchdog auto-pauses a working proxy
/// (Sentry RUST-2X). A 503 is inconclusive from the status line alone --
/// `proxy_readyz_response_is_reachable` inspects the body to tell an
/// upstream-only blip from a wedged core; every other 5xx stays not-reachable.
fn proxy_readyz_status_is_reachable(status: reqwest::StatusCode) -> bool {
    status.is_success() || status == reqwest::StatusCode::NOT_FOUND
}

/// True when a 503 `/readyz` body's only unhealthy component is `upstream`.
/// Reuses the watchdog's per-check parser so both paths agree on what a
/// healthy-but-upstream-blipped process looks like. False when the body can't be
/// parsed (a bare 503 under load) -- conservative, matching the status-only path.
fn proxy_readyz_503_body_is_upstream_only(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .map(|json| crate::readyz_failed_checks_csv(&json) == "upstream")
        .unwrap_or(false)
}

/// Terminate a process tree. Windows walks the subtree natively; Unix signals
/// the process group by negating the pid.
/// How long `stop_headroom` waits for a concurrent lifecycle transition before
/// stopping the backend anyway.
const STOP_LIFECYCLE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// The last few app-initiated kills, for attribution when a spawn dies by
/// signal before binding (RUST-CA/CB/1K: SIGTERM after the banner on five
/// macOS hosts, sender unknown). A kill we sent moments earlier is the first
/// suspect; an empty or stale ring says the sender was external.
static RECENT_APP_KILLS: Mutex<std::collections::VecDeque<(Instant, &'static str, String)>> =
    Mutex::new(std::collections::VecDeque::new());
const RECENT_APP_KILLS_CAP: usize = 8;

pub(crate) fn note_app_kill(source: &'static str, detail: String) {
    let mut ring = RECENT_APP_KILLS.lock();
    if ring.len() == RECENT_APP_KILLS_CAP {
        ring.pop_front();
    }
    ring.push_back((Instant::now(), source, detail));
}

/// Oldest first, each as "<age>s ago <source>: <detail>".
pub(crate) fn recent_app_kills_summary() -> Vec<String> {
    let now = Instant::now();
    RECENT_APP_KILLS
        .lock()
        .iter()
        .map(|(at, source, detail)| {
            format!(
                "{}s ago {source}: {detail}",
                now.duration_since(*at).as_secs()
            )
        })
        .collect()
}

pub(crate) fn terminate_process_tree(pid: i32, force: bool) {
    if cfg!(target_os = "windows") {
        // Always forced, as the `taskkill /F` this replaced was: a windowless
        // python reads no WM_CLOSE and the proxy has no shutdown hook, so a
        // gentler stop only sat out its wait. Native, never a spawned
        // taskkill, which cannot start while Windows shuts down (see
        // `winproc::kill_tree`).
        let _ = force;
        note_app_kill("terminate_process_tree", format!("tree kill pid {pid}"));
        #[cfg(windows)]
        crate::winproc::kill_tree(pid as u32);
    } else {
        let Some(target) = group_kill_target(pid) else {
            log::error!("refusing to signal process group for pid {pid}: not a pid we spawned");
            return;
        };
        let signal = if force { "-KILL" } else { "-TERM" };
        // Attribution: this is the only signal we send that reaches processes we
        // did not spawn, so the group has to be in the log to be provable later.
        log::info!("terminate_process_tree: {signal} to process group {target}");
        note_app_kill("terminate_process_tree", format!("{signal} group {target}"));
        let _ = crate::proc::command("/bin/kill")
            .args([signal, "--", &target])
            .status();
    }
}

/// The `kill` argument for signalling `pid`'s process group, or `None` when
/// `pid` must never be used as a group target.
///
/// `kill -TERM -0` does not mean "no process", it means "every process in MY
/// group" - and on a Linux desktop this app can share its group with the login
/// session, so a 0 here SIGTERMs xfce4-session, the window manager and the rest
/// of the session out from under the user. Pid 1 is init. Neither is ever a
/// backend we spawned, so neither is worth the blast radius.
///
/// Pass it after `--` (`kill -TERM -- -1234`). procps-ng 4.0.4 (Ubuntu 24.04)
/// misparses `kill -TERM -1234`: two-digit groups read as a signal number and
/// nothing is signalled, longer ones signal every process the user owns. On CI
/// that SIGTERMed the GitHub runner mid-test; on a desktop it ends the session.
fn group_kill_target(pid: i32) -> Option<String> {
    (pid > 1).then(|| format!("-{pid}"))
}

/// NTSTATUS 0xC0000142, surfaced by `ExitStatus::code()` as -1073741502 (the
/// number in RUST-7N's title). Not cfg(windows)-gated so the conversion test
/// below runs everywhere.
pub(crate) const STATUS_DLL_INIT_FAILED: i32 = 0xC0000142_u32 as i32;

/// True when a powershell (or headroom learn, RUST-QK) exit code means "the
/// user session is ending", not "the sweep failed". Same rationale for every
/// member (see the RUST-7N note at the call site): logoff/shutdown reaps the
/// whole session, orphans included, so a sweep that was cut short here has
/// nothing left to do, and the next launch's reclaim_orphan_proxy covers any
/// survivor.
/// - 0xC0000142 STATUS_DLL_INIT_FAILED: powershell cannot even start (RUST-7N).
/// - 0x40010004 DBG_TERMINATE_PROCESS: powershell was terminated by the
///   session's console-control teardown mid-run (RUST-9A).
/// - 0xC000013A STATUS_CONTROL_C_EXIT: same teardown, delivered as ctrl-close.
pub(crate) fn is_session_teardown_exit(code: i32) -> bool {
    const DBG_TERMINATE_PROCESS: i32 = 0x40010004;
    const STATUS_CONTROL_C_EXIT: i32 = 0xC000013A_u32 as i32;
    matches!(
        code,
        STATUS_DLL_INIT_FAILED | DBG_TERMINATE_PROCESS | STATUS_CONTROL_C_EXIT
    )
}

/// Exit code the Windows sweep script uses for "the process enumeration itself
/// failed" (WMI unavailable or access-denied), as opposed to powershell's own
/// exit codes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const PS_SWEEP_ENUMERATION_FAILED: i32 = 3;

/// Deadline for one process-sweep powershell. A healthy run is ~1s warm and a
/// few seconds cold; this only has to be long enough never to cut a slow but
/// working WMI short, and short enough that quit and upgrade stay usable when
/// WMI is wedged.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const PS_SWEEP_TIMEOUT: Duration = Duration::from_secs(20);

/// Escape a value for use inside a single-quoted PowerShell `-like` pattern.
/// `[`/`]` are wildcard metacharacters to `-like`, and an embedded `'` would
/// close the string literal early -- a Windows username containing `'` could
/// otherwise break out of it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn escape_powershell_like(value: &str) -> String {
    value
        .replace('`', "``")
        .replace('\'', "''")
        .replace('[', "`[")
        .replace(']', "`]")
}

/// The PowerShell one-liner that force-kills every process whose command line
/// matches both the executable and the argument pattern.
///
/// `Win32_Process.CommandLine` wraps the executable in double quotes (e.g.
/// `"C:\...\python.exe" -m headroom.proxy.server`), so matching
/// "{exe} {args_pattern}" as one substring never hits -- the quote right after
/// the exe breaks the adjacency. Match the exe and the args as two independent
/// `-like` clauses instead.
///
/// Excluding our own PID matters: this powershell process's `CommandLine`
/// embeds both `-like` patterns as literals, so without the guard it matches
/// its own filter and force-kills itself mid-pipeline -- exit -1, and the real
/// targets after it in the enumeration are never killed (RUST-6F/6G/6H: 44
/// events on the first 0.7.7 Windows install).
///
/// The script reports its own verdict rather than letting powershell infer one.
/// `powershell -Command` exits 1 whenever the last pipeline element left `$?`
/// false, and `-ErrorAction SilentlyContinue` suppresses the message without
/// clearing that flag -- so a `Stop-Process` against a pid that exited on its
/// own between the enumeration and the kill (the common case here: we just
/// asked the proxy to stop) made a fully successful sweep look like a failure.
/// That is the second RUST-6F/RUST-6G wave: 22 warnings from a machine where
/// nothing was wrong. `exit 0` means the sweep ran; `PS_SWEEP_ENUMERATION_FAILED`
/// means the enumeration itself failed, which is the only outcome worth a
/// report. A powershell that cannot start at all reaches neither and still
/// surfaces through its own exit code (see `is_session_teardown_exit`).
/// ponytail: a Stop-Process the machine's policy denies still exits 0, so a
/// matched pid that SURVIVES the sweep is invisible here. For
/// kill_venv_lock_holders the follow-up pip run fails loudly on the held
/// lock, which is where that case surfaces today; count failed kills in the
/// script if that ever stops being true.
///
/// Parent filter (the unix sweep's rule, see `sweep_should_kill`, minus its
/// subreaper clause, which Windows never needs): under
/// `SweepParents::Orphans` a match is killed only when its parent is gone
/// (Windows never reparents an orphan, so its ParentProcessId names a dead
/// pid) or, with `own_children`, when its parent is this app (`self_pid`). A match
/// whose parent is another live process is a relaunched instance's backend or
/// a sibling thread's in-flight spawn. `Stop-Process` is `TerminateProcess(-1)`,
/// so that victim reports `exit code: 0xffffffff before opening port` with the
/// banner printed and a clean onnx probe -- the "silent" half of RUST-9F
/// (RUST-CD: three unguarded stops in 12s, then exactly that failure).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_process_sweep_script(
    exe: &std::path::Path,
    args_pattern: &str,
    self_pid: u32,
    parents: SweepParents,
) -> String {
    let exe_pattern = escape_powershell_like(&exe.display().to_string());
    let args_escaped = escape_powershell_like(args_pattern);
    let parent_rule = match parents {
        SweepParents::Any => "$true".to_string(),
        SweepParents::Orphans { own_children } => format!(
            "(($_.ParentProcessId -eq $me -and {}) \
             -or -not (Get-Process -Id $_.ParentProcessId -ErrorAction SilentlyContinue))",
            if own_children { "$true" } else { "$false" }
        ),
    };
    // The exe can match on the image path as well as the command line: a
    // client that launches `headroom mcp serve` by bare name off PATH leaves
    // no venv path in CommandLine, yet that process is exactly the one holding
    // Scripts\headroom.exe against a wheel reinstall (RUST-29). An empty args
    // pattern adds no clause, so such a process is not then dropped by a
    // `$null -like '**'` on a CommandLine WMI would not show us.
    let args_rule = if args_pattern.is_empty() {
        String::new()
    } else {
        format!("-and $_.CommandLine -like '*{args_escaped}*' ")
    };
    // Broken WMI (RUST-JW/JX) leaves the venv-lock sweep blind, and pip then
    // dies stashing site-packages\headroom under a live holder (RUST-6S,
    // WinError 183 on `~~adroom`). A sweep that needs neither the parent nor
    // the command line can fall back to Get-Process's image path, which
    // catches the launcher (headroom.exe, venv python.exe); the launcher's job
    // object takes its base-python child down with it.
    //
    // Each kill prints "<pid> <ppid>" first (0 when Get-Process cannot say),
    // so the caller can put it in `recent_app_kills`: a Stop-Process victim
    // exits 0xffffffff with nothing in its log, and without the ring an app
    // kill and an AV kill look the same (RUST-C7 on 0.9.30).
    let fallback = if matches!(parents, SweepParents::Any) && args_pattern.is_empty() {
        format!(
            "try {{ Get-Process -ErrorAction Stop \
             | Where-Object {{ $_.Id -ne $PID -and $_.Id -ne $me -and $_.Path -like '*{exe_pattern}*' }} \
             | ForEach-Object {{ '{{0}} 0' -f $_.Id; Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }}; exit 0 }} \
             catch {{ }} "
        )
    } else {
        String::new()
    };
    // Skip WMI when nothing runs from the exe, the common case: stop_headroom
    // has just killed the child it holds. Every CommandLine-only match is a
    // child of a venv or console-script launcher whose image IS that path, and
    // the launcher's job object keeps it alive exactly as long as the child,
    // so an image-path miss means the CIM query would match nothing either.
    // On some Windows hosts that query alone outran the 20s bound at quit and
    // update (RUST-K3, ~60 hosts). A throwing Get-Process leaves `$hit` set
    // and the CIM query runs as before.
    format!(
        "$me = {self_pid}; $hit = $true; try {{ $hit = [bool](Get-Process \
         | Where-Object {{ $_.Id -ne $PID -and $_.Id -ne $me -and $_.Path -like '*{exe_pattern}*' }}) }} \
         catch {{ }}; if (-not $hit) {{ exit 0 }}; \
         try {{ Get-CimInstance Win32_Process -ErrorAction Stop \
         | Where-Object {{ $_.ProcessId -ne $PID -and $_.ProcessId -ne $me \
         -and ($_.CommandLine -like '*{exe_pattern}*' -or $_.ExecutablePath -like '*{exe_pattern}*') \
         {args_rule}-and {parent_rule} }} \
         | ForEach-Object {{ '{{0}} {{1}}' -f $_.ProcessId, $_.ParentProcessId; \
         Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }} }} \
         catch {{ {fallback}exit {PS_SWEEP_ENUMERATION_FAILED} }}; exit 0"
    )
}

/// Every process that could be a target of the Windows sweep, as `(pid,
/// parent pid, image path)`: one whose image path contains one of
/// `image_dirs` (case-insensitive, as `-like` matches) and whose parent passes
/// the sweep's parent rule. Run natively before PowerShell starts. The script's own image-path prefilter did not cut
/// RUST-K3 (0.9.38 fired at 0.9.37's rate): the `headroom mcp serve` that
/// Claude Code and Codex keep running is `Scripts\headroom.exe` over the
/// venv's `Scripts\python.exe` launcher, so with any client session open that
/// check always hit and the CIM query ran anyway, and PowerShell's own start
/// cost was never skipped. Those MCP servers have a live parent, so an
/// orphans-only sweep never kills them; here they no longer count either.
/// This must never be narrower than the script, or an orphan it would kill
/// keeps holding the port or the venv lock: hence directories, not the
/// pattern's exe (see `windows_sweep_image_dirs`). An unreadable image path
/// (system processes) is no candidate: `Get-Process` cannot read it either.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_sweep_candidates(
    processes: &[(u32, u32)],
    image_dirs: &[String],
    self_pid: u32,
    parents: SweepParents,
    image_path: impl Fn(u32) -> Option<String>,
) -> Vec<(u32, u32, String)> {
    let live: std::collections::HashSet<u32> = processes.iter().map(|&(pid, _)| pid).collect();
    let dirs: Vec<String> = image_dirs.iter().map(|dir| dir.to_lowercase()).collect();
    processes
        .iter()
        .filter(|&&(pid, ppid)| {
            pid != self_pid
                && match parents {
                    SweepParents::Any => true,
                    SweepParents::Orphans { own_children } => {
                        (own_children && ppid == self_pid) || !live.contains(&ppid)
                    }
                }
        })
        .filter_map(|&(pid, ppid)| {
            let path = image_path(pid)?;
            let lower = path.to_lowercase();
            dirs.iter()
                .any(|dir| lower.contains(dir.as_str()))
                .then_some((pid, ppid, path))
        })
        .collect()
}

/// The sweep script's match for one candidate, decided natively: its command
/// line or image names `exe`, and its command line holds `args_pattern`
/// (case-insensitive, as `-like` is). `None` when that needs the command line
/// and it cannot be read; the caller then runs the script. `command_line` is
/// only called when the image alone cannot decide.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_sweep_matches(
    image: &str,
    command_line: impl FnOnce() -> Option<String>,
    exe: &str,
    args_pattern: &str,
) -> Option<bool> {
    let exe = exe.to_lowercase();
    if args_pattern.is_empty() && image.to_lowercase().contains(&exe) {
        return Some(true);
    }
    let command_line = command_line()?.to_lowercase();
    Some(
        (command_line.contains(&exe) || image.to_lowercase().contains(&exe))
            && command_line.contains(&args_pattern.to_lowercase()),
    )
}

/// Where a Windows sweep target's image can sit: the pattern's exe, the managed
/// runtime (an orphaned launcher's child runs the base `runtime\python`
/// interpreter, which only the script's CommandLine match names), and the
/// runtime's real path, since the kernel reports an image through a junction
/// by its target (a data dir moved to D:\ with `mklink /J`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_sweep_image_dirs(exe: &std::path::Path) -> Vec<String> {
    let runtime = ManagedRuntime::bootstrap_root(&crate::storage::app_data_dir()).runtime_dir;
    let mut dirs = vec![exe.display().to_string(), runtime.display().to_string()];
    if let Ok(real) = std::fs::canonicalize(&runtime) {
        dirs.push(strip_extended_length_prefix(real.display().to_string()));
    }
    dirs
}

/// Whether the sweep may signal a matching process, given who its parent is.
///
/// The sweep exists to reap proxies nobody holds a handle to: orphans of a
/// previous app instance (reparented to pid 1) and children of this process
/// whose handle was lost. A match whose parent is some OTHER live process is
/// not ours to kill: the command line is the same for every Headroom instance,
/// and a quitting instance's sweep was landing on the proxy the freshly
/// relaunched instance was still bringing up - SIGTERM after the banner,
/// before the port, on both spawn variants (RUST-CA/CB, RUST-1K: five macOS
/// hosts). `own_children` is false when the caller could not take the
/// lifecycle lock: then a sibling transition in this process is mid-spawn and
/// its child is likewise off limits.
///
/// "Some other live process" means another Headroom desktop
/// (`parent_is_headroom`), nothing wider: on Linux an orphan reparents to the
/// nearest subreaper, which on a systemd desktop is the `systemd --user`
/// manager, not pid 1. Sparing every live parent left that orphan backend
/// running through every quit, gate pause and runtime upgrade until reboot.
fn sweep_should_kill(
    ppid: u32,
    self_pid: u32,
    parent_is_headroom: bool,
    parents: SweepParents,
) -> bool {
    match parents {
        SweepParents::Any => true,
        SweepParents::Orphans { own_children } => {
            ppid <= 1
                || (own_children && ppid == self_pid)
                || (ppid != self_pid && !parent_is_headroom)
        }
    }
}

/// Whether `comm` (what `ps -o comm=` reports for a match's parent) names a
/// Headroom desktop, given `own`, what it reports for this process. An empty
/// `comm` is a parent that has exited; an unknown `own` matches anything, so
/// the sweep falls back to sparing every live parent.
#[cfg(unix)]
fn comm_is_headroom_desktop(comm: &str, own: &str) -> bool {
    let comm = comm.trim();
    !comm.is_empty() && comm.contains(own)
}

/// `comm_is_headroom_desktop` for a live pid. A `ps` that cannot run spares
/// the match.
#[cfg(unix)]
fn parent_is_headroom_desktop(ppid: u32) -> bool {
    match crate::proc::command("ps")
        .args(["-o", "comm=", "-p", &ppid.to_string()])
        .output()
    {
        Ok(out) => comm_is_headroom_desktop(
            &String::from_utf8_lossy(&out.stdout),
            &crate::relauncher_expect_name(),
        ),
        Err(_) => true,
    }
}

/// Which pattern matches a sweep may kill, by their parent.
#[derive(Clone, Copy)]
enum SweepParents {
    /// Proxy sweeps: orphans, plus this app's own children when
    /// `own_children` (see `sweep_should_kill`).
    Orphans { own_children: bool },
    /// Everything that matches. Only the venv-lock sweep: its targets are MCP
    /// servers a live Claude Code / Codex spawned, so an orphans-only rule
    /// spares exactly the processes it exists to kill (RUST-HY).
    Any,
}

/// Whether `pid` is its own process-group leader. A `ps` that cannot run
/// answers no, which keeps the sweep's old per-pid signal.
#[cfg(unix)]
fn leads_own_process_group(pid: u32) -> bool {
    crate::proc::command("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u32>()
                .ok()
        })
        == Some(pid)
}

/// What a backend proxy's command line reads, as (executable, args) for
/// `kill_processes_by_command_pattern`. The port is left out: the proxy may
/// have fallen back to 6769..=6790 if 6768 was foreign-held.
fn backend_command_patterns<'a>(
    managed_python: &'a std::path::Path,
    headroom_entrypoint: &'a std::path::Path,
) -> [(&'a std::path::Path, &'static str); 4] {
    [
        (managed_python, "-m headroom.proxy.server"),
        (headroom_entrypoint, "proxy --port"),
        // On macOS the entrypoint re-execs itself as `python -m
        // headroom.cli proxy ...` for malloc tuning (upstream
        // cli/proxy.py `_reexec_with_malloc_tuning`), so that is what a
        // live or orphaned backend's argv actually reads there; neither
        // pattern above matches it.
        (managed_python, "-m headroom.cli proxy"),
        // Since wheel 0.45.0 (upstream #4842) that re-exec passes `-P`
        // first; the line above still matches an older wheel's orphan.
        (managed_python, "-P -m headroom.cli proxy"),
    ]
}

/// The crash guard's half of `stop_headroom`'s sweep (`handle_crash_guard_flag`
/// in lib.rs). A crash or force quit leaves the backend running, reparented
/// to launchd/init, until the next launch reclaims it; for an app the user
/// then deleted that was until reboot (a "Headroom left connections behind"
/// report, 2026-10-27). Windows needs none of this: the backend dies with
/// the app's kill-on-close job.
#[cfg(unix)]
pub(crate) fn reap_orphaned_backend(runtime: &crate::tool_manager::ManagedRuntime) {
    let python = runtime.managed_python();
    let entrypoint = runtime.headroom_entrypoint();
    for (exe, args_pattern) in backend_command_patterns(&python, &entrypoint) {
        if let Err(err) = kill_processes_by_command_pattern(
            exe,
            args_pattern,
            SweepParents::Orphans {
                own_children: false,
            },
        ) {
            log::warn!("reaping the orphaned backend failed: {err:#}");
        }
    }
    reap_orphaned_multiprocessing_helpers(&python);
}

/// Reaps multiprocessing helpers (image-isolation pool workers, the resource
/// tracker) of a managed-runtime python that is gone. They outlive their
/// parent: before the sweep signalled a stray proxy's group, every proxy it
/// reaped left its helpers behind (2026-10-05: four, ~1.4 GB, from proxies
/// swept on Oct 2 and Oct 3, still running). A helper whose parent is a live
/// process of the same runtime (a running proxy, a learn run, an MCP server)
/// belongs to it and stays; any other parent (pid 1, launchd, a `systemd
/// --user` subreaper) means the owner exited. Windows reaps these through
/// `reap_orphaned_venv_processes`.
#[cfg(unix)]
fn reap_orphaned_multiprocessing_helpers(managed_python: &std::path::Path) {
    let Some(venv_dir) = managed_python.parent().and_then(|bin| bin.parent()) else {
        return;
    };
    let venv = venv_dir.display().to_string();
    let pattern = format!("{} -s -c from multiprocessing", managed_python.display());
    let Ok(found) = crate::proc::command("pgrep")
        .args(["-f", &pattern])
        .output()
    else {
        return;
    };
    let pids: Vec<String> = String::from_utf8_lossy(&found.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if pids.is_empty() {
        return;
    }
    let Ok(listed) = crate::proc::command("ps")
        .args(["-o", "pid=,ppid=", "-p", &pids.join(",")])
        .output()
    else {
        return;
    };
    for (pid, ppid) in parse_pid_ppid(&String::from_utf8_lossy(&listed.stdout)) {
        let parent_in_runtime = ppid > 1
            && crate::proc::command("ps")
                .args(["-o", "command=", "-p", &ppid.to_string()])
                .output()
                // A `ps` that cannot run spares the helper.
                .map_or(true, |out| {
                    String::from_utf8_lossy(&out.stdout).contains(&venv)
                });
        if parent_in_runtime {
            continue;
        }
        log::info!("process sweep: -TERM orphaned multiprocessing helper {pid} (parent {ppid})");
        note_app_kill(
            "process_sweep",
            format!("-TERM orphaned multiprocessing helper {pid} (parent {ppid})"),
        );
        let _ = crate::proc::command("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
}

/// Parses `ps -o pid=,ppid=` output into `(pid, ppid)` pairs; junk lines skip.
fn parse_pid_ppid(output: &str) -> Vec<(u32, u32)> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
}

fn kill_processes_by_command_pattern(
    exe: &std::path::Path,
    args_pattern: &str,
    parents: SweepParents,
) -> Result<()> {
    // An unresolved runtime path degrades the pattern from "our backend at this
    // exact path" to a loose substring, and `pkill -f` applies it to every
    // process the user owns. Refuse rather than guess.
    if exe.parent().is_none() || exe.as_os_str().is_empty() {
        return Err(anyhow!(
            "refusing to pkill with an unresolved executable path {exe:?}"
        ));
    }

    #[cfg(unix)]
    {
        // pgrep + a parent check instead of pkill: see sweep_should_kill.
        let pattern = format!("{} {args_pattern}", exe.display());
        let found = crate::proc::command("pgrep")
            .args(["-f", &pattern])
            .output()
            .with_context(|| format!("running pgrep for pattern '{pattern}'"))?;
        // pgrep exits 1 for "no match".
        if !found.status.success() {
            if found.status.code() == Some(1) {
                return Ok(());
            }
            // Killed from outside (RUST-3D: a logout, shutdown or OOM kill
            // takes pgrep down with the session), which no change here helps.
            if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&found.status) {
                log::info!("process sweep: pgrep killed by signal {signal} for '{pattern}'");
                return Ok(());
            }
            return Err(anyhow!(
                "pgrep exited with status {:?} for pattern '{}'",
                found.status.code(),
                pattern
            ));
        }
        let pids: Vec<String> = String::from_utf8_lossy(&found.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if pids.is_empty() {
            return Ok(());
        }
        let listed = crate::proc::command("ps")
            .args(["-o", "pid=,ppid=", "-p", &pids.join(",")])
            .output()
            .with_context(|| format!("running ps for pids {pids:?}"))?;
        let self_pid = std::process::id();
        for (pid, ppid) in parse_pid_ppid(&String::from_utf8_lossy(&listed.stdout)) {
            if pid == self_pid {
                continue;
            }
            let parent_is_headroom =
                ppid > 1 && ppid != self_pid && parent_is_headroom_desktop(ppid);
            if !sweep_should_kill(ppid, self_pid, parent_is_headroom, parents) {
                log::info!(
                    "process sweep: leaving pid {pid} (parent {ppid} is a live Headroom) for '{pattern}'"
                );
                continue;
            }
            // A backend we spawned leads its own process group (process_group(0)),
            // and its multiprocessing helpers (image-isolation workers, the
            // resource tracker) live in that group and do not exit with it: a
            // stray proxy SIGTERMed by pid alone left ~680 MB of them running
            // for days. Signal the whole group when the match leads one.
            let target = if leads_own_process_group(pid) {
                group_kill_target(pid as i32).unwrap_or_else(|| pid.to_string())
            } else {
                pid.to_string()
            };
            log::info!("process sweep: -TERM {target} (parent {ppid}) for '{pattern}'");
            note_app_kill("process_sweep", format!("-TERM {target} (parent {ppid})"));
            let _ = crate::proc::command("/bin/kill")
                .args(["-TERM", "--", &target])
                .status();
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        // No snapshot runs the sweep as before. A candidate gets ~1s to go:
        // stop_headroom's tree kill returns once the launcher exits, while the
        // venv and base python under it are still running down, so they sat in
        // the snapshot with a dead parent and every quit paid PowerShell's
        // start, and on a slow AV host its 20s timeout (RUST-K3, still ~2 a day
        // on 0.9.39 after the native prefilter).
        let image_dirs = windows_sweep_image_dirs(exe);
        let candidates = || {
            crate::winproc::process_parents().map(|processes| {
                windows_sweep_candidates(
                    &processes,
                    &image_dirs,
                    std::process::id(),
                    parents,
                    crate::winproc::process_image_path,
                )
            })
        };
        let mut pending = candidates();
        for _ in 0..4 {
            if pending.as_ref().is_none_or(Vec::is_empty) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            pending = candidates();
        }
        // A candidate that outlived the settle used to start PowerShell, and
        // on a slow AV host it still ran out its 20s at quit (RUST-K3, 2 hosts
        // on 0.9.40). Decide and kill natively; only a command line we cannot
        // read falls back to the script.
        if let Some(candidates) = pending {
            let exe_text = exe.display().to_string();
            // Each target is checked and killed through one handle, which keeps
            // its pid from being reused in between. One gone by now, not ours
            // to kill, or showing another image (a reused pid) is skipped.
            let targets: Option<Vec<(u32, u32, crate::winproc::ProcessHandle)>> = candidates
                .into_iter()
                .filter_map(|(pid, ppid, image)| {
                    let process = crate::winproc::ProcessHandle::open_to_terminate(pid)?;
                    if !process.image_path()?.eq_ignore_ascii_case(&image) {
                        return None;
                    }
                    match windows_sweep_matches(
                        &image,
                        || process.command_line(),
                        &exe_text,
                        args_pattern,
                    ) {
                        Some(true) => Some(Some((pid, ppid, process))),
                        Some(false) => None,
                        None => Some(None),
                    }
                })
                .collect();
            if let Some(targets) = targets {
                for (pid, ppid, process) in targets {
                    if !process.terminate() {
                        log::info!(
                            "process sweep: TerminateProcess {pid} refused for '{args_pattern}'"
                        );
                        continue;
                    }
                    log::info!(
                        "process sweep: TerminateProcess {pid} (parent {ppid}) for '{args_pattern}'"
                    );
                    note_app_kill(
                        "process_sweep",
                        format!("TerminateProcess {pid} (parent {ppid})"),
                    );
                }
                return Ok(());
            }
        }
        let script = windows_process_sweep_script(exe, args_pattern, std::process::id(), parents);
        let mut command = crate::proc::command("powershell");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        // Bounded: this runs on quit (UI thread via restart_app), in the
        // updater's before-exit hook and ahead of every upgrade. A wedged WMI
        // (winmgmt stuck, corrupt repository) or an AMSI/AV stall left
        // `.status()` waiting forever: "Not responding" on quit, the update
        // installer never launched, the upgrade stuck on "Preparing update".
        let status = match crate::proc::output_with_timeout(command, PS_SWEEP_TIMEOUT) {
            Ok(output) => {
                for (pid, ppid) in parse_pid_ppid(&String::from_utf8_lossy(&output.stdout)) {
                    log::info!(
                        "process sweep: Stop-Process {pid} (parent {ppid}) for '{args_pattern}'"
                    );
                    note_app_kill(
                        "process_sweep",
                        format!("Stop-Process {pid} (parent {ppid})"),
                    );
                }
                output.status
            }
            Err(crate::proc::OutputError::TimedOut) => {
                return Err(anyhow!(
                    "powershell sweep timed out after {}s for exe '{}' args '{}'",
                    PS_SWEEP_TIMEOUT.as_secs(),
                    exe.display(),
                    args_pattern
                ));
            }
            Err(crate::proc::OutputError::Spawn(err)) => {
                return Err(anyhow!(
                    "running powershell kill for exe '{}' args '{args_pattern}': {err}",
                    exe.display()
                ));
            }
        };

        if status.success() {
            return Ok(());
        }

        // STATUS_DLL_INIT_FAILED: powershell cannot start because the user
        // session is ending (logoff/shutdown reaches stop_headroom via
        // WM_ENDSESSION). The logoff reaps every process in the session,
        // orphans included, and the next launch's reclaim_orphan_proxy covers
        // anything that survives - a sweep that cannot run here has nothing
        // left to do (RUST-7N). The venv-lock-holder caller loses nothing
        // either: if powershell is this broken outside a logoff, the pip
        // install right after fails with its own actionable error.
        if status.code().is_some_and(is_session_teardown_exit) {
            log::info!(
                "powershell exited with session-teardown status {:?}; skipping process sweep for '{}'",
                status.code(),
                exe.display()
            );
            return Ok(());
        }

        if status.code() == Some(PS_SWEEP_ENUMERATION_FAILED) {
            return Err(anyhow!(
                "powershell could not enumerate processes (Win32_Process query failed) \
                 for exe '{}' args '{}'",
                exe.display(),
                args_pattern
            ));
        }

        return Err(anyhow!(
            "powershell exited with status {:?} for exe '{}' args '{}'",
            status.code(),
            exe.display(),
            args_pattern
        ));
    }

    #[cfg(all(not(unix), not(target_os = "windows")))]
    {
        let _ = (exe, args_pattern);
        Ok(())
    }
}

/// Kill every process whose command line references the managed venv
/// directory (Windows; Unix reaps less, see below): pip cannot overwrite
/// files a running process holds open, so an upgrade's `--force-reinstall`
/// and the rollback that retries the same operation both die with
/// permission errors when an IDE-spawned MCP server or stray python is
/// still running from the venv (RUST-6Z/70: install failed, restored=false, runtime bricked).
/// `stop_headroom` doesn't cover these: it only matches the proxy's own
/// command patterns. Identity is verified by the venv path in the command
/// line, never by port.
///
/// Unix: in-use files are no obstacle, but a second writer is. A pip orphaned
/// by a quit (or crash) mid-install keeps unpacking into the venv that this
/// mutation, or `recover_from_interrupted_upgrade`'s remove-and-rename, is
/// about to rewrite, leaving duplicate dist-info or a half-deleted venv. So
/// there only an orphaned `python3 -m pip` from this venv is reaped (the
/// orphan rule spares this app's own pip and a live Headroom's). Killing it
/// mid-install costs nothing: the mutation about to run rewrites the venv
/// anyway, and an interrupted upgrade's marker makes recovery restore it.
/// ponytail: SIGTERM is not awaited, so a pip mid-write can land one more
/// file within milliseconds; poll the pids if that ever shows up.
pub(crate) fn kill_venv_lock_holders(venv_dir: &std::path::Path) {
    if !cfg!(target_os = "windows") {
        // `tool_manager`'s `managed_python` on unix.
        if let Err(err) = kill_processes_by_command_pattern(
            &venv_dir.join("bin").join("python3"),
            "-m pip",
            SweepParents::Orphans {
                own_children: false,
            },
        ) {
            log::warn!("reaping orphaned pip before venv mutation failed: {err:#}");
        }
        return;
    }
    // Empty args pattern makes the exe-path clause the only real filter:
    // any process whose command line mentions the venv dir.
    if let Err(err) = kill_processes_by_command_pattern(venv_dir, "", SweepParents::Any) {
        log::warn!("killing venv lock holders before venv mutation failed: {err:#}");
    }
}

/// Kills every process running from the venv whose parent app is gone.
/// Windows only: mio < 1.2.1 created every socket inheritable, so any child
/// of an app that exited without stopping it (an update clicked mid-boot
/// before the kill-on-close job existed, or a learn run or model prefetch,
/// which never join the job) kept that app's 6767 listener open. Nothing else
/// released it: the listener's pid is gone, so the intercept read the port
/// as draining and its SO_REUSEADDR rebind got 10013 until the holder exited,
/// which for a proxy is never. Anything with a live parent (this app's
/// children, a relaunching instance's, MCP servers a running client started)
/// is spared by the orphan rule.
pub(crate) fn reap_orphaned_venv_processes(venv_dir: &std::path::Path) {
    if !cfg!(target_os = "windows") {
        return;
    }
    // ponytail: one pass per tree level (headroom.exe -> venv python -> base
    // python); each pass orphans the next level. A per-pid tree kill would
    // do it in one, if a deeper tree ever shows up.
    for _ in 0..3 {
        // Empty args: the venv path is the whole filter, as in
        // `kill_venv_lock_holders`.
        if let Err(err) = kill_processes_by_command_pattern(
            venv_dir,
            "",
            SweepParents::Orphans {
                own_children: false,
            },
        ) {
            log::info!("reaping orphaned venv processes failed: {err:#}");
            return;
        }
    }
}

/// Holds `runtime_upgrade_installing` for its lifetime, released on every exit
/// including a panic (the upgrade runs on a bare thread; a stuck flag would
/// refuse every proxy start until relaunch).
struct UpgradeInstallGuard<'a>(&'a AppState);

impl<'a> UpgradeInstallGuard<'a> {
    fn engage(state: &'a AppState) -> Self {
        state
            .runtime_upgrade_installing
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(state)
    }
}

impl Drop for UpgradeInstallGuard<'_> {
    fn drop(&mut self) {
        self.0
            .runtime_upgrade_installing
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Merge daily savings from tracker (pre-cutoff) and native headroom history (post-cutoff).
/// Drop the first bucket of a backend rollup series when the local tracker
/// already covers an earlier period.
///
/// The backend's rollups start accumulating the day the feature lands, and the
/// first bucket's delta is measured against zero — so it carries every request
/// that predates the series. Observed 2026-08-06: a single daily bucket holding
/// $5,134 of compression savings, against $5,382 of lifetime. Counting it
/// alongside the tracker's own per-day record of the same period would nearly
/// double the headline total (the series is also re-trimmed over time, so that
/// backfill bucket moves forward and the double count follows it).
///
/// A tracker with no earlier coverage means the bucket is the only record of
/// that history, so it stays. When the tracker does hold the same date, the
/// merge falls back to its value, so nothing is lost.
fn drop_rollup_backfill<T>(
    native: Vec<T>,
    earliest_local: Option<&str>,
    key: impl Fn(&T) -> &str,
) -> Vec<T> {
    let Some(earliest_local) = earliest_local else {
        return native;
    };
    let Some(first) = native.iter().map(|p| key(p).to_string()).min() else {
        return native;
    };
    if earliest_local >= first.as_str() {
        return native;
    }
    native.into_iter().filter(|p| key(p) != first).collect()
}

/// Rollup-sourced cache fields on the leading bucket diff the ring's first
/// checkpoint against zero like every other rollup field, so they carry the
/// lifetime cumulative too. Reads and discount settle exactly from the ring's
/// starting totals; the read cost cannot (the ring start records no read
/// cost), so the bucket drops to the discount-derived estimate. Derived cache
/// fields (read cost None) already skip the first checkpoint and are left alone.
fn settle_rollup_cache(
    read_tokens: &mut Option<u64>,
    savings_usd: &mut Option<f64>,
    read_cost_usd: &mut Option<f64>,
    start: &RingStartTotals,
) {
    if read_cost_usd.take().is_none() {
        return;
    }
    *read_tokens = read_tokens.map(|r| r.saturating_sub(start.cache_read_tokens));
    *savings_usd = savings_usd.map(|u| (u - start.cache_savings_usd).max(0.0));
}

/// A rollup bucket whose leading against-zero delta can be settled exactly by
/// subtracting the ring's starting totals (see `settle_rollup_backfill`).
trait BackfillSettle {
    fn subtract_ring_start(&mut self, start: &RingStartTotals);
    fn is_empty_after_settle(&self) -> bool;
}

impl BackfillSettle for DailySavingsPoint {
    fn subtract_ring_start(&mut self, start: &RingStartTotals) {
        self.estimated_tokens_saved = self
            .estimated_tokens_saved
            .saturating_sub(start.tokens_saved);
        self.estimated_savings_usd =
            (self.estimated_savings_usd - start.compression_savings_usd).max(0.0);
        self.total_tokens_sent = self
            .total_tokens_sent
            .saturating_sub(start.total_input_tokens);
        self.actual_cost_usd = (self.actual_cost_usd - start.total_input_cost_usd).max(0.0);
        self.output_tokens_saved = self
            .output_tokens_saved
            .saturating_sub(start.output_tokens_saved);
        self.output_savings_usd = (self.output_savings_usd - start.output_savings_usd).max(0.0);
        settle_rollup_cache(
            &mut self.cache_read_tokens,
            &mut self.cache_savings_usd,
            &mut self.cache_read_cost_usd,
            start,
        );
    }
    fn is_empty_after_settle(&self) -> bool {
        self.estimated_tokens_saved == 0 && self.total_tokens_sent == 0
    }
}

impl BackfillSettle for HourlySavingsPoint {
    fn subtract_ring_start(&mut self, start: &RingStartTotals) {
        self.estimated_tokens_saved = self
            .estimated_tokens_saved
            .saturating_sub(start.tokens_saved);
        self.estimated_savings_usd =
            (self.estimated_savings_usd - start.compression_savings_usd).max(0.0);
        self.total_tokens_sent = self
            .total_tokens_sent
            .saturating_sub(start.total_input_tokens);
        self.actual_cost_usd = (self.actual_cost_usd - start.total_input_cost_usd).max(0.0);
        self.output_tokens_saved = self
            .output_tokens_saved
            .saturating_sub(start.output_tokens_saved);
        self.output_savings_usd = (self.output_savings_usd - start.output_savings_usd).max(0.0);
        settle_rollup_cache(
            &mut self.cache_read_tokens,
            &mut self.cache_savings_usd,
            &mut self.cache_read_cost_usd,
            start,
        );
        // The ring start carries no provider split, so each provider's read
        // figures still hold everything since history began. Unknown, not
        // exact: the hover falls back to the bucket's blended ratio.
        for provider in &mut self.by_provider {
            provider.cache_savings_usd = None;
            provider.cache_read_cost_usd = None;
        }
    }
    fn is_empty_after_settle(&self) -> bool {
        self.estimated_tokens_saved == 0 && self.total_tokens_sent == 0
    }
}

/// Like `drop_rollup_backfill`, but exact when the payload's raw ring is
/// available: the leading bucket's spurious content is precisely the ring's
/// starting cumulative totals, so subtract those and keep whatever real
/// traffic remains. Whole-bucket dropping stays as the fallback without a
/// ring, and for a bucket the subtraction empties. Dropping unconditionally
/// cost a full real day when the backend data dir was fresh (ring start
/// ~zero): the tracker predating the ring made today look like backfill, and
/// the lifetime card fell back to the tracker's partial observation
/// (2026-08-27: $0.50 shown against a $1.24 day).
fn settle_rollup_backfill<T: BackfillSettle>(
    native: Vec<T>,
    earliest_local: Option<&str>,
    ring_start: Option<&RingStartTotals>,
    key: impl Fn(&T) -> &str,
) -> Vec<T> {
    let Some(ring_start) = ring_start else {
        return drop_rollup_backfill(native, earliest_local, key);
    };
    let Some(earliest_local) = earliest_local else {
        return native;
    };
    let Some(first) = native.iter().map(|p| key(p).to_string()).min() else {
        return native;
    };
    if earliest_local >= first.as_str() {
        return native;
    }
    let mut native = native;
    if let Some(point) = native.iter_mut().find(|p| key(p) == first) {
        point.subtract_ring_start(ring_start);
    }
    native.retain(|p| key(p) != first.as_str() || !p.is_empty_after_settle());
    native
}

/// What a cached prefix token costs relative to a fresh input token.
///
/// Anthropic bills a cache read at 10% of the input rate; OpenAI's discount is
/// shallower, so 10% is the conservative choice across providers.
const CACHE_READ_PRICE_RATIO: f64 = 0.10;

/// The most any provider plausibly bills for a single input token, in USD per
/// million. Claude Fable 5 tops the Anthropic table at $10/M, but OpenAI's pro
/// tiers go higher (o3-pro $20/M; o1-pro is $150/M but rare enough to accept a
/// false fire on). $25 clears a blended o3-pro-heavy mix while staying under
/// the ~$33/M signature the 0.36.0 tool-schema contamination produced -- the
/// event this canary exists to catch. RUST-89's lone post-b86b91b event was an
/// o3-pro-class mix reading $20.11/M on the pinned, uncontaminated wheel.
///
/// Raised 25 -> 30 on 2026-09-09: RUST-DX fired at $25.08/M lifetime, worst
/// bucket $25.20/M, on the pinned 0.37.0 wheel -- 0.3% over the line, which is
/// a legit expensive mix and not a semantics change. $30 keeps a ~10% margin
/// under the contamination signature this exists to catch, and the canary was
/// churning resolve/regress cycles on a threshold that sat inside the noise.
const MAX_PLAUSIBLE_INPUT_USD_PER_M: f64 = 30.0;

/// True when the buckets imply a savings $/token that no provider charges for
/// an input token. A saved input token is worth exactly the rate it would have
/// been billed at, so a rate above every published input price means the
/// upstream wheel changed what `compression_savings_usd` contains (0.36.0
/// folded full-input-rate tool-schema dollars into it, implying $33/M).
///
/// The first cut compared against the rate actually paid on the same buckets --
/// self-calibrating, and wrong: `total_tokens_sent` counts provider cache
/// reads, which bill at a tenth of fresh input, so the paid rate is diluted by
/// the user's cache hit rate. Past ~37% reads that dilution alone clears a 1.5x
/// check, and Claude Code routinely runs 80%+. RUST-89/8C is what that cost: 12
/// events across 9 hosts on the pinned, uncontaminated 0.35.0, plus a live
/// /stats here reading 5.9x. The buckets carry no cache-free denominator
/// (`cache_read_tokens` is None for any day the app did not observe), so the
/// check is an absolute ceiling instead. Price paid: contamination that stays
/// under the ceiling on a cheap-model mix goes unseen.
fn savings_rate_implausible(daily_savings: &[DailySavingsPoint]) -> Option<f64> {
    let saved_usd: f64 = daily_savings.iter().map(|p| p.estimated_savings_usd).sum();
    let saved_tokens: u64 = daily_savings.iter().map(|p| p.estimated_tokens_saved).sum();
    // Volume floors: a handful of cheap requests is noise, not a semantics change.
    if saved_tokens < 1_000_000 || saved_usd < 1.0 {
        return None;
    }
    let savings_per_m = saved_usd / saved_tokens as f64 * 1e6;
    (savings_per_m > MAX_PLAUSIBLE_INPUT_USD_PER_M).then_some(savings_per_m)
}

/// The models carrying the most requests, most first, as `"name xN"` joined by
/// `", "`. `"unknown"` when the backend predates `by_model` or every row fell
/// under its sample floor.
fn top_models_by_requests(model_rates: &[crate::models::ModelSavingsRate]) -> String {
    let mut ranked: Vec<_> = model_rates.iter().collect();
    ranked.sort_by_key(|r| std::cmp::Reverse(r.requests));
    let listed: Vec<_> = ranked
        .iter()
        .take(3)
        .map(|r| format!("{} x{}", r.model, r.requests))
        .collect();
    if listed.is_empty() {
        return "unknown".into();
    }
    listed.join(", ")
}

/// Warn-only canary, once per process: a contaminated rate silently corrected
/// is worse than a loud one, so nothing is clamped -- the warn reaches Sentry
/// through the log bridge and the numbers keep rendering as reported.
fn warn_once_if_savings_rate_implausible(
    daily_savings: &[DailySavingsPoint],
    model_rates: &[crate::models::ModelSavingsRate],
    installed_wheel: impl FnOnce() -> Option<String>,
) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if WARNED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if let Some(savings_per_m) = savings_rate_implausible(daily_savings) {
        WARNED.store(true, std::sync::atomic::Ordering::Relaxed);
        // The raw sums and wheel version make the event self-diagnosing: a
        // legit expensive-model mix, a foreign backend on 6767, and real
        // contamination are indistinguishable from the rate alone (RUST-89,
        // 2026-09-01: $93.70/M on a 0.35.0-pinned install, undecidable).
        //
        // The lifetime rate alone still could not separate the two shapes this
        // canary has churned through four resolve/regress cycles on: one
        // contaminated day dragging an otherwise-sane series up, versus every
        // day sitting above the ceiling. The worst bucket says which, and the
        // configured upstream says whether Anthropic rates were applied to a
        // third-party endpoint's traffic -- both read off state already in hand.
        let saved_usd: f64 = daily_savings.iter().map(|p| p.estimated_savings_usd).sum();
        let saved_tokens: u64 = daily_savings.iter().map(|p| p.estimated_tokens_saved).sum();
        let wheel = installed_wheel().unwrap_or_else(|| "unknown".into());
        let bucket_rate =
            |p: &DailySavingsPoint| p.estimated_savings_usd / p.estimated_tokens_saved as f64 * 1e6;
        let worst = daily_savings
            .iter()
            .filter(|p| p.estimated_tokens_saved > 0)
            .max_by(|a, b| bucket_rate(a).total_cmp(&bucket_rate(b)))
            .map(|p| {
                format!(
                    "{} at ${:.2}/M (${:.2} / {} tok)",
                    p.date,
                    bucket_rate(p),
                    p.estimated_savings_usd,
                    p.estimated_tokens_saved
                )
            })
            .unwrap_or_else(|| "none".into());
        let upstream = crate::upstream_override::get().mode;
        // The one dimension the rate alone cannot supply. $43/M is contamination
        // on a Sonnet-only install and an ordinary Tuesday on one running
        // o1-pro ($150/M input), and every past firing of this canary
        // (RUST-89/8C/DX/HB) was closed on a guess because the event did not say
        // which. Requests-weighted, because that is what sets the blended rate --
        // `model_rates` arrives sorted by savings percent instead.
        let top_models = top_models_by_requests(model_rates);
        // Fixed fingerprint, numbers as extras: every dollar figure in the
        // message text is different on every host, so the bridged warn opened
        // one issue per machine per day (RUST-DX, RUST-89, RUST-8C are the same
        // canary) and no resolve could ever stick. Same split the zero-savings
        // and basis canaries already use; logging.rs drops the bridged twin.
        sentry::with_scope(
            |scope| {
                scope.set_tag("flow", "savings_rate_implausible");
                scope.set_tag("wheel", wheel.as_str());
                scope.set_extra("usd_per_m", savings_per_m.into());
                scope.set_extra("ceiling_usd_per_m", MAX_PLAUSIBLE_INPUT_USD_PER_M.into());
                scope.set_extra("saved_usd", saved_usd.into());
                // NOT "*_tokens": Sentry's scrubber nulls those keys.
                scope.set_extra("saved_toks", saved_tokens.into());
                scope.set_extra("worst_bucket", worst.clone().into());
                scope.set_extra("upstream", format!("{upstream:?}").into());
                scope.set_extra("top_models", top_models.clone().into());
                scope.set_fingerprint(Some(&["savings_rate_implausible"]));
            },
            || {
                sentry::capture_message(
                    "savings rate implausible: buckets imply more per saved token than any \
                     provider bills for an input token",
                    sentry::Level::Warning,
                );
            },
        );
        log::warn!(
            "savings rate implausible: buckets imply ${savings_per_m:.2}/M saved (${saved_usd:.2} \
             across {saved_tokens} tokens, wheel {wheel}), above the \
             ${MAX_PLAUSIBLE_INPUT_USD_PER_M:.2}/M ceiling for an input token; upstream savings \
             semantics likely changed under the pinned wheel; worst bucket {worst}, upstream \
             {upstream:?}, top models {top_models}"
        );
    }
}

/// Lifetime dollars saved by tool-schema deferral.
///
/// Tool definitions are re-sent on every request and sit at the very front of
/// the prompt, so on all but the first request of a session they would have
/// been billed as cache reads, not fresh input. Pricing them at the full input
/// rate -- the way compression is priced -- would overstate this layer roughly
/// tenfold, so it gets the cache-read rate instead.
///
/// The per-token input rate is the one the compression layer already implies
/// from the same buckets, so a user on cheaper models is priced at their own
/// models' rates. Returns 0 until there are enough compression buckets to
/// derive a rate from.
/// Per-bucket twin of [`tool_schema_savings_usd`]: prices one bucket's deferral
/// with the blended $/token that same bucket's compression implies, at the
/// cache-read ratio. Falls back to zero rather than guessing when the bucket
/// has no compression to blend from -- a made-up price on an empty bucket
/// would be indistinguishable from real savings.
fn bucket_tool_schema_usd(bucket_usd: f64, bucket_tokens: u64, tool_tokens: u64) -> f64 {
    if tool_tokens == 0 || bucket_tokens == 0 || bucket_usd <= 0.0 {
        return 0.0;
    }
    (bucket_usd / bucket_tokens as f64) * CACHE_READ_PRICE_RATIO * tool_tokens as f64
}

fn tool_schema_savings_usd(daily_savings: &[DailySavingsPoint], tokens_saved: u64) -> f64 {
    if tokens_saved == 0 {
        return 0.0;
    }
    let usd: f64 = daily_savings.iter().map(|p| p.estimated_savings_usd).sum();
    let tokens: u64 = daily_savings.iter().map(|p| p.estimated_tokens_saved).sum();
    if tokens == 0 || usd <= 0.0 {
        return 0.0;
    }
    (usd / tokens as f64) * CACHE_READ_PRICE_RATIO * tokens_saved as f64
}

/// Lifetime dollars saved by output shaping.
///
/// The daily buckets only carry this layer from the day the backend's rollups
/// started reporting it, which is far later than the shaper itself started
/// working: on 2026-08-06 the buckets held 2.66M output tokens across 4 days
/// while the shaper's own durable estimator held 17.38M across 48,638 requests.
/// Summing the buckets therefore understates the layer roughly six-fold.
///
/// The estimator has no timestamps -- it is a set of stratified running sums --
/// so its total can only be a lifetime figure, and it is priced with the
/// blended $/token the tracked buckets already imply rather than a hardcoded
/// rate, so a user on cheaper models is priced at their own models' rates.
///
/// Falls back to the bucket sum whenever the estimator is absent, is smaller
/// (a re-seeded baseline), or the buckets carry no rate to price with. The two
/// sources measure the same layer, so this replaces the bucket sum, never adds
/// to it. `estimator_tokens_saved` is the live `/stats` reading when the
/// backend is up, or the tracker's persisted last reading during cold start.
///
/// Audit finding #50 (price the ledger total instead, $0 when the ledger
/// scores nothing, never floored by the credited buckets) is held back as a
/// product decision: it visibly drops the lifetime headline on update. See
/// /Users/garmlucassen/Code/headroom-audit-2026-09-29/findings.json.
fn lifetime_output_savings_usd(
    daily_savings: &[DailySavingsPoint],
    estimator_tokens_saved: Option<u64>,
) -> f64 {
    let bucket_usd: f64 = daily_savings.iter().map(|p| p.output_savings_usd).sum();
    let bucket_tokens: u64 = daily_savings.iter().map(|p| p.output_tokens_saved).sum();

    let Some(tokens_saved) = estimator_tokens_saved else {
        return bucket_usd;
    };
    if bucket_tokens == 0 || bucket_usd <= 0.0 || tokens_saved <= bucket_tokens {
        return bucket_usd;
    }

    let usd_per_token = bucket_usd / bucket_tokens as f64;
    usd_per_token * tokens_saved as f64
}

/// For days before `cutoff_date` (exclusive), the tracker is preferred.
/// For days on/after `cutoff_date`, native history is preferred.
/// Falls back to whichever source has data when the preferred one is absent,
/// except a tracker day after `utc_today_key` (the UTC date): east of UTC
/// that local day's hours are already inside history's live UTC bucket.
fn merge_daily_savings(
    tracker: Vec<DailySavingsPoint>,
    history: Vec<DailySavingsPoint>,
    cutoff_date: &str,
    utc_today_key: &str,
) -> Vec<DailySavingsPoint> {
    use std::collections::BTreeMap;
    // Index the local tracker by date so a desynced history point can fall back
    // to it (see the zero-spend guard below).
    let tracker_by_date: BTreeMap<String, DailySavingsPoint> = tracker
        .iter()
        .map(|p| (p.date.clone(), p.clone()))
        .collect();

    let mut by_date: BTreeMap<String, DailySavingsPoint> = BTreeMap::new();
    // Post-cutoff: history wins, tracker fills gaps so today's local activity still shows.
    // Pre-cutoff: tracker-only; history is ignored to avoid pulling in pre-v6 schema drift.
    for p in history {
        if p.date.as_str() >= cutoff_date {
            // The backend rollup transiently reports compression savings with zero
            // tokens/cost when its cost counter lags the savings accumulator (a
            // desync that self-heals; see RUST-3S/3V). When that happens and the
            // local tracker recorded real spend that day, prefer the tracker point
            // rather than surfacing a savings-with-zero-spend day.
            let history_desynced = p.estimated_savings_usd > 0.000_001
                && p.actual_cost_usd == 0.0
                && p.total_tokens_sent == 0;
            if history_desynced {
                if let Some(t) = tracker_by_date.get(p.date.as_str()) {
                    if t.total_tokens_sent > 0 {
                        by_date.insert(p.date.clone(), t.clone());
                        continue;
                    }
                }
            }
            by_date.insert(p.date.clone(), p);
        }
    }
    let history_has_live_day = by_date.contains_key(utc_today_key);
    for p in tracker {
        if p.date.as_str() < cutoff_date {
            by_date.insert(p.date.clone(), p);
        } else {
            match by_date.entry(p.date.clone()) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    // History wins the bucket, but the backend rollup has no
                    // new-input dimension: keep the locally-sampled value so
                    // the new-input rate keeps its coverage.
                    let merged = entry.get_mut();
                    merged.new_input_tokens = merged.new_input_tokens.max(p.new_input_tokens);
                }
                // A local day ahead of UTC (a UTC+ morning before UTC
                // midnight): the live UTC bucket already counts its hours.
                std::collections::btree_map::Entry::Vacant(_)
                    if history_has_live_day && p.date.as_str() > utc_today_key => {}
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(p);
                }
            }
        }
    }
    by_date.into_values().collect()
}

/// Same logic as `merge_daily_savings` but for hourly buckets keyed by hour string.
fn merge_hourly_savings(
    tracker: Vec<HourlySavingsPoint>,
    history: Vec<HourlySavingsPoint>,
    cutoff_hour: &str,
) -> Vec<HourlySavingsPoint> {
    use std::collections::BTreeMap;
    let mut by_hour: BTreeMap<String, HourlySavingsPoint> = BTreeMap::new();
    for p in history {
        if p.hour.as_str() >= cutoff_hour {
            by_hour.insert(p.hour.clone(), p);
        }
    }
    for p in tracker {
        if p.hour.as_str() < cutoff_hour {
            by_hour.insert(p.hour.clone(), p);
        } else {
            match by_hour.entry(p.hour.clone()) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    // See merge_daily_savings: rollups carry no new-input.
                    let merged = entry.get_mut();
                    merged.new_input_tokens = merged.new_input_tokens.max(p.new_input_tokens);
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(p);
                }
            }
        }
    }
    by_hour.into_values().collect()
}

fn begin_bootstrap_transition(
    current: &BootstrapProgress,
    python_installed: bool,
) -> (BootstrapProgress, Option<bool>) {
    // The runtime can be on disk while the worker is still starting the proxy.
    if current.running {
        return (current.clone(), None);
    }
    if python_installed {
        return (bootstrap_proxy_starting_state(), Some(true));
    }
    (
        BootstrapProgress {
            running: true,
            complete: false,
            failed: false,
            current_step: "Preparing install".into(),
            message: "Initializing installer workflow.".into(),
            current_step_eta_seconds: 3,
            overall_percent: 2,
        },
        Some(false),
    )
}

fn bootstrap_proxy_starting_state() -> BootstrapProgress {
    BootstrapProgress {
        running: true,
        complete: false,
        failed: false,
        current_step: "Starting Headroom".into(),
        message: "Starting Headroom for the first time (this can take ~1-2 minutes)…".into(),
        current_step_eta_seconds: 45,
        overall_percent: 95,
    }
}

fn apply_bootstrap_step(
    _current: &BootstrapProgress,
    step: BootstrapStepUpdate,
) -> BootstrapProgress {
    BootstrapProgress {
        running: true,
        complete: false,
        failed: false,
        current_step: step.step.into(),
        message: step.message,
        current_step_eta_seconds: step.eta_seconds,
        overall_percent: step.percent,
    }
}

fn bootstrap_complete_state() -> BootstrapProgress {
    BootstrapProgress {
        running: false,
        complete: true,
        failed: false,
        current_step: "Install complete".into(),
        message: "Headroom is ready.".into(),
        current_step_eta_seconds: 0,
        overall_percent: 100,
    }
}

fn bootstrap_failed_state(current: &BootstrapProgress, message: String) -> BootstrapProgress {
    BootstrapProgress {
        running: false,
        complete: false,
        failed: true,
        current_step: "Install failed".into(),
        message,
        current_step_eta_seconds: 0,
        overall_percent: current.overall_percent.max(1),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_start_reads_the_first_interactive_reply() {
        let dir = tempfile::TempDir::new().unwrap();
        let write = |name: &str, lines: &[&str]| {
            let path = dir.path().join(name);
            std::fs::write(&path, lines.join("\n")).unwrap();
            path
        };
        let reply = |entrypoint: &str, sidechain: bool, read: u64| {
            format!(
                r#"{{"type":"assistant","isSidechain":{sidechain},"entrypoint":"{entrypoint}","cwd":"/w/proj","message":{{"usage":{{"input_tokens":5,"cache_creation_input_tokens":1000,"cache_read_input_tokens":{read}}}}}}}"#
            )
        };
        let user = r#"{"type":"user","message":{"content":"hi"}}"#;
        let side = reply("cli", true, 1);
        let main = reply("claude-vscode", false, 60_000);
        let interactive = write("a.jsonl", &[user, &side, &main, &reply("cli", false, 9)]);
        assert_eq!(
            super::session_start_tokens(&interactive),
            Some(("/w/proj".to_string(), 61_005))
        );
        let headless = write("b.jsonl", &[user, &reply("sdk-cli", false, 60_000)]);
        assert_eq!(super::session_start_tokens(&headless), None);
    }

    #[test]
    fn startup_median_skips_headless_runs_before_taking_the_newest_ten() {
        // A project automated more than used by hand: its newest ten sessions
        // are `claude -p` runs, the interactive ones older.
        let dir = tempfile::TempDir::new().unwrap();
        let now = std::time::SystemTime::now();
        let reply = |entrypoint: &str, read: u64| {
            format!(
                r#"{{"type":"assistant","entrypoint":"{entrypoint}","cwd":"/w/proj","message":{{"usage":{{"input_tokens":0,"cache_read_input_tokens":{read}}}}}}}"#
            )
        };
        let session = |name: String, line: String, age_secs: u64| {
            let path = dir.path().join(name);
            fs::write(&path, line).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age_secs))
                .unwrap();
        };
        for i in 0..6u64 {
            session(format!("i{i}.jsonl"), reply("cli", 40_000 + i), 3_600 + i);
        }
        for i in 0..10u64 {
            session(format!("h{i}.jsonl"), reply("sdk-cli", 90_000), i);
        }
        let cutoff = now - std::time::Duration::from_secs(7 * 24 * 3600);
        assert_eq!(
            super::project_startup_median(dir.path(), cutoff),
            Some(("proj".to_string(), 40_003))
        );
    }

    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn session_jsonl_files_list_oldest_first() {
        // RUST-P3 changed how the mtimes are read (once each); the order the
        // learn scan relies on stays oldest-first, jsonl only.
        let dir = tempfile::tempdir().expect("tempdir");
        let now = std::time::SystemTime::now();
        for (name, age_secs) in [("b.jsonl", 10), ("a.jsonl", 30), ("c.jsonl", 0)] {
            let path = dir.path().join(name);
            fs::write(&path, "{}\n").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age_secs))
                .unwrap();
        }
        fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let names: Vec<_> = super::list_session_jsonl_files(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.jsonl", "b.jsonl", "c.jsonl"]);
    }

    #[test]
    fn cache_integrity_report_is_allowlisted_and_throttled() {
        use super::{CacheIntegrityReport, CacheIntegrityReporter, Duration, Instant};
        let mut payload = serde_json::json!({"prefix_cache": {"desktop_integrity": {
            "boot_id": "0123456789abcdef0123456789abcdef", "count": 1,
            "kind": "tracker_reset", "stable_messages": 861, "first_changed_message": 3,
            "previously_cached_tokens": 503505, "cache_read_tokens": 7259,
            "cache_write_tokens": 491260, "unexpected_prompt": "private content"
        }}});
        let mut report = CacheIntegrityReport::from_stats(&payload.to_string()).unwrap();
        assert!(!serde_json::to_string(&report)
            .unwrap()
            .contains("private content"));
        let mut reporter = CacheIntegrityReporter::default();
        let start = Instant::now();
        assert!(reporter.should_report(&report, start));
        assert!(!reporter.should_report(&report, start + Duration::from_secs(3601)));
        report.count = 2;
        assert!(!reporter.should_report(&report, start + Duration::from_secs(12)));
        report.boot_id = "fedcba9876543210fedcba9876543210".into();
        report.count = 1;
        assert!(!reporter.should_report(&report, start + Duration::from_secs(24)));
        report.count = 2;
        assert!(reporter.should_report(&report, start + Duration::from_secs(3601)));

        assert!(CacheIntegrityReport::from_stats("{}").is_none());
        assert!(CacheIntegrityReport::from_stats("not json").is_none());
        for (key, value) in [
            ("boot_id", serde_json::json!("user-supplied-content")),
            ("count", serde_json::json!(0)),
            ("kind", serde_json::json!("arbitrary-message")),
            ("first_changed_message", serde_json::json!(861)),
            ("cache_read_tokens", serde_json::json!(503505)),
            ("cache_write_tokens", serde_json::json!(0)),
        ] {
            let previous = payload["prefix_cache"]["desktop_integrity"][key].clone();
            payload["prefix_cache"]["desktop_integrity"][key] = value;
            assert!(
                CacheIntegrityReport::from_stats(&payload.to_string()).is_none(),
                "{key}"
            );
            payload["prefix_cache"]["desktop_integrity"][key] = previous;
        }
    }

    #[test]
    fn cache_integrity_sentry_event_is_grouped_and_contains_no_prompt() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Recorder(Mutex<Vec<sentry::protocol::Event<'static>>>);
        impl sentry::Transport for Recorder {
            fn send_envelope(&self, envelope: sentry::Envelope) {
                if let Some(event) = envelope.event() {
                    self.0.lock().unwrap().push(event.clone());
                }
            }
        }
        let recorder = Arc::new(Recorder::default());
        let client = sentry::Client::from(sentry::ClientOptions {
            dsn: Some("https://public@sentry.invalid/1".parse().unwrap()),
            transport: Some(Arc::new(recorder.clone())),
            ..Default::default()
        });
        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::new(client)),
            Arc::new(Default::default()),
        ));
        let payload = serde_json::json!({"prefix_cache": {"desktop_integrity": {
            "boot_id": "0123456789abcdef0123456789abcdef", "count": 1,
            "kind": "tracker_reset", "stable_messages": 861, "first_changed_message": 3,
            "previously_cached_tokens": 503505, "cache_read_tokens": 7259,
            "cache_write_tokens": 491260, "unexpected_prompt": "private content"
        }}})
        .to_string();
        sentry::Hub::run(hub, || {
            super::report_cache_integrity(&payload);
            super::report_cache_integrity(&payload);
        });
        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].fingerprint.as_ref(),
            ["cache-prefix-integrity", "tracker_reset"]
        );
        assert_eq!(events[0].level, sentry::Level::Warning);
        assert_eq!(events[0].tags["provider"], "anthropic");
        assert!(!serde_json::to_string(&events[0])
            .unwrap()
            .contains("private content"));
        // Sentry nulls any extra key containing "token" -- and did, on every
        // RUST-DP event -- so the sizes must reach it under other names.
        let integrity = events[0].extra["cache_integrity"].as_object().unwrap();
        assert!(
            integrity.keys().all(|k| !k.contains("token")),
            "{:?}",
            integrity.keys().collect::<Vec<_>>()
        );
        assert_eq!(integrity["previously_cached_toks"], 503505);
        assert_eq!(integrity["cache_read_toks"], 7259);
        assert_eq!(integrity["cache_write_toks"], 491260);
    }

    #[test]
    fn main_worktree_root_resolves_linked_worktrees_only() {
        use super::main_worktree_root;
        let base = std::env::temp_dir().join(format!("hd-wt-root-{}", std::process::id()));
        let main = base.join("repo");
        let gitdir = main.join(".git/worktrees/san-salvador");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let wt = base.join("ws/san-salvador");
        fs::create_dir_all(wt.join("src")).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        // A submodule's .git file points at a gitdir with no `commondir`.
        let sub = main.join("vendor/lib");
        let sub_gitdir = main.join(".git/modules/lib");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&sub_gitdir).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../../.git/modules/lib\n").unwrap();

        let canonical_main = fs::canonicalize(&main).unwrap();
        assert_eq!(main_worktree_root(&wt), Some(canonical_main.clone()));
        assert_eq!(main_worktree_root(&wt.join("src")), Some(canonical_main));
        assert_eq!(main_worktree_root(&main), None);
        assert_eq!(main_worktree_root(&sub), None);
        assert_eq!(main_worktree_root(&base), None);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn strip_extended_length_prefix_handles_windows_and_unix_forms() {
        let f = super::strip_extended_length_prefix;
        assert_eq!(
            f(r"\\?\C:\Users\garm\code\headroom-desktop-main".into()),
            r"C:\Users\garm\code\headroom-desktop-main"
        );
        assert_eq!(
            f(r"\\?\UNC\server\share\proj".into()),
            r"\\server\share\proj"
        );
        assert_eq!(
            f("/Users/garm/code/headroom-desktop".into()),
            "/Users/garm/code/headroom-desktop"
        );
    }

    #[test]
    fn status_dll_init_failed_matches_the_exit_code_sentry_reports() {
        // RUST-7N's title says "powershell exited with status Some(-1073741502)";
        // the benign-classification in kill_processes_by_command_pattern only
        // works if the hex constant converts to exactly that decimal.
        assert_eq!(super::STATUS_DLL_INIT_FAILED, -1073741502);
    }

    #[test]
    fn session_teardown_exits_are_benign_but_real_failures_are_not() {
        // RUST-9A's title says "powershell exited with status Some(1073807364)"
        // (0x40010004, DBG_TERMINATE_PROCESS: the session killed powershell
        // mid-sweep). Teardown statuses must be classified benign; a plain
        // script failure (exit 1) or the self-kill of RUST-6F (-1) must not.
        use super::is_session_teardown_exit;
        assert!(is_session_teardown_exit(super::STATUS_DLL_INIT_FAILED));
        assert!(is_session_teardown_exit(1073807364)); // DBG_TERMINATE_PROCESS
        assert!(is_session_teardown_exit(-1073741510)); // STATUS_CONTROL_C_EXIT
        assert!(!is_session_teardown_exit(0));
        assert!(!is_session_teardown_exit(1));
        assert!(!is_session_teardown_exit(-1));
    }

    #[test]
    fn stats_fetch_failure_category_splits_the_grab_bag() {
        // RUST-6V held 53 timeouts + 47 404s under one un-resolvable issue.
        use super::stats_fetch_failure_category as cat;
        assert_eq!(cat("timed out after 15s"), "timeout");
        assert_eq!(cat("HTTP 404 Not Found"), "http-404");
        assert_eq!(cat("HTTP 503 Service Unavailable"), "http-503");
        assert_eq!(cat("payload had no recognised savings fields"), "payload");
        assert_eq!(cat("no local host answered"), "unreachable");
        assert_eq!(
            cat("error sending request for url (http://127.0.0.1:6767/stats)"),
            "transport"
        );
    }

    use chrono::{DateTime, Datelike, Local, TimeZone, Timelike, Utc};

    use crate::storage::{config_file, ensure_data_dirs, telemetry_file};

    use crate::models::{
        ActivityEvent, BootstrapProgress, DailySavingsPoint, HourlySavingsPoint,
        RuntimeUpgradeFailure, UpgradeFailurePhase,
    };
    use crate::tool_manager::BootstrapStepUpdate;

    use super::{
        aggregate_weekly_totals, apply_bootstrap_step, begin_bootstrap_transition,
        boot_validation_stalled, boot_validation_timed_out, bootstrap_complete_state,
        bootstrap_failed_state, classify_startup_error, cpu_time_advanced, drop_rollup_backfill,
        hf_cache_grew, intercept_bind_hint, lifetime_output_savings_usd,
        lifetime_token_milestones_crossed, log_mtime_advanced, lone_stats_stall,
        merge_daily_savings, merge_hourly_savings, most_recent_monday, note_stats_fetch_success,
        parse_headroom_stats_from_json, parse_headroom_stats_history_from_json, parse_ps_cpu_time,
        pick_cache_fields, proxy_readyz_503_body_is_upstream_only,
        proxy_readyz_status_is_reachable, rebuild_persisted_savings_from_records,
        savings_rate_implausible, settle_rollup_backfill, stats_fetch_stall_context,
        stats_fetch_warn_interval, support_tier_for_platform, tcp_port_accepts_connection,
        tool_schema_savings_usd, top_models_by_requests, total_dir_size_bytes,
        warn_stats_fetch_failed, AppState, BackfillSettle, BootValidationOutcome,
        ClaudeProjectScan, DailySavingsBucket, Duration, HeadroomDashboardStats,
        HeadroomSavingsHistoryPoint, HeadroomSavingsHistoryResponse, HeadroomSavingsRollupPoint,
        Instant, OutputSampleBucket, PersistedSavingsState, ProviderRollupDelta, RingStartTotals,
        SavingsObservation, SavingsRecord, SavingsTracker, OUTPUT_SAMPLE_SERIES_VERSION,
        STATS_FETCH_LAST_FAILED_AT, STATS_FETCH_LAST_OK, STATS_FETCH_RECOVERED_AT,
        STATS_FETCH_RECOVERY_WINDOW, STATS_FETCH_WARNED_AT, STATS_FETCH_WARN_INTERVAL,
        STATS_FETCH_WARN_MAX_INTERVAL, TEST_BACKEND_PORT, TEST_PROXY_PORT,
    };

    #[test]
    fn drop_rollup_backfill_removes_first_bucket_the_tracker_already_covers() {
        // The rollup's first delta is measured against zero, so it carries all
        // pre-series history -- counting it next to the tracker's own record of
        // the same period nearly doubles the lifetime total (2026-08-06: a
        // $5,134 bucket against $5,382 of lifetime savings).
        let native = vec![
            daily("2026-08-02", 900_000, 5134.28),
            daily("2026-08-03", 500, 3.35),
        ];
        let tracker_covers_earlier = ["2026-07-15"];
        let kept = drop_rollup_backfill(
            native.clone(),
            tracker_covers_earlier.iter().copied().min(),
            |p| p.date.as_str(),
        );
        assert_eq!(
            kept.iter().map(|p| p.date.as_str()).collect::<Vec<_>>(),
            vec!["2026-08-03"]
        );

        // Fresh install: the backfill bucket is the only record of that
        // history, so it has to stay.
        let kept = drop_rollup_backfill(native.clone(), None, |p| p.date.as_str());
        assert_eq!(kept.len(), 2);

        // Tracker starts with the series: nothing predates it, nothing to drop.
        let kept = drop_rollup_backfill(native, Some("2026-08-02"), |p| p.date.as_str());
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn settle_rollup_backfill_keeps_a_real_day_minus_the_ring_start() {
        // Fresh backend data dir: the ring's first checkpoint is near zero, so
        // the leading bucket is a genuine day, not backfill. Dropping it showed
        // a $0.50 lifetime against a $0.91 "saved today" on 2026-08-27.
        let native = vec![daily("2026-08-27", 480_748, 1.244165)];
        let ring_start = RingStartTotals {
            tokens_saved: 1_917,
            compression_savings_usd: 0.003834,
            total_input_tokens: 48_545,
            total_input_cost_usd: 0.11771,
            output_tokens_saved: 0,
            output_savings_usd: 0.0,
            ..Default::default()
        };
        let settled = settle_rollup_backfill(native, Some("2026-08-20"), Some(&ring_start), |p| {
            p.date.as_str()
        });
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].estimated_tokens_saved, 478_831);
        assert!((settled[0].estimated_savings_usd - 1.240331).abs() < 1e-9);

        // A true backfill lump -- counters survived a trim or reset, so the
        // whole bucket is pre-ring history -- still empties and drops.
        let native = vec![
            daily("2026-08-02", 900_000, 5134.28),
            daily("2026-08-03", 500, 3.35),
        ];
        let lump = RingStartTotals {
            tokens_saved: 900_000,
            compression_savings_usd: 5134.28,
            ..RingStartTotals::default()
        };
        let settled =
            settle_rollup_backfill(native.clone(), Some("2026-07-15"), Some(&lump), |p| {
                p.date.as_str()
            });
        assert_eq!(
            settled.iter().map(|p| p.date.as_str()).collect::<Vec<_>>(),
            vec!["2026-08-03"]
        );

        // No raw ring in the payload: fall back to the whole-bucket drop.
        let settled = settle_rollup_backfill(native.clone(), Some("2026-07-15"), None, |p| {
            p.date.as_str()
        });
        assert_eq!(settled.len(), 1);

        // Tracker does not predate the ring: untouched either way.
        let settled =
            settle_rollup_backfill(native, Some("2026-08-02"), Some(&lump), |p| p.date.as_str());
        assert_eq!(settled.len(), 2);
    }

    #[test]
    fn parser_extracts_ring_start_from_the_oldest_raw_checkpoint() {
        let body = r#"{
            "lifetime": { "tokens_saved": 10, "compression_savings_usd": 0.1 },
            "series": { "daily": [] },
            "history": [
                { "timestamp": "2026-08-27T11:00:00Z", "total_tokens_saved": 60,
                  "compression_savings_usd": 0.6, "total_input_tokens": 600,
                  "total_input_cost_usd": 0.06, "cache_read_tokens": 0 },
                { "timestamp": "2026-08-27T10:00:00Z", "total_tokens_saved": 50,
                  "compression_savings_usd": 0.5, "total_input_tokens": 500,
                  "total_input_cost_usd": 0.05, "cache_read_tokens": 0 }
            ]
        }"#;
        let parsed = parse_headroom_stats_history_from_json(body).expect("parsed");
        let start = parsed.ring_start.expect("ring start");
        assert_eq!(start.tokens_saved, 50);
        assert!((start.compression_savings_usd - 0.5).abs() < 1e-9);
        assert_eq!(start.total_input_tokens, 500);
        assert_eq!(start.output_tokens_saved, 0);
    }

    #[test]
    fn lifetime_card_never_reads_below_saved_today_on_a_fresh_ring() {
        // Full display-pipeline regression for 2026-08-27: fresh backend data
        // dir (ring starts near zero) + tracker history older than the ring.
        // The daily settle used to drop the whole live day, so the lifetime
        // card (daily sum) read $0.50 while "saved today" (hourly sum, which
        // only lost one hour) read $0.91.
        let ring_start = RingStartTotals {
            tokens_saved: 1_917,
            compression_savings_usd: 0.003834,
            ..RingStartTotals::default()
        };
        // The backend's rollups for the live day.
        let native_daily = vec![daily("2026-08-27", 480_748, 1.244165)];
        let mut native_hourly = vec![
            hourly("2026-08-27T10:00", 250_000),
            hourly("2026-08-27T11:00", 180_000),
            hourly("2026-08-27T12:00", 50_748),
        ];
        native_hourly[0].estimated_savings_usd = 0.53;
        native_hourly[1].estimated_savings_usd = 0.60;
        native_hourly[2].estimated_savings_usd = 0.114165;
        // The local tracker predates the ring and only saw part of today.
        let tracker_daily = vec![
            daily("2026-08-20", 134_000, 0.30),
            daily("2026-08-27", 200_000, 0.50),
        ];
        let tracker_hourly = vec![
            hourly("2026-08-20T09:00", 134_000),
            hourly("2026-08-27T11:00", 200_000),
        ];

        let settled_daily = settle_rollup_backfill(
            native_daily,
            tracker_daily.iter().map(|p| p.date.as_str()).min(),
            Some(&ring_start),
            |p| p.date.as_str(),
        );
        let settled_hourly = settle_rollup_backfill(
            native_hourly,
            tracker_hourly.iter().map(|p| p.hour.as_str()).min(),
            Some(&ring_start),
            |p| p.hour.as_str(),
        );
        let merged_daily =
            merge_daily_savings(tracker_daily, settled_daily, "2026-06-02", "2026-08-27");
        let merged_hourly =
            merge_hourly_savings(tracker_hourly, settled_hourly, "2026-06-02T00:00");

        // The two figures the Home screen renders.
        let lifetime: f64 = merged_daily.iter().map(|p| p.estimated_savings_usd).sum();
        let today: f64 = merged_hourly
            .iter()
            .filter(|p| p.hour.starts_with("2026-08-27"))
            .map(|p| p.estimated_savings_usd + p.output_savings_usd)
            .sum();
        assert!(
            lifetime >= today,
            "lifetime {lifetime} must cover saved-today {today}"
        );
        // Today survives at full ring value minus the ring start, on both
        // series -- not the tracker's partial $0.50 observation.
        assert!((today - 1.240331).abs() < 1e-9, "{today}");
        assert!((lifetime - (0.30 + 1.240331)).abs() < 1e-9, "{lifetime}");
    }

    #[test]
    fn lifetime_output_savings_prices_the_estimators_full_history() {
        // Buckets: 2 days, 100k tokens for $2.50 -> $25/M blended.
        let mut buckets = vec![daily("2026-08-04", 0, 0.0), daily("2026-08-05", 0, 0.0)];
        buckets[0].output_tokens_saved = 40_000;
        buckets[0].output_savings_usd = 1.0;
        buckets[1].output_tokens_saved = 60_000;
        buckets[1].output_savings_usd = 1.5;

        // The estimator covers history the rollups never carried: price all of
        // it at the buckets' own rate.
        let usd = lifetime_output_savings_usd(&buckets, Some(1_000_000));
        assert!((usd - 25.0).abs() < 1e-9, "{usd}");

        // Re-seeded / lagging estimator: never go below what we can see.
        let usd = lifetime_output_savings_usd(&buckets, Some(10_000));
        assert!((usd - 2.5).abs() < 1e-9, "{usd}");

        // No estimate at all (old backend, unseeded baseline).
        let usd = lifetime_output_savings_usd(&buckets, None);
        assert!((usd - 2.5).abs() < 1e-9, "{usd}");

        // No priced buckets yet: nothing to extrapolate a rate from.
        let empty = vec![daily("2026-08-04", 0, 0.0)];
        assert_eq!(lifetime_output_savings_usd(&empty, Some(1_000_000)), 0.0);
    }

    #[test]
    fn backend_output_samples_fill_buckets_without_double_counting() {
        let mut tracker = make_tracker();
        let output = |map: &std::collections::BTreeMap<String, DailySavingsBucket>| {
            map.values().fold((0u64, 0.0f64), |(t, u), b| {
                (t + b.output_tokens_saved, u + b.output_savings_usd)
            })
        };

        // First reading seeds: the lifetime total is not this hour's work.
        assert!(!tracker.sample_backend_output((1_000, 10.0)));
        assert!(tracker.hourly_savings.is_empty());

        assert!(tracker.sample_backend_output((1_050, 10.5)));
        // Shallow dip (restart onto a lagging checkpoint) holds the mark, so
        // the climb back to 1_050 is not banked a second time.
        assert!(!tracker.sample_backend_output((1_040, 10.4)));
        assert!(tracker.sample_backend_output((1_060, 10.6)));
        // A wipe rebases, so real work after it still lands.
        assert!(!tracker.sample_backend_output((10, 0.1)));
        assert!(tracker.sample_backend_output((30, 0.3)));

        for map in [&tracker.hourly_savings, &tracker.daily_savings] {
            let (tokens, usd) = output(map);
            assert_eq!(tokens, 80);
            assert!((usd - 0.8).abs() < 1e-9, "{usd}");
        }

        // Replacing session input buckets must not evict a bucket that still
        // carries output.
        let hour = tracker.hourly_savings.keys().next().unwrap().clone();
        tracker.add_hourly_delta(&hour, 1.0, 100, 0.0, 0, 0);
        tracker.subtract_hourly_delta(&hour, 1.0, 100, 0.0, 0, 0);
        assert!(tracker.hourly_savings.contains_key(&hour));
    }

    /// West of UTC in the evening the local date is an archived UTC rollup
    /// whose day has ended; the output belongs to the next UTC day's rollup.
    #[test]
    fn backend_output_skips_a_utc_rollup_sharing_the_local_date() {
        let mut tracker = make_tracker();
        let day = super::day_key_from_hour_key(&super::local_hour_key(Local::now()));
        let rollup = DailySavingsBucket {
            output_tokens_saved: 500,
            output_savings_usd: 5.0,
            utc_keyed: true,
            ..DailySavingsBucket::default()
        };
        tracker.daily_savings.insert(day.clone(), rollup);
        assert!(!tracker.sample_backend_output((1_000, 10.0)));
        assert!(tracker.sample_backend_output((1_050, 10.5)));
        assert_eq!(tracker.daily_savings[&day], rollup);
        let hourly: u64 = tracker
            .hourly_savings
            .values()
            .map(|b| b.output_tokens_saved)
            .sum();
        assert_eq!(hourly, 50, "the local hour still gets its output");
    }

    #[test]
    fn tool_schema_tokens_accumulate_across_backend_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("config")).expect("config dir");
        let mut tracker = SavingsTracker::load_or_create(dir.path()).expect("tracker");

        // First reading of a process is a baseline, never a delta: a backend
        // that was already running when the app attached must not have its
        // whole counter counted as new savings.
        tracker.accumulate_tool_schema_tokens(30_000);
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 0);

        tracker.accumulate_tool_schema_tokens(50_000);
        tracker.accumulate_tool_schema_tokens(90_000);
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 60_000);

        // Backend restart: the counter drops. Reseed rather than underflow or
        // re-add the whole new total.
        tracker.accumulate_tool_schema_tokens(1_000);
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 60_000);
        tracker.accumulate_tool_schema_tokens(4_000);
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 63_000);

        // The lifetime total survives a reload; the process watermark does not,
        // so the next backend's first reading is a baseline again.
        tracker.persist_state().expect("persist");
        let reloaded = SavingsTracker::load_or_create(dir.path()).expect("reload");
        assert_eq!(reloaded.lifetime_tool_schema_tokens_saved, 63_000);
        assert_eq!(reloaded.tool_schema_process_total, None);
    }

    #[test]
    fn tool_schema_savings_are_priced_at_the_cache_read_rate() {
        // 1M compression tokens for $5 -> $5/M input, so deferred tool tokens
        // are priced at $0.50/M.
        let buckets = vec![daily("2026-08-05", 1_000_000, 5.0)];
        let usd = tool_schema_savings_usd(&buckets, 2_000_000);
        assert!((usd - 1.0).abs() < 1e-9, "{usd}");

        // Nothing deferred, or no compression buckets to derive a rate from.
        assert_eq!(tool_schema_savings_usd(&buckets, 0), 0.0);
        assert_eq!(tool_schema_savings_usd(&[], 2_000_000), 0.0);
        assert_eq!(
            tool_schema_savings_usd(&[daily("2026-08-05", 0, 0.0)], 2_000_000),
            0.0
        );
    }

    #[test]
    fn savings_rate_canary_flags_a_rate_no_input_token_can_cost() {
        let with_spend = |tokens: u64, usd: f64, sent: u64, paid: f64| DailySavingsPoint {
            actual_cost_usd: paid,
            total_tokens_sent: sent,
            ..daily("2026-08-21", tokens, usd)
        };

        // Healthy: $5/M saved, Opus 5's input rate.
        assert_eq!(
            savings_rate_implausible(&[with_spend(2_000_000, 10.0, 20_000_000, 100.0)]),
            None
        );

        // The 0.36.0 fold shape: $33/M implied, past every published input price.
        let savings_per_m =
            savings_rate_implausible(&[with_spend(2_000_000, 66.0, 20_000_000, 100.0)])
                .expect("contaminated rate must trip the canary");
        assert!((savings_per_m - 33.0).abs() < 1e-6, "{savings_per_m}");

        // RUST-89/8C: a cache-heavy user on the pinned wheel. $5/M saved against
        // 20M tokens sent for $17 -- a $0.85/M paid rate, because cache reads
        // bill at a tenth and dominate the denominator. The old relative check
        // read that as 5.9x and fired; a plausible savings rate must not.
        assert_eq!(
            savings_rate_implausible(&[with_spend(2_000_000, 10.0, 20_000_000, 17.0)]),
            None
        );

        // Below the volume/spend floors nothing fires, however wild the rate:
        // a handful of cheap requests is noise, not a semantics change.
        assert_eq!(
            savings_rate_implausible(&[with_spend(500_000, 66.0, 20_000_000, 100.0)]),
            None
        );
        assert_eq!(
            savings_rate_implausible(&[with_spend(2_000_000, 0.5, 20_000_000, 100.0)]),
            None
        );
        assert_eq!(savings_rate_implausible(&[]), None);
    }

    /// The canary event is only actionable if it says which models were priced,
    /// ranked by the thing that sets a blended rate. `model_rates` arrives
    /// sorted by savings percent, so ranking has to be redone here.
    #[test]
    fn canary_model_mix_ranks_by_requests_not_savings() {
        let rate =
            |model: &str, requests: u64, savings_percent: f64| crate::models::ModelSavingsRate {
                model: model.into(),
                requests,
                savings_percent,
            };

        assert_eq!(top_models_by_requests(&[]), "unknown");
        assert_eq!(
            top_models_by_requests(&[
                rate("o1-pro", 4, 40.0),
                rate("claude-sonnet-5", 900, 12.0),
                rate("claude-opus-5", 120, 8.0),
                rate("gpt-5", 60, 6.0),
            ]),
            "claude-sonnet-5 x900, claude-opus-5 x120, gpt-5 x60",
            "the heaviest models decide the blended rate; the best-compressing one does not"
        );
    }

    #[test]
    fn readyz_404_counts_as_reachable_but_503_does_not() {
        use reqwest::StatusCode;
        assert!(proxy_readyz_status_is_reachable(StatusCode::OK));
        // Old proxy without the /readyz route, still serving (RUST-2X).
        assert!(proxy_readyz_status_is_reachable(StatusCode::NOT_FOUND));
        // Up but not ready / errored: keep waiting, count as unreachable.
        assert!(!proxy_readyz_status_is_reachable(
            StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!proxy_readyz_status_is_reachable(
            StatusCode::INTERNAL_SERVER_ERROR
        ));
    }

    #[test]
    fn readyz_503_upstream_only_body_counts_as_reachable() {
        // Only the cached upstream probe is down: process alive and serving, so
        // don't flap the UI banner "crashed" on a transient network blip.
        let upstream_only = r#"{"checks":{"startup":{"ready":true},"upstream":{"ready":false}}}"#;
        assert!(proxy_readyz_503_body_is_upstream_only(upstream_only));
        // A core component down is a real readiness failure: stay unreachable.
        let core_down = r#"{"checks":{"cache":{"ready":false},"upstream":{"ready":false}}}"#;
        assert!(!proxy_readyz_503_body_is_upstream_only(core_down));
        // Bare / unparseable 503 body (body read starved under load): conservative.
        assert!(!proxy_readyz_503_body_is_upstream_only("not json"));
        // Nothing unhealthy (shouldn't be a 503, but be safe): not upstream-only.
        let all_ready = r#"{"checks":{"upstream":{"ready":true}}}"#;
        assert!(!proxy_readyz_503_body_is_upstream_only(all_ready));
        // RUST-5E: a never-loaded kompress model tagged along on every
        // sleep-wake blip and made the process look crashed. Soft check, ignore.
        let with_kompress =
            r#"{"checks":{"upstream":{"ready":false},"kompress":{"ready":false,"optional":true}}}"#;
        assert!(proxy_readyz_503_body_is_upstream_only(with_kompress));
    }

    /// The status poll reads Kompress off its own tolerant `/readyz` probe, so
    /// a backend slow enough (2-5s) to time out a second, tighter fetch still
    /// reports Kompress instead of flipping the dot to unknown.
    #[test]
    fn status_probe_returns_the_readyz_body_it_read() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        // One accept: a second /readyz request would never be answered.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            std::thread::sleep(Duration::from_millis(2500));
            let body = r#"{"ready":true,"checks":{"kompress":{"enabled":true,"ready":true}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write");
        });
        let (reachable, body) = super::probe_proxy_readyz(port, Duration::from_secs(5));
        server.join().expect("server thread");
        assert!(reachable);
        assert_eq!(
            body.as_ref()
                .and_then(crate::tool_manager::readyz_kompress_state),
            Some(true)
        );
    }

    #[test]
    fn boot_validation_stalled_within_grace_window_is_never_stalled() {
        use std::time::Duration;
        let grace = Duration::from_secs(60);
        let silence = Duration::from_secs(90);
        // Inside grace, ignore activity_age entirely.
        assert!(!boot_validation_stalled(
            Duration::from_secs(30),
            Duration::from_secs(120),
            grace,
            silence,
        ));
        // Boundary: elapsed == grace is NOT past grace (strict >).
        assert!(!boot_validation_stalled(
            Duration::from_secs(60),
            Duration::from_secs(120),
            grace,
            silence,
        ));
    }

    #[test]
    fn boot_validation_stalled_past_grace_with_recent_activity_is_not_stalled() {
        use std::time::Duration;
        let grace = Duration::from_secs(60);
        let silence = Duration::from_secs(90);
        // Past grace but log/HF moved within the silence window.
        assert!(!boot_validation_stalled(
            Duration::from_secs(120),
            Duration::from_secs(30),
            grace,
            silence,
        ));
        // Boundary: activity_age == silence is NOT past silence.
        assert!(!boot_validation_stalled(
            Duration::from_secs(120),
            Duration::from_secs(90),
            grace,
            silence,
        ));
    }

    #[test]
    fn boot_validation_stalled_past_grace_and_silence_fires() {
        use std::time::Duration;
        let grace = Duration::from_secs(60);
        let silence = Duration::from_secs(90);
        // Past grace, activity stale → stalled.
        assert!(boot_validation_stalled(
            Duration::from_secs(120),
            Duration::from_secs(91),
            grace,
            silence,
        ));
        // Reproduces the original Sentry trace shape (with old 45s
        // silence): 64.7s elapsed, ~50s of silence past mtime → stall.
        assert!(boot_validation_stalled(
            Duration::from_secs(64),
            Duration::from_secs(50),
            Duration::from_secs(60),
            Duration::from_secs(45),
        ));
        // Same trace with the new 90s silence and (no) HF growth signal:
        // would still stall, but only after another 40s. Without HF
        // growth refreshing activity_age, this is the worst-case bound.
        assert!(!boot_validation_stalled(
            Duration::from_secs(64),
            Duration::from_secs(50),
            Duration::from_secs(60),
            Duration::from_secs(90),
        ));
    }

    #[test]
    fn boot_validation_timed_out_respects_download_ceiling() {
        use std::time::Duration;
        let max = Duration::from_secs(600);
        let hard_max = Duration::from_secs(1800);
        // Idle proxy at the soft cap → timed out (current behaviour preserved).
        assert!(boot_validation_timed_out(
            Duration::from_secs(600),
            max,
            hard_max,
            false,
        ));
        // Slow first-run download still growing at the soft cap → keep waiting
        // (this is RUST-4A: don't roll back a live download).
        assert!(!boot_validation_timed_out(
            Duration::from_secs(725),
            max,
            hard_max,
            true,
        ));
        // Download that never finishes eventually hits the hard ceiling.
        assert!(boot_validation_timed_out(
            Duration::from_secs(1800),
            max,
            hard_max,
            true,
        ));
        // Below the soft cap: never timed out regardless of download state.
        assert!(!boot_validation_timed_out(
            Duration::from_secs(120),
            max,
            hard_max,
            false,
        ));
    }

    #[test]
    fn boot_validation_outcome_labels_are_stable() {
        // These labels become Sentry tags and analytics dimensions —
        // changing them silently invalidates dashboards.
        assert_eq!(BootValidationOutcome::Reachable.label(), "reachable");
        assert_eq!(
            BootValidationOutcome::ProcessExited.label(),
            "process_exited"
        );
        assert_eq!(BootValidationOutcome::Stalled.label(), "stalled");
        assert_eq!(BootValidationOutcome::TimedOut.label(), "timed_out");
        assert_eq!(BootValidationOutcome::NotStarted.label(), "not_started");
        assert_eq!(
            BootValidationOutcome::ForeignPortOccupant.label(),
            "foreign_port_occupant"
        );
        assert!(!BootValidationOutcome::ForeignPortOccupant.is_ok());
        assert!(BootValidationOutcome::Reachable.is_ok());
        assert!(!BootValidationOutcome::NotStarted.is_ok());
    }

    #[test]
    fn log_mtime_advanced_detects_first_observation_and_new_writes() {
        use std::time::{Duration, SystemTime};
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = t1 + Duration::from_secs(1);

        // First time we see a log file.
        assert!(log_mtime_advanced(None, Some(t1)));
        // Newer write after a previous observation.
        assert!(log_mtime_advanced(Some(t1), Some(t2)));
        // No change.
        assert!(!log_mtime_advanced(Some(t1), Some(t1)));
        // Log "vanished" (shouldn't happen on a healthy boot, but the
        // function must not declare activity in that case).
        assert!(!log_mtime_advanced(Some(t1), None));
        // Both None — pre-first-write state, no activity.
        assert!(!log_mtime_advanced(None, None));
    }

    #[test]
    fn hf_cache_grew_returns_true_only_on_growth() {
        // First observation after the cache dir appeared. Empty dir
        // doesn't count as activity (HF created the dir but hasn't
        // started downloading yet).
        assert!(!hf_cache_grew(None, 0));
        // First observation with content — counts as growth.
        assert!(hf_cache_grew(None, 100));
        // Strictly grew.
        assert!(hf_cache_grew(Some(100), 200));
        // Unchanged.
        assert!(!hf_cache_grew(Some(100), 100));
        // Shrunk (HF cache pruning during boot — rare, but the function
        // shouldn't lie and call this growth).
        assert!(!hf_cache_grew(Some(200), 100));
    }

    #[test]
    fn parse_ps_cpu_time_handles_macos_formats() {
        // MM:SS.ss (most common — processes under an hour of CPU)
        assert_eq!(parse_ps_cpu_time("0:00.05"), Some(0));
        assert_eq!(parse_ps_cpu_time("0:42.13"), Some(42));
        assert_eq!(parse_ps_cpu_time("12:34.99"), Some(12 * 60 + 34));
        // HH:MM:SS (longer-lived processes)
        assert_eq!(parse_ps_cpu_time("1:23:45"), Some(3600 + 23 * 60 + 45));
        // D-HH:MM:SS (multi-day uptime)
        assert_eq!(
            parse_ps_cpu_time("2-01:23:45"),
            Some(2 * 86400 + 3600 + 23 * 60 + 45)
        );
        // Whitespace tolerated (ps emits a trailing newline)
        assert_eq!(parse_ps_cpu_time("  0:42.13\n"), Some(42));
        // Bad input returns None rather than panicking.
        assert_eq!(parse_ps_cpu_time(""), None);
        assert_eq!(parse_ps_cpu_time("   "), None);
        assert_eq!(parse_ps_cpu_time("not-a-time"), None);
        assert_eq!(parse_ps_cpu_time("1:2:3:4"), None);
    }

    #[test]
    fn cpu_time_advanced_detects_growth_only() {
        // Strictly grew → activity.
        assert!(cpu_time_advanced(Some(3), Some(5)));
        // First observation with non-zero CPU → activity (process was
        // already burning cycles before we started polling).
        assert!(cpu_time_advanced(None, Some(5)));
        // First observation with zero CPU → not yet doing work.
        assert!(!cpu_time_advanced(None, Some(0)));
        // Unchanged (whole-second resolution; sub-second growth is
        // dropped by the parser, so equal seconds means "no second
        // elapsed of CPU time").
        assert!(!cpu_time_advanced(Some(5), Some(5)));
        // ps stopped reporting (process gone) — not activity.
        assert!(!cpu_time_advanced(Some(5), None));
        // Both None — process never tracked or never observed.
        assert!(!cpu_time_advanced(None, None));
    }

    #[test]
    fn tcp_port_accepts_connection_true_when_listener_bound() {
        use std::net::TcpListener;
        use std::time::Duration;

        // Bind to an ephemeral port; OS picks an unused one.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().expect("local_addr");

        assert!(tcp_port_accepts_connection(addr, Duration::from_secs(1)));

        // The listener never accept()s — but the kernel still completes
        // the connect, which is the whole point: an alive-but-busy
        // proxy whose event loop is held still passes this check.
        drop(listener);
    }

    #[test]
    fn tcp_port_accepts_connection_false_when_no_listener() {
        use std::net::{SocketAddr, TcpListener};
        use std::time::Duration;

        // Bind to grab a port, then drop the listener so nothing is
        // listening on it. The OS can hand that freed port to another
        // process between drop() and connect_timeout(), so retry with
        // fresh ephemeral ports until one stays closed long enough to
        // observe. If every attempt across N tries shows accepted, the
        // function is genuinely broken.
        for _ in 0..16 {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
            let addr: SocketAddr = listener.local_addr().expect("local_addr");
            drop(listener);

            if !tcp_port_accepts_connection(addr, Duration::from_millis(200)) {
                return;
            }
        }
        panic!("tcp_port_accepts_connection returned true on 16 freshly-released ephemeral ports");
    }

    #[test]
    fn total_dir_size_bytes_returns_zero_for_missing_path() {
        let missing =
            std::env::temp_dir().join(format!("headroom-no-such-{}", uuid::Uuid::new_v4()));
        assert_eq!(total_dir_size_bytes(&missing, 1000), 0);
    }

    #[test]
    fn total_dir_size_bytes_sums_files_recursively() {
        let id = uuid::Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("headroom-hf-test-{id}"));
        fs::create_dir_all(root.join("subdir/deeper")).expect("mkdir");
        fs::write(root.join("a.bin"), vec![0u8; 100]).expect("write a");
        fs::write(root.join("subdir/b.bin"), vec![0u8; 200]).expect("write b");
        fs::write(root.join("subdir/deeper/c.bin"), vec![0u8; 50]).expect("write c");

        assert_eq!(total_dir_size_bytes(&root, 1000), 350);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn total_dir_size_bytes_skips_symlinks_to_avoid_double_count() {
        // HF hub layout: snapshots/<rev>/<file> is a symlink into blobs/<sha>.
        // Counting both would overstate. We count only real files.
        let id = uuid::Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("headroom-hf-symlink-test-{id}"));
        fs::create_dir_all(root.join("blobs")).expect("mkdir blobs");
        fs::create_dir_all(root.join("snapshots")).expect("mkdir snapshots");
        fs::write(root.join("blobs/file1"), vec![0u8; 500]).expect("write blob");

        let symlink_target = root.join("blobs/file1");
        let symlink_path = root.join("snapshots/file1");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&symlink_target, &symlink_path).expect("symlink");

        // 500 bytes (the blob), not 1000 (blob + symlink content).
        assert_eq!(total_dir_size_bytes(&root, 1000), 500);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn total_dir_size_bytes_respects_max_entries_cap() {
        let id = uuid::Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("headroom-hf-cap-test-{id}"));
        fs::create_dir_all(&root).expect("mkdir");
        for i in 0..20 {
            fs::write(root.join(format!("f{i}")), vec![0u8; 10]).expect("write");
        }
        // With a tight cap, we may visit fewer than all 20 files. The
        // exact early-stop count depends on read_dir's iteration order;
        // assert only that we sum at most ``cap * file_size``.
        let total_capped = total_dir_size_bytes(&root, 5);
        assert!(total_capped <= 50, "got {total_capped}");
        let total_full = total_dir_size_bytes(&root, 1000);
        assert_eq!(total_full, 200);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_startup_error_port_timeout() {
        let raw = "unable to keep headroom running in background (prior attempts: \
            /Users/x/venv/bin/headroom proxy --port 6768 never opened port 6768 within 60000ms): \
            /Users/x/venv/bin/python3 -m headroom.proxy.server --port 6768 --no-http2 never opened port 6768 within 60000ms";
        let hint = classify_startup_error(raw).expect("timeout should classify");
        // Each platform names its own scanner, never another's (RUST-P1).
        assert_eq!(
            hint.contains("Gatekeeper"),
            cfg!(target_os = "macos"),
            "got: {hint}"
        );
        assert_eq!(hint.contains("Defender"), cfg!(windows), "got: {hint}");
        assert!(hint.contains("Retry"));
    }

    #[test]
    fn classify_startup_error_python_crash() {
        let raw = "unable to keep headroom running in background (prior attempts: \
            /home/h/venv/bin/headroom proxy --port 6768 exited with status exit status: 1 before opening port 6768): \
            /home/h/venv/bin/python3 -m headroom.proxy.server --port 6768 --no-http2 exited with status exit status: 1 before opening port 6768";
        let hint = classify_startup_error(raw).expect("crash should classify");
        assert!(hint.contains("crashed at startup"), "got: {hint}");
        assert!(hint.contains("logs"));
    }

    #[test]
    fn classify_startup_error_names_a_machine_out_of_memory() {
        // RUST-BA on 0.9.58, Windows, verbatim log tail.
        let raw = "unable to keep headroom running in background: \
            ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe -m \
            headroom.proxy.server --port 6768 exited with status exit code: 1 before opening port \
            6768\n--- log tail ---\nOpenBLAS error: Memory allocation still failed after 10 \
            retries, giving up.\n--- end log ---";
        let hint = classify_startup_error(raw).expect("out of memory should classify");
        assert!(hint.contains("ran out of memory"), "got: {hint}");
        assert!(!hint.contains("crashed at startup"), "got: {hint}");
    }

    #[test]
    fn classify_startup_error_names_windows_socket_exhaustion() {
        let raw = "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
                   OSError: [WinError 10055] An operation on a socket could not be performed \
                   because the system lacked sufficient buffer space or because a queue was full";
        let hint = classify_startup_error(raw).expect("socket exhaustion should classify");
        assert!(
            hint.contains("Windows could not allocate a socket"),
            "{hint}"
        );
    }

    #[test]
    fn classify_startup_error_missing_headroom_module() {
        // RUST-3Y: corrupted/incomplete install -- a headroom.* module is gone.
        // The full err chain carries the proxy log tail with the traceback.
        let raw = "unable to keep headroom running in background: \
            /h/venv/bin/python3 -m headroom.proxy.server --port 6768 exited with status exit status: 1 \
            before opening port 6768\n--- log tail ---\nTraceback (most recent call last):\n  \
            File registry.py, line 11\n    from headroom.providers.claude import DEFAULT_API_URL\n\
            ModuleNotFoundError: No module named 'headroom.providers.claude'\n--- end log ---";
        let hint = classify_startup_error(raw).expect("missing module should classify");
        assert!(
            hint.contains("missing some of its own files"),
            "got: {hint}"
        );
        assert!(hint.contains("Reinstall"));
        // Must win over the generic crash branch (which also matches this raw).
        assert!(!hint.contains("crashed at startup"), "got: {hint}");
    }

    #[test]
    fn classify_startup_error_names_antivirus_for_a_lost_stdlib_file() {
        // RUST-SM verbatim shape: the base lost `linecache.py`. Without its own
        // branch it read as a pip package and got the generic reinstall hint.
        let raw = "unable to keep headroom running in background: \
            C:\\U\\venv\\Scripts\\python.exe -m headroom.proxy.server --port 6768 exited with \
            status exit code: 1 before opening port 6768\n--- log tail ---\n  \
            File \"~\\AppData\\Local\\Headroom\\headroom\\runtime\\python\\Lib\\traceback.py\", \
            line 5, in <module>\n    import linecache\n\
            ModuleNotFoundError: No module named 'linecache'\n--- end log ---";
        let hint = classify_startup_error(raw).expect("lost stdlib file should classify");
        assert!(hint.contains("antivirus"), "got: {hint}");
        assert!(hint.contains("fresh copy on its own"), "got: {hint}");
        assert!(
            !hint.contains("missing some of its own files"),
            "got: {hint}"
        );
    }

    #[test]
    fn classify_startup_error_missing_stdlib_encodings() {
        // RUST-C8 verbatim shape: getpath fell back to the cwd as prefix, then
        // core init died before any Python frame existed.
        let raw = "unable to keep headroom running in background: \
            C:\\U\\venv\\Scripts\\python.exe -m headroom.proxy.server --port 6768 exited with \
            status exit code: 1 before opening port 6768\n--- log tail ---\n\
            Could not find platform independent libraries <prefix>\n\
            Fatal Python error: init_fs_encoding: failed to get the Python codec of the \
            filesystem encoding\nPython runtime state: core initialized\n\
            ModuleNotFoundError: No module named 'encodings'\n--- end log ---";
        let hint = classify_startup_error(raw).expect("missing stdlib should classify");
        assert!(
            hint.contains("missing some of its own files"),
            "got: {hint}"
        );
        assert!(!hint.contains("crashed at startup"), "got: {hint}");
    }

    /// RUST-8V/8W: the runtime prints its full banner and then dies before
    /// binding, because its native deps cannot load without the MSVC
    /// redistributable. The log names the cause; the hint must too, instead of
    /// sending the user to read it.
    #[test]
    fn classify_startup_error_missing_msvc_redistributable() {
        let raw = "unable to keep headroom running in background: \
            ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe proxy --port 6768 \
            exited with status exit code: 0xffffffff before opening port 6768\n--- log tail ---\n\
            Press Ctrl+C to stop.\n\nMicrosoft Visual C++ Redistributable is not installed, \
            this may lead to the DLL load failure.\n\
            It can be downloaded at https://aka.ms/vs/17/release/vc_redist.x64.exe\n";
        let hint = classify_startup_error(raw).expect("missing redist should classify");
        assert!(hint.contains("Visual C++ Redistributable"), "got: {hint}");
        assert!(hint.contains("vc_redist.x64.exe"), "got: {hint}");
        // Must win over the generic exited-before-port branch, which also matches.
        assert!(!hint.contains("crashed at startup"), "got: {hint}");
    }

    #[test]
    fn classify_startup_error_foreign_port() {
        let raw =
            "port 6768 is occupied by a non-headroom process (pid 1234 node); cannot start proxy.";
        let hint = classify_startup_error(raw).expect("foreign port should classify");
        assert!(hint.contains("Reboot"), "got: {hint}");
    }

    /// Regression (Sentry RUST-7D, RUST-7B, RUST-64): WSAEADDRINUSE on 6767
    /// leaves the app dead to every client, so the banner must name the port
    /// rather than blaming the Python runtime -- which in that state is running
    /// fine on a port of its own. The hint must hand over the command that
    /// identifies the holder instead of asserting which one it is.
    #[test]
    fn intercept_bind_hint_for_a_second_instance_does_not_read_as_an_outage() {
        // The string the existing-proxy arm writes, verbatim.
        let hint = intercept_bind_hint("port 6767 is served by another Headroom instance");
        assert!(hint.contains("6767"), "{hint}");
        assert!(hint.contains("still being optimized"), "{hint}");
        // Must not inherit the mid-diagnosis or foreign-holder remedies: no
        // program is squatting the port and nothing is being identified.
        assert!(!hint.contains("checking what holds it"), "{hint}");
        assert!(!hint.contains(super::PROCESS_MONITOR), "{hint}");
    }

    #[test]
    fn intercept_bind_hint_names_the_port_and_how_to_find_the_holder() {
        let hint = intercept_bind_hint(
            "Only one usage of each socket address (protocol/network address/port) is \
             normally permitted. (os error 10048)",
        );
        assert!(hint.contains("6767"), "{hint}");
        assert!(hint.contains("Get-NetTCPConnection"), "{hint}");
        // Must not assert a single cause: winnat is not running on every
        // affected machine, and `net stop winnat` fails outright there.
        assert!(!hint.contains("net stop winnat"), "{hint}");
    }

    /// The bind loop's own verdicts each get a hint that says what is wrong
    /// and what to do, never "quit whatever holds the port" for a port that
    /// nothing is holding.
    #[test]
    fn intercept_bind_hint_reads_the_bind_loops_verdicts() {
        let foreign = intercept_bind_hint("port 6767 is held by python.exe (pid 11236)");
        assert!(foreign.contains("python.exe (PID 11236)"), "{foreign}");
        assert!(foreign.contains(super::PROCESS_MONITOR), "{foreign}");
        let draining =
            intercept_bind_hint("port 6767 is still being released after a restart; reconnecting");
        assert!(draining.contains("Nothing to do"), "{draining}");
        assert!(!draining.contains("Quit"), "{draining}");
        // The bind loop publishes the same phrase during the relaunch grace,
        // before it knows which verdict applies, so both must land here rather
        // than on the 10048 "another program has it" arm.
        let relaunching = intercept_bind_hint("port 6767 is still being released; reconnecting");
        assert_eq!(relaunching, draining);
        let stuck = intercept_bind_hint("port 6767 stuck in use with nothing listening (301s)");
        assert!(stuck.contains("excludedportrange"), "{stuck}");
        assert!(stuck.contains("Reboot"), "{stuck}");
        // Mid-diagnosis: held, holder unknown, still retrying. No instruction
        // to follow yet, and never the 10048 arm's PowerShell command.
        let looking = intercept_bind_hint("port 6767 is in use; identifying what holds it");
        assert!(looking.contains("Nothing to do yet"), "{looking}");
        assert!(!looking.contains("Get-NetTCPConnection"), "{looking}");
        assert!(!looking.contains("Quit"), "{looking}");
        // Every variant leads with a sentence that stands alone as the headline.
        for hint in [&foreign, &draining, &stuck, &looking] {
            let first = hint.split(". ").next().unwrap();
            assert!(first.starts_with("Port 6767"), "{first}");
            assert!(first.len() < 110, "headline too long: {first}");
        }
    }

    /// The bind loop unwires every client from a 6767 holder that is not this
    /// user's Headroom, so the hint says the tools connect directly until the
    /// port is free. Another copy of this user's Headroom keeps them wired, so
    /// its hint must not claim that.
    #[test]
    fn intercept_bind_hint_says_the_tools_connect_directly_while_a_stranger_holds_the_port() {
        for raw in [
            "port 6767 is held by Affinity (pid 54915)",
            "port 6767 is held by a program Headroom cannot identify, such as another signed-in user's Headroom",
        ] {
            let hint = intercept_bind_hint(raw);
            assert!(hint.contains("connect directly until the port is free"), "{hint}");
            assert!(hint.contains(super::PROCESS_MONITOR), "{hint}");
        }
        // RUST-KD: Paseo's daemon defaults to 6767, so the remedy is moving it.
        let paseo = intercept_bind_hint("port 6767 is held by Paseo Helper (pid 32414)");
        assert!(
            paseo.starts_with("Port 6767 is in use by Paseo Helper (PID 32414). "),
            "{paseo}"
        );
        assert!(
            paseo.contains("connect directly until the port is free"),
            "{paseo}"
        );
        assert!(
            paseo.contains(r#""daemon": {"listen": "127.0.0.1:6800"}"#),
            "{paseo}"
        );
        assert!(!paseo.contains("Quit that program"), "{paseo}");
        let own = intercept_bind_hint(&format!(
            "port 6767 is held by {} (pid 7)",
            crate::proxy_intercept::OTHER_HEADROOM_COPY
        ));
        assert!(own.contains("another copy of Headroom (PID 7)"), "{own}");
        assert!(!own.contains("directly"), "{own}");
    }

    /// RUST-DR: a Windows 11 host whose 6767 bind returns WSAEACCES on every
    /// retry got the generic fallback, which tells the user to quit whatever
    /// holds the port. Nothing holds it; Windows refused the socket. The hint
    /// must name the two real causes and the command that tells them apart.
    #[test]
    fn intercept_bind_hint_explains_a_windows_refused_socket() {
        // Localized prose, as the affected hosts report it (RUST-DR was Korean).
        let hint = intercept_bind_hint(
            "액세스 권한에 의해 숨겨진 소켓에 액세스를              시도했습니다. (os error 10013)",
        );
        assert!(hint.contains("10013"), "{hint}");
        assert!(hint.contains("excludedportrange"), "{hint}");
        // RUST-EQ: the clients are unwired, and a reserved range gets its fix.
        assert!(hint.contains("connect directly"), "{hint}");
        assert!(hint.contains("startport=6767 numberofports=2"), "{hint}");
        // Never the wrong remedy: nothing the user can quit holds this port.
        assert!(!hint.contains("Quit"), "{hint}");
        assert!(!hint.contains("in use by another program"), "{hint}");
        let first = hint.split(". ").next().unwrap();
        assert!(first.starts_with("Port 6767"), "{first}");
        assert!(first.len() < 110, "headline too long: {first}");
    }

    #[test]
    fn intercept_bind_hint_falls_back_to_the_raw_cause() {
        let hint = intercept_bind_hint("Address already in use (os error 48)");
        assert!(hint.contains("os error 48"), "{hint}");
        assert!(!hint.contains("Get-NetTCPConnection"), "{hint}");
    }

    #[test]
    fn classify_startup_error_foreign_port_with_fallback_exhausted() {
        let raw =
            "port 6768 is occupied by a non-headroom process (rapportd pid 594) and fallback ports 6769-6790 are also unavailable; cannot start proxy. Reboot to clear stuck listeners, then relaunch Headroom.";
        let hint = classify_startup_error(raw).expect("all-foreign should classify");
        assert!(hint.contains("Reboot"), "got: {hint}");
    }

    #[test]
    fn classify_startup_error_endpoint_protection_signal_kill() {
        let raw = "unable to keep headroom running in background (prior attempts: \
                   /Users/x/venv/bin/headroom proxy --port 6768 exited with signal=9): \
                   /Users/x/venv/bin/python3 -m headroom.proxy.server exited with signal=9";
        let hint = classify_startup_error(raw).expect("SIGKILL should classify");
        assert!(
            hint.contains("endpoint protection"),
            "expected EDR hint, got: {hint}"
        );
        assert!(hint.contains("Retry"), "hint should be actionable: {hint}");
    }

    #[test]
    fn classify_startup_error_endpoint_protection_dlopen_blocked() {
        let raw = "ImportError: dlopen(/Users/x/Library/Application Support/Headroom/headroom/runtime/venv/\
                   lib/python3.12/site-packages/torch/lib/libtorch.dylib, 0x0006): tried: '...' \
                   (operation not permitted)";
        let hint = classify_startup_error(raw).expect("dlopen-blocked should classify");
        assert!(
            hint.contains("endpoint protection"),
            "expected EDR hint, got: {hint}"
        );
    }

    #[test]
    fn classify_startup_error_recognises_a_blocked_stdlib_dll_on_windows() {
        // RUST-BB verbatim shape: the proxy dies importing `_sqlite3` because
        // Application Control blocked the DLL. No numeric code, localized
        // prose, and the chain ALSO matches the generic "exited ... before
        // opening port" branch -- which would have told the user to read a
        // traceback instead of naming the policy.
        let raw = "unable to keep headroom running in background: python.exe -m \
                   headroom.proxy.server --port 6768 exited with status exit code: 1 \
                   before opening port 6768\n--- log tail ---\n    from _sqlite3 import *\n\
                   ImportError: DLL load failed while importing _sqlite3: Una directiva de \
                   Control de aplicaciones bloqueó este archivo.\n--- end log ---";
        let hint = classify_startup_error(raw).expect("blocked DLL should classify");
        assert!(
            hint.contains("Smart App Control settings and turn it off"),
            "expected the App Control hint, got: {hint}"
        );
        assert!(
            !hint.contains("see the traceback"),
            "generic branch won: {hint}"
        );
        // RUST-29 on 0.9.36: the venv redirector could not start the base
        // interpreter. Same block, same remedy.
        let redirector = "unable to keep headroom running in background: exited with status \
                          exit code: 101 before opening port 6768\n--- log tail ---\nUnable to \
                          create process using '\"~\\AppData\\Local\\Headroom\\headroom\\runtime\\\
                          python\\python.exe\" -m headroom.proxy.server --port 6768'\n--- end log ---";
        assert_eq!(
            classify_startup_error(redirector),
            Some(crate::app_control_hint_runtime())
        );
        // Antivirus or EDR, not App Control, keeps the generic text.
        let denied =
            "starting headroom background process: ~\\AppData\\Local\\Headroom\\headroom\\\
                      runtime\\venv\\Scripts\\headroom.exe proxy: Access is denied. (os error 5)";
        assert_eq!(
            classify_startup_error(denied),
            Some(crate::endpoint_protection_hint_runtime())
        );
    }

    /// RUST-CY verbatim shape: asyncio's socketpair fallback refused a
    /// loopback listen on a Russian-locale Windows 11 host, exit 1 with the
    /// banner printed and the port never opened, identically on 0.37.0 and
    /// the 0.35.0 rollback. Only the code survives localization.
    #[test]
    fn classify_startup_error_recognises_a_denied_loopback_socket_on_windows() {
        let raw = "unable to keep headroom running in background (prior attempts: headroom.exe: \
                   exited with status exit code: 1 before opening port 6768): exited with status \
                   exit code: 1 before opening port 6768 (~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe \
                   -m headroom.proxy.server --port 6768 --no-http2 --log-messages; log: ...)\n\
                   --- log tail ---\n  File \"...\\Lib\\socket.py\", line 616, in _fallback_socketpair\n    \
                   lsock.listen()\nPermissionError: [WinError 10013] Сделана попытка доступа к сокету \
                   методом, запрещенным правами доступа\n--- end log ---";
        let hint = classify_startup_error(raw).expect("denied loopback socket should classify");
        assert!(hint.contains("10013"), "hint should name the code: {hint}");
        assert!(
            hint.contains("excludedportrange"),
            "hint should hand over the reserved-range check: {hint}"
        );
        assert!(
            !hint.contains("see the traceback"),
            "generic branch won: {hint}"
        );
        assert!(
            !hint.contains("endpoint protection"),
            "must not assert a cause the code does not prove: {hint}"
        );
    }

    #[test]
    fn boot_validation_error_hint_explains_a_fallback_that_did_not_start_either() {
        use crate::tool_manager::RuntimeMaintenanceKind as Kind;
        let hint = super::boot_validation_error_hint(
            Kind::Upgrade,
            true,
            false,
            "0.35.0",
            Some("Windows refused a socket. Then click Retry."),
        )
        .expect("restored fallback always has a hint");
        assert_eq!(
            hint,
            "Reverted to headroom-ai 0.35.0, but it didn't start either. \
             Windows refused a socket. Then click Retry."
        );
        // Restarted fine: the startup hint is never passed, wording unchanged.
        assert_eq!(
            super::boot_validation_error_hint(Kind::Upgrade, true, true, "0.35.0", None).as_deref(),
            Some("Reverted to headroom-ai 0.35.0 and restarted it.")
        );
        // Restored but unclassified: the pre-existing wording.
        assert_eq!(
            super::boot_validation_error_hint(Kind::Upgrade, true, false, "0.35.0", None)
                .as_deref(),
            Some("Reverted to headroom-ai 0.35.0.")
        );
        // Nothing restored: the classification is all there is to say.
        assert_eq!(
            super::boot_validation_error_hint(Kind::Upgrade, false, false, "0.35.0", Some("x"))
                .as_deref(),
            Some("x")
        );
        assert_eq!(
            super::boot_validation_error_hint(Kind::Upgrade, false, false, "0.35.0", None),
            None
        );
        assert_eq!(
            super::boot_validation_error_hint(
                Kind::RequirementsRepair,
                false,
                true,
                "0.35.0",
                None
            )
            .as_deref(),
            Some("Headroom restarted with the repaired runtime, but validation still failed.")
        );
        assert_eq!(
            super::boot_validation_error_hint(
                Kind::RequirementsRepair,
                false,
                false,
                "0.35.0",
                Some("x")
            )
            .as_deref(),
            Some("x")
        );
    }

    #[test]
    fn classify_startup_error_endpoint_protection_takes_priority_over_port_path() {
        // SIGKILL while waiting on the port could surface as both a
        // port-timeout AND a kill signature. EDR wins because it points to
        // the actual root cause; otherwise the user spends time on a
        // network/firewall red herring.
        let raw = "unable to keep headroom running in background (prior attempts: \
                   /venv/bin/headroom proxy --port 6768 never opened port 6768 within 60000ms: \
                   Killed: 9)";
        let hint = classify_startup_error(raw).expect("should classify");
        assert!(
            hint.contains("endpoint protection"),
            "expected EDR to win over port hint, got: {hint}"
        );
    }

    /// Defensive: classify_startup_error must NOT regress on any of the
    /// bail strings that tool_manager actually produces. If the message
    /// shape drifts (e.g. someone tweaks the bail wording), this test
    /// fails and forces the classifier to be updated alongside.
    #[test]
    fn classify_startup_error_handles_every_tool_manager_bail_format() {
        // 1. all-foreign exhaustion
        let raw = "port 6768 is occupied by a non-headroom process (rapportd pid 594) and fallback ports 6769-6790 are also unavailable; cannot start proxy. \
                   Reboot to clear stuck listeners, then relaunch Headroom.";
        assert!(
            classify_startup_error(raw).is_some(),
            "all-foreign bail must classify"
        );

        // 2. stale headroom proxy
        let raw = "headroom proxy already running on port 6768 (likely a stale process from a prior session). \
                   Run `lsof -iTCP:6768 -sTCP:LISTEN` to find and kill it, then retry.";
        assert!(
            classify_startup_error(raw).is_some(),
            "stale proxy bail must classify"
        );

        // 3. spawn timeout (port never opened) — phrased generically over
        //    whatever port the proxy ended up on, so test with a fallback port.
        let raw = "never opened port 6770 within 60000ms";
        assert!(
            classify_startup_error(raw).is_some(),
            "spawn timeout must classify on any port"
        );

        // 4. python crash
        let raw = "exited with status 1 before opening port 6770";
        assert!(
            classify_startup_error(raw).is_some(),
            "python crash must classify on any port"
        );
    }

    #[test]
    fn classify_startup_error_stale_headroom() {
        let raw = "headroom proxy already running on port 6768 (likely a stale process from a prior session).";
        let hint = classify_startup_error(raw).expect("stale should classify");
        assert!(hint.contains("relaunch"), "got: {hint}");
    }

    #[test]
    fn classify_startup_error_unknown_returns_none() {
        assert!(classify_startup_error("some other error").is_none());
    }

    #[test]
    fn launch_profile_missing_new_fields_deserialize_as_none() {
        // Legacy profile JSON from before we added last_launched_app_version
        // and last_runtime_upgrade_failure. Must still parse.
        let legacy = br#"{
            "launch_count": 3,
            "launch_experience": "resume",
            "lifetime_requests": 0,
            "lifetime_estimated_savings_usd": 0.0,
            "lifetime_estimated_tokens_saved": 0
        }"#;
        let profile: super::LaunchProfile =
            serde_json::from_slice(legacy).expect("legacy profile parses");
        assert!(profile.last_launched_app_version.is_none());
        assert!(profile.last_runtime_upgrade_failure.is_none());
        assert!(!profile.setup_wizard_complete);
        // Legacy profiles predate terms gating: default to 0 so the gate
        // re-prompts once REQUIRED_TERMS_VERSION > 0.
        assert_eq!(profile.accepted_terms_version, 0);
    }

    #[test]
    fn setup_wizard_satisfied_requires_completion_or_legacy_configured_client() {
        let mut profile = super::LaunchProfile {
            launch_count: 2,
            launch_experience: crate::models::LaunchExperience::Resume,
            lifetime_requests: 0,
            lifetime_estimated_savings_usd: 0.0,
            lifetime_estimated_tokens_saved: 0,
            setup_wizard_complete: false,
            last_launched_app_version: None,
            last_runtime_upgrade_failure: None,
            accepted_terms_version: 0,
            upstream_override: super::UpstreamOverride::default(),
            onboarding_recovery_notified: false,
            first_savings_notified: false,
            unrouted_usage_notified: false,
        };

        assert!(!super::setup_wizard_satisfied_for_profile(&profile, false));
        assert!(super::setup_wizard_satisfied_for_profile(&profile, true));

        profile.launch_count = 1;
        assert!(!super::setup_wizard_satisfied_for_profile(&profile, true));

        profile.setup_wizard_complete = true;
        assert!(super::setup_wizard_satisfied_for_profile(&profile, false));
    }

    /// The deadlock this exists for: a wedged 6767 intercept over a healthy
    /// 6768 backend used to fall through to the spawn path, where reclaim
    /// refuses to kill a healthy occupant and bails, every launch, until three
    /// failures auto-paused (and therefore BYPASSED) the runtime. Sentry
    /// RUST-6J -> RUST-5C, the largest Windows cluster.
    #[test]
    fn healthy_backend_is_reclaimed_only_when_this_build_cannot_adopt_it() {
        use super::should_reclaim_healthy_backend as reclaim;

        // Upgrade validation replaces the occupant either way.
        assert!(reclaim(true, false, false));
        // RUST-6J: healthy, but not this build's argv -- the adoption above
        // refused it, so the reclaim must be allowed to kill it. Without this
        // both gates say no and the start bails every pass until auto-pause.
        assert!(reclaim(false, true, false));
        // Healthy AND current: adopted upstream, never reached here, and must
        // not be killed if it is.
        assert!(!reclaim(false, true, true));
        // Nothing serving: ordinary spawn, no force.
        assert!(!reclaim(false, false, true));
        // Unreadable argv fails OPEN to `true`, so an introspectable-less host
        // lands on the no-force branch above, not on a kill.
        assert!(!reclaim(false, false, false));
    }

    #[test]
    fn runtime_already_serving_accepts_a_healthy_backend_behind_a_wedged_intercept() {
        use super::runtime_already_serving as serving;

        // The pre-existing rule is untouched: a reachable intercept is enough.
        assert!(serving(true, false, false, false));
        assert!(serving(true, true, true, false));

        // The fix: intercept down, backend healthy and running this build.
        assert!(serving(false, true, true, false));

        // A healthy backend from an OLDER build must NOT be adopted. Doing so
        // would silently run a mismatched wheel and disable the exact-pin
        // prefix-floor vendor, so this has to fall through to respawn.
        assert!(!serving(false, true, false, false));

        // Nothing serving at all still spawns.
        assert!(!serving(false, false, false, false));
        assert!(!serving(false, false, true, false));

        // During an upgrade's boot validation the healthy backend is the OLD
        // wheel: never adopt it, fall through to the force-reclaim spawn.
        assert!(!serving(false, true, true, true));
        // Nor whatever answers on 6767 (RUST-R3): the new venv must be spawned
        // or validation waits on no child.
        assert!(!serving(true, false, false, true));
        assert!(!serving(true, true, true, true));
    }

    #[test]
    fn onboarding_recovery_nudge_due_requires_return_launch_and_fires_once() {
        let mut profile = super::LaunchProfile {
            launch_count: 2,
            launch_experience: crate::models::LaunchExperience::Resume,
            lifetime_requests: 0,
            lifetime_estimated_savings_usd: 0.0,
            lifetime_estimated_tokens_saved: 0,
            setup_wizard_complete: true,
            last_launched_app_version: None,
            last_runtime_upgrade_failure: None,
            accepted_terms_version: 0,
            upstream_override: super::UpstreamOverride::default(),
            onboarding_recovery_notified: false,
            first_savings_notified: false,
            unrouted_usage_notified: false,
        };
        assert!(super::onboarding_recovery_nudge_due(&profile));

        // Install session itself never nudges.
        profile.launch_count = 1;
        assert!(!super::onboarding_recovery_nudge_due(&profile));
        // The evidence-based sibling has no return-launch gate: sessions
        // growing during the install-day run with zero traffic is exactly the
        // moment it exists for.
        assert!(super::unrouted_usage_nudge_due(&profile));
        profile.launch_count = 2;

        // Unfinished wizard never nudges, either variant.
        profile.setup_wizard_complete = false;
        assert!(!super::onboarding_recovery_nudge_due(&profile));
        assert!(!super::unrouted_usage_nudge_due(&profile));
        profile.setup_wizard_complete = true;

        // Once fired, never again.
        profile.onboarding_recovery_notified = true;
        assert!(!super::onboarding_recovery_nudge_due(&profile));
        profile.unrouted_usage_notified = true;
        assert!(!super::unrouted_usage_nudge_due(&profile));
    }

    /// What a user can type into the upstream field. The trailing-slash strip
    /// is not cosmetic: the reconciler's loop guard compares a stripped url
    /// against the configured one, so "https://host/" would make every tick
    /// see a mismatch and rewrite settings.json.
    #[test]
    fn upstream_base_urls_are_normalized_or_rejected_with_a_reason() {
        use super::normalize_upstream_base_url as norm;

        assert_eq!(
            norm("https://api.z.ai/api/anthropic").unwrap(),
            "https://api.z.ai/api/anthropic"
        );
        assert_eq!(
            norm("  https://api.z.ai/api/anthropic/  ").unwrap(),
            "https://api.z.ai/api/anthropic"
        );
        // Local endpoints are a legitimate upstream (another proxy, a mock).
        assert_eq!(
            norm("http://127.0.0.1:8000").unwrap(),
            "http://127.0.0.1:8000"
        );

        // Every rejection has to say what to fix: this text is the field error.
        for bad in [
            "",
            "   ",
            "api.z.ai",
            "ftp://api.z.ai",
            "https://",
            "http:// api.z.ai",
        ] {
            let err = norm(bad).unwrap_err();
            assert!(!err.is_empty(), "{bad:?} must be rejected with a reason");
        }
    }

    #[test]
    fn persist_launch_profile_round_trips_new_fields() {
        let id = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("headroom-launch-profile-test-{}.json", id));
        let profile = super::LaunchProfile {
            launch_count: 1,
            launch_experience: crate::models::LaunchExperience::Resume,
            lifetime_requests: 0,
            lifetime_estimated_savings_usd: 0.0,
            lifetime_estimated_tokens_saved: 0,
            setup_wizard_complete: true,
            last_launched_app_version: Some("0.2.50".into()),
            last_runtime_upgrade_failure: Some(crate::models::RuntimeUpgradeFailure {
                app_version: "0.2.50".into(),
                target_headroom_version: "0.8.2".into(),
                fallback_headroom_version: Some("0.6.5".into()),
                failure_phase: crate::models::UpgradeFailurePhase::BootValidation,
                attempts: 2,
                first_attempt_at: Utc::now(),
                last_attempt_at: Utc::now(),
                error_message: "timed out".into(),
                error_hint: Some("Reverted to 0.6.5".into()),
                rollback_restored: true,
            }),
            accepted_terms_version: 3,
            upstream_override: super::UpstreamOverride {
                mode: super::UpstreamOverrideMode::Override,
                base_url: "https://api.z.ai/api/anthropic".into(),
                has_token: true,
                ..Default::default()
            },
            onboarding_recovery_notified: true,
            first_savings_notified: true,
            unrouted_usage_notified: true,
        };
        super::persist_launch_profile(Some(&path), &profile);

        let bytes = std::fs::read(&path).expect("persisted");
        let round_tripped: super::LaunchProfile =
            serde_json::from_slice(&bytes).expect("re-parses");
        assert_eq!(
            round_tripped.last_launched_app_version.as_deref(),
            Some("0.2.50")
        );
        let failure = round_tripped
            .last_runtime_upgrade_failure
            .expect("failure present");
        assert_eq!(failure.attempts, 2);
        assert_eq!(failure.target_headroom_version, "0.8.2");
        assert_eq!(
            failure.failure_phase,
            crate::models::UpgradeFailurePhase::BootValidation
        );
        assert_eq!(round_tripped.accepted_terms_version, 3);
        assert!(round_tripped.onboarding_recovery_notified);
        assert!(round_tripped.first_savings_notified);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rebuild_savings_from_records_sums_deltas_per_bucket() {
        let id = uuid::Uuid::new_v4();
        let records_path = std::env::temp_dir().join(format!("headroom-rebuild-test-{id}.jsonl"));
        let mk = |day: &str, hour: &str, tokens: u64, requests: usize| {
            serde_json::to_string(&SavingsRecord {
                schema_version: 7,
                id: "r".into(),
                observed_at: Utc::now(),
                day_key: day.into(),
                hour_key: hour.into(),
                delta_requests: requests,
                delta_estimated_savings_usd: 0.5,
                delta_estimated_tokens_saved: tokens,
                delta_actual_cost_usd: 0.1,
                delta_total_tokens_sent: tokens * 10,
                ..Default::default()
            })
            .unwrap()
        };
        let lines = [
            mk("2026-06-10", "2026-06-10T09:00", 100, 2),
            mk("2026-06-10", "2026-06-10T10:00", 50, 1),
            mk("2026-06-11", "2026-06-11T09:00", 25, 1),
            "not json at all".to_string(), // torn tail line is tolerated
        ];
        std::fs::write(&records_path, lines.join("\n")).unwrap();

        let rebuilt =
            rebuild_persisted_savings_from_records(&records_path).expect("rebuild from records");
        assert_eq!(rebuilt.lifetime_requests, 4);
        assert_eq!(
            rebuilt.daily_savings["2026-06-10"].estimated_tokens_saved,
            150
        );
        assert_eq!(
            rebuilt.daily_savings["2026-06-11"].estimated_tokens_saved,
            25
        );
        assert_eq!(
            rebuilt.hourly_savings["2026-06-10T09:00"].estimated_tokens_saved,
            100
        );
        // Milestones seeded from the rebuilt total so they don't re-fire.
        assert_eq!(rebuilt.lifetime_token_milestone_high_water, Some(175));

        let _ = std::fs::remove_file(&records_path);
    }

    #[test]
    fn rebuild_savings_from_records_returns_none_without_usable_records() {
        let id = uuid::Uuid::new_v4();
        let records_path = std::env::temp_dir().join(format!("headroom-rebuild-none-{id}.jsonl"));
        assert!(rebuild_persisted_savings_from_records(&records_path).is_none());
        std::fs::write(&records_path, "garbage\n").unwrap();
        assert!(rebuild_persisted_savings_from_records(&records_path).is_none());
        let _ = std::fs::remove_file(&records_path);
    }

    #[test]
    fn bucket_tool_schema_usd_prices_at_the_cache_read_rate() {
        // A bucket that saved $1.00 over 1M compression tokens implies
        // $1/M. Deferral is priced at a TENTH of that, because those schema
        // tokens would have been cache reads after the first request --
        // pricing them at full input rate is the 0.36.0 contamination.
        let priced = super::bucket_tool_schema_usd(1.0, 1_000_000, 1_000_000);
        assert!(
            (priced - 0.10).abs() < 1e-9,
            "expected a tenth of the blended rate, got {priced}"
        );

        // Ten times the deferral is ten times the dollars.
        let more = super::bucket_tool_schema_usd(1.0, 1_000_000, 10_000_000);
        assert!((more - 1.0).abs() < 1e-9, "got {more}");

        // Nothing to blend from -> zero, never a guessed price. A made-up
        // figure on an empty bucket is indistinguishable from real savings.
        assert_eq!(super::bucket_tool_schema_usd(0.0, 1_000_000, 5_000), 0.0);
        assert_eq!(super::bucket_tool_schema_usd(1.0, 0, 5_000), 0.0);
        assert_eq!(super::bucket_tool_schema_usd(1.0, 1_000_000, 0), 0.0);
    }

    #[test]
    fn tool_schema_samples_bucket_deltas_and_survive_a_backend_restart() {
        let mut tracker = make_tracker();
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();

        // First reading of a process is a baseline: it must not bill the whole
        // cumulative counter to the current bucket.
        tracker.accumulate_tool_schema_tokens(10_000);
        assert!(tracker.tool_schema_daily_samples.is_empty());
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 0);

        tracker.accumulate_tool_schema_tokens(10_500);
        assert_eq!(tracker.tool_schema_daily_samples[&day_key], 500);
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 500);

        // Deltas accumulate into the same bucket.
        tracker.accumulate_tool_schema_tokens(11_000);
        assert_eq!(tracker.tool_schema_daily_samples[&day_key], 1_000);

        // A backend restart resets the proxy's counter to a small value. The
        // decrease must never emit a delta (that would bill the whole new
        // process total again); it re-anchors, losing at most one poll, and
        // the NEXT delta must be measured against the new anchor.
        tracker.accumulate_tool_schema_tokens(200);
        assert_eq!(
            tracker.tool_schema_daily_samples[&day_key], 1_000,
            "a counter reset must not add a phantom delta"
        );
        tracker.accumulate_tool_schema_tokens(700);
        assert_eq!(
            tracker.tool_schema_daily_samples[&day_key], 1_500,
            "after re-anchoring, deltas resume from the new process total"
        );
        assert_eq!(tracker.lifetime_tool_schema_tokens_saved, 1_500);

        // The hourly bucket carries the same total under a local-hour key.
        let hour_key = super::local_hour_key(chrono::Utc::now().with_timezone(&chrono::Local));
        assert_eq!(tracker.tool_schema_hourly_samples[&hour_key], 1_500);

        // Round-trips through the persisted state.
        let reloaded = tracker.persisted_state();
        assert_eq!(reloaded.tool_schema_daily_samples[&day_key], 1_500);
        assert_eq!(reloaded.tool_schema_hourly_samples[&hour_key], 1_500);
    }

    #[test]
    fn sample_output_reduction_buckets_deltas_and_reseeds_on_reset() {
        let mut tracker = make_tracker();
        // First reading seeds the watermark, never a delta.
        tracker.sample_output_reduction(Some((1_000, 3_000)));
        assert!(tracker.output_daily_samples.is_empty());
        tracker.sample_output_reduction(Some((1_400, 4_000)));
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let day = tracker
            .output_daily_samples
            .get(&day_key)
            .copied()
            .expect("day bucket");
        assert_eq!(day.saved_tokens, 400);
        assert_eq!(day.baseline_tokens, 1_000);
        // Every reading refreshes the cached estimator total, including a
        // below-watermark one — the cold-start fallback must show what the
        // live path would.
        assert_eq!(tracker.last_output_estimator_tokens_saved, Some(1_400));
        // A reading below the watermark (estimator rebuilt) reseeds silently.
        tracker.sample_output_reduction(Some((100, 200)));
        tracker.sample_output_reduction(Some((150, 300)));
        assert_eq!(tracker.last_output_estimator_tokens_saved, Some(150));
        let day = tracker
            .output_daily_samples
            .get(&day_key)
            .copied()
            .expect("day bucket");
        assert_eq!(day.saved_tokens, 450);
        assert_eq!(day.baseline_tokens, 1_100);
        let hourly_total: i64 = tracker
            .output_hourly_samples
            .values()
            .map(|bucket| bucket.saved_tokens)
            .sum();
        assert_eq!(hourly_total, 450);
    }

    #[test]
    fn holdout_samples_price_new_replies_at_the_control_mean_of_the_moment() {
        use crate::output_savings::HoldoutStratum;
        let reading = |strata: &[(&str, u64, f64, f64)]| {
            Some(
                strata
                    .iter()
                    .map(|&(key, replies, tokens, mean)| {
                        let stratum = HoldoutStratum {
                            shaped_replies: replies,
                            shaped_tokens: tokens,
                            control_mean: mean,
                        };
                        (key.to_string(), stratum)
                    })
                    .collect::<std::collections::HashMap<_, _>>(),
            )
        };
        let mut tracker = make_tracker();
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let day = |t: &SavingsTracker| t.output_ab_daily_samples[&day_key];

        // First reading of a launch seeds only.
        tracker.sample_output_holdout(reading(&[("a", 100, 70_000.0, 800.0)]));
        assert!(tracker.output_ab_daily_samples.is_empty());

        // 10 new replies of 700 against a control mean of 800 save 1,000. A
        // stratum just turned scoreable ("b") only seeds.
        tracker.sample_output_holdout(reading(&[
            ("a", 110, 77_000.0, 800.0),
            ("b", 50, 5_000.0, 90.0),
        ]));
        assert_eq!(day(&tracker).saved_tokens, 1_000);
        assert_eq!(day(&tracker).baseline_tokens, 8_000);

        // The control mean moved to 600: only the new replies are priced at
        // it, nothing already booked is re-priced. These came out longer.
        tracker.sample_output_holdout(reading(&[
            ("a", 120, 84_000.0, 600.0),
            ("b", 50, 5_000.0, 90.0),
        ]));
        assert_eq!(day(&tracker).saved_tokens, 0);
        assert_eq!(day(&tracker).baseline_tokens, 14_000);

        // A wiped ledger reseeds instead of booking a negative count.
        tracker.sample_output_holdout(reading(&[("a", 5, 3_000.0, 600.0)]));
        assert_eq!(day(&tracker).baseline_tokens, 14_000);
        tracker.sample_output_holdout(reading(&[("a", 6, 3_500.0, 600.0)]));
        assert_eq!(day(&tracker).saved_tokens, 100);
        assert_eq!(
            tracker.persisted_state().output_ab_daily_samples[&day_key],
            day(&tracker)
        );
    }

    #[test]
    fn net_negative_stretch_is_booked_as_it_happens_not_dumped_on_recovery() {
        // 2026-09-30: an evening of replies longer than their baseline pulled
        // tokens_saved down while baseline grew. Holding the mark on that dip
        // silenced the sampler for five hours, then billed all of the
        // stretch's baseline to the hour saved climbed back past the mark.
        let mut tracker = make_tracker();
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let day = |t: &SavingsTracker| t.output_daily_samples[&day_key];

        tracker.sample_output_reduction(Some((1_000, 10_000)));
        // Net-negative work: saved falls, baseline grows.
        tracker.sample_output_reduction(Some((700, 13_000)));
        assert_eq!(day(&tracker).saved_tokens, -300);
        assert_eq!(day(&tracker).baseline_tokens, 3_000);

        // Recovery is credited from where the counter actually was, so the
        // stretch nets out instead of vanishing.
        tracker.sample_output_reduction(Some((1_100, 14_000)));
        assert_eq!(day(&tracker).saved_tokens, 100);
        assert_eq!(day(&tracker).baseline_tokens, 4_000);
        assert_eq!(
            tracker.persisted_state().output_daily_samples[&day_key],
            day(&tracker)
        );
    }

    #[test]
    fn unscoreable_ledger_purges_the_fallback_recorded_output_series() {
        let mut tracker = make_tracker();
        // Buckets and marks as the retired backend-figure fallback left them
        // on an rc.7 machine.
        tracker.sample_output_reduction(Some((1_000, 3_000)));
        tracker.sample_output_reduction(Some((1_400, 4_000)));
        assert!(!tracker.output_daily_samples.is_empty());
        assert!(!tracker.output_hourly_samples.is_empty());

        tracker.drop_unscoreable_output_samples();
        assert!(tracker.output_daily_samples.is_empty());
        assert!(tracker.output_hourly_samples.is_empty());
        assert_eq!(tracker.last_output_estimator_tokens_saved, None);
        assert_eq!(tracker.last_output_estimator_baseline_tokens, None);
        assert_eq!(tracker.output_sample_watermark, None);
        // The purge reaches the persisted state, not just this launch.
        assert!(tracker.persisted_state().output_daily_samples.is_empty());

        // Once the control arm makes the machine scoreable, sampling reseeds
        // from the (smaller) local cumulative without a phantom delta: the
        // first reading seeds, only the second emits.
        tracker.sample_output_reduction(Some((100, 200)));
        assert!(tracker.output_daily_samples.is_empty());
        tracker.sample_output_reduction(Some((160, 300)));
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let day = tracker
            .output_daily_samples
            .get(&day_key)
            .copied()
            .expect("day bucket");
        assert_eq!(day.saved_tokens, 60);
        assert_eq!(day.baseline_tokens, 100);
    }

    #[test]
    fn shallow_estimator_dip_is_not_rebilled_when_it_climbs_back() {
        // A backend that restarts onto a lagging durable checkpoint reports
        // below where it left off and then re-earns ground already banked.
        // Rebasing to the dip would bill that catch-up a second time.
        let mut tracker = make_tracker();
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let saved_today = |t: &SavingsTracker| {
            t.output_daily_samples
                .get(&day_key)
                .map_or(0, |bucket| bucket.saved_tokens)
        };

        tracker.sample_output_reduction(Some((1_000, 3_000)));
        tracker.sample_output_reduction(Some((1_400, 4_000)));
        assert_eq!(saved_today(&tracker), 400);

        // Shallow dip, then the whole climb back to where it was.
        tracker.sample_output_reduction(Some((1_200, 3_500)));
        tracker.sample_output_reduction(Some((1_400, 4_000)));
        assert_eq!(
            saved_today(&tracker),
            400,
            "re-earned ground must be free, not counted twice"
        );

        // Genuine progress past the old mark still counts.
        tracker.sample_output_reduction(Some((1_500, 4_200)));
        assert_eq!(saved_today(&tracker), 500);
    }

    #[test]
    fn launch_seeds_from_the_persisted_reading_not_a_regressed_one() {
        // The 2026-08-17 bug: the app relaunched, the backend restarted 15s
        // later onto a stale checkpoint, and the first poll seeded on that
        // regressed value -- billing the entire catch-up (906k tokens, ~2.8x)
        // to the launch-day bucket.
        let mut tracker = make_tracker();
        tracker.last_output_estimator_tokens_saved = Some(27_000);
        tracker.last_output_estimator_baseline_tokens = Some(65_000);
        assert!(tracker.output_sample_watermark.is_none(), "fresh launch");

        tracker.sample_output_reduction(Some((26_000, 63_000)));
        assert_eq!(
            tracker.output_sample_watermark,
            Some((27_000, 65_000)),
            "seed at the high-water of live and persisted, not the dip"
        );

        tracker.sample_output_reduction(Some((27_100, 65_200)));
        let day_key = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let day = tracker
            .output_daily_samples
            .get(&day_key)
            .copied()
            .expect("day bucket");
        assert_eq!(
            day.saved_tokens, 100,
            "only progress past the persisted mark"
        );
        assert_eq!(day.baseline_tokens, 200);
    }

    #[test]
    fn cached_output_estimator_total_survives_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("config")).expect("config dir");
        let mut tracker = SavingsTracker::load_or_create(dir.path()).expect("tracker");
        assert_eq!(tracker.last_output_estimator_tokens_saved, None);
        tracker.last_output_estimator_tokens_saved = Some(22_000_000);
        tracker.persist_state().expect("persist");
        let reloaded = SavingsTracker::load_or_create(dir.path()).expect("reload");
        assert_eq!(
            reloaded.last_output_estimator_tokens_saved,
            Some(22_000_000)
        );
    }

    #[test]
    fn old_units_sampled_output_series_keeps_history_and_reseeds_the_watermark() {
        // A file written before OUTPUT_SAMPLE_SERIES_VERSION existed carries
        // sampled buckets recorded under the old estimator plus a watermark
        // pair far above the new cumulative. The watermark must go (it would
        // silence the sampler for weeks); the buckets must NOT -- dropping
        // them erased two weeks of a real user's output history.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("config")).expect("config dir");
        let mut old = PersistedSavingsState {
            schema_version: 3,
            lifetime_requests: 12,
            last_output_estimator_tokens_saved: Some(11_644_822),
            last_output_estimator_baseline_tokens: Some(36_147_591),
            output_sample_series_version: 0,
            ..Default::default()
        };
        old.output_daily_samples.insert(
            "2026-08-21".into(),
            OutputSampleBucket {
                saved_tokens: 6_360,
                baseline_tokens: 6_444,
            },
        );
        old.output_hourly_samples.insert(
            "2026-08-21T09:00".into(),
            OutputSampleBucket {
                saved_tokens: 1_586,
                baseline_tokens: 1_611,
            },
        );
        // The seam: a part-day of old-units samples that new-units samples
        // would be added to. Kept, it reads as the day's figure (93% of pure
        // ping artifacts, 2026-08-22) long after everything else has moved on.
        let seam_day_utc = Utc::now().format("%Y-%m-%d").to_string();
        let seam_hour_local = super::local_hour_key(Local::now());
        old.output_daily_samples.insert(
            seam_day_utc.clone(),
            OutputSampleBucket {
                saved_tokens: 17_995,
                baseline_tokens: 19_332,
            },
        );
        old.output_hourly_samples.insert(
            seam_hour_local.clone(),
            OutputSampleBucket {
                saved_tokens: 1_590,
                baseline_tokens: 1_611,
            },
        );
        std::fs::write(
            config_file(dir.path(), "savings-state.json"),
            serde_json::to_vec(&old).expect("serialize"),
        )
        .expect("write old state");

        let tracker = SavingsTracker::load_or_create(dir.path()).expect("load");
        assert!(
            !tracker.output_daily_samples.contains_key(&seam_day_utc),
            "the mixed-units seam bucket is dropped"
        );
        assert!(!tracker.output_hourly_samples.contains_key(&seam_hour_local));
        assert_eq!(
            tracker.output_daily_samples.get("2026-08-21"),
            Some(&OutputSampleBucket {
                saved_tokens: 6_360,
                baseline_tokens: 6_444,
            }),
            "recorded history survives an estimator-semantics bump"
        );
        assert_eq!(tracker.output_hourly_samples.len(), 1);
        assert_eq!(tracker.last_output_estimator_tokens_saved, None);
        assert_eq!(tracker.last_output_estimator_baseline_tokens, None);
        assert_eq!(tracker.lifetime_requests, 12, "unrelated fields survive");

        // The initial persist in load_or_create stamps the current version, so
        // the reseed happens exactly once and later buckets accumulate on top.
        let mut tracker = tracker;
        tracker.output_daily_samples.insert(
            "2026-08-22".into(),
            OutputSampleBucket {
                saved_tokens: 100,
                baseline_tokens: 400,
            },
        );
        tracker.last_output_estimator_tokens_saved = Some(5_308_371);
        tracker.persist_state().expect("persist");
        let reloaded = SavingsTracker::load_or_create(dir.path()).expect("reload");
        assert_eq!(reloaded.output_daily_samples.len(), 2);
        assert_eq!(
            reloaded.last_output_estimator_tokens_saved,
            Some(5_308_371),
            "watermark survives once the series is current"
        );
    }

    fn make_tracker() -> SavingsTracker {
        let id = uuid::Uuid::new_v4();
        let records_path = std::env::temp_dir().join(format!("headroom-savings-test-{}.jsonl", id));
        let state_path = std::env::temp_dir().join(format!("headroom-savings-state-{}.json", id));
        SavingsTracker {
            records_path,
            state_path: Some(state_path),
            session_requests: 0,
            session_estimated_savings_usd: 0.0,
            session_estimated_tokens_saved: 0,
            session_savings_pct: 0.0,
            lifetime_requests: 0,
            lifetime_token_milestone_high_water: 0,
            lifetime_tool_schema_tokens_saved: 0,
            tool_schema_process_total: None,
            backend_output_watermark: None,
            last_observation: None,
            display_session_baseline: None,
            session_savings_history: Vec::new(),
            session_new_input_history: Vec::new(),
            session_hourly_buckets: std::collections::BTreeMap::new(),
            daily_savings: std::collections::BTreeMap::new(),
            hourly_savings: std::collections::BTreeMap::new(),
            output_daily_samples: std::collections::BTreeMap::new(),
            output_hourly_samples: std::collections::BTreeMap::new(),
            output_ab_daily_samples: std::collections::BTreeMap::new(),
            output_ab_hourly_samples: std::collections::BTreeMap::new(),
            output_ab_watermark: None,
            tool_schema_daily_samples: std::collections::BTreeMap::new(),
            tool_schema_hourly_samples: std::collections::BTreeMap::new(),
            output_sample_watermark: None,
            last_output_estimator_tokens_saved: None,
            last_output_estimator_baseline_tokens: None,
            last_written_at: None,
            last_persisted: Vec::new(),
        }
    }

    fn history_point_at(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        total_tokens_saved: u64,
    ) -> HeadroomSavingsHistoryPoint {
        HeadroomSavingsHistoryPoint {
            timestamp: Utc
                .with_ymd_and_hms(year, month, day, hour, 0, 0)
                .single()
                .expect("valid timestamp"),
            total_tokens_saved,
        }
    }

    fn temp_test_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()))
    }

    fn write_headroom_receipt(
        base_dir: &std::path::Path,
        version: &str,
        requirements_lock_sha256: &str,
    ) {
        let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(base_dir);
        fs::create_dir_all(&runtime.tools_dir).expect("create tools dir");
        // A real install records the pin's artifact hash. Windows re-packs the
        // pin (signed _core.pyd), so without it the receipt reads as an
        // unsigned install that is due an upgrade, on Windows only.
        let pinned = crate::tool_manager::pinned_headroom_release().expect("pinned release");
        fs::write(
            runtime.tools_dir.join("headroom.json"),
            format!(
                r#"{{
                    "version":"{}",
                    "artifact":{{"sha256":"{}","requirementsLockSha256":"{}"}}
                }}"#,
                version,
                pinned.sha256(),
                requirements_lock_sha256
            ),
        )
        .expect("write receipt");
    }

    #[test]
    fn note_lifetime_token_total_fires_high_water_milestones_once() {
        let mut tracker = make_tracker();
        // First crossing past 100k fires; staying flat or dipping fires nothing.
        assert_eq!(tracker.note_lifetime_token_total(150_000), vec![100_000]);
        assert_eq!(
            tracker.note_lifetime_token_total(120_000),
            Vec::<u64>::new()
        );
        assert_eq!(
            tracker.note_lifetime_token_total(150_000),
            Vec::<u64>::new()
        );
        // Advancing past the next thresholds fires each crossed milestone once.
        assert_eq!(
            tracker.note_lifetime_token_total(5_500_000),
            vec![1_000_000, 5_000_000]
        );
        // Repeating 10M-step milestones fire as the total climbs past them.
        assert_eq!(
            tracker.note_lifetime_token_total(21_000_000),
            vec![10_000_000, 20_000_000]
        );
    }

    #[test]
    fn active_day_keys_ignore_utc_dated_daily_rollups() {
        let mut tracker = make_tracker();
        let saved = |tokens| DailySavingsBucket {
            estimated_tokens_saved: tokens,
            ..Default::default()
        };
        tracker
            .hourly_savings
            .insert("2026-09-25T10:00".into(), saved(10));
        tracker
            .hourly_savings
            .insert("2026-09-25T17:00".into(), saved(5));
        // Traffic but nothing saved: not an active day.
        tracker.hourly_savings.insert(
            "2026-09-27T12:00".into(),
            DailySavingsBucket {
                total_tokens_sent: 100,
                ..Default::default()
            },
        );
        tracker
            .hourly_savings
            .insert("2026-09-28T09:00".into(), saved(7));
        // Friday 17:00 PDT is Saturday in UTC: the backend's UTC-dated daily
        // rollup must not turn the idle local Saturday active.
        tracker.daily_savings.insert("2026-09-26".into(), saved(5));

        assert_eq!(tracker.active_day_keys(), ["2026-09-25", "2026-09-28"]);
    }

    #[test]
    fn weekly_totals_sum_local_hours_not_utc_dated_rollups() {
        let mut tracker = make_tracker();
        let saved = |tokens, usd| DailySavingsBucket {
            estimated_tokens_saved: tokens,
            estimated_savings_usd: usd,
            ..Default::default()
        };
        // Recap week: local Mon 2026-09-21 .. Sun 2026-09-27.
        let hours = [
            ("2026-09-20T23:00", 1, 0.01), // the Sunday before
            ("2026-09-22T10:00", 10, 0.10),
            ("2026-09-22T11:00", 20, 0.20),
            ("2026-09-27T23:00", 5, 0.05), // Sunday evening
            ("2026-09-28T00:00", 7, 0.07), // next Monday
        ];
        for (hour, tokens, usd) in hours {
            tracker
                .hourly_savings
                .insert(hour.into(), saved(tokens, usd));
        }
        // UTC-dated rollups: at UTC-7 that Sunday evening sits in UTC Monday.
        tracker
            .daily_savings
            .insert("2026-09-22".into(), saved(999, 9.99));
        tracker
            .daily_savings
            .insert("2026-09-28".into(), saved(5, 0.05));

        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 9, d).unwrap();
        let totals = tracker.weekly_totals(day(21), day(27));
        assert_eq!(totals.total_tokens_saved, 35);
        assert!((totals.total_savings_usd - 0.35).abs() < 1e-9);
        assert_eq!(totals.active_days, 2);
    }

    #[test]
    fn aggregate_weekly_totals_sums_active_days_in_window() {
        use std::collections::BTreeMap;
        let mut hourly: BTreeMap<String, DailySavingsBucket> = BTreeMap::new();
        hourly.insert(
            "2026-04-19T12:00".into(), // outside window (Sunday of week before)
            DailySavingsBucket {
                estimated_savings_usd: 1.0,
                estimated_tokens_saved: 50,
                actual_cost_usd: 0.0,
                total_tokens_sent: 0,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        hourly.insert(
            "2026-04-20T12:00".into(),
            DailySavingsBucket {
                estimated_savings_usd: 2.5,
                estimated_tokens_saved: 200,
                actual_cost_usd: 0.0,
                total_tokens_sent: 0,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        hourly.insert(
            "2026-04-23T12:00".into(),
            DailySavingsBucket {
                estimated_savings_usd: 1.0,
                estimated_tokens_saved: 100,
                actual_cost_usd: 0.0,
                total_tokens_sent: 0,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        hourly.insert(
            "2026-04-26T12:00".into(),
            DailySavingsBucket {
                estimated_savings_usd: 0.0,
                estimated_tokens_saved: 0, // zero activity day — not counted
                actual_cost_usd: 0.0,
                total_tokens_sent: 0,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        hourly.insert(
            "2026-04-27T12:00".into(), // outside window (today Monday)
            DailySavingsBucket {
                estimated_savings_usd: 99.0,
                estimated_tokens_saved: 9999,
                actual_cost_usd: 0.0,
                total_tokens_sent: 0,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        let start = chrono::NaiveDate::from_ymd_opt(2026, 4, 20).unwrap();
        let end = chrono::NaiveDate::from_ymd_opt(2026, 4, 26).unwrap();
        let totals = aggregate_weekly_totals(&hourly, start, end);
        assert_eq!(totals.active_days, 2);
        assert_eq!(totals.total_tokens_saved, 300);
        assert!((totals.total_savings_usd - 3.5).abs() < 1e-9);
    }

    #[test]
    fn most_recent_monday_maps_every_weekday_to_this_weeks_monday() {
        use chrono::NaiveDate;
        // Monday 2026-04-27 — itself.
        assert_eq!(
            most_recent_monday(NaiveDate::from_ymd_opt(2026, 4, 27).unwrap()),
            NaiveDate::from_ymd_opt(2026, 4, 27).unwrap()
        );
        // Wednesday 2026-04-29 — back to Monday 27.
        assert_eq!(
            most_recent_monday(NaiveDate::from_ymd_opt(2026, 4, 29).unwrap()),
            NaiveDate::from_ymd_opt(2026, 4, 27).unwrap()
        );
        // Sunday 2026-05-03 — back to Monday 27 (6 days back).
        assert_eq!(
            most_recent_monday(NaiveDate::from_ymd_opt(2026, 5, 3).unwrap()),
            NaiveDate::from_ymd_opt(2026, 4, 27).unwrap()
        );
    }

    /// The whole-session blast radius, in one test: 0 means "my own group", and
    /// on a Linux desktop that group can be the login session.
    #[test]
    fn group_kill_refuses_targets_that_are_not_a_child_of_ours() {
        assert_eq!(
            super::group_kill_target(0),
            None,
            "0 is our own process group"
        );
        assert_eq!(super::group_kill_target(1), None, "1 is init");
        assert_eq!(
            super::group_kill_target(-1),
            None,
            "-1 is everything we can signal"
        );
        assert_eq!(
            super::group_kill_target(4242).as_deref(),
            Some("-4242"),
            "a real child's group must still be signalled"
        );
    }

    /// A launch racing a quit used to strand the app: `stop_headroom` waited on
    /// `lifecycle_lock` forever, so `restart_app` never reached the exit request
    /// and the window sat on "Restarting..." until it was killed by hand.
    #[test]
    fn recent_app_kills_keeps_the_newest_with_ages() {
        for i in 0..12 {
            super::note_app_kill("ring-test", format!("entry {i}"));
        }
        let summary = super::recent_app_kills_summary();
        assert!(summary.len() <= super::RECENT_APP_KILLS_CAP, "{summary:?}");
        assert!(
            summary.last().unwrap().ends_with("ring-test: entry 11"),
            "{summary:?}"
        );
        assert!(summary.iter().all(|l| l.contains("s ago ")), "{summary:?}");
        assert!(
            !summary.iter().any(|l| l.ends_with("entry 3")),
            "oldest must roll off: {summary:?}"
        );
    }

    #[test]
    fn sweep_only_reaps_orphans_and_optionally_own_children() {
        use super::{sweep_should_kill, SweepParents};
        let me = 4242;
        let held = SweepParents::Orphans { own_children: true };
        let unheld = SweepParents::Orphans {
            own_children: false,
        };
        // Orphan of a previous instance (reparented to launchd/init).
        assert!(sweep_should_kill(1, me, false, held));
        assert!(sweep_should_kill(1, me, false, unheld));
        assert!(sweep_should_kill(0, me, false, unheld));
        // Our own untracked child: ours to kill only when we hold the
        // lifecycle lock; otherwise a sibling transition is mid-spawn on it.
        assert!(sweep_should_kill(me, me, false, held));
        assert!(!sweep_should_kill(me, me, false, unheld));
        // A relaunched Headroom instance's child: never ours (RUST-CA/CB).
        assert!(!sweep_should_kill(777, me, true, held));
        assert!(!sweep_should_kill(777, me, true, unheld));
        // Orphan reparented to a live subreaper (Linux `systemd --user`):
        // still an orphan.
        assert!(sweep_should_kill(777, me, false, held));
        assert!(sweep_should_kill(777, me, false, unheld));
        // RUST-HY: the venv-lock sweep's targets are MCP servers a live
        // Claude Code / Codex spawned. Sparing them left pip facing a locked
        // Scripts\headroom.exe, so that sweep ignores the parent.
        assert!(sweep_should_kill(777, me, false, SweepParents::Any));
    }

    #[cfg(unix)]
    #[test]
    fn comm_is_headroom_desktop_spares_only_live_headroom_parents() {
        use super::comm_is_headroom_desktop as is_headroom;
        assert!(!is_headroom("systemd\n", "headroom"));
        assert!(is_headroom("headroom\n", "headroom"));
        // macOS `ps -o comm=` prints the full executable path.
        assert!(is_headroom(
            "/Applications/Headroom.app/Contents/MacOS/headroom-desktop",
            "headroom-desktop"
        ));
        // Parent already gone: an orphan.
        assert!(!is_headroom("", "headroom"));
        // Own name unknown: spare every live parent, the old rule.
        assert!(is_headroom("systemd", ""));
    }

    #[test]
    fn parse_pid_ppid_reads_ps_output_and_skips_junk() {
        let out = "  501     1\n 502   501\n\nPID PPID\n  abc 12\n 503  4242\n";
        assert_eq!(
            super::parse_pid_ppid(out),
            vec![(501, 1), (502, 501), (503, 4242)]
        );
        assert!(super::parse_pid_ppid("").is_empty());
    }

    /// Writes `<venv>/bin/python3`, a script that records its pid and then
    /// idles (bounded, so a failing run leaves nothing behind for long), and
    /// returns its path plus the pid file it writes.
    #[cfg(unix)]
    fn fake_venv_python(venv: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = venv.join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let python = bin.join("python3");
        let pid_file = venv.join("pid");
        std::fs::write(
            &python,
            format!(
                "#!/bin/sh\necho $$ > '{}'\ni=0\nwhile [ $i -lt 20 ]; do sleep 1; i=$((i+1)); done\n",
                pid_file.display()
            ),
        )
        .expect("write script");
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        (python, pid_file)
    }

    #[cfg(unix)]
    fn wait_for_pid_file(pid_file: &std::path::Path) -> u32 {
        for _ in 0..100 {
            if let Some(pid) = std::fs::read_to_string(pid_file)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("fake python never started");
    }

    #[cfg(unix)]
    fn pid_exits_within(pid: u32, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let alive = crate::proc::command("/bin/kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !alive {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    /// A stray backend's multiprocessing helpers share its process group and
    /// outlive a per-pid SIGTERM; the sweep signals the group so they go too.
    #[cfg(unix)]
    #[test]
    fn unix_sweep_signals_a_group_leading_backends_whole_group() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        let venv = tempfile::tempdir().expect("tempdir");
        let bin = venv.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let python = bin.join("python3");
        let helper_file = venv.path().join("helper");
        // Bounded sleeps so a failing run leaves nothing behind for long.
        std::fs::write(
            &python,
            format!(
                "#!/bin/sh\nsleep 20 &\necho $! > '{}'\nwait\n",
                helper_file.display()
            ),
        )
        .expect("write script");
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut backend = crate::proc::command(&python)
            .args(["-m", "headroom.proxy.server"])
            .process_group(0)
            .spawn()
            .expect("spawn backend");
        let helper = wait_for_pid_file(&helper_file);
        super::kill_processes_by_command_pattern(
            &python,
            "-m headroom.proxy.server",
            super::SweepParents::Orphans { own_children: true },
        )
        .expect("sweep");
        let _ = backend.wait();
        assert!(
            pid_exits_within(helper, std::time::Duration::from_secs(5)),
            "sweep left the backend's group member {helper} running"
        );
    }

    /// The crash guard's sweep: a backend whose parent is not a Headroom
    /// desktop (the app died, it went to launchd) is reaped, in the argv of
    /// the macOS malloc re-exec before and since wheel 0.45.0 (`-P`).
    #[cfg(unix)]
    #[test]
    fn crash_guard_reaps_a_backend_the_dead_app_left_running() {
        for argv in ["-m headroom.cli proxy", "-P -m headroom.cli proxy"] {
            let base = tempfile::tempdir().expect("tempdir");
            let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(base.path());
            let (python, pid_file) = fake_venv_python(&runtime.venv_dir);
            let mut parent = crate::proc::command("/bin/sh")
                .args(["-c", &format!("\"$P\" {argv} --port 6768; true")])
                .env("P", &python)
                .spawn()
                .expect("spawn parent");
            let backend = wait_for_pid_file(&pid_file);
            super::reap_orphaned_backend(&runtime);
            let reaped = pid_exits_within(backend, std::time::Duration::from_secs(5));
            let _ = parent.kill();
            let _ = parent.wait();
            assert!(
                reaped,
                "the crash guard left backend {backend} ({argv}) running"
            );
        }
    }

    /// A helper whose parent is a live process of the same runtime is that
    /// process's (spared); one under any other parent is an orphan (reaped).
    #[cfg(unix)]
    #[test]
    fn orphaned_multiprocessing_helpers_are_reaped_and_live_ones_spared() {
        let venv = tempfile::tempdir().expect("tempdir");
        let (python, pid_file) = fake_venv_python(venv.path());
        let spawn_helper = |parent_argv_has_venv: bool| {
            let _ = std::fs::remove_file(&pid_file);
            // The parent's own argv carries the venv path only via $0.
            let script = "\"$P\" -s -c 'from multiprocessing.spawn import spawn_main'; true";
            let mut command = crate::proc::command("/bin/sh");
            command.args(["-c", script]).env("P", &python);
            if parent_argv_has_venv {
                command.arg(&python);
            }
            let parent = command.spawn().expect("spawn parent");
            (parent, wait_for_pid_file(&pid_file))
        };

        let (mut live_parent, kept) = spawn_helper(true);
        super::reap_orphaned_multiprocessing_helpers(&python);
        let spared = !pid_exits_within(kept, std::time::Duration::from_millis(500));
        let _ = live_parent.kill();
        let _ = live_parent.wait();
        let _ = crate::proc::command("/bin/kill")
            .args(["-TERM", &kept.to_string()])
            .status();

        let (mut other_parent, orphan) = spawn_helper(false);
        super::reap_orphaned_multiprocessing_helpers(&python);
        let reaped = pid_exits_within(orphan, std::time::Duration::from_secs(5));
        let _ = other_parent.kill();
        let _ = other_parent.wait();

        assert!(
            spared,
            "reaped helper {kept} whose parent runs from the runtime"
        );
        assert!(
            reaped,
            "spared helper {orphan} under a parent outside the runtime"
        );
    }

    /// Linux orphans reparent to the systemd --user subreaper, not pid 1, so a
    /// live parent that is not a Headroom desktop must not spare a match: the
    /// orphan backend then survived every quit and upgrade until reboot.
    #[cfg(unix)]
    #[test]
    fn unix_sweep_reaps_a_match_whose_live_parent_is_not_headroom() {
        let venv = tempfile::tempdir().expect("tempdir");
        let (python, pid_file) = fake_venv_python(venv.path());
        // `sh` stands in for the subreaper: alive, not us, not Headroom. The
        // script path goes in as $0 so the sh's own argv never matches.
        let mut parent = crate::proc::command("/bin/sh")
            .args(["-c", "\"$0\" -m headroom.proxy.server; true"])
            .arg(&python)
            .spawn()
            .expect("spawn sh");
        let pid = wait_for_pid_file(&pid_file);
        super::kill_processes_by_command_pattern(
            &python,
            "-m headroom.proxy.server",
            super::SweepParents::Orphans {
                own_children: false,
            },
        )
        .expect("sweep");
        let reaped = pid_exits_within(pid, std::time::Duration::from_secs(5));
        let _ = parent.kill();
        let _ = parent.wait();
        assert!(
            reaped,
            "sweep spared pid {pid} under a live non-Headroom parent"
        );
    }

    /// A pip orphaned by a quit mid-upgrade keeps writing into the venv that
    /// recovery is about to restore; on Unix the lock-holder sweep reaps it.
    #[cfg(unix)]
    #[test]
    fn venv_lock_holder_sweep_reaps_an_orphaned_pip_on_unix() {
        let venv = tempfile::tempdir().expect("tempdir");
        let (python, pid_file) = fake_venv_python(venv.path());
        // Background it and exit: the fake pip's parent is gone.
        let status = crate::proc::command("/bin/sh")
            .args(["-c", "\"$0\" -m pip install x >/dev/null 2>&1 &"])
            .arg(&python)
            .status()
            .expect("spawn sh");
        assert!(status.success());
        let pid = wait_for_pid_file(&pid_file);
        super::kill_venv_lock_holders(venv.path());
        assert!(
            pid_exits_within(pid, std::time::Duration::from_secs(5)),
            "orphaned pip {pid} survived the venv lock-holder sweep"
        );
    }

    #[test]
    fn projects_scan_straddling_an_invalidation_is_not_cached() {
        let base_dir = temp_test_dir("headroom-projects-cache-gen");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // A scan starts, then a learn run completes and invalidates before
        // the scan stores its (pre-learn) result.
        let generation = state
            .claude_projects_cache_gen
            .load(std::sync::atomic::Ordering::Acquire);
        state.invalidate_claude_code_projects_cache();
        state.store_claude_code_projects(generation, &[]);
        assert!(
            state.cached_claude_code_projects_fresh().is_none(),
            "a scan that straddled an invalidation must not be cached"
        );

        // A scan that started after the invalidation caches normally.
        let generation = state
            .claude_projects_cache_gen
            .load(std::sync::atomic::Ordering::Acquire);
        state.store_claude_code_projects(generation, &[]);
        assert!(state.cached_claude_code_projects_fresh().is_some());
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn a_terminal_learn_scan_drops_the_cached_projects() {
        let base_dir = temp_test_dir("headroom-projects-cache-terminal-scan");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let project_dir = base_dir.join("my-project");
        std::fs::create_dir_all(&project_dir).expect("create project");
        let project = crate::models::ClaudeCodeProject {
            id: "my-project".into(),
            project_path: project_dir.display().to_string(),
            display_name: "my-project".into(),
            last_worked_at: String::new(),
            session_count: 1,
            sessions_today: 0,
            last_learn_ran_at: None,
            has_persisted_learnings: false,
            active_days_since_last_learn: 0,
            last_learn_pattern_count: None,
        };
        let generation = state
            .claude_projects_cache_gen
            .load(std::sync::atomic::Ordering::Acquire);
        state.store_claude_code_projects(generation, &[project]);
        assert!(state.cached_claude_code_projects_fresh().is_some());

        std::fs::write(
            project_dir.join("CLAUDE.local.md"),
            "<!-- headroom:learn:start -->\n\
             *Auto-generated by `headroom learn` on 2026-12-24 - do not edit manually*\n\
             ### Commands\n- One\n<!-- headroom:learn:end -->\n",
        )
        .expect("write learned block");
        assert!(
            state.cached_claude_code_projects_fresh().is_none(),
            "a scan run from the terminal must show without waiting for the TTL"
        );
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn upgrade_install_guard_blocks_spawns_until_dropped_even_on_panic() {
        let base_dir = temp_test_dir("headroom-upgrade-install-guard");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        assert!(!state.upgrade_install_blocks_spawn());

        let guard = super::UpgradeInstallGuard::engage(&state);
        assert!(state.upgrade_install_blocks_spawn());
        drop(guard);
        assert!(!state.upgrade_install_blocks_spawn());

        // Overlapping guards: the first to finish leaves the other in force.
        let first = super::UpgradeInstallGuard::engage(&state);
        let second = super::UpgradeInstallGuard::engage(&state);
        drop(first);
        assert!(state.upgrade_install_blocks_spawn());
        drop(second);
        assert!(!state.upgrade_install_blocks_spawn());

        // A panic mid-install must not leave every later proxy start refused.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = super::UpgradeInstallGuard::engage(&state);
            panic!("pip wrapper panicked");
        }));
        assert!(panicked.is_err());
        assert!(!state.upgrade_install_blocks_spawn());
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn stop_headroom_records_its_caller_only_during_an_upgrade() {
        let base_dir = temp_test_dir("headroom-stop-caller");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        state.stop_headroom();
        assert!(state.stop_during_validation.lock().is_none());

        *state.runtime_upgrade_in_progress.lock() = true;
        let line = line!() + 1;
        state.stop_headroom();
        let at = state
            .stop_during_validation
            .lock()
            .expect("caller recorded");
        assert_eq!((at.file(), at.line()), (file!(), line));
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn stop_headroom_gives_up_on_a_held_lifecycle_lock() {
        let base_dir = temp_test_dir("headroom-stop-lifecycle-lock");
        let state = std::sync::Arc::new(AppState::new_in(base_dir.clone()).expect("app state"));

        // Baseline the same call with the lock free. Everything after the lock
        // is two process sweeps that shell out (`pkill` / `Get-CimInstance`),
        // and they cost whatever the machine costs: ~1.2s on a warm CI runner,
        // ~48s on a cold-cache Windows one still scanning freshly built
        // binaries. Subtracting it makes the ceiling below bound the LOCK WAIT
        // rather than the runner -- it was failing on the latter.
        let started = Instant::now();
        state.stop_headroom();
        let baseline = started.elapsed();

        let holder = std::sync::Arc::clone(&state);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = holder.lifecycle_lock.lock();
            locked_tx.send(()).expect("signal locked");
            // Outlive the timeout, then let the guard drop.
            let _ = release_rx.recv();
        });
        locked_rx.recv().expect("lock taken");

        let started = Instant::now();
        state.stop_headroom();
        let waited = started.elapsed();

        let _ = release_tx.send(());
        holder.join().expect("holder thread");

        assert!(
            waited >= super::STOP_LIFECYCLE_LOCK_TIMEOUT,
            "returned before the lock timeout ({waited:?}), so it never waited for the lock"
        );
        let lock_wait = waited.saturating_sub(baseline);
        assert!(
            lock_wait < super::STOP_LIFECYCLE_LOCK_TIMEOUT * 4,
            "stop_headroom blocked on the held lifecycle lock for {lock_wait:?} \
             (total {waited:?}, sweep baseline {baseline:?})"
        );
    }

    /// Codex, OpenCode and Grok runs are keyed on a made-up id, not a
    /// directory. Checking "codex" as a path resolved it against the app's cwd
    /// ("/" from Finder), so every non-Claude scan died with "Project path does
    /// not exist: codex" before it spawned.
    #[test]
    fn learn_run_key_is_path_checked_only_for_a_claude_project() {
        let base_dir = temp_test_dir("headroom-learn-run-key");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(&base_dir);
        let stdlib = if cfg!(target_os = "windows") {
            runtime.python_dir.join("Lib")
        } else {
            runtime.python_dir.join("lib").join("python3.12")
        };
        for file in [
            runtime.ready_flag(),
            runtime.managed_python(),
            runtime.standalone_python(),
            runtime.venv_dir.join("pyvenv.cfg"),
            stdlib.join("os.py"),
            state.tool_manager.headroom_entrypoint(),
        ] {
            fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            fs::write(&file, b"").expect("seed runtime file");
        }
        assert!(state.tool_manager.python_runtime_installed());

        let missing = base_dir.join("no-such-project");
        let err = state
            .begin_headroom_learn_run(&missing.to_string_lossy(), true)
            .expect_err("a missing Claude project must still be refused");
        assert!(err.contains("does not exist"), "got: {err}");

        state
            .begin_headroom_learn_run("codex", false)
            .expect("the codex run key is not a path");
        assert!(state.headroom_learn_status(None).running);

        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn learn_step_is_recorded_only_while_a_run_is_active() {
        let base_dir = temp_test_dir("headroom-learn-step");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // No active run: a stray line must not put a step on screen.
        state.set_headroom_learn_step("Analyzing with Claude Code".into());
        assert_eq!(state.headroom_learn_status(None).current_step, None);

        state.mark_headroom_learn_running_for_test();
        state.set_headroom_learn_step("Analyzing with Claude Code".into());
        assert_eq!(
            state.headroom_learn_status(None).current_step.as_deref(),
            Some("Analyzing with Claude Code")
        );

        state.complete_headroom_learn_run(true, "done".into(), None, Vec::new());
        assert_eq!(state.headroom_learn_status(None).current_step, None);

        let _ = fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn observe_activity_separates_fresh_from_recent_across_calls() {
        use crate::models::TransformationFeedEvent;
        let base_dir = temp_test_dir("headroom-activity-observation");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        let transformation = TransformationFeedEvent {
            request_id: Some("r1".into()),
            timestamp: Some("2026-04-22T10:00:00Z".into()),
            provider: Some("anthropic".into()),
            model: Some("claude-opus-4-7".into()),
            input_tokens_original: Some(10_000),
            input_tokens_optimized: Some(2_000),
            tokens_saved: Some(8_000),
            savings_percent: Some(80.0),
            transforms_applied: vec!["kompress".into()],
            workspace: Some("/Users/u/Code/demo".into()),
            turn_id: None,
            uncached_input_tokens: None,
            cache_write_tokens: None,
            cache_read_tokens: None,
        };

        let first =
            state.observe_activity_from_transformations(std::slice::from_ref(&transformation));
        assert!(
            !first.fresh.is_empty(),
            "first observation should emit fresh events"
        );
        // First compression that beats the zero baseline emits a Daily+AllTime
        // Record.
        assert!(
            first
                .fresh
                .iter()
                .any(|e| matches!(e, ActivityEvent::Record(_))),
            "first record should fire"
        );
        // Snapshot after the first observation has the record slot populated.
        let first_snapshot = state.activity_feed_snapshot();
        assert!(first_snapshot.record.is_some());
        assert!(first_snapshot.transformation.is_some());

        let second = state.observe_activity_from_transformations(&[transformation]);
        assert!(
            second.fresh.is_empty(),
            "second observation of same transformation should emit no fresh events"
        );
        // Snapshot still carries the slots across the no-op second call.
        let second_snapshot = state.activity_feed_snapshot();
        assert!(second_snapshot.record.is_some());
        assert!(second_snapshot.transformation.is_some());

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    #[serial_test::serial]
    fn dashboard_includes_managed_tools() {
        let base_dir = temp_test_dir("headroom-app-state");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let dashboard = state.dashboard();

        assert!(dashboard.tools.iter().any(|tool| tool.id == "headroom"));
        assert!(dashboard.tools.iter().any(|tool| tool.id == "rtk"));

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn headline_includes_tool_schema_usd_but_milestone_tokens_do_not() {
        let base_dir = temp_test_dir("headroom-headline-tool-schema");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        {
            let mut tracker = state.savings_tracker.lock();
            tracker.daily_savings.insert(
                "2026-09-01".to_string(),
                DailySavingsBucket {
                    estimated_savings_usd: 2.0,
                    estimated_tokens_saved: 1_000_000,
                    ..Default::default()
                },
            );
            tracker.lifetime_tool_schema_tokens_saved = 500_000;
        }
        // Prime both poll caches with a fresh miss: on a dev machine the real
        // proxy answers on 6767, and its live stats would replace the seeded
        // buckets above.
        *state.cached_headroom_stats.lock() = Some((None, Instant::now(), Duration::from_secs(60)));
        *state.cached_headroom_history.lock() =
            Some((None, Instant::now(), Duration::from_secs(30)));

        // The output layer prices off ~/.headroom/output_savings.json; on a
        // developer machine that real ledger adds hundreds of dollars to the
        // headline. Swap HOME (restored on drop, panic included) so the
        // arithmetic below is exact.
        struct HomeSwap {
            prev: Option<std::ffi::OsString>,
            _lock: std::sync::MutexGuard<'static, ()>,
        }
        impl Drop for HomeSwap {
            fn drop(&mut self) {
                match self.prev.take() {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let fake_home = temp_test_dir("headroom-headline-home");
        fs::create_dir_all(&fake_home).expect("create fake home");
        let _home = HomeSwap {
            prev: std::env::var_os("HOME"),
            _lock: crate::test_env_lock::lock_home(),
        };
        std::env::set_var("HOME", &fake_home);

        let dashboard = state.dashboard();
        // Deferral priced with the blended $/token the buckets imply, at the
        // cache-read ratio: (2.0 / 1M) * 0.10 * 500k = 0.10 on top of 2.0.
        assert!(
            (dashboard.lifetime_estimated_savings_usd - 2.10).abs() < 1e-9,
            "headline must include the deferral layer, got {}",
            dashboard.lifetime_estimated_savings_usd
        );
        // Token milestones fire off this total; a savings layer that starts
        // reporting must not move it (or every user gets a milestone storm).
        assert_eq!(dashboard.lifetime_estimated_tokens_saved, 1_000_000);

        fs::remove_dir_all(base_dir).expect("remove temp dir");
        let _ = fs::remove_dir_all(fake_home);
    }

    #[test]
    fn proxy_bypass_initialises_to_false() {
        let base_dir = temp_test_dir("headroom-bypass-init");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "fresh AppState must default to bypass=off so the intercept routes through the Python proxy"
        );
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    fn pricing_status_with_optimization(allowed: bool) -> crate::models::HeadroomPricingStatus {
        use crate::models::{
            ClaudeAccountProfile, ClaudeAuthMethod, ClaudePlanTier, HeadroomPricingStatus,
        };
        let now = chrono::Utc::now();
        HeadroomPricingStatus {
            authenticated: true,
            codex_plan_tier: None,
            local_grace_started_at: now,
            local_grace_ends_at: now,
            local_grace_active: false,
            account_sync_error: None,
            needs_authentication: false,
            optimization_allowed: allowed,
            should_nudge: false,
            nudge_level: 0,
            gate_reason: None,
            gate_message: String::new(),
            nudge_threshold_percent: None,
            effective_nudge_thresholds_percent: None,
            disable_threshold_percent: None,
            effective_disable_threshold_percent: None,
            recommended_subscription_tier: None,
            tier_mismatch: None,
            claude: ClaudeAccountProfile {
                auth_method: ClaudeAuthMethod::Unknown,
                email: None,
                display_name: None,
                account_uuid: None,
                organization_uuid: None,
                billing_type: None,
                account_created_at: None,
                subscription_created_at: None,
                has_extra_usage_enabled: false,
                plan_tier: ClaudePlanTier::Unknown,
                plan_detection_source: None,
                organization_type: None,
                rate_limit_tier: None,
                user_rate_limit_tier: None,
                seat_tier: None,
                weekly_utilization_pct: None,
                weekly_resets_at: None,
                five_hour_utilization_pct: None,
                extra_usage_monthly_limit: None,
                profile_fetch_error: None,
            },
            codex: None,
            account: None,
            last_account_email: None,
            launch_discount_active: false,
            active_percent_off: 0,
            pricing_cohorts: Vec::new(),
            intro_offer: None,
            plan_prices: None,
        }
    }

    #[test]
    fn apply_pricing_gates_leaves_flags_untouched_on_an_error_reading() {
        let base_dir = temp_test_dir("headroom-gate-error-reading");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        // Gated after the debounce.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // A sync failure evaluates as "allowed" but carries no verdict.
        let mut blip = pricing_status_with_optimization(true);
        blip.account = None;
        blip.account_sync_error = Some("send: timed out".into());
        assert!(AppState::is_error_reading(&blip));
        state.apply_pricing_gates(&blip);
        assert!(
            state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "a failed account sync must not lift the gate"
        );

        // A real ungated verdict still lifts it.
        let mut ok = pricing_status_with_optimization(true);
        ok.account_sync_error = None;
        assert!(!AppState::is_error_reading(&ok));
        state.apply_pricing_gate_status(&ok, false);
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        let _ = std::fs::remove_dir_all(base_dir);
    }

    /// #140: enforce_pricing_gate (launch, tray, watchdog, provider save) is
    /// a second gate writer. On a failed account sync it took the ungated arm
    /// and cleared the bypass, reopening the leak apply_pricing_gates guards.
    #[test]
    fn enforce_pricing_gate_leaves_flags_untouched_on_an_error_reading() {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let base_dir = temp_test_dir("headroom-enforce-error-reading");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        // Claude-only gate engaged (Codex keeps Python up).
        state.claude_only_bypass.store(true, Release);

        let mut blip = pricing_status_with_optimization(true);
        blip.account = None;
        blip.account_sync_error = Some("send: timed out".into());
        state.enforce_pricing_status(Ok(blip));
        assert!(
            state.claude_only_bypass.load(Acquire),
            "a failed account sync must not lift the gate"
        );

        // A real ungated verdict still lifts it.
        state.enforce_pricing_status(Ok(pricing_status_with_optimization(true)));
        assert!(!state.claude_only_bypass.load(Acquire));
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn account_wall_flag_follows_the_gate_reason() {
        use crate::models::PricingGateReason;
        let base_dir = temp_test_dir("headroom-account-wall-flag");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let mut wall = pricing_status_with_optimization(false);
        wall.gate_reason = Some(PricingGateReason::TrialEnded);
        state.apply_pricing_gate_status(&wall, true);
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&wall, true);
        assert!(
            crate::proxy_intercept::account_gate(),
            "trial wall is shared with OpenCode/Grok"
        );

        // Plan-usage metering gates Claude only.
        let mut metered = pricing_status_with_optimization(false);
        metered.gate_reason = Some(PricingGateReason::WeeklyUsageLimitReached);
        state.apply_pricing_gate_status(&metered, true);
        assert!(!crate::proxy_intercept::account_gate());

        state.apply_pricing_gate_status(&pricing_status_with_optimization(true), true);
        assert!(!crate::proxy_intercept::account_gate());
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn apply_pricing_gate_status_flips_bypass_on_for_gated_status() {
        let base_dir = temp_test_dir("headroom-bypass-on");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // Debounce: first gated reading just bumps the streak.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "first gated reading must not flip bypass yet"
        );

        // Second consecutive gated reading crosses the debounce threshold.
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(
            state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "second consecutive gated reading must flip bypass=true"
        );
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn apply_pricing_gate_status_uses_claude_only_bypass_when_codex_kept_alive() {
        let base_dir = temp_test_dir("headroom-claude-only-bypass");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // Two consecutive gated readings cross the debounce threshold, but with
        // codex_keep_alive=true the gate must use the Claude-only bypass so the
        // Python backend stays up for Codex.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), true);
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), true);
        assert!(
            state
                .claude_only_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "Claude-only bypass must flip on when Codex is kept alive"
        );
        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "full bypass must stay off so Python keeps serving Codex"
        );

        // An ungated reading clears both flags.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(true), true);
        assert!(!state
            .claude_only_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        fs::remove_dir_all(base_dir).ok();
    }

    fn codex_usage_with_optimization(allowed: bool) -> crate::models::CodexUsage {
        crate::models::CodexUsage {
            limit_name: None,
            primary: None,
            secondary: None,
            credits_balance: None,
            credits_unlimited: false,
            optimization_allowed: allowed,
            should_nudge: false,
            nudge_level: 0,
            gate_reason: None,
            recommended_subscription_tier: None,
            weekly_used_percent: None,
            gate_message: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn apply_codex_gate_flips_codex_bypass_without_stopping_backend() {
        let base_dir = temp_test_dir("headroom-codex-bypass");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        assert!(!state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "Claude bypass must stay untouched by the Codex gate"
        );

        // Debounce: first gated reading just bumps the streak.
        state.apply_codex_pricing_gate_status(Some(&codex_usage_with_optimization(false)));
        assert!(!state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // Second consecutive gated reading crosses the debounce threshold.
        state.age_gate_debounce();
        state.apply_codex_pricing_gate_status(Some(&codex_usage_with_optimization(false)));
        assert!(state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        // Crucially the Claude-wide bypass never flipped, so Claude stays optimized.
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // An ungated reading clears the Codex bypass again.
        state.apply_codex_pricing_gate_status(Some(&codex_usage_with_optimization(true)));
        assert!(!state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn apply_codex_gate_lifts_when_the_block_clears_without_usage() {
        let base_dir = temp_test_dir("headroom-codex-bypass-none");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        // Trial-ended hard block engages on the default (empty) snapshot, as it
        // does for API-key Codex, whose traffic never yields rate-limit headers.
        state.apply_codex_pricing_gate_status(Some(&codex_usage_with_optimization(false)));
        state.age_gate_debounce();
        state.apply_codex_pricing_gate_status(Some(&codex_usage_with_optimization(false)));
        assert!(state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        // The user subscribes: activation is Ungated and there is still no
        // snapshot, so `fetch_codex_usage` reports None. That is no gate
        // verdict, i.e. allowed, and must lift the bypass.
        state.apply_codex_pricing_gate_status(None);
        assert!(!state
            .codex_bypass
            .load(std::sync::atomic::Ordering::Acquire));
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn apply_pricing_gate_status_resets_streak_on_ungated_reading() {
        let base_dir = temp_test_dir("headroom-bypass-debounce-reset");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // One gated reading bumps the streak to 1.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // Ungated reading resets the streak — a single-poll spike clears.
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&pricing_status_with_optimization(true), false);

        // Now another gated reading is the first of a new window, not the
        // second of the old one. Bypass must still be off.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "an intervening ungated reading must reset the debounce streak"
        );
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn gate_debounce_counts_time_not_concurrent_callers() {
        use std::sync::atomic::Ordering::Acquire;
        let base_dir = temp_test_dir("headroom-bypass-debounce-span");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let gated = pricing_status_with_optimization(false);
        let codex_gated = codex_usage_with_optimization(false);

        // Several triggers evaluating the same reading in the same instant
        // (frontend poll + background loop + deep link) are one observation.
        for _ in 0..3 {
            state.apply_pricing_gate_status(&gated, false);
            state.apply_codex_pricing_gate_status(Some(&codex_gated));
        }
        assert!(
            !state.proxy_bypass.load(Acquire),
            "back-to-back readings must not flip"
        );
        assert!(
            !state.codex_bypass.load(Acquire),
            "back-to-back readings must not flip"
        );

        // A gated reading a full span after the first confirms both gates.
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&gated, false);
        state.apply_codex_pricing_gate_status(Some(&codex_gated));
        assert!(state.proxy_bypass.load(Acquire));
        assert!(state.codex_bypass.load(Acquire));
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn apply_pricing_gate_status_clears_bypass_for_ungated_status() {
        let base_dir = temp_test_dir("headroom-bypass-off");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        // Pre-set the flag, simulating that the gate fired earlier.
        state
            .proxy_bypass
            .store(true, std::sync::atomic::Ordering::Release);

        state.apply_pricing_gate_status(&pricing_status_with_optimization(true), false);

        assert!(
            !state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire),
            "ungated status must clear bypass — this is the upgrade-recovery path"
        );
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn apply_pricing_gate_status_is_idempotent_when_state_already_matches() {
        let base_dir = temp_test_dir("headroom-bypass-noop");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // Already off + ungated status → still off (no transition triggered).
        state.apply_pricing_gate_status(&pricing_status_with_optimization(true), false);
        assert!(!state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // Two consecutive gated readings cross the debounce threshold and flip.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        state.age_gate_debounce();
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        // Already on + gated status → still on.
        state.apply_pricing_gate_status(&pricing_status_with_optimization(false), false);
        assert!(state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire));

        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn last_known_good_plan_returns_none_on_fresh_install() {
        let base_dir = temp_test_dir("headroom-last-known-good-fresh");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        assert!(state.last_known_good_plan_tier().is_none());
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn record_known_good_plan_tier_skips_unknown() {
        use crate::models::ClaudePlanTier;
        let base_dir = temp_test_dir("headroom-last-known-good-skip-unknown");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        state.record_known_good_plan_tier(&ClaudePlanTier::Pro);
        state.record_known_good_plan_tier(&ClaudePlanTier::Unknown);
        assert!(matches!(
            state.last_known_good_plan_tier(),
            Some(ClaudePlanTier::Pro)
        ));
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn last_known_good_plan_persists_across_appstate_reload() {
        use crate::models::ClaudePlanTier;
        let base_dir = temp_test_dir("headroom-last-known-good-persist");
        {
            let state = AppState::new_in(base_dir.clone()).expect("app state");
            state.record_known_good_plan_tier(&ClaudePlanTier::Max5x);
        }
        let reloaded = AppState::new_in(base_dir.clone()).expect("reloaded app state");
        assert!(matches!(
            reloaded.last_known_good_plan_tier(),
            Some(ClaudePlanTier::Max5x)
        ));
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn record_known_good_plan_tier_overwrites_with_newer_known_tier() {
        use crate::models::ClaudePlanTier;
        let base_dir = temp_test_dir("headroom-last-known-good-overwrite");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        state.record_known_good_plan_tier(&ClaudePlanTier::Pro);
        state.record_known_good_plan_tier(&ClaudePlanTier::Max20x);
        assert!(matches!(
            state.last_known_good_plan_tier(),
            Some(ClaudePlanTier::Max20x)
        ));
        fs::remove_dir_all(base_dir).ok();
    }

    #[test]
    fn runtime_maintenance_plan_prefers_requirements_repair_when_only_lock_is_stale() {
        let base_dir = temp_test_dir("headroom-maintenance-repair");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        write_headroom_receipt(
            &base_dir,
            crate::tool_manager::HEADROOM_PINNED_VERSION,
            "stale",
        );

        let plan = state.runtime_maintenance_plan_for_app_version(env!("CARGO_PKG_VERSION"));
        assert!(matches!(
            plan,
            Some(super::RuntimeMaintenancePlan::RequirementsRepair)
        ));

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn runtime_maintenance_plan_prefers_upgrade_over_requirements_repair() {
        let base_dir = temp_test_dir("headroom-maintenance-upgrade");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        write_headroom_receipt(&base_dir, "0.6.5", "stale");

        let plan = state.runtime_maintenance_plan_for_app_version(env!("CARGO_PKG_VERSION"));
        match plan {
            Some(super::RuntimeMaintenancePlan::Upgrade(release)) => {
                assert_eq!(
                    release.version(),
                    crate::tool_manager::HEADROOM_PINNED_VERSION
                );
            }
            _ => panic!("expected version upgrade plan"),
        }

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn runtime_maintenance_plan_skips_when_current_app_version_already_succeeded() {
        let base_dir = temp_test_dir("headroom-maintenance-stamped");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        write_headroom_receipt(&base_dir, "0.9.7", "stale");
        state.stamp_app_version(env!("CARGO_PKG_VERSION"));

        let plan = state.runtime_maintenance_plan_for_app_version(env!("CARGO_PKG_VERSION"));
        assert!(plan.is_none());

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn a_bootstrap_that_left_the_runtime_current_clears_the_upgrade_failure() {
        let failure = || RuntimeUpgradeFailure {
            app_version: env!("CARGO_PKG_VERSION").into(),
            target_headroom_version: crate::tool_manager::HEADROOM_PINNED_VERSION.into(),
            fallback_headroom_version: None,
            failure_phase: UpgradeFailurePhase::Install,
            attempts: 0,
            first_attempt_at: Utc::now(),
            last_attempt_at: Utc::now(),
            error_message: "Access is denied. (os error 5)".into(),
            error_hint: None,
            rollback_restored: false,
        };
        let base_dir = temp_test_dir("headroom-clear-failure-current");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // Still due a repair: the record and its retry budget stay.
        write_headroom_receipt(
            &base_dir,
            crate::tool_manager::HEADROOM_PINNED_VERSION,
            "stale",
        );
        state.record_upgrade_failure(failure());
        state.clear_upgrade_failure_after_bootstrap(true);
        assert!(state.runtime_upgrade_failure().is_some());

        // An import smoke test and current receipts do not prove the backend
        // can start. A failed spawn or readiness timeout keeps the retry banner
        // and its budget, including after the profile is loaded on next launch.
        let current = crate::tool_manager::requirements_lock_sha(
            crate::tool_manager::bootstrap_requirements_lock(),
        );
        write_headroom_receipt(
            &base_dir,
            crate::tool_manager::HEADROOM_PINNED_VERSION,
            &current,
        );
        state.clear_upgrade_failure_after_bootstrap(false);
        assert!(state.runtime_upgrade_failure().is_some());
        let reloaded = AppState::new_in(base_dir.clone()).expect("reload app state");
        assert!(reloaded.runtime_upgrade_failure().is_some());

        // Current and ready: the banner's record goes, even if this was an
        // already-installed bootstrap retry rather than a new installation.
        state.clear_upgrade_failure_after_bootstrap(true);
        assert!(state.runtime_upgrade_failure().is_none());
        let reloaded = AppState::new_in(base_dir.clone()).expect("reload healed app state");
        assert!(reloaded.runtime_upgrade_failure().is_none());

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn runtime_maintenance_plan_skips_when_retry_budget_is_exhausted() {
        let base_dir = temp_test_dir("headroom-maintenance-budget");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        write_headroom_receipt(&base_dir, "0.6.5", "stale");

        for _ in 0..super::MAX_UPGRADE_AUTO_RETRIES {
            state.record_upgrade_failure(RuntimeUpgradeFailure {
                app_version: env!("CARGO_PKG_VERSION").into(),
                target_headroom_version: "0.8.2".into(),
                fallback_headroom_version: Some("0.6.5".into()),
                failure_phase: UpgradeFailurePhase::Install,
                attempts: 0,
                first_attempt_at: Utc::now(),
                last_attempt_at: Utc::now(),
                error_message: "failed".into(),
                error_hint: None,
                rollback_restored: true,
            });
        }

        let plan = state.runtime_maintenance_plan_for_app_version(env!("CARGO_PKG_VERSION"));
        assert!(plan.is_none());

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn can_stamp_no_maintenance_allows_stamp_when_version_changed_with_no_failure() {
        let base_dir = temp_test_dir("can-stamp-fresh");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        // Stamp set to an older app version, no failure record.
        state.stamp_app_version("0.3.6-rc.3");
        assert!(state.can_stamp_no_maintenance("0.3.12-rc.3"));
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn can_stamp_no_maintenance_skips_stamp_when_already_current() {
        let base_dir = temp_test_dir("can-stamp-idempotent");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        state.stamp_app_version("0.3.12-rc.3");
        assert!(!state.can_stamp_no_maintenance("0.3.12-rc.3"));
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn can_stamp_no_maintenance_skips_stamp_when_failure_recorded_for_current_version() {
        let base_dir = temp_test_dir("can-stamp-with-failure");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        state.stamp_app_version("0.3.6-rc.3");
        state.record_upgrade_failure(RuntimeUpgradeFailure {
            app_version: "0.3.12-rc.3".into(),
            target_headroom_version: "0.20.15".into(),
            fallback_headroom_version: Some("0.19.0".into()),
            failure_phase: UpgradeFailurePhase::BootValidation,
            attempts: 0,
            first_attempt_at: Utc::now(),
            last_attempt_at: Utc::now(),
            error_message: "failed".into(),
            error_hint: None,
            rollback_restored: true,
        });
        assert!(!state.can_stamp_no_maintenance("0.3.12-rc.3"));
        // Still allows stamping for an unrelated future version, since the
        // failure record is keyed on the specific version that failed.
        assert!(state.can_stamp_no_maintenance("0.3.13"));
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn can_stamp_no_maintenance_skips_stamp_while_upgrade_marker_is_pending() {
        // A failed rollback leaves the receipt at the pin and the marker on
        // disk, so the plan finds no work. Stamping then would make the next
        // launch's recovery (which restores the OLD receipt) look current.
        let base_dir = temp_test_dir("can-stamp-with-marker");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        state.stamp_app_version("0.3.6-rc.3");
        let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(&base_dir);
        fs::create_dir_all(&runtime.runtime_dir).expect("create runtime dir");
        fs::write(
            runtime.runtime_dir.join("upgrade.in_progress.json"),
            r#"{"target_version":"0.39.0"}"#,
        )
        .expect("write marker");
        assert!(!state.can_stamp_no_maintenance("0.3.12-rc.3"));
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn recover_interrupted_upgrade_lets_retry_replan_after_a_failed_rollback() {
        // A failed rollback: new venv live, old one aside, receipt at the pin,
        // marker on disk. Retry's plan found nothing to do until recovery put
        // the old receipt back.
        let base_dir = temp_test_dir("retry-recovers-failed-rollback");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let runtime = crate::tool_manager::ManagedRuntime::bootstrap_root(&base_dir);
        write_headroom_receipt(&base_dir, "0.38.0", "stale");
        fs::rename(
            runtime.tools_dir.join("headroom.json"),
            runtime.tools_dir.join("headroom.json.backup"),
        )
        .expect("receipt backup");
        write_headroom_receipt(
            &base_dir,
            crate::tool_manager::HEADROOM_PINNED_VERSION,
            "stale",
        );
        fs::create_dir_all(&runtime.venv_dir).expect("new venv");
        fs::create_dir_all(runtime.runtime_dir.join("venv.backup")).expect("old venv");
        fs::write(
            runtime.runtime_dir.join("upgrade.in_progress.json"),
            r#"{"target_version":"0.39.0"}"#,
        )
        .expect("write marker");

        // An upgrade holding the lock wrote that marker itself: hands off.
        {
            let _running = state.upgrade_lock.lock();
            assert!(!state.recover_interrupted_upgrade());
            assert!(state.tool_manager.upgrade_interrupted());
        }

        assert!(state.recover_interrupted_upgrade());
        assert!(!state.tool_manager.upgrade_interrupted());
        assert!(matches!(
            state.runtime_maintenance_plan_for_app_version(env!("CARGO_PKG_VERSION")),
            Some(super::RuntimeMaintenancePlan::Upgrade(_))
        ));
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn lifetime_token_milestones_include_firsts_and_repeating_tens() {
        assert_eq!(
            lifetime_token_milestones_crossed(0, 5_000_000),
            vec![100_000, 1_000_000, 5_000_000]
        );
        assert_eq!(
            lifetime_token_milestones_crossed(9_500_000, 21_000_000),
            vec![10_000_000, 20_000_000]
        );
        assert_eq!(lifetime_token_milestones_crossed(0, 150_000), vec![100_000]);
    }

    #[test]
    #[serial_test::serial]
    fn dashboard_read_path_preserves_pending_milestones_for_analytics() {
        // Regression guard: `state.dashboard()` (tray updater, bootstrap
        // finalize, account activation) must not advance the milestone
        // high-water mark. Only `dashboard_with_pending_milestones()` — the
        // path that fires the pricing report and in-app
        // notification — may consume crossings. A prior refactor drained on
        // every call, so the tray updater's 5s heartbeat silently ate crossings.
        let base_dir = temp_test_dir("headroom-milestone-preservation");
        let state = AppState::new_in(base_dir.clone()).expect("app state");

        // savings_history backfills the daily buckets the lifetime total (and
        // hence milestones) is derived from; a cumulative 1.5M crosses 100k+1M.
        let stats = HeadroomDashboardStats {
            output_shaper_active: None,
            reread_tokens: None,
            reread_compressed_tokens: None,
            ccr_retrievals: None,
            learner_progress: None,
            output_reduction: None,
            tool_schema_tokens_saved: None,
            session_sent_is_forwarded: false,
            session_requests: Some(1),
            session_estimated_savings_usd: Some(1.0),
            session_estimated_tokens_saved: Some(1_500_000),
            session_savings_pct: Some(50.0),
            session_actual_cost_usd: Some(0.5),
            session_total_tokens_sent: Some(1_500_000),
            savings_history: vec![
                history_point_at(2026, 3, 20, 11, 0),
                history_point_at(2026, 3, 20, 12, 1_500_000),
            ],
        };
        *state.cached_headroom_stats.lock() = Some((
            Some(stats),
            std::time::Instant::now(),
            Duration::from_secs(12),
        ));
        // Pin the history cache to a fresh miss so build_dashboard doesn't try
        // to fetch native rollups over the network during the test.
        *state.cached_headroom_history.lock() =
            Some((None, std::time::Instant::now(), Duration::from_secs(30)));

        // Read-only path observes (building buckets) but must not surface or
        // consume milestones.
        let _ = state.dashboard();

        let (_, drained) = state.dashboard_with_pending_milestones();
        assert_eq!(
            drained.token,
            vec![100_000, 1_000_000],
            "drain path must surface milestones for the accrued lifetime total"
        );

        let (_, drained_again) = state.dashboard_with_pending_milestones();
        assert!(
            drained_again.token.is_empty(),
            "second drain finds nothing: milestones fire exactly once"
        );

        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn session_counters_follow_headroom_stats() {
        let mut tracker = make_tracker();

        let first = tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(10),
                session_estimated_savings_usd: Some(1.2),
                session_estimated_tokens_saved: Some(1_200),
                session_savings_pct: Some(24.0),
                session_actual_cost_usd: Some(3.8),
                session_total_tokens_sent: Some(3_800),
                savings_history: Vec::new(),
            })
            .expect("first snapshot");
        assert_eq!(first.session_requests, 10);
        assert_eq!(first.session_estimated_tokens_saved, 1_200);
        assert!((first.session_estimated_savings_usd - 1.2).abs() < 1e-9);
        assert!((first.session_savings_pct - 24.0).abs() < 1e-9);
        assert_eq!(first.lifetime_requests, 10);

        let second = tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(12),
                session_estimated_savings_usd: Some(1.5),
                session_estimated_tokens_saved: Some(1_500),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(4.5),
                session_total_tokens_sent: Some(4_500),
                savings_history: Vec::new(),
            })
            .expect("second snapshot");
        assert_eq!(second.session_requests, 12);
        assert_eq!(second.session_estimated_tokens_saved, 1_500);
        assert!((second.session_estimated_savings_usd - 1.5).abs() < 1e-9);
        assert_eq!(second.lifetime_requests, 12);
    }

    #[test]
    fn new_session_resets_live_session_and_keeps_lifetime() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(10),
                session_estimated_savings_usd: Some(1.0),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(20.0),
                session_actual_cost_usd: Some(4.0),
                session_total_tokens_sent: Some(4_000),
                savings_history: Vec::new(),
            })
            .expect("initial session");

        let reset = tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(2),
                session_estimated_savings_usd: Some(0.2),
                session_estimated_tokens_saved: Some(200),
                session_savings_pct: Some(18.0),
                session_actual_cost_usd: Some(0.9),
                session_total_tokens_sent: Some(900),
                savings_history: Vec::new(),
            })
            .expect("reset snapshot");
        assert_eq!(reset.session_requests, 2);
        assert_eq!(reset.session_estimated_tokens_saved, 200);
        assert!((reset.session_estimated_savings_usd - 0.2).abs() < 1e-9);
        assert_eq!(reset.lifetime_requests, 12);
    }

    #[test]
    fn first_observation_backfills_daily_history_from_headroom() {
        let mut tracker = make_tracker();
        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(4),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 11, 0),
                    history_point_at(2026, 3, 20, 12, 400),
                    history_point_at(2026, 3, 21, 12, 1_000),
                ],
            })
            .expect("snapshot");

        let daily = tracker.daily_savings();
        let expected_days = [
            Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0)
                .single()
                .expect("day one")
                .with_timezone(&Local)
                .format("%Y-%m-%d")
                .to_string(),
            Utc.with_ymd_and_hms(2026, 3, 21, 12, 0, 0)
                .single()
                .expect("day two")
                .with_timezone(&Local)
                .format("%Y-%m-%d")
                .to_string(),
        ];
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].date, expected_days[0]);
        assert_eq!(daily[0].estimated_tokens_saved, 400);
        assert_eq!(daily[0].total_tokens_sent, 1_200);
        assert_eq!(daily[1].date, expected_days[1]);
        assert_eq!(daily[1].estimated_tokens_saved, 600);
        assert_eq!(daily[1].total_tokens_sent, 1_800);
        assert!(
            (daily[0].estimated_savings_usd + daily[1].estimated_savings_usd - 0.5).abs() < 1e-9
        );
        assert!((daily[0].actual_cost_usd - 0.12).abs() < 1e-9);
        assert!((daily[1].actual_cost_usd - 0.18).abs() < 1e-9);
    }

    #[test]
    fn first_observation_backfills_hourly_history_for_today() {
        let mut tracker = make_tracker();
        let today = Local::now().date_naive();

        // Pick three local-time hours today and convert to UTC components for
        // history_point_at. Feeding the local date directly into UTC builders
        // breaks in any TZ where local-hour-N maps to a different UTC date.
        let to_utc_components = |local_hour: u32| -> (i32, u32, u32, u32) {
            let utc = Local
                .with_ymd_and_hms(today.year(), today.month(), today.day(), local_hour, 0, 0)
                .single()
                .expect("unambiguous local time")
                .with_timezone(&Utc);
            (utc.year(), utc.month(), utc.day(), utc.hour())
        };
        let (y0, m0, d0, h0) = to_utc_components(8);
        let (y1, m1, d1, h1) = to_utc_components(9);
        let (y2, m2, d2, h2) = to_utc_components(15);

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(4),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(y0, m0, d0, h0, 0),
                    history_point_at(y1, m1, d1, h1, 400),
                    history_point_at(y2, m2, d2, h2, 1_000),
                ],
            })
            .expect("snapshot");

        let today_key = today.format("%Y-%m-%d").to_string();
        let hourly = tracker
            .hourly_savings()
            .into_iter()
            .filter(|point| point.hour.starts_with(&format!("{today_key}T")))
            .collect::<Vec<_>>();
        let expected_first_hour = format!("{today_key}T09:00");
        let expected_second_hour = format!("{today_key}T15:00");
        assert_eq!(hourly.len(), 2);
        assert_eq!(hourly[0].hour, expected_first_hour);
        assert_eq!(hourly[0].estimated_tokens_saved, 400);
        assert_eq!(hourly[1].hour, expected_second_hour);
        assert_eq!(hourly[1].estimated_tokens_saved, 600);
        assert_eq!(hourly[0].total_tokens_sent, 1_200);
        assert_eq!(hourly[1].total_tokens_sent, 1_800);
    }

    #[test]
    fn claude_project_scan_dedupes_repeated_session_files() {
        let test_dir = temp_test_dir("headroom-project-scan");
        fs::create_dir_all(&test_dir).expect("create temp dir");
        let session_file = test_dir.join("session.jsonl");
        fs::write(&session_file, "{\"cwd\":\"/tmp/project\"}\n").expect("write session file");

        let mut scan = ClaudeProjectScan::default();
        scan.add_session_files(vec![session_file.clone(), session_file]);

        assert_eq!(scan.session_files.len(), 1);

        fs::remove_dir_all(&test_dir).expect("remove temp dir");
    }

    #[cfg(unix)]
    #[test]
    fn claude_project_scan_dedupes_symlinked_session_files() {
        use std::os::unix::fs::symlink;

        let test_dir = temp_test_dir("headroom-project-scan-symlink");
        fs::create_dir_all(&test_dir).expect("create temp dir");
        let real_dir = test_dir.join("real");
        let alias_dir = test_dir.join("alias");
        fs::create_dir_all(&real_dir).expect("create real dir");
        symlink(&real_dir, &alias_dir).expect("create alias symlink");

        let real_file = real_dir.join("session.jsonl");
        let alias_file = alias_dir.join("session.jsonl");
        fs::write(&real_file, "{\"cwd\":\"/tmp/project\"}\n").expect("write session file");

        let mut scan = ClaudeProjectScan::default();
        scan.add_session_files(vec![real_file, alias_file]);

        assert_eq!(scan.session_files.len(), 1);

        fs::remove_dir_all(&test_dir).expect("remove temp dir");
    }

    #[test]
    fn parse_headroom_stats_uses_compression_scoped_savings_fields() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "persistent_savings": {
                    "lifetime": {
                        "tokens_saved": 2400,
                        "compression_savings_usd": 0.84
                    }
                },
                "requests": { "total": 5 },
                "tokens": {
                    "saved": 1200,
                    "total_after_compression": 3600
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "savings_usd": 9.99,
                    "net_savings_usd": 8.88,
                    "actual_cost_usd": 1.23
                },
                "savings_history": [
                    ["2026-03-21T10:00:00Z", 1200]
                ]
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_requests, Some(5));
        assert_eq!(parsed.session_estimated_tokens_saved, Some(1_200));
        assert_eq!(parsed.session_estimated_savings_usd, Some(0.42));
        assert_eq!(parsed.session_actual_cost_usd, Some(1.23));
        assert_eq!(parsed.session_total_tokens_sent, Some(3_600));
        assert_eq!(parsed.savings_history.len(), 1);
        // No traffic_learner block in this payload (older backend shape).
        assert!(parsed.learner_progress.is_none());
    }

    #[test]
    fn codex_new_input_correction_is_pinned() {
        // TransformationFeedEvent::new_input (models.rs) counts an OpenAI row's
        // write once when it equals the uncached input (inferred) and sums a
        // reported one, disjoint since #4237 (0.42.0). The feed carries no
        // cache_inferred flag; /stats `prefix_cache.totals` drops inferred
        // writes natively since #4285 (0.42.0), so it is summed raw. Rechecked
        // for 0.45.0: no feed write change (#4814 only re-indents a usage read).
        // Recheck both on the bump.
        assert_eq!(crate::tool_manager::HEADROOM_PINNED_VERSION, "0.45.0");
    }

    /// The /stats contract, in one place: every primary JSON path this app
    /// consumes from the backend, each carrying a distinct sentinel. Run this
    /// against the diff of `savings_tracker.py` / `prometheus_metrics.py` /
    /// `server.py` before any wheel bump -- when upstream moves or re-defines
    /// a field (0.36.0 silently widened `compression_savings_usd` to include
    /// tool-schema dollars), this is the test that should force the
    /// conversation. A failing assertion here means the bump changes what
    /// users' savings numbers mean, not just how they are produced.
    #[test]
    fn stats_contract_pins_every_consumed_path() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 41 },
                "tokens": { "saved": 1200, "input": 34000 },
                "cost": { "compression_savings_usd": 3.25, "total_input_cost_usd": 7.5 },
                "prefix_cache": {
                    "totals": { "cache_write_tokens": 900, "uncached_input_tokens": 100 }
                },
                "compression_savings_history": [
                    { "timestamp": "2026-08-21T09:00:00Z", "total_tokens_saved": 700 },
                    { "timestamp": "2026-08-21T10:00:00Z", "total_tokens_saved": 1200 }
                ],
                "summary": { "compression": { "tool_schema_tokens_saved": 777 } },
                "savings": {
                    "by_layer": {
                        "output_shaping": {
                            "available": true,
                            "method": "holdout",
                            "reduction_percent": 12.5,
                            "ci_low_percent": 10.0,
                            "ci_high_percent": 15.0,
                            "requests": 9,
                            "tokens_saved": 4321,
                            "baseline_tokens": 34568
                        },
                        "tool_search": { "tokens_saved": 555 }
                    }
                },
                "traffic_learner": {
                    "requests_processed": 40,
                    "patterns_extracted": 7,
                    "patterns_saved": 1,
                    "pending_patterns": 3,
                    "min_evidence": 5,
                    "history_size": 12
                },
                "waste_signals": { "reread": 91000, "reread_compressed": 4500 },
                "compression": { "ccr_retrievals": 6 },
                "rollout": {
                    "features": [
                        {
                            "name": "proxy_output_shaper",
                            "enabled": false,
                            "decision": "blocked_by_channel"
                        }
                    ]
                }
            }"#,
        )
        .expect("contract fixture must parse");

        assert_eq!(parsed.session_requests, Some(41));
        assert_eq!(parsed.session_estimated_tokens_saved, Some(1200));
        assert_eq!(parsed.session_estimated_savings_usd, Some(3.25));
        assert_eq!(parsed.session_actual_cost_usd, Some(7.5));
        // New-input denominator: cache_write + uncached (1000), never
        // tokens.input -- re-sent cached prefix must not dilute the ratio.
        assert_eq!(parsed.session_total_tokens_sent, Some(1000));
        let pct = parsed.session_savings_pct.expect("pct derived");
        // Compression-only numerator: all-layers saved (1200) minus the
        // tool-schema cumulative (777), over itself plus new input (1000).
        assert!((pct - 423.0 / 1423.0 * 100.0).abs() < 1e-9, "{pct}");

        assert_eq!(parsed.savings_history.len(), 2);
        assert_eq!(parsed.savings_history[0].total_tokens_saved, 700);
        assert_eq!(parsed.savings_history[1].total_tokens_saved, 1200);

        // summary.compression is the process-cumulative counter and must win
        // over the windowed by_layer figure (555).
        assert_eq!(parsed.tool_schema_tokens_saved, Some(777));

        let output = parsed.output_reduction.expect("output layer parsed");
        assert_eq!(output.method, "holdout");
        assert!((output.reduction_percent - 12.5).abs() < 1e-9);
        assert_eq!(output.tokens_saved, 4321);
        assert_eq!(output.baseline_tokens, 34568);

        let learner = parsed.learner_progress.expect("learner parsed");
        assert_eq!(learner.pending_patterns, 3);

        // The rollout block decides whether the shaper's reduction is a live
        // claim; blocked_by_channel must parse as an explicit false.
        assert_eq!(parsed.output_shaper_active, Some(false));

        // Retrieval-churn gauges ride the savings report to the server.
        assert_eq!(parsed.reread_tokens, Some(91000));
        assert_eq!(parsed.reread_compressed_tokens, Some(4500));
        assert_eq!(parsed.ccr_retrievals, Some(6));

        // Fallback contract: without the cumulative counter, the windowed
        // by_layer figure is still accepted for shape.
        let fallback = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 1 },
                "savings": { "by_layer": { "tool_search": { "tokens_saved": 555 } } }
            }"#,
        )
        .expect("fallback fixture must parse");
        assert_eq!(fallback.tool_schema_tokens_saved, Some(555));
        // No rollout block (older wheel) => unknown, and the report gate must
        // stay open rather than mislabel the layer inactive.
        assert_eq!(fallback.output_shaper_active, None);
        // 0.38.0 emits the layer as available-but-inactive on a shaper-off
        // deployment; that must not parse as a 0% estimate.
        let inactive = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 1 },
                "savings": { "by_layer": { "output_shaping": {
                    "available": true, "active": false, "method": "inactive",
                    "reduction_percent": 0.0, "requests": 0
                } } }
            }"#,
        )
        .expect("inactive fixture must parse");
        assert!(inactive.output_reduction.is_none());
    }

    #[test]
    fn parse_learner_progress_reads_traffic_learner_block() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "traffic_learner": {
                    "requests_processed": 40,
                    "patterns_extracted": 7,
                    "patterns_saved": 1,
                    "pending_patterns": 3,
                    "min_evidence": 5,
                    "history_size": 12
                }
            }"#,
        )
        .expect("parsed stats");

        let learner = parsed.learner_progress.expect("learner block parsed");
        assert_eq!(learner.pending_patterns, 3);
        assert_eq!(learner.min_evidence, 5);
        assert_eq!(learner.patterns_saved, 1);

        // Learning disabled: backend reports null, which must parse to None
        // (not a zeroed struct implying "alive with nothing pending").
        let disabled = parse_headroom_stats_from_json(
            r#"{ "requests": { "total": 5 }, "traffic_learner": null }"#,
        )
        .expect("parsed stats");
        assert!(disabled.learner_progress.is_none());
    }

    #[test]
    fn parse_output_reduction_reads_available_estimate_from_by_layer() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": { "saved": 1200 },
                "savings": {
                    "by_layer": {
                        "output_shaping": {
                            "available": true,
                            "method": "estimated",
                            "reduction_percent": 18.4,
                            "ci_low_percent": 9.1,
                            "ci_high_percent": 27.7,
                            "requests": 340
                        }
                    }
                }
            }"#,
        )
        .expect("parsed stats");

        let reduction = parsed.output_reduction.expect("output reduction present");
        assert_eq!(reduction.method, "estimated");
        assert_eq!(reduction.reduction_percent, 18.4);
        assert_eq!(reduction.ci_low_percent, 9.1);
        assert_eq!(reduction.ci_high_percent, 27.7);
        assert_eq!(reduction.requests, 340);
    }

    #[test]
    fn parse_output_reduction_is_none_when_unavailable() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": { "saved": 1200 },
                "savings": {
                    "by_layer": {
                        "output_shaping": { "available": false }
                    }
                }
            }"#,
        )
        .expect("parsed stats");
        assert!(parsed.output_reduction.is_none());
    }

    #[test]
    fn parse_output_reduction_hides_out_of_range_estimate() {
        // Fresh install: baseline barely seeded, synthetic control blows up
        // negative. Must hide rather than render "Output −-6,130.7%".
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": { "saved": 1200 },
                "savings": {
                    "by_layer": {
                        "output_shaping": {
                            "available": true,
                            "method": "estimated",
                            "reduction_percent": -6130.7,
                            "ci_low_percent": -8000.0,
                            "ci_high_percent": -4000.0,
                            "requests": 3
                        }
                    }
                }
            }"#,
        )
        .expect("parsed stats");
        assert!(parsed.output_reduction.is_none());
    }

    /// RUST-K3: Claude Code's live `headroom mcp serve` (headroom.exe over the
    /// venv python launcher) must not start PowerShell for an orphans-only
    /// sweep; an orphan, an own child on the way out, or any venv process for
    /// the venv-lock sweep must.
    #[test]
    fn the_windows_sweep_starts_powershell_only_for_a_candidate() {
        use super::{windows_sweep_candidates, SweepParents};
        let runtime = r"C:\Users\a\AppData\Local\Headroom\headroom\runtime";
        let venv = format!(r"{runtime}\venv");
        let headroom = format!(r"{venv}\Scripts\headroom.exe");
        let python = format!(r"{venv}\Scripts\python.exe");
        let base = format!(r"{runtime}\python\python.exe");
        let me = 100;
        // explorer 40 -> this app; explorer -> claude 50 -> headroom.exe 60
        // -> venv python launcher 61 -> base python 62.
        let mut table = vec![
            (4, 0),
            (40, 4),
            (me, 40),
            (50, 40),
            (60, 50),
            (61, 60),
            (62, 61),
        ];
        let image = |pid: u32| match pid {
            60 | 70 | 80 => Some(headroom.to_uppercase()),
            61 => Some(python.clone()),
            62 | 90 => Some(base.clone()),
            91 => Some(r"D:\Headroom\headroom\runtime\python\python.exe".to_string()),
            999 => None,
            _ => Some(r"C:\Windows\explorer.exe".to_string()),
        };
        let orphans = |own_children| SweepParents::Orphans { own_children };
        let dirs = |exe: &str| vec![exe.to_string(), runtime.to_string()];
        let hit = |table: &[(u32, u32)], exe: &str, parents| {
            !windows_sweep_candidates(table, &dirs(exe), me, parents, image).is_empty()
        };

        assert!(!hit(&table, &headroom, orphans(true)));
        assert!(!hit(&table, &python, orphans(true)));
        assert!(!hit(&table, &venv, orphans(false)));
        assert!(hit(&table, &venv, SweepParents::Any));

        // Parent 7 is gone: an orphan, matched case-insensitively.
        table.push((70, 7));
        assert!(hit(&table, &headroom, orphans(false)));
        table.pop();

        table.push((80, me));
        assert!(hit(&table, &headroom, orphans(true)));
        assert!(!hit(&table, &headroom, orphans(false)));
        table.pop();

        // The launcher died and left its base-python child: the script names
        // it by CommandLine only, so the pattern's exe alone must not decide.
        table.push((90, 7));
        assert!(hit(&table, &headroom, orphans(false)));
        table.pop();

        // A runtime behind a junction reads back by its real path.
        table.push((91, 7));
        assert!(!hit(&table, &headroom, orphans(false)));
        let real = vec![
            headroom.clone(),
            runtime.to_string(),
            r"D:\Headroom\headroom\runtime".to_string(),
        ];
        assert!(!windows_sweep_candidates(&table, &real, me, orphans(false), image).is_empty());
        table.pop();

        // An orphan whose image cannot be read never counts.
        table.push((999, 7));
        assert!(!hit(&table, &headroom, orphans(true)));
    }

    /// RUST-K3 on 0.9.40: a candidate is decided natively with the script's
    /// own match, so PowerShell starts only for an unreadable command line.
    #[test]
    fn the_windows_sweep_matches_a_candidate_like_its_script() {
        use super::windows_sweep_matches;
        let venv = r"C:\Users\a\AppData\Local\Headroom\headroom\runtime\venv";
        let headroom = format!(r"{venv}\Scripts\headroom.exe");
        let python = format!(r"{venv}\Scripts\python.exe");
        let base = r"C:\Users\a\AppData\Local\Headroom\headroom\runtime\python\python.exe";
        let line = |text: &str| {
            let text = text.to_string();
            move || Some(text)
        };
        let proxy = format!("\"{python}\" -m headroom.proxy.server --port 6768");
        // The backend and its base-python child, named by command line.
        assert_eq!(
            windows_sweep_matches(&python, line(&proxy), &python, "-m headroom.proxy.server"),
            Some(true)
        );
        assert_eq!(
            windows_sweep_matches(base, line(&proxy), &python, "-M HEADROOM.PROXY.SERVER"),
            Some(true)
        );
        // An MCP server is no proxy.
        let mcp = format!("\"{headroom}\" mcp serve");
        assert_eq!(
            windows_sweep_matches(&headroom, line(&mcp), &headroom, "proxy --port"),
            Some(false)
        );
        // The venv sweep: the image decides without reading the command line.
        assert_eq!(
            windows_sweep_matches(&headroom.to_uppercase(), || panic!(), venv, ""),
            Some(true)
        );
        assert_eq!(
            windows_sweep_matches(base, line(&proxy), venv, ""),
            Some(true)
        );
        assert_eq!(
            windows_sweep_matches(base, line("python.exe -c pass"), venv, ""),
            Some(false)
        );
        // Unreadable command line: leave it to the script.
        assert_eq!(
            windows_sweep_matches(base, || None, &python, "-m headroom.proxy.server"),
            None
        );
    }

    /// RUST-6F/RUST-6G, second wave: the sweep worked, but powershell exited 1
    /// because a `Stop-Process` in the pipeline failed (the pid was already
    /// gone -- we had just asked the proxy to stop), and `-ErrorAction
    /// SilentlyContinue` hides the message without clearing `$?`. The script
    /// must state its own verdict so a successful sweep cannot be read as a
    /// failure, while a genuinely broken enumeration still is one.
    #[test]
    fn the_windows_sweep_script_reports_its_own_verdict() {
        use super::{windows_process_sweep_script, PS_SWEEP_ENUMERATION_FAILED};
        let script = windows_process_sweep_script(
            std::path::Path::new(r"C:\Users\a\venv\Scripts\headroom.exe"),
            "proxy --port",
            4242,
            super::SweepParents::Orphans { own_children: true },
        );

        assert!(
            script.trim_end().ends_with("exit 0"),
            "a sweep that ran must not inherit powershell's $?-derived exit code: {script}"
        );
        assert!(
            script.contains(&format!("catch {{ exit {PS_SWEEP_ENUMERATION_FAILED} }}")),
            "a failed enumeration must stay distinguishable: {script}"
        );
        assert!(
            script.contains("-ErrorAction Stop"),
            "without this the catch never fires and every failure looks clean: {script}"
        );
        // The self-kill guard this script already depended on (first RUST-6F
        // wave) must survive the rewrite.
        assert!(
            script.contains("$_.ProcessId -ne $PID"),
            "lost the self-kill guard: {script}"
        );
        // Stop-Process stays best-effort: one unkillable pid must not abort
        // the sweep for the rest.
        assert!(
            script.contains("Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue"),
            "the kill must stay best-effort: {script}"
        );

        // The script is built from a `\`-continued literal, which strips the
        // newline AND the next line's indentation -- so a trailing space on the
        // wrong side of the backslash silently glues two tokens together
        // ("$PID-and"). This only ever runs on Windows, so a slip here is
        // invisible until a user hits it.
        assert!(
            !script.contains('\n'),
            "the script must stay a single -Command line: {script}"
        );
        for token in [
            " | Where-Object ",
            " | ForEach-Object ",
            " -and $_.CommandLine ",
        ] {
            assert!(
                script.contains(token),
                "tokens got glued together around {token:?}: {script}"
            );
        }
        assert_eq!(
            script.matches('{').count(),
            script.matches('}').count(),
            "unbalanced braces: {script}"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn every_windows_sweep_script_runs_in_real_powershell() {
        // String assertions cannot catch a PowerShell parse error: rc10 shipped
        // a fallback `try` without its `catch`, so the whole venv-lock sweep
        // failed to parse and never killed a holder. Run each shape for real
        // against an exe nothing is running from; exit 0 means it parsed and
        // the query ran.
        let exe = std::path::Path::new(r"C:\headroom-sweep-test\none\headroom.exe");
        for (args, parents) in [
            ("", super::SweepParents::Any),
            ("proxy --port", super::SweepParents::Any),
            ("", super::SweepParents::Orphans { own_children: true }),
            (
                "proxy --port",
                super::SweepParents::Orphans {
                    own_children: false,
                },
            ),
        ] {
            let script =
                super::windows_process_sweep_script(exe, args, std::process::id(), parents);
            for (label, prefix) in [
                ("wmi", ""),
                // Nothing runs from the exe: the prefilter exits before WMI.
                ("no-wmi", "function Get-CimInstance { throw 'broken' }; "),
                // A process does: the CIM query runs, then the fallback path.
                (
                    "no-wmi-candidate",
                    r"function Get-CimInstance { throw 'broken' }; function Get-Process { [pscustomobject]@{ Id = 1; Path = 'C:\headroom-sweep-test\none\headroom.exe' } }; ",
                ),
                (
                    "no-wmi-no-get-process",
                    "function Get-CimInstance { throw 'broken' }; function Get-Process { throw 'broken' }; ",
                ),
            ] {
                let output = crate::proc::command("powershell")
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(format!("{prefix}{script}"))
                    .output()
                    .expect("run powershell");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(!stderr.contains("ParserError"), "{label} {args:?}: {stderr}\n{script}");
                let fallback = matches!(parents, super::SweepParents::Any) && args.is_empty();
                let want = match label {
                    "wmi" | "no-wmi" => 0,
                    "no-wmi-candidate" if fallback => 0,
                    _ => super::PS_SWEEP_ENUMERATION_FAILED,
                };
                assert_eq!(output.status.code(), Some(want), "{label} {args:?}: {stderr}\n{script}");
            }
        }
    }

    /// RUST-CD: `Stop-Process` on a sibling instance's (or sibling thread's)
    /// in-flight backend is the 0xffffffff-after-banner failure. The script
    /// must carry the parent rule, and must drop our own children when the
    /// caller does not hold the lifecycle lock.
    #[test]
    fn the_windows_sweep_script_filters_on_parent() {
        use super::windows_process_sweep_script;
        let exe = std::path::Path::new(r"C:\Users\a\venv\Scripts\headroom.exe");
        let held = windows_process_sweep_script(
            exe,
            "proxy --port",
            4242,
            super::SweepParents::Orphans { own_children: true },
        );
        assert!(
            held.starts_with("$me = 4242; $hit = $true; try {"),
            "{held}"
        );
        // RUST-K3: nothing running from the exe skips the CIM query.
        assert!(
            held.contains(
                r"-and $_.Path -like '*C:\Users\a\venv\Scripts\headroom.exe*' }) } catch { }; if (-not $hit) { exit 0 }; try { Get-CimInstance"
            ),
            "{held}"
        );
        assert!(held.contains("$_.ProcessId -ne $me"), "{held}");
        assert!(
            held.contains("($_.ParentProcessId -eq $me -and $true)"),
            "{held}"
        );
        assert!(
            held.contains(
                "-not (Get-Process -Id $_.ParentProcessId -ErrorAction SilentlyContinue)"
            ),
            "orphans (dead parent) must still be reaped: {held}"
        );
        let unheld = windows_process_sweep_script(
            exe,
            "proxy --port",
            4242,
            super::SweepParents::Orphans {
                own_children: false,
            },
        );
        assert!(
            unheld.contains("($_.ParentProcessId -eq $me -and $false)"),
            "{unheld}"
        );
        // RUST-HY: the venv-lock sweep drops the parent rule entirely.
        let any = windows_process_sweep_script(exe, "", 4242, super::SweepParents::Any);
        assert!(!any.contains("ParentProcessId -eq"), "{any}");
        assert!(!any.contains("Get-Process -Id $_.ParentProcessId"), "{any}");
        assert!(any.contains("-and $true }"), "{any}");
        // RUST-29: a holder launched by bare name off PATH shows the venv only
        // in its image path, and an empty args pattern adds no clause that a
        // hidden CommandLine would fail.
        assert!(
            any.contains(r"-or $_.ExecutablePath -like '*C:\Users\a\venv\Scripts\headroom.exe*')"),
            "{any}"
        );
        assert!(!any.contains("-like '**'"), "{any}");
        // RUST-6S: broken WMI must not blind the venv-lock sweep; it falls
        // back to Get-Process by image path, and only fails if that fails too.
        assert!(
            any.contains(&format!(
                "catch {{ try {{ Get-Process -ErrorAction Stop | Where-Object {{ $_.Id -ne $PID \
                 -and $_.Id -ne $me -and $_.Path -like '*C:\\Users\\a\\venv\\Scripts\\headroom.exe*' }} \
                 | ForEach-Object {{ '{{0}} 0' -f $_.Id; Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue }}; \
                 exit 0 }} catch {{ }} exit {} }}; exit 0",
                super::PS_SWEEP_ENUMERATION_FAILED
            )),
            "{any}"
        );
        assert_eq!(any.matches('{').count(), any.matches('}').count(), "{any}");
        // RUST-C7: every kill names its pid first, for `recent_app_kills`.
        assert!(
            held.contains(
                "ForEach-Object { '{0} {1}' -f $_.ProcessId, $_.ParentProcessId; Stop-Process"
            ),
            "{held}"
        );
        // Parent-checked sweeps keep refusing: Get-Process has no parent pid.
        assert!(!held.contains("Get-Process -ErrorAction Stop"), "{held}");
        assert!(
            held.contains("-and $_.CommandLine -like '*proxy --port*' -and ("),
            "{held}"
        );
        // reap_orphaned_venv_processes: empty args must still carry the orphan
        // rule, or the reap kills every MCP server a live client started.
        let reap = windows_process_sweep_script(
            exe,
            "",
            4242,
            super::SweepParents::Orphans {
                own_children: false,
            },
        );
        assert!(!reap.contains("CommandLine -like '**'"), "{reap}");
        assert!(
            reap.contains("*') -and (($_.ParentProcessId -eq $me -and $false)"),
            "{reap}"
        );
    }

    /// A `'` in a Windows username would close the single-quoted `-like`
    /// literal early, and `[`/`]` are wildcards to `-like`.
    #[test]
    fn the_windows_sweep_script_escapes_hostile_paths() {
        use super::windows_process_sweep_script;
        let script = windows_process_sweep_script(
            std::path::Path::new(r"C:\Users\O'Brien [dev]\venv\Scripts\headroom.exe"),
            "proxy --port",
            4242,
            super::SweepParents::Orphans { own_children: true },
        );
        assert!(script.contains("O''Brien"), "unescaped quote: {script}");
        assert!(script.contains("`[dev`]"), "unescaped wildcard: {script}");
        // Every `-like` literal must still be balanced after escaping.
        assert_eq!(
            script.matches('\'').count() % 2,
            0,
            "escaping left an unbalanced string literal: {script}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn stats_fetch_warn_is_throttled_within_the_window() {
        // The dashboard retries /stats every 12s and this warn bridges to
        // Sentry, so only the first failure in a window may speak.
        *STATS_FETCH_WARNED_AT.lock() = None;
        *STATS_FETCH_LAST_OK.lock() = None;
        // A repeat, so the lone-stall gate does not swallow the first call.
        *STATS_FETCH_LAST_FAILED_AT.lock() = Some(Instant::now());

        warn_stats_fetch_failed("timed out after 5s");
        let (first, streak) = (*STATS_FETCH_WARNED_AT.lock()).expect("first failure warns");
        assert_eq!(streak, 1);

        warn_stats_fetch_failed("timed out after 5s");
        assert_eq!(
            (*STATS_FETCH_WARNED_AT.lock()).expect("still stamped").0,
            first,
            "a repeat inside the window must not warn again"
        );

        // Instant has no epoch to subtract from on a freshly-booted machine.
        if let Some(stale) =
            Instant::now().checked_sub(STATS_FETCH_WARN_INTERVAL + Duration::from_secs(1))
        {
            *STATS_FETCH_WARNED_AT.lock() = Some((stale, 1));
            warn_stats_fetch_failed("timed out after 5s");
            let (at, streak) = (*STATS_FETCH_WARNED_AT.lock()).expect("re-stamped");
            assert!(
                at > stale,
                "a failure after the window elapsed must warn again"
            );
            assert_eq!(
                streak, 2,
                "the streak advances so the next window is longer"
            );

            // The window that just elapsed no longer clears the new one.
            *STATS_FETCH_WARNED_AT.lock() = Some((stale, 2));
            warn_stats_fetch_failed("timed out after 5s");
            assert_eq!(
                (*STATS_FETCH_WARNED_AT.lock()).expect("unchanged").0,
                stale,
                "a permanent cause must back off instead of warning every window"
            );
        }

        *STATS_FETCH_WARNED_AT.lock() = None;
    }

    #[test]
    #[serial_test::serial]
    fn a_lone_success_between_failures_does_not_reset_the_backoff() {
        // RUST-86: a starved backend flaps -- /stats times out only while the
        // proxy is busy -- so timeout/success/timeout was the common shape.
        // Clearing the streak on the FIRST success re-armed an immediate warn
        // every poll, so the streak never advanced past 1 and the 15m..6h
        // decay never applied: 97 events in 2 days from one host.
        *STATS_FETCH_WARNED_AT.lock() = None;
        *STATS_FETCH_RECOVERED_AT.lock() = None;
        *STATS_FETCH_LAST_OK.lock() = None;
        *STATS_FETCH_LAST_FAILED_AT.lock() = Some(Instant::now());

        warn_stats_fetch_failed("timed out after 15s");
        let (_, streak) = (*STATS_FETCH_WARNED_AT.lock()).expect("first failure warns");
        assert_eq!(streak, 1);

        // One good poll starts a recovery run but must NOT clear the streak.
        note_stats_fetch_success();
        let (stamped, streak) = (*STATS_FETCH_WARNED_AT.lock()).expect("streak survives");
        assert_eq!(streak, 1, "a lone success must not clear the backoff");
        assert!(
            (*STATS_FETCH_RECOVERED_AT.lock()).is_some(),
            "the success starts timing a recovery run"
        );

        // The next failure warns only when the window has elapsed, and it
        // breaks the recovery run.
        warn_stats_fetch_failed("timed out after 15s");
        assert_eq!(
            (*STATS_FETCH_WARNED_AT.lock()).expect("still stamped").0,
            stamped,
            "the flap must stay throttled, not warn again immediately"
        );
        assert!(
            (*STATS_FETCH_RECOVERED_AT.lock()).is_none(),
            "a failure restarts the recovery run"
        );

        // A run that spans the window is a real recovery: the streak clears
        // and the next outage is loud again.
        if let Some(stale) = Instant::now().checked_sub(STATS_FETCH_RECOVERY_WINDOW) {
            *STATS_FETCH_RECOVERED_AT.lock() = Some(stale);
            note_stats_fetch_success();
            assert!(
                (*STATS_FETCH_WARNED_AT.lock()).is_none(),
                "a sustained recovery clears the backoff"
            );

            warn_stats_fetch_failed("timed out after 15s");
            let (_, streak) = (*STATS_FETCH_WARNED_AT.lock()).expect("loud again");
            assert_eq!(streak, 1, "a healed-then-broken cause warns immediately");
        }

        *STATS_FETCH_WARNED_AT.lock() = None;
        *STATS_FETCH_RECOVERED_AT.lock() = None;
    }

    #[test]
    fn an_older_stats_payload_recorded_late_is_not_read_as_a_restart() {
        // The dashboard poll got the retained payload while the tray updater
        // fetched a newer one, and recorded after it: observe read the drop
        // as a backend restart and banked the whole session a second time.
        let base_dir = temp_test_dir("headroom-stats-out-of-order");
        let state = AppState::new_in(base_dir.clone()).expect("app state");
        let payload = |requests: usize, saved: u64| HeadroomDashboardStats {
            session_requests: Some(requests),
            session_estimated_savings_usd: Some(saved as f64 / 1_000.0),
            session_estimated_tokens_saved: Some(saved),
            session_total_tokens_sent: Some(saved * 4),
            ..HeadroomDashboardStats::default()
        };
        let older = Instant::now();
        let newer = older + Duration::from_secs(5);
        state.record_savings_snapshot(&payload(5, 500), older);
        let after_newer = state
            .record_savings_snapshot(&payload(10, 1_000), newer)
            .expect("newer payload observed")
            .0;
        assert!(
            state
                .record_savings_snapshot(&payload(5, 500), older)
                .is_none(),
            "a payload older than the last observed one is skipped"
        );
        let now = state.savings_tracker.lock().snapshot();
        assert_eq!(now.lifetime_requests, after_newer.lifetime_requests);
        assert_eq!(now.session_estimated_tokens_saved, 1_000);
        fs::remove_dir_all(base_dir).expect("remove temp dir");
    }

    #[test]
    fn runtime_status_callers_that_miss_together_share_one_readyz() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("addr").port();
        let probes = Arc::new(AtomicUsize::new(0));
        let seen = probes.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if String::from_utf8_lossy(&buf[..n]).starts_with("GET /readyz") {
                    seen.fetch_add(1, Ordering::SeqCst);
                    // Slow enough that the second caller arrives mid-probe.
                    std::thread::sleep(Duration::from_millis(300));
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
        });
        TEST_PROXY_PORT.with(|cell| cell.set(Some(port)));
        let state = Arc::new(AppState::new().expect("state"));
        *state.cached_runtime_status.lock() = None;
        let before = probes.load(Ordering::SeqCst);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (state, barrier) = (state.clone(), barrier.clone());
                std::thread::spawn(move || {
                    TEST_PROXY_PORT.with(|cell| cell.set(Some(port)));
                    barrier.wait();
                    state.runtime_status().proxy_reachable
                })
            })
            .collect();
        for caller in callers {
            assert!(
                caller.join().expect("caller"),
                "both callers see the probe's answer"
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst) - before, 1);
    }

    #[test]
    fn a_stats_poll_during_an_in_flight_fetch_does_not_start_another() {
        // RUST-86 on 0.9.26: the tray updater and the dashboard each started
        // a fetch during one slow rebuild, both timed out, and the second
        // read as a repeat stall.
        let state = AppState::new().expect("state");
        state
            .headroom_stats_fetch_in_flight
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(state.polled_headroom_stats().is_none());
        assert!(
            state.cached_headroom_stats.lock().is_none(),
            "a poll that did not fetch must not cache a miss"
        );
    }

    #[test]
    fn backend_tasks_summary_counts_qualnames_most_frequent_first() {
        let body = r#"[
            {"coro_qualname": "RequestResponseCycle.run_asgi"},
            {"coro_qualname": "trim_periodically"},
            {"coro_qualname": "RequestResponseCycle.run_asgi"},
            {"name": "no qualname"}
        ]"#;
        assert_eq!(
            super::summarize_backend_tasks(body),
            "RequestResponseCycle.run_asgi x2, trim_periodically x1"
        );
        assert_eq!(super::summarize_backend_tasks("not json"), "");
    }

    #[test]
    fn loop_stall_dump_reports_the_newest_dump_main_thread_first() {
        // faulthandler's real layout: header, one block per thread, the main
        // (serving) thread last.
        let dump = "Timeout (0:00:05)!\nThread 0x1 (most recent call first):\n  File \"a.py\", line 1 in old_blocker\n\n\
                    Timeout (0:00:05)!\nThread 0x2 (most recent call first):\n  File \"threading.py\", line 3 in wait\n\n\
                    Thread 0x3 (most recent call first):\n  File \"b.py\", line 4 in new_blocker\n  File \"cli.py\", line 9 in <module>\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop-stall.txt");
        std::fs::write(&path, dump).unwrap();
        let now = std::time::SystemTime::now();
        let (age, stacks) = super::recent_loop_stall(&path, now).expect("fresh dump");
        assert!(age < 5);
        assert!(stacks.starts_with("Thread 0x3"), "{stacks}");
        assert!(stacks.contains("new_blocker") && stacks.contains("in wait"));
        assert!(!stacks.contains("old_blocker"));
        assert!(super::recent_loop_stall(&path, now + Duration::from_secs(300)).is_none());
        assert!(super::recent_loop_stall(&dir.path().join("missing.txt"), now).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn a_lone_stats_stall_stays_local_and_its_repeat_reports() {
        assert!(lone_stats_stall("timeout", None));
        assert!(lone_stats_stall(
            "timeout",
            Some(STATS_FETCH_RECOVERY_WINDOW)
        ));
        assert!(!lone_stats_stall("timeout", Some(Duration::from_secs(27))));
        // Only timeouts: a 500 or 404 is a fault on its first occurrence.
        assert!(!lone_stats_stall("http-500", None));

        *STATS_FETCH_WARNED_AT.lock() = None;
        *STATS_FETCH_LAST_FAILED_AT.lock() = None;
        warn_stats_fetch_failed("timed out after 15s");
        assert!(
            (*STATS_FETCH_WARNED_AT.lock()).is_none(),
            "a lone stall must not report or arm the backoff"
        );
        warn_stats_fetch_failed("timed out after 15s");
        assert!(
            (*STATS_FETCH_WARNED_AT.lock()).is_some(),
            "a repeat inside the recovery window reports"
        );

        *STATS_FETCH_WARNED_AT.lock() = None;
        *STATS_FETCH_RECOVERED_AT.lock() = None;
    }

    #[test]
    fn stats_miss_serves_the_last_good_payload_and_stops_hammering_the_backend() {
        // RUST-86: a /stats rebuild that outruns its 15s timeout used to blank
        // the dashboard layers AND get re-probed every 12s, so a 15s blocking
        // request was in flight nearly all the time against the very backend
        // that was already starved.
        let state = AppState::new().expect("state");
        let good = HeadroomDashboardStats {
            output_shaper_active: None,
            tool_schema_tokens_saved: Some(4_242),
            ..HeadroomDashboardStats::default()
        };
        *state.last_good_headroom_stats.lock() = Some((good.clone(), Instant::now()));
        // A failed poll, cached as a miss.
        *state.cached_headroom_stats.lock() = Some((None, Instant::now(), Duration::from_secs(60)));

        let (served, _) = state
            .cached_headroom_stats()
            .expect("the retained payload covers a transient failure");
        assert_eq!(served.tool_schema_tokens_saved, Some(4_242));

        // The miss is still cached: no fetch was attempted, so the 15s probe
        // is not re-armed on the next dashboard poll.
        let (cached, _, _) = (*state.cached_headroom_stats.lock())
            .clone()
            .expect("miss stays cached");
        assert!(
            cached.is_none(),
            "serving a retained payload must not \
             overwrite the miss and reset the backoff"
        );

        // Past the retention window the layers go absent rather than being
        // presented as live forever.
        let stale = Instant::now()
            .checked_sub(AppState::HEADROOM_STATS_RETAIN_LAST_GOOD + Duration::from_secs(1));
        if let Some(stale) = stale {
            *state.last_good_headroom_stats.lock() = Some((good, stale));
            assert!(
                state.cached_headroom_stats().is_none(),
                "a retained payload must expire"
            );
        }
    }

    /// A local port with nothing listening, so every probe is refused at once.
    fn dead_local_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("bind ephemeral")
            .port()
    }

    #[test]
    fn a_stats_miss_before_the_proxy_is_up_is_retried_on_the_next_poll() {
        // Cold start: the first dashboard build lands before /readyz answers.
        // That miss was held the 60s meant for a /stats request that was sent
        // and timed out, so the /stats-only fields stayed blank for up to a
        // minute after the backend was serving.
        TEST_PROXY_PORT.with(|port| port.set(Some(dead_local_port())));
        let state = AppState::new().expect("state");
        assert!(state.polled_headroom_stats().is_none());
        {
            let mut cache = state.cached_headroom_stats.lock();
            let entry = cache.as_mut().expect("the unreachable miss is cached");
            // One dashboard poll interval later.
            entry.1 = Instant::now()
                .checked_sub(Duration::from_secs(5))
                .expect("uptime");
        }
        assert!(state.polled_headroom_stats().is_none());
        let age = state
            .cached_headroom_stats
            .lock()
            .as_ref()
            .expect("cached")
            .1
            .elapsed();
        assert!(
            age < Duration::from_secs(5),
            "a proxy-not-up miss must re-probe on the next poll, not wait out 60s"
        );
    }

    #[test]
    fn savings_history_waits_out_a_slow_backend_build() {
        // /stats-history builds on the backend's event loop and takes 0.5-1.9s
        // under ordinary traffic. A 500ms client timeout failed every such
        // fetch, so the chart never hydrated and each retry re-ran the build.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("addr").port();
        // The readyz probe, then the history fetch.
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.expect("accept");
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if String::from_utf8_lossy(&buf[..n]).starts_with("GET /stats-history") {
                    std::thread::sleep(Duration::from_secs(1));
                }
                let body = r#"{"lifetime":{"compression_savings_usd":1.5}}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        TEST_PROXY_PORT.with(|cell| cell.set(Some(port)));
        let state = AppState::new().expect("state");
        assert!(
            state.cached_headroom_history().is_some(),
            "a 1s /stats-history build must land, not time out"
        );
        server.join().expect("mock server");
    }

    #[test]
    fn stats_are_read_from_the_backend_not_through_the_intercept() {
        // RUST-86/RUST-CM: the read through 6767 timed out or reset while the
        // backend answered the same /stats directly in milliseconds. The
        // intercept stand-in answers /readyz (the front-door gate) and fails
        // anything else; the backend stand-in serves /stats and /metrics.
        use std::io::{Read, Write};
        fn serve(listener: std::net::TcpListener, answer: fn(&str) -> &'static str) {
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let (status, body) = match answer(&String::from_utf8_lossy(&buf[..n])) {
                        "" => ("500 Internal Server Error", ""),
                        body => ("200 OK", body),
                    };
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
            });
        }
        let intercept = std::net::TcpListener::bind("127.0.0.1:0").expect("bind intercept");
        let backend = std::net::TcpListener::bind("127.0.0.1:0").expect("bind backend");
        let intercept_port = intercept.local_addr().expect("addr").port();
        let backend_port = backend.local_addr().expect("addr").port();
        serve(intercept, |request| {
            if request.starts_with("GET /readyz") {
                "{}"
            } else {
                ""
            }
        });
        serve(backend, |request| {
            if request.starts_with("GET /stats?cached=1") {
                r#"{"requests":{"total":3},"tokens":{"saved":120}}"#
            } else {
                ""
            }
        });
        TEST_PROXY_PORT.with(|port| port.set(Some(intercept_port)));
        TEST_BACKEND_PORT.with(|port| port.set(Some(backend_port)));
        let state = AppState::new().expect("state");
        assert!(
            state.polled_headroom_stats().is_some(),
            "/stats must come from the backend port"
        );
    }

    #[test]
    fn a_spectator_instance_does_not_poll_the_other_instances_stats() {
        // 6767 held by another Headroom (another OS user's app, or a relaunch
        // overlap): its /stats and /stats-history carry THAT instance's
        // traffic, which this one would persist and report as its own savings.
        TEST_PROXY_PORT.with(|port| port.set(Some(dead_local_port())));
        let state = AppState::new().expect("state");
        *state.intercept_bind_error.lock() =
            Some("port 6767 is served by another Headroom instance".to_string());
        let _ = state.dashboard();
        assert!(
            state.cached_headroom_stats.lock().is_none(),
            "a spectator must not poll /stats"
        );
        assert!(
            state.cached_headroom_history.lock().is_none(),
            "a spectator must not poll /stats-history"
        );
    }

    #[test]
    fn stats_fetch_stall_context_reports_deltas_or_minus_one() {
        assert_eq!(stats_fetch_stall_context(None, 7), (-1, -1));
        let (secs, reqs) = stats_fetch_stall_context(Some((Instant::now(), 5)), 12);
        assert!(secs >= 0);
        assert_eq!(reqs, 7);
        // Counter reset (process restart of the intercept) never goes negative.
        assert_eq!(stats_fetch_stall_context(Some((Instant::now(), 9)), 3).1, 0);
    }

    #[test]
    fn stats_fetch_warn_interval_backs_off_and_caps() {
        // RUST-87: one host whose 6767 is owned by another app warned 96x/day
        // under a flat window. Backoff turns an unfixable cause into ~8/day.
        assert_eq!(stats_fetch_warn_interval(1), STATS_FETCH_WARN_INTERVAL);
        assert_eq!(stats_fetch_warn_interval(2), STATS_FETCH_WARN_INTERVAL * 2);
        assert_eq!(stats_fetch_warn_interval(5), STATS_FETCH_WARN_INTERVAL * 16);
        assert_eq!(stats_fetch_warn_interval(6), STATS_FETCH_WARN_MAX_INTERVAL);
        assert_eq!(
            stats_fetch_warn_interval(u32::MAX),
            STATS_FETCH_WARN_MAX_INTERVAL
        );
        // A streak of 0 is unreachable, but must not shift by -1.
        assert_eq!(stats_fetch_warn_interval(0), STATS_FETCH_WARN_INTERVAL);

        // 24h of continuous failure, first warn at t=0.
        let mut elapsed = Duration::ZERO;
        let mut warns = 1u32;
        while elapsed < Duration::from_secs(24 * 3600) {
            elapsed += stats_fetch_warn_interval(warns);
            warns += 1;
        }
        assert!(warns <= 10, "expected <=10 warns/day, got {warns}");
    }

    #[test]
    fn parse_output_reduction_falls_back_to_tokens_block() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "saved": 1200,
                    "output_reduction": {
                        "available": true,
                        "method": "measured",
                        "reduction_percent": 22.0,
                        "ci_low_percent": 15.0,
                        "ci_high_percent": 29.0,
                        "requests": 90
                    }
                }
            }"#,
        )
        .expect("parsed stats");
        let reduction = parsed.output_reduction.expect("output reduction present");
        assert_eq!(reduction.method, "measured");
        assert_eq!(reduction.requests, 90);
    }

    #[test]
    fn parse_headroom_stats_ratio_uses_new_input_not_cached_prefix() {
        // The cached prefix (cache_read) is re-sent every turn but never
        // compressed; it must not inflate the savings denominator. Under prompt
        // caching, new content lands in cache_write (here 7_000) plus any
        // uncached input (1_000), so new input is 8_000 and the ratio is
        // 2000 / (2000 + 8000) = 20% -- the 92_000 cache_read is excluded.
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 7 },
                "tokens": {
                    "saved": 2000,
                    "input": 100000
                },
                "prefix_cache": {
                    "totals": {
                        "cache_read_tokens": 92000,
                        "cache_write_tokens": 7000,
                        "uncached_input_tokens": 1000
                    }
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_estimated_tokens_saved, Some(2_000));
        // Denominator is new input (cache_write + uncached), not the 100_000
        // forwarded total and not uncached alone.
        assert_eq!(parsed.session_total_tokens_sent, Some(8_000));
        let pct = parsed.session_savings_pct.expect("savings pct");
        assert!((pct - 20.0).abs() < 1e-9, "expected 20%, got {pct}");
    }

    #[test]
    fn parse_headroom_stats_falls_back_to_total_when_new_input_is_zero() {
        // Fully-cached snapshot: prefix_cache.totals is present but cache_write
        // and uncached are both 0, so new_input_tokens is Some(0). The fallback
        // to the forwarded total (50_000) must still apply -- otherwise the
        // Some(0) skips `.or` and is dropped, leaving savings with zero spend.
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "tokens": {
                    "saved": 2000,
                    "input": 50000
                },
                "prefix_cache": {
                    "totals": {
                        "cache_read_tokens": 92000,
                        "cache_write_tokens": 0,
                        "uncached_input_tokens": 0
                    }
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_estimated_tokens_saved, Some(2_000));
        assert_eq!(parsed.session_total_tokens_sent, Some(50_000));
    }

    #[test]
    fn parse_headroom_stats_history_reads_hourly_and_daily_rollups() {
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "lifetime": {
                    "tokens_saved": 205,
                    "compression_savings_usd": 0.205,
                    "output_tokens_saved": 40,
                    "output_savings_usd": 0.6
                },
                "series": {
                    "hourly": [
                        {
                            "timestamp": "2026-03-27T09:00:00Z",
                            "tokens_saved": 150,
                            "compression_savings_usd_delta": 0.15,
                            "total_tokens_saved": 150,
                            "compression_savings_usd": 0.15
                        },
                        {
                            "timestamp": "2026-03-27T10:00:00Z",
                            "tokens_saved": 25,
                            "compression_savings_usd_delta": 0.025,
                            "total_tokens_saved": 175,
                            "compression_savings_usd": 0.175
                        }
                    ],
                    "daily": [
                        {
                            "timestamp": "2026-03-27T00:00:00Z",
                            "tokens_saved": 175,
                            "compression_savings_usd_delta": 0.175,
                            "total_tokens_saved": 175,
                            "compression_savings_usd": 0.175
                        }
                    ]
                }
            }"#,
        )
        .expect("parsed history");

        assert_eq!(parsed.lifetime_output, Some((40, 0.6)));
        assert_eq!(parsed.hourly.len(), 2);
        assert_eq!(parsed.hourly[0].tokens_saved, 150);
        assert!((parsed.hourly[0].compression_savings_usd_delta - 0.15).abs() < 1e-9);
        assert_eq!(parsed.daily.len(), 1);

        let daily_points = parsed.daily_savings();
        assert_eq!(daily_points.len(), 1);
        assert_eq!(daily_points[0].date, "2026-03-27");
        assert_eq!(daily_points[0].estimated_tokens_saved, 175);
        assert!((daily_points[0].estimated_savings_usd - 0.175).abs() < 1e-9);
        assert_eq!(daily_points[0].actual_cost_usd, 0.0);
        assert_eq!(daily_points[0].total_tokens_sent, 0);

        let hourly_points = parsed.hourly_savings();
        assert_eq!(hourly_points.len(), 2);
        let expected_hour = Utc
            .with_ymd_and_hms(2026, 3, 27, 9, 0, 0)
            .single()
            .expect("hour")
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:00")
            .to_string();
        assert_eq!(hourly_points[0].hour, expected_hour);
        assert_eq!(hourly_points[0].estimated_tokens_saved, 150);
        assert!((hourly_points[0].estimated_savings_usd - 0.15).abs() < 1e-9);
        // No by_provider in this fixture -> empty breakdown.
        assert!(hourly_points[0].by_provider.is_empty());
        // No raw history in this fixture -> no cache dimension.
        assert_eq!(daily_points[0].cache_read_tokens, None);
        assert_eq!(hourly_points[0].cache_read_tokens, None);
    }

    #[test]
    fn parse_headroom_stats_history_derives_cache_reads_from_checkpoints() {
        // The rollup series has no cache dimension; consecutive cumulative
        // history checkpoints are diffed into per-bucket deltas. First
        // checkpoint's delta is unattributable and skipped; a counter reset
        // (cumulative going backwards) clamps to zero rather than inflating.
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "history": [
                    {"timestamp": "2026-03-27T09:10:00Z", "cache_read_tokens": 1000, "cache_savings_usd": 0.9},
                    {"timestamp": "2026-03-27T09:20:00Z", "cache_read_tokens": 1400, "cache_savings_usd": 1.26},
                    {"timestamp": "2026-03-27T10:05:00Z", "cache_read_tokens": 2400, "cache_savings_usd": 2.16},
                    {"timestamp": "2026-03-28T08:00:00Z", "cache_read_tokens": 2000, "cache_savings_usd": 1.8}
                ],
                "series": {
                    "hourly": [
                        {"timestamp": "2026-03-27T09:00:00Z", "tokens_saved": 1, "compression_savings_usd_delta": 0.1},
                        {"timestamp": "2026-03-27T10:00:00Z", "tokens_saved": 1, "compression_savings_usd_delta": 0.1},
                        {"timestamp": "2026-03-28T08:00:00Z", "tokens_saved": 1, "compression_savings_usd_delta": 0.1}
                    ],
                    "daily": [
                        {"timestamp": "2026-03-27T00:00:00Z", "tokens_saved": 2, "compression_savings_usd_delta": 0.2},
                        {"timestamp": "2026-03-28T00:00:00Z", "tokens_saved": 1, "compression_savings_usd_delta": 0.1}
                    ]
                }
            }"#,
        )
        .expect("parsed history");

        let daily_points = parsed.daily_savings();
        // 09:10 checkpoint skipped (no predecessor); 400 + 1000 land on the 27th.
        assert_eq!(daily_points[0].cache_read_tokens, Some(1400));
        // Reset on the 28th (2400 -> 2000) clamps to a zero-delta bucket.
        assert_eq!(daily_points[1].cache_read_tokens, Some(0));
        // Dollar dimension rides the same diffs: 0.36 + 0.90 on the 27th,
        // clamped to zero across the reset on the 28th.
        assert!((daily_points[0].cache_savings_usd.unwrap() - 1.26).abs() < 1e-9);
        assert_eq!(daily_points[1].cache_savings_usd, Some(0.0));

        let hourly_points = parsed.hourly_savings();
        assert_eq!(hourly_points[0].cache_read_tokens, Some(400));
        assert_eq!(hourly_points[1].cache_read_tokens, Some(1000));
        assert_eq!(hourly_points[2].cache_read_tokens, Some(0));
    }

    #[test]
    fn model_rates_rank_by_rate_and_drop_unrepresentative_rows() {
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "lifetime": { "compression_savings_usd": 100.0 },
                "by_model": {
                    "claude-opus-5": { "requests": 4823, "savings_percent": 2.67 },
                    "claude-sonnet-5": { "requests": 5663, "savings_percent": 37.86 },
                    "claude-fable-5": { "requests": 7014, "savings_percent": 4.37 },
                    "gpt-5.5": { "requests": 38, "savings_percent": 8.74 },
                    "passthrough:count_tokens": { "requests": 9001, "savings_percent": 0.0 }
                }
            }"#,
        )
        .expect("parsed history");

        let rates = parsed.lifetime.expect("lifetime breakdown").model_rates;
        let names: Vec<&str> = rates.iter().map(|r| r.model.as_str()).collect();
        // Best rate first; gpt-5.5 is under the 100-request floor and the
        // passthrough probe is excluded however many requests it racked up.
        assert_eq!(
            names,
            ["claude-sonnet-5", "claude-fable-5", "claude-opus-5"]
        );
        assert_eq!(rates[0].requests, 5663);
        assert!((rates[0].savings_percent - 37.86).abs() < 1e-9);
    }

    #[test]
    fn parse_headroom_stats_history_reads_lifetime_savings_breakdown() {
        // The lifetime block decomposes savings for the drill-down. Cache
        // savings must come through as their own labelled figure -- they are
        // the client's provider-cache discount, never folded into Headroom's
        // compression number.
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "lifetime": {
                    "tokens_saved": 1000,
                    "compression_savings_usd": 5147.32,
                    "output_savings_usd": 4.87,
                    "cache_read_tokens": 1690483122,
                    "cache_savings_usd": 10859.4,
                    "total_input_tokens": 7703977209,
                    "total_input_cost_usd": 24912.66
                },
                "series": {
                    "daily": [
                        {
                            "timestamp": "2026-03-27T00:00:00Z",
                            "tokens_saved": 175,
                            "compression_savings_usd_delta": 0.175
                        }
                    ]
                }
            }"#,
        )
        .expect("parsed history");

        let breakdown = parsed.lifetime.expect("lifetime breakdown present");
        assert!((breakdown.compression_savings_usd - 5147.32).abs() < 1e-9);
        assert!((breakdown.output_savings_usd - 4.87).abs() < 1e-9);
        assert!((breakdown.cache_savings_usd - 10859.4).abs() < 1e-9);
        assert_eq!(breakdown.cache_read_tokens, 1690483122);
        assert_eq!(breakdown.total_input_tokens, 7703977209);
        assert!((breakdown.total_input_cost_usd - 24912.66).abs() < 1e-9);
        // No by_model block in this fixture -> no rows, not a panic.
        assert!(breakdown.model_rates.is_empty());

        // Older backend without the cache fields: breakdown still parses with
        // zeroed extras instead of disappearing.
        let sparse = parse_headroom_stats_history_from_json(
            r#"{
                "lifetime": { "tokens_saved": 205, "compression_savings_usd": 0.205 },
                "series": { "daily": [] }
            }"#,
        )
        .expect("parsed sparse history");
        let sparse_breakdown = sparse.lifetime.expect("sparse breakdown present");
        assert!((sparse_breakdown.compression_savings_usd - 0.205).abs() < 1e-9);
        assert_eq!(sparse_breakdown.cache_savings_usd, 0.0);
        assert_eq!(sparse_breakdown.cache_read_tokens, 0);
    }

    #[test]
    fn parse_headroom_stats_history_drops_carryover_boundary_when_trimmed() {
        // stored_points == max_history_points => the stored history was trimmed,
        // so the oldest rollup bucket (10:00 / day-of) carries a spurious
        // cumulative delta and must be dropped; the real 11:00 bucket stays.
        let body = r#"{
            "lifetime": { "tokens_saved": 1000, "compression_savings_usd": 10.0 },
            "retention": { "max_history_points": 5000 },
            "history_summary": { "stored_points": 5000 },
            "series": {
                "hourly": [
                    {
                        "timestamp": "2026-06-09T10:00:00Z",
                        "tokens_saved": 900,
                        "compression_savings_usd_delta": 9.0,
                        "total_tokens_saved": 900,
                        "compression_savings_usd": 9.0
                    },
                    {
                        "timestamp": "2026-06-09T11:00:00Z",
                        "tokens_saved": 100,
                        "compression_savings_usd_delta": 1.0,
                        "total_tokens_saved": 1000,
                        "compression_savings_usd": 10.0
                    }
                ],
                "daily": [
                    {
                        "timestamp": "2026-06-09T00:00:00Z",
                        "tokens_saved": 900,
                        "compression_savings_usd_delta": 9.0,
                        "total_tokens_saved": 900,
                        "compression_savings_usd": 9.0
                    },
                    {
                        "timestamp": "2026-06-10T00:00:00Z",
                        "tokens_saved": 100,
                        "compression_savings_usd_delta": 1.0,
                        "total_tokens_saved": 1000,
                        "compression_savings_usd": 10.0
                    }
                ]
            }
        }"#;
        let parsed = parse_headroom_stats_history_from_json(body).expect("parsed history");

        // Boundary bucket dropped.
        assert_eq!(parsed.daily.len(), 1);
        assert_eq!(parsed.daily[0].tokens_saved, 100);
        assert_eq!(parsed.hourly.len(), 1);
        assert_eq!(parsed.hourly[0].tokens_saved, 100);

        // ...and the caller must be told, so drop_rollup_backfill does not take
        // a second bite. Both target the same bucket; running both on a
        // two-bucket window left the native series empty, so the chart silently
        // fell back to the tracker's own partial observation for TODAY.
        assert!(parsed.backfill_bucket_dropped);
        let survivors = drop_rollup_backfill(
            parsed.daily_savings(),
            Some("2026-03-30"), // tracker long predates the series
            |p| p.date.as_str(),
        );
        assert!(
            survivors.is_empty(),
            "guard rests on this: a second drop empties the series"
        );
    }

    #[test]
    fn parse_headroom_stats_history_keeps_first_bucket_when_not_trimmed() {
        // stored_points < max_history_points => untrimmed (new user); the first
        // bucket is the genuine origin and must be preserved.
        let body = r#"{
            "lifetime": { "tokens_saved": 1000, "compression_savings_usd": 10.0 },
            "retention": { "max_history_points": 5000 },
            "history_summary": { "stored_points": 12 },
            "series": {
                "daily": [
                    {
                        "timestamp": "2026-06-09T00:00:00Z",
                        "tokens_saved": 900,
                        "compression_savings_usd_delta": 9.0,
                        "total_tokens_saved": 900,
                        "compression_savings_usd": 9.0
                    },
                    {
                        "timestamp": "2026-06-10T00:00:00Z",
                        "tokens_saved": 100,
                        "compression_savings_usd_delta": 1.0,
                        "total_tokens_saved": 1000,
                        "compression_savings_usd": 10.0
                    }
                ]
            }
        }"#;
        let parsed = parse_headroom_stats_history_from_json(body).expect("parsed history");
        assert_eq!(parsed.daily.len(), 2);
        assert_eq!(parsed.daily[0].tokens_saved, 900);
    }

    #[test]
    fn parse_headroom_stats_history_attributes_hourly_by_provider() {
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "series": {
                    "hourly": [
                        {
                            "timestamp": "2026-03-27T09:00:00Z",
                            "tokens_saved": 140,
                            "compression_savings_usd_delta": 0.14,
                            "total_input_tokens_delta": 200,
                            "total_input_cost_usd_delta": 0.40,
                            "by_provider": {
                                "openai": {
                                    "tokens_saved": 40,
                                    "compression_savings_usd_delta": 0.04,
                                    "total_input_tokens_delta": 80,
                                    "total_input_cost_usd_delta": 0.16
                                },
                                "anthropic": {
                                    "tokens_saved": 100,
                                    "compression_savings_usd_delta": 0.10,
                                    "total_input_tokens_delta": 120,
                                    "total_input_cost_usd_delta": 0.24
                                }
                            }
                        }
                    ]
                }
            }"#,
        )
        .expect("parsed history");

        // Parsed rollup keeps every provider, sorted by name for stable display.
        let providers = &parsed.hourly[0].by_provider;
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].provider, "anthropic");
        assert_eq!(providers[1].provider, "openai");

        // hourly_savings() maps the delta fields onto the display point.
        let hourly_points = parsed.hourly_savings();
        let by_provider = &hourly_points[0].by_provider;
        assert_eq!(by_provider.len(), 2);
        let anthropic = &by_provider[0];
        assert_eq!(anthropic.provider, "anthropic");
        assert_eq!(anthropic.estimated_tokens_saved, 100);
        assert!((anthropic.estimated_savings_usd - 0.10).abs() < 1e-9);
        assert_eq!(anthropic.total_tokens_sent, 120);
        assert!((anthropic.actual_cost_usd - 0.24).abs() < 1e-9);
        let openai = &by_provider[1];
        assert_eq!(openai.provider, "openai");
        assert_eq!(openai.estimated_tokens_saved, 40);
        // Per-provider tokens-saved sum back to the bucket total.
        assert_eq!(
            anthropic.estimated_tokens_saved + openai.estimated_tokens_saved,
            hourly_points[0].estimated_tokens_saved
        );
    }

    #[test]
    fn grok_models_move_from_openai_to_xai() {
        // The backend records grok (served by its OpenAI handler) as openai;
        // a Grok-only user saw it all under ChatGPT Codex (2026-10-06).
        let bucket = |providers: &str, models: &str| {
            parse_headroom_stats_history_from_json(&format!(
                r#"{{"series":{{"hourly":[{{"timestamp":"2026-10-06T12:00:00Z",
                "tokens_saved":50,"total_input_tokens_delta":1000,
                "by_provider":{{{providers}}},"by_model":{{{models}}}}}]}}}}"#
            ))
            .expect("parsed history")
            .hourly
            .remove(0)
            .by_provider
        };
        let row = |saved: u64, input: u64, read_cost: &str| {
            format!(
                r#"{{"tokens_saved":{saved},"compression_savings_usd_delta":0.01,"total_input_tokens_delta":{input},"total_input_cost_usd_delta":0.5,"cache_read_tokens_delta":10,"cache_savings_usd_delta":0.2,"cache_read_cost_usd_delta":{read_cost}}}"#
            )
        };

        // Codex and grok in one bucket: grok's slice moves, Codex keeps the rest.
        let mixed = bucket(
            &format!(r#""openai":{}"#, row(50, 1000, "0.03")),
            &format!(
                r#""gpt-5.5":{},"grok-4.7":{},"grok-4.6":{}"#,
                row(30, 600, "0.01"),
                row(15, 300, "0.01"),
                row(5, 100, "0.01")
            ),
        );
        assert_eq!(mixed.len(), 2);
        let (openai, xai) = (&mixed[0], &mixed[1]);
        assert_eq!(
            (openai.provider.as_str(), xai.provider.as_str()),
            ("openai", "xai")
        );
        assert_eq!(
            (openai.tokens_saved, openai.total_input_tokens_delta),
            (30, 600)
        );
        assert_eq!((xai.tokens_saved, xai.total_input_tokens_delta), (20, 400));
        assert!((xai.cache_read_cost_usd_delta.unwrap() - 0.02).abs() < 1e-9);
        assert!((openai.cache_read_cost_usd_delta.unwrap() - 0.01).abs() < 1e-9);

        // Grok alone: no empty Codex row left behind.
        let grok_only = bucket(
            &format!(r#""openai":{}"#, row(20, 400, "0.02")),
            &format!(r#""grok-4.7":{}"#, row(20, 400, "0.02")),
        );
        assert_eq!(grok_only.len(), 1);
        assert_eq!(grok_only[0].provider, "xai");

        // A backend that reports xai itself is left alone (no double count).
        let native = bucket(
            &format!(
                r#""openai":{},"xai":{}"#,
                row(30, 600, "0.01"),
                row(20, 400, "0.02")
            ),
            &format!(
                r#""gpt-5.5":{},"grok-4.7":{}"#,
                row(30, 600, "0.01"),
                row(20, 400, "0.02")
            ),
        );
        assert_eq!(native[0].total_input_tokens_delta, 600);
        assert_eq!(native[1].total_input_tokens_delta, 400);
    }

    #[test]
    fn rollup_priced_reads_replace_the_checkpoint_derivation() {
        // The rollup prices reads per request (0.025x on the Fable-shaped
        // anthropic slice, 0.1x on openai); the raw checkpoints would derive a
        // different discount for the same hour. Exact coverage wins as a SET:
        // reads, discount and read cost all come from the rollup.
        let parsed = parse_headroom_stats_history_from_json(
            r#"{
                "series": {
                    "hourly": [
                        {
                            "timestamp": "2026-03-27T09:00:00Z",
                            "tokens_saved": 7000,
                            "compression_savings_usd_delta": 1.0,
                            "total_input_tokens_delta": 1160000,
                            "total_input_cost_usd_delta": 0.47,
                            "cache_read_tokens_delta": 1100000,
                            "cache_savings_usd_delta": 9.93,
                            "cache_read_cost_usd_delta": 0.27,
                            "by_provider": {
                                "anthropic": {
                                    "tokens_saved": 5000,
                                    "compression_savings_usd_delta": 0.8,
                                    "total_input_tokens_delta": 1010000,
                                    "total_input_cost_usd_delta": 0.35,
                                    "cache_read_tokens_delta": 1000000,
                                    "cache_savings_usd_delta": 9.75,
                                    "cache_read_cost_usd_delta": 0.25
                                },
                                "openai": {
                                    "tokens_saved": 2000,
                                    "compression_savings_usd_delta": 0.2,
                                    "total_input_tokens_delta": 150000,
                                    "total_input_cost_usd_delta": 0.12,
                                    "cache_read_tokens_delta": 100000,
                                    "cache_savings_usd_delta": 0.18,
                                    "cache_read_cost_usd_delta": 0.02
                                },
                                "unknown": {
                                    "tokens_saved": 0,
                                    "compression_savings_usd_delta": 0.0,
                                    "total_input_tokens_delta": 0,
                                    "total_input_cost_usd_delta": 0.0,
                                    "cache_read_tokens_delta": 500,
                                    "cache_savings_usd_delta": 0.9,
                                    "cache_read_cost_usd_delta": null
                                }
                            }
                        },
                        {
                            "timestamp": "2026-03-27T10:00:00Z",
                            "tokens_saved": 10,
                            "compression_savings_usd_delta": 0.01,
                            "total_input_tokens_delta": 100,
                            "total_input_cost_usd_delta": 0.2,
                            "cache_read_tokens_delta": 40,
                            "cache_savings_usd_delta": 0.5,
                            "cache_read_cost_usd_delta": null
                        }
                    ]
                },
                "history": [
                    {"timestamp": "2026-03-27T08:59:00Z", "cache_read_tokens": 0, "cache_savings_usd": 0.0},
                    {"timestamp": "2026-03-27T09:30:00Z", "cache_read_tokens": 700, "cache_savings_usd": 4.0},
                    {"timestamp": "2026-03-27T10:30:00Z", "cache_read_tokens": 900, "cache_savings_usd": 4.9}
                ]
            }"#,
        )
        .expect("parsed history");
        let hourly = parsed.hourly_savings();

        let exact = &hourly[0];
        assert_eq!(exact.cache_read_tokens, Some(1_100_000));
        assert_eq!(exact.cache_savings_usd, Some(9.93));
        assert_eq!(exact.cache_read_cost_usd, Some(0.27));
        let anthropic = &exact.by_provider[0];
        assert_eq!(anthropic.provider, "anthropic");
        assert_eq!(anthropic.cache_savings_usd, Some(9.75));
        assert_eq!(anthropic.cache_read_cost_usd, Some(0.25));
        assert_eq!(exact.by_provider[1].cache_read_cost_usd, Some(0.02));
        // An unpriceable provider slice carries no cache fields at all.
        let unknown = &exact.by_provider[2];
        assert_eq!(unknown.provider, "unknown");
        assert_eq!(
            (unknown.cache_savings_usd, unknown.cache_read_cost_usd),
            (None, None)
        );

        // A null read cost on the bucket means no exact coverage: the
        // checkpoint derivation fills the bucket as before (900-700 reads,
        // 4.9-4.0 discount), and nothing is taken from the rollup's figures.
        let derived = &hourly[1];
        assert_eq!(derived.cache_read_tokens, Some(200));
        assert!((derived.cache_savings_usd.unwrap() - 0.9).abs() < 1e-9);
        assert_eq!(derived.cache_read_cost_usd, None);
    }

    #[test]
    fn pick_cache_fields_takes_exact_coverage_as_a_set() {
        let exact_fresh = (Some(100), Some(9.75), Some(0.25));
        let legacy_archived = (Some(90), Some(8.0), None);
        let exact_archived = (Some(80), Some(7.0), Some(0.2));
        let legacy_fresh = (Some(70), Some(6.0), None);
        // Exact fresh beats any archive, even on a settled period.
        assert_eq!(
            pick_cache_fields(exact_fresh, legacy_archived, false),
            exact_fresh
        );
        assert_eq!(
            pick_cache_fields(exact_fresh, exact_archived, false),
            exact_fresh
        );
        // An exact archive beats a legacy fresh derivation.
        assert_eq!(
            pick_cache_fields(legacy_fresh, exact_archived, true),
            exact_archived
        );
        // Legacy on both sides keeps the old field-wise preference.
        assert_eq!(
            pick_cache_fields(legacy_fresh, legacy_archived, false),
            (Some(90), Some(8.0), None)
        );
        assert_eq!(
            pick_cache_fields(legacy_fresh, legacy_archived, true),
            (Some(70), Some(6.0), None)
        );
        assert_eq!(
            pick_cache_fields((None, None, None), legacy_archived, true),
            (Some(90), Some(8.0), None)
        );
    }

    #[test]
    fn settling_the_leading_bucket_drops_its_rollup_read_cost() {
        // The leading bucket's rollup cache fields diff the first checkpoint
        // against zero; reads and discount settle from the ring start, the read
        // cost cannot and falls back. A derived bucket (no read cost) already
        // skips the first checkpoint and must not be settled twice.
        let start = RingStartTotals {
            cache_read_tokens: 900,
            cache_savings_usd: 8.0,
            ..Default::default()
        };
        let mut rollup = daily("2026-08-27", 10, 1.0);
        rollup.cache_read_tokens = Some(1_000);
        rollup.cache_savings_usd = Some(9.0);
        rollup.cache_read_cost_usd = Some(0.5);
        rollup.subtract_ring_start(&start);
        assert_eq!(rollup.cache_read_tokens, Some(100));
        assert!((rollup.cache_savings_usd.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(rollup.cache_read_cost_usd, None);

        let mut derived = daily("2026-08-27", 10, 1.0);
        derived.cache_read_tokens = Some(1_000);
        derived.cache_savings_usd = Some(9.0);
        derived.subtract_ring_start(&start);
        assert_eq!(derived.cache_read_tokens, Some(1_000));
        assert_eq!(derived.cache_savings_usd, Some(9.0));
    }

    #[test]
    fn parse_headroom_stats_accepts_naive_local_savings_history_timestamps() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "input": 3600,
                    "saved": 1200
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "total_input_cost_usd": 0.08
                },
                "savings_history": [
                    ["2026-03-24T11:52:00.866732", 1200]
                ]
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.savings_history.len(), 1);
    }

    #[test]
    fn parse_headroom_stats_prefers_actual_input_cost_and_ignores_generic_total_cost() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "saved": 1200,
                    "actual_input_tokens": 3600
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "actual_input_cost_usd": 0.08,
                    "total_usd": 1.75
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_actual_cost_usd, Some(0.08));
        assert_eq!(parsed.session_total_tokens_sent, Some(3_600));
    }

    #[test]
    fn parse_headroom_stats_reads_total_input_fields_from_stats_cost_block() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "input": 3600,
                    "saved": 1200
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "total_input_cost_usd": 0.08,
                    "cost_with_headroom_usd": 0.08
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_actual_cost_usd, Some(0.08));
        assert_eq!(parsed.session_total_tokens_sent, Some(3_600));
    }

    #[test]
    fn parse_headroom_stats_does_not_derive_spend_when_actual_cost_is_missing() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "saved": 1200,
                    "total_after_compression": 3600
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "total_usd": 1.75
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_actual_cost_usd, None);
        assert_eq!(parsed.session_total_tokens_sent, Some(3_600));
    }

    #[test]
    fn parse_headroom_stats_does_not_derive_tokens_sent_when_missing() {
        let parsed = parse_headroom_stats_from_json(
            r#"{
                "requests": { "total": 5 },
                "tokens": {
                    "saved": 1200,
                    "savings_percent": 25.0
                },
                "cost": {
                    "compression_savings_usd": 0.42,
                    "actual_input_cost_usd": 0.08
                }
            }"#,
        )
        .expect("parsed stats");

        assert_eq!(parsed.session_total_tokens_sent, None);
        assert_eq!(parsed.session_actual_cost_usd, Some(0.08));
    }

    #[test]
    fn first_observation_without_savings_history_does_not_invent_hourly_bucket_totals() {
        let mut tracker = make_tracker();
        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(4),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: Vec::new(),
            })
            .expect("snapshot");

        assert!(tracker.hourly_savings().is_empty());
        assert!(tracker.daily_savings().is_empty());
    }

    #[test]
    fn spend_backfill_is_distributed_across_existing_session_hours() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(4),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.0),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 11, 0),
                    history_point_at(2026, 3, 20, 12, 400),
                    history_point_at(2026, 3, 21, 12, 1_000),
                ],
            })
            .expect("first snapshot");

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(4),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 11, 0),
                    history_point_at(2026, 3, 20, 12, 400),
                    history_point_at(2026, 3, 21, 12, 1_000),
                ],
            })
            .expect("second snapshot");

        let daily = tracker.daily_savings();
        assert_eq!(daily.len(), 2);
        assert!((daily[0].actual_cost_usd - 0.12).abs() < 1e-9);
        assert!((daily[1].actual_cost_usd - 0.18).abs() < 1e-9);
    }

    #[test]
    fn incremental_updates_use_savings_history_hour_keys_instead_of_now() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(1),
                session_estimated_savings_usd: Some(0.2),
                session_estimated_tokens_saved: Some(400),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.12),
                session_total_tokens_sent: Some(1_200),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 400),
                ],
            })
            .expect("first snapshot");

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(2),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 9, 400),
                    history_point_at(2026, 3, 20, 10, 1_000),
                ],
            })
            .expect("second snapshot");

        let hourly = tracker.hourly_savings();
        let expected_first_hour = Utc
            .with_ymd_and_hms(2026, 3, 20, 9, 0, 0)
            .single()
            .expect("first hour")
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:00")
            .to_string();
        let expected_second_hour = Utc
            .with_ymd_and_hms(2026, 3, 20, 10, 0, 0)
            .single()
            .expect("second hour")
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:00")
            .to_string();

        assert_eq!(hourly.len(), 2);
        assert_eq!(hourly[0].hour, expected_first_hour);
        assert_eq!(hourly[0].estimated_tokens_saved, 400);
        assert_eq!(hourly[1].hour, expected_second_hour);
        assert_eq!(hourly[1].estimated_tokens_saved, 600);
        assert_eq!(hourly[1].total_tokens_sent, 1_800);
    }

    #[test]
    fn observing_repairs_stale_current_session_hourly_overlay() {
        let mut tracker = make_tracker();
        tracker.last_observation = Some(SavingsObservation {
            observed_at: Utc::now(),
            last_activity_at: Some(Utc::now()),
            session_requests: 10,
            session_estimated_savings_usd: 10.0,
            session_estimated_tokens_saved: 10_000,
            session_actual_cost_usd: 1.0,
            session_total_tokens_sent: 5_000,
            sent_is_forwarded: None,
        });
        tracker.session_hourly_buckets.insert(
            "2026-03-24T13:00".into(),
            DailySavingsBucket {
                estimated_savings_usd: 20.0,
                estimated_tokens_saved: 6_000_000,
                actual_cost_usd: 0.01,
                total_tokens_sent: 600_000,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        tracker.hourly_savings.insert(
            "2026-03-24T13:00".into(),
            DailySavingsBucket {
                estimated_savings_usd: 20.0,
                estimated_tokens_saved: 6_000_000,
                actual_cost_usd: 0.01,
                total_tokens_sent: 600_000,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );
        tracker.daily_savings.insert(
            "2026-03-24".into(),
            DailySavingsBucket {
                estimated_savings_usd: 20.0,
                estimated_tokens_saved: 6_000_000,
                actual_cost_usd: 0.01,
                total_tokens_sent: 600_000,
                output_savings_usd: 0.0,
                output_tokens_saved: 0,
                ..Default::default()
            },
        );

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(11),
                session_estimated_savings_usd: Some(10.1),
                session_estimated_tokens_saved: Some(10_200),
                session_savings_pct: Some(50.0),
                session_actual_cost_usd: Some(1.01),
                session_total_tokens_sent: Some(5_100),
                savings_history: vec![
                    history_point_at(2026, 3, 24, 11, 0),
                    history_point_at(2026, 3, 24, 12, 10_200),
                ],
            })
            .expect("snapshot");

        let hourly = tracker.hourly_savings();
        assert_eq!(hourly.len(), 1);
        assert_eq!(hourly[0].estimated_tokens_saved, 10_200);
        assert!((hourly[0].estimated_savings_usd - 10.1).abs() < 1e-9);
    }

    #[test]
    fn persisted_session_history_prevents_rolling_window_from_reassigning_older_hour() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(2),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.3),
                session_total_tokens_sent: Some(3_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 400),
                    history_point_at(2026, 3, 20, 10, 1_000),
                ],
            })
            .expect("first snapshot");

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(3),
                session_estimated_savings_usd: Some(0.6),
                session_estimated_tokens_saved: Some(1_200),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.36),
                session_total_tokens_sent: Some(3_600),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 10, 1_000),
                    history_point_at(2026, 3, 20, 10, 1_200),
                ],
            })
            .expect("second snapshot");

        let hourly = tracker.hourly_savings();
        assert_eq!(hourly.len(), 2);
        assert_eq!(hourly[0].estimated_tokens_saved, 400);
        assert_eq!(hourly[1].estimated_tokens_saved, 800);
    }

    #[test]
    fn single_visible_history_point_does_not_invent_hourly_attribution() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(1),
                session_estimated_savings_usd: Some(0.2),
                session_estimated_tokens_saved: Some(400),
                session_savings_pct: Some(25.0),
                session_actual_cost_usd: Some(0.12),
                session_total_tokens_sent: Some(1_200),
                savings_history: vec![history_point_at(2026, 3, 20, 9, 400)],
            })
            .expect("snapshot");

        assert!(tracker.hourly_savings().is_empty());
        assert!(tracker.daily_savings().is_empty());
    }

    #[test]
    fn visible_hours_only_get_attributable_tokens_sent_and_spend() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(5),
                session_estimated_savings_usd: Some(10.0),
                session_estimated_tokens_saved: Some(10_000),
                session_savings_pct: Some(50.0),
                session_actual_cost_usd: Some(4.0),
                session_total_tokens_sent: Some(8_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 8, 7_000),
                    history_point_at(2026, 3, 20, 9, 8_000),
                    history_point_at(2026, 3, 20, 10, 10_000),
                ],
            })
            .expect("snapshot");

        let hourly = tracker.hourly_savings();
        assert_eq!(hourly.len(), 2);
        assert_eq!(hourly[0].estimated_tokens_saved, 1_000);
        assert_eq!(hourly[1].estimated_tokens_saved, 2_000);
        assert_eq!(hourly[0].total_tokens_sent, 800);
        assert_eq!(hourly[1].total_tokens_sent, 1_600);
        assert!((hourly[0].actual_cost_usd - 0.4).abs() < 1e-9);
        assert!((hourly[1].actual_cost_usd - 0.8).abs() < 1e-9);
    }

    #[test]
    fn multi_poll_sampling_gives_real_per_hour_sent_not_the_smear() {
        // Three polls sample the cumulative new-input scalar over time. Once the
        // sampled deltas cover ~all session sent, each hour gets its true sent
        // (6000 / 4000) instead of the savings-proportional smear (~3333 / 6667).
        let mut tracker = make_tracker();

        for (requests, saved, sent, history) in [
            (
                1usize,
                0u64,
                0u64,
                vec![history_point_at(2026, 3, 20, 8, 0)],
            ),
            (
                2,
                1_000,
                6_000,
                vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 1_000),
                ],
            ),
            (
                3,
                3_000,
                10_000,
                vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 1_000),
                    history_point_at(2026, 3, 20, 10, 3_000),
                ],
            ),
        ] {
            tracker
                .observe(&HeadroomDashboardStats {
                    output_shaper_active: None,
                    reread_tokens: None,
                    reread_compressed_tokens: None,
                    ccr_retrievals: None,
                    learner_progress: None,
                    output_reduction: None,
                    tool_schema_tokens_saved: None,
                    session_sent_is_forwarded: false,
                    session_requests: Some(requests),
                    session_estimated_savings_usd: Some(saved as f64 / 1000.0),
                    session_estimated_tokens_saved: Some(saved),
                    session_savings_pct: Some(30.0),
                    session_actual_cost_usd: Some(1.0),
                    session_total_tokens_sent: Some(sent),
                    savings_history: history,
                })
                .expect("snapshot");
        }

        let hourly = tracker.hourly_savings();
        assert_eq!(hourly.len(), 2);
        assert_eq!(hourly[0].estimated_tokens_saved, 1_000);
        assert_eq!(hourly[0].total_tokens_sent, 6_000);
        assert_eq!(hourly[1].estimated_tokens_saved, 2_000);
        assert_eq!(hourly[1].total_tokens_sent, 4_000);
        // The same sampled values land in the new-input field: session
        // buckets are the only writer, and they ARE the new-input basis.
        assert_eq!(hourly[0].new_input_tokens, 6_000);
        assert_eq!(hourly[1].new_input_tokens, 4_000);
    }

    #[test]
    fn session_history_compacts_per_hour_with_exact_hourly_buckets() {
        // Four requests an hour for three hours. The kept history is the first
        // point plus each hour's last, it does not regrow when the /stats
        // window re-delivers the same points, and every hour's bucket matches
        // what the uncompacted history derives.
        let mut raw = Vec::new();
        let mut total = 0u64;
        for hour in 8..11 {
            for minute in [0u32, 5, 10, 15] {
                total += 100 + u64::from(minute);
                raw.push(HeadroomSavingsHistoryPoint {
                    timestamp: Utc
                        .with_ymd_and_hms(2026, 3, 20, hour, minute, 0)
                        .single()
                        .expect("valid timestamp"),
                    total_tokens_saved: total,
                });
            }
        }
        let stats = HeadroomDashboardStats {
            session_requests: Some(raw.len()),
            session_estimated_savings_usd: Some(total as f64 / 1000.0),
            session_estimated_tokens_saved: Some(total),
            session_actual_cost_usd: Some(1.0),
            session_total_tokens_sent: Some(total * 3),
            savings_history: raw.clone(),
            ..Default::default()
        };
        let mut tracker = make_tracker();
        tracker.observe(&stats).expect("snapshot");

        let kept = tracker.session_savings_history.len();
        assert!(kept < raw.len(), "kept {kept} of {} points", raw.len());
        let expected =
            super::derive_session_hourly_buckets(&stats, &raw, &tracker.session_new_input_history)
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(tracker.session_hourly_buckets, expected);

        tracker.observe(&stats).expect("snapshot");
        assert_eq!(tracker.session_savings_history.len(), kept);
        assert_eq!(tracker.session_hourly_buckets, expected);
    }

    #[test]
    fn unchanged_poll_does_not_rewrite_savings_state() {
        let mut tracker = make_tracker();
        let stats = HeadroomDashboardStats {
            session_requests: Some(2),
            session_estimated_savings_usd: Some(0.5),
            session_estimated_tokens_saved: Some(1_000),
            session_total_tokens_sent: Some(4_000),
            savings_history: vec![
                history_point_at(2026, 3, 20, 8, 0),
                history_point_at(2026, 3, 20, 9, 1_000),
            ],
            ..Default::default()
        };
        tracker.observe(&stats).expect("snapshot");
        let path = tracker.state_path.clone().expect("state path");
        std::fs::write(&path, b"sentinel").expect("overwrite state");

        tracker.observe(&stats).expect("snapshot");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read state"),
            "sentinel",
            "an idle poll rewrote savings-state.json"
        );

        tracker
            .observe(&HeadroomDashboardStats {
                session_requests: Some(3),
                ..stats.clone()
            })
            .expect("snapshot");
        assert_ne!(
            std::fs::read_to_string(&path).expect("read state"),
            "sentinel"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn session_hours_past_retention_are_not_rebanked_on_every_poll() {
        // One backend session spanning more than the hourly retention: the
        // Jan 1 hour is pruned from the diff baseline, and later polls must
        // not read it as new and add it to that day again.
        let mut tracker = make_tracker();
        let stats = HeadroomDashboardStats {
            session_requests: Some(3),
            session_estimated_savings_usd: Some(0.3),
            session_estimated_tokens_saved: Some(3_000),
            session_actual_cost_usd: Some(1.0),
            session_total_tokens_sent: Some(9_000),
            savings_history: vec![
                history_point_at(2026, 1, 1, 10, 0),
                history_point_at(2026, 1, 1, 12, 1_000),
                history_point_at(2026, 2, 5, 12, 3_000),
            ],
            ..Default::default()
        };
        tracker.observe(&stats).expect("snapshot");
        let banked = tracker.daily_savings.clone();
        for _ in 0..3 {
            tracker.observe(&stats).expect("snapshot");
        }
        assert_eq!(tracker.daily_savings, banked);
    }

    #[test]
    fn switch_to_new_input_basis_is_not_read_as_a_backend_restart() {
        // Until its first cache-active request the backend reports zero
        // prefix-cache totals, so sent falls back to total forwarded tokens;
        // then it drops to the much smaller new-input sum. Same process:
        // nothing may be counted twice.
        let body = |requests: u64, saved: u64, write: u64, uncached: u64, input: u64| {
            format!(
                r#"{{
                    "requests": {{ "total": {requests} }},
                    "tokens": {{ "saved": {saved}, "input": {input} }},
                    "cost": {{ "compression_savings_usd": 0.5 }},
                    "prefix_cache": {{ "totals": {{
                        "cache_write_tokens": {write},
                        "uncached_input_tokens": {uncached}
                    }} }},
                    "compression_savings_history": [
                        ["2026-03-20T08:00:00Z", 0],
                        ["2026-03-20T09:00:00Z", 1000],
                        ["2026-03-20T10:00:00Z", {saved}]
                    ]
                }}"#
            )
        };
        let forwarded = parse_headroom_stats_from_json(&body(10, 1_000, 0, 0, 3_000_000))
            .expect("parsed stats");
        assert_eq!(forwarded.session_total_tokens_sent, Some(3_000_000));
        let new_input = parse_headroom_stats_from_json(&body(11, 1_200, 25_000, 5_000, 3_100_000))
            .expect("parsed stats");
        assert_eq!(new_input.session_total_tokens_sent, Some(30_000));

        let mut tracker = make_tracker();
        tracker.observe(&forwarded).expect("snapshot");
        tracker.observe(&new_input).expect("snapshot");

        assert_eq!(tracker.lifetime_requests, 11);
        let saved: u64 = tracker
            .hourly_savings
            .values()
            .map(|bucket| bucket.estimated_tokens_saved)
            .sum();
        assert_eq!(saved, 1_200);
    }

    #[test]
    fn session_buckets_price_compression_dollars_per_compression_token() {
        // tokens.saved is all-layers (80% tool-schema deferral here) while the
        // history and cost.compression_savings_usd are compression-only. With
        // the history covering the whole session, the buckets carry all of the
        // compression dollars and all of the spend.
        let mut tracker = make_tracker();
        tracker
            .observe(&HeadroomDashboardStats {
                session_requests: Some(2),
                session_estimated_savings_usd: Some(0.5),
                session_estimated_tokens_saved: Some(5_000),
                tool_schema_tokens_saved: Some(4_000),
                session_actual_cost_usd: Some(2.0),
                session_total_tokens_sent: Some(10_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 400),
                    history_point_at(2026, 3, 20, 10, 1_000),
                ],
                ..Default::default()
            })
            .expect("snapshot");

        let tokens: u64 = tracker
            .hourly_savings
            .values()
            .map(|bucket| bucket.estimated_tokens_saved)
            .sum();
        let usd: f64 = tracker
            .hourly_savings
            .values()
            .map(|bucket| bucket.estimated_savings_usd)
            .sum();
        let cost: f64 = tracker
            .hourly_savings
            .values()
            .map(|bucket| bucket.actual_cost_usd)
            .sum();
        assert_eq!(tokens, 1_000);
        assert!((usd - 0.5).abs() < 1e-9, "bucket USD {usd}");
        assert!((cost - 2.0).abs() < 1e-9, "bucket spend {cost}");
    }

    #[test]
    fn rolling_window_does_not_dump_unattributable_remainder_into_last_hour() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(5),
                session_estimated_savings_usd: Some(10.0),
                session_estimated_tokens_saved: Some(10_000),
                session_savings_pct: Some(50.0),
                session_actual_cost_usd: Some(4.0),
                session_total_tokens_sent: Some(8_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 8, 0),
                    history_point_at(2026, 3, 20, 9, 4_000),
                    history_point_at(2026, 3, 20, 10, 7_000),
                ],
            })
            .expect("first snapshot");

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(6),
                session_estimated_savings_usd: Some(10.0),
                session_estimated_tokens_saved: Some(10_000),
                session_savings_pct: Some(50.0),
                session_actual_cost_usd: Some(4.0),
                session_total_tokens_sent: Some(8_000),
                savings_history: vec![
                    history_point_at(2026, 3, 20, 10, 7_000),
                    history_point_at(2026, 3, 20, 11, 10_000),
                ],
            })
            .expect("second snapshot");

        let hourly = tracker.hourly_savings();
        assert_eq!(hourly.len(), 3);
        assert_eq!(hourly[2].estimated_tokens_saved, 3_000);
        assert_eq!(hourly[2].total_tokens_sent, 2_400);
        assert!((hourly[2].actual_cost_usd - 1.2).abs() < 1e-9);
    }

    #[test]
    fn missing_optional_spend_fields_do_not_trigger_session_reset() {
        let mut tracker = make_tracker();

        tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(10),
                session_estimated_savings_usd: Some(1.0),
                session_estimated_tokens_saved: Some(1_000),
                session_savings_pct: Some(20.0),
                session_actual_cost_usd: Some(4.0),
                session_total_tokens_sent: Some(4_000),
                savings_history: Vec::new(),
            })
            .expect("first snapshot");

        let second = tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(11),
                session_estimated_savings_usd: Some(1.2),
                session_estimated_tokens_saved: Some(1_200),
                session_savings_pct: Some(20.0),
                session_actual_cost_usd: None,
                session_total_tokens_sent: None,
                savings_history: Vec::new(),
            })
            .expect("second snapshot");

        assert_eq!(second.lifetime_requests, 11);
    }

    #[test]
    fn overnight_inactivity_rolls_only_the_display_session() {
        let mut tracker = make_tracker();
        let now = Utc::now();
        let prior_activity = (now - chrono::Duration::hours(2))
            .with_timezone(&Local)
            .date_naive()
            .pred_opt()
            .expect("prior day")
            .and_hms_opt(23, 0, 0)
            .expect("valid time")
            .and_local_timezone(Local)
            .single()
            .expect("local timestamp")
            .with_timezone(&Utc);

        tracker.last_observation = Some(SavingsObservation {
            observed_at: now - chrono::Duration::minutes(5),
            last_activity_at: Some(prior_activity),
            session_requests: 10,
            session_estimated_savings_usd: 5.0,
            session_estimated_tokens_saved: 1_000,
            session_actual_cost_usd: 2.0,
            session_total_tokens_sent: 4_000,
            sent_is_forwarded: None,
        });
        tracker.session_requests = 10;
        tracker.session_estimated_savings_usd = 5.0;
        tracker.session_estimated_tokens_saved = 1_000;
        tracker.session_savings_pct = 20.0;
        tracker.lifetime_requests = 10;

        let snapshot = tracker
            .observe(&HeadroomDashboardStats {
                output_shaper_active: None,
                reread_tokens: None,
                reread_compressed_tokens: None,
                ccr_retrievals: None,
                learner_progress: None,
                output_reduction: None,
                tool_schema_tokens_saved: None,
                session_sent_is_forwarded: false,
                session_requests: Some(11),
                session_estimated_savings_usd: Some(5.5),
                session_estimated_tokens_saved: Some(1_100),
                session_savings_pct: Some(21.57),
                session_actual_cost_usd: Some(2.4),
                session_total_tokens_sent: Some(4_400),
                savings_history: Vec::new(),
            })
            .expect("snapshot");

        assert_eq!(snapshot.session_requests, 1);
        assert_eq!(snapshot.session_estimated_tokens_saved, 100);
        assert!((snapshot.session_estimated_savings_usd - 0.5).abs() < 1e-9);
        assert!((snapshot.session_savings_pct - 20.0).abs() < 1e-9);
        assert_eq!(snapshot.lifetime_requests, 11);
    }

    #[test]
    fn launch_profile_load_or_create_survives_corrupt_file() {
        let base_dir = std::env::temp_dir().join(format!(
            "headroom-launch-profile-test-{}",
            uuid::Uuid::new_v4()
        ));
        ensure_data_dirs(&base_dir).expect("create temp dirs");
        let path = crate::storage::config_file(&base_dir, "launch-profile.json");
        std::fs::write(&path, "").expect("write empty profile"); // RUST-1P: 0-byte file

        let (profile, persist_path) = super::LaunchProfile::load_or_create(&base_dir)
            .expect("must not fail on corrupt profile");
        assert_eq!(profile.launch_count, 1);
        assert!(matches!(
            profile.launch_experience,
            crate::models::LaunchExperience::FirstRun
        ));
        // The rewritten file parses again on the next launch.
        profile.persist_loaded(persist_path.as_deref());
        let (profile, _) = super::LaunchProfile::load_or_create(&base_dir).expect("reload");
        assert_eq!(profile.launch_count, 2);
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    /// RUST-D7: one hand-edited enum value must reset that field, not the
    /// profile. The counters next to it survive and the file is backed up.
    #[test]
    fn launch_profile_load_or_create_keeps_the_fields_next_to_an_unreadable_one() {
        let base_dir = std::env::temp_dir().join(format!(
            "headroom-launch-profile-test-{}",
            uuid::Uuid::new_v4()
        ));
        ensure_data_dirs(&base_dir).expect("create temp dirs");
        let path = crate::storage::config_file(&base_dir, "launch-profile.json");
        std::fs::write(
            &path,
            r#"{"launch_count": 7, "lifetime_requests": 3, "accepted_terms_version": 2,
                "upstream_override": {"mode": "custom", "base_url": "https://api.example.com"}}"#,
        )
        .expect("write profile");

        let (profile, persist_path) =
            super::LaunchProfile::load_or_create(&base_dir).expect("salvaged");
        assert_eq!(profile.launch_count, 8);
        assert_eq!(profile.lifetime_requests, 3);
        assert_eq!(profile.accepted_terms_version, 2);
        assert_eq!(
            profile.upstream_override,
            super::UpstreamOverride::default()
        );
        assert!(path.with_extension("json.salvaged").exists());
        // Loading alone writes nothing: a second launch loads the profile
        // before its single-instance hand-off exits it.
        let (unsaved, _) = super::LaunchProfile::load_or_create(&base_dir).expect("reload");
        assert_eq!(
            unsaved.launch_count, 8,
            "a load must not save its bumped count"
        );
        // The rewritten file parses cleanly on the next launch.
        profile.persist_loaded(persist_path.as_deref());
        let (profile, _) = super::LaunchProfile::load_or_create(&base_dir).expect("reload");
        assert_eq!(profile.launch_count, 9);
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn parse_launch_profile_salvaging_names_only_the_bad_fields() {
        let (profile, dropped) = super::parse_launch_profile_salvaging(
            br#"{"launch_count": 4, "upstream_override": {"mode": "custom"}, "setup_wizard_complete": "yes"}"#,
        )
        .expect("salvaged");
        assert_eq!(profile.launch_count, 4);
        assert!(!profile.setup_wizard_complete);
        let mut names: Vec<&str> = dropped
            .iter()
            .map(|entry| entry.split(' ').next().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["setup_wizard_complete", "upstream_override"]);
        assert!(
            dropped
                .iter()
                .any(|entry| entry.contains("unknown variant `custom`")),
            "{dropped:?}"
        );
        // Not JSON at all is still an error: the caller backs up and starts fresh.
        assert!(super::parse_launch_profile_salvaging(b"").is_err());
        assert!(super::parse_launch_profile_salvaging(b"{").is_err());
    }

    #[test]
    fn load_or_create_ignores_old_persisted_snapshot_schema() {
        let base_dir = std::env::temp_dir().join(format!(
            "headroom-savings-state-test-{}",
            uuid::Uuid::new_v4()
        ));
        ensure_data_dirs(&base_dir).expect("create temp dirs");

        std::fs::write(telemetry_file(&base_dir, "savings-records.jsonl"), "")
            .expect("write empty journal");
        let persisted = PersistedSavingsState {
            schema_version: 1,
            session_requests: 5,
            session_estimated_savings_usd: 0.9,
            session_estimated_tokens_saved: 900,
            session_savings_pct: 18.0,
            lifetime_requests: 12,
            lifetime_token_milestone_high_water: None,
            lifetime_tool_schema_tokens_saved: 0,
            tool_schema_daily_samples: std::collections::BTreeMap::new(),
            tool_schema_hourly_samples: std::collections::BTreeMap::new(),
            last_observation: Some(SavingsObservation {
                observed_at: Utc::now(),
                last_activity_at: Some(Utc::now()),
                session_requests: 5,
                session_estimated_savings_usd: 0.9,
                session_estimated_tokens_saved: 900,
                session_actual_cost_usd: 0.0,
                session_total_tokens_sent: 0,
                sent_is_forwarded: None,
            }),
            display_session_baseline: None,
            session_savings_history: Vec::new(),
            session_new_input_history: Vec::new(),
            session_hourly_buckets: std::collections::BTreeMap::new(),
            daily_savings: std::collections::BTreeMap::new(),
            hourly_savings: std::collections::BTreeMap::new(),
            output_daily_samples: std::collections::BTreeMap::new(),
            output_hourly_samples: std::collections::BTreeMap::new(),
            output_ab_daily_samples: std::collections::BTreeMap::new(),
            output_ab_hourly_samples: std::collections::BTreeMap::new(),
            last_output_estimator_tokens_saved: None,
            last_output_estimator_baseline_tokens: None,
            output_sample_series_version: OUTPUT_SAMPLE_SERIES_VERSION,
        };
        std::fs::write(
            config_file(&base_dir, "savings-state.json"),
            serde_json::to_vec_pretty(&persisted).expect("serialize persisted state"),
        )
        .expect("write persisted state");

        let tracker = SavingsTracker::load_or_create(&base_dir).expect("load tracker");
        assert_eq!(tracker.lifetime_token_milestone_high_water, 0);
        assert_eq!(tracker.lifetime_requests, 0);

        let _ = std::fs::remove_dir_all(base_dir);
    }

    /// #46: an unusable savings-state.json is still the only full copy of the
    /// user's history. savings-records.jsonl holds little more than each
    /// backend session's first-poll backfill, so rebuilding from it restored
    /// under 1% and re-fired earned milestones. Recovery salvages the
    /// format-agnostic fields from the unusable bytes instead, for an
    /// unparsable bucket and for a newer schema alike, and keeps the backup.
    #[test]
    fn savings_state_recovery_salvages_history_from_the_unusable_file() {
        for (schema_version, garbled_bucket, backup) in [
            (3, true, "json.corrupt"),
            (4, false, "json.schema-mismatch"),
        ] {
            let base_dir = temp_test_dir("headroom-savings-salvage");
            ensure_data_dirs(&base_dir).expect("create temp dirs");
            let tiny_backfill = SavingsRecord {
                schema_version: 7,
                day_key: "2026-09-01".into(),
                hour_key: "2026-09-01T09:00".into(),
                delta_requests: 3,
                delta_estimated_tokens_saved: 1_000,
                ..Default::default()
            };
            std::fs::write(
                telemetry_file(&base_dir, "savings-records.jsonl"),
                serde_json::to_string(&tiny_backfill).unwrap(),
            )
            .unwrap();
            let mut daily = serde_json::json!({
                "2026-08-31": {"estimated_tokens_saved": 700_000_000u64, "estimated_savings_usd": 900.0},
                "2026-09-01": {"estimated_tokens_saved": 690_000_000u64},
            });
            if garbled_bucket {
                // One bucket of the wrong type fails the whole typed parse.
                daily["2026-09-02"] = serde_json::json!({"estimated_tokens_saved": "garbled"});
            }
            let state_path = config_file(&base_dir, "savings-state.json");
            std::fs::write(
                &state_path,
                serde_json::json!({
                    "schemaVersion": schema_version,
                    "lifetimeRequests": 177_000,
                    "lifetimeTokenMilestoneHighWater": 1_390_000_000u64,
                    "dailySavings": daily,
                    "hourlySavings": {"2026-09-01T09:00": {"estimated_tokens_saved": 690_000_000u64}},
                })
                .to_string(),
            )
            .unwrap();

            let tracker = SavingsTracker::load_or_create(&base_dir).expect("load tracker");
            assert_eq!(
                tracker.lifetime_requests, 177_000,
                "schema {schema_version}"
            );
            assert_eq!(tracker.lifetime_token_milestone_high_water, 1_390_000_000);
            assert_eq!(tracker.daily_savings.len(), 2, "schema {schema_version}");
            assert_eq!(
                tracker.daily_savings["2026-09-01"].estimated_tokens_saved,
                690_000_000
            );
            assert_eq!(
                tracker.hourly_savings["2026-09-01T09:00"].estimated_tokens_saved,
                690_000_000
            );
            assert!(state_path.with_extension(backup).exists(), "{backup} kept");
            let _ = std::fs::remove_dir_all(&base_dir);
        }
    }

    /// #141: a read that fails twice on an existing launch-profile.json or
    /// savings-state.json (ENFILE, EIO: the RUST-5T shape) says nothing about
    /// the bytes. The session runs on defaults, and neither file is moved
    /// aside or written over, not at load and not by a later persist, so the
    /// next launch reads them intact.
    #[cfg(unix)]
    #[test]
    fn unreadable_launch_profile_and_savings_state_are_left_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let base_dir = temp_test_dir("headroom-unreadable-state");
        ensure_data_dirs(&base_dir).expect("create temp dirs");
        let profile_path = config_file(&base_dir, "launch-profile.json");
        let state_path = config_file(&base_dir, "savings-state.json");
        let files: [(&PathBuf, &[u8]); 2] = [
            (
                &profile_path,
                br#"{"launch_count": 40, "setup_wizard_complete": true, "accepted_terms_version": 2}"#,
            ),
            (&state_path, br#"{"schemaVersion": 3, "lifetimeRequests": 177000}"#),
        ];
        for (path, bytes) in files {
            std::fs::write(path, bytes).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        assert!(
            std::fs::read(&profile_path).is_err(),
            "file must really be unreadable, or this test proves nothing"
        );

        let state = AppState::new_in(base_dir.clone()).expect("degrades, never fails");
        assert_eq!(
            state.launch_profile.lock().accepted_terms_version,
            super::REQUIRED_TERMS_VERSION,
            "a returning user, not the terms gate"
        );
        assert_eq!(
            state.accepted_terms_version(),
            0,
            "an assumed acceptance is never reported to the server"
        );
        assert!(
            state.launch_profile.lock().setup_wizard_complete,
            "nor setup"
        );
        state.mark_terms_accepted(3);
        let _ = state.savings_tracker.lock().persist_state();

        for (path, bytes) in files {
            assert!(
                !path.with_extension("json.corrupt").exists(),
                "{} moved aside",
                path.display()
            );
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                std::fs::read(path).unwrap(),
                bytes,
                "{} written over",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&base_dir);
    }

    fn daily(date: &str, tokens: u64, usd: f64) -> DailySavingsPoint {
        DailySavingsPoint {
            date: date.to_string(),
            estimated_tokens_saved: tokens,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            estimated_savings_usd: usd,
            actual_cost_usd: 0.0,
            total_tokens_sent: 0,
            new_input_tokens: 0,
            output_savings_usd: 0.0,
            output_tokens_saved: 0,
            cache_read_tokens: None,
            cache_savings_usd: None,
            cache_read_cost_usd: None,
            output_sampled_tokens_saved: None,
            output_baseline_tokens: None,
            output_ab_tokens_saved: None,
            output_ab_baseline_tokens: None,
            utc_keyed: false,
        }
    }

    fn hourly(hour: &str, tokens: u64) -> HourlySavingsPoint {
        HourlySavingsPoint {
            hour: hour.to_string(),
            estimated_tokens_saved: tokens,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            estimated_savings_usd: 0.0,
            actual_cost_usd: 0.0,
            total_tokens_sent: 0,
            new_input_tokens: 0,
            by_provider: Vec::new(),
            output_savings_usd: 0.0,
            output_tokens_saved: 0,
            cache_read_tokens: None,
            cache_savings_usd: None,
            cache_read_cost_usd: None,
            output_sampled_tokens_saved: None,
            output_baseline_tokens: None,
            output_ab_tokens_saved: None,
            output_ab_baseline_tokens: None,
        }
    }

    #[test]
    fn ingest_native_rollups_writes_settled_days_only_and_is_idempotent() {
        let mut tracker = make_tracker();
        let cutoff = "2026-06-02";
        let today = "2026-06-16";
        let native_daily = vec![
            daily("2026-06-01", 999, 9.99), // pre-cutoff -> skipped
            daily("2026-06-10", 100, 1.0),  // settled -> ingested
            daily("2026-06-16", 500, 5.0),  // live UTC day -> archived as it grows
        ];
        let native_hourly = vec![
            hourly("2026-06-10T09:00", 40), // settled day -> ingested
            hourly("2026-06-16T09:00", 60), // today -> skipped
        ];

        assert!(tracker.ingest_native_rollups(&native_daily, &native_hourly, cutoff, today, today));

        let daily_dates: Vec<String> = tracker
            .daily_savings()
            .into_iter()
            .map(|p| p.date)
            .collect();
        assert_eq!(daily_dates, vec!["2026-06-10", "2026-06-16"]);
        let hourly_keys: Vec<String> = tracker
            .hourly_savings()
            .into_iter()
            .map(|p| p.hour)
            .collect();
        assert_eq!(hourly_keys, vec!["2026-06-10T09:00"]);

        // Re-ingesting identical data must not report a change (no needless persist).
        assert!(!tracker.ingest_native_rollups(
            &native_daily,
            &native_hourly,
            cutoff,
            today,
            today
        ));
    }

    #[test]
    fn ingest_native_rollups_archives_the_live_day_but_never_shrinks_it() {
        // The backend's history buffer can hold under 24h at heavy volume, so a
        // day that is only archived once it settles is already gone: it has
        // become the buffer's backfill bucket and drop_rollup_backfill removes
        // it. Archiving the live day as it accumulates is what makes yesterday
        // survive the wrap (2026-08-13 otherwise fell to $3.44).
        let mut tracker = make_tracker();
        let cutoff = "2026-06-02";
        let today = "2026-06-16";

        let mut live = daily("2026-06-16", 500, 5.0);
        live.total_tokens_sent = 10_000;
        assert!(tracker.ingest_native_rollups(&[live.clone()], &[], cutoff, today, today));

        // The tracker keys its own deltas by LOCAL day, so ahead of UTC it can
        // already hold hours this UTC bucket has not reached. A snapshot with
        // less spend must not replace what is archived.
        let mut smaller = daily("2026-06-16", 1, 0.01);
        smaller.total_tokens_sent = 9_000;
        assert!(!tracker.ingest_native_rollups(&[smaller], &[], cutoff, today, today));

        let point = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-16")
            .expect("live day archived");
        assert_eq!(point.estimated_tokens_saved, 500);

        // Grown since the last render -> take the newer value.
        let mut grown = daily("2026-06-16", 900, 9.0);
        grown.total_tokens_sent = 20_000;
        assert!(tracker.ingest_native_rollups(&[grown], &[], cutoff, today, today));
        let point = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-16")
            .expect("live day archived");
        assert_eq!(point.estimated_tokens_saved, 900);

        // Next day the backend drops it as the backfill bucket; the archive
        // still has the full-day value, so the merge no longer falls back to
        // the tracker's own partial observation.
        assert!(!tracker.ingest_native_rollups(&[], &[], cutoff, "2026-06-17", "2026-06-17"));
        let merged = merge_daily_savings(tracker.daily_savings(), vec![], cutoff, "2026-06-17");
        let day = merged
            .iter()
            .find(|p| p.date == "2026-06-16")
            .expect("archived day survives");
        assert_eq!(day.estimated_tokens_saved, 900);
    }

    #[test]
    fn ingest_native_rollups_keeps_archived_cache_coverage_when_checkpoints_age_out() {
        let mut tracker = make_tracker();
        let cutoff = "2026-06-02";

        // While the day's checkpoints are still inside the backend's history
        // ring, the derived cache deltas arrive and are archived.
        let mut covered = daily("2026-06-10", 100, 1.0);
        covered.total_tokens_sent = 10_000;
        covered.cache_read_tokens = Some(5_000);
        covered.cache_savings_usd = Some(0.9);
        let mut covered_hour = hourly("2026-06-10T09:00", 40);
        covered_hour.cache_read_tokens = Some(2_000);
        covered_hour.cache_savings_usd = Some(0.4);
        assert!(tracker.ingest_native_rollups(
            &[covered],
            &[covered_hour],
            cutoff,
            "2026-06-16",
            "2026-06-16"
        ));

        // Later the checkpoints age out of the ring and the same buckets
        // re-derive as None. The archived coverage must survive, and an
        // otherwise-identical snapshot must not report a change.
        let mut uncovered = daily("2026-06-10", 100, 1.0);
        uncovered.total_tokens_sent = 10_000;
        assert!(!tracker.ingest_native_rollups(
            &[uncovered],
            &[hourly("2026-06-10T09:00", 40)],
            cutoff,
            "2026-06-16",
            "2026-06-16"
        ));

        // While trimming eats the day, re-derivations still return Some but
        // with shrinking coverage. Settled buckets are frozen at the first
        // archived value, so the worse re-derivation must not overwrite.
        let mut partial = daily("2026-06-10", 100, 1.0);
        partial.total_tokens_sent = 10_000;
        partial.cache_read_tokens = Some(1_000);
        partial.cache_savings_usd = Some(0.2);
        let mut partial_hour = hourly("2026-06-10T09:00", 40);
        partial_hour.cache_read_tokens = Some(500);
        partial_hour.cache_savings_usd = Some(0.1);
        assert!(!tracker.ingest_native_rollups(
            &[partial],
            &[partial_hour],
            cutoff,
            "2026-06-16",
            "2026-06-16"
        ));

        let day = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-10")
            .expect("archived day");
        assert_eq!(day.cache_read_tokens, Some(5_000));
        assert_eq!(day.cache_savings_usd, Some(0.9));
        let hour = tracker
            .hourly_savings()
            .into_iter()
            .find(|p| p.hour == "2026-06-10T09:00")
            .expect("archived hour");
        assert_eq!(hour.cache_read_tokens, Some(2_000));
        assert_eq!(hour.cache_savings_usd, Some(0.4));

        // The live UTC day is the opposite: its derivation grows with the
        // day, so the fresh value wins over the previously archived one.
        let mut live = daily("2026-06-16", 10, 0.1);
        live.total_tokens_sent = 1_000;
        live.cache_read_tokens = Some(100);
        live.cache_savings_usd = Some(0.01);
        assert!(tracker.ingest_native_rollups(&[live], &[], cutoff, "2026-06-16", "2026-06-16"));
        let mut live_grown = daily("2026-06-16", 20, 0.2);
        live_grown.total_tokens_sent = 2_000;
        live_grown.cache_read_tokens = Some(300);
        live_grown.cache_savings_usd = Some(0.03);
        assert!(tracker.ingest_native_rollups(
            &[live_grown],
            &[],
            cutoff,
            "2026-06-16",
            "2026-06-16"
        ));
        let today = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-16")
            .expect("live day archived");
        assert_eq!(today.cache_read_tokens, Some(300));
        assert_eq!(today.cache_savings_usd, Some(0.03));
    }

    #[test]
    fn ingest_native_rollups_overwrites_stale_tracker_value_with_authoritative() {
        let mut tracker = make_tracker();
        // A prior, approximate self-observed value for a settled day.
        assert!(tracker.ingest_native_rollups(
            &[daily("2026-06-10", 50, 0.5)],
            &[],
            "2026-06-02",
            "2026-06-16",
            "2026-06-16",
        ));
        // Backend reports the authoritative (different) value -> overwrite + change.
        assert!(tracker.ingest_native_rollups(
            &[daily("2026-06-10", 100, 1.0)],
            &[],
            "2026-06-02",
            "2026-06-16",
            "2026-06-16",
        ));
        let point = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-10")
            .expect("settled day present");
        assert_eq!(point.estimated_tokens_saved, 100);
    }

    #[test]
    fn ingest_native_rollups_keeps_local_spend_when_backend_rollup_desynced() {
        // RUST-4S: a backend rollup that reports savings but zero tokens/cost
        // must not overwrite a settled local bucket that recorded real spend,
        // or the zero-spend anomaly probe fires on a false positive.
        let mut tracker = make_tracker();
        tracker.add_daily_delta("2026-06-10", 1.0, 100, 2.5, 5000, 0);

        // Desynced backend point for the same day: savings, no spend.
        let desynced = tracker.ingest_native_rollups(
            &[daily("2026-06-10", 200, 3.0)],
            &[],
            "2026-06-02",
            "2026-06-16",
            "2026-06-16",
        );
        assert!(!desynced, "desynced rollup must be skipped, not applied");

        let point = tracker
            .daily_savings()
            .into_iter()
            .find(|p| p.date == "2026-06-10")
            .expect("local spend day preserved");
        assert_eq!(point.total_tokens_sent, 5000);
        assert_eq!(point.actual_cost_usd, 2.5);
    }

    #[test]
    fn ingest_native_rollups_leaves_days_absent_from_native_untouched() {
        // Guards the integrity property: once the trimmed boundary bucket is
        // dropped by the parser it is absent from `native`, so ingestion must
        // never clobber the good value archived on the prior render.
        let mut tracker = make_tracker();
        assert!(tracker.ingest_native_rollups(
            &[daily("2026-06-10", 100, 1.0)],
            &[],
            "2026-06-02",
            "2026-06-16",
            "2026-06-16",
        ));
        // Next render: June 10 is now the dropped boundary (absent); only the
        // newer settled day arrives.
        assert!(tracker.ingest_native_rollups(
            &[daily("2026-06-11", 70, 0.7)],
            &[],
            "2026-06-02",
            "2026-06-16",
            "2026-06-16",
        ));
        let by_date: std::collections::BTreeMap<String, u64> = tracker
            .daily_savings()
            .into_iter()
            .map(|p| (p.date, p.estimated_tokens_saved))
            .collect();
        assert_eq!(by_date.get("2026-06-10"), Some(&100)); // preserved
        assert_eq!(by_date.get("2026-06-11"), Some(&70)); // newly archived
    }

    // merge_daily_savings

    #[test]
    fn merge_daily_tracker_preferred_before_cutoff() {
        let tracker = vec![daily("2026-04-13", 500, 1.0)];
        let history = vec![daily("2026-04-13", 999, 2.0)];
        let result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        // tracker wins pre-cutoff
        assert_eq!(result[0].estimated_tokens_saved, 500);
    }

    #[test]
    fn merge_daily_history_preferred_on_and_after_cutoff() {
        let tracker = vec![daily("2026-04-20", 100, 0.5)];
        let history = vec![daily("2026-04-20", 800, 2.0)];
        let result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        // history wins on cutoff date
        assert_eq!(result[0].estimated_tokens_saved, 800);
    }

    #[test]
    fn merge_daily_keeps_local_new_input_when_history_wins() {
        // Backend rollups carry no new-input dimension. If history winning the
        // bucket dropped the locally-sampled value, every poll would wipe the
        // new-input rate's coverage for the day the user is looking at.
        let tracker = vec![DailySavingsPoint {
            new_input_tokens: 4_000,
            ..daily("2026-04-20", 100, 0.5)
        }];
        let history = vec![daily("2026-04-20", 800, 2.0)];
        let result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].estimated_tokens_saved, 800);
        assert_eq!(result[0].new_input_tokens, 4_000);
    }

    #[test]
    fn merge_daily_prefers_tracker_when_history_has_savings_but_zero_spend() {
        // Backend rollup desync: savings recorded, tokens/cost zero (RUST-3S/3V).
        let history = vec![daily("2026-04-21", 800, 2.0)];
        let tracker = vec![DailySavingsPoint {
            date: "2026-04-21".to_string(),
            estimated_tokens_saved: 400,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            estimated_savings_usd: 1.5,
            actual_cost_usd: 9.0,
            total_tokens_sent: 123_456,
            new_input_tokens: 0,
            output_savings_usd: 0.0,
            output_tokens_saved: 0,
            cache_read_tokens: None,
            cache_savings_usd: None,
            cache_read_cost_usd: None,
            output_sampled_tokens_saved: None,
            output_baseline_tokens: None,
            output_ab_tokens_saved: None,
            output_ab_baseline_tokens: None,
            utc_keyed: false,
        }];
        let result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        // Tracker point (with real spend) wins over the desynced history point.
        assert_eq!(result[0].total_tokens_sent, 123_456);
        assert_eq!(result[0].actual_cost_usd, 9.0);
    }

    #[test]
    fn merge_daily_keeps_history_when_zero_spend_but_tracker_also_lacks_spend() {
        // No real spend anywhere -> nothing to fall back to; history is kept as-is.
        let history = vec![daily("2026-04-21", 800, 2.0)];
        let tracker = vec![daily("2026-04-21", 100, 0.5)];
        let result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].estimated_tokens_saved, 800);
        assert_eq!(result[0].total_tokens_sent, 0);
    }

    #[test]
    fn merge_daily_fallback_when_only_tracker_has_post_cutoff_day() {
        let tracker = vec![daily("2026-04-21", 300, 1.2)];
        let result = merge_daily_savings(tracker, vec![], "2026-04-20", "2026-04-30");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].estimated_tokens_saved, 300);
    }

    #[test]
    fn merge_daily_drops_history_pre_cutoff() {
        // Pre-cutoff is tracker-only: empty tracker + pre-cutoff history => no entry.
        // This protects against pre-v6 schema drift leaking into the graph.
        let history = vec![daily("2026-04-10", 400, 1.5)];
        let result = merge_daily_savings(vec![], history, "2026-04-20", "2026-04-30");
        assert!(result.is_empty());
    }

    #[test]
    fn merge_daily_combines_days_from_both_sources() {
        let tracker = vec![daily("2026-04-10", 200, 0.8), daily("2026-04-13", 300, 1.0)];
        let history = vec![daily("2026-04-20", 500, 2.0), daily("2026-04-21", 600, 2.5)];
        let mut result = merge_daily_savings(tracker, history, "2026-04-20", "2026-04-30");
        result.sort_by(|a, b| a.date.cmp(&b.date));
        assert_eq!(result.len(), 4);
        assert_eq!(result[0].date, "2026-04-10");
        assert_eq!(result[3].date, "2026-04-21");
    }

    #[test]
    fn merge_daily_skips_a_local_day_ahead_of_the_live_utc_bucket() {
        // UTC+10 at local 09:00 on the 30th is 23:00Z on the 29th: the
        // tracker's local "30th" holds hours that history's live UTC "29th"
        // already counts. Gap-filling it counted the morning twice.
        let tracker = vec![daily("2026-09-29", 100, 0.5), daily("2026-09-30", 300, 1.5)];
        let history = vec![daily("2026-09-29", 1_000, 5.0)];
        let merged = merge_daily_savings(tracker.clone(), history, "2026-06-02", "2026-09-29");
        let lifetime: u64 = merged.iter().map(|p| p.estimated_tokens_saved).sum();
        assert_eq!(lifetime, 1_000);

        // No live UTC bucket yet: nothing else holds those hours, keep them.
        let stale_history = vec![daily("2026-09-28", 50, 0.2)];
        let merged = merge_daily_savings(tracker, stale_history, "2026-06-02", "2026-09-29");
        assert!(merged.iter().any(|p| p.date == "2026-09-30"));
    }

    #[test]
    fn rollup_days_report_a_utc_day_end_even_with_local_new_input() {
        // The rollup won the bucket and the tracker added its local new-input
        // sample; that used to stamp a LOCAL midnight on a UTC day, which the
        // server's trial usage-day count compares against the trial start.
        let history = HeadroomSavingsHistoryResponse {
            daily: vec![HeadroomSavingsRollupPoint {
                timestamp: "2026-09-08T00:00:00Z".parse().unwrap(),
                tokens_saved: 800,
                compression_savings_usd_delta: 2.0,
                total_input_tokens_delta: 10_000,
                total_input_cost_usd_delta: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let tracker = vec![DailySavingsPoint {
            new_input_tokens: 4_000,
            ..daily("2026-09-08", 100, 0.5)
        }];
        let merged =
            merge_daily_savings(tracker, history.daily_savings(), "2026-06-02", "2026-09-08");
        let ends: Vec<_> = crate::recent_savings_days(&merged)
            .into_iter()
            .map(|day| day.day_ends_at.map(|at| at.to_rfc3339()))
            .collect();
        assert_eq!(ends, [Some("2026-09-09T00:00:00+00:00".to_string())]);

        // Archived rollups keep the UTC keying once history trims them.
        let mut archive = make_tracker();
        assert!(archive.ingest_native_rollups(
            &history.daily_savings(),
            &[],
            "2026-06-02",
            "2026-09-09",
            "2026-09-09",
        ));
        assert!(archive.daily_savings()[0].utc_keyed);
    }

    #[test]
    fn native_hourly_sums_the_repeated_dst_fall_back_hour() {
        // US Eastern, 2026-11-01: 05:00Z is 01:00 EDT and 06:00Z is 01:00 EST.
        let fall_back: DateTime<Utc> = "2026-11-01T06:00:00Z".parse().unwrap();
        let eastern = |at: DateTime<Utc>| {
            let hours_west = if at < fall_back { 4 } else { 5 };
            let offset = chrono::FixedOffset::west_opt(hours_west * 3600).unwrap();
            at.with_timezone(&offset)
                .format("%Y-%m-%dT%H:00")
                .to_string()
        };
        let point = |at: &str, tokens: u64, provider: &str| HeadroomSavingsRollupPoint {
            timestamp: at.parse().unwrap(),
            tokens_saved: tokens,
            compression_savings_usd_delta: tokens as f64 / 100.0,
            output_tokens_saved_delta: tokens,
            cache_read_tokens_delta: Some(tokens),
            by_provider: vec![ProviderRollupDelta {
                provider: provider.into(),
                tokens_saved: tokens,
                ..Default::default()
            }],
            ..Default::default()
        };
        let history = HeadroomSavingsHistoryResponse {
            hourly: vec![
                point("2026-11-01T04:00:00Z", 1, "anthropic"),
                point("2026-11-01T05:00:00Z", 10, "anthropic"),
                point("2026-11-01T06:00:00Z", 20, "openai"),
            ],
            ..Default::default()
        };
        let hours = history.hourly_savings_keyed(eastern);
        let keys: Vec<&str> = hours.iter().map(|p| p.hour.as_str()).collect();
        assert_eq!(keys, ["2026-11-01T00:00", "2026-11-01T01:00"]);
        let repeated = &hours[1];
        assert_eq!(repeated.estimated_tokens_saved, 30);
        assert!((repeated.estimated_savings_usd - 0.30).abs() < 1e-9);
        assert_eq!(repeated.output_tokens_saved, 30);
        assert_eq!(repeated.cache_read_tokens, Some(30));
        assert_eq!(repeated.by_provider.len(), 2);
    }

    // merge_hourly_savings

    #[test]
    fn merge_hourly_tracker_preferred_before_cutoff() {
        let tracker = vec![hourly("2026-04-13T10:00", 500)];
        let history = vec![hourly("2026-04-13T10:00", 999)];
        let result = merge_hourly_savings(tracker, history, "2026-04-20T00:00");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].estimated_tokens_saved, 500);
    }

    #[test]
    fn merge_hourly_history_preferred_on_and_after_cutoff() {
        let tracker = vec![hourly("2026-04-20T09:00", 100)];
        let history = vec![hourly("2026-04-20T09:00", 800)];
        let result = merge_hourly_savings(tracker, history, "2026-04-20T00:00");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].estimated_tokens_saved, 800);
    }

    #[test]
    fn merge_hourly_drops_history_pre_cutoff() {
        // Pre-cutoff is tracker-only: empty tracker + pre-cutoff history => no entries.
        let tracker: Vec<HourlySavingsPoint> = vec![];
        let history = vec![
            hourly("2026-04-13T09:00", 400),
            hourly("2026-04-13T10:00", 600),
        ];
        let result = merge_hourly_savings(tracker, history, "2026-04-20T00:00");
        assert!(result.is_empty());
    }

    #[test]
    fn tracker_observe_called_updates_hourly_savings_even_with_history_present() {
        // Regression: tracker.observe() must be called regardless of whether native
        // history is available, so that hourly buckets stay current.
        let today = chrono::Local::now();
        let hp = |hour: u32, total: u64| -> HeadroomSavingsHistoryPoint {
            history_point_at(today.year(), today.month(), today.day(), hour, total)
        };
        let mut tracker = make_tracker();

        // First observation: 1_000 tokens saved, history shows 0→1_000 across hours 9→10.
        tracker.observe(&HeadroomDashboardStats {
            output_shaper_active: None,
            reread_tokens: None,
            reread_compressed_tokens: None,
            ccr_retrievals: None,
            learner_progress: None,
            output_reduction: None,
            tool_schema_tokens_saved: None,
            session_sent_is_forwarded: false,
            session_requests: Some(1),
            session_estimated_savings_usd: Some(1.0),
            session_estimated_tokens_saved: Some(1_000),
            session_savings_pct: Some(30.0),
            session_actual_cost_usd: Some(0.5),
            session_total_tokens_sent: Some(3_000),
            savings_history: vec![hp(9, 0), hp(10, 1_000)],
        });
        let total_first: u64 = tracker
            .hourly_savings()
            .iter()
            .map(|p| p.estimated_tokens_saved)
            .sum();

        // Second observation: 3_000 tokens saved, history adds hour 11.
        tracker.observe(&HeadroomDashboardStats {
            output_shaper_active: None,
            reread_tokens: None,
            reread_compressed_tokens: None,
            ccr_retrievals: None,
            learner_progress: None,
            output_reduction: None,
            tool_schema_tokens_saved: None,
            session_sent_is_forwarded: false,
            session_requests: Some(3),
            session_estimated_savings_usd: Some(3.0),
            session_estimated_tokens_saved: Some(3_000),
            session_savings_pct: Some(30.0),
            session_actual_cost_usd: Some(1.5),
            session_total_tokens_sent: Some(9_000),
            savings_history: vec![hp(9, 0), hp(10, 1_000), hp(11, 3_000)],
        });
        let total_second: u64 = tracker
            .hourly_savings()
            .iter()
            .map(|p| p.estimated_tokens_saved)
            .sum();

        assert!(
            total_second > total_first,
            "hourly savings should grow with each observe call: first={total_first} second={total_second}"
        );
    }

    fn idle_progress() -> BootstrapProgress {
        BootstrapProgress {
            running: false,
            complete: false,
            failed: false,
            current_step: String::new(),
            message: String::new(),
            current_step_eta_seconds: 0,
            overall_percent: 0,
        }
    }

    #[test]
    fn begin_bootstrap_skips_install_when_python_already_installed() {
        let (next, start) = begin_bootstrap_transition(&idle_progress(), true);
        assert_eq!(start, Some(true));
        assert!(!next.complete);
        assert!(next.running);
        assert!(!next.failed);
        assert_eq!(next.current_step, "Starting Headroom");
    }

    #[test]
    fn begin_bootstrap_starts_when_python_missing() {
        let (next, start) = begin_bootstrap_transition(&idle_progress(), false);
        assert_eq!(start, Some(false));
        assert!(next.running);
        assert!(!next.complete);
        assert!(!next.failed);
        assert_eq!(next.overall_percent, 2);
    }

    #[test]
    fn begin_bootstrap_joins_a_running_install() {
        let running = BootstrapProgress {
            running: true,
            overall_percent: 42,
            ..idle_progress()
        };
        let (next, start) = begin_bootstrap_transition(&running, false);
        assert_eq!(start, None);
        // The running install's progress is kept, not reset to 2%.
        assert_eq!(next.overall_percent, 42);
        assert!(next.running);
    }

    #[test]
    fn begin_bootstrap_keeps_proxy_starting_after_runtime_is_published() {
        let running = BootstrapProgress {
            running: true,
            current_step: "Starting Headroom".into(),
            overall_percent: 95,
            ..idle_progress()
        };
        let (next, _) = begin_bootstrap_transition(&running, true);
        assert!(next.running);
        assert!(!next.complete);
        assert_eq!(next.current_step, "Starting Headroom");
        assert_eq!(next.overall_percent, 95);
    }

    #[test]
    fn begin_bootstrap_after_failure_restarts_cleanly() {
        let failed = BootstrapProgress {
            failed: true,
            overall_percent: 50,
            message: "boom".into(),
            ..idle_progress()
        };
        let (next, start) = begin_bootstrap_transition(&failed, false);
        assert_eq!(start, Some(false));
        assert!(next.running);
        assert!(!next.failed);
        assert_eq!(next.overall_percent, 2);
    }

    #[test]
    fn apply_step_normalizes_into_running_state() {
        let failed = BootstrapProgress {
            failed: true,
            ..idle_progress()
        };
        let next = apply_bootstrap_step(
            &failed,
            BootstrapStepUpdate {
                step: "Downloading Python",
                message: "Fetching runtime".into(),
                eta_seconds: 30,
                percent: 40,
            },
        );
        assert!(next.running);
        assert!(!next.failed);
        assert!(!next.complete);
        assert_eq!(next.current_step, "Downloading Python");
        assert_eq!(next.overall_percent, 40);
        assert_eq!(next.current_step_eta_seconds, 30);
    }

    #[test]
    fn complete_state_pins_to_full_progress() {
        let next = bootstrap_complete_state();
        assert!(next.complete);
        assert!(!next.running);
        assert!(!next.failed);
        assert_eq!(next.overall_percent, 100);
    }

    #[test]
    fn failed_state_preserves_current_percent_with_min_of_one() {
        let current = BootstrapProgress {
            running: true,
            overall_percent: 72,
            ..idle_progress()
        };
        let next = bootstrap_failed_state(&current, "download error".into());
        assert!(next.failed);
        assert!(!next.running);
        assert!(!next.complete);
        assert_eq!(next.overall_percent, 72);
        assert_eq!(next.message, "download error");
    }

    #[test]
    fn failed_state_floors_zero_percent_to_one() {
        let next = bootstrap_failed_state(&idle_progress(), "early failure".into());
        assert_eq!(next.overall_percent, 1);
        assert!(next.failed);
    }

    #[test]
    fn support_tier_for_platform_marks_linux_experimental() {
        assert_eq!(support_tier_for_platform("linux"), "experimental");
        assert_eq!(support_tier_for_platform("windows"), "stable");
        assert_eq!(support_tier_for_platform("macos"), "stable");
    }
}
