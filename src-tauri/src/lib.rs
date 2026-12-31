mod activity_facts;
mod analytics;
mod backend_port;
mod bearer;
mod claude_cli;
mod claude_statusline;
mod claude_wrapper;
mod client_adapters;
mod device;
mod env_fault;
mod keychain;
mod logging;
mod memory_scrubber;
mod models;
mod output_savings;
mod port_conflict;
mod pricing;
mod proc;
mod proxy_intercept;
mod savings_canary;
mod state;
mod storage;
mod tip_signals;
mod tool_manager;
mod upstream_override;
mod usage_counters;
mod vscode_statusbar;
#[cfg(windows)]
mod winproc;
mod wsl_probe;

/// Cross-module lock for tests that repoint $HOME / $CODEX_HOME. Env vars are
/// process-global, so home-mutating tests in different modules (client_adapters
/// TestHome, tool_manager HomeGuard) must serialize on one shared lock or a
/// guard drop can restore the real HOME mid-test and leak writes into the
/// developer's real agent configs.
#[cfg(test)]
pub(crate) mod test_env_lock {
    pub(crate) static HOME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Hold this for the whole time `$HOME` is swapped. Tests that only READ
    /// the home dir need it too: `logging::scrub_home` and everything behind
    /// `dirs::home_dir()` resolve it at call time, so an unlocked swapper in
    /// another module makes their assertion silently vacuous -- and
    /// `device.rs` removes `$HOME` outright, which turns the scrub into a
    /// no-op and fails the test outright.
    pub(crate) fn lock_home() -> std::sync::MutexGuard<'static, ()> {
        HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use chrono::{Local, Utc};
use serde::Serialize;
use serde_json::json;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
#[cfg(target_os = "macos")]
use tauri::ActivationPolicy;
use tauri::{
    AppHandle, PhysicalPosition, PhysicalSize, Position, Rect, State, Window, WindowEvent,
};
use tauri::{Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::models::{
    ActivityFeedResponse, BillingPeriod, BootstrapFailureReport, BootstrapProgress,
    ClaudeAccountProfile, ClaudeCodeProject, ClaudePlanUsage, ClaudeUsage, ClientConnectorStatus,
    ClientSetupResult, CodexRateLimitSnapshot, DailySavingsPoint, DashboardState,
    HeadroomAuthCodeRequest, HeadroomLearnPrereqStatus, HeadroomLearnStatus, HeadroomPricingStatus,
    HeadroomSubscriptionTier, LabeledPlanWindow, PlanWindow, RuntimeStatus, RuntimeUpgradeProgress,
    TransformationFeedResponse,
};
use crate::state::AppState;

const UPDATER_PUBLIC_KEY: Option<&str> = option_env!("HEADROOM_UPDATER_PUBLIC_KEY");
const UPDATER_ENDPOINTS: Option<&str> = option_env!("HEADROOM_UPDATER_ENDPOINTS");
const UPDATER_STAGING_ENDPOINTS: Option<&str> = option_env!("HEADROOM_UPDATER_STAGING_ENDPOINTS");
const SENTRY_DSN: Option<&str> = option_env!("HEADROOM_SENTRY_DSN");
const DEFAULT_UPDATER_PUBLIC_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDk3QkUyNEU0MjVBMkRDM0MKUldRODNLSWw1Q1MrbC93MitlYTVoUXViSXJQNGVQWDdBRXA0Qkl4WGtpSEttNm5YTDB3QWtncEoK";
const DEFAULT_UPDATER_ENDPOINT: &str =
    "https://github.com/gglucass/headroom-desktop/releases/latest/download/latest.json";
/// Cadence of the background pricing loop. It only fetches when nothing
/// else (the webview poll, a deep link) has in the last interval, so a
/// healthy app adds no backend load; a stalled webview still gets a
/// pricing verdict applied within this window. Doubles as the liveness
/// ping (was 6h read-only; a hidden window's poll can stall under App
/// Nap, and nothing else applied the trial wall to a running app).
const PRICING_LOOP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const BETA_CHANNEL_ENV: &str = "HEADROOM_BETA_CHANNEL";
const BETA_CHANNEL_SENTINEL: &str = "beta_channel";
const AUTOSTART_LAUNCH_ARG: &str = "--autostart";
/// Headless revert of Headroom's edits to other tools, for package managers that
/// can run a command before deleting the bundle. See `handle_uninstall_flag`.
const UNINSTALL_LAUNCH_ARG: &str = "--uninstall";
/// The crash guard's launch argument. See `handle_crash_guard_flag`.
const CRASH_GUARD_ARG: &str = "--crash-guard";
const HEADROOM_DASHBOARD_URL: &str = "http://127.0.0.1:6767/dashboard";
const MAIN_WINDOW_WIDTH: u32 = 760;
const MAIN_WINDOW_HEIGHT: u32 = 560;
/// Extra window height for the platforms that render the preview-build notice
/// (two wrapped 11px/1.4 lines plus the banner's gap) and reserve real layout
/// width for their scrollbars, which wraps text elsewhere too. Applied to the
/// main window and the launcher: both are fixed-size and both size their copy
/// off 100vh, so the same wider-font/narrower-viewport reflow overflows them.
#[cfg(not(target_os = "macos"))]
const PREVIEW_NOTICE_EXTRA_HEIGHT: u32 = 72;
/// The dashboard's logical size there, also its minimum once resizable.
#[cfg(not(target_os = "macos"))]
const MAIN_WINDOW_DEFAULT_SIZE: (f64, f64) = (
    MAIN_WINDOW_WIDTH as f64,
    (MAIN_WINDOW_HEIGHT + PREVIEW_NOTICE_EXTRA_HEIGHT) as f64,
);
/// Mirrors the `launcher` entry in tauri.conf.json.
#[cfg(not(target_os = "macos"))]
const LAUNCHER_WINDOW_WIDTH: u32 = 760;
#[cfg(not(target_os = "macos"))]
const LAUNCHER_WINDOW_HEIGHT: u32 = 540;
const TRAY_WINDOW_VERTICAL_GAP: i32 = 10;
const MAIN_WINDOW_BLUR_HIDE_DELAY_MS: u64 = 150;

type InstallPendingUpdateFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "phase")]
enum AppUpdateProgress {
    #[serde(rename = "downloading")]
    Downloading { downloaded: u64, total: Option<u64> },
    #[serde(rename = "installing")]
    Installing,
}

const APP_UPDATE_PROGRESS_EVENT: &str = "app-update://progress";

type AppUpdateProgressEmitter = Arc<dyn Fn(AppUpdateProgress) + Send + Sync + 'static>;

#[cfg(test)]
fn noop_app_update_progress_emitter() -> AppUpdateProgressEmitter {
    Arc::new(|_| {})
}

trait InstallableAppUpdate: Send {
    fn metadata(&self) -> AvailableAppUpdate;
    #[cfg(target_os = "macos")]
    fn bundle_path(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn install(self, progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture;
}

struct TauriPendingUpdate(Update);

impl InstallableAppUpdate for TauriPendingUpdate {
    #[cfg(target_os = "macos")]
    fn bundle_path(&self) -> Option<std::path::PathBuf> {
        current_app_bundle_path()
    }

    fn metadata(&self) -> AvailableAppUpdate {
        let published_at = self.0.date.as_ref().and_then(|date| {
            date.format(&time::format_description::well_known::Rfc3339)
                .ok()
        });

        AvailableAppUpdate {
            current_version: self.0.current_version.clone(),
            version: self.0.version.clone(),
            published_at,
            notes: self.0.body.clone(),
        }
    }

    fn install(self, progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
        Box::pin(async move {
            let downloaded = Arc::new(AtomicU64::new(0));
            let on_chunk_downloaded = Arc::clone(&downloaded);
            let on_chunk_progress = Arc::clone(&progress);
            let on_finish_progress = Arc::clone(&progress);
            self.0
                .download_and_install(
                    move |chunk_len, content_length| {
                        let total = on_chunk_downloaded
                            .fetch_add(chunk_len as u64, Ordering::Relaxed)
                            + chunk_len as u64;
                        on_chunk_progress(AppUpdateProgress::Downloading {
                            downloaded: total,
                            total: content_length,
                        });
                    },
                    move || {
                        on_finish_progress(AppUpdateProgress::Installing);
                    },
                )
                .await
                .map_err(|err| match &err {
                    // tar's unpack error displays only "failed to unpack `X`
                    // into `Y`"; the io error that stopped it (a full disk,
                    // RUST-S4) is its source.
                    tauri_plugin_updater::Error::Io(io) => match std::error::Error::source(io) {
                        Some(cause) => format!("{err}: {cause}"),
                        None => err.to_string(),
                    },
                    _ => err.to_string(),
                })
        })
    }
}

struct PendingAppUpdate<U = TauriPendingUpdate> {
    pending: Mutex<Option<U>>,
    staged_version: Mutex<Option<String>>,
}

impl<U> PendingAppUpdate<U> {
    fn new(pending: Option<U>) -> Self {
        Self {
            pending: Mutex::new(pending),
            staged_version: Mutex::new(None),
        }
    }
}

#[derive(Debug, Clone)]
struct ReleaseUpdaterConfig {
    pubkey: String,
    endpoints: Vec<reqwest::Url>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AppUpdateConfiguration {
    enabled: bool,
    current_version: String,
    endpoint_count: usize,
    configuration_error: Option<String>,
    beta_channel_enabled: bool,
    // Whether the frontend may stage updates with no click. Only a macOS
    // bundle or a Linux AppImage that it and its folder can replace without
    // admin rights qualifies: see silent_install_supported.
    silent_install_supported: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AvailableAppUpdate {
    current_version: String,
    version: String,
    published_at: Option<String>,
    notes: Option<String>,
}

static ZERO_SPEND_ALERT_FIRED: AtomicBool = AtomicBool::new(false);
static ZERO_SAVINGS_ALERT_FIRED: AtomicBool = AtomicBool::new(false);

// Once per process, like the intercept's `first_optimized_request` beacon:
// re-fires every launch until a send lands (server is first-write-wins), so
// one failed POST delays the funnel step instead of losing it forever.
static FIRST_SAVINGS_FUNNEL_REPORTED: AtomicBool = AtomicBool::new(false);

// Set when the watchdog has captured a Sentry event for the current "down
// episode". Reset whenever the proxy is observed reachable again, so a
// subsequent crash re-fires.
static WATCHDOG_DOWN_CAPTURED: AtomicBool = AtomicBool::new(false);

// Set after the first port-conflict start failure has been captured this
// session. Subsequent in-session port conflicts stay silent so the dashboard
// doesn't drown in the sleep/wake / kill -9 race noise.
static PORT_CONFLICT_CAPTURED: AtomicBool = AtomicBool::new(false);

// Same once-per-session shape as PORT_CONFLICT_CAPTURED, for a runtime the
// machine's security policy refuses to execute at all. See
// `capture_headroom_start_failure`.
static ENDPOINT_PROTECTION_CAPTURED: AtomicBool = AtomicBool::new(false);

// Same shape again, for a Windows host that refuses the runtime a loopback
// socket (WSAEACCES, WinError 10013). See `capture_headroom_start_failure`.
static LOOPBACK_SOCKET_DENIED_CAPTURED: AtomicBool = AtomicBool::new(false);

// Guards the quit-time `clear_client_setups()` so it runs at most once per
// process. The exit handler fires for both `ExitRequested` and `Exit`, and a
// second `clear_client_setups()` call is destructive: its `disable_client_setup`
// loop wipes `remembered_clients` and then skips the snapshot re-save because
// `configured_clients` is already empty, leaving nothing for the next launch's
// `restore_client_setups()` to bring back.
static EXIT_CLEAR_DONE: AtomicBool = AtomicBool::new(false);

// Same for the quit-time backend stop. Quit, restart and uninstall stop the
// backend before `app.exit(0)`, and the exit handler then fires for both
// `ExitRequested` and `Exit`. Every repeat found no child but still ran the
// full orphan sweep on the UI thread, three PowerShell CIM queries on Windows,
// so one quit spawned PowerShell up to nine times in a row.
static EXIT_STOP_DONE: AtomicBool = AtomicBool::new(false);

// Set at the start of every exit path (settings/tray quit, Cmd-Q / dock quit,
// restart_app) BEFORE stop_headroom runs. The proxy watchdog polls every 5s
// and restarts an unreachable backend; without this flag a probe that races
// exit teardown respawns the backend stop_headroom just killed, leaving an
// orphaned Python proxy holding the port against the next launch (observed:
// "watchdog: ... attempting restart" logged 1s into quit teardown).
// Checked at the watchdog loop top and inside ensure_headroom_running, the
// choke point every respawn path routes through.
pub(crate) static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

// Spend fields (actual_cost_usd, total_tokens_sent) were added to SavingsRecord in
// schema v6, shipped in 0.2.40 on 2026-04-13. Records written before that date
// deserialize those fields as 0 via #[serde(default)], producing false positives.
const SPEND_SCHEMA_CUTOFF_DATE: &str = "2026-04-13";

// Trigger on compression *dollar* savings, not the all-layers token total.
// `estimated_tokens_saved` folds in CLI context-tool filtering (RTK / lean-ctx),
// whose tokens are avoided before they ever reach a model request -- so they
// legitimately produce savings with zero tokens_sent and zero cost, tripping
// this probe on days dominated by that layer. `estimated_savings_usd` is
// proxy-compression-only (the proxy prices it at the model rate and excludes CLI
// filtering and prefix-cache discounts), so it is > 0 iff a real model request
// was compressed -- which implies tokens were sent and a cost incurred. Zero
// spend against it is the genuine pipeline anomaly.
// `min_date` (inclusive) bounds the scan to recent days. Historical days are
// immutable: a day written by a backend from before it reported spend fields
// keeps savings-with-zero-spend forever, and since ZERO_SPEND_ALERT_FIRED is
// per-process, alerting on the whole history re-fired the same June days on
// every app launch (Sentry RUST-3S/3V, 125 events). Only a recent day can be
// a live pipeline anomaly worth an alert. `max_date_exclusive` (exclusive)
// then drops the still-accumulating live day, whose cost/token counters lag
// its savings accumulator (Sentry RUST-4S) -- see the caller for how that
// boundary is chosen across the UTC/local day-key split.
fn zero_spend_affected_days<'a>(
    daily_savings: &'a [DailySavingsPoint],
    min_date: &str,
    max_date_exclusive: &str,
) -> Vec<&'a str> {
    // Only meaningful when the proxy actually reports spend. `total_tokens_sent`
    // and `actual_cost_usd` come from Option fields on /stats; a proxy build
    // that omits them lands every day at 0, indistinguishable from a real
    // "reported zero" (Sentry RUST-3S/3V). A compressed request always sends
    // tokens, so on a reporting proxy compression savings never coincide with
    // zero reported spend -- meaning if no day in the window reports any spend,
    // the user is simply on a non-reporting proxy and every zero is a reporting
    // gap, not an anomaly. Native-rollup ingestion overwrites settled days with
    // authoritative backend spend, so this self-heals once they upgrade.
    let proxy_reports_spend = daily_savings
        .iter()
        .any(|p| p.total_tokens_sent > 0 || p.actual_cost_usd > 0.0);
    if !proxy_reports_spend {
        return Vec::new();
    }
    daily_savings
        .iter()
        .filter(|p| {
            p.date.as_str() >= SPEND_SCHEMA_CUTOFF_DATE
                && p.date.as_str() >= min_date
                && p.date.as_str() < max_date_exclusive
                && p.estimated_savings_usd > 0.000_001
                && p.actual_cost_usd == 0.0
                && p.total_tokens_sent == 0
        })
        .map(|p| p.date.as_str())
        .collect()
}

// day -> first Instant it was observed desynced this process. The backend's
// cost counter transiently lags its savings accumulator (self-heals within a
// rollup), and a single-snapshot probe latched exactly that window on 11
// machines (Sentry RUST-4S). Healed days are pruned; only a day still
// desynced a full window later is a real pipeline anomaly.
static ZERO_SPEND_FIRST_SEEN: Mutex<std::collections::BTreeMap<String, std::time::Instant>> =
    Mutex::new(std::collections::BTreeMap::new());
const ZERO_SPEND_PERSIST_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Track desynced days across probe calls; true once any day has stayed
/// desynced for `window`.
fn persistent_zero_spend(
    first_seen: &mut std::collections::BTreeMap<String, std::time::Instant>,
    affected_days: &[&str],
    now: std::time::Instant,
    window: std::time::Duration,
) -> bool {
    first_seen.retain(|day, _| affected_days.contains(&day.as_str()));
    for day in affected_days {
        first_seen.entry((*day).to_string()).or_insert(now);
    }
    first_seen
        .values()
        .any(|&seen| now.duration_since(seen) >= window)
}

fn check_zero_spend_anomaly(dashboard: &DashboardState) {
    if ZERO_SPEND_ALERT_FIRED.load(Ordering::Relaxed) {
        return;
    }
    // Alert only on the most recent *settled* day. The live day's rollup is
    // mid-accumulation: the backend's cost/token counters flush a beat after
    // its savings accumulator, so today can show savings with zero spend past
    // the persist window during an idle stretch -- the RUST-4S false positive,
    // not a pipeline bug. A day is still live if it equals "today" in *either*
    // keying: backend daily rollups are UTC-day keyed, the local tracker's
    // buckets are local-day keyed, and merge_daily_savings folds both into one
    // date-keyed series. Take the earlier "today" as the settled boundary
    // (exclusive) so neither live bucket is scanned, and the day before it as
    // the lower bound so immutable history can't re-fire on launch (RUST-3S/3V).
    let settled_boundary = chrono::Local::now()
        .date_naive()
        .min(chrono::Utc::now().date_naive());
    let max_date_exclusive = settled_boundary.format("%Y-%m-%d").to_string();
    let min_date = (settled_boundary - chrono::Days::new(1))
        .format("%Y-%m-%d")
        .to_string();
    let affected_days =
        zero_spend_affected_days(&dashboard.daily_savings, &min_date, &max_date_exclusive);
    if !persistent_zero_spend(
        &mut ZERO_SPEND_FIRST_SEEN.lock(),
        &affected_days,
        std::time::Instant::now(),
        ZERO_SPEND_PERSIST_WINDOW,
    ) {
        return;
    }
    ZERO_SPEND_ALERT_FIRED.store(true, Ordering::Relaxed);
    // Fixed fingerprint: the per-user date list in the message split this
    // one probe across multiple Sentry issues (RUST-3S vs RUST-3V).
    sentry::with_scope(
        |scope| {
            scope.set_fingerprint(Some(&["zero-spend-anomaly"]));
            scope.set_extra("affected_days", affected_days.join(", ").into());
        },
        || {
            sentry::capture_message(
                "graph shows compression savings but zero tokens spent on recent day(s)",
                sentry::Level::Warning,
            );
        },
    );
}

/// Bug-shaped funnel drop: the backend has processed a meaningful number of
/// requests but lifetime savings never moved off zero — an optimizer or
/// config problem, not churn. One fingerprinted event; fires once per process
/// like the zero-spend probe above.
fn check_zero_savings_anomaly(dashboard: &DashboardState) {
    const MIN_LIFETIME_REQUESTS: usize = 25;
    if ZERO_SAVINGS_ALERT_FIRED.load(Ordering::Relaxed) {
        return;
    }
    if dashboard.lifetime_requests < MIN_LIFETIME_REQUESTS
        || dashboard.lifetime_estimated_tokens_saved > 0
    {
        return;
    }
    ZERO_SAVINGS_ALERT_FIRED.store(true, Ordering::Relaxed);
    sentry::with_scope(
        |scope| {
            scope.set_fingerprint(Some(&["zero-savings-anomaly"]));
            scope.set_extra("lifetime_requests", dashboard.lifetime_requests.into());
        },
        || {
            sentry::capture_message(
                "backend processed requests but lifetime savings is still zero",
                sentry::Level::Warning,
            );
        },
    );
}

/// Setup finished, but the backend has never processed a single request —
/// the classic cause is a terminal/editor still running with the pre-install
/// environment. One native notification, once ever (persisted flag), only on
/// a return launch, and only after ten minutes of uptime so a returning user
/// who codes right away moots it before it fires.
fn maybe_fire_onboarding_recovery_nudge(
    app: &AppHandle,
    state: &AppState,
    dashboard: &DashboardState,
) {
    // Test affordance: HEADROOM_FAKE_ONBOARDING_NUDGE=connected|disconnected
    // fires the nudge on the next dashboard poll with the chosen copy, skipping
    // the uptime, zero-traffic and return-launch gates. Fires once per process,
    // because Home polls the dashboard every 5 seconds and would otherwise turn
    // this into a notification storm, and deliberately does NOT consume the
    // persisted one-shot flag, so testing the copy never burns a real user's
    // only chance to see it.
    if let Some(mode) = fake_override("HEADROOM_FAKE_ONBOARDING_NUDGE") {
        static FORCED_NUDGE_FIRED: AtomicBool = AtomicBool::new(false);
        if FORCED_NUDGE_FIRED.swap(true, Ordering::AcqRel) {
            return;
        }
        let (title, body) = onboarding_recovery_copy(mode != "disconnected");
        let _ = show_notification_impl(app, title, body, None);
        return;
    }

    static FIRST_POLLED_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let first_polled_at = *FIRST_POLLED_AT.get_or_init(std::time::Instant::now);
    if first_polled_at.elapsed() < std::time::Duration::from_secs(10 * 60) {
        return;
    }
    // Arrivals as well as completions: see `maybe_fire_unrouted_usage_nudge`.
    if dashboard.lifetime_requests > 0
        || proxy_intercept::intercept_request_counts()
            .values()
            .any(|count| *count > 0)
        || unrouted_usage_expected(state)
    {
        return;
    }
    if !state.try_mark_onboarding_recovery_notified() {
        return;
    }
    // Resolved only after the one-shot gate is consumed, so the setup-state
    // read happens once per install rather than on every poll.
    //
    // Trustworthy at this point specifically: clear_client_setups() empties
    // configured_clients on every quit and restore_client_setups() repopulates
    // it during startup, so a "nothing enabled" reading is a lie during early
    // boot. Ten minutes of uptime puts this well past that window. On error,
    // assume something is connected and keep the restart-your-terminal copy,
    // which is the more common cause.
    let any_connector_enabled = client_adapters::list_client_connectors(&state.cached_clients())
        .map(|connectors| connectors.iter().any(|connector| connector.enabled))
        .unwrap_or(true);
    let (title, body) = onboarding_recovery_copy(any_connector_enabled);

    let _ = show_notification_impl(app, title, body, None);
}

/// Copy for the recovery nudge, split by why nothing has come through. The
/// old single string always blamed a stale terminal environment, which reads
/// as nonsense to someone who never got a connector turned on: there is no
/// routing to pick up, so restarting anything changes nothing.
fn onboarding_recovery_copy(any_connector_enabled: bool) -> (&'static str, &'static str) {
    if any_connector_enabled {
        return (
            "Headroom isn't seeing any traffic",
            "Setup finished, but no Claude Code or ChatGPT Codex requests have come through yet. \
             Restart your terminal or editor so they pick up the new settings.",
        );
    }
    (
        "Headroom isn't connected to anything yet",
        "No coding tool is connected, so there's nothing for Headroom to trim. \
         Open Headroom and turn on the connector for Claude Code or Codex.",
    )
}

/// Evidence-gated sibling of the recovery nudge: Claude Code session files
/// grew during THIS app run while the proxy forwarded nothing, which is proof
/// the user is coding AROUND Headroom (almost always a terminal still holding
/// its pre-Headroom environment) — the condition the generic nudge can only
/// guess at from a timer. Reports the `unrouted_usage_detected` funnel step
/// independently of the notification's once-per-install gate, so the fleet
/// count measures the leak, not the nag budget. Also reports
/// `agent_activity_absent` for the opposite case — a finished install with no
/// traffic AND no agent running — which is the larger, previously silent bucket.
/// ponytail: sees Claude Code and Codex only, so `agent_activity_absent` means
/// "absent among the agents we can see"; OpenCode and friends stay invisible
/// until their session paths are taught here, and would read as absent today.
fn maybe_fire_unrouted_usage_nudge(app: &AppHandle, state: &AppState, dashboard: &DashboardState) {
    static FIRST_POLLED_AT: std::sync::OnceLock<chrono::DateTime<Utc>> = std::sync::OnceLock::new();
    let since = *FIRST_POLLED_AT.get_or_init(Utc::now);
    // Let startup settle before trusting anything: connector state is
    // restored during early boot (see the recovery nudge's ten-minute note),
    // and the projects cache needs a warmer pass. Three minutes still catches
    // the first stale-terminal session of the day.
    if Utc::now() - since < chrono::Duration::minutes(3) {
        return;
    }
    if dashboard.lifetime_requests > 0 || !state.setup_wizard_complete() {
        return;
    }
    // Sessions growing while nothing reaches the proxy proves a leak, not its
    // cause. See `unrouted_usage_expected`.
    if unrouted_usage_expected(state) {
        return;
    }
    // Cached (~90s warmer cadence), so polling this every 5s costs nothing.
    let projects = state.list_claude_code_projects().unwrap_or_default();
    let claude = claude_sessions_touched_since(&projects, since);
    // Shared with the hourly self-heal in `detect_unrouted_clients`: the one
    // helper that knows which Codex writes are turns (rollouts, not the thread
    // store an idle app-server rewrites). It walks, so it is re-asked at
    // most once a minute, not on every 5s poll.
    let codex_active_at = codex_local_activity_at();
    let codex = codex_active_at.is_some_and(|at| at > since);
    if !claude && !codex {
        // Nothing visible anywhere: no proxied request, and no agent session
        // growing either. Age-matched cohorts (2026-08-11..09-07) put Windows
        // at 46% reaching `first_prompt_request` against macOS's 73%, while
        // `unrouted_usage_detected` fires for only 10% of Windows installs --
        // so most of the loss lands in this branch and used to leave silently.
        // The beacon cannot say WHY, but paired with
        // `client_setup_no_clients_detected` it separates "never had an agent"
        // from "has one we cannot see", which is the fork worth knowing.
        // Absence needs a longer settle than the positive case above: three
        // minutes of uptime only proves the user has not opened their editor
        // yet. Fires once per process, like the two beacons below.
        static ABSENT_BEACON_SENT: AtomicBool = AtomicBool::new(false);
        if Utc::now() - since >= chrono::Duration::minutes(45)
            && !ABSENT_BEACON_SENT.swap(true, Ordering::AcqRel)
        {
            pricing::report_funnel_step(app, "agent_activity_absent");
        }
        return;
    }
    // Activity counts as a leak only once it postdates the agent's routing
    // (the absence check above rightly counts it from app start). Earlier it
    // had no route to take (RUST-KC), and the three-minute settle lets the
    // first proxied request reach `lifetime_requests`.
    let routed = |client_id| {
        let at: chrono::DateTime<Utc> =
            client_adapters::routed_since(client_id, since.into()).into();
        (Utc::now() - at >= chrono::Duration::minutes(3)).then_some(at)
    };
    // `lifetime_requests` is the backend's `requests.total`, which counts a
    // request once it COMPLETES: a first turn still streaming, or one the
    // upstream refused, reads as nothing proxied. The intercept counts
    // arrivals, so an agent it has heard from this run is routed (RUST-KC on
    // 0.9.28: `first_optimized_request` landed 2.5 minutes before the event,
    // and the user was told to restart a Codex that was already wired).
    let reached = proxy_intercept::intercept_request_counts();
    let unheard = |agent: &str| reached.get(agent).is_none_or(|count| *count == 0);
    // The Claude-only gate sends Claude Code direct on purpose while Codex
    // stays routed, so only the Codex half can still be a leak.
    let claude = claude
        && unheard("claude-code")
        && !state.claude_only_bypass.load(Ordering::Acquire)
        && routed("claude_code").is_some_and(|at| claude_sessions_touched_since(&projects, at));
    let codex_routed_since = routed("codex")
        .filter(|at| unheard("codex") && codex_active_at.is_some_and(|active| active > *at));
    let codex = codex_routed_since.is_some();
    if !claude && !codex {
        return;
    }
    // One beacon per agent: Codex users save at 55-66% against ~90% for
    // Claude Code on both platforms, with 25-35% never producing traffic, and
    // server-side data cannot tell "routing failed" from "logged in once,
    // codes with Cursor". Sessions growing while nothing reaches the proxy is
    // the only honest instrument for that, so it must be attributable by agent.
    static CLAUDE_BEACON_SENT: AtomicBool = AtomicBool::new(false);
    static CODEX_BEACON_SENT: AtomicBool = AtomicBool::new(false);
    if claude && !CLAUDE_BEACON_SENT.swap(true, Ordering::AcqRel) {
        pricing::report_funnel_step(app, "unrouted_usage_detected");
    }
    if let Some(routed_since) = codex_routed_since {
        if !CODEX_BEACON_SENT.swap(true, Ordering::AcqRel) {
            pricing::report_funnel_step(app, "unrouted_codex_usage_detected");
            report_first_run_unrouted_codex(state, routed_since);
        }
    }
    // The beacons count an agent whose connector is off as well, as the hourly
    // detector does (its `enabled` tag), but restarting a terminal only helps
    // an agent Headroom routes: with the connector off there is no route.
    let claude = claude && client_adapters::is_claude_code_enabled();
    let codex = codex && client_adapters::is_codex_enabled();
    if !(claude || codex) || !state.try_mark_unrouted_usage_notified() {
        return;
    }
    // A restart cannot route a Claude desktop app session; say what can. With
    // Codex also leaking, its restart advice still holds and the hourly
    // detector names the desktop half.
    let claude_desktop = claude
        && routed("claude_code")
            .is_some_and(|at| client_adapters::claude_ran_only_in_desktop_app_since(at.into()));
    let (title, body) = if claude_desktop && !codex {
        // The title says what the diagnosis opens with; a notification
        // cut off at two lines must still show the way out.
        (
            "Headroom does not work with the Claude Desktop app",
            "Instead, please use Claude Code in VS Code.",
        )
    } else {
        unrouted_usage_copy(claude && !claude_desktop, codex)
    };
    let _ = show_notification_impl(app, title, body, None);
}

/// True when an agent going direct is expected, so "active locally, nothing
/// proxied" is no leak and "restart your terminal" is advice that cannot work:
/// paused (the watchdog's give-up auto-pause included), the pricing gate's
/// full bypass, or 6767 never bound, which makes the cause ours. Shared by the
/// hourly detector and both first-run nudges.
fn unrouted_usage_expected(state: &AppState) -> bool {
    state.runtime_is_paused()
        || state.intercept_bind_failed()
        || state.proxy_bypass.load(Ordering::Acquire)
}

/// First-run twin of the hourly `unrouted_client` report, with the same Codex
/// diagnostics. That one needs two hours of uptime, and the new user who gives
/// up inside the first hour never reaches it; that user is the Windows+Codex
/// funnel leak (61% of Codex-only Windows installs save, 76% on macOS).
fn report_first_run_unrouted_codex(state: &AppState, since: chrono::DateTime<Utc>) {
    // Paused or bypassed, going direct is the intended state, not a leak.
    if state.runtime_is_paused() || state.proxy_bypass.load(Ordering::Acquire) {
        return;
    }
    // Connector off is no route at all, so direct traffic is the intended
    // state (RUST-KC on 0.9.30 and 0.9.32-rc.5: enabled=false and an unrouted
    // config). The funnel beacon still counts it.
    if !client_adapters::is_codex_enabled() {
        return;
    }
    let tags = client_adapters::codex_unrouted_diagnostics(since.into());
    if codex_unrouted_is_expected(&tags) {
        return;
    }
    sentry::with_scope(
        |scope| {
            scope.set_tag("flow", "unrouted_client_first_run");
            scope.set_tag("client", "codex");
            for (key, value) in tags {
                scope.set_tag(key, value);
            }
            scope.set_fingerprint(Some(&["unrouted_client_first_run", "codex"]));
        },
        || {
            sentry::capture_message(
                "unrouted client codex on first run: sessions growing, nothing proxied",
                sentry::Level::Warning,
            );
        },
    );
}

/// The known straggler, not a routing bug: our config is on disk, yet the
/// newest thread runs on Codex's built-in `openai` provider and nothing
/// arrived. A Codex that read the config sends even an `openai` thread to us
/// (the root `openai_base_url`), so this one is a process started before
/// setup. The post-install screen and the nudge tell that user to restart,
/// and the funnel beacon counts them. RUST-KC on 0.9.30 was exactly this: the
/// first proxied request landed three minutes after the nudge. A `headroom`
/// thread, an unrouted config or a CODEX_HOME override still reports. Since
/// 0.9.48 a routed thread is `openai` too, so a Codex that read the config and
/// still leaked reads as this straggler; only a pre-0.9.48 `headroom` thread
/// proves the config was read (55 of RUST-KC's 76 events were stragglers).
///
/// Nor is a thread on a provider of the user's own (`--oss`, a custom
/// `model_providers` entry): Headroom routes only `openai` and `headroom`,
/// which is all Codex records for a routed thread (0.160 included), so
/// "other" went where the user sent it. RUST-KC on 0.9.35 was one.
fn codex_unrouted_is_expected(tags: &[(&'static str, String)]) -> bool {
    let tag = |key: &str| {
        tags.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| value.as_str())
    };
    let predates_setup = tag("codex_session_provider") == Some("openai")
        && tag("codex_config_routed") == Some("true")
        && tag("codex_home_env") == Some("false");
    predates_setup || codex_ran_on_own_provider(tags)
}

/// The newest Codex session ran on a provider of the user's own (`--oss`, a
/// custom `model_providers` entry), which Headroom never routes.
fn codex_ran_on_own_provider(tags: &[(&'static str, String)]) -> bool {
    tags.iter()
        .any(|(key, value)| *key == "codex_session_provider" && value == "other")
}

/// Names the agent whose sessions grew: telling a Codex user to restart
/// "Claude Code" reads as a notification meant for someone else.
fn unrouted_usage_copy(claude: bool, codex: bool) -> (&'static str, &'static str) {
    match (claude, codex) {
        (true, true) => (
            "Your coding agents aren't going through Headroom",
            "You've used Claude Code and Codex since Headroom started, but none of that \
             traffic came through, so nothing was optimized. Restart your terminal or \
             editor so they pick up the new settings.",
        ),
        (false, true) => (
            "Codex isn't going through Headroom",
            "You've used Codex since Headroom started, but none of that traffic came \
             through, so nothing was optimized. Restart Codex, or the terminal it runs \
             in, so it picks up the new settings.",
        ),
        _ => (
            "Claude Code isn't going through Headroom",
            "You've used Claude Code since Headroom started, but none of that traffic came \
             through, so nothing was optimized. Restart your terminal or editor so it picks \
             up the new settings.",
        ),
    }
}

/// `client_local_activity_at("codex")`, memoized for a minute: the helper
/// walks the sessions tree and the thread store (capped), which is too much
/// for the 5s dashboard poll that drives the nudge. A stale answer delays
/// detection by at most that minute; the beacon and the notification are
/// one-shot anyway.
fn codex_local_activity_at() -> Option<chrono::DateTime<Utc>> {
    type Cached = Option<(std::time::Instant, Option<chrono::DateTime<Utc>>)>;
    static LAST: std::sync::Mutex<Cached> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((asked_at, answer)) = *last {
        if asked_at.elapsed() < std::time::Duration::from_secs(60) {
            return answer;
        }
    }
    let answer = client_adapters::client_local_activity_at("codex").map(Into::into);
    *last = Some((std::time::Instant::now(), answer));
    answer
}

/// True when any Claude Code project's last session activity is newer than
/// `since`. `last_worked_at` is the RFC3339 string the project scan derives
/// from session-file mtimes; unparseable values count as untouched.
fn claude_sessions_touched_since(
    projects: &[crate::models::ClaudeCodeProject],
    since: chrono::DateTime<Utc>,
) -> bool {
    projects.iter().any(|project| {
        chrono::DateTime::parse_from_rfc3339(&project.last_worked_at)
            .map(|worked_at| worked_at.with_timezone(&Utc) > since)
            .unwrap_or(false)
    })
}

/// The payoff moment: lifetime savings crossed zero during THIS app session.
/// Gated on the first poll having observed zero, so an upgrade on an install
/// whose savings predate this session can never fire a fake "first savings"
/// notification. The persisted flag makes it once-ever: lifetime totals derive
/// from retained per-day buckets and can fall back to zero after long
/// inactivity, which would otherwise re-congratulate a returning user.
fn maybe_fire_first_savings_notification(
    app: &AppHandle,
    state: &AppState,
    dashboard: &DashboardState,
) {
    static TOKENS_SAVED_AT_FIRST_POLL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let at_first_poll =
        *TOKENS_SAVED_AT_FIRST_POLL.get_or_init(|| dashboard.lifetime_estimated_tokens_saved);
    if at_first_poll > 0 || dashboard.lifetime_estimated_tokens_saved == 0 {
        return;
    }
    if !state.try_mark_first_savings_notified() {
        return;
    }
    let _ = show_notification_impl(
        app,
        "First savings recorded",
        &first_savings_body(
            dashboard.lifetime_estimated_savings_usd,
            dashboard.lifetime_estimated_tokens_saved,
        ),
        None,
    );
}

/// Below this, a dollar figure undersells the moment more than it proves it:
/// "$0.02 saved" reads as "this does nothing" just like "under a cent" did.
/// Deliberately well above the rounding floor - the bar is "worth saying out
/// loud", not "nonzero".
const FIRST_SAVINGS_USD_WORTH_QUOTING: f64 = 0.33;

/// A small dollar figure is the wrong lead for the first-run payoff moment:
/// the first prompts' worth of trimming rarely clears a third of a cent's
/// worth of impressiveness. Under the threshold the token count carries it and
/// dollars stay out of the sentence entirely.
fn first_savings_body(usd: f64, tokens: u64) -> String {
    if usd >= FIRST_SAVINGS_USD_WORTH_QUOTING {
        format!(
            "${usd:.2} saved across {} tokens Headroom trimmed for you. \
             It compounds from here - keep coding.",
            format_token_count(tokens)
        )
    } else {
        format!(
            "Headroom just trimmed {} tokens out of your prompts. \
             That compounds with every session - keep coding.",
            format_token_count(tokens)
        )
    }
}

/// "1,240" under 100k, then "124k" / "1.2M" — notification-sized precision.
fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 100_000 {
        format!("{}k", tokens / 1_000)
    } else {
        let mut out = String::new();
        for (i, ch) in tokens.to_string().chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                out.push(',');
            }
            out.push(ch);
        }
        out.chars().rev().collect()
    }
}

/// Trimmed, lowercased value of a `HEADROOM_FAKE_*` test override, or None when
/// it is unset/empty or this build does not honor overrides.
///
/// Same enablement rule as the older fake-gate affordances: inert in stable, so
/// only RC versions (X.Y.Z-rc.N) can be talked into faking anything, and even
/// there only when a tester sets the var explicitly.
fn fake_override(name: &str) -> Option<String> {
    if !env!("CARGO_PKG_VERSION").contains("-rc") {
        return None;
    }
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value.trim().to_lowercase()),
        _ => None,
    }
}

/// Test overrides the frontend needs to see. Read fresh from the environment on
/// every call rather than cached, so the value always reflects how the app was
/// launched.
#[tauri::command]
fn get_debug_overrides() -> DebugOverrides {
    DebugOverrides {
        setup_stall: fake_override("HEADROOM_FAKE_SETUP_STALL")
            .filter(|mode| mode == "no_traffic" || mode == "no_savings" || mode == "drift"),
        live_savings_pulse: live_savings_pulse_enabled(),
    }
}

/// Live savings pulse: the tray icon blips and the home chart shows a live
/// token counter each time today's saved-token total rises. Driven by the
/// same 20s dashboard sample as the tray dollar badge, so it never fires on
/// traffic that saved nothing. RC-only while it soaks (user request 2026-09-21,
/// stable stays silent until tested); HEADROOM_LIVE_SAVINGS_PULSE=0 turns it
/// off on an RC for A/B testing.
fn live_savings_pulse_enabled_from(version: &str, env: Option<&str>) -> bool {
    version.contains("-rc") && env.map(str::trim) != Some("0")
}

fn live_savings_pulse_enabled() -> bool {
    live_savings_pulse_enabled_from(
        env!("CARGO_PKG_VERSION"),
        std::env::var("HEADROOM_LIVE_SAVINGS_PULSE").ok().as_deref(),
    )
}

/// Test affordance (opt-in via env, works in release/RC builds): when
/// HEADROOM_FAKE_WEEKLY_GATE is set, overwrite daily savings with a synthetic
/// 7-day history so the upgrade-banner dollar figures render on a fresh machine
/// with no real usage. Per-day USD from HEADROOM_FAKE_DAILY_SAVINGS (default 5).
/// Dormant (no-op) unless the env var is explicitly set.
fn maybe_inject_fake_daily_savings(dashboard: &mut DashboardState) {
    // Inert in stable: only RC versions (X.Y.Z-rc.N) honor the override env var.
    if !env!("CARGO_PKG_VERSION").contains("-rc") {
        return;
    }
    if std::env::var("HEADROOM_FAKE_WEEKLY_GATE")
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        return;
    }
    let per_day: f64 = std::env::var("HEADROOM_FAKE_DAILY_SAVINGS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(5.0);
    let today = Utc::now();
    dashboard.daily_savings = (0..7)
        .map(|i| DailySavingsPoint {
            date: (today - chrono::Duration::days(i))
                .format("%Y-%m-%d")
                .to_string(),
            estimated_savings_usd: per_day,
            estimated_tokens_saved: 0,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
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
        })
        .collect();
    // Keep the headline card in sync with the buckets it derives from.
    dashboard.lifetime_estimated_savings_usd = dashboard
        .daily_savings
        .iter()
        .map(|point| point.estimated_savings_usd)
        .sum();
}

/// Delivers savings from either dashboard poller, with milestones prompting an immediate report.
fn report_pending_milestones(
    state: &AppState,
    dashboard: &DashboardState,
    pending_milestones: &state::PendingMilestones,
) {
    // Home and the tray can poll together. The next poll can pick up changes
    // that arrived during an upload without waiting on the network here.
    let Some(mut reporter) = state.savings_reporter.try_lock() else {
        return;
    };
    reporter.report_if_due(
        dashboard.lifetime_estimated_tokens_saved,
        !pending_milestones.token.is_empty(),
        std::time::Instant::now(),
        || {
            if analytics::sharing_enabled() {
                savings_report(dashboard)
            } else {
                None
            }
        },
        pricing::report_milestone,
    );
}

#[tauri::command]
async fn get_dashboard_state(app: AppHandle) -> Result<DashboardState, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        let (mut dashboard, pending_milestones) = state.dashboard_with_pending_milestones();
        // From the REAL dashboard, before the demo-data injector below.
        report_pending_milestones(&state, &dashboard, &pending_milestones);

        check_zero_spend_anomaly(&dashboard);
        check_zero_savings_anomaly(&dashboard);
        maybe_fire_onboarding_recovery_nudge(&app, &state, &dashboard);
        maybe_fire_unrouted_usage_nudge(&app, &state, &dashboard);
        maybe_fire_first_savings_notification(&app, &state, &dashboard);

        // Funnel finish line, keyed on real savings only (before the fake-data
        // injector below touches the USD figure). This used to be sent from the
        // frontend behind a once-per-install localStorage gate, where a single
        // failed POST lost the step forever and undercounted the funnel tail.
        if dashboard.lifetime_estimated_tokens_saved > 0
            && !FIRST_SAVINGS_FUNNEL_REPORTED.swap(true, Ordering::AcqRel)
        {
            pricing::report_funnel_step(&app, "first_savings_recorded");
        }

        maybe_inject_fake_daily_savings(&mut dashboard);

        dashboard
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
fn get_app_update_configuration(app: AppHandle) -> AppUpdateConfiguration {
    let current_version = app.package_info().version.to_string();
    let beta_channel_enabled = beta_channel_enabled();
    let silent_install_supported = silent_install_supported();
    match release_updater_config(&current_version, beta_channel_enabled) {
        Ok(Some(config)) => AppUpdateConfiguration {
            enabled: true,
            current_version,
            endpoint_count: config.endpoints.len(),
            configuration_error: None,
            beta_channel_enabled,
            silent_install_supported,
        },
        Ok(None) => AppUpdateConfiguration {
            enabled: false,
            current_version,
            endpoint_count: 0,
            configuration_error: None,
            beta_channel_enabled,
            silent_install_supported,
        },
        Err(ref err) => {
            sentry::capture_message(
                &format!("app update configuration error: {err}"),
                sentry::Level::Error,
            );
            AppUpdateConfiguration {
                enabled: false,
                current_version,
                endpoint_count: 0,
                configuration_error: Some(err.clone()),
                beta_channel_enabled,
                silent_install_supported,
            }
        }
    }
}

#[tauri::command]
async fn check_for_app_update(
    app: AppHandle,
    pending_update: State<'_, PendingAppUpdate>,
) -> Result<Option<AvailableAppUpdate>, String> {
    check_and_store_update(&app, &pending_update.pending).await
}

/// When the last update check started, from the webview or the idle applier.
static LAST_UPDATE_CHECK: Mutex<Option<std::time::Instant>> = Mutex::new(None);

async fn check_and_store_update(
    app: &AppHandle,
    pending_update: &Mutex<Option<TauriPendingUpdate>>,
) -> Result<Option<AvailableAppUpdate>, String> {
    *LAST_UPDATE_CHECK.lock() = Some(std::time::Instant::now());
    let current_version = app.package_info().version.to_string();
    let config = release_updater_config(&current_version, beta_channel_enabled())?
        .ok_or_else(|| "Update checks are not configured in this build.".to_string())?;

    // On Windows the plugin installs by calling `ShellExecuteW(installer)` and
    // then `std::process::exit(0)` -- no Tauri exit event, no destructors, and
    // no chance for us to stop the Python backend we spawned. That child
    // outlives the app and keeps :6768, so the freshly installed build finds
    // its own port "held by unknown process" and falls back to 6769 (RUST-7F)
    // while an old-version backend squats the real one. One orphaned backend
    // per update, until the user reboots.
    //
    // `on_before_exit` is the only hook ahead of that exit, and it is
    // Windows-only by construction (the unix `install_inner` never calls it),
    // so macOS/Linux keep tearing down through `restart_app` exactly as before.
    // The installer does not launch until this returns, so it must be bounded:
    // `stop_headroom` caps itself at ~2s on the lifecycle lock plus ~2s on the
    // child before it force-kills, and the rest rewrites a few client configs.
    // It runs the full quit teardown, client clear included: without it Claude
    // Code and Codex stayed on the dead 127.0.0.1:6767 whenever the installer
    // failed to start or relaunch us. A relaunched build's launch-time
    // restore_client_setups re-applies the remembered clients.
    let teardown = app.clone();
    let updater = app
        .updater_builder()
        .pubkey(config.pubkey)
        .endpoints(config.endpoints)
        .map_err(|err| err.to_string())?
        .on_before_exit(move || {
            log::info!("update: running the exit teardown before the installer exits the app");
            let state: tauri::State<'_, AppState> = teardown.state();
            run_exit_teardown(&state, true);
        })
        .build()
        .map_err(|err| err.to_string())?;

    let checked_update =
        classify_update_check(updater.check().await).map(|update| update.map(TauriPendingUpdate));

    store_checked_update(checked_update, pending_update)
}

/// Only a quiet release stages with no click: the loud marker keeps the
/// frontend's interrupting flow (appUpdate.ts `isLoudAppUpdate`).
fn quiet_install_allowed(notes: Option<&str>, silent_install_supported: bool) -> bool {
    silent_install_supported && !notes.is_some_and(|notes| notes.contains("headroom:loud"))
}

/// A manifest with no entry for this platform means "nothing for you yet", not a
/// failure worth showing. Both release workflows now publish latest.json only
/// once every platform has built, but a channel can still legitimately omit one
/// (linux-x86_64 ships on the rc channel only), and installs predating that fix
/// would otherwise surface the raw "None of the fallback platforms ... were
/// found" error in Tools status.
fn classify_update_check<U>(
    checked: Result<Option<U>, tauri_plugin_updater::Error>,
) -> Result<Option<U>, String> {
    match checked {
        Ok(update) => Ok(update),
        Err(
            tauri_plugin_updater::Error::TargetNotFound(_)
            | tauri_plugin_updater::Error::TargetsNotFound(_),
        ) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

#[tauri::command]
async fn install_app_update(
    app: AppHandle,
    pending_update: State<'_, PendingAppUpdate>,
    version: String,
) -> Result<(), String> {
    // Ahead of the download, not after it: the install is the only step that
    // needs a writable folder, and failing it late costs the user the whole
    // bundle transfer for nothing.
    #[cfg(target_os = "macos")]
    if bundle_is_read_only() {
        // Info, not warn: running off the DMG / translocated is the user's
        // setup, not a defect, and the returned message already tells them
        // the fix. Every quiet background install re-hit this and the bridge
        // filed it as an escalating error (RUST-9J, RUST-JM).
        log::info!(
            "update: refusing in-place install; read-only bundle path {:?}",
            current_app_bundle_path()
        );
        return Err(READ_ONLY_BUNDLE_MESSAGE.to_string());
    }

    // The plugin swaps the bundle at the path this process launched from, so if
    // the user moved or deleted Headroom.app while it ran, the swap's first
    // rename dies on a bare "No such file or directory (os error 2)" after the
    // whole download (RUST-HZ: one process retried for a week). Same class as
    // the read-only case: the user's setup, fixed by relaunching the copy.
    #[cfg(target_os = "macos")]
    if current_app_bundle_path().is_some_and(|bundle| !bundle.exists()) {
        log::info!(
            "update: refusing in-place install; running bundle {:?} is gone",
            current_app_bundle_path()
        );
        return Err(MOVED_BUNDLE_MESSAGE.to_string());
    }

    #[cfg(target_os = "macos")]
    if bundle_is_on_another_volume() {
        log::info!(
            "update: refusing in-place install; bundle {:?} is on another volume than {:?}",
            current_app_bundle_path(),
            std::env::temp_dir()
        );
        return Err(OTHER_VOLUME_BUNDLE_MESSAGE.to_string());
    }

    let emitter_app = app.clone();
    let emitter: AppUpdateProgressEmitter = Arc::new(move |event| {
        let _ = emitter_app.emit(APP_UPDATE_PROGRESS_EVENT, &event);
    });
    // Windows never returns Ok (the installer exits the app); elsewhere the
    // new build is on disk and runs at the next restart.
    install_pending_update(&pending_update, &version, emitter).await
}

/// RUST-WB: tauri-plugin-updater 2.10.0's macOS swap moves the running bundle
/// into a TempDir, and when its final rename fails it returns early, so the
/// TempDir's drop deletes Headroom.app (and the user's clients then point at a
/// dead port once it quits). An APFS clone taken before the install (instant,
/// no extra space; `bundle_is_on_another_volume` keeps it on one volume) puts
/// the bundle back. Dropping it removes the copy. With no copy the install is
/// refused (`NO_BUNDLE_COPY_MESSAGE`), so a failed swap can never lose the app.
#[cfg(target_os = "macos")]
struct BundleSafetyCopy {
    bundle: std::path::PathBuf,
    copy: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl BundleSafetyCopy {
    fn take(bundle: &std::path::Path, copy: std::path::PathBuf) -> std::io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        // A failed restore may have left the only working bundle in a prior
        // copy. Each attempt owns its path; never delete another attempt's.
        let copy = copy.with_extension(uuid::Uuid::new_v4().to_string());
        let src = std::ffi::CString::new(bundle.as_os_str().as_bytes())?;
        let dst = std::ffi::CString::new(copy.as_os_str().as_bytes())?;
        // SAFETY: both are valid NUL-terminated paths that outlive the call.
        if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            bundle: bundle.to_path_buf(),
            copy,
        })
    }

    /// True when the install lost the bundle and the copy took its place. A
    /// failed restore keeps the copy: it is then the only Headroom.app left.
    fn restore_if_lost(&mut self) -> bool {
        if self.bundle.exists() {
            return false;
        }
        // direct-write: moves the app's own bundle clone back, a directory swap
        match std::fs::rename(&self.copy, &self.bundle) {
            Ok(()) => {
                log::info!("update: the swap lost {:?}; restored it", self.bundle);
                true
            }
            Err(err) => {
                log::error!(
                    "update: the swap lost {:?} and restoring it failed: {err}; a copy is at {:?}",
                    self.bundle,
                    self.copy
                );
                // An empty path makes Drop leave the copy alone.
                self.copy = std::path::PathBuf::new();
                false
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for BundleSafetyCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.copy);
    }
}

/// RUST-HZ: steps of the plugin's bundle swap fail on a bare "(os error 2)"
/// that names no path, after every guard above passed. Whether the bundle
/// survived and whether another install already ran tells the swap's renames
/// from its extraction and from a race between two installs.
#[cfg(target_os = "macos")]
fn annotate_bare_not_found(err: String, bundle_present: bool, overlapped: bool) -> String {
    if err != "No such file or directory (os error 2)" {
        return err;
    }
    format!("{err} [bundle present after: {bundle_present}, another install running: {overlapped}]")
}

/// Minutes of awake time without client traffic before a ready update applies
/// itself. Long enough that an agent between turns is not cut off mid-task,
/// and past Claude Code's 1h prompt cache: a backend restart drops every
/// conversation's prefix tracker, so a restart while that cache was still warm
/// made the next turn re-write the whole history (300k+ tokens on a long
/// session). After 65 quiet minutes the cache has lapsed anyway.
const IDLE_UPDATE_MINUTES: u32 = 65;

/// `minutes` of idle so far, one minute later. Any client request or streamed
/// response restarts the count, and so does a gap in the ticks: a laptop that
/// just woke has an owner about to use it, however long it slept.
fn idle_minutes_after(minutes: u32, traffic: bool, slept: bool) -> u32 {
    if traffic || slept {
        0
    } else {
        minutes.saturating_add(1)
    }
}

/// Applies a ready update once Headroom has carried no traffic for
/// `IDLE_UPDATE_MINUTES` with every window hidden. Updates only take effect
/// on a restart, and a menu-bar app goes weeks without one: on 2026-10-02,
/// 59% of macOS and 75% of Windows installs old enough to have been offered
/// 0.9.29 were still running a build a week or more older, so fixes shipped
/// to the people who needed them most never reached them.
///
/// macOS and Linux restart into the staged build through `restart_app` (a
/// .deb stages only after a user-approved install, see
/// `silent_install_supported`). Windows has no staging: its install runs the
/// installer, which exits and relaunches the app, so the idle moment is when
/// it runs. It runs with no window (`installMode: quiet` in tauri.conf.json,
/// NSIS `/S`), which needs no UAC because the app installs per user. A macOS
/// or AppImage update that could not stage quietly (read-only bundle, an
/// admin prompt) is left to the user, never installed from here.
fn spawn_idle_update_applier(app: AppHandle) {
    const TICK: std::time::Duration = std::time::Duration::from_secs(60);
    std::thread::spawn(move || {
        let mut idle_minutes: u32 = 0;
        let mut last_requests: Option<u64> = None;
        let mut last_tick_wall = std::time::SystemTime::now();
        // One idle install per process: a Windows install that fails
        // re-downloads the installer each time, and the user's own click and
        // the next launch both still get theirs.
        #[cfg(windows)]
        let mut install_attempted = false;
        loop {
            std::thread::sleep(TICK);
            if SHUTTING_DOWN.load(Ordering::Acquire) {
                return;
            }
            let now = std::time::SystemTime::now();
            let slept = now
                .duration_since(last_tick_wall)
                .map_or(true, |gap| gap > TICK * 3);
            last_tick_wall = now;
            let requests: u64 = proxy_intercept::intercept_request_counts().values().sum();
            let traffic =
                last_requests != Some(requests) || proxy_intercept::client_traffic_within(TICK);
            last_requests = Some(requests);
            idle_minutes = idle_minutes_after(idle_minutes, traffic, slept);
            if idle_minutes < IDLE_UPDATE_MINUTES {
                continue;
            }

            let state: tauri::State<'_, AppState> = app.state();
            let windows_hidden = app
                .webview_windows()
                .values()
                .all(|window| !window.is_visible().unwrap_or(false));
            if !windows_hidden
                || INSTALLING_UPDATE.load(Ordering::Acquire)
                || state.runtime_upgrade_in_progress()
                || state.bootstrap_progress().running
            {
                continue;
            }
            let updates = app.state::<PendingAppUpdate>();
            if updates.staged_version.lock().is_some() {
                log::info!(
                    "update: idle for {idle_minutes} minutes; restarting into the staged update"
                );
                storage::mark_quiet_relaunch(&storage::app_data_dir());
                tauri::async_runtime::spawn(restart_app(app.clone()));
                return;
            }
            #[cfg(windows)]
            if !install_attempted {
                let version = updates
                    .pending
                    .lock()
                    .as_ref()
                    .map(|u| u.metadata().version);
                if let Some(version) = version {
                    install_attempted = true;
                    log::info!("update: idle for {idle_minutes} minutes; installing {version}");
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let pending = app.state::<PendingAppUpdate>();
                        // The installer's /R relaunch reuses this process's args.
                        storage::mark_quiet_relaunch(&storage::app_data_dir());
                        if let Err(err) = install_pending_update(
                            &pending,
                            &version,
                            Arc::new(|_: AppUpdateProgress| {}),
                        )
                        .await
                        {
                            let _ = std::fs::remove_file(storage::quiet_relaunch_path(
                                &storage::app_data_dir(),
                            ));
                            log::info!("update: idle install failed: {err}");
                        }
                    });
                }
            }
            // The hourly check runs in the webview, and macOS stops a hidden
            // window's timers: the Mac mini, whose window nobody opens, made no
            // check for 2.5 days and sat six builds behind (2026-11-04). So an
            // idle hour with no check from anywhere checks from here, and a
            // quiet release stages for the next tick's restart.
            let checked_recently = LAST_UPDATE_CHECK
                .lock()
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60 * 60));
            if !checked_recently {
                log::info!("update: idle for {idle_minutes} minutes with no check in the last hour; checking");
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let pending = app.state::<PendingAppUpdate>();
                    match check_and_store_update(&app, &pending.pending).await {
                        Ok(Some(update))
                            if quiet_install_allowed(
                                update.notes.as_deref(),
                                silent_install_supported(),
                            ) =>
                        {
                            log::info!("update: staging {} while idle", update.version);
                            if let Err(err) = install_pending_update(
                                &pending,
                                &update.version,
                                Arc::new(|_: AppUpdateProgress| {}),
                            )
                            .await
                            {
                                log::info!("update: idle staging failed: {err}");
                            }
                        }
                        Ok(_) => {}
                        Err(err) => log::info!("update: idle check failed: {err}"),
                    }
                });
            }
        }
    });
}

fn store_checked_update<U>(
    checked_update: Result<Option<U>, String>,
    pending_update: &Mutex<Option<U>>,
) -> Result<Option<AvailableAppUpdate>, String>
where
    U: InstallableAppUpdate,
{
    let update = checked_update?;
    let mut pending = pending_update.lock();

    if let Some(update) = update {
        let metadata = update.metadata();
        *pending = Some(update);
        Ok(Some(metadata))
    } else {
        *pending = None;
        Ok(None)
    }
}

async fn install_pending_update<U>(
    updates: &PendingAppUpdate<U>,
    version: &str,
    progress: AppUpdateProgressEmitter,
) -> Result<(), String>
where
    U: InstallableAppUpdate,
{
    // A check can refill the pending slot while another caller downloads.
    // Serialize the complete install, including bundle recovery, so the two
    // swaps cannot delete each other's app or bypass the safety copy.
    static INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _install = INSTALL_LOCK.lock().await;
    if updates.staged_version.lock().as_deref() == Some(version) {
        return Ok(());
    }
    let update = {
        let mut pending = updates.pending.lock();
        // A failed install consumes the handle. A recheck can also replace
        // it with a different release while this call waits for INSTALL_LOCK.
        pending
            .take_if(|update| update.metadata().version == version)
            .ok_or_else(|| {
                "The downloaded update is no longer staged. Check for updates again, then retry."
                    .to_string()
            })?
    };

    // The window hides 150ms after losing focus, and a .deb install raises a
    // polkit password prompt that takes it. The user authenticates, the update
    // lands, and the window they were just looking at is gone - leaving "Restart
    // now" behind a tray click nobody would think to make. Hold the window open
    // for the length of the install.
    #[cfg(target_os = "macos")]
    let bundle = update.bundle_path();
    #[cfg(target_os = "macos")]
    let overlapped = INSTALLING_UPDATE.load(Ordering::Acquire);
    // Both the webview command and the headless idle applier install here.
    // INSTALL_LOCK rules out a concurrent swap, so every install takes a copy,
    // and one that cannot (unreadable file, full disk) leaves this build running.
    #[cfg(target_os = "macos")]
    let safety_copy = bundle
        .as_deref()
        .map(|bundle| {
            BundleSafetyCopy::take(
                bundle,
                std::env::temp_dir().join("headroom-update-bundle-copy"),
            )
            .map_err(|err| {
                log::info!("update: refusing install; no bundle safety copy of {bundle:?}: {err}");
                format!("{NO_BUNDLE_COPY_MESSAGE} ({err})")
            })
        })
        .transpose()?;
    INSTALLING_UPDATE.store(true, Ordering::Release);
    let result = update.install(progress).await;
    #[cfg(target_os = "macos")]
    let result = result.map_err(|err| {
        annotate_bare_not_found(
            err,
            bundle.as_deref().is_some_and(std::path::Path::exists),
            overlapped,
        )
    });
    #[cfg(target_os = "macos")]
    let result = match (result, safety_copy) {
        (Err(err), Some(mut copy)) => Err(if copy.restore_if_lost() {
            format!("{err} [bundle restored]")
        } else {
            err
        }),
        (result, _) => result,
    };
    // Set under INSTALL_LOCK, so a caller queued behind this one sees it.
    if result.is_ok() {
        *updates.staged_version.lock() = Some(version.to_owned());
    }
    INSTALLING_UPDATE.store(false, Ordering::Release);
    result
}

/// Set while an update install is running, to keep the privilege prompt it
/// raises from hiding the window behind it. See `handle_window_event`.
static INSTALLING_UPDATE: AtomicBool = AtomicBool::new(false);

#[tauri::command]
async fn restart_app(app: AppHandle) {
    // Idempotency guard: the frontend "Restart now" button isn't disabled after
    // the first click (only during install), so a double-click fires this command
    // twice. Each call arms its own detached `open -n` relauncher, and `open -n`
    // unconditionally spawns a NEW instance (bypassing single-instance) — two
    // calls => two app instances running in parallel after an update. Run the
    // teardown+relaunch at most once per process lifetime.
    static RESTARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RESTARTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        log::info!("restart_app: already in progress, ignoring duplicate invocation");
        return;
    }
    log::info!("restart_app: tearing down for relaunch");
    SHUTTING_DOWN.store(true, Ordering::Release);

    // Tauri 2.x has an open bug on macOS (tauri-apps/tauri#13923, #11392)
    // where `request_restart()` and `restart()` exit the process but never
    // relaunch — especially with `tauri-plugin-single-instance` loaded.
    // Workaround: spawn a detached relauncher via `open -n` against this
    // app's .app bundle (which is in-place updated by the updater).
    //
    // The relauncher is armed BEFORE the teardown below, because that teardown
    // can block the main thread for a long time (stop_headroom() does a
    // `child.wait()` with no timeout on the Python backend),
    // observed as "Headroom is not responding". A previous version used a blind
    // `sleep 1` before `open -n`, which raced that teardown: if we hadn't
    // exited (and released the single-instance lock) within 1s, the new
    // instance saw the lock held, focused the dying old window, and bailed —
    // so the app was killed but never came back.
    //
    // Instead the relauncher waits for THIS pid to actually die (lock released)
    // before launching, and force-kills us after a deadline if teardown truly
    // deadlocks, so the lock is always freed and the new instance can boot.
    #[cfg(target_os = "macos")]
    {
        match current_app_bundle_path() {
            Some(bundle) => {
                // Pending now; the helper marks attempted right before its
                // `open`. The next launch's `report_unfinished_restart` reads both.
                let base = storage::app_data_dir();
                storage::mark_restart_pending(&base, env!("CARGO_PKG_VERSION"));
                log::info!("restart_app: relaunching via `open -n` against bundle {bundle:?}");
                spawn_relauncher(&macos_relaunch_snippet(
                    &bundle,
                    &storage::restart_attempted_path(&base),
                    &logging::log_path(),
                ));
            }
            None => {
                // No enclosing .app bundle (dev build, or an app launched from a
                // path with no `.app` ancestor). `open -n` has nothing to target;
                // the app will quit without relaunching.
                log::error!(
                    "restart_app: current_app_bundle_path() returned None (current_exe={:?}); cannot relaunch",
                    std::env::current_exe()
                );
            }
        }
    }

    // Stop the proxy before relaunching so the new build starts a fresh proxy
    // with current args (otherwise the orphan keeps serving traffic and the
    // new desktop reuses it via the reachability check). Without this, any
    // proxy-arg change shipped by an upgrade silently never takes effect.
    {
        let state: tauri::State<'_, AppState> = app.state();
        stop_headroom_for_exit(&state);
    }

    // macOS hands the relaunch to the detached relauncher above, so it exits
    // rather than request_restart(): letting tauri spawn the new process too
    // would leave two instances running. Every other platform relaunches through
    // tauri.
    #[cfg(target_os = "macos")]
    {
        app.exit(0);
    }

    #[cfg(not(target_os = "macos"))]
    {
        app.request_restart();
    }
}

/// The resolved binary when any component of `exe` is a symlink: the same test
/// tauri-utils' `StartingBinary` applies, so `run` re-execs exactly when tauri
/// would refuse the path. The resolved path holds no symlink, so it cannot loop.
#[cfg(target_os = "macos")]
fn symlink_free_exe(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    exe.ancestors()
        .any(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        })
        .then(|| exe.canonicalize().ok())
        .flatten()
}

/// Walks up from `current_exe` to find the enclosing `.app` bundle path.
#[cfg(target_os = "macos")]
fn current_app_bundle_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .map(|p| p.to_path_buf())
}

/// The message shown when the running bundle sits on a read-only filesystem, so
/// an update cannot be swapped into place. See `bundle_dir_is_read_only`.
#[cfg(target_os = "macos")]
const READ_ONLY_BUNDLE_MESSAGE: &str =
    "Headroom cannot update itself because it is running from a read-only folder. \
     If you opened it straight from the disk image, drag Headroom to your \
     Applications folder and open it from there, then check for updates again.";

/// The message shown when the running bundle's path no longer exists.
#[cfg(target_os = "macos")]
const MOVED_BUNDLE_MESSAGE: &str =
    "Headroom cannot update itself because it was moved or deleted while running. \
     Quit Headroom, open it from its current location, then check for updates again.";

/// The message shown when no safety copy of the bundle could be taken, so the
/// install is refused (RUST-WB). See `BundleSafetyCopy`. The OS error follows
/// it, which lets the frontend show a full disk as such.
#[cfg(target_os = "macos")]
const NO_BUNDLE_COPY_MESSAGE: &str =
    "Headroom kept this version because it could not make a backup copy of itself to \
     update safely. Download the newest version from https://extraheadroom.com/dl/mac \
     and replace Headroom in your Applications folder.";

/// The message shown when the running bundle is on another volume than
/// `$TMPDIR`. See `bundle_is_on_another_volume`.
#[cfg(target_os = "macos")]
const OTHER_VOLUME_BUNDLE_MESSAGE: &str =
    "Headroom cannot update itself because it is on a different disk than macOS's \
     temporary folder. Move Headroom to your Applications folder and open it from there, \
     then check for updates again.";

/// The plugin's swap renames the bundle into a `$TMPDIR` folder and the new
/// build out of another, and a rename cannot cross volumes, so a Headroom kept
/// on a second disk failed every install, after the whole download, with a
/// bare "Cross-device link (os error 18)" (RUST-QR).
#[cfg(target_os = "macos")]
fn bundle_is_on_another_volume() -> bool {
    current_app_bundle_path().is_some_and(|bundle| on_other_volumes(&bundle, &std::env::temp_dir()))
}

/// False when either side cannot be read: the install's own error then says
/// more than a guess would.
#[cfg(target_os = "macos")]
fn on_other_volumes(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() != b.dev(),
        _ => false,
    }
}

/// Is `dir` on a read-only filesystem? Probes with a real file create: mode bits
/// say nothing about a read-only MOUNT, and matching `/AppTranslocation/` in the
/// path catches only one of the ways this happens (running straight off the
/// mounted `.dmg` is the other).
///
/// Read-only specifically, not "unwritable": the updater renames the bundle
/// aside to install, and on `PermissionDenied` (a `/Applications` this user does
/// not own) the plugin retries the move under an admin prompt, which works. Only
/// `EROFS` is the dead end, so only `EROFS` may block.
#[cfg(target_os = "macos")]
fn dir_is_read_only(dir: &std::path::Path) -> bool {
    probe_dir_write(dir).is_err_and(|err| is_read_only_filesystem(&err))
}

/// Creates and removes a throwaway file in `dir`: the only honest answer to
/// "can this folder be written", since mode bits miss read-only mounts and ACLs.
#[cfg(unix)]
fn probe_dir_write(dir: &std::path::Path) -> std::io::Result<()> {
    let probe = dir.join(format!(".headroom-write-probe-{}", std::process::id()));
    // direct-write: throwaway write probe, removed right after
    std::fs::File::create(&probe)?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// `EROFS` (30). Raw errno rather than `io::ErrorKind::ReadOnlyFilesystem` so
/// this keeps compiling on the MSRV the CI images pin.
#[cfg(target_os = "macos")]
fn is_read_only_filesystem(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(30)
}

/// Whether the frontend may stage an update with no click. Windows install()
/// exits the app to run the installer (the idle applier runs it instead) and
/// Linux .deb raises a polkit prompt, so a quiet hourly install would ask for
/// a root password every hour; both stay behind an explicit click. macOS and a
/// Linux AppImage qualify only when the in-place swap needs no privileges.
fn silent_install_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        bundle_folder_accepts_writes(current_app_bundle_path().as_deref())
            && !bundle_is_on_another_volume()
    }
    // The plugin renames the image aside and writes the new one at `APPIMAGE`,
    // the path it installs to. Keyed on the bundle type, not on `APPIMAGE`
    // alone: a shell started from another AppImage leaks it into a .deb launch
    // (RUST-CN), and the .deb installer is the one that prompts.
    #[cfg(target_os = "linux")]
    {
        matches!(
            tauri::utils::platform::bundle_type(),
            Some(tauri::utils::config::BundleType::AppImage)
        ) && bundle_folder_accepts_writes(
            std::env::var_os("APPIMAGE")
                .map(std::path::PathBuf::from)
                .as_deref(),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// True only when a real file create in the folder holding `bundle` succeeds
/// and the bundle itself is writable. On `PermissionDenied` (a standard account
/// under the root:admin `/Applications`, the managed-Mac case) the updater
/// plugin retries the swap under an AppleScript admin prompt it runs on the
/// main thread, so a quiet hourly install froze the app behind a password
/// dialog nobody asked for, and cancelling it only queued the next one. Those
/// installs notify instead and prompt only after a click.
///
/// The plugin's swap renames the bundle into a `$TMPDIR` folder, and moving a
/// directory to a new parent also needs write on the directory itself (its
/// `..` entry), so a 755 bundle owned by another admin or by root (a pkg or
/// MDM deploy) hits the same prompt from a writable folder. `access(W_OK)`
/// asks without writing into the signed bundle and honours ACLs like rename.
///
/// A Linux AppImage is a single file and its rename needs only the folder, but
/// it gets the same check: an image this user cannot write is one they did not
/// put there, and declining only costs a click.
#[cfg(unix)]
fn bundle_folder_accepts_writes(bundle: Option<&std::path::Path>) -> bool {
    use std::os::unix::ffi::OsStrExt;

    bundle.is_some_and(|bundle| {
        bundle
            .parent()
            .is_some_and(|dir| probe_dir_write(dir).is_ok())
            && std::ffi::CString::new(bundle.as_os_str().as_bytes())
                .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
    })
}

/// `true` when the running `.app` cannot be replaced in place because the folder
/// holding it is read-only. Two ways in, both ending in a randomized or mounted
/// read-only volume: App Translocation (the app was launched quarantined and
/// never moved to `/Applications`) and running directly off the mounted `.dmg`.
///
/// Without this the updater downloads the whole update first and only then dies
/// on a bare "Read-only file system (os error 30)" (RUST-HA), every check,
/// forever - these installs can never update themselves (RUST-44 is the same
/// cohort, seen from the uninstall side).
#[cfg(target_os = "macos")]
fn bundle_is_read_only() -> bool {
    current_app_bundle_path()
        .as_deref()
        .and_then(std::path::Path::parent)
        .is_some_and(dir_is_read_only)
}

#[cfg(target_os = "macos")]
fn shell_quote_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    // POSIX single-quote escaping: anything inside '...' is literal except
    // ', which we close-escape-open. Safe against spaces / special chars in
    // the bundle path (e.g. `/Applications/Headroom RC.app`).
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The relauncher runs AFTER this process exits, so the Rust logger is gone by
/// the time `open` runs. The script appends its own outcome (open's exit code)
/// to the desktop log so a field failure is diagnosable instead of silent. A
/// non-zero rc points at the launch itself (Gatekeeper, App Translocation, a
/// missing/stale bundle); rc=0 with no relaunch points at the freshly-installed
/// build crashing on its own startup.
#[cfg(target_os = "macos")]
fn macos_relaunch_snippet(
    bundle: &std::path::Path,
    attempted: &std::path::Path,
    log: &std::path::Path,
) -> String {
    let quoted = shell_quote_path(bundle);
    let attempted = shell_quote_path(attempted);
    let log_quoted = shell_quote_path(log);
    format!(
        "touch {attempted}; /usr/bin/open -n {quoted}; rc=$?; echo $rc > {attempted}; \
         echo \"$(date '+%Y-%m-%d %H:%M:%S') relauncher: open -n {quoted} exited rc=$rc (alive=$alive)\" >> {log_quoted}"
    )
}

/// Spawns a detached shell that waits for THIS process to die (so the
/// single-instance lock and the proxy port are released), force-kills it after
/// ~10s if teardown deadlocks, and only then runs `launch`.
///
/// `launch` is a shell snippet and is expected to log its own outcome; `$alive`
/// is in scope for it (0 = we exited on our own, 1 = we had to be killed). The
/// force-kill is the whole point: it is what keeps a blocked teardown from
/// stranding the user on a dead window with no way back to the new build.
#[cfg(target_os = "macos")]
fn spawn_relauncher(launch: &str) {
    let cmd = relauncher_script(std::process::id(), &relauncher_expect_name(), launch);
    match spawn_detached(&cmd) {
        Ok(()) => log::info!("restart_app: relauncher spawned"),
        Err(err) => log::error!("restart_app: failed to spawn relauncher: {err}"),
    }
}

/// Runs `script` in a shell that must OUTLIVE this process. Every caller here
/// is a helper whose whole job starts once we are dead (relaunch us, trash our
/// bundle), so a helper that dies with us does nothing and says nothing.
///
/// A plain `spawn()` is not enough, which cost a user 3m44s of downtime on
/// 2026-09-21: the update installed, the app exited cleanly, and the relauncher
/// never reached its `open` (no outcome line in the log, no process left
/// behind). It had gone 6-for-6 before that and lost the race on a busy box.
/// Three ways a fork child of a quitting macOS GUI app dies, all closed here:
///
/// - It is still our direct child when we exit, so it is in the launchd domain
///   being torn down (`[pid/N] shutting down`, which SIGKILLs what is left in
///   it). `( ... ) &` makes the shell we spawn exit at once, so the real work is
///   reparented to launchd NOW, while we are alive, instead of at our death.
/// - A group-directed kill reaches it. `process_group(0)` puts it in its own.
/// - The orphaned process group gets SIGHUP. Trapped.
///
/// Not `setsid`: macOS ships no such binary, and reparenting plus a fresh
/// process group covers what a new session would buy us here.
#[cfg(target_os = "macos")]
fn spawn_detached(script: &str) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    crate::proc::command("/bin/sh")
        .arg("-c")
        .arg(detached_script(script))
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// `( ... ) &` so the shell we spawn exits immediately and the work inside is
/// reparented to launchd while we are still alive. stdio to `/dev/null`: it
/// runs on after our fds are gone, and it reports by appending to the desktop
/// log rather than through anything it inherited from us.
#[cfg(unix)]
fn detached_script(script: &str) -> String {
    format!("( trap '' HUP; {script} ) >/dev/null 2>&1 &")
}

/// What `ps -o comm=` reports for THIS process, for the identity gate below.
///
/// Not derivable from the executable name: the Linux .deb installs the binary as
/// `/usr/bin/headroom-desktop` but the kernel reports `headroom`, so matching on
/// the file name never fires and the gate silently blocks every force-kill. Read
/// the value the kernel will actually report instead. macOS has no `/proc`, but
/// its `ps -o comm=` prints the full executable path, so the file name matches as
/// a substring there. The unix process sweep (`state::sweep_should_kill`)
/// uses the same value to tell a Headroom parent from a subreaper.
#[cfg(unix)]
pub(crate) fn relauncher_expect_name() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/comm")
            .map(|comm| comm.trim().to_string())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }
}

/// `expect`: what `ps -o comm=` should still report for `pid` at force-kill
/// time. The pid is resolved now but signalled up to 10s later, and by then it
/// may belong to something else entirely - on a box that recycles pids fast, an
/// unguarded `kill -9` lands on an innocent process (and if that process is a
/// session or group leader, it takes the user's whole desktop session with it).
/// Same rule as the port-reclaim path: verify identity before signalling.
#[cfg(target_os = "macos")]
fn relauncher_script(pid: u32, expect: &str, launch: &str) -> String {
    let log_quoted = shell_quote_path(&logging::log_path());
    format!(
        // One line as soon as the detached side is running, because its silence
        // is otherwise unreadable: on 2026-09-21 only the outcome line existed,
        // so a helper that died mid-wait looked exactly like one that never
        // started. Written from inside the subshell, so it also proves the
        // detach itself took.
        "echo \"$(date '+%Y-%m-%d %H:%M:%S') helper: detached, waiting for pid {pid}\" >> {log_quoted}; \
         alive=1; \
         for i in $(seq 1 100); do \
           if ! kill -0 {pid} 2>/dev/null; then alive=0; break; fi; \
           sleep 0.1; \
         done; \
         if [ \"$alive\" = 1 ] && [ -n \"{expect}\" ]; then \
           now=$(ps -o comm= -p {pid} 2>/dev/null); \
           case \"$now\" in \
             *{expect}*) kill -9 {pid} 2>/dev/null; sleep 0.5;; \
             *) alive=stale; \
                echo \"$(date '+%Y-%m-%d %H:%M:%S') relauncher: pid {pid} is now '$now', not ours; not killing\" >> {log_quoted};; \
           esac; \
         fi; \
         {launch}"
    )
}

/// Moves `bundle` into `~/.Trash` (renamed if the name is taken) and logs the
/// outcome, since it runs after the Rust logger is gone.
#[cfg(target_os = "macos")]
fn macos_trash_snippet(bundle: &std::path::Path, log: &std::path::Path) -> String {
    let quoted = shell_quote_path(bundle);
    let log_quoted = shell_quote_path(log);
    format!(
        "base=$(basename {quoted}); \
         dest=\"$HOME/.Trash/$base\"; \
         if [ -e \"$dest\" ]; then dest=\"$HOME/.Trash/${{base%.app}} $(date +%s).app\"; fi; \
         mv -f {quoted} \"$dest\"; rc=$?; \
         echo \"$(date '+%Y-%m-%d %H:%M:%S') uninstall: mv {quoted} -> $dest exited rc=$rc (alive=$alive)\" >> {log_quoted}"
    )
}

/// Best-effort: schedule the running `.app` bundle to be moved to the user's
/// Trash once this process exits. Returns the bundle path that was scheduled,
/// or `None` if there is no enclosing bundle, it is App-Translocated, or the
/// detached helper could not be spawned.
///
/// We can't delete our own running bundle inline, so we spawn a detached shell
/// that waits for our PID to exit (mirroring the `restart_app` relauncher) and
/// then `mv`s the bundle into `~/.Trash`. `mv` is used rather than a Finder
/// "delete" because by the time it runs the app is gone and could not answer a
/// Finder automation (TCC) prompt; moving into `~/.Trash` needs no such
/// permission and keeps the uninstall recoverable.
#[cfg(target_os = "macos")]
fn schedule_app_bundle_trash() -> Option<std::path::PathBuf> {
    let bundle = current_app_bundle_path()?;

    // A read-only folder means the app was launched from the DMG - either
    // App-Translocated to a randomized read-only copy, or running straight off
    // the mounted volume. Either way the `mv` below cannot move it and the real
    // install stays put, so skip it. Probed rather than matched on
    // `/AppTranslocation/`, which misses the mounted-volume half.
    if bundle.parent().is_some_and(dir_is_read_only) {
        // Info, not warn: running off the DMG is the user's setup, not a
        // defect, and the bridge kept filing it (RUST-44, RUST-GD). Same call
        // as the update path's read-only refusal (RUST-9J, RUST-JM).
        log::info!(
            "uninstall: skipping app-bundle removal; read-only bundle path {bundle:?} \
             (launched from the DMG without being moved to /Applications)"
        );
        return None;
    }

    // The same wait-then-act helper the relaunch path uses, which buys the
    // uninstall the two things this hand-rolled copy was missing: a shell that
    // survives our exit (one killed with us leaves the bundle sitting there,
    // silently, after the user asked for it to go), and the identity gate in
    // front of the force-kill.
    let cmd = relauncher_script(
        std::process::id(),
        &relauncher_expect_name(),
        &macos_trash_snippet(&bundle, &logging::log_path()),
    );
    match spawn_detached(&cmd) {
        Ok(()) => {
            log::info!("uninstall: scheduled app-bundle trash for {bundle:?}");
            Some(bundle)
        }
        Err(err) => {
            log::error!("uninstall: failed to spawn app-bundle trasher: {err}");
            None
        }
    }
}

/// Best-effort Windows counterpart of `schedule_app_bundle_trash`: hand off to
/// the NSIS uninstaller so Headroom also leaves Add/Remove Programs, the Start
/// menu and $INSTDIR. `perform_full_cleanup` cannot do any of that itself, and
/// on a currentUser install it cannot even finish the data wipe, because
/// $INSTDIR *is* %LOCALAPPDATA%\Headroom and the running exe is undeletable.
///
/// `/S` makes the uninstaller copy itself to %TEMP% and kill us on the way
/// through, so the whole install dir goes. Its PREUNINSTALL hook re-runs
/// `--uninstall`, which is a no-op sweep by then.
#[cfg(target_os = "windows")]
fn schedule_windows_uninstaller() -> Option<std::path::PathBuf> {
    let uninstaller = std::env::current_exe()
        .ok()?
        .parent()?
        .join("uninstall.exe");
    // Absent for a dev/portable build: cleanup already ran, nothing to hand off.
    if !uninstaller.exists() {
        log::info!("uninstall: no NSIS uninstaller at {uninstaller:?}, skipping");
        return None;
    }
    // RUST-RV: os error 5 on the launch, like the crash guard's RUST-M9.
    match client_adapters::retry_transient_denied(|| {
        crate::proc::command(&uninstaller).arg("/S").spawn()
    }) {
        Ok(_) => {
            log::info!("uninstall: launched NSIS uninstaller {uninstaller:?}");
            Some(uninstaller)
        }
        Err(err) => {
            log::error!("uninstall: failed to launch NSIS uninstaller: {err}");
            None
        }
    }
}

#[tauri::command]
fn show_app_update_notification(app: AppHandle, version: String) -> Result<(), String> {
    show_app_update_notification_impl(&app, &version)
}

fn app_update_notification_body(version: &str) -> String {
    let trimmed = version.trim();
    let lead = if trimmed.is_empty() {
        "A Headroom update is ready to install.".to_string()
    } else {
        format!("Headroom {trimmed} is ready to install.")
    };

    format!("{lead} Open Headroom to review the release and install it.")
}

fn show_app_update_notification_impl(app: &AppHandle, version: &str) -> Result<(), String> {
    let body = app_update_notification_body(version);
    show_notification_impl(
        app,
        "Headroom Update Available",
        &body,
        Some("update".into()),
    )
}

/// The last notification's action and when it showed. No platform tells us
/// about a click (macOS ones are fire-and-forget, see show_notification_impl),
/// so the window open that follows a notification stands in for it: the main
/// window takes the action on focus and opens its view ("billing" -> Upgrade).
static LAST_NOTIFICATION_ACTION: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);
const NOTIFICATION_ACTION_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[tauri::command]
fn show_notification(
    app: AppHandle,
    title: String,
    body: String,
    action: Option<String>,
) -> Result<(), String> {
    show_notification_impl(&app, &title, &body, action.clone())?;
    if let Some(action) = action {
        *LAST_NOTIFICATION_ACTION.lock() = Some((action, std::time::Instant::now()));
    }
    Ok(())
}

/// The action of a notification shown in the last 15 minutes, once.
#[tauri::command]
fn take_notification_action() -> Option<String> {
    take_fresh_notification_action(&LAST_NOTIFICATION_ACTION, std::time::Instant::now())
}

fn take_fresh_notification_action(
    slot: &Mutex<Option<(String, std::time::Instant)>>,
    now: std::time::Instant,
) -> Option<String> {
    slot.lock()
        .take()
        .filter(|(_, at)| now.saturating_duration_since(*at) < NOTIFICATION_ACTION_TTL)
        .map(|(action, _)| action)
}

#[cfg(target_os = "macos")]
fn show_notification_impl(
    app: &AppHandle,
    title: &str,
    body: &str,
    _action: Option<String>,
) -> Result<(), String> {
    let title = title.to_string();
    let body = body.to_string();
    let identifier = if tauri::is_dev() {
        "com.apple.Terminal".to_string()
    } else {
        app.config().identifier.clone()
    };

    std::thread::spawn(move || {
        // set_application is guarded by a Once internally, so repeat calls are cheap.
        let _ = mac_notification_sys::set_application(&identifier);
        let _ = mac_notification_sys::Notification::new()
            .title(&title)
            .message(&body)
            // Waiting for clicks spins a private NSRunLoop in mac-notification-sys
            // and can hold a full CPU core while the notification is pending.
            .asynchronous(true)
            .send();
    });
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn show_notification_impl(
    app: &AppHandle,
    title: &str,
    body: &str,
    _action: Option<String>,
) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| format!("Could not show notification: {e}"))
}

#[tauri::command]
async fn install_addon(app: AppHandle, id: String) -> Result<DashboardState, String> {
    // pip, npx and asset downloads run for minutes; see run_lifecycle_command.
    run_lifecycle_command(app, move |app| {
        // The reason reached only the UI, so a user who missed it left a log
        // with nothing in it (no node, no CLI found: both fail before any run).
        install_addon_blocking(&app, &id)
            .inspect_err(|err| log::info!("addon {id}: install failed: {err}"))
    })
    .await
}

fn install_addon_blocking(app: &AppHandle, id: &str) -> Result<DashboardState, String> {
    let state: State<'_, AppState> = app.state();
    match id {
        "markitdown" => {
            // markitdown[all] shares the runtime venv; a pip run beside the
            // upgrade's replaces the same files twice.
            refuse_venv_cli_during_upgrade(&state)?;
            state
                .tool_manager
                .install_markitdown()
                .map_err(|err| err.to_string())?;
            client_adapters::enable_markitdown_integration(
                &state.tool_manager.markitdown_entrypoint(),
                &state.tool_manager.markitdown_shim_path(),
                &state.tool_manager.managed_python(),
            )
            .map_err(|err| {
                format!("markitdown installed but enabling integration failed: {err:#}")
            })?;
        }
        "rtk" => {
            state
                .tool_manager
                .install_rtk()
                .map_err(|err| err.to_string())?;
            client_adapters::set_rtk_enabled(
                true,
                &state.tool_manager.rtk_entrypoint(),
                &state.tool_manager.managed_python(),
            )
            .map_err(|err| format!("rtk installed but enabling integration failed: {err:#}"))?;
        }
        "ponytail" | "caveman" | "chisle" => {
            let outdated = state
                .tool_manager
                .install_plugin(id)
                .map_err(|err| err.to_string())?;
            if let Some(host) = outdated {
                let name = match id {
                    "caveman" => "Caveman",
                    "chisle" => "Chisle",
                    _ => "Ponytail",
                };
                let other = if host == "Codex" {
                    "Claude Code"
                } else {
                    "Codex"
                };
                let _ = show_notification_impl(
                    app,
                    &format!("Update the {host} CLI to finish {name} setup"),
                    &format!("{name} is installed for {other}. Your {host} CLI is too old to add it -- update the {host} CLI, then re-install {name} to enable it there too."),
                    None,
                );
            }
        }
        "serena" => {
            state
                .tool_manager
                .install_serena()
                .map_err(|err| err.to_string())?;
        }
        "context7" => {
            state
                .tool_manager
                .install_context7()
                .map_err(|err| err.to_string())?;
        }
        "codebase-memory" => {
            state
                .tool_manager
                .install_codebase_memory()
                .map_err(|err| err.to_string())?;
        }
        other => return Err(format!("unknown addon: {other}")),
    }
    Ok(state.dashboard())
}

#[tauri::command]
async fn set_addon_enabled(
    app: AppHandle,
    id: String,
    enabled: bool,
) -> Result<DashboardState, String> {
    run_lifecycle_command(app, move |app| {
        set_addon_enabled_blocking(&app, &id, enabled)
    })
    .await
}

fn set_addon_enabled_blocking(
    app: &AppHandle,
    id: &str,
    enabled: bool,
) -> Result<DashboardState, String> {
    let state: State<'_, AppState> = app.state();
    match id {
        "markitdown" => {
            state
                .tool_manager
                .set_markitdown_enabled(enabled)
                .map_err(|err| err.to_string())?;
            if enabled {
                client_adapters::enable_markitdown_integration(
                    &state.tool_manager.markitdown_entrypoint(),
                    &state.tool_manager.markitdown_shim_path(),
                    &state.tool_manager.managed_python(),
                )
                .map_err(|err| err.to_string())?;
            } else {
                client_adapters::disable_markitdown_integration(
                    &state.tool_manager.markitdown_shim_path(),
                )
                .map_err(|err| err.to_string())?;
            }
        }
        "ponytail" | "caveman" | "chisle" => {
            state
                .tool_manager
                .set_plugin_enabled(id, enabled)
                .map_err(|err| err.to_string())?;
        }
        "serena" => {
            state
                .tool_manager
                .set_serena_enabled(enabled)
                .map_err(|err| err.to_string())?;
        }
        "context7" => {
            state
                .tool_manager
                .set_context7_enabled(enabled)
                .map_err(|err| err.to_string())?;
        }
        "codebase-memory" => {
            state
                .tool_manager
                .set_codebase_memory_enabled(enabled)
                .map_err(|err| err.to_string())?;
        }
        other => return Err(format!("unknown addon: {other}")),
    }
    Ok(state.dashboard())
}

#[tauri::command]
async fn uninstall_addon(app: AppHandle, id: String) -> Result<DashboardState, String> {
    run_lifecycle_command(app, move |app| uninstall_addon_blocking(&app, &id)).await
}

fn uninstall_addon_blocking(app: &AppHandle, id: &str) -> Result<DashboardState, String> {
    let state: State<'_, AppState> = app.state();
    match id {
        "markitdown" => {
            refuse_venv_cli_during_upgrade(&state)?;
            let _ = client_adapters::disable_markitdown_integration(
                &state.tool_manager.markitdown_shim_path(),
            );
            state
                .tool_manager
                .uninstall_markitdown()
                .map_err(|err| err.to_string())?;
        }
        "rtk" => {
            client_adapters::set_rtk_enabled(
                false,
                &state.tool_manager.rtk_entrypoint(),
                &state.tool_manager.managed_python(),
            )
            .map_err(|err| err.to_string())?;
            state
                .tool_manager
                .uninstall_rtk()
                .map_err(|err| err.to_string())?;
        }
        "ponytail" | "caveman" | "chisle" => {
            state
                .tool_manager
                .uninstall_plugin(id)
                .map_err(|err| err.to_string())?;
        }
        "serena" => {
            state
                .tool_manager
                .uninstall_serena()
                .map_err(|err| err.to_string())?;
        }
        "context7" => {
            state
                .tool_manager
                .uninstall_context7()
                .map_err(|err| err.to_string())?;
        }
        "codebase-memory" => {
            state
                .tool_manager
                .uninstall_codebase_memory()
                .map_err(|err| err.to_string())?;
        }
        other => return Err(format!("unknown addon: {other}")),
    }
    Ok(state.dashboard())
}

fn emit_bootstrap_progress(app: &AppHandle, state: &AppState) {
    let _ = app.emit("bootstrap_progress", state.bootstrap_progress());
}

/// Fire-and-forget, download-only warm-up for the consented bootstrap: pulls
/// the Python tarball and pinned wheel into the downloads cache while the
/// user is still in signup/client-setup. Failures log at info, not warn —
/// offline here is normal (bootstrap simply downloads later) and warn would
/// ship every offline launcher to Sentry.
#[tauri::command]
fn prefetch_bootstrap_artifacts(app: AppHandle) {
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app.state();
        let started = std::time::Instant::now();
        match state.tool_manager.prefetch_bootstrap_artifacts() {
            Ok(()) => log::info!(
                "bootstrap artifact prefetch finished in {:.1}s",
                started.elapsed().as_secs_f64()
            ),
            Err(err) => log::info!("bootstrap artifact prefetch skipped: {err:#}"),
        }
    });
}

#[tauri::command]
fn start_bootstrap(app: AppHandle) -> Result<(), String> {
    let already_installed = {
        let state: tauri::State<'_, AppState> = app.state();
        let already_installed = state.begin_bootstrap();
        // Sends the joined install's real progress over the caller's 2%.
        emit_bootstrap_progress(&app, &state);
        let Some(already_installed) = already_installed else {
            return Ok(());
        };
        already_installed
    };

    if !already_installed {
        pricing::report_funnel_step(&app, "bootstrap_started");
    }

    let app_handle = app.clone();
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app_handle.state();

        if !already_installed {
            let result = state.tool_manager.bootstrap_all_with_progress(|step| {
                state.update_bootstrap_step(step);
                emit_bootstrap_progress(&app_handle, &state);
            });
            if let Err(err) = result {
                let kind = classify_bootstrap_failure(&err);
                // Dedupe repeat captures per machine: a policy verdict (e.g.
                // Application Control) fails identically on every relaunch,
                // and RUST-AN was one machine re-filing it 21 times in a day.
                if state
                    .tool_manager
                    .should_capture_bootstrap_failure(&bootstrap_capture_key(&err, kind))
                {
                    capture_bootstrap_failure(&err, kind);
                } else {
                    log::warn!(
                        "skipping Sentry capture for bootstrap_failed ({}): same failure \
                         reported within 24h",
                        kind.as_str()
                    );
                }
                // This failure got a verdict and a Sentry event; drop the
                // attempt marker so the next launch does not also report it
                // as bootstrap_abandoned.
                state.tool_manager.clear_bootstrap_attempt();
                *state.bootstrap_failure_report.lock() = Some(BootstrapFailureReport {
                    kind: kind.as_str().into(),
                    detail: tool_manager::compact_pip_failure(&err),
                });
                state.mark_bootstrap_failed(user_message_for(kind));
                emit_bootstrap_progress(&app_handle, &state);
                pricing::report_funnel_step(&app_handle, "bootstrap_failed");
                return;
            }

            if let Err(err) = client_adapters::ensure_rtk_integrations(
                &state.tool_manager.rtk_entrypoint(),
                &state.tool_manager.managed_python(),
            ) {
                log::log!(
                    client_adapters::user_file_failure_level(&err),
                    "RTK integrations failed after start_bootstrap thread: {err:#}"
                );
            }
        }

        // Show "Starting Headroom" in the install loader while we wait for the
        // proxy to come up. This runs for both fresh installs and already-installed
        // re-runs. On a fresh machine macOS Gatekeeper scans the entire venv on
        // first execution (30-60s); keeping `complete: false` here means the user
        // cannot click Continue until the proxy is actually reachable.
        state.mark_bootstrap_proxy_starting();
        emit_bootstrap_progress(&app_handle, &state);

        // Hold `runtime_starting = true` for the entire spawn + wait window so
        // the tray spinner and UI share a single source of truth for "headroom
        // is booting but not yet serving". `ensure_headroom_running` toggles
        // this flag internally, but flips it back to false the instant
        // `start_headroom_background()` returns (process spawn only, not
        // readiness) — so we re-assert it here, *after* that call, and clear
        // it only once the proxy is reachable (or we time out). This mirrors
        // `warm_runtime_on_launch`.
        // Seed the output-shaper savings baseline BEFORE starting the proxy
        // (runtime is installed by this point). The proxy's recorder loads the
        // baseline once at boot and clobbers a later write on flush, so seeding
        // first is what lets the dashboard estimate appear without an app
        // relaunch. Idempotent and bounded; we are on the bootstrap thread, so
        // the one-time scan does not block the UI.
        state.tool_manager.seed_verbosity_baseline_if_needed();

        let ensure_result = state.ensure_headroom_running();
        let mut proxy_reachable = false;
        state.set_runtime_starting(true);

        if let Err(err) = ensure_result {
            log::debug!("headroom auto-start failed after bootstrap: {err}");
            // Bootstrap finishes and immediately tries to start the proxy;
            // a port conflict here counts as a "fresh launch" stuck case.
            let handled = port_conflict::note_proxy_failed(&err, true);
            if !handled {
                capture_headroom_start_failure("headroom auto-start failed after bootstrap", &err);
            }
            // Fall through so the user is not stuck on the install loader
            // indefinitely. The install screen shows the startup error instead.
        } else {
            port_conflict::note_proxy_started();
            // The intercept layer on 6767 is always bound by the Rust app, so
            // reachability really means "headroom's backend on 6768 is up".
            // We probe it by hitting 6767/readyz — the intercept forwards to
            // 6768, answering 503 (local, no upstream fallback for proxy
            // paths) until the backend actually responds, so a 2xx confirms
            // the full chain is live. Gatekeeper's first-launch
            // scan of the bundled venv can take 30-60s, so we wait up to 60s
            // to match the ETA shown to the user.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while std::time::Instant::now() < deadline {
                if state::headroom_proxy_reachable() {
                    proxy_reachable = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }

        state.clear_upgrade_failure_after_bootstrap(proxy_reachable);
        state.set_runtime_starting(false);
        state.mark_bootstrap_complete();
        emit_bootstrap_progress(&app_handle, &state);
        pricing::report_funnel_step(&app_handle, "bootstrap_completed");
    });

    Ok(())
}

#[derive(Copy, Clone, Debug)]
enum BootstrapFailureKind {
    /// Corporate proxy / AV / VPN injecting a self-signed root, so pip can't
    /// verify pypi.org or github.com. Not our bug, but users here are stuck
    /// until they configure `REQUESTS_CA_BUNDLE` or disable TLS inspection.
    SslInterception,
    /// Python's `tempfile` couldn't create a directory in any candidate
    /// location (TMPDIR, /tmp, /var/tmp, /usr/tmp, cwd). Disk full, TCC
    /// blocking writes, or a stale macOS per-user temp dir. Not our bug,
    /// but the default "couldn't download a file" message is misleading
    /// because pip never even got to the network.
    NoUsableTempDir,
    /// Transient network/download problem: the server returned a 5xx (e.g.
    /// GitHub's 504 Gateway Time-out on a release asset), the connection was
    /// reset, DNS failed, or a request timed out. Not our bug and not the
    /// user's environment — it's self-recoverable, so we frame it softly and
    /// the user just needs to click Try again.
    NetworkDownload,
    /// Our lock pinned a version that has no wheel for this interpreter or
    /// platform, so pip resolves nothing and *every* retry fails identically
    /// (RUST-6S/RUST-1G: `onnxruntime==1.27.0` on Intel macOS, where releases
    /// stop at 1.23.2). This is a defect in a build we shipped, not a fault of
    /// the user's machine — the only fix is a newer app, so the message must
    /// send them to the updater instead of to their network settings.
    UnsupportedPin,
    /// The OS refused a read/write pip needed -- a TCC prompt denied, an MDM or
    /// endpoint-protection policy guarding the app-support directory, or a
    /// half-owned venv left by an install that ran as another user. Retrying
    /// changes nothing until the permission does, so the message must not send
    /// the user back to the Try again button.
    Permission,
    /// Windows loaded a foreign OpenSSL into our interpreter. `_ssl.pyd` does
    /// not provide `OPENSSL_Applink`, so a libcrypto built with uplink aborts
    /// the moment it is used -- ensurepip dies before pip speaks a word
    /// (RUST-8K). Nothing about the machine will change on its own, so like
    /// `Permission` this must not send the user back to Try again: 25 events
    /// from one host were 25 relaunches into the same wall.
    SslLibraryConflict,
    /// Windows Application Control (Smart App Control, WDAC, or AppLocker)
    /// refused to run a file we just extracted: "An Application Control policy
    /// has blocked this file" (os error 4551). A policy verdict, so every
    /// retry hits the same wall (RUST-8K, third cause: venv creation died on
    /// it, and the retry got further only for _ssl's DLLs to be blocked the
    /// same way). The user action is a security setting, not Try again.
    AppControlBlocked,
    /// Antivirus removed or blocked a file we had just written: pip's own
    /// download vanished from its `pip-unpack-*` temp dir between download and
    /// install (RUST-8K, 2026-10-14, same wheel on every attempt), or `_ssl`
    /// would not load so urllib has no `HTTPSHandler` (RUST-8K, 2026-10-07;
    /// that host's retry five hours later went through). Both told the user to
    /// check their internet. Unlike App Control a retry can work once a scan
    /// settles, so the message offers Try again before the quarantine.
    SecuritySoftware,
    /// pip fell back to building a package from source and the build failed.
    /// Since every install passes `--only-binary=:all:` (see `PIP_ONLY_BINARY`)
    /// this should be unreachable, so reaching it means *we* shipped a lock or
    /// a vendored wheel that does not cover this machine. Never tell the user
    /// to install Xcode: needing a compiler at all is our bug, not their setup.
    SourceBuild,
    /// The disk filled up mid-install. It fell through to `Other`, whose message
    /// sends the user to their network, and `capture_bootstrap_failure` skips
    /// Sentry for it, so nothing else ever named the cause (support 2026-10-19).
    DiskFull,
    Other,
}

impl BootstrapFailureKind {
    fn as_str(self) -> &'static str {
        match self {
            BootstrapFailureKind::SslInterception => "ssl_interception",
            BootstrapFailureKind::NoUsableTempDir => "no_usable_tempdir",
            BootstrapFailureKind::NetworkDownload => "network_download",
            BootstrapFailureKind::UnsupportedPin => "unsupported_pin",
            // Same vocabulary as `pip_failure_category`, so a support mail's
            // failure_kind lines up with the pip-layer Sentry issue.
            BootstrapFailureKind::Permission => "permission",
            BootstrapFailureKind::SslLibraryConflict => "ssl_library_conflict",
            BootstrapFailureKind::AppControlBlocked => "app_control_blocked",
            BootstrapFailureKind::SecuritySoftware => "security_software",
            BootstrapFailureKind::SourceBuild => "build",
            BootstrapFailureKind::DiskFull => "disk_full",
            BootstrapFailureKind::Other => "other",
        }
    }
}

/// Sentry drops an extra larger than roughly 16KB, so every log/output tail we
/// attach is capped well under that. One constant so the three call sites stay
/// in step.
const SENTRY_EXTRA_TAIL_BYTES: usize = 12_000;

/// Last `max_bytes` of `text`, prefixed with how much was dropped.
///
/// Slices on a char boundary. The three call sites this replaced each did
/// `&s[s.len() - 12_000..]` with a raw byte offset, which panics ("byte index N
/// is not a char boundary") the moment the cut lands mid-codepoint -- and these
/// inputs are precisely where non-ASCII turns up: app logs quoting Windows
/// paths with accented usernames, and Python's non-ASCII startup banner
/// (RUST-7C). Panicking here loses the very report being assembled, and on the
/// `bootstrap_abandoned` path it happens during startup, before there is a
/// window to show anything in.
pub(crate) fn tail_bytes_for_sentry(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    // Round the cut forward to the next boundary: dropping a few extra bytes is
    // always safe, and this can never run past the end because `text.len()` is
    // itself a boundary.
    let mut cut = text.len() - max_bytes;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    format!("[truncated {cut} bytes]\n...{}", &text[cut..])
}

/// Drop the per-request connection-pool debug lines from an app-log tail.
///
/// The health poll opens a connection to the local proxy several times a second
/// and `reqwest` logs every one, so on a machine that sat at a bootstrap step
/// for minutes these crowd out everything else. RUST-9Y spent its entire 12KB
/// budget on them and arrived with nothing about the install in it at all,
/// which is the one thing the extra exists to carry. Only this exact line is
/// dropped -- connection *failures* and every other target are kept.
fn strip_connection_noise(log: &str) -> String {
    log.lines()
        .filter(|line| !line.contains("reqwest::connect: starting new connection"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn classify_bootstrap_failure(err: &anyhow::Error) -> BootstrapFailureKind {
    // pip/venv failures surface as CommandFailure, where stdout/stderr carry the
    // real signal. Our own reqwest downloads (Python runtime, rtk binary) have no
    // CommandFailure, so fall back to the formatted error chain for those.
    let cmd_failure = err
        .chain()
        .find_map(|e| e.downcast_ref::<tool_manager::CommandFailure>());
    let haystack = match cmd_failure {
        Some(failure) => format!("{}\n{}", failure.stdout, failure.stderr),
        None => format!("{err:#}"),
    };

    if haystack.contains("CERTIFICATE_VERIFY_FAILED")
        || haystack.contains("self-signed certificate in certificate chain")
        || haystack.contains("self signed certificate in certificate chain")
        // rustls, for our own reqwest downloads: no root in the OS store or
        // the bundled list signs the chain. Checked before the network needles
        // because the same chain also says "error sending request".
        || haystack.contains("invalid peer certificate: UnknownIssuer")
    {
        BootstrapFailureKind::SslInterception
    } else if is_ssl_library_conflict_signal(&haystack) {
        BootstrapFailureKind::SslLibraryConflict
    } else if is_windows_app_control_block(&haystack) {
        BootstrapFailureKind::AppControlBlocked
    } else if is_security_software_removal_signal(&haystack) {
        BootstrapFailureKind::SecuritySoftware
    } else if is_disk_full_signal(&haystack) {
        BootstrapFailureKind::DiskFull
    } else if haystack.contains("No usable temporary directory found") {
        BootstrapFailureKind::NoUsableTempDir
    } else if is_unsupported_pin_signal(&haystack) {
        BootstrapFailureKind::UnsupportedPin
    } else if is_permission_signal(&haystack) {
        BootstrapFailureKind::Permission
    } else if is_source_build_signal(&haystack) {
        BootstrapFailureKind::SourceBuild
    } else if is_network_download_signal(&haystack) {
        BootstrapFailureKind::NetworkDownload
    } else {
        BootstrapFailureKind::Other
    }
}

/// True when a foreign OpenSSL aborted the interpreter.
///
/// Shares its signal string with `pip_failure_category`'s `openssl-applink`
/// bucket so the two layers agree. `OPENSSL_Uplink` alone is enough: the abort
/// prints it whether or not the `no OPENSSL_Applink` line survives the pipe.
fn is_ssl_library_conflict_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no openssl_applink") || lower.contains("openssl_uplink")
}

/// True when Windows Application Control (Smart App Control, WDAC, AppLocker)
/// blocked a file we just extracted. Windows localizes the prose like every
/// other error, so the numeric code is the locale-independent handle
/// (ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION = 4551). Shares its strings with
/// `pip_failure_category`'s `app-control` bucket so the two layers agree.
fn is_app_control_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("application control policy has blocked")
        || lower.contains("(os error 4551)")
        // The same verdict as an NTSTATUS exit code: python.exe exits
        // STATUS_SYSTEM_INTEGRITY_POLICY_VIOLATION when the policy refuses a
        // DLL it loads at startup, before printing anything (RUST-SE).
        || lower.contains("0xc0e90002")
        // Windows localizes the verdict and only `CreateProcess` failures
        // carry the numeric code. When the policy blocks a DLL that Python is
        // importing, CPython reports it as an ImportError with the OS prose
        // and no code at all (RUST-BB/BA: `_sqlite3`, Spanish Windows). The
        // Spanish text is verbatim from those events; the structural check in
        // `is_blocked_runtime_dll_signal` covers every other locale.
        || lower.contains("control de aplicaciones bloque")
}

/// True when a venv's `python.exe` redirector ran but Windows refused to start
/// the base interpreter it points at. CPython's venv launcher prints `Unable to
/// create process using '"<home>\python.exe" ...'` and exits 101 without the
/// Windows reason (RUST-29/6S: an App Control host whose `_core` DLL and venv
/// exe had been blocked on earlier days). A missing base is exit 103 / `No
/// Python at`, so the file is there and Windows declined to run it. distlib's
/// script launcher (`headroom.exe`) prints the same words after `Fatal error in
/// launcher:`, usually because the venv's python is gone, so that line is not
/// this.
pub(crate) fn is_venv_base_spawn_refused_signal(text: &str) -> bool {
    text.to_ascii_lowercase().lines().any(|line| {
        line.contains("unable to create process using") && !line.contains("fatal error in launcher")
    })
}

/// Every shape a Windows App Control block (Smart App Control, WDAC,
/// AppLocker) takes in our errors, as opposed to antivirus or EDR.
pub(crate) fn is_windows_app_control_block(text: &str) -> bool {
    is_app_control_signal(text)
        || is_blocked_runtime_dll_signal(text)
        || is_venv_base_spawn_refused_signal(text)
}

/// True when security software removed or blocked a file we had just written:
/// pip's own download ([`is_pip_download_removed_signal`]), or `_ssl`, which
/// fails to load without saying why because urllib swallows the ImportError and
/// only the missing `HTTPSHandler` shows. Shares its strings with
/// `pip_failure_category`'s `download-removed` and `ssl-missing`.
pub(crate) fn is_security_software_removal_signal(text: &str) -> bool {
    is_pip_download_removed_signal(text)
        || text
            .to_ascii_lowercase()
            .contains("cannot import name 'httpshandler'")
}

/// True when a wheel pip had just downloaded was gone when pip opened it again.
/// pip writes every download into a `pip-unpack-*` temp dir and reads it back
/// moments later, so ENOENT on that path means something took the file from
/// under it. Errno 2 is the C runtime's text and WinError 2 the code, so both
/// survive a localized Windows.
pub(crate) fn is_pip_download_removed_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("pip-unpack-") && (lower.contains("[errno 2]") || lower.contains("[winerror 2]"))
}

/// True when Windows refused to load one of the bundled interpreter's own
/// extension DLLs.
///
/// CPython reports that as `ImportError: DLL load failed while importing
/// <module>: <reason>`. The prefix is CPython's and English on every locale;
/// the reason is Windows' `FormatMessage` prose, localized, and for an
/// Application Control verdict it carries no numeric code -- so it slips past
/// `is_app_control_signal` on any non-English machine (RUST-BB/BA/5C: one host,
/// Spanish Windows, `_sqlite3` blocked, filed as three Error-level issues).
///
/// Scoped to the standard-library extensions that python-build-standalone
/// ships: those are self-contained (their dependent DLLs sit in the same
/// folder), so a load failure is a policy or antivirus verdict on our freshly
/// installed files, or a quarantined one -- not a dependency the user could
/// install. Third-party extensions (onnxruntime, torch) are deliberately NOT
/// here: their load failures are usually a missing Visual C++ runtime, which
/// `classify_startup_error` handles from onnxruntime's own English warning.
pub(crate) fn is_blocked_runtime_dll_signal(text: &str) -> bool {
    const STDLIB_EXTENSIONS: &[&str] = &[
        "_sqlite3",
        "_ssl",
        "_ctypes",
        "_socket",
        "_hashlib",
        "_bz2",
        "_lzma",
        "_decimal",
        "_multiprocessing",
        "_asyncio",
        "_overlapped",
        "_queue",
        "_uuid",
        "_elementtree",
        "_zoneinfo",
        "pyexpat",
        "select",
        "unicodedata",
        // Our wheel's own Rust extension (`headroom._core`), a hard import
        // with no Python fallback upstream. Same self-contained shape as the
        // stdlib set: PyO3 links only the CRT python.exe already loaded, so a
        // load failure is a verdict on our freshly written .pyd (RUST-C8/CY:
        // German Windows, "Eine Anwendungssteuerungsrichtlinie hat diese
        // Datei blockiert", no code, filed as two Errors per launch).
        "_core",
    ];
    // Anchor on `dll load failed` and step over an optional `while `: CPython
    // 3.8+ writes "while importing", but the copy of this chain that reaches us
    // is not always CPython's own -- upstream re-wraps the traceback into
    // `last_startup_error`, and RUST-5C's event carries both spellings across
    // its two fields. The module name after it is what makes the match
    // specific, so tolerating the shorter phrasing costs no precision.
    const MARKER: &str = "dll load failed ";
    let lower = text.to_ascii_lowercase();
    // A refused `_ctypes` that never says so: pip's vendored platformdirs takes
    // its registry fallback only when `import ctypes` raised, and swallows that
    // ImportError. The fallback then dies on a missing Shell Folders value, so
    // this frame in a traceback IS the block (RUST-8K/GR: the retry on a host
    // whose first attempt was refused `select`, told "check your internet").
    if lower.contains("get_win_folder_from_registry") {
        return true;
    }
    let mut rest = lower.as_str();
    while let Some(idx) = rest.find(MARKER) {
        let after = &rest[idx + MARKER.len()..];
        let after = after.strip_prefix("while ").unwrap_or(after);
        let module = after
            .strip_prefix("importing ")
            .unwrap_or("")
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("");
        if STDLIB_EXTENSIONS.contains(&module) {
            return true;
        }
        rest = after;
    }
    false
}

/// PATH directories holding an OpenSSL that could be loaded into our
/// interpreter ahead of the one we ship.
///
/// The abort says only that the wrong libcrypto won, never whose it is, which
/// is why RUST-8K sat unactionable. Windows resolves a DLL by base name, so
/// naming every PATH directory that has one turns "some program on your PC"
/// into a directory the user can act on. Our own runtime is never on PATH, so
/// every hit here is foreign by construction.
///
/// Returns an empty list off Windows, where these names do not exist -- no
/// `cfg`, so the scan stays testable on any platform.
pub(crate) fn conflicting_openssl_dirs(path_var: &str) -> Vec<String> {
    const NAMES: &[&str] = &["libcrypto-3-x64.dll", "libssl-3-x64.dll"];
    let mut hits = Vec::new();
    for dir in std::env::split_paths(path_var) {
        if NAMES.iter().any(|name| dir.join(name).is_file()) {
            let shown = dir.display().to_string();
            if !hits.contains(&shown) {
                hits.push(shown);
            }
        }
    }
    hits
}

/// True when pip could not resolve a pin at all — no wheel exists for this
/// interpreter/platform. Checked before [`is_network_download_signal`] because
/// pip echoes every index and find-links URL it consulted, so an unrelated
/// timeout word in that preamble must not steal the classification.
fn is_unsupported_pin_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // "No matching distribution" is only a verdict about OUR pin when pip
    // actually read an index. When every index/find-links fetch died
    // (RUST-90/91: TLS-broken middleware on one machine), pip reports every
    // pin as "(from versions: none)" -- that is the network, and calling it
    // unsupported_pin sends the user to the updater instead of their
    // connection.
    if tool_manager::pip_index_fetch_failed(&lower) {
        return false;
    }
    lower.contains("no matching distribution found")
        || lower.contains("could not find a version that satisfies")
}

/// True when the OS refused an operation pip needed. Shares its signal strings
/// with `pip_failure_category`'s `permission` bucket so the two layers agree.
/// Checked before [`is_network_download_signal`] for the same reason as
/// [`is_unsupported_pin_signal`]: pip's index-URL preamble is full of network
/// vocabulary that would otherwise win.
fn is_permission_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("check the permissions")
        || lower.contains("access is denied")
        || lower.contains("errno 13")
}

/// True when pip tried to build a package from source and failed. Mirrors
/// `pip_failure_category`'s `build` bucket.
fn is_source_build_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("failed building wheel")
        || lower.contains("microsoft visual c++")
        || lower.contains("error: subprocess-exited-with-error")
}

/// True when a bootstrap failure looks like a transient network/download
/// problem (server 5xx, connection reset, DNS failure, request timeout) rather
/// than a configuration or environment fault. These are self-recoverable: the
/// user just needs to retry, so we frame them softly and report them to Sentry
/// as warnings instead of errors.
fn is_network_download_signal(text: &str) -> bool {
    // Signatures from reqwest (`error_for_status`, transport errors) and curl/pip
    // network failures. Lowercased once; keep entries lowercase.
    const SIGNALS: &[&str] = &[
        "http status server error", // reqwest error_for_status on any 5xx
        "gateway time-out",         // 502/504 from GitHub's edge
        "bad gateway",
        "service unavailable",
        "error sending request",
        "reading download body", // our own download cut mid-transfer (RUST-GV)
        "could not fetch url",   // pip: an index/find-links fetch died
        "http error",            // pip: a 4xx/5xx on a listed file (RUST-6S: a proxy's 403)
        "max retries exceeded",  // urllib3 inside pip
        "operation timed out",
        "connection timed out",
        "timed out",
        "connection refused",
        "connection reset",
        "connection closed",
        "tcp connect error",
        "dns error",
        "failed to lookup address",
        "could not resolve host",
        "network is unreachable",
        "temporary failure in name resolution",
    ];
    let lower = text.to_ascii_lowercase();
    SIGNALS.iter().any(|signal| lower.contains(signal))
}

fn user_message_for(kind: BootstrapFailureKind) -> &'static str {
    match kind {
        BootstrapFailureKind::SslInterception => {
            "Installation failed: your network is intercepting secure connections \
             (self-signed certificate in the TLS chain), so Headroom can't verify \
             pypi.org or github.com. This usually means a corporate proxy, VPN, or \
             antivirus is inspecting HTTPS traffic. Set both the REQUESTS_CA_BUNDLE \
             and SSL_CERT_FILE environment variables to your organization's CA \
             bundle, or disable TLS inspection for pypi.org, \
             files.pythonhosted.org, github.com, and huggingface.co, then restart \
             the app. Contact support@extraheadroom.com if you need help."
        }
        BootstrapFailureKind::NoUsableTempDir => {
            "Installation failed: Headroom can't create temporary files on this \
             computer. This usually means your disk is full, or security software \
             (like an MDM profile or endpoint protection) is blocking writes to the \
             system temporary folder (%TEMP% on Windows, /tmp and /var/folders on a \
             Mac, /tmp on Linux). Free up disk space, restart your computer, and try \
             again. If it still fails, contact support@extraheadroom.com."
        }
        BootstrapFailureKind::NetworkDownload => {
            "Couldn't reach the download server. This is usually a temporary \
             network or server hiccup, not a problem with your computer. Check your \
             internet connection and click Try again. If it keeps failing, a \
             firewall, VPN, or corporate proxy may be blocking pypi.org and \
             files.pythonhosted.org - try another network or contact \
             support@extraheadroom.com."
        }
        BootstrapFailureKind::UnsupportedPin => {
            "Installation failed: this version of Headroom can't build its \
             runtime on this computer - one of its components has no release \
             for your processor. This is a bug in the version you're running, not \
             a problem with your machine, and retrying will keep failing. \
             Click Check for updates to get a newer Headroom, which fixes it. \
             If no update is offered, contact support@extraheadroom.com."
        }
        BootstrapFailureKind::Permission => {
            "Installation failed: Headroom wasn't allowed to write the files it \
             needs. That is almost always security software, an MDM profile, or \
             a permission prompt that was declined - not your network, and not \
             something clicking Try again will change. Restart your computer and \
             reopen Headroom. If it still fails, use Contact support below and \
             we'll read the details it sends."
        }
        BootstrapFailureKind::SslLibraryConflict => {
            "Installation failed: another program on this PC has put a conflicting \
             copy of OpenSSL (libcrypto-3-x64.dll or libssl-3-x64.dll) on your \
             PATH, and Windows loads it into Headroom's Python instead of ours. \
             That crashes the installer before it starts, and clicking Try again \
             will keep hitting it. Search your PATH for those two files - older \
             Git, PostgreSQL, OpenVPN and Anaconda installs are the usual sources \
             - remove that folder from PATH, then restart your PC. Use Contact \
             support below and we'll read the details it sends, including which \
             folders we found."
        }
        BootstrapFailureKind::AppControlBlocked => {
            "Installation failed: Windows Application Control (Smart App Control, \
             AppLocker, or a company WDAC policy) blocked the files Headroom just \
             installed, and clicking Try again will keep hitting the same block. \
             On a personal PC this is usually Smart App Control: open Windows \
             Security > App & browser control > Smart App Control settings and \
             turn it off. On a work PC, ask your IT team to allow Headroom's install folder \
             (%LOCALAPPDATA%\\Headroom). Use Contact support below and we'll read \
             the details it sends."
        }
        BootstrapFailureKind::SecuritySoftware if cfg!(windows) => {
            "Installation failed: security software on this PC removed or blocked a \
             file Headroom had just downloaded. This is not a network problem. A \
             scan that hasn't finished often causes it, so wait a minute and click \
             Try again. If it fails again, open your antivirus's quarantine or \
             protection history (for Microsoft Defender: Windows Security > Virus & \
             threat protection > Protection history), restore and allow the Headroom \
             or Python file it lists, then click Try again. Use Contact support below \
             and we'll read the details it sends."
        }
        BootstrapFailureKind::SecuritySoftware => {
            "Installation failed: security software on this computer removed or \
             blocked a file Headroom had just downloaded. This is not a network \
             problem. A scan that hasn't finished often causes it, so wait a minute \
             and click Try again. If it fails again, check your antivirus's \
             quarantine for a Headroom or Python file, restore and allow it, then \
             click Try again. Use Contact support below and we'll read the details \
             it sends."
        }
        BootstrapFailureKind::SourceBuild => {
            "Installation failed: Headroom couldn't assemble its runtime on this \
             computer, because one of its components has no prebuilt release for \
             your system. Nothing is missing on your machine - this is a bug in \
             the version you're running. Click Check for updates to get a newer \
             Headroom. If no update is offered, use Contact support below."
        }
        BootstrapFailureKind::DiskFull => {
            "Installation failed: your disk is full, so Headroom couldn't finish \
             saving the files it needs. Free up a few gigabytes of disk space, then \
             click Try again."
        }
        BootstrapFailureKind::Other => {
            "Installation failed: Headroom couldn't download a required file. \
             Check your internet connection, then click Try again. \
             If this keeps happening, contact support at support@extraheadroom.com."
        }
    }
}

/// pip's cause class for an `Other` bootstrap failure, read with pip's full
/// output as the pip runner classifies: the compact tail alone files a starved
/// or truncated index under `other` (RUST-8K).
fn bootstrap_other_category(err: &anyhow::Error) -> &'static str {
    let compact = tool_manager::compact_pip_failure(err);
    tool_manager::pip_failure_category_with_evidence(
        &compact,
        &tool_manager::pip_failure_evidence(err, &compact),
    )
}

/// `should_capture_bootstrap_failure`'s key. `Other` is a grab-bag split by
/// pip category in the fingerprint, so the key carries the same category: a
/// different cause within 24h must still report.
fn bootstrap_capture_key(err: &anyhow::Error, kind: BootstrapFailureKind) -> String {
    match kind {
        BootstrapFailureKind::Other => format!("other:{}", bootstrap_other_category(err)),
        _ => kind.as_str().to_string(),
    }
}

/// Report a bootstrap failure to Sentry. If the error chain contains a
/// `CommandFailure`, its full stdout/stderr/exit_code are sent as structured
/// `extra` fields (which Sentry does NOT truncate at the 8KB message cap),
/// so we can actually see why pip/venv failed on the user's machine.
fn capture_bootstrap_failure(err: &anyhow::Error, kind: BootstrapFailureKind) {
    let technical_err = format!("{err:#}");
    let cmd_failure = err
        .chain()
        .find_map(|e| e.downcast_ref::<tool_manager::CommandFailure>());

    // Match against stderr (where the real signal lives for CommandFailure)
    // in addition to the error chain. For non-CommandFailure paths the
    // chain is all we have.
    let endpoint_protection_suspected = is_endpoint_protection_signal(&technical_err)
        || cmd_failure
            .map(|f| is_endpoint_protection_signal(&f.stderr))
            .unwrap_or(false);

    // ENOSPC is environmental; skip the Sentry capture (see notes on
    // `capture_upgrade_failure`).
    let disk_full = is_disk_full_signal(&technical_err)
        || cmd_failure
            .map(|f| is_disk_full_signal(&f.stderr))
            .unwrap_or(false);
    if disk_full {
        log::warn!(
            "skipping Sentry capture for bootstrap_failed ({}): disk full (ENOSPC)",
            kind.as_str()
        );
        return;
    }

    // `Other` is the grab-bag, and a grab-bag on its own fingerprint is how
    // RUST-1G reached 123 events that no fix could resolve and no one could
    // triage -- so the only way to quiet it was to archive it, which is why
    // nobody was paged. pip already classifies these more finely than we do
    // (`no-pip`, `missing-file`, ...), so borrow that to split the bucket and
    // let each distinct cause open -- and alert on -- its own issue. The named
    // kinds are already specific; leave their fingerprints alone.
    let other_category =
        matches!(kind, BootstrapFailureKind::Other).then(|| bootstrap_other_category(err));

    // Transient network/download failures are self-recoverable via the retry
    // button; report them as warnings so they don't pollute the error feed.
    let level = match kind {
        BootstrapFailureKind::NetworkDownload => sentry::Level::Warning,
        _ => sentry::Level::Error,
    };

    if let Some(failure) = cmd_failure {
        sentry::with_scope(
            |scope| {
                let mut fp: Vec<&str> = vec!["bootstrap_failed", kind.as_str()];
                fp.extend(other_category);
                scope.set_fingerprint(Some(fp.as_slice()));
                scope.set_tag("failure_kind", kind.as_str());
                scope.set_tag(
                    "endpoint_protection_suspected",
                    if endpoint_protection_suspected {
                        "true"
                    } else {
                        "false"
                    },
                );
                scope.set_extra("program", failure.program.clone().into());
                scope.set_extra("args", failure.args.join(" ").into());
                scope.set_extra(
                    "exit_code",
                    failure
                        .exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                        .into(),
                );
                scope.set_extra(
                    "signal",
                    failure
                        .signal
                        .map(|s| s.to_string().into())
                        .unwrap_or(serde_json::Value::Null),
                );
                scope.set_extra("stdout", failure.stdout.clone().into());
                scope.set_extra("stderr", failure.stderr.clone().into());
                scope.set_extra("error_chain", technical_err.clone().into());
                if matches!(kind, BootstrapFailureKind::SslLibraryConflict) {
                    // The abort never names the DLL that won. Without this the
                    // next 25 events are as unactionable as the last 25.
                    let dirs = conflicting_openssl_dirs(&std::env::var("PATH").unwrap_or_default());
                    scope.set_extra(
                        "openssl_dirs_on_path",
                        if dirs.is_empty() {
                            "none found on PATH (library was likely injected into the process)"
                                .to_string()
                        } else {
                            dirs.join("; ")
                        }
                        .into(),
                    );
                    // The abort is the keylog FILE* path whenever this is set
                    // (see tool_manager::strip_unusable_sslkeylogfile). Name
                    // only: the value is a user path.
                    scope.set_extra(
                        "sslkeylogfile_set",
                        std::env::vars_os()
                            .any(|(k, v)| {
                                k.to_str()
                                    .is_some_and(|k| k.eq_ignore_ascii_case("SSLKEYLOGFILE"))
                                    && !v.to_string_lossy().trim().is_empty()
                            })
                            .into(),
                    );
                }
            },
            || {
                sentry::capture_message("bootstrap_failed (install_runtime)", level);
            },
        );
    } else {
        sentry::with_scope(
            |scope| {
                let mut fp: Vec<&str> = vec!["bootstrap_failed", kind.as_str()];
                fp.extend(other_category);
                scope.set_fingerprint(Some(fp.as_slice()));
                scope.set_tag("failure_kind", kind.as_str());
                scope.set_tag(
                    "endpoint_protection_suspected",
                    if endpoint_protection_suspected {
                        "true"
                    } else {
                        "false"
                    },
                );
                scope.set_extra("error_chain", technical_err.clone().into());
            },
            || {
                sentry::capture_message(
                    &format!("bootstrap_failed (install_runtime): {technical_err}"),
                    level,
                );
            },
        );
    }
}

/// True when a Headroom proxy startup error chain looks like an environmental
/// port conflict (another process — possibly a stale headroom child — holds
/// the proxy port). Used to route these failures to a separate, rate-limited
/// Sentry fingerprint so the dashboard isn't drowned in non-actionable noise.
pub(crate) fn is_port_conflict_failure(technical_err: &str) -> bool {
    port_conflict::is_port_conflict(technical_err)
        || technical_err.contains("headroom proxy already running on port")
}

/// Report a headroom proxy startup failure to Sentry. If the error chain
/// contains a `HeadroomStartupFailure`, its log tail, log path, and invocation
/// are sent as structured `extra` fields so we can see what Python printed
/// before failing to bind the port.
/// Coarse cause class for a managed-backend start failure, used as the Sentry
/// fingerprint.
///
/// `HeadroomStartupFailure`'s `Display` embeds the program path, the full argv
/// and the log tail, and Sentry groups an un-fingerprinted `capture_message` by
/// its message text. So ONE condition -- the managed backend will not stay up --
/// opened a fresh issue per command line and per exit code, none of them
/// resolvable: RUST-9F/AF/AH/AJ/AK were all this failure wearing different
/// argv. Same split as the pip (RUST-6M/6N/6P) and plugin (RUST-6K) captures.
/// The variable detail still ships as `extra` on every event; only this bounded
/// class reaches the fingerprint.
fn headroom_start_failure_category(reason: &str) -> String {
    if let Some(rest) = reason.strip_prefix("exited with status ") {
        // `ExitStatus` renders as "exit code: 0xffffffff" (Windows),
        // "exit status: 1" or "signal: 6 (SIGABRT)" (unix), followed by
        // " before opening port N". Keep the status -- 0xffffffff is its own
        // bug class, a native DLL init crash (RUST-9F/9T) -- drop the port.
        let status = rest
            .split(" before opening port")
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_start_matches("exit code:")
            .trim_start_matches("exit status:")
            .trim();
        format!("exited-{status}")
    } else if reason.starts_with("wait check failed") {
        "wait-check-failed".to_string()
    } else if reason.starts_with("never opened port") {
        "startup-timeout".to_string()
    } else {
        "other".to_string()
    }
}

/// Logs a failed proxy (re)start. The log bridge sends warn! to Sentry, so a
/// start the app's own exit cut short goes to info instead, as
/// `capture_headroom_start_failure` leaves it out (RUST-N0: a quit during the
/// auto-learn toggle's restart). So does an endpoint-protection verdict: the
/// boot path's capture files it once per session under a stable fingerprint,
/// while this line embeds the full command line and grouped per host (RUST-PW,
/// an App Control block on the gate exit's restart).
pub(crate) fn log_headroom_start_failure(context: &str, err: &str) {
    log::log!(start_failure_log_level(err), "{context}: {err}");
}

fn start_failure_log_level(err: &str) -> log::Level {
    if err.contains(tool_manager::START_CUT_SHORT_BY_EXIT) || is_endpoint_protection_signal(err) {
        log::Level::Info
    } else {
        log::Level::Warn
    }
}

pub(crate) fn capture_headroom_start_failure(context: &str, err: &anyhow::Error) {
    let technical_err = format!("{err:#}");

    // A quit or relaunch during startup stops the proxy being polled, and the
    // start returns that as an error. Reported, it was an Error-level event
    // for nothing but the user closing the app.
    if technical_err.contains(tool_manager::START_CUT_SHORT_BY_EXIT) {
        return;
    }

    // Environmental failures: another process holds port 6768, or a stale
    // headroom proxy is still bound. The user gets an actionable hint via
    // `state::classify_startup_error` and the persistent-conflict case is
    // surfaced separately by `port_conflict::note_proxy_failed`. Capture once
    // per session at Warning level under a distinct fingerprint so the
    // dashboard sees real failures (stale child holding the port,
    // sleep/wake race) without drowning in non-actionable noise.
    let is_port_conflict = is_port_conflict_failure(&technical_err);

    let startup_failure = err
        .chain()
        .find_map(|e| e.downcast_ref::<tool_manager::HeadroomStartupFailure>());

    let headline = format!("{context}: {technical_err}");
    let truncated = headline.chars().take(400).collect::<String>();

    if is_port_conflict {
        if PORT_CONFLICT_CAPTURED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        sentry::with_scope(
            |scope| {
                let fp: &[&str] = &["proxy_start_port_conflict"];
                scope.set_fingerprint(Some(fp));
                if let Some(failure) = startup_failure {
                    scope.set_extra("program", failure.program.clone().into());
                    scope.set_extra("args", failure.args.join(" ").into());
                    scope.set_extra("log_path", failure.log_path.clone().into());
                    scope.set_extra("log_tail", failure.log_tail.clone().into());
                    scope.set_extra("reason", failure.reason.clone().into());
                }
                scope.set_extra("error_chain", technical_err.clone().into());
            },
            || {
                sentry::capture_message(&truncated, sentry::Level::Warning);
            },
        );
        return;
    }

    // Windows Application Control (Smart App Control / WDAC / AppLocker), an
    // EDR agent, or Gatekeeper refusing to execute the runtime we just
    // installed. Two things were wrong with letting this fall through:
    //
    //   - Level::Error, for a machine-policy verdict no release we ship can
    //     change. `classify_startup_error` already turns it into an actionable
    //     hint for the user; Sentry is not where that gets fixed.
    //   - No fingerprint, so Sentry grouped on the message -- which embeds the
    //     full proxy command line, including the port and the user's home
    //     path. One cause, one issue per machine: RUST-AD and RUST-AC are the
    //     same Windows host's same App Control block, filed twice because the
    //     two call sites prefix it differently.
    //
    // Once per session at Warning under a stable fingerprint, so the cohort
    // stays countable without either splintering or drowning the dashboard.
    if is_endpoint_protection_signal(&technical_err) {
        if ENDPOINT_PROTECTION_CAPTURED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        sentry::with_scope(
            |scope| {
                let fp: &[&str] = &["proxy_start_endpoint_protection"];
                scope.set_fingerprint(Some(fp));
                if let Some(failure) = startup_failure {
                    scope.set_extra("program", failure.program.clone().into());
                    scope.set_extra("args", failure.args.join(" ").into());
                    scope.set_extra("log_path", failure.log_path.clone().into());
                    scope.set_extra("log_tail", failure.log_tail.clone().into());
                    scope.set_extra("reason", failure.reason.clone().into());
                }
                scope.set_extra("error_chain", technical_err.clone().into());
            },
            || {
                sentry::capture_message(
                    "headroom runtime blocked by endpoint protection at start",
                    sentry::Level::Warning,
                );
            },
        );
        return;
    }

    // Windows refusing the runtime a loopback socket (WSAEACCES, WinError
    // 10013). Python's asyncio cannot even build its self-pipe, so the proxy
    // dies before bind() on every wheel we could install; the 0.35.0 rollback
    // failed identically to the 0.37.0 target (RUST-CY/CZ/CW/CX, and the same
    // host's RUST-5C and RUST-2Z events). No release changes a host's socket
    // policy, and `classify_startup_error` already hands the user the two
    // things to check, so this gets the same once-per-session Warning under a
    // stable fingerprint that the two environmental classes above get.
    // Without it the message-grouped Error opened one issue per call-site
    // prefix and per prior-attempts wording (RUST-CW and RUST-CZ were one
    // machine one minute apart).
    if is_loopback_socket_denied_signal(&technical_err) {
        if LOOPBACK_SOCKET_DENIED_CAPTURED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        sentry::with_scope(
            |scope| {
                let fp: &[&str] = &["proxy_start_loopback_socket_denied"];
                scope.set_fingerprint(Some(fp));
                if let Some(failure) = startup_failure {
                    scope.set_extra("program", failure.program.clone().into());
                    scope.set_extra("args", failure.args.join(" ").into());
                    scope.set_extra("log_path", failure.log_path.clone().into());
                    scope.set_extra("log_tail", failure.log_tail.clone().into());
                    scope.set_extra("reason", failure.reason.clone().into());
                }
                scope.set_extra("error_chain", technical_err.clone().into());
            },
            || {
                sentry::capture_message(
                    "headroom runtime denied a loopback socket at start (WinError 10013)",
                    sentry::Level::Warning,
                );
            },
        );
        return;
    }

    // A base interpreter that lost a stdlib file (antivirus quarantine,
    // RUST-SM) is the machine's fault, and the next launch re-downloads the
    // base: Warning, as the upgrade path files the same cause (RUST-K0). So is
    // a machine out of memory (RUST-BA), which the hint tells the user, a
    // zero-filled venv file, which the watchdog's rebuild replaces, and a
    // runtime for another CPU (RUST-XR), which the start path rebuilds.
    let level = if matches!(
        startup_error_fingerprint_key(Some(technical_err.as_str())),
        Some("startup_runtime_missing_stdlib")
            | Some("startup_runtime_wrong_cpu")
            | Some("startup_out_of_memory")
            | Some("startup_venv_zero_filled_file")
    ) {
        sentry::Level::Warning
    } else {
        sentry::Level::Error
    };

    if let Some(failure) = startup_failure {
        let category = headroom_start_failure_category(&failure.reason);
        sentry::with_scope(
            |scope| {
                // `context` is a bounded set of call sites and keeps the
                // launch/tray lifecycles apart; `category` is the cause class.
                // Neither can fragment, unlike the argv in the message text.
                let mut fp = vec!["headroom-start-failed", context, category.as_str()];
                // A cause with its own remedy (RUST-CS: WinError 10013) gets
                // its own issue instead of sharing the exit-class bucket.
                fp.extend(startup_error_fingerprint_key(Some(technical_err.as_str())));
                // A unix stall arrives as a SIGABRT dump, a Windows one as the
                // stall-dump stacks; RUST-F2 is the Windows slow-host class.
                if category == "startup-timeout" && cfg!(unix) {
                    fp.push("unix");
                }
                scope.set_fingerprint(Some(fp.as_slice()));
                // Who signalled a child that died before binding: our own
                // recent kills, oldest first, or empty when we sent none.
                scope.set_extra(
                    "recent_app_kills",
                    state::recent_app_kills_summary().join("\n").into(),
                );
                scope.set_extra("program", failure.program.clone().into());
                scope.set_extra("args", failure.args.join(" ").into());
                scope.set_extra("log_path", failure.log_path.clone().into());
                scope.set_extra("log_tail", failure.log_tail.clone().into());
                scope.set_extra("reason", failure.reason.clone().into());
                scope.set_extra("error_chain", technical_err.clone().into());
            },
            || {
                sentry::capture_message(&truncated, level);
            },
        );
    } else {
        sentry::capture_message(&truncated, level);
    }
}

/// Pure payload for `capture_watchdog_give_up`. Built before any Sentry side
/// effects so it can be unit-tested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchdogGiveUpReport {
    pub message: String,
    pub tracked_child_exit_status: String,
    pub bypass_active: bool,
    pub runtime_upgrade_in_progress: bool,
    pub consecutive_failures: u32,
    pub log_tail: Option<String>,
    /// Last error returned by `ensure_headroom_running` during this down
    /// episode, if any. Distinguishes "spawn keeps erroring" (Some) from
    /// "spawn returned Ok but `/readyz` never came back" (None) — the two
    /// failure modes look identical without this field.
    pub last_startup_error: Option<String>,
    /// PID of the tracked Python child at give-up time, if we own a Child
    /// handle. Useful for ad-hoc correlation with external `ps`/Activity
    /// Monitor snapshots the user can attach to a bug report.
    pub tracked_pid: Option<u32>,
    /// Whether the backend loopback port still accepts a TCP connection.
    /// Distinguishes "process gone, port closed" (false) from "process
    /// alive but event loop wedged" (true) — the kernel completes
    /// `accept()` even when uvicorn can't service HTTP. See
    /// `state::tcp_port_accepts_connection` for full semantics.
    pub port_accepts_tcp: bool,
    /// Accumulated CPU seconds for the tracked PID at give-up time.
    /// None when no tracked child or `ps` failed. Combined with
    /// `log_silent_secs`, lets us see whether the child was burning CPU
    /// silently (sync compute) vs idle/blocked (deadlock, await never
    /// resolving).
    pub process_cpu_secs: Option<u64>,
    /// Seconds since the newest `headroom-proxy*.log` file was last
    /// modified. None when there is no proxy log on disk yet, or the
    /// mtime is in the future (clock skew).
    pub log_silent_secs: Option<u64>,
    /// Outcome of probing `/readyz` directly on the backend port at
    /// give-up time. Disambiguates intercept-layer failures (intercept
    /// fails, backend `ok`) from Python-layer failures (both fail).
    /// One of: `ok`, `timeout`, `refused`, `http_<status>`, `error: <msg>`.
    pub backend_readyz_outcome: String,
}

/// Coarse bucket for `backend_readyz_outcome` used in the Sentry fingerprint.
/// Deliberately drops the high-cardinality tails (`http_503:<checks>`,
/// `error: <msg>`) to a stable category so the issue splits by failure *shape*
/// (dead port vs wedged vs failing-check vs intercept-layer) without
/// re-fragmenting per machine.
pub(crate) fn readyz_outcome_fingerprint_key(outcome: &str) -> &'static str {
    if outcome == "ok" {
        // Backend healthy -> the fault is in the Rust intercept layer, not Python.
        "readyz_ok"
    } else if outcome == "timeout" {
        "readyz_timeout"
    } else if outcome == "refused" {
        "readyz_refused"
    } else if outcome.starts_with("http_503") {
        "readyz_503"
    } else if outcome.starts_with("http_") {
        "readyz_http_other"
    } else {
        "readyz_error"
    }
}

/// Fingerprint bucket for the tracked child's state at give-up.
/// `"still_alive_or_untracked"` (exit_status None) hides two opposite cases:
/// a child genuinely mid-boot (has a pid) vs no tracked child at all
/// (pid None — backend absent, we hold no handle). They want different fixes,
/// so keep them in separate Sentry issues. See RUST-53.
pub(crate) fn child_state_fingerprint_key(
    exit_status: &str,
    tracked_pid: Option<u32>,
) -> &'static str {
    if exit_status != "still_alive_or_untracked" {
        "child_exited"
    } else if tracked_pid.is_some() {
        "child_alive"
    } else {
        "child_untracked"
    }
}

/// Extra fingerprint bucket for a give-up whose `last_startup_error` names a
/// cause with its own remedy. `None` for the ordinary case (no startup error,
/// or one we cannot classify), so the fingerprint those events already carry
/// is untouched.
pub(crate) fn startup_error_fingerprint_key(
    last_startup_error: Option<&str>,
) -> Option<&'static str> {
    let err = last_startup_error?;
    if is_endpoint_protection_signal(err) {
        Some("startup_endpoint_protection")
    } else if is_loopback_socket_denied_signal(err) {
        Some("startup_loopback_socket_denied")
    } else if is_port_conflict_failure(err) {
        Some("startup_port_conflict")
    } else if err.contains("Bad CPU type in executable") {
        // macOS EBADARCH: the runtime is for another CPU, an Intel Mac's
        // migrated to Apple Silicon without Rosetta (RUST-XR). The start path
        // discards it and bootstrap rebuilds it, like a lost stdlib below.
        Some("startup_runtime_wrong_cpu")
    } else if err.contains("No module named 'encodings'")
        || err.contains("init_fs_encoding")
        || crate::tool_manager::is_corrupt_base_stdlib_signal(err)
    {
        // The base interpreter kept python.exe but lost its stdlib (RUST-C8,
        // third shape), or one file of it (RUST-SM: `linecache`, which
        // `missing_dependency_modules` would file as a pip package).
        // `headroom_installed` already routes the next launch
        // back to bootstrap's re-download, so this is a distinct cause with a
        // distinct remedy and does not belong in the exit-1 bucket.
        Some("startup_runtime_missing_stdlib")
    } else if err.contains("source code string cannot contain null bytes") {
        // A venv file reads back as zeros, an unflushed write before a crash
        // (RUST-CY on 0.9.64: zstandard and pywin32's bootstrap). The
        // watchdog's rebuild re-extracts the runtime, so it is not the exit-1
        // grab-bag. Base-stdlib damage is matched above.
        Some("startup_venv_zero_filled_file")
    } else if is_missing_headroom_module_signal(err) {
        // Ours to fix, unlike the three above: the in-startup repair
        // force-reinstalls the pinned wheel, so an event here means that
        // repair did not take. Its own issue, not the exit-1 grab-bag.
        Some("startup_venv_missing_module")
    } else if !missing_dependency_modules(err).is_empty() {
        // Same for a third-party package: the in-startup repair re-syncs the
        // lock, so an event here means that repair did not take either.
        Some("startup_venv_missing_dependency")
    } else if is_out_of_memory_signal(err) {
        // Not a crash of ours: the machine had no memory to give the runtime
        // as it started (RUST-BA), so it is not the exit-1 grab-bag either.
        Some("startup_out_of_memory")
    } else if crate::tool_manager::onnx_probe_crashed(err) {
        // The machine's onnxruntime aborts the interpreter as it loads, so the
        // proxy dies mid-import with no traceback (RUST-C7). The startup path
        // now retries with Kompress off, so an event carrying this key means
        // even that did not get the port open -- a distinct cause with a
        // distinct remedy, not the exit-1 grab-bag.
        Some("startup_onnx_native_crash")
    } else {
        None
    }
}

/// `startup_error_fingerprint_key` for the watchdog give-up. When the child
/// spawned fine and died on import, `last_startup_error` only says "exited
/// with status exit code: 1" and the verdict lives in the log tail
/// (RUST-G1: `DLL load failed while importing unicodedata: An Application
/// Control policy has blocked this file`, filed as a generic give-up). Only
/// the environmental verdicts are read off the tail: the other keys match
/// noise in a multi-line log too easily.
pub(crate) fn give_up_startup_key(
    last_startup_error: Option<&str>,
    log_tail: Option<&str>,
) -> Option<&'static str> {
    startup_error_fingerprint_key(last_startup_error).or_else(|| {
        startup_error_fingerprint_key(log_tail).filter(|k| is_environmental_startup_key(Some(k)))
    })
}

/// True when the backend's formatted exit status (Windows' `exit code: N`,
/// hex for NTSTATUS errors) says the session's teardown terminated it.
/// STATUS_DLL_INIT_FAILED alone is left out: a child that never started can
/// also be an App Control block, which reports under its own startup key.
fn child_exit_is_session_teardown(status: &str) -> bool {
    let Some(code) = status.strip_prefix("exit code: ") else {
        return false;
    };
    let code = match code.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => code.parse::<u32>().ok(),
    };
    code.map(|c| c as i32)
        .is_some_and(child_code_is_session_teardown)
}

fn child_code_is_session_teardown(code: i32) -> bool {
    code != crate::state::STATUS_DLL_INIT_FAILED && crate::state::is_session_teardown_exit(code)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_watchdog_give_up_report(
    consecutive_failures: u32,
    bypass_active: bool,
    runtime_upgrade_in_progress: bool,
    exit_status: Option<String>,
    log_tail: Option<String>,
    last_startup_error: Option<String>,
    tracked_pid: Option<u32>,
    port_accepts_tcp: bool,
    process_cpu_secs: Option<u64>,
    log_silent_secs: Option<u64>,
    backend_readyz_outcome: String,
) -> WatchdogGiveUpReport {
    WatchdogGiveUpReport {
        message: format!(
            "proxy_unreachable_post_boot (auto_paused after {consecutive_failures} failures)"
        ),
        tracked_child_exit_status: exit_status
            .unwrap_or_else(|| "still_alive_or_untracked".to_string()),
        bypass_active,
        runtime_upgrade_in_progress,
        consecutive_failures,
        log_tail: log_tail.filter(|s| !s.is_empty()),
        last_startup_error: last_startup_error.filter(|s| !s.is_empty()),
        tracked_pid,
        port_accepts_tcp,
        process_cpu_secs,
        log_silent_secs,
        backend_readyz_outcome,
    }
}

/// Probe `/readyz` on the backend port directly (bypassing the Rust intercept
/// on 6767) and classify the outcome, also returning the raw response body
/// (truncated) for non-2xx responses so the give-up Sentry event carries the
/// backend's own per-check breakdown instead of just our classification.
/// The watchdog uses a 5s budget so a backend that's merely slow under heavy
/// compression load isn't mistaken for a dead one.
fn probe_backend_readyz_with_body(timeout: std::time::Duration) -> (String, Option<String>) {
    let port = crate::backend_port::get();
    let client = match reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(timeout)
        .build()
    {
        Ok(c) => c,
        Err(err) => return (format!("error: {err}"), None),
    };
    let url = format!("http://127.0.0.1:{port}/readyz");
    match client.get(&url).send() {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                ("ok".to_string(), None)
            } else if status.as_u16() == 503 {
                // 503 = readiness failure: the process is alive and answering,
                // but a component check is false. Parse the body's per-check
                // breakdown so the watchdog can tell a transient upstream blip
                // (`http_503:upstream`) apart from a wedged core component and
                // route them differently. Falls back to bare "http_503" when the
                // body can't be read or parsed.
                match response.text() {
                    Ok(body) => {
                        let snippet: String = body.chars().take(500).collect();
                        let outcome = match serde_json::from_str::<serde_json::Value>(&body) {
                            Ok(json) => {
                                let csv = readyz_failed_checks_csv(&json);
                                if csv.is_empty() {
                                    "http_503".to_string()
                                } else {
                                    format!("http_503:{csv}")
                                }
                            }
                            Err(_) => "http_503".to_string(),
                        };
                        (outcome, Some(snippet))
                    }
                    Err(_) => ("http_503".to_string(), None),
                }
            } else {
                (format!("http_{}", status.as_u16()), None)
            }
        }
        Err(err) => {
            if err.is_timeout() {
                ("timeout".to_string(), None)
            } else if err.is_connect() {
                ("refused".to_string(), None)
            } else {
                (format!("error: {err}"), None)
            }
        }
    }
}

fn probe_backend_readyz_outcome_with_timeout(timeout: std::time::Duration) -> String {
    probe_backend_readyz_with_body(timeout).0
}

/// One retry on a bare `http_503`. Bare means the status line arrived but the
/// body couldn't be read or parsed within budget — evidence of load, not of a
/// wedged core. Without the retry, an upstream-only 503 whose body read ran
/// past the deadline was classified wedged-core and got a healthy process
/// force-killed (Sentry RUST-2X: bare http_503, port accepting TCP, low CPU).
/// A second bare result stands: two failed body reads in ~10s is itself a
/// wedge signal.
fn classify_backend_readyz(
    mut probe: impl FnMut() -> (String, Option<String>),
) -> (String, Option<String>) {
    let first = probe();
    if first.0 == "http_503" {
        return probe();
    }
    first
}

/// Comma-joined, sorted names of the unhealthy components in a `/readyz`
/// payload — those whose `checks.<name>.ready` is `false`. Empty when the body
/// has no `checks` object or every check is ready.
///
/// Soft components (`"optional": true`) are excluded: the backend itself drops
/// them from its own readiness verdict, so they never cause the 503 and must
/// not shape our diagnosis of it. Kompress is the one that matters — its model
/// downloads lazily, so on installs without the ML extras it reports
/// `ready: false` forever. Left in, it rode along on every sleep-wake
/// `upstream` blip and turned `http_503:upstream` into
/// `http_503:kompress,upstream`, defeating `readyz_failure_is_upstream_only`
/// and auto-pausing 10 healthy users (Sentry RUST-5E). Matched by name too,
/// because backends before ~0.33 emit no `optional` flag.
pub(crate) fn readyz_failed_checks_csv(body: &serde_json::Value) -> String {
    let Some(checks) = body.get("checks").and_then(|c| c.as_object()) else {
        return String::new();
    };
    let mut failed: Vec<&str> = checks
        .iter()
        .filter(|(_, v)| v.get("ready").and_then(|r| r.as_bool()) == Some(false))
        .filter(|(name, v)| {
            name.as_str() != "kompress" && v.get("optional").and_then(|o| o.as_bool()) != Some(true)
        })
        .map(|(name, _)| name.as_str())
        .collect();
    failed.sort_unstable();
    failed.join(",")
}

/// Failing-check names parsed out of a `http_503:<a>,<b>` outcome string.
/// `None` for any other outcome (including a bare `http_503` whose body
/// couldn't be parsed), so callers treat unknown 503s as the conservative
/// give-up default.
fn parse_readyz_failed_checks(outcome: &str) -> Option<Vec<&str>> {
    outcome
        .strip_prefix("http_503:")
        .map(|rest| rest.split(',').filter(|s| !s.is_empty()).collect())
}

/// True when `/readyz` returned 503 and the *only* unhealthy component is the
/// upstream-connectivity probe. The proxy process is healthy; this is a
/// transient network/upstream blip (the upstream check is cached 30s) that
/// self-heals on the next refresh. Tearing Python down and bypassing routes to
/// the same unreachable upstream, so it buys nothing.
fn readyz_failure_is_upstream_only(outcome: &str) -> bool {
    matches!(parse_readyz_failed_checks(outcome), Some(checks) if checks == ["upstream"])
}

/// True when `/readyz` returned 503 with at least one *core* component
/// (startup, http_client, cache, rate_limiter, memory) unhealthy — a wedged
/// backend that a restart may clear, distinct from a pure upstream blip.
fn readyz_failure_has_core_unhealthy(outcome: &str) -> bool {
    parse_readyz_failed_checks(outcome)
        .map(|checks| checks.iter().any(|c| *c != "upstream"))
        .unwrap_or(false)
}

/// Whether two cumulative CPU samples (`ps -o time=`, whole seconds) taken
/// `elapsed_secs` apart represent a process actively burning CPU. Uses the
/// *rate*, not the delta: `ps` reports whole seconds, so a single incidental
/// tick at a second boundary reads as +1, which over a short window looks like
/// activity. Require >0.5 CPU-sec/sec so a real spin (~1.0) passes while a lone
/// boundary tick (~0.25 over a ~4s window) does not.
fn cpu_rate_indicates_burn(before: u64, after: u64, elapsed_secs: f64) -> bool {
    elapsed_secs > 0.0 && (after.saturating_sub(before) as f64) / elapsed_secs > 0.5
}

/// Capture once per "down episode" when the watchdog gives up on restarting
/// the proxy. Fires before stop_headroom tears down the tracked child handle
/// and proxy log, so the payload reflects the failure we're recovering from.
///
/// `backend_readyz_outcome` is probed by the watchdog before deciding to give
/// up (so the rescue path can inspect it) and threaded through here to avoid
/// a second probe.
fn capture_watchdog_give_up(
    state: &AppState,
    consecutive_failures: u32,
    bypass_active: bool,
    backend_readyz_outcome: String,
    // Raw (truncated) /readyz response body, when one was readable.
    readyz_body: Option<String>,
    // (secs since the last wall-clock jump was observed, jump size in secs).
    // Present when the machine slept at some point this app session — lets
    // triage tell post-wake episodes apart from genuine wedges.
    wall_jump: Option<(u64, u64)>,
) {
    if WATCHDOG_DOWN_CAPTURED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let exit_status = state.headroom_process_exited();
    let upgrade_in_progress = state.runtime_upgrade_in_progress();
    let logs_dir = state.tool_manager.logs_dir();
    let log_tail = tool_manager::newest_proxy_log_path(&logs_dir)
        .map(|path| tool_manager::tail_log_file(&path, 100));
    let last_startup_error = state.last_startup_error.lock().clone();

    let tracked_pid: Option<u32> = state
        .headroom_process
        .lock()
        .as_ref()
        .map(|child| child.id());
    let port_accepts_tcp = crate::state::proxy_port_accepts_connection();
    let process_cpu_secs = tracked_pid.and_then(crate::state::tracked_process_cpu_time_secs);
    // CPU *rate*, not cumulative. `process_cpu_secs` is lifetime CPU
    // (`ps -o time=`); any long-lived-but-now-idle process carries a large
    // cumulative value, so using it as a deadlock proxy mislabels a healthy
    // idle process as a deadlock (Sentry proxy_unreachable_post_boot showed 12s
    // cumulative + 28min silent flagged as Error). Re-sample over a ~4s window
    // and defer the rate judgement to `cpu_rate_indicates_burn`.
    let cpu_actively_burning = match (tracked_pid, process_cpu_secs) {
        (Some(pid), Some(before)) => {
            let started = std::time::Instant::now();
            std::thread::sleep(std::time::Duration::from_secs(4));
            let elapsed = started.elapsed().as_secs_f64();
            crate::state::tracked_process_cpu_time_secs(pid)
                .map(|after| cpu_rate_indicates_burn(before, after, elapsed))
                .unwrap_or(false)
        }
        _ => false,
    };
    let log_silent_secs = crate::state::newest_proxy_log_mtime(&logs_dir).and_then(|mtime| {
        std::time::SystemTime::now()
            .duration_since(mtime)
            .ok()
            .map(|d| d.as_secs())
    });

    let report = build_watchdog_give_up_report(
        consecutive_failures,
        bypass_active,
        upgrade_in_progress,
        exit_status,
        log_tail,
        last_startup_error,
        tracked_pid,
        port_accepts_tcp,
        process_cpu_secs,
        log_silent_secs,
        backend_readyz_outcome,
    );
    // Windows ending the session reaped the backend, and every restart then
    // failed to start in the dying session (RUST-T5: 0xC0000142 on each).
    if child_exit_is_session_teardown(&report.tracked_child_exit_status) {
        log::info!(
            "{} after the backend exited with {}, Windows ending the session; not reported",
            report.message,
            report.tracked_child_exit_status
        );
        return;
    }

    // Default to Warning: give-up is the documented recovery path, not a
    // bug. Escalate to Error only when there's a real signal something is
    // stuck — spawn keeps erroring, or the child is alive and *actively*
    // burning CPU (likely deadlock) while the log has gone quiet. Plain
    // network/restart blips stay at Warning so they don't pollute the Error
    // inbox.
    let cpu_deadlock_signal = cpu_actively_burning && report.log_silent_secs.unwrap_or(0) >= 30;
    // A spawn that keeps failing is an Error -- unless the machine's own
    // security policy is what keeps failing it. That verdict is already
    // reported once per session by `capture_headroom_start_failure`, has a
    // user-facing remedy, and cannot be changed by anything we ship; filing
    // the give-up that follows it as an Error just re-reports the same block
    // (RUST-5C's latest events were one Spanish Windows host whose `_sqlite3`
    // was blocked, escalated to Error three times over).
    let startup_key = give_up_startup_key(
        report.last_startup_error.as_deref(),
        report.log_tail.as_deref(),
    );
    let startup_is_environmental = is_environmental_startup_key(startup_key);
    // When that capture already fired this session, the give-up is its twin a
    // minute later: every RUST-G1 event (15 hosts in 14d) followed a RUST-G0
    // from the same host, so it only spent quota re-filing one App Control
    // block. A give-up with no earlier capture still reports.
    if environmental_capture_flag(startup_key).is_some_and(|f| f.load(Ordering::Acquire)) {
        log::info!(
            "{} ({}), already reported at start this session",
            report.message,
            startup_key.unwrap_or_default()
        );
        return;
    }
    let level = if (report.last_startup_error.is_some() && !startup_is_environmental)
        || cpu_deadlock_signal
    {
        sentry::Level::Error
    } else {
        sentry::Level::Warning
    };

    sentry::with_scope(
        |scope| {
            // Split the grab-bag: one flat fingerprint collapsed every distinct
            // failure mode (port refused vs alive-but-503 vs intercept-layer)
            // across every release into a single issue that can never be
            // resolved — a sibling shape always reappears. Key on the coarse
            // readyz classification and whether the child is still alive so each
            // genuinely-different wedge gets its own issue and lifecycle.
            let readyz_key = readyz_outcome_fingerprint_key(&report.backend_readyz_outcome);
            let child_key =
                child_state_fingerprint_key(&report.tracked_child_exit_status, report.tracked_pid);
            // A recognised startup cause gets its own issue: an endpoint
            // protection block and a port conflict are not the wedge the
            // readyz/child keys describe, and each has its own lifecycle.
            // Absent (the common case) the fingerprint is unchanged, so the
            // existing issues keep their history.
            let mut fp: Vec<&str> = vec!["proxy_unreachable_post_boot", readyz_key, child_key];
            if let Some(key) = startup_key {
                fp.push(key);
                scope.set_tag("startup_cause", key);
            }
            scope.set_fingerprint(Some(fp.as_slice()));
            scope.set_extra(
                "tracked_child_exit_status",
                report.tracked_child_exit_status.clone().into(),
            );
            scope.set_extra("bypass_active", report.bypass_active.into());
            scope.set_extra(
                "runtime_upgrade_in_progress",
                report.runtime_upgrade_in_progress.into(),
            );
            scope.set_extra(
                "consecutive_failures",
                (report.consecutive_failures as i64).into(),
            );
            if let Some(tail) = &report.log_tail {
                scope.set_extra("proxy_log_tail", tail.clone().into());
            }
            if let Some(err) = &report.last_startup_error {
                scope.set_extra("last_startup_error", err.clone().into());
            }
            if let Some(pid) = report.tracked_pid {
                scope.set_extra("tracked_pid", (pid as i64).into());
            }
            scope.set_extra("port_accepts_tcp", report.port_accepts_tcp.into());
            if let Some(cpu) = report.process_cpu_secs {
                scope.set_extra("process_cpu_secs", (cpu as i64).into());
            }
            if let Some(silent) = report.log_silent_secs {
                scope.set_extra("log_silent_secs", (silent as i64).into());
            }
            scope.set_extra(
                "backend_readyz_outcome",
                report.backend_readyz_outcome.clone().into(),
            );
            if let Some(body) = &readyz_body {
                scope.set_extra("readyz_body", body.clone().into());
            }
            if let Some((since, gap)) = wall_jump {
                scope.set_extra("secs_since_wall_jump", (since as i64).into());
                scope.set_extra("wall_jump_gap_secs", (gap as i64).into());
            }
        },
        || {
            sentry::capture_message(&report.message, level);
        },
    );
}

/// Diagnostic snapshot taken at the moment a boot-validation failure is
/// captured. Distinguishes "the new proxy never spawned" (tracked_child=false)
/// from "spawned but crashed before writing logs" (no new log) from "spawned
/// and bound but unreachable" (port_bound=true, log written, /livez never
/// answered). None for install-phase failures where no proxy launch happened.
///
/// When `tracked_child` is false, the secondary fields below identify which
/// `ensure_headroom_running` short-circuit fired or whether the spawn errored
/// outright — without these, every "Stalled" / "NotStarted" event looks
/// identical in Sentry.
#[derive(Default, Clone)]
pub(crate) struct UpgradeBootDiagnostics {
    /// At failure time. `spawned_child` is the same check right after the
    /// spawn: true then and false now means the child was stopped or reaped
    /// mid-validation, and `stopped_by` names the `stop_headroom` caller.
    pub tracked_child: bool,
    pub spawned_child: bool,
    pub stopped_by: Option<String>,
    pub new_proxy_log_written: bool,
    pub proxy_port_bound: bool,
    pub python_installed: bool,
    pub proxy_bypass: bool,
    pub pricing_allows_optimization: bool,
    pub runtime_paused: bool,
    /// Who actually held the backend port at failure time: `free`,
    /// `headroom`, or `foreign: <cmd> pid <n>`. `proxy_port_bound` alone
    /// cannot separate a wedged child of ours from a foreign squatter.
    pub port_occupant: String,
    pub ensure_error: Option<String>,
    /// Last ~100 lines of pip stdout/stderr from the install pass that
    /// produced the venv we're now booting. Pip can return exit 0 while
    /// leaving the venv broken (skipped packages, ABI-mismatched native
    /// deps); this tail is the only forensic record of what pip actually
    /// did. Empty string when no pip ran (e.g. requirements-repair).
    pub pip_output_tail: String,
}

/// The signed Windows runtime downloads directly from GitHub, without pip.
/// Match the downloader's own context, not words in a smoke test's log tail.
fn download_body_interrupted(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.to_string() == "reading download body")
}

/// The upgrade died on a pip run the pip runner files under `network`: the
/// machine's network refused PyPI (a web filter's 403, an offline host).
pub(crate) fn upgrade_pip_network_refused(err: &anyhow::Error) -> bool {
    let is_pip = err
        .chain()
        .filter_map(|c| c.downcast_ref::<tool_manager::CommandFailure>())
        .any(|f| f.args.iter().any(|a| a == "pip"));
    if !is_pip {
        return false;
    }
    let compact = tool_manager::compact_pip_failure(err);
    let evidence = tool_manager::pip_failure_evidence(err, &compact);
    tool_manager::pip_failure_category_with_evidence(&compact, &evidence) == "network"
}

/// Report a runtime upgrade failure to Sentry. `phase` is "install" for
/// pip/smoke-test failures, "boot_validation" for "installed but didn't boot".
/// `outcome` is the BootValidationOutcome label when phase is boot_validation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_upgrade_failure(
    err: &anyhow::Error,
    restored: bool,
    phase: &str,
    outcome: Option<&str>,
    duration_ms: Option<u64>,
    target_version: Option<&str>,
    fallback_version: Option<&str>,
    log_tail: Option<&str>,
    boot_diagnostics: Option<UpgradeBootDiagnostics>,
) {
    // The recovery failure that caused this refusal filed its own issue
    // (RUST-WG) or stayed local by design; a twin here reopened RUST-29.
    if err.is::<tool_manager::RecoveryIncomplete>() {
        log::info!("skipping Sentry capture for runtime_upgrade_failed ({phase}): {err:#}");
        return;
    }
    let technical_err = format!("{err:#}");
    let cmd_failure = err
        .chain()
        .find_map(|e| e.downcast_ref::<tool_manager::CommandFailure>());

    // ENOSPC is environmental — the user can't fix it by retrying, and the
    // pip log dump bloats Sentry with thousands of "Requirement already
    // satisfied" lines per report. Drop the Sentry capture; the user still
    // sees the disk-full hint via `classify_upgrade_error`, and the local
    // failure is recorded by the caller's `record_upgrade_failure` +
    // analytics::track_event.
    let cmd_stderr = cmd_failure.map(|f| f.stderr.as_str()).unwrap_or("");
    if is_disk_full_signal(&technical_err) || is_disk_full_signal(cmd_stderr) {
        log::warn!(
            "skipping Sentry capture for runtime_upgrade_failed ({phase}): disk full (ENOSPC)"
        );
        return;
    }

    // Sentry drops extras larger than ~16KB. Cap the tail aggressively so the
    // tail's tail (where the panic/error usually lives) survives.
    let log_tail_capped = log_tail.map(|s| tail_bytes_for_sentry(s, SENTRY_EXTRA_TAIL_BYTES));

    // Bake diagnostic fields into the message so they appear in the issue
    // title/preview without requiring a drill-down into tags. The first ~400
    // chars of the err chain are usually enough to disambiguate.
    let mut summary = format!("runtime_upgrade_failed ({phase})");
    if let Some(o) = outcome {
        summary.push_str(&format!(" outcome={o}"));
    }
    if let Some(d) = duration_ms {
        summary.push_str(&format!(" duration_ms={d}"));
    }
    let err_capped: String = technical_err.chars().take(400).collect();
    summary.push_str(&format!(" err={err_capped}"));

    // The boot-validation chain carries the proxy log tail, and the spawn
    // error from the new venv rides along in the boot diagnostics; either can
    // hold the socket or App Control verdict (an App Control host filed
    // RUST-2Z at Error on 0.9.57 through the diagnostics alone). Only the
    // narrow App Control matcher reads the diagnostics: they hold a log tail.
    let ensure_error = boot_diagnostics
        .as_ref()
        .and_then(|d| d.ensure_error.as_deref());
    let endpoint_protection_suspected = is_endpoint_protection_signal(&technical_err)
        || ensure_error.is_some_and(is_windows_app_control_block);
    let loopback_socket_denied = is_loopback_socket_denied_signal(&technical_err)
        || ensure_error.is_some_and(is_loopback_socket_denied_signal);
    // A verdict of the machine's own configuration is not a defect in the
    // wheel we installed: the same host failed the 0.35.0 rollback exactly as
    // it failed the 0.37.0 target (RUST-2Z's regression). It is already
    // reported once per session with a remedy by
    // `capture_headroom_start_failure`; the upgrade event keeps its
    // diagnostics but at Warning, as the watchdog give-up already does, and
    // groups apart: sharing the defect's fingerprint, an App Control host
    // reopened RUST-29 after its WinError 32 fix had shipped.
    // The network refusing PyPI is the same kind of verdict: a 403 from the
    // release-train guest's network-deny run reopened RUST-29 on 0.9.47-rc.7.
    let network_refused = upgrade_pip_network_refused(err) || download_body_interrupted(err);
    // A base interpreter that lost a stdlib file fails every pip run through
    // it; the start path discards it for bootstrap to re-fetch and files
    // `startup_runtime_missing_stdlib`. One AV-hit host reopened RUST-29 on
    // 0.9.48 three times in seven minutes.
    let corrupt_base = tool_manager::is_corrupt_base_stdlib_signal(&technical_err);
    let out_of_memory = is_out_of_memory_signal(&technical_err)
        || ensure_error.is_some_and(is_out_of_memory_signal);
    let level = if endpoint_protection_suspected
        || loopback_socket_denied
        || network_refused
        || corrupt_base
        || out_of_memory
    {
        sentry::protocol::Level::Warning
    } else {
        sentry::protocol::Level::Error
    };
    let fingerprint_cause = if endpoint_protection_suspected {
        "endpoint_protection"
    } else if loopback_socket_denied {
        "loopback_socket_denied"
    } else if network_refused {
        "network"
    } else if corrupt_base {
        "corrupt_base_stdlib"
    } else if out_of_memory {
        "out_of_memory"
    } else {
        outcome.unwrap_or("none")
    };
    let fingerprint: [&str; 3] = ["runtime_upgrade", phase, fingerprint_cause];

    sentry::with_scope(
        |scope| {
            scope.set_tag("flow", "runtime_upgrade");
            scope.set_tag("upgrade_phase", phase);
            scope.set_tag(
                "endpoint_protection_suspected",
                if endpoint_protection_suspected {
                    "true"
                } else {
                    "false"
                },
            );
            scope.set_tag(
                "loopback_socket_denied",
                if loopback_socket_denied {
                    "true"
                } else {
                    "false"
                },
            );
            if let Some(o) = outcome {
                scope.set_tag("outcome", o);
            }
            if let Some(t) = target_version {
                scope.set_tag("target_version", t);
            }
            if let Some(f) = fallback_version {
                scope.set_tag("fallback_version", f);
            }
            scope.set_extra("rollback_restored", restored.into());
            scope.set_extra("error_chain", technical_err.clone().into());
            if let Some(d) = duration_ms {
                scope.set_extra("duration_ms", d.into());
            }
            if let Some(tail) = log_tail_capped.as_deref() {
                scope.set_extra("log_tail", tail.into());
            }
            if let Some(diag) = boot_diagnostics.as_ref() {
                scope.set_tag(
                    "tracked_child",
                    if diag.tracked_child { "true" } else { "false" },
                );
                scope.set_tag(
                    "new_proxy_log_written",
                    if diag.new_proxy_log_written {
                        "true"
                    } else {
                        "false"
                    },
                );
                scope.set_tag(
                    "proxy_port_bound",
                    if diag.proxy_port_bound {
                        "true"
                    } else {
                        "false"
                    },
                );
                scope.set_extra("tracked_child", diag.tracked_child.into());
                scope.set_extra("spawned_child", diag.spawned_child.into());
                if let Some(at) = diag.stopped_by.as_deref() {
                    scope.set_extra("stopped_by", at.into());
                }
                scope.set_extra("new_proxy_log_written", diag.new_proxy_log_written.into());
                scope.set_extra("proxy_port_bound", diag.proxy_port_bound.into());
                scope.set_extra("python_installed", diag.python_installed.into());
                scope.set_extra("proxy_bypass", diag.proxy_bypass.into());
                scope.set_extra(
                    "pricing_allows_optimization",
                    diag.pricing_allows_optimization.into(),
                );
                scope.set_extra("runtime_paused", diag.runtime_paused.into());
                if !diag.port_occupant.is_empty() {
                    // Tag on the kind only: the detail carries a pid, which
                    // would explode tag cardinality.
                    scope.set_tag(
                        "port_occupant",
                        diag.port_occupant
                            .split(':')
                            .next()
                            .unwrap_or("unknown")
                            .to_string(),
                    );
                    scope.set_extra("port_occupant", diag.port_occupant.clone().into());
                }
                if let Some(err) = diag.ensure_error.as_deref() {
                    scope.set_extra("ensure_headroom_running_error", err.into());
                }
                if !diag.pip_output_tail.is_empty() {
                    // Cap aggressively — Sentry drops extras > ~16KB and the
                    // tail (where pip warnings/skips/successfully-installed
                    // lines live) is the most informative part.
                    let tail =
                        tail_bytes_for_sentry(&diag.pip_output_tail, SENTRY_EXTRA_TAIL_BYTES);
                    scope.set_extra("pip_install_output", tail.into());
                }
            }
            if let Some(failure) = cmd_failure {
                scope.set_extra("program", failure.program.clone().into());
                scope.set_extra("args", failure.args.join(" ").into());
                scope.set_extra(
                    "exit_code",
                    failure
                        .exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                        .into(),
                );
                scope.set_extra(
                    "signal",
                    failure
                        .signal
                        .map(|s| s.to_string().into())
                        .unwrap_or(serde_json::Value::Null),
                );
                scope.set_extra("stdout", failure.stdout.clone().into());
                scope.set_extra("stderr", failure.stderr.clone().into());
            }
            scope.set_fingerprint(Some(fingerprint.as_slice()));
        },
        || {
            // Build the anyhow chain as exception values. With at least one
            // exception present, the AttachStacktraceIntegration attaches the
            // stacktrace to the exception rather than emitting a synthetic
            // thread frame full of sentry/backtrace internals.
            let mut exception_values: Vec<sentry::protocol::Exception> = err
                .chain()
                .map(|e| sentry::protocol::Exception {
                    ty: "anyhow::Error".to_string(),
                    value: Some(e.to_string()),
                    ..Default::default()
                })
                .collect();
            // Sentry convention: innermost cause first.
            exception_values.reverse();

            let event = sentry::protocol::Event {
                message: Some(summary.clone()),
                level,
                exception: exception_values.into(),
                ..Default::default()
            };
            sentry::capture_event(event);
        },
    );
}

/// High-confidence signatures that an install/runtime failure was caused by
/// endpoint-protection software (antivirus or EDR) blocking the freshly
/// installed native code. Conservative on purpose — we only match patterns
/// that are unlikely to surface from anything else, so the user-facing hint
/// stays trustworthy. If the matcher grows past ~6 patterns we should split
/// it by failure surface (install vs runtime) and consider tightening.
///
/// Input is matched case-insensitively.
pub(crate) fn is_endpoint_protection_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // Apple's loader rejecting a fresh signature (codesign tampered or not
    // recognized by the kernel — almost always EDR injecting/rewriting).
    if lower.contains("code signature invalid")
        || lower.contains("code signature could not be verified")
    {
        return true;
    }
    // `dlopen` reports the "tried: ... (operation not permitted)" suffix when
    // a sandbox/AV blocks a freshly-extracted .so/.dylib. The "library not
    // loaded" prefix alone is too noisy (covers ordinary missing-dep cases),
    // so require the "not permitted" companion.
    if (lower.contains("library not loaded") || lower.contains("dlopen"))
        && lower.contains("not permitted")
    {
        return true;
    }
    // SIGKILL with no app-side cause is the classic EDR signature — the
    // process is killed before it can write a useful error. Plain "killed"
    // is too noisy (covers OOM, user pkill), so require the explicit signal
    // marker. CommandFailure formats this as "signal=9" or "Killed: 9".
    if lower.contains("signal=9") || lower.contains("killed: 9") || lower.contains("exit code 137")
    {
        return true;
    }
    // `Operation not permitted` paired with a freshly-installed native
    // extension path strongly implicates AV that hooks open(2)/exec(2). The
    // bare phrase appears in too many unrelated permission errors, so we
    // gate it on "site-packages" (where pip just wrote the file) or ".so" /
    // ".dylib" appearing in the same chain.
    if lower.contains("operation not permitted")
        && (lower.contains("site-packages") || lower.contains(".so") || lower.contains(".dylib"))
    {
        return true;
    }
    // A Windows Application Control verdict (Smart App Control / WDAC /
    // AppLocker) is definitionally endpoint protection blocking fresh code.
    if is_app_control_signal(&lower) {
        return true;
    }
    // The same verdict seen from inside Python, where the OS prose is
    // localized and carries no code (RUST-BB/BA/5C).
    if is_blocked_runtime_dll_signal(&lower) {
        return true;
    }
    if is_security_software_removal_signal(&lower) {
        return true;
    }
    // The RUST-9F probe (tool_manager::probe_onnx_import) importing
    // onnxruntime in a bare interpreter and hitting its 15s kill: a native
    // DLL that neither loads nor fails is being scanned or held by something
    // outside the process. First seen on a corporate-asset Windows 11 host
    // (RUST-C7) whose backend had also aborted while sklearn pre-loaded its
    // OpenMP DLL. The probe only runs after a 0xffffffff exit, and "killed"
    // only comes from the timeout (Windows has no signals), so the phrase is
    // specific. An `(exit N)` verdict is a broken venv, not this.
    // STATUS_DLL_INIT_FAILED from a python.exe whose next attempt printed the
    // banner (RUST-DA, Win11 26200, fresh install): not a missing DLL
    // (0xc0000135) or a bad image (0xc000007b), a DLL's init refused, which on
    // a venv that runs a moment later is an injected security-product DLL.
    // The code survives every locale.
    if lower.contains("0xc0000142") {
        return true;
    }
    // CreateProcess on our own venv exe refused with ACCESS_DENIED after
    // `retry_transient_denied` gave up on the transient-AV case: AppLocker,
    // SRP and EDR execution blocks on %LOCALAPPDATA% all surface exactly this,
    // and a fresh install's own ACL never does (RUST-G2/G3/G4: two corporate
    // hosts, "Access is denied. (os error 5)"). Numeric code, so a localized
    // "Zugriff verweigert" matches too. Scoped to the spawn context so a
    // denied write elsewhere in a chain does not read as AV.
    if lower.contains("starting headroom background process:") && lower.contains("(os error 5)") {
        return true;
    }
    if is_venv_base_spawn_refused_signal(&lower) {
        return true;
    }
    if lower.contains("import onnxruntime failed (killed)") {
        return true;
    }
    false
}

/// A Windows host refusing the runtime a loopback socket: WSAEACCES, which
/// CPython surfaces as `PermissionError: [WinError 10013]` and Rust as
/// `os error 10013`. The prose after the code is localized (RUST-CY carried
/// it in Russian), so only the code is matched. First seen from asyncio's
/// `socket.socketpair()` fallback, which binds and listens on an ephemeral
/// loopback port to build the event loop's self-pipe: nothing in the proxy
/// runs before that, so the process exits 1 with its banner printed and the
/// port never opened, on every wheel.
///
/// Deliberately NOT part of `is_endpoint_protection_signal`: the code has two
/// common causes with different remedies (security software filtering
/// loopback, or a Hyper-V / WSL2 / Docker excluded port range covering the
/// dynamic range), and that matcher's promise is a hint that names the cause.
/// `loopback_socket_denied_hint` names both and the command that tells them
/// apart.
pub(crate) fn is_loopback_socket_denied_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("winerror 10013") || lower.contains("os error 10013")
}

/// The runtime died because the machine could not give it memory as it
/// started: numpy's OpenBLAS gives up committing its thread buffers (RUST-BA,
/// Windows 0.9.58), or Windows has no socket buffer space left for asyncio's
/// self-pipe (RUST-C8 on 0.9.69: WSAENOBUFS). A fresh runtime would die the
/// same way.
pub(crate) fn is_out_of_memory_signal(text: &str) -> bool {
    text.contains("OpenBLAS error: Memory allocation") || is_socket_buffer_exhaustion_signal(text)
}

/// Match the fatal Python exception. LiteLLM can also log a nonfatal 10055.
pub(crate) fn is_socket_buffer_exhaustion_signal(text: &str) -> bool {
    text.contains("OSError: [WinError 10055]")
}

/// Our own package is in site-packages but not all of it: a torn or partial
/// wheel install leaves `headroom` importable while a submodule is missing, so
/// the proxy dies on import before it can bind. No respawn fixes it and it is
/// not the machine's doing -- the venv needs the wheel reinstalled (RUST-CY: a
/// 0.9.15 mac lost `headroom/providers/claude`). Matched on our package name
/// only, so a missing third-party dependency (a requirements problem) and a
/// `DLL load failed` ImportError (RUST-7W/8V/8W) both stay out of it.
pub(crate) fn is_missing_headroom_module_signal(text: &str) -> bool {
    text.contains("ModuleNotFoundError: No module named 'headroom")
        // `from headroom import savings_ledger` with that file gone raises
        // ImportError instead (RUST-CY, 0.9.61 Windows after an abandoned update).
        || text.lines().any(|line| {
            line.contains("ImportError: cannot import name '") && line.contains(" from 'headroom")
        })
}

/// The requirements half of the above: the top-level modules of third-party
/// packages the venv no longer has. An interrupted pip (an app restart mid
/// install) takes a package out after the receipt was stamped, so the lock sha
/// still matches, no maintenance plan re-syncs it, and every launch dies on
/// the same import (RUST-BA on 0.9.30: `httpcore`, via `upstream_pinning`).
/// A package that kept its modules but lost a data file it opens on import
/// is the same torn install (RUST-XV: litellm without its
/// `anthropic_tokenizer.json` went to the watchdog's full rebuild).
/// Our own package and the base stdlib's `encodings` have their own repairs.
pub(crate) fn missing_dependency_modules(text: &str) -> Vec<&str> {
    const MARKER: &str = "ModuleNotFoundError: No module named '";
    const MISSING_FILE: &str = "FileNotFoundError: [Errno 2] No such file or directory: ";
    let mut modules: Vec<&str> = text
        .match_indices(MARKER)
        .filter_map(|(at, _)| text[at + MARKER.len()..].split(['\'', '.']).next())
        .chain(text.match_indices(MISSING_FILE).filter_map(|(at, _)| {
            let quoted = text[at + MISSING_FILE.len()..].lines().next()?.trim_end();
            // Python's filename repr uses double quotes when the path has
            // an apostrophe and no double quotes.
            let quote = quoted.chars().next()?;
            if !matches!(quote, '\'' | '"') {
                return None;
            }
            let path = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
            let mut parts = path.split(['/', '\\']).filter(|part| !part.is_empty());
            parts.find(|part| *part == "site-packages")?;
            let package = parts.next()?;
            parts.next()?;
            Some(package)
        }))
        .filter(|m| !m.is_empty() && !m.starts_with("headroom") && *m != "encodings")
        .collect();
    modules.sort_unstable();
    modules.dedup();
    modules
}

/// True for a `startup_error_fingerprint_key` that names a verdict of the
/// machine's own configuration or resources rather than anything we ship.
/// These have a user-facing remedy, so the give-up and upgrade events that
/// follow the start failure stay at Warning.
pub(crate) fn is_environmental_startup_key(key: Option<&str>) -> bool {
    matches!(
        key,
        Some("startup_endpoint_protection")
            | Some("startup_loopback_socket_denied")
            | Some("startup_out_of_memory")
    )
}

/// The once-per-session flag `capture_headroom_start_failure` sets when it
/// reports an environmental startup key, so later reports of it can tell.
fn environmental_capture_flag(key: Option<&str>) -> Option<&'static AtomicBool> {
    match key {
        Some("startup_endpoint_protection") => Some(&ENDPOINT_PROTECTION_CAPTURED),
        Some("startup_loopback_socket_denied") => Some(&LOOPBACK_SOCKET_DENIED_CAPTURED),
        _ => None,
    }
}

/// Names both causes of WinError 10013 and how to tell them apart, without
/// asserting either (same discipline as `state::intercept_bind_hint`).
const LOOPBACK_SOCKET_DENIED_HINT: &str =
    "Windows refused to let Headroom's runtime open a local network socket (WinError 10013), \
     so it exits before it can start listening. This is usually security software filtering \
     loopback connections, or a reserved port range (Hyper-V, WSL2, Docker) covering the ports \
     Windows hands out. Allow Headroom in your antivirus or firewall's network protection, and \
     run `netsh int ipv4 show excludedportrange protocol=tcp` in PowerShell to see reserved \
     ranges. Then click Retry.";

pub(crate) fn loopback_socket_denied_hint() -> String {
    LOOPBACK_SOCKET_DENIED_HINT.to_string()
}

/// True when an install/upgrade failure was caused by the user's disk
/// running out of space. ENOSPC is environmental — the user can't fix it
/// by retrying, only by freeing space — so we use this to drop noisy
/// pip-log Sentry reports and emit a single clear local log line instead.
/// The user-facing hint is produced separately by `classify_upgrade_error`.
pub(crate) fn is_disk_full_signal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("no space left on device")
        || lower.contains("errno 28")
        || lower.contains("enospc")
        || lower.contains("disk full")
        // Windows ERROR_DISK_FULL from our own downloads and unpacking. The code
        // is locale-independent; on Linux errno 112 is EHOSTDOWN, hence the gate.
        || lower.contains("not enough space on the disk")
        || (cfg!(windows) && lower.contains("(os error 112)"))
        // The runtime upgrade's own 1 GB pre-check (RUST-29 on 0.9.61 filed it
        // at Error, and the user got no disk-space hint).
        || lower.contains("insufficient disk space")
}

/// Shared hint copy for endpoint-protection failures. Two variants because
/// the install-time and runtime surfaces want slightly different "what to
/// do" wording (retry the install vs allow the runtime dir + click Retry).
const ENDPOINT_PROTECTION_HINT_INSTALL: &str =
    "Looks like endpoint protection (antivirus or EDR) blocked the new native code. \
     Allow Headroom in your security software, then retry.";

const ENDPOINT_PROTECTION_HINT_RUNTIME: &str =
    "A Headroom component was killed at launch — usually endpoint protection (antivirus or EDR) \
     interfering with freshly-installed code. Allow `~/Library/Application Support/Headroom` \
     in your security software, then click Retry.";

/// The Windows wording: the block there is almost always Application Control
/// (Smart App Control on a personal PC, WDAC or AppLocker on a managed one),
/// which has a specific place to look and a specific folder to allow. The
/// macOS text above named a `~/Library` path to Windows users (RUST-BB).
const ENDPOINT_PROTECTION_HINT_RUNTIME_WINDOWS: &str =
    "Windows blocked part of Headroom's runtime from loading — usually Application Control \
     (Smart App Control, AppLocker, or a company WDAC policy) or antivirus / endpoint protection \
     acting on freshly-installed files. On a personal PC, check Windows Security > App & browser control; \
     on a work PC, ask IT to allow %LOCALAPPDATA%\\Headroom. Then click Retry. If nothing is \
     blocking it, reinstall the runtime from Settings > Advanced.";

/// A Windows App Control verdict specifically, not antivirus: on a personal
/// PC that is Smart App Control, which turns itself on when its evaluation
/// period ends and then blocks the unsigned runtime (python-build-standalone
/// and PyPI binaries). The generic text above sent those users to "check" a
/// settings page without saying what to change there.
const APP_CONTROL_HINT_RUNTIME: &str =
    "Windows is blocking Headroom's runtime, so Headroom can't start and your agents run \
     without compression. This is usually Smart App Control: open Windows Security > App & \
     browser control > Smart App Control settings and turn it off. On a work PC, ask IT to \
     allow %LOCALAPPDATA%\\Headroom in its App Control policy. Then restart Headroom.";

pub(crate) fn app_control_hint_runtime() -> String {
    APP_CONTROL_HINT_RUNTIME.to_string()
}

pub(crate) fn endpoint_protection_hint_install() -> String {
    ENDPOINT_PROTECTION_HINT_INSTALL.to_string()
}

pub(crate) fn endpoint_protection_hint_runtime() -> String {
    if cfg!(windows) {
        ENDPOINT_PROTECTION_HINT_RUNTIME_WINDOWS.to_string()
    } else {
        ENDPOINT_PROTECTION_HINT_RUNTIME.to_string()
    }
}

/// Map common runtime-upgrade failure modes to a short user-facing hint.
pub(crate) fn classify_upgrade_error(err: &anyhow::Error) -> Option<String> {
    if download_body_interrupted(err) {
        return Some("The runtime download was interrupted. Check your network and retry.".into());
    }
    // The chain as `{err:#}` renders it, but a pip failure contributes only
    // its stderr: stdout is one line per locked package, and `networkx` read
    // as a network error on every failed dependency pass (disk full, file
    // lock), telling those users PyPI was unreachable.
    let chain_raw = err
        .chain()
        .map(
            |cause| match cause.downcast_ref::<tool_manager::CommandFailure>() {
                Some(failure) => failure.stderr.clone(),
                None => cause.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join(": ");
    // Endpoint protection check uses the raw chain (the matcher does its own
    // case-folding) so signal patterns like "signal=9" match exactly.
    if is_endpoint_protection_signal(&chain_raw) {
        return Some(endpoint_protection_hint_install());
    }
    let chain = chain_raw.to_ascii_lowercase();
    // Python's tempfile hides the ENOSPC behind this line, so neither the disk
    // hint nor any other matched: the 0.45.0 upgrade on a full Mac said nothing
    // (RUST-Z1). Bootstrap reads the same line (`NoUsableTempDir`).
    if chain.contains("no usable temporary directory") {
        return Some(
            "Headroom can't create temporary files, usually because the disk is full. \
             Free up space and retry."
                .into(),
        );
    }
    // "network" as a word (or `NetworkError`), not as the head of a name:
    // stderr still names the file pip failed on, often under `networkx/`.
    let mentions_network = chain.match_indices("network").any(|(at, word)| {
        let rest = &chain[at + word.len()..];
        rest.starts_with("error") || !rest.starts_with(|c: char| c.is_ascii_alphanumeric())
    });
    if mentions_network
        || chain.contains("timed out")
        || chain.contains("dns")
        || chain.contains("connection refused")
        || chain.contains("could not resolve")
    {
        return Some("Couldn't reach PyPI. Check your network and retry.".into());
    }
    if chain.contains("no space") || is_disk_full_signal(&chain) {
        return Some(
            "Not enough disk space to install the update. Free up space and retry.".into(),
        );
    }
    if chain.contains("sha256") || chain.contains("checksum") || chain.contains("digest") {
        return Some("The downloaded wheel's checksum didn't match. Retry to redownload.".into());
    }
    if chain.contains("import") && chain.contains("smoke test") {
        return Some(
            "The new Headroom version couldn't be imported. Try retrying or reinstalling.".into(),
        );
    }
    // pip offline never says "network": it retries through a DNS or connect
    // error (the markers tool_manager's pip categories read), then reports
    // "No matching distribution found". Checked after the disk and checksum
    // hints, which a retry that recovered would otherwise mask.
    let pip_offline = [
        "temporary failure in name resolution",
        "nodename nor servname",
        "getaddrinfo failed",
        "newconnectionerror",
        "failed to establish a new connection",
        // A 4xx/5xx on a listed file, pip's wording only (a web filter's 403,
        // RUST-29 on 0.9.47-rc.7; bootstrap's `is_network_download_signal`).
        "http error",
    ]
    .iter()
    .any(|marker| chain.contains(marker))
        || tool_manager::pip_index_fetch_failed(
            &tool_manager::pip_failure_evidence(err, &chain).to_ascii_lowercase(),
        );
    if pip_offline {
        return Some("Couldn't reach PyPI. Check your network and retry.".into());
    }
    if chain.contains("resolution") || chain.contains("no matching distribution") {
        return Some(
            "Pip couldn't resolve dependencies for the new version. Please report this.".into(),
        );
    }
    None
}

#[tauri::command]
fn get_bootstrap_progress(state: State<'_, AppState>) -> BootstrapProgress {
    state.bootstrap_progress()
}

/// Cause class + technical detail of the last bootstrap failure, so the
/// install screen's "Contact support" mail carries something we can act on.
/// `None` when no bootstrap has failed this session.
#[tauri::command]
fn get_bootstrap_failure_report(state: State<'_, AppState>) -> Option<BootstrapFailureReport> {
    state.bootstrap_failure_report.lock().clone()
}

#[tauri::command]
fn get_runtime_upgrade_progress(state: State<'_, AppState>) -> RuntimeUpgradeProgress {
    state.runtime_upgrade_progress()
}

#[tauri::command]
fn retry_runtime_upgrade(app: AppHandle) -> Result<(), String> {
    let app_clone = app.clone();
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app_clone.state();
        state.retry_runtime_upgrade(&app_clone, false);
    });
    Ok(())
}

/// User-initiated recovery path. Same flow as `retry_runtime_upgrade` but
/// skips the in-place upgrade attempt and goes straight to atomic rebuild.
/// Surfaced as the "Retry with full rebuild" button on a boot-validation
/// failure: the in-place pip succeeded (smoke test passed) but the proxy
/// never booted, which usually means stale native libs from the previous
/// pin survived the upgrade. The rebuild path nukes the venv and starts
/// fresh, fixing the broken state at the cost of re-downloading wheels.
#[tauri::command]
fn retry_runtime_upgrade_with_rebuild(app: AppHandle) -> Result<(), String> {
    let app_clone = app.clone();
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app_clone.state();
        state.retry_runtime_upgrade(&app_clone, true);
    });
    Ok(())
}

#[tauri::command]
fn dismiss_runtime_upgrade_failure(state: State<'_, AppState>) -> Result<(), String> {
    state.dismiss_upgrade_failure();
    Ok(())
}

#[tauri::command]
async fn get_runtime_status(app: AppHandle) -> Result<RuntimeStatus, String> {
    // Off the main thread: a cache miss inside runtime_status() does a
    // blocking /readyz probe with a 1500ms timeout against two hosts, and the
    // frontend polls this command on a 3s interval — a sync command would
    // freeze the UI for the probe duration whenever the proxy is down.
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        state.runtime_status()
    })
    .await
    .map_err(|err| err.to_string())
}

/// Debug-only: force the proxy intercept's bypass flag on/off so a developer
/// can manually exercise the gated path (Python proxy stopped, traffic routed
/// direct to api.anthropic.com) without crossing the real disable threshold.
/// Compiled out of release builds.
#[cfg(debug_assertions)]
#[tauri::command]
fn debug_force_proxy_bypass(state: State<'_, AppState>, on: bool) -> Result<bool, String> {
    log::debug!("[debug_force_proxy_bypass] requested on={on}");
    state
        .proxy_bypass
        .store(on, std::sync::atomic::Ordering::Release);
    log::debug!(
        "[debug_force_proxy_bypass] stored bypass={}",
        state
            .proxy_bypass
            .load(std::sync::atomic::Ordering::Acquire)
    );
    if on {
        state.stop_headroom();
        log::debug!("[debug_force_proxy_bypass] stop_headroom complete");
    } else {
        // Recover from any auto-pause / client teardown that may have run
        // while bypass was active (the watchdog's give-up path or the
        // pricing gate's `disable_client_setup` call).
        client_adapters::restore_client_setups();
        state.set_runtime_paused(false);
        state
            .ensure_headroom_running()
            .map_err(|err| err.to_string())?;
    }
    Ok(state
        .proxy_bypass
        .load(std::sync::atomic::Ordering::Acquire))
}

#[tauri::command]
async fn get_headroom_logs(
    state: State<'_, AppState>,
    max_lines: Option<usize>,
) -> Result<Vec<String>, String> {
    let limit = max_lines.unwrap_or(120).clamp(20, 500);
    state
        .tool_manager
        .read_headroom_log_tail(limit)
        .map_err(|err| err.to_string())
}

/// "Did the proxy receive a request" signal for the connector verification
/// UI: the sum of the intercept's per-client counters.
///
/// This used to read `requests.total` off an UNCACHED `/stats` on a 500ms
/// budget, once per second while a connector was verifying. `/stats` rebuilds
/// its whole payload per call (tens of seconds on a full request log, on the
/// backend's event loop) and a client that hangs up at 500ms does not cancel
/// that work, so the poll queued unbounded rebuilds until the backend served
/// nothing else (Vittorio, 0.9.16-rc.4: 4,769 `/stats` in 55 min, mean 517s,
/// `/v1/messages` mean 135s, watchdog restart storm). The intercept counts the
/// same client traffic without touching the backend at all.
#[tauri::command]
fn get_headroom_request_count() -> Option<u64> {
    Some(proxy_intercept::intercept_request_counts().values().sum())
}

/// In-process per-agent counters from the Rust intercept. Same key shape as
/// `/stats` `agent_usage.agents[]`; works with no Python backend, so setup
/// verification polls this whether or not the runtime is up.
#[tauri::command]
fn get_intercept_request_counts_by_agent() -> std::collections::HashMap<String, u64> {
    proxy_intercept::intercept_request_counts()
}

/// Request bytes forwarded unoptimized while the pricing gate was on (this
/// process). The gate card turns it into "about N tokens went through
/// unoptimized" using the user's own savings rate.
#[tauri::command]
fn get_gated_bypass_bytes() -> u64 {
    proxy_intercept::gated_bypass_bytes()
}

/// Seconds since each connector last wrote its own session artifacts on this
/// machine. A client with no entry has never been seen at all.
///
/// The verify screen uses this to stop testing an agent the user does not
/// actually use. A row is built for every *installed* connector, so a Claude
/// Code that has sat dormant since March gets a "Waiting for a prompt..."
/// spinner that can never resolve -- and because the success button needs
/// every row green, the screen reads as "your setup failed" forever.
///
/// On the blocking pool: the walk visits up to 20k transcript entries per
/// client, which froze every webview and the tray as a sync command.
#[tauri::command]
async fn get_client_local_activity_ages(
    client_ids: Vec<String>,
) -> std::collections::HashMap<String, u64> {
    tauri::async_runtime::spawn_blocking(move || {
        let now = std::time::SystemTime::now();
        client_ids
            .into_iter()
            .filter_map(|client_id| {
                let at = client_adapters::client_local_activity_at(&client_id)?;
                // A clock that moved backwards yields no reading rather than a
                // wrapped one: "never used" is the safe answer, since it only ever
                // removes a row from the test, never fails one.
                let age = now.duration_since(at).ok()?.as_secs();
                Some((client_id, age))
            })
            .collect()
    })
    .await
    // Same safe answer for a walk that panicked: no reading, never a failure.
    .unwrap_or_default()
}

/// Running agent processes keyed by connector id, for the verify screen's
/// "these sessions still hold old settings" callout. Undercounts are fine
/// (the callout just stays quiet); false positives are not, so matching is
/// strict on the executable/script basename.
#[tauri::command]
fn claude_desktop_installed() -> bool {
    client_adapters::claude_desktop_installed()
}

// async: polled every 5s from the post-install screen, and a sync command
// runs `tasklist` / `ps` on the main thread (Tauri 2), stuttering the UI.
#[tauri::command(async)]
fn get_running_agent_process_counts() -> std::collections::HashMap<String, usize> {
    #[cfg(windows)]
    {
        // tasklist reports image names only, so npm installs running under
        // node.exe are invisible here. ponytail: undercount accepted; teach
        // this Get-CimInstance CommandLine matching if Windows verify data
        // says the callout stays too quiet. Bounded: a wedged WMI stalls
        // tasklist, and this poll would strand one more thread every 5s.
        let mut tasklist = crate::proc::command("tasklist");
        tasklist.args(["/NH", "/FO", "CSV"]);
        let output = crate::proc::output_with_timeout(tasklist, std::time::Duration::from_secs(10))
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        agent_process_counts_from_lines(
            output
                .lines()
                .filter_map(|line| line.split(',').next())
                .map(|image| image.trim_matches('"')),
        )
    }
    #[cfg(not(windows))]
    {
        let output = crate::proc::command("ps")
            .args(["-axo", "args="])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        agent_process_counts_from_lines(output.lines())
    }
}

/// Runs the official Claude Code installer, so the no-clients wizard panel
/// can offer one click instead of a copy-paste terminal round-trip. Exactly
/// the script the panel shows for manual use; nothing is decided here, the
/// panel re-probes connectors afterwards and the installer's own output comes
/// back on failure. Its ~30-60s runs on the blocking pool: a sync command runs
/// on the main thread (Tauri 2), and `command(async)` on a sync fn runs it
/// inline on an async worker, starving other async IPC. No timeout - a hung
/// download leaves the button busy and holds one blocking-pool thread, which
/// the user can abandon for the manual command sitting right under it.
#[tauri::command]
async fn install_claude_code_cli() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(install_claude_code_cli_blocking)
        .await
        .map_err(|err| err.to_string())?
}

fn install_claude_code_cli_blocking() -> Result<(), String> {
    #[cfg(windows)]
    let output = crate::proc::command("powershell")
        .args([
            "-NoProfile",
            // No console to answer a prompt on: fail instead of waiting.
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "irm https://claude.ai/install.ps1 | iex",
        ])
        .output();
    // pipefail so a failed download surfaces as a failure instead of bash
    // happily interpreting half a script.
    #[cfg(not(windows))]
    let output = crate::proc::command("bash")
        .args([
            "-c",
            "set -o pipefail; curl -fsSL https://claude.ai/install.sh | bash",
        ])
        .output();

    let output = output.map_err(|err| format!("could not run the installer: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = last_nonempty_lines(
        if stderr.trim().is_empty() {
            &stdout
        } else {
            &stderr
        },
        3,
    );
    Err(if detail.is_empty() {
        format!("the installer exited with {}", output.status)
    } else {
        detail
    })
}

/// Opens a new Claude Code session where the user runs it: a chat with
/// `prompt` typed in, in the editor that has Anthropic's extension, else a
/// terminal window. A session started now reads the routing setup already
/// wrote, so it goes through Headroom; and someone who just ran the installer
/// above has never opened a terminal for it. 123 of 168 no-agent installs
/// connected Claude Code within minutes and 19 sent a prompt (2026-09-14..10-25).
/// `vscode` is the Claude desktop app user's way out: VS Code, extension
/// installed on the way, and never the terminal. Says where it opened:
/// "editor", "terminal", "terminal_untrusted" (Claude Code first asks whether
/// to trust the folder) or "none".
#[tauri::command]
async fn open_claude_code(
    app: AppHandle,
    prompt: Option<String>,
    vscode: bool,
) -> Result<&'static str, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let claude = claude_cli::detect_claude_cli().filter(|_| !vscode);
        // Without a CLI the extension is the only Claude Code there can be.
        if vscode_statusbar::open_claude_code_chat(prompt.as_deref(), vscode || claude.is_none())
            .map_err(|err| format!("{err:#}"))?
        {
            return Ok("editor");
        }
        let Some(claude) = claude else {
            return Ok("none");
        };
        let projects = app
            .state::<AppState>()
            .list_claude_code_projects()
            .unwrap_or_default();
        let claude_json = std::fs::read_to_string(client_adapters::home_dir().join(".claude.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let project = latest_trusted_claude_project(&projects, &claude_json);
        let dir = project.clone().unwrap_or_else(client_adapters::home_dir);
        claude_terminal_command(&claude, &dir)
            .and_then(|mut command| Ok(command.spawn()?))
            .map_err(|err| format!("could not open a terminal: {err:#}"))?;
        Ok(if project.is_some() {
            "terminal"
        } else {
            "terminal_untrusted"
        })
    })
    .await
    .map_err(|err| err.to_string())?
}

/// The project Claude Code last ran in that it already trusts (`projects`
/// newest first). Its trust question selects "No, exit" in any other folder,
/// home included, where a yes lasts one session, so a new user who pressed
/// Enter there quit (guest, 2026-10-29).
fn latest_trusted_claude_project(
    projects: &[ClaudeCodeProject],
    claude_json: &serde_json::Value,
) -> Option<std::path::PathBuf> {
    projects
        .iter()
        .find(|project| {
            // Claude Code keys Windows projects with forward slashes.
            let key = if cfg!(windows) {
                project.project_path.replace('\\', "/")
            } else {
                project.project_path.clone()
            };
            claude_json["projects"][key.as_str()]["hasTrustDialogAccepted"] == true
        })
        .map(|project| std::path::PathBuf::from(&project.project_path))
}

/// macOS Terminal runs a `.command` script it is asked to open in a new
/// window, under the user's own login shell rather than our environment.
#[cfg(target_os = "macos")]
fn claude_terminal_command(
    claude: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<std::process::Command> {
    use std::os::unix::fs::PermissionsExt;
    let script = std::env::temp_dir().join("headroom-open-claude.command");
    client_adapters::atomic_write(
        &script,
        format!(
            "#!/bin/sh\ncd {} && exec {}\n",
            shell_quote_path(dir),
            shell_quote_path(claude)
        )
        .as_bytes(),
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;
    let mut command = crate::proc::command("/usr/bin/open");
    command.args(["-a", "Terminal"]).arg(script);
    Ok(command)
}

/// `start` gives the console app a window of its own; cmd itself stays hidden.
#[cfg(windows)]
fn claude_terminal_command(
    claude: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let mut command = crate::proc::command("cmd");
    command.raw_arg(format!(
        "/c start \"Claude Code\" /D \"{}\" \"{}\"",
        dir.display(),
        claude.display()
    ));
    Ok(command)
}

// shortcut: Debian-style alternatives only; other desktops get the error and
// the manual `claude` line on screen. Upgrade if Linux installs report it.
#[cfg(all(unix, not(target_os = "macos")))]
fn claude_terminal_command(
    claude: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<std::process::Command> {
    let mut command = crate::proc::command("x-terminal-emulator");
    command.arg("-e").arg(claude).current_dir(dir);
    Ok(command)
}

/// The last `n` non-empty lines joined with spaces — installer output ends
/// with the useful error, and a wall of curl progress is not a message.
fn last_nonempty_lines(text: &str, n: usize) -> String {
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(n)
        .collect();
    lines.reverse();
    lines.join(" ")
}

/// One command line (unix `ps -axo args=`) or bare image name (windows
/// tasklist) per item. An agent counts when the first token's basename is its
/// binary, or when a node/bun interpreter is running a script whose basename
/// is the agent (the npm install shape: `node /usr/local/bin/claude`).
/// Basename-only matching keeps `grep claude` and editors with a file named
/// "claude" open from counting; paths containing spaces mis-split and are
/// accepted as an undercount.
fn agent_process_counts_from_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> std::collections::HashMap<String, usize> {
    fn basename(token: &str) -> &str {
        let token = token.trim_end_matches(".exe").trim_end_matches(".EXE");
        token.rsplit(['/', '\\']).next().unwrap_or(token)
    }
    fn connector_for(base: &str) -> Option<&'static str> {
        match base {
            "claude" => Some("claude_code"),
            "codex" => Some("codex"),
            "opencode" => Some("opencode"),
            "grok" => Some("grok_build"),
            _ => None,
        }
    }
    let mut counts = std::collections::HashMap::new();
    for line in lines {
        let mut tokens = line.split_whitespace();
        let Some(first) = tokens.next() else { continue };
        let first_base = basename(first);
        let connector = connector_for(first_base).or_else(|| {
            (first_base == "node" || first_base == "bun")
                .then(|| tokens.next().map(basename).and_then(connector_for))
                .flatten()
        });
        if let Some(id) = connector {
            *counts.entry(id.to_string()).or_insert(0) += 1;
        }
    }
    counts
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchFlags {
    pub paywall_first: bool,
}

/// Frontend-visible test overrides. Every field is None on a stable build and
/// on any RC launched without the matching env var, so the shipped default is
/// "no overrides" and the UI paths below stay exactly as they are in production.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DebugOverrides {
    /// "no_traffic" or "no_savings" when HEADROOM_FAKE_SETUP_STALL forces the
    /// setup-stall alert to fire immediately, ignoring uptime, savings,
    /// connector state, the account gate and the once-per-day throttle.
    pub setup_stall: Option<String>,
    /// True on RC builds (unless HEADROOM_LIVE_SAVINGS_PULSE=0): the home
    /// chart renders the live saved-tokens chip. See `live_savings_pulse_enabled`.
    pub live_savings_pulse: bool,
}

/// Cached launch flags. On a cold cache, performs one bounded config fetch so
/// a fresh first launch does not miss its server bucket. On the blocking pool:
/// both windows call this at startup, and on a network that drops
/// extraheadroom.com each call froze the UI for 8s as a sync command.
#[tauri::command]
async fn get_launch_flags() -> Result<LaunchFlags, String> {
    tauri::async_runtime::spawn_blocking(|| LaunchFlags {
        paywall_first: pricing::paywall_first_flag_or_refresh(),
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
async fn get_rtk_activity(
    state: State<'_, AppState>,
    max_lines: Option<usize>,
) -> Result<Vec<String>, String> {
    let limit = max_lines.unwrap_or(120).clamp(20, 500);
    state
        .tool_manager
        .read_rtk_activity(limit)
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn get_tool_logs(
    state: State<'_, AppState>,
    tool_id: String,
    max_lines: Option<usize>,
) -> Result<Vec<String>, String> {
    let limit = max_lines.unwrap_or(120).clamp(20, 500);
    state
        .tool_manager
        .read_tool_log_tail(&tool_id, limit)
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn get_claude_code_projects(app: AppHandle) -> Result<Vec<ClaudeCodeProject>, String> {
    // Even a warm list checks the learned blocks on each project's volume.
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppState>().list_claude_code_projects()
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())
}

#[tauri::command]
async fn get_claude_usage(app: AppHandle) -> Result<ClaudeUsage, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        pricing::fetch_claude_usage(&state)
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
fn get_claude_profile(state: State<'_, AppState>) -> ClaudeAccountProfile {
    pricing::detect_claude_profile(&state)
}

#[tauri::command]
async fn get_headroom_pricing_status(app: AppHandle) -> Result<HeadroomPricingStatus, String> {
    // The fetch is blocking HTTP (8s timeout per call), polled every 5-60s.
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        let status = pricing::get_pricing_status(&state)?;
        // Reconcile the runtime with the freshly evaluated status. Bridges the
        // gap between "user just upgraded" (subscription_active flips on) and
        // "Headroom optimization actually resumes" - without this, the pricing
        // gate's bypass flag would stay set and Python would stay down until
        // the next app launch.
        //
        // On its own thread for the reason `verify_headroom_auth_code` gives:
        // an ungate starts the backend and `ensure_headroom_running` waits out
        // a cold boot (minutes), which kept the paywall up and made the UI
        // skip every other pricing refresh until Python opened its port.
        {
            let app_handle = app.clone();
            let status = status.clone();
            std::thread::spawn(move || {
                let state: State<'_, AppState> = app_handle.state();
                state.apply_pricing_gates(&status);
            });
        }
        state.report_weekly_limit_transitions(&status);
        Ok(status)
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Fire-and-forget install-wizard funnel beacon from the frontend. Returns
/// immediately; `pricing::report_funnel_step` does the POST on a detached
/// thread so a slow/offline network never blocks the wizard.
#[tauri::command]
fn report_funnel_step(app: AppHandle, step: String) {
    pricing::report_funnel_step(&app, &step);
}

/// Credentials handed over by a `headroom://auth` magic link, waiting for the
/// UI to claim them.
///
/// A cold start races the frontend: macOS delivers the URL before React has
/// mounted a listener, so an event alone is lost exactly when the app was
/// launched *by* the link. The slot is the source of truth and the event is
/// only a nudge for the already-running case; both paths drain it through
/// `take_pending_magic_link`.
static PENDING_MAGIC_LINK: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

/// Everything a `headroom://` URL triggers: show the launcher, park any magic
/// link credentials, and reconcile pricing off-thread.
///
/// Reached from three places because no single one covers every platform: the
/// `on_open_url` listener (macOS, and Windows/Linux warm starts via the
/// single-instance argv hand-off), and the `get_current()` drain in setup
/// (Windows/Linux cold start, where the plugin parses argv before the listener
/// exists).
fn handle_headroom_deep_link(app: &AppHandle, url: &tauri::Url) {
    let _ = show_launcher_window(app);
    capture_magic_link_auth(app, url);
    // Run the reconciliation on a worker thread - the deep-link callback is on
    // the main thread and we don't want pricing's blocking HTTP call there.
    let app_handle = app.clone();
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app_handle.state();
        match pricing::get_pricing_status(&state) {
            Ok(status) => {
                state.apply_pricing_gates(&status);
                // Payload-less on purpose: this status was fetched before any
                // magic link in the same URL was redeemed, so it is stale by
                // the time it lands. The frontend refetches instead.
                let _ = app_handle.emit("pricing-refreshed", ());
            }
            Err(err) => {
                sentry::capture_message(
                    &format!("deep link pricing refresh failed: {err}"),
                    sentry::Level::Warning,
                );
            }
        }
    });
}

/// Parks the email/code from `headroom://auth?email=..&code=..` and nudges the UI.
///
/// The browser never signs the user in (it cannot supply the device
/// fingerprints `verify_code` needs), so this is the ordinary typed-code flow
/// with the typing removed.
fn capture_magic_link_auth(app: &AppHandle, url: &tauri::Url) {
    let Some(credentials) = parse_magic_link_auth(url) else {
        return;
    };
    if let Ok(mut slot) = PENDING_MAGIC_LINK.lock() {
        *slot = Some(credentials);
    }
    let _ = app.emit("magic-link-auth", ());
}

/// `headroom://auth?email=..&code=..` -> `(email, code)`.
///
/// Every other `headroom://` URL is the post-checkout return and must fall
/// through to the pricing refresh untouched.
fn parse_magic_link_auth(url: &tauri::Url) -> Option<(String, String)> {
    if url.host_str() != Some("auth") {
        return None;
    }
    let mut email = None;
    let mut code = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "email" => email = Some(value.into_owned()),
            "code" => code = Some(value.into_owned()),
            _ => {}
        }
    }
    let email = email?;
    let code = code?;
    (!email.is_empty() && !code.is_empty()).then_some((email, code))
}

/// Drains the pending magic-link credentials. Returns `None` on a normal
/// launch; one-shot so a reload cannot replay a spent code.
#[tauri::command]
fn take_pending_magic_link() -> Option<(String, String)> {
    PENDING_MAGIC_LINK
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
}

#[tauri::command]
async fn request_headroom_auth_code(
    app: AppHandle,
    email: String,
) -> Result<HeadroomAuthCodeRequest, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        let request = pricing::request_auth_code(&state, &email)?;
        Ok(request)
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn verify_headroom_auth_code(
    app: AppHandle,
    email: String,
    code: String,
) -> Result<HeadroomPricingStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        let status = pricing::verify_auth_code(&state, &email, &code)?;
        // Reconcile the runtime with the freshly evaluated status. Mirrors
        // `get_headroom_pricing_status` so a user who signs up after grace
        // expiry doesn't have to wait for the next 60s pricing poll for
        // Python to come back online.
        //
        // On a worker thread, not inline: a gate flip here starts or stops the
        // Python backend, and `ensure_headroom_running` blocks across a full
        // cold boot (`start_headroom_background` waits up to
        // HEADROOM_STARTUP_TIMEOUT_MS = 5min per spawn variant, longer on a
        // Windows first launch with Defender scanning the venv). Awaiting that
        // kept the sign-in button on "Verifying..." for minutes after the
        // account was already connected. Same idiom as
        // `handle_headroom_deep_link`.
        {
            let app_handle = app.clone();
            let status = status.clone();
            std::thread::spawn(move || {
                let state: tauri::State<'_, AppState> = app_handle.state();
                state.apply_pricing_gates(&status);
            });
        }
        // Pricing status is per-window UI state, so the window that did not run
        // the sign-in keeps rendering the signed-out code form until its own poll
        // ticks. Broadcast so every window re-reads it now.
        let _ = app.emit("pricing-refreshed", &status);
        Ok(status)
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn sign_out_headroom_account(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pricing::sign_out()?;
        // Same broadcast as verify: the other window must not keep showing the
        // account as signed in.
        let _ = app.emit("pricing-refreshed", ());
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn activate_headroom_account(app: AppHandle) -> Result<HeadroomPricingStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        let lifetime_tokens_saved = state.dashboard().lifetime_estimated_tokens_saved;
        let status = pricing::activate_account(&state, lifetime_tokens_saved)?;
        Ok(status)
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn create_headroom_checkout_session(
    app: AppHandle,
    subscription_tier: HeadroomSubscriptionTier,
    billing_period: BillingPeriod,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // A failure here can happen before any request reaches the server
        // (no session token, a dead network), leaving no trace there or in
        // Polar: count it in the billing funnel and say why in Sentry.
        let url = pricing::create_checkout_session(subscription_tier, billing_period).inspect_err(
            |err| {
                pricing::report_funnel_step(&app, "checkout_failed");
                log::warn!("checkout could not be started: {err}");
            },
        )?;
        Ok(url)
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn change_headroom_subscription_plan(
    subscription_tier: HeadroomSubscriptionTier,
    billing_period: BillingPeriod,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pricing::change_subscription_plan(subscription_tier, billing_period)?;
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn reactivate_headroom_subscription() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pricing::reactivate_subscription()?;
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn apply_headroom_referral_code(code: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pricing::apply_referral_code(&code)?;
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn get_headroom_billing_portal_url(target: Option<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || pricing::get_billing_portal_url(target))
        .await
        .map_err(|err| err.to_string())?
}

/// Step one of cancelling: record the reason before the client opens the
/// billing portal, so a user who bails after this point is still counted.
#[tauri::command]
async fn submit_headroom_cancellation_intent(
    reason: String,
    note: Option<String>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        pricing::submit_cancellation_intent(&reason, note.as_deref().unwrap_or_default())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn get_headroom_learn_status(
    app: AppHandle,
    project_path: Option<String>,
) -> Result<HeadroomLearnStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppState>()
            .headroom_learn_status(project_path.as_deref())
    })
    .await
    .map_err(|err| err.to_string())
}

/// On the blocking pool: a cold cache smoke-tests each CLI and falls back to a
/// `$SHELL -ilc` probe per missing one (up to 2s each with a heavy rc file),
/// which froze the window on every Re-check as a sync command.
#[tauri::command]
async fn get_headroom_learn_prereq_status(
    app: AppHandle,
    force: Option<bool>,
) -> Result<HeadroomLearnPrereqStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        if force.unwrap_or(false) {
            state.invalidate_headroom_learn_prereq_cache();
        }
        state.headroom_learn_prereq_status()
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
async fn get_transformations_feed(limit: Option<u32>) -> TransformationFeedResponse {
    let limit = limit.unwrap_or(50).min(100);
    tauri::async_runtime::spawn_blocking(move || fetch_transformations_feed(limit))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| TransformationFeedResponse {
            log_full_messages: false,
            transformations: Vec::new(),
            proxy_reachable: false,
        })
}

/// The Activity tab showed the tips: clears their unread dots.
#[tauri::command]
async fn mark_tip_seen(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppState>().mark_tips_seen();
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
async fn dismiss_tip(app: AppHandle, kind: models::TipKind) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppState>().dismiss_tip(kind);
    })
    .await
    .map_err(|err| err.to_string())
}

/// A tip's apply button: writes the Claude Code setting the tip names to
/// ~/.claude/settings.json (Claude Code picks it up live), then takes it down.
#[tauri::command]
async fn apply_tip(app: AppHandle, kind: models::TipKind) -> Result<(), String> {
    use models::TipKind;
    tauri::async_runtime::spawn_blocking(move || {
        let (path, value): (&[&str], serde_json::Value) = match kind {
            TipKind::AutoContinue => (&["autoContinueAtUsageLimit"], true.into()),
            // What `/autocompact` saves, for every model rather than this one.
            TipKind::CompactWindow => (
                &["autoCompactWindow"],
                activity_facts::COMPACT_TIP_MIN_CONTEXT_TOKENS.into(),
            ),
            TipKind::HaikuLongContext => (
                &["modelSettings", "claude-haiku-5-5", "autoCompactWindow"],
                activity_facts::HAIKU_PRICE_STEP_TOKENS.into(),
            ),
            _ => return Err(format!("{} has nothing to apply", kind.key())),
        };
        let result = client_adapters::set_claude_setting(path, value);
        result.map_err(|err| format!("{err:#}"))?;
        app.state::<AppState>().dismiss_tip(kind);
        Ok(())
    })
    .await
    .map_err(|err| err.to_string())?
}

/// Read-only snapshot of the activity feed. Observation — fetching the proxy,
/// writing to ActivityFacts, persisting — happens on a dedicated background
/// timer (see `spawn_activity_observer`), so this command never mutates state.
/// Still on the blocking pool: the /readyz ping waits up to 5s, and a Serena
/// stats cache miss runs `ps`, reads today's logs and probes four ports.
#[tauri::command]
async fn get_activity_feed(app: AppHandle) -> Result<ActivityFeedResponse, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        ActivityFeedResponse {
            tiles: state.activity_feed_snapshot(),
            proxy_reachable: crate::state::headroom_proxy_reachable(),
        }
    })
    .await
    .map_err(|err| err.to_string())
}

/// Observation cadence for background activity milestones. A modest delay is
/// fine here; foreground Activity still polls separately, and the
/// memory-export path is intentionally kept away from tight loops.
const ACTIVITY_OBSERVER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
/// Rescan cadence for the Claude projects cache. This keeps Optimize mostly
/// warm without doing filesystem-heavy project scans every minute forever.
const CLAUDE_PROJECTS_WARM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(75);
/// The backend hard-caps `/transformations/feed?limit=` at 100, so asking for
/// more only made the constant lie (it used to claim it matched a frontend
/// `ACTIVITY_FEED_WINDOW` that no longer exists). 100 is also above the busiest
/// 20s window measured on a heavy machine (p50 3 requests, p90 8, p99 35, max
/// 66), so a tick still sees every request that landed since the last one.
const ACTIVITY_OBSERVER_LIMIT: u32 = 100;
/// Pull the feed at least this often even when the intercept counters have not
/// moved, so a producer the intercept cannot see (anything reaching the backend
/// on 6768 directly) is still observed within a few minutes.
const ACTIVITY_OBSERVER_MAX_FEED_GAP: std::time::Duration = std::time::Duration::from_secs(300);
/// Events to ask for beyond the intercept's own delta.
///
/// The delta is exact for what the intercept forwarded, but the backend only
/// logs a request once its response has finished, so a stream counted by one
/// tick can surface in the feed several ticks later. The margin keeps those
/// late arrivals inside a delta-sized window.
const ACTIVITY_OBSERVER_PULL_MARGIN: u32 = 10;
/// Floor for a sized window. Below this the round trip costs more than the
/// rows it saves, and it leaves room for a small backlog of late arrivals
/// (measured p90 on a heavy machine is 8 requests per 20s tick).
const ACTIVITY_OBSERVER_PULL_MIN: u32 = 20;

fn spawn_activity_observer(app: AppHandle) {
    std::thread::spawn(move || {
        // Small warm-up so we don't race with runtime bring-up; the first
        // proxy fetch lands a few seconds after the proxy is actually up.
        std::thread::sleep(std::time::Duration::from_secs(3));
        loop {
            run_activity_observation(&app);
            std::thread::sleep(ACTIVITY_OBSERVER_INTERVAL);
        }
    });
}

/// Keeps `list_claude_code_projects` cache warm on a background thread so the
/// IPC path never pays the projects-dir scan (hundreds of `stat` calls plus
/// per-project metadata reads). Pure cache-fill with no side effects —
/// `list_claude_code_projects` is idempotent and only writes to its own
/// cache slot.
fn spawn_claude_projects_warmer(app: AppHandle) {
    std::thread::spawn(move || {
        // Stagger from the activity observer so both background threads
        // don't simultaneously contend on fs / IPC at boot.
        std::thread::sleep(std::time::Duration::from_secs(5));
        loop {
            let state: tauri::State<'_, AppState> = app.state();
            let _ = state.list_claude_code_projects();
            std::thread::sleep(CLAUDE_PROJECTS_WARM_INTERVAL);
        }
    });
}

/// How wide a transformations-feed window this tick should pull, or `None` to
/// skip it, given the intercept's forwarded-request total the last pull saw and
/// how long ago that pull was.
///
/// One pull costs far more than what is read off it: measured 2026-09-07,
/// `limit=100` returned ~44 MB because every event carried `request_messages`
/// plus a byte-identical `compressed_messages` (~160 KB per event) while the
/// observer and the canary between them read ~403 bytes of each; the fetch now
/// asks for `include_messages=0` (upstream #3672, native since wheel 0.39.0), and this guard
/// still bounds how often even the slim pull runs. The backend serializes all of it on
/// its event loop, and `/stats` -- which the dashboard polls on its own cadence
/// -- queues behind it: 45 ms idle against 1.3 s with three pulls in flight, on
/// an otherwise idle machine. That is the shape behind RUST-86's 15s `/stats`
/// timeouts (122 hosts), so the observer stops paying it for nothing.
///
/// Unchanged counters mean every event in the window has already been observed.
/// The elapsed arm still forces a pull, so a producer the intercept cannot see
/// (anything reaching the backend on 6768 directly) is not missed forever.
fn feed_pull_limit(last: Option<(u64, std::time::Duration)>, forwarded: u64) -> Option<u32> {
    // First tick of the process: the window holds requests from before launch
    // that nothing here has observed yet, so take the whole of it.
    let Some((seen, since)) = last else {
        return Some(ACTIVITY_OBSERVER_LIMIT);
    };
    // Forced pull. The counters have not moved, so they cannot size the window
    // either: anything that landed came in on 6768 without passing us.
    if since >= ACTIVITY_OBSERVER_MAX_FEED_GAP {
        return Some(ACTIVITY_OBSERVER_LIMIT);
    }
    if seen == forwarded {
        return None;
    }
    // Ask for what actually happened. The delta counts every request the
    // intercept forwarded since the last pull, so a fixed 100 spent ~5x the
    // bytes of a p50 tick (3 requests) for rows already observed on the
    // previous one -- and it spent them at exactly the moment `/stats` is most
    // likely to be starved, since a tick only pulls when traffic is flowing.
    let fresh = u32::try_from(forwarded.saturating_sub(seen)).unwrap_or(ACTIVITY_OBSERVER_LIMIT);
    Some(
        fresh
            .saturating_add(ACTIVITY_OBSERVER_PULL_MARGIN)
            .clamp(ACTIVITY_OBSERVER_PULL_MIN, ACTIVITY_OBSERVER_LIMIT),
    )
}

/// How long the feed fetch must keep failing before the canary reports it.
///
/// The backend is legitimately down for seconds at a time -- every app launch
/// starts with it not up yet, and an update, a gate transition or a port
/// fallback each restart it -- and the intercept answers a local path with 503
/// for that whole window. Reporting the FIRST failing pull filed a Sentry issue
/// for exactly that race (RUST-DD: 503 at 15:40:07, backend reachable again at
/// 15:40:18, on a machine where nothing was wrong). Only a fetch still failing
/// long past any restart is the permanent condition this canary exists to
/// catch. A pull happens at least every `ACTIVITY_OBSERVER_MAX_FEED_GAP`, so
/// ten minutes is at least two failing pulls with no success in between.
const FEED_FETCH_FAILURE_GRACE: std::time::Duration = std::time::Duration::from_secs(600);

/// Whether a feed fetch that has been failing for `elapsed` has outlived any
/// plausible backend restart (see [`FEED_FETCH_FAILURE_GRACE`]).
fn feed_failure_is_persistent(elapsed: std::time::Duration) -> bool {
    elapsed >= FEED_FETCH_FAILURE_GRACE
}

/// Whether the app itself is holding the backend (or 6767) down, so a failing
/// feed pull is expected. See the stand-down in `run_activity_observation`.
fn feed_canary_stands_down(state: &AppState) -> bool {
    state.runtime_is_paused()
        || state.runtime_is_auto_paused()
        || state.runtime_is_starting()
        || state.intercept_bind_failed()
        || state.proxy_bypass.load(Ordering::Acquire)
}

fn transformations_feed_pull_limit() -> Option<u32> {
    static LAST_PULL: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    let forwarded: u64 = crate::proxy_intercept::intercept_request_counts()
        .values()
        .sum();
    let mut last = LAST_PULL.lock();
    let limit = feed_pull_limit(
        last.map(|(seen, at): (u64, std::time::Instant)| (seen, at.elapsed())),
        forwarded,
    );
    if limit.is_some() {
        *last = Some((forwarded, std::time::Instant::now()));
    }
    limit
}

fn run_activity_observation(app: &AppHandle) {
    let state: tauri::State<'_, AppState> = app.state();

    let _ = state.maybe_emit_weekly_recap();
    state.observe_tip_signals();

    // Instant of the first failing pull in the current failing streak, cleared
    // by every success: what turns "the backend is restarting" into "this
    // machine's feed is dead". See `FEED_FETCH_FAILURE_GRACE`.
    static FEED_FAILING_SINCE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

    // Windows' `Instant` keeps counting while the machine sleeps (see
    // `proc::suspend_gap`), so a pull that failed going into a sleep and one
    // that failed coming out of it read as a streak as long as the sleep.
    // Ticks run 20s apart plus their own work; a gap past the forced-pull
    // interval means this thread did not run, so the streak starts over.
    static LAST_TICK: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if LAST_TICK
        .lock()
        .replace(std::time::Instant::now())
        .is_some_and(|at| at.elapsed() > ACTIVITY_OBSERVER_MAX_FEED_GAP)
    {
        *FEED_FAILING_SINCE.lock() = None;
    }

    // The intercept answers every local path 503 while the backend is
    // unreachable, so a backend the app itself is holding down (paused, auto-
    // paused after a crash, or still starting -- update maintenance alone has
    // run 10+ minutes) outlives the grace and files a dead-feed report for a
    // machine where nothing is wrong (RUST-DD regressed on 0.9.12 with the
    // grace in place). The canary is for a backend that is UP and still
    // failing; only count the streak while the app expects it to be up.
    // Same reasoning for a front door that never opened: when the intercept
    // cannot bind 6767 (RUST-EQ, Windows refusing the socket outright), every
    // fetch is refused for as long as that lasts -- and the bind loop already
    // reports it, with the OS code and the occupant. The canary would only add
    // a second, blinder issue for the same machine (RUST-DT). The pricing
    // gate's full bypass stops the backend on purpose too, for as long as the
    // gate holds (the Claude-only gate keeps it up, so it still counts).
    if feed_canary_stands_down(&state) {
        *FEED_FAILING_SINCE.lock() = None;
    } else if let Some(limit) = transformations_feed_pull_limit() {
        match fetch_transformations_feed(limit) {
            Ok(feed) => {
                *FEED_FAILING_SINCE.lock() = None;
                let _ = state.observe_activity_from_transformations(&feed.transformations);
                capture_tile_bodies(&state, feed.log_full_messages);
                // Same batch, second reader: flags a client whose requests all
                // stopped compressing (see savings_canary for why the server
                // cannot see this).
                savings_canary::observe(&feed.transformations);
            }
            // This used to be an `if let Ok`, which is how a permanently
            // failing fetch stayed invisible: both readers above simply never
            // ran, on exactly the heaviest machines. Once per process is the
            // whole signal -- the failure repeats every tick, and a warn per
            // tick would drown Sentry for one machine's one condition.
            Err(err) => {
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                // The intercept answers a local path with 503 for as long as
                // the backend is down, and the first tick lands about a second
                // after spawn -- so the first failing pull is normally a launch
                // or a restart, not a dead feed (RUST-DD). Skipping 503
                // outright would work for that, but it also throws away the
                // case this canary exists for: a backend that comes up and
                // keeps answering 503. Wait it out instead.
                let failing_for = {
                    let mut since = FEED_FAILING_SINCE.lock();
                    since.get_or_insert_with(std::time::Instant::now).elapsed()
                };
                if feed_failure_is_persistent(failing_for)
                    && !WARNED.swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    // Fingerprint on the cause class, with the detail in an
                    // extra. Baking `err` into the message text is what split
                    // one canary into RUST-A5 + RUST-A4; a timeout (payload too
                    // big for the window) and an HTTP status (backend answering
                    // wrong) are different bugs and need separate lifecycles.
                    let category = if err.contains("timed out") {
                        "timeout"
                    } else if err.starts_with("proxy returned HTTP ") {
                        "http"
                    } else {
                        "other"
                    };
                    sentry::with_scope(
                        |scope| {
                            scope.set_tag("flow", "transformations_feed_fetch");
                            scope.set_extra("error", err.clone().into());
                            scope.set_extra("limit", u64::from(limit).into());
                            scope.set_extra("failing_for_secs", failing_for.as_secs().into());
                            scope.set_fingerprint(Some(&["transformations-feed-fetch", category]));
                        },
                        || {
                            sentry::capture_message(
                                &format!(
                                    "transformations feed fetch failed ({category}); activity \
                                     observation and the zero-savings canary see nothing on this \
                                     machine"
                                ),
                                sentry::Level::Warning,
                            );
                        },
                    );
                    log::warn!(
                        "transformations feed fetch failed ({err}); activity observation and the \
                         zero-savings canary see nothing on this machine"
                    );
                }
            }
        }
    }

    let projects = state.list_claude_code_projects().unwrap_or_default();

    // Memory.db "patterns today" comes from the export JSON's `created_at`
    // field. Everything else (reminders / learnings today) is derived from
    // per-project CLAUDE.md + MEMORY.md bullet diffs.
    let memory_path = headroom_memory_db_path();
    let patterns_today = if memory_path.exists() {
        memory_export_cached(&state, &memory_path)
            .ok()
            .and_then(|stdout| count_memories_created_today(&stdout, Utc::now()).ok())
            .unwrap_or(0) as u32
    } else {
        0
    };

    // Collect current bullet sets for every project the user has touched
    // today, so `observe_learnings_today` has a baseline regardless of which
    // one ends up being "most active".
    let project_inputs: Vec<crate::activity_facts::LearningsProjectInput> = projects
        .iter()
        .filter(|p| p.sessions_today > 0)
        .map(|p| {
            let applied = read_applied_patterns_for_project(&p.project_path);
            crate::activity_facts::LearningsProjectInput {
                project_path: p.project_path.clone(),
                project_display_name: p.display_name.clone(),
                claude_md_bullets: flatten_applied_bullets(&applied.claude_md),
                memory_md_bullets: flatten_applied_bullets(&applied.memory_md),
            }
        })
        .collect();

    // Most active = highest sessions_today; ties broken by most recent
    // last_worked_at so the chip tracks what the user is working on right now.
    let active_project_path = projects
        .iter()
        .filter(|p| p.sessions_today > 0)
        .max_by(|a, b| {
            a.sessions_today
                .cmp(&b.sessions_today)
                .then(a.last_worked_at.cmp(&b.last_worked_at))
        })
        .map(|p| p.project_path.clone());

    let _ = state.observe_learnings_today(
        patterns_today,
        project_inputs,
        active_project_path.as_deref(),
    );

    // No point nudging the user to run Train if the claude CLI isn't installed —
    // they'd just hit an install prompt. The Optimize tab surfaces the install
    // UI in that case; let them fix prereqs first.
    if state.claude_cli_available() {
        let _ = state.observe_train_suggestions(&projects);
    }
}

fn flatten_applied_bullets(sections: &[crate::models::AppliedSection]) -> Vec<String> {
    sections
        .iter()
        .flat_map(|sec| sec.bullets.iter().cloned())
        .collect()
}

#[tauri::command]
async fn list_live_learnings(
    state: State<'_, AppState>,
    project_path: String,
) -> Result<Vec<crate::models::LiveLearning>, String> {
    let memory_path = headroom_memory_db_path();
    if !memory_path.exists() {
        return Ok(Vec::new());
    }
    let stdout = memory_export_cached(&state, &memory_path)?;
    parse_live_learnings(&stdout, &project_path)
}

#[tauri::command]
async fn list_live_learnings_for_projects(
    state: State<'_, AppState>,
    project_paths: Vec<String>,
) -> Result<std::collections::HashMap<String, Vec<crate::models::LiveLearning>>, String> {
    let memory_path = headroom_memory_db_path();
    if !memory_path.exists() {
        return Ok(empty_live_learnings_for_projects(&project_paths));
    }
    let stdout = memory_export_cached(&state, &memory_path)?;
    aggregate_live_learnings(&stdout, &project_paths)
}

fn empty_live_learnings_for_projects(
    project_paths: &[String],
) -> std::collections::HashMap<String, Vec<crate::models::LiveLearning>> {
    let mut out = std::collections::HashMap::with_capacity(project_paths.len());
    for p in project_paths {
        out.insert(p.clone(), Vec::new());
    }
    out
}

fn aggregate_live_learnings(
    stdout: &str,
    project_paths: &[String],
) -> Result<std::collections::HashMap<String, Vec<crate::models::LiveLearning>>, String> {
    let mut out = std::collections::HashMap::with_capacity(project_paths.len());
    for p in project_paths {
        let learnings = parse_live_learnings(stdout, p)?;
        out.insert(p.clone(), learnings);
    }
    Ok(out)
}

/// No `headroom.exe` CLI runs while a runtime upgrade is in flight. The
/// activity observer's memory export fires every ~60s, so across a
/// multi-minute upgrade it was all but certain to hold Scripts\headroom.exe
/// (and half-installed .pyd files) against the wheel reinstall, the
/// requirements repair and the venv swap renames on Windows (RUST-29 /
/// RUST-6S), and to import a package mid-replacement. The install guard
/// covers the pip runs outside an upgrade (launch recovery of an interrupted
/// one, the MCP self-heal's requirements repair), which mutate the same venv.
fn refuse_venv_cli_during_upgrade(state: &AppState) -> Result<(), String> {
    if state.runtime_upgrade_in_progress()
        || state
            .runtime_upgrade_installing
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    {
        return Err("Headroom is updating its runtime; try again in a minute.".into());
    }
    Ok(())
}

fn memory_export_cached(state: &State<'_, AppState>, memory_path: &Path) -> Result<String, String> {
    if let Some(cached) = state.cached_memory_export() {
        return Ok(cached);
    }
    refuse_venv_cli_during_upgrade(state)?;
    let entrypoint = state.tool_manager.headroom_entrypoint();
    let stdout = run_memory_export(&entrypoint, memory_path)?;
    state.store_memory_export(stdout.clone());
    Ok(stdout)
}

#[tauri::command]
async fn delete_live_learning(state: State<'_, AppState>, memory_id: String) -> Result<(), String> {
    let memory_path = headroom_memory_db_path();
    if !memory_path.exists() {
        return Err("Memory database does not exist.".into());
    }
    refuse_venv_cli_during_upgrade(&state)?;
    let entrypoint = state.tool_manager.headroom_entrypoint();
    let mut command = crate::proc::command(&entrypoint);
    command
        .arg("memory")
        .arg("delete")
        .arg(&memory_id)
        .arg("--force")
        .arg("--db-path")
        .arg(&memory_path);
    let output = memory_cli_output(command)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "headroom memory delete failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    state.invalidate_memory_export_cache();
    Ok(())
}

#[tauri::command]
async fn list_applied_patterns(
    project_path: String,
) -> Result<crate::models::AppliedPatterns, String> {
    tauri::async_runtime::spawn_blocking(move || read_applied_patterns_for_project(&project_path))
        .await
        .map_err(|err| err.to_string())
}

#[tauri::command]
async fn list_applied_patterns_for_projects(
    project_paths: Vec<String>,
) -> Result<std::collections::HashMap<String, crate::models::AppliedPatterns>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = std::collections::HashMap::with_capacity(project_paths.len());
        for p in project_paths {
            let patterns = read_applied_patterns_for_project(&p);
            out.insert(p, patterns);
        }
        out
    })
    .await
    .map_err(|err| err.to_string())
}

fn read_applied_patterns_for_project(project_path: &str) -> crate::models::AppliedPatterns {
    let claude_md = claude_learn_md_path(project_path);
    let memory_md = crate::tool_manager::claude_project_memory_file(project_path);

    crate::models::AppliedPatterns {
        claude_md: read_applied_block(&claude_md),
        memory_md: read_applied_block(&memory_md),
    }
}

/// Upstream `headroom learn` writes project learnings to the personal
/// CLAUDE.local.md (issue #1072); older versions wrote the team-shared
/// CLAUDE.md. Prefer whichever file currently holds a Headroom block,
/// local first.
fn claude_learn_md_path(project_path: &str) -> std::path::PathBuf {
    let root = std::path::Path::new(project_path);
    let local = root.join("CLAUDE.local.md");
    if !read_applied_block(&local).is_empty() {
        return local;
    }
    let shared = root.join("CLAUDE.md");
    if !read_applied_block(&shared).is_empty() {
        return shared;
    }
    local
}

#[tauri::command]
async fn delete_applied_pattern(
    state: State<'_, AppState>,
    project_path: String,
    file_kind: String,
    section_title: String,
    bullet_text: String,
) -> Result<(), String> {
    delete_applied_pattern_in(
        &headroom_memory_db_path(),
        &project_path,
        &file_kind,
        &section_title,
        &bullet_text,
    )?;
    state.invalidate_memory_export_cache();
    Ok(())
}

fn delete_applied_pattern_in(
    memory_db: &Path,
    project_path: &str,
    file_kind: &str,
    section_title: &str,
    bullet_text: &str,
) -> Result<(), String> {
    let path = match file_kind {
        "claude" => claude_learn_md_path(project_path),
        "memory" => crate::tool_manager::claude_project_memory_file(project_path),
        other => return Err(format!("Unknown file_kind: {other}")),
    };
    if !path.exists() {
        return Err(format!("{} does not exist.", path.display()));
    }
    let content =
        std::fs::read_to_string(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let updated = crate::tool_manager::delete_applied_bullet(&content, section_title, bullet_text);
    if updated == content {
        return Ok(()); // no-op; nothing to write
    }
    // The backend's traffic learner rebuilds every `Learned:` section from
    // memory.db on its next flush, so the bullet would come back unless its
    // source row goes first. Fail before touching the file so a retry works.
    if section_title.starts_with("Learned: ") {
        forget_traffic_learner_rule(memory_db, bullet_text)
            .map_err(|err| format!("forget rule in {}: {err}", memory_db.display()))?;
    }
    crate::client_adapters::atomic_write(&path, updated.as_bytes())
        .map_err(|err| format!("write {}: {err:#}", path.display()))?;
    Ok(())
}

/// Delete the traffic_learner rows a `Learned:` bullet was rendered from
/// (the writer emits `- {content}`). A missing DB means nothing to forget.
fn forget_traffic_learner_rule(memory_db: &Path, bullet_text: &str) -> rusqlite::Result<usize> {
    if !memory_db.exists() {
        return Ok(0);
    }
    rusqlite::Connection::open(memory_db)?.execute(
        "DELETE FROM memories \
         WHERE json_extract(metadata, '$.source') = 'traffic_learner' \
           AND trim(content) = ?1",
        [bullet_text],
    )
}

fn read_applied_block(path: &std::path::Path) -> Vec<crate::models::AppliedSection> {
    match std::fs::read_to_string(path) {
        Ok(content) => crate::tool_manager::parse_headroom_learn_block(&content),
        Err(_) => Vec::new(),
    }
}

/// Shells `headroom memory export --db-path <db>` and returns raw JSON stdout.
/// Ceiling for one `headroom memory` CLI call. The activity observer runs the
/// export on a timer; an unbounded one that stalled (AV scan of the venv, a
/// locked memory db) tied up an async worker for good.
const MEMORY_CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn memory_cli_output(mut command: std::process::Command) -> Result<std::process::Output, String> {
    command.env("PYTHONNOUSERSITE", "1");
    crate::proc::output_with_timeout(command, MEMORY_CLI_TIMEOUT).map_err(|err| match err {
        crate::proc::OutputError::TimedOut => format!(
            "headroom memory command timed out after {}s",
            MEMORY_CLI_TIMEOUT.as_secs()
        ),
        crate::proc::OutputError::Spawn(err) => err.to_string(),
    })
}

fn run_memory_export(entrypoint: &Path, db_path: &Path) -> Result<String, String> {
    let mut command = crate::proc::command(entrypoint);
    command
        .arg("memory")
        .arg("export")
        .arg("--db-path")
        .arg(db_path);
    let output = memory_cli_output(command)?;
    if !output.status.success() {
        return Err(format!("headroom memory export exited {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_live_learnings(
    json: &str,
    project_path: &str,
) -> Result<Vec<crate::models::LiveLearning>, String> {
    #[derive(serde::Deserialize)]
    struct Raw {
        id: String,
        #[serde(default)]
        content: String,
        #[serde(default)]
        created_at: Option<String>,
        #[serde(default)]
        importance: Option<f64>,
        #[serde(default)]
        metadata: serde_json::Value,
        #[serde(default)]
        entity_refs: Vec<String>,
    }

    let raws: Vec<Raw> = serde_json::from_str(json.trim()).map_err(|err| err.to_string())?;
    let mut out: Vec<crate::models::LiveLearning> = Vec::new();
    for r in raws {
        let source = r
            .metadata
            .get("source")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if source != "traffic_learner" {
            continue;
        }
        if !pattern_matches_project(&r.content, &r.entity_refs, project_path) {
            continue;
        }
        let category = r
            .metadata
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let evidence_count = r
            .metadata
            .get("evidence_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        out.push(crate::models::LiveLearning {
            id: r.id,
            content: r.content,
            category,
            importance: r.importance.unwrap_or(0.5),
            evidence_count,
            created_at: r.created_at.unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(out)
}

/// True if any absolute path in `content` or `entity_refs` is under `project_path`.
fn pattern_matches_project(content: &str, entity_refs: &[String], project_path: &str) -> bool {
    let root = project_path.trim_end_matches(['/', '\\']);
    if root.is_empty() {
        return false;
    }
    // Windows project paths use '\'; build the child-path needle with the
    // separator the path itself uses.
    let sep = if root.contains('\\') { '\\' } else { '/' };
    let needle_slash = format!("{root}{sep}");
    if content.contains(root) {
        // Guard against /x/ab matching /x/a — require either exact or followed by /
        if content.contains(&needle_slash)
            || content.contains(&format!("{root}\""))
            || content.contains(&format!("{root}`"))
        {
            return true;
        }
    }
    for r in entity_refs {
        if r == root || r.starts_with(&needle_slash) {
            return true;
        }
    }
    false
}

#[tauri::command]
async fn start_headroom_learn(
    app: AppHandle,
    agent: String,
    project_path: Option<String>,
) -> Result<(), String> {
    let agent = LearnAgent::parse(&agent)?;
    if matches!(agent, LearnAgent::Claude) && project_path.is_none() {
        return Err("A project path is required for Claude Headroom Learn.".into());
    }
    // Uncached: smoke-tests both CLIs and may `$SHELL -ilc` probe for each
    // missing one, seconds that belong on the blocking pool.
    let prereq = tauri::async_runtime::spawn_blocking(detect_headroom_learn_prereq_status)
        .await
        .map_err(|err| err.to_string())?;
    check_headroom_learn_prereqs(
        agent,
        crate::state::headroom_learn_platform_message().as_deref(),
        &prereq,
    )?;

    // Codex isn't project-organized, so its run-status is keyed on a stable id.
    let run_key = match agent {
        LearnAgent::Claude => project_path.clone().unwrap_or_default(),
        LearnAgent::Codex => "codex".to_string(),
        LearnAgent::Opencode => "opencode".to_string(),
        LearnAgent::Grok => "grok".to_string(),
    };
    {
        let state: tauri::State<'_, AppState> = app.state();
        state.begin_headroom_learn_run(&run_key, matches!(agent, LearnAgent::Claude))?;
    }

    let app_handle = app.clone();
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app_handle.state();
        let run = execute_headroom_learn_run(&state, agent, project_path.as_deref());
        state.complete_headroom_learn_run(run.success, run.summary, run.error, run.output_tail);
    });

    Ok(())
}

#[tauri::command]
fn show_dashboard_window(app: AppHandle) -> Result<(), String> {
    if !onboarding_complete(&app) {
        show_launcher_window(&app).map_err(|err| err.to_string())?;
        return Err("Complete onboarding before opening the tray dashboard.".into());
    }

    ensure_runtime_ready_for_tray(&app);
    hide_launcher_window(&app).map_err(|err| err.to_string())?;
    show_main_window(&app, None, false).map_err(|err| err.to_string())
}

#[tauri::command]
async fn open_headroom_dashboard() -> Result<(), String> {
    open_external_link_impl(HEADROOM_DASHBOARD_URL)
        .map_err(|err| format!("Failed to open Headroom dashboard: {err}"))
}

fn open_external_link_impl(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:"))
    {
        return Err("Only http, https, and mailto links are supported.".into());
    }

    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = crate::proc::command("open");
        command.arg(trimmed);
        command
    };

    // Every opener gets its turn: one that exists but cannot run (RUST-N4:
    // kde-open5 EACCES) used to end the search before wslview or the rest.
    #[cfg(target_os = "linux")]
    {
        let mut last_error = None;
        for opener in ["xdg-open", "gio", "kde-open5", "wslview"] {
            let mut command = crate::proc::command(opener);
            if opener == "gio" {
                command.args(["open", trimmed]);
            } else {
                command.arg(trimmed);
            }
            match command.status() {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => last_error = Some(format!("{opener} exited with {status}")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => last_error = Some(format!("{opener}: {err}")),
            }
        }
        return Err(match last_error {
            Some(err) => format!("Could not open the link ({err})."),
            None => {
                "No URL opener found. Install xdg-utils (provides xdg-open) to open links.".into()
            }
        });
    }

    // Never route this through `cmd /C start`: cmd re-parses its command line,
    // so `&`, `|`, `^`, and `%VAR%` inside an otherwise valid URL are live
    // shell syntax (`https://x/?a=1&calc` runs calc), and legitimate query
    // strings break the same way. ShellExecuteW gets the URL as one opaque
    // argument.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let url_wide = std::ffi::OsStr::new(trimmed)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>();
        let operation = "open"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                url_wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // Values above 32 are success per the ShellExecuteW contract.
        if result as isize > 32 {
            return Ok(());
        }
        return Err(format!(
            "ShellExecuteW failed to open the link (code {}).",
            result as isize
        ));
    }

    #[cfg(target_os = "macos")]
    {
        let status = command
            .status()
            .map_err(|err| format!("Could not launch external link: {err}"))?;

        if status.success() {
            Ok(())
        } else {
            Err(format!("External link opener exited with {status}."))
        }
    }
}

#[tauri::command]
async fn open_external_link(url: String) -> Result<(), String> {
    open_external_link_impl(&url)
}

#[tauri::command]
async fn submit_contact_request(
    url: String,
    email: String,
    message: Option<String>,
) -> Result<(), String> {
    let trimmed = email.trim();
    if trimmed.is_empty() || !trimmed.contains('@') {
        return Err("Enter a valid email address.".to_string());
    }

    let target = validate_contact_request_url(&url)
        .ok_or_else(|| "Could not reach the contact form.".to_string())?;

    // proxy-ok: contact form posts to extraheadroom.com, not loopback
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| err.to_string())?;
    let message_owned = message
        .map(|m| m.trim().chars().take(2000).collect::<String>())
        .unwrap_or_default();
    let response = client
        .post(target)
        .form(&[
            ("contact_request[email]", trimmed),
            ("contact_request[message]", message_owned.as_str()),
        ])
        .send()
        .await
        .map_err(|err| err.to_string())?;

    // Rails answers a successful POST with a 302 to /#pricing. Redirect policy
    // is none for SSRF defense, so accept 3xx as success here. 422 and 503 are
    // the controller's explicit error renders.
    match response.status().as_u16() {
        200..=399 => Ok(()),
        422 => Err("Enter a valid email address.".to_string()),
        503 => Err("Email delivery still needs to be configured.".to_string()),
        status => Err(format!("Contact request failed with status {status}.")),
    }
}

// Scheme + host allowlist for the contact form endpoint. The URL reaches this
// Tauri command from the webview, so we must not assume it is trustworthy —
// an SSRF primitive here would let a compromised frame POST to arbitrary
// hosts, including loopback services.
fn validate_contact_request_url(raw: &str) -> Option<reqwest::Url> {
    const ALLOWED_HOSTS: &[&str] = &["extraheadroom.com", "www.extraheadroom.com"];
    let parsed = reqwest::Url::parse(raw).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    if !ALLOWED_HOSTS.contains(&host) {
        return None;
    }
    Some(parsed)
}

/// Coarse bucket for a client-setup failure, used in the Sentry fingerprint so
/// the message-based grab-bag splits by failure shape. Walks the anyhow chain
/// for the first io::Error and maps it to a stable category; permission-denied
/// and no-space are filtered out before capture, so they normally won't reach
/// this, but they stay mapped for completeness.
pub(crate) fn client_setup_error_kind(err: &anyhow::Error) -> &'static str {
    for cause in err.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::NotFound => "not_found",
                std::io::ErrorKind::AlreadyExists => "already_exists",
                std::io::ErrorKind::PermissionDenied => "permission_denied",
                _ => match io.raw_os_error() {
                    Some(28) => "no_space",
                    Some(30) => "read_only_fs",
                    _ => "io_other",
                },
            };
        }
    }
    "other"
}

/// Whether a failed client setup goes to Sentry. Each skipped cause is shown
/// to the user and no code change fixes it: permission-denied (os error 13)
/// and disk-full (ENOSPC, os error 28) are unwritable-file environment
/// issues, an unparseable settings file is the user's to fix, and the
/// port-holder refusal is the designed guard while another program holds
/// 6767, whose holder the intercept already reports once per session.
/// Reported at Error, that refusal filed 60 events in 3 minutes from one
/// Windows host on 0.9.51 (RUST-5A).
fn client_setup_failure_is_reportable(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    !msg.starts_with("Automatic setup is not supported yet")
        && !msg.contains(client_adapters::UNPARSEABLE_SETTINGS)
        && !msg.contains(client_adapters::PORT_HOLDER_REFUSAL)
        && !client_adapters::is_permission_denied(err)
        && !client_adapters::is_no_space(err)
}

fn resume_for_client_setup(state: &AppState) {
    if let Err(err) = state.resume_runtime() {
        // Local log keeps the full chain; the capture below is the Sentry
        // path (fingerprinted, and silent for a machine-policy block).
        // Bridging this warn instead grouped on a message that embeds the
        // port and the user's home path -- RUST-AD.
        log::info!("apply_client_setup: resume_runtime failed: {err:#}");
        capture_headroom_start_failure("apply_client_setup: resume_runtime failed", &err);
    }
}

#[tauri::command]
async fn apply_client_setup(
    app: AppHandle,
    client_id: String,
) -> Result<ClientSetupResult, String> {
    // Two recovery paths land on the tray-banner "Re-enable" button:
    //   1. Watchdog give-up — pauses the runtime and clears client setups.
    //   2. Pricing gate (grace expiry, weekly cap) — sets `proxy_bypass` and
    //      calls `stop_headroom()` without flipping `runtime_paused`.
    // Both leave Python stopped, so re-enable has to clear bypass and bring
    // the runtime back. Without this, env vars get rewritten but the proxy
    // stays down and Claude Code traffic flows unoptimized until the next
    // pricing poll (or, in the watchdog case, until restart).
    // On the blocking pool: resume_runtime can wait out a cold boot.
    //
    // Codex, OpenCode and Grok resume AFTER their config is written. Resumed
    // first, the gate still read them as off, re-entered FULL bypass, stopped
    // the backend again, and the watchdog restarted it into the Claude-only
    // bypass 15-30s later (B4, both platforms). Written first, the one resume
    // lands on the Claude-only bypass directly.
    let resume_after_write = client_adapters::is_gate_exempt_client(&client_id);
    let needs_resume = |state: &AppState| {
        state.runtime_is_paused()
            || state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire)
    };
    if !resume_after_write {
        run_lifecycle_command(app.clone(), move |app| {
            let state: tauri::State<'_, AppState> = app.state();
            if needs_resume(&state) {
                resume_for_client_setup(&state);
            }
            Ok(())
        })
        .await?;
    }
    let state: tauri::State<'_, AppState> = app.state();
    // On the blocking pool: verification probes the proxy over blocking HTTP.
    let id = client_id.clone();
    let blocking_app = app.clone();
    let applied = tauri::async_runtime::spawn_blocking(move || {
        let applied = client_adapters::apply_client_setup(&id);
        // Turning it off took the headroom MCP server out of Claude Code's
        // config (`disable_client_setup`); put it back. Best-effort.
        if applied.is_ok() && matches!(id.as_str(), "claude_code" | "vscode") {
            let state: tauri::State<'_, AppState> = blocking_app.state();
            if let Err(err) = state.tool_manager.restore_claude_headroom_mcp() {
                log::warn!("restoring the headroom MCP server in Claude Code failed: {err:#}");
            }
        }
        applied
    })
    .await
    .map_err(|err| err.to_string())?;
    match applied {
        Ok(mut result) => {
            if resume_after_write && needs_resume(&state) {
                // Verification probed the proxy before this resume brought it
                // up; re-probe so the funnel event doesn't record every
                // paused enable as unreachable.
                result.verification.proxy_reachable = run_lifecycle_command(app.clone(), |app| {
                    resume_for_client_setup(&app.state::<AppState>());
                    Ok(state::headroom_proxy_reachable())
                })
                .await?;
            }
            // Funnel beacon lives here (not the launcher UI) so every apply
            // path counts: launcher auto-configure, the manual client-setup
            // screen, and the dashboard connector toggle. First-write-wins
            // server-side, so post-onboarding re-applies are no-ops.
            pricing::report_funnel_step(&app, "client_setup_applied");
            // Setup returned Ok, but the post-write verification read the
            // files back and found the expected side effect missing. That's
            // the same class of bug as the MCP fallback silent-success —
            // subprocess/file-write succeeded yet the integration is not
            // actually in place. Capture to Sentry so we see it.
            // An unwritable shell profile is an expected, environmental
            // degradation (core routing still works via app-owned config), so
            // don't alert on the verification miss it causes.
            if !result.verification.verified && !result.shell_profile_unwritable {
                sentry::with_scope(
                    |scope| {
                        scope.set_extra(
                            "proxy_reachable",
                            result.verification.proxy_reachable.into(),
                        );
                        scope.set_extra("checks", json!(result.verification.checks));
                        scope.set_extra("failures", json!(result.verification.failures));
                        scope.set_extra("already_configured", result.already_configured.into());
                    },
                    || {
                        sentry::capture_message(
                            &format!(
                                "client setup for {client_id} completed but verification failed",
                            ),
                            sentry::Level::Warning,
                        );
                    },
                );
            }
            Ok(result)
        }
        Err(err) => {
            let msg = err.to_string();
            if client_setup_failure_is_reportable(&err) {
                // Split the grab-bag: a message-based fingerprint collapsed every
                // client x every failure cause into one issue, so resolving one
                // shape (e.g. the codex rename race) regressed the moment a
                // sibling shape (ENOSPC on another client) reappeared. Key on
                // client_id + a coarse error kind so real code failures separate
                // from environmental noise and each stays independently resolvable.
                let kind = client_setup_error_kind(&err);
                sentry::with_scope(
                    |scope| {
                        let fp: &[&str] = &["client_setup_failed", client_id.as_str(), kind];
                        scope.set_fingerprint(Some(fp));
                    },
                    || {
                        sentry::capture_message(
                            &format!("client setup failed for {client_id}: {err:#}"),
                            sentry::Level::Error,
                        );
                    },
                );
            }
            // Unlike the Sentry capture above, the funnel beacon has no
            // exclusions: permission-denied and disk-full are environmental,
            // but the per-OS funnel still needs them counted as "setup was
            // attempted and did not stick" (invisible on Windows otherwise).
            pricing::report_funnel_step(&app, "client_setup_failed");
            Err(msg)
        }
    }
}

/// Watchdog-driven silent self-heal (see `client_adapters::repair_client_setups`).
/// Skipped while the runtime is paused or bypassed: the pricing gate and the
/// watchdog give-up path tear client configs down on purpose, and repairing
/// behind their backs would fight the gate.
#[tauri::command]
async fn repair_client_setups(app: AppHandle) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        if state.runtime_is_paused()
            || state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Vec::new();
        }
        client_adapters::repair_client_setups()
    })
    .await
    .map_err(|err| err.to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UnroutedClient {
    client_id: String,
    name: String,
    /// Connection toggle is on (config present) yet the agent bypassed it.
    enabled: bool,
    /// Connection was re-applied just now; the agent needs a restart to pick
    /// it up. Only ever true when `enabled`.
    reapplied: bool,
    active_at: String,
    /// What the session-start guard saw from inside the agent's own process,
    /// when it names a cause the app cannot see from its own config files (a
    /// project-local override, a session env pointing elsewhere). None when
    /// the guard has not run recently or found nothing - then the generic
    /// restart advice is still the best we have.
    diagnosis: Option<String>,
    /// Every session ran in the Claude desktop app, which no restart can
    /// route, so the Home banner leaves it to the badge.
    desktop_only: bool,
}

/// Agents that ran on this machine while Headroom, up the whole time, saw
/// nothing from them: local session artifacts newer than any proxied request.
/// The hourly self-heal above cannot see this case, because the config files
/// verify fine - the agent just isn't reading them (connection switched off,
/// launched from a stale environment). An enabled connection is re-applied
/// on the spot; a disabled one is only reported, so the UI can ask before
/// turning it back on.
#[tauri::command]
async fn detect_unrouted_clients(
    app: AppHandle,
    app_started_at_ms: i64,
) -> Result<Vec<UnroutedClient>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
        let state: State<'_, AppState> = app.state();
        // Paused or bypassed: the agent going direct is the intended state.
        // A failed intercept bind is the same fact from the other end: when
        // 6767 never opened (RUST-EQ, Windows refusing the socket outright),
        // no client CAN reach us, so "active locally, no proxied request" is
        // OUR outage, not a clobbered client config. Reporting it here blames
        // the client, re-applies a setup that was never wrong, and shows the
        // user a "ran without Headroom" affordance pointing at their terminal.
        // The bind loop already reports the real cause, with the OS code.
        if unrouted_usage_expected(&state) {
            return Vec::new();
        }
        // ponytail: process-wide hourly throttle, same shape as
        // repair_client_setups; the artifact walk stats up to 20k entries.
        static LAST_SCAN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
        {
            let mut last = LAST_SCAN.get_or_init(|| Mutex::new(None)).lock().unwrap();
            if last.is_some_and(|at| at.elapsed() < Duration::from_secs(3600)) {
                return Vec::new();
            }
            *last = Some(Instant::now());
        }
        let app_started_at = UNIX_EPOCH + Duration::from_millis(app_started_at_ms.max(0) as u64);
        let now = SystemTime::now();
        let mut found = Vec::new();
        for (client_id, name, counter_key) in [
            ("codex", "ChatGPT Codex", "codex"),
            ("claude_code", "Claude Code", "claude-code"),
        ] {
            let activity = client_adapters::client_local_activity_at(client_id);
            let requests = usage_counters::requests_since_yesterday(counter_key);
            let routed_since = client_adapters::routed_since(client_id, app_started_at);
            if !client_adapters::client_ran_unrouted(activity, requests, routed_since, now) {
                continue;
            }
            // Before the re-apply: it rewrites the config these tags describe.
            let codex_diagnostics = if client_id == "codex" {
                client_adapters::codex_unrouted_diagnostics(routed_since)
            } else {
                Vec::new()
            };
            let claude_diagnostics = if client_id == "claude_code" {
                client_adapters::claude_unrouted_diagnostics(
                    routed_since.max(now - client_adapters::UNROUTED_ACTIVITY_WINDOW),
                    routed_since,
                )
            } else {
                Vec::new()
            };
            // A session on the user's own provider went where they sent it, the
            // same skip as the first-run report. Before the daily throttle, so
            // it never spends the day's one report of a real bypass. Reachable
            // since 0.9.48-rc.9: `codex doctor`'s probes counted as requests
            // and kept this check from ever firing for Codex.
            if codex_ran_on_own_provider(&codex_diagnostics) {
                continue;
            }
            // One report per client per DAY. The condition is defined over a
            // 24h window (`requests_since_yesterday`), so once it holds it
            // holds for that whole window and every rescan inside it can only
            // re-file the same fact.
            //
            // Keying on the ACTIVITY timestamp instead was the RUST-2K fix, and
            // it only covered half the shape: it silences a host whose agent is
            // IDLE, because the transcript mtime is then frozen and compares
            // equal. A host actively working outside Headroom -- which is the
            // case worth alerting on -- advances that mtime every few seconds,
            // so every hourly scan saw a "new" timestamp and reported again.
            // That is RUST-DN: 11 events from one host in a day, 23 across ten,
            // the exact churn RUST-2K was meant to end. Throttling on our own
            // report time covers both shapes with one rule.
            static LAST_REPORTED: OnceLock<
                Mutex<std::collections::HashMap<&'static str, Instant>>,
            > = OnceLock::new();
            {
                let mut reported = LAST_REPORTED.get_or_init(Default::default).lock().unwrap();
                if reported
                    .get(client_id)
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(24 * 3600))
                {
                    continue;
                }
                reported.insert(client_id, Instant::now());
            }
            let enabled = match client_id {
                "codex" => client_adapters::is_codex_enabled(),
                _ => client_adapters::is_claude_code_enabled(),
            };
            // Every session in the window ran in the Claude desktop app, which
            // routes nothing through us by design. The guard calls those
            // healthy (our settings are right, the app just ignores them), so
            // without this RUST-DN said `diagnosed=false` and told a desktop
            // user to restart a terminal they never used (user 895 cancelled
            // over five weeks of it).
            let desktop_only = client_id == "claude_code"
                && client_adapters::claude_ran_only_in_desktop_app_since(
                    routed_since.max(now - client_adapters::UNROUTED_ACTIVITY_WINDOW),
                );
            let reapplied =
                enabled && !desktop_only && client_adapters::apply_client_setup(client_id).is_ok();
            // Re-applying our own config is only a fix when our own config was
            // the problem. Ask the guard what the agent actually saw.
            let diagnosis = if desktop_only {
                Some(client_adapters::CLAUDE_DESKTOP_UNROUTED_DIAGNOSIS.to_string())
            } else {
                client_adapters::read_guard_verdict(client_id)
                    .filter(|issues| !issues.is_empty())
                    .map(|issues| issues.join("; "))
            };
            let active_at: chrono::DateTime<chrono::Utc> = activity.unwrap_or(now).into();
            log::info!(
                "unrouted client {client_id}: active locally at {active_at}, no proxied request since yesterday; enabled={enabled} reapplied={reapplied}"
            );
            // The only fleet-wide trace of an agent silently running outside
            // Headroom. Captured explicitly under a fixed fingerprint: as a
            // warn through the log bridge it grouped on the caller stack,
            // which release builds cannot symbolicate, so every build opened
            // a fresh issue for the one condition (RUST-2K, RUST-D5, RUST-D6).
            sentry::with_scope(
                |scope| {
                    scope.set_tag("flow", "unrouted_client");
                    scope.set_tag("client", client_id);
                    scope.set_tag("enabled", enabled);
                    scope.set_tag("reapplied", reapplied);
                    for (key, value) in codex_diagnostics.into_iter().chain(claude_diagnostics) {
                        scope.set_tag(key, value);
                    }
                    scope.set_extra("active_at", active_at.to_rfc3339().into());
                    // Turns a blind fleet signal into a diagnosed one: without
                    // this every event says only "ran unrouted", which is the
                    // symptom we already knew.
                    scope.set_tag("diagnosed", diagnosis.is_some());
                    if client_id == "claude_code" {
                        scope.set_tag("claude_desktop_only", desktop_only);
                    }
                    if let Some(diagnosis) = diagnosis.as_deref() {
                        scope.set_extra("guard_diagnosis", diagnosis.into());
                    }
                    scope.set_fingerprint(Some(&["unrouted_client", client_id]));
                },
                || {
                    sentry::capture_message(
                        &format!(
                            "unrouted client {client_id}: active locally, no proxied request since yesterday; enabled={enabled} reapplied={reapplied}"
                        ),
                        sentry::Level::Warning,
                    );
                },
            );
            found.push(UnroutedClient {
                client_id: client_id.into(),
                name: name.into(),
                enabled,
                reapplied,
                active_at: active_at.to_rfc3339(),
                diagnosis,
                desktop_only,
            });
        }
        found
    })
    .await
    .map_err(|err| err.to_string())
}

#[tauri::command]
async fn detect_oss_remnants() -> Result<Vec<String>, String> {
    Ok(client_adapters::detect_oss_remnants())
}

#[tauri::command]
async fn get_client_connectors(app: AppHandle) -> Result<Vec<ClientConnectorStatus>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state: State<'_, AppState> = app.state();
        client_adapters::list_client_connectors(&state.cached_clients())
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn disable_client_setup(client_id: String) -> Result<(), String> {
    // Before the disable, so the tray loop cannot see the connector gone
    // first and announce the user's own change as a disconnect.
    *LAST_USER_CONNECTOR_DISABLE.lock() = Some(std::time::Instant::now());
    client_adapters::disable_client_setup(&client_id).map_err(|err| err.to_string())?;
    // The headroom MCP server goes too (see `claude_code_connector_wanted`).
    // Here, not in the client_adapters arm: pause and quit run that arm as
    // well, and they keep the entry. Best-effort; the connector is off.
    if matches!(client_id.as_str(), "claude_code" | "vscode") {
        if let Err(err) = tool_manager::remove_headroom_from_claude_json() {
            log::warn!("removing the headroom MCP server from Claude Code failed: {err:#}");
        }
    }
    Ok(())
}

/// Frontend shape of the configured upstream. Separate from the persisted
/// struct so `launch-profile.json` keeps the snake_case of every other field
/// in it while the UI gets the camelCase it uses everywhere else. The token is
/// never in either -- only whether one is stored.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamOverrideView {
    mode: &'static str,
    base_url: String,
    has_token: bool,
    provider: String,
    model: String,
    context_window: String,
    /// The presets the dropdown offers. Shipped with the view so the labels and
    /// the values that get written can never drift apart.
    providers: Vec<ProviderPresetView>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderPresetView {
    id: &'static str,
    label: &'static str,
    base_url: &'static str,
    model: &'static str,
}

impl From<crate::state::UpstreamOverride> for UpstreamOverrideView {
    fn from(value: crate::state::UpstreamOverride) -> Self {
        use crate::state::UpstreamOverrideMode::*;
        UpstreamOverrideView {
            mode: match value.mode {
                Off => "off",
                Fallback => "fallback",
                Override => "override",
            },
            base_url: value.base_url,
            has_token: value.has_token,
            provider: value.provider,
            model: value.model,
            context_window: value.context_window,
            providers: client_adapters::PROVIDER_PRESETS
                .iter()
                .map(|preset| ProviderPresetView {
                    id: preset.id,
                    label: preset.label,
                    base_url: preset.base_url,
                    model: preset.model,
                })
                .collect(),
        }
    }
}

#[tauri::command]
async fn get_upstream_override(app: AppHandle) -> UpstreamOverrideView {
    let state: tauri::State<'_, AppState> = app.state();
    state.upstream_override().into()
}

/// Save the configured upstream and restart the proxy onto it.
///
/// `token`: `None` leaves the stored one alone (the field renders as "set" and
/// is only sent when the user types a new one), `Some("")` clears it, anything
/// else replaces it.
///
/// `provider` is a preset id from `client_adapters::PROVIDER_PRESETS`, and when
/// set it supplies the URL, the model ids and the context window -- the user
/// only brings a token. Empty means the endpoint was entered by hand, in which
/// case `model` and `context_window` are optional: empty means "do not write
/// that key", which leaves a provider that maps Claude model ids itself alone.
#[tauri::command]
async fn save_upstream_override(
    app: AppHandle,
    mode: String,
    base_url: String,
    token: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    context_window: Option<String>,
) -> Result<UpstreamOverrideView, String> {
    use crate::state::{UpstreamOverride, UpstreamOverrideMode};

    let mode = match mode.as_str() {
        "off" => UpstreamOverrideMode::Off,
        "fallback" => UpstreamOverrideMode::Fallback,
        "override" => UpstreamOverrideMode::Override,
        other => return Err(format!("unknown upstream mode: {other}")),
    };

    let provider = provider.unwrap_or_default().trim().to_string();
    let preset = match provider.as_str() {
        "" => None,
        id => Some(
            client_adapters::provider_preset(id)
                .ok_or_else(|| format!("unknown provider: {id}"))?,
        ),
    };

    // Off keeps neither URL nor token: a cleared override must not leave a
    // provider credential behind in the client config for the next launch.
    let base_url = if mode == UpstreamOverrideMode::Off {
        String::new()
    } else {
        match preset {
            Some(preset) => preset.base_url.to_string(),
            None => crate::state::normalize_upstream_base_url(&base_url)?,
        }
    };

    // Same rule as base_url and the token: Off keeps nothing, so a stale model
    // id cannot outlive the endpoint that served it.
    let configured = mode != UpstreamOverrideMode::Off;
    let (model, small_model, context_window) = match (configured, preset) {
        (false, _) => (String::new(), String::new(), String::new()),
        (true, Some(preset)) => (
            preset.model.to_string(),
            preset.small_model.to_string(),
            preset.context_window.to_string(),
        ),
        (true, None) => {
            // A hand-entered endpoint gets the one model id the user gave us in
            // every slot, cheap tier included: we have no way to know which
            // smaller model it serves.
            let model = model.unwrap_or_default().trim().to_string();
            let window = context_window.unwrap_or_default().trim().to_string();
            (model.clone(), model, window)
        }
    };

    let mut next = UpstreamOverride {
        mode,
        base_url,
        has_token: false,
        provider: if configured { provider } else { String::new() },
        model,
        small_model,
        context_window,
        replaced_env: Default::default(),
    };
    let state: tauri::State<'_, AppState> = app.state();
    apply_upstream_save(&state, &mut next, token.as_deref())?;
    state.set_upstream_override(next.clone());

    // ANTHROPIC_TARGET_API_URL is read at boot, so the running proxy is still
    // pointed at the old upstream until it is replaced. Same hard restart the
    // paused-banner button uses: stop_headroom kills the group so a wedged
    // process cannot survive the change.
    if !keeps_user_pause(&state) {
        let resumed = run_lifecycle_command(app.clone(), |app| {
            let state: tauri::State<'_, AppState> = app.state();
            state.stop_headroom();
            state.set_runtime_auto_paused(false);
            state.resume_runtime().map_err(|err| err.to_string())
        })
        .await;
        // Clients go back through Headroom whatever resume returned: the
        // intercept forwards direct while the backend is down, and nothing else
        // would put them back.
        std::thread::spawn(|| {
            client_adapters::restore_client_setups();
        });
        resumed?;
    }
    Ok(next.into())
}

/// Write a save into the client config and the keychain. Validates the rest
/// before either is touched, and only ever takes back out what Headroom itself
/// wrote there.
///
/// A provider is refused while the user has Headroom paused (or the clients
/// are unwired from an unidentified 6767 holder): the pause took
/// Headroom's ANTHROPIC_BASE_URL out of ~/.claude/settings.json, so its token
/// and model ids would go to Anthropic (or the user's own gateway) until
/// Resume. Off still saves, it only takes Headroom's values back out.
fn apply_upstream_save(
    state: &AppState,
    next: &mut crate::state::UpstreamOverride,
    token: Option<&str>,
) -> Result<(), String> {
    if next.mode != crate::state::UpstreamOverrideMode::Off {
        if keeps_user_pause(state) {
            return Err("Resume Headroom to change provider.".into());
        }
        // Same leak as a pause: the port-holder unwire took Headroom's
        // ANTHROPIC_BASE_URL out too, without pausing.
        if client_adapters::clients_unwired_for_port_holder() {
            return Err(client_adapters::PORT_HOLDER_REFUSAL.into());
        }
    }
    client_adapters::apply_upstream_client_config(&state.upstream_override(), next, token)
}

/// Whether an upstream save must leave the runtime alone: the user paused
/// Headroom on purpose, and the saved upstream is read at the next boot, which
/// Resume does. An auto-pause (a crashed proxy) is not the user's and restarts.
fn keeps_user_pause(state: &AppState) -> bool {
    state.runtime_is_paused() && !state.runtime_is_auto_paused()
}

#[tauri::command]
async fn clear_client_setups() -> Result<(), String> {
    client_adapters::clear_client_setups().map_err(|err| err.to_string())
}

/// Lifecycle commands run their stop/start on the blocking pool: stop waits up
/// to seconds on the child and the process sweep, and a start can wait out a
/// cold boot (minutes), which parked an async-runtime worker for that long.
/// On a 2-core machine two clicks starved every other async command.
async fn run_lifecycle_command<T: Send + 'static>(
    app: AppHandle,
    body: impl FnOnce(AppHandle) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || body(app))
        .await
        .map_err(|err| err.to_string())?
}

#[tauri::command]
async fn pause_headroom(app: AppHandle) -> Result<(), String> {
    run_lifecycle_command(app, pause_headroom_blocking).await
}

fn pause_headroom_blocking(app: AppHandle) -> Result<(), String> {
    let state: tauri::State<'_, AppState> = app.state();
    state.set_runtime_paused(true);
    // A deliberate user pause is not an auto-pause; clear the flag so the
    // self-heal loop doesn't fight the user by auto-resuming.
    state.set_runtime_auto_paused(false);
    state.stop_headroom();
    // Users grandfathered in before `setup_wizard_complete` existed satisfy the
    // onboarding gate only via "launch_count > 1 && a client is configured".
    // The clear below empties configured_clients, which flipped that gate false
    // and sent the next tray click into the launcher instead of the dashboard.
    // Freeze the answer we already have before clearing.
    if state.setup_wizard_satisfied() {
        state.mark_setup_wizard_complete();
    }
    client_adapters::clear_client_setups().map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
async fn start_headroom(app: AppHandle) -> Result<(), String> {
    run_lifecycle_command(app, start_headroom_blocking).await
}

fn start_headroom_blocking(app: AppHandle) -> Result<(), String> {
    let state: tauri::State<'_, AppState> = app.state();
    // Restore even when the start fails: resume_runtime has already un-paused,
    // so nothing else brings back the clients the pause cleared, and the 6767
    // intercept forwards direct while the backend is down (same reasoning as
    // resume_for_client_setup).
    let resumed = state.resume_runtime();
    std::thread::spawn(client_adapters::restore_client_setups);
    resumed.map_err(|err| err.to_string())?;
    Ok(())
}

/// Hard kill + restart of the proxy, wired to the "Resume" button on the
/// paused/auto-paused banner. Unlike `start_headroom`/`resume_runtime` — which
/// no-op when the tracked child is alive-but-hung — this kills the process
/// group first (`stop_headroom` SIGKILLs the group and reaps orphans), so a
/// wedged process is actually replaced by a fresh one. This is the one-click
/// equivalent of the manual quit-and-relaunch users do today.
#[tauri::command]
async fn force_restart_headroom(app: AppHandle) -> Result<(), String> {
    run_lifecycle_command(app, force_restart_headroom_blocking).await
}

fn force_restart_headroom_blocking(app: AppHandle) -> Result<(), String> {
    let state: tauri::State<'_, AppState> = app.state();
    state.stop_headroom();
    state.set_runtime_auto_paused(false);
    // Restore whatever the start returns; see start_headroom_blocking.
    let resumed = state.resume_runtime();
    std::thread::spawn(client_adapters::restore_client_setups);
    resumed.map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
async fn hide_launcher_animated(app: AppHandle) {
    // The launcher close animation now lives in the webview/CSS layer.
    // Keep the backend hide on the straightforward window path instead of
    // mutating window geometry from a background thread.
    // Async so the hide doesn't queue behind main-thread work during startup;
    // window ops proxy to the main thread internally either way.
    if let Err(err) = hide_launcher_window(&app) {
        log::warn!("hide_launcher_animated: failed to hide launcher: {err:#}");
    }
}

/// Whether the running executable's path still resolves on disk. Mirrors the
/// `current_exe()?` + `canonicalize()?` pair that tauri-plugin-autostart does
/// at init, so we can skip the plugin instead of panicking out of startup.
fn exe_path_resolvable(exe: std::io::Result<std::path::PathBuf>) -> bool {
    exe.and_then(|path| path.canonicalize()).is_ok()
}

/// The autostart plugin is only registered when the executable path resolves
/// (see `run`), so every caller has to tolerate its absence. `app.autolaunch()`
/// panics when the plugin was skipped; this returns `None` instead.
fn autolaunch(
    app: &AppHandle,
) -> Option<tauri::State<'_, tauri_plugin_autostart::AutoLaunchManager>> {
    app.try_state::<tauri_plugin_autostart::AutoLaunchManager>()
}

/// The login item tauri-plugin-autostart writes: auto-launch names the plist
/// after the product name, `~/Library/LaunchAgents/Headroom.plist`.
#[cfg(target_os = "macos")]
fn autostart_launch_agent_path(app: &AppHandle) -> std::path::PathBuf {
    client_adapters::home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", app.package_info().name))
}

/// Marks the login LaunchAgent `ProcessType = Interactive`; returns whether it
/// rewrote the file. No file (autostart off) is a no-op, and a file that does
/// not parse is left as it is.
///
/// auto-launch writes the plist with no ProcessType, and launchd runs such a
/// job as Standard: utility QoS, base priority 20, inherited by every process
/// it spawns and not escapable from inside. So a Headroom started at login ran
/// itself and its Python backend below every app and CLI on the Mac (31-47),
/// while a Finder or `open -n` launch runs as an app. Measured side by side on
/// a loaded M2 (2026-10-08): a Standard job's 100ms sleeps woke 140ms late at
/// p50 (Interactive: 5ms) and 2ms of CPU work took 29ms at p99 (7ms). On the
/// same host the clamped backend sat runnable at 1.6% CPU for 30-97s at a time,
/// `/readyz` and `/stats` unanswered: RUST-86, the 15s `/stats` timeouts.
/// Interactive is the class launchd gives apps, which is what Headroom is.
#[cfg(target_os = "macos")]
fn ensure_launch_agent_interactive(path: &Path) -> anyhow::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let mut agent = plist::Value::from_file(path)?;
    let dict = agent
        .as_dictionary_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a plist dictionary", path.display()))?;
    if dict.get("ProcessType").and_then(plist::Value::as_string) == Some("Interactive") {
        return Ok(false);
    }
    dict.insert("ProcessType".into(), "Interactive".into());
    let mut xml = Vec::new();
    agent.to_writer_xml(&mut xml)?;
    client_adapters::atomic_write(path, &xml)?;
    Ok(true)
}

#[cfg(target_os = "macos")]
const AUTOSTART_UNAVAILABLE: &str =
    "Autostart is unavailable: Headroom could not resolve its own application path. \
     Move Headroom to /Applications and relaunch.";

#[cfg(target_os = "macos")]
const READ_ONLY_BUNDLE_AUTOSTART_MESSAGE: &str =
    "Headroom cannot open at login while it runs from the disk image. Drag Headroom \
     to your Applications folder, open it from there, then turn this on again.";

#[cfg(not(target_os = "macos"))]
const AUTOSTART_UNAVAILABLE: &str =
    "Autostart is unavailable: Headroom could not resolve its own application path. \
     Reinstall Headroom and relaunch.";

#[tauri::command]
async fn get_autostart_enabled(app: AppHandle) -> Result<bool, String> {
    let Some(manager) = autolaunch(&app) else {
        return Ok(false);
    };
    manager.is_enabled().map_err(|err| err.to_string())
}

#[tauri::command]
async fn set_autostart_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = autolaunch(&app).ok_or(AUTOSTART_UNAVAILABLE)?;
    // Run off the DMG (straight from the mount, or App-Translocated), the login
    // item would name a path that is gone after the next reboot, and it would
    // still read as enabled once the user moves Headroom to Applications.
    // Onboarding turns this on by default, so that cohort hits it first.
    #[cfg(target_os = "macos")]
    if enabled && bundle_is_read_only() {
        return Err(READ_ONLY_BUNDLE_AUTOSTART_MESSAGE.to_string());
    }
    if enabled {
        manager.enable().map_err(|err| err.to_string())?;
        #[cfg(target_os = "macos")]
        if let Err(err) = ensure_launch_agent_interactive(&autostart_launch_agent_path(&app)) {
            log::warn!("autostart: marking the LaunchAgent Interactive failed: {err:#}");
        }
    } else {
        manager.disable().map_err(|err| err.to_string())?;
    }
    manager.is_enabled().map_err(|err| err.to_string())
}

#[tauri::command]
async fn set_rtk_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let state: tauri::State<'_, AppState> = app.state();
    client_adapters::set_rtk_enabled(
        enabled,
        &state.tool_manager.rtk_entrypoint(),
        &state.tool_manager.managed_python(),
    )
    .map_err(|err| err.to_string())?;
    state.invalidate_runtime_status_cache();
    Ok(!client_adapters::is_rtk_disabled())
}

#[tauri::command]
fn get_usage_data_enabled() -> bool {
    !client_adapters::is_usage_data_disabled()
}

/// Settings > Usage analytics and crash reports. Takes effect at once: every
/// sender checks `analytics::sharing_enabled` before it sends.
#[tauri::command]
fn set_usage_data_enabled(enabled: bool) -> Result<bool, String> {
    client_adapters::set_usage_data_enabled(enabled).map_err(|err| err.to_string())?;
    analytics::set_sharing_enabled(enabled);
    Ok(!client_adapters::is_usage_data_disabled())
}

#[tauri::command]
fn get_claude_statusline_enabled() -> bool {
    !client_adapters::is_statusline_disabled()
}

#[tauri::command]
fn get_vscode_wrapper_enabled() -> bool {
    client_adapters::is_vscode_wrapper_enabled()
}

#[tauri::command]
fn set_vscode_wrapper_enabled(enabled: bool) -> Result<bool, String> {
    client_adapters::set_vscode_wrapper_enabled(enabled).map_err(|err| err.to_string())?;
    Ok(client_adapters::is_vscode_wrapper_enabled())
}

/// Toggle the per-conversation savings line under Claude Code's prompt. Takes
/// effect on Claude Code's next statusline render; no proxy restart needed.
#[tauri::command]
async fn set_claude_statusline_enabled(enabled: bool) -> Result<bool, String> {
    client_adapters::set_statusline_enabled(enabled).map_err(|err| err.to_string())?;
    Ok(!client_adapters::is_statusline_disabled())
}

#[tauri::command]
fn get_auto_learn_enabled() -> bool {
    !client_adapters::is_auto_learn_disabled()
}

/// Toggle passive traffic learning. The flag is only read when the proxy is
/// spawned, so restart it here to make the change take effect immediately.
/// Manual Learn scans are unaffected either way.
#[tauri::command]
async fn set_auto_learn_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    run_lifecycle_command(app, move |app| {
        set_auto_learn_enabled_blocking(app, enabled)
    })
    .await
}

fn set_auto_learn_enabled_blocking(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let state: tauri::State<'_, AppState> = app.state();
    client_adapters::set_auto_learn_enabled(enabled).map_err(|err| err.to_string())?;
    state.stop_headroom();
    // Paused stays paused: resume spawns the backend with the new flag.
    if !state.runtime_is_paused() {
        if let Err(err) = state.ensure_headroom_running() {
            log_headroom_start_failure(
                "set_auto_learn_enabled: proxy restart failed",
                &format!("{err:#}"),
            );
        }
    }
    state.invalidate_runtime_status_cache();
    Ok(!client_adapters::is_auto_learn_disabled())
}

type RawJson = Box<serde_json::value::RawValue>;

/// The backend keeps bodies on its newest 20 log entries (the sitecustomize
/// message_window setting), so ask for no more than that.
const TILE_BODIES_FEED_LIMIT: u32 = 20;

/// One tile request's messages before and after compression, kept as raw JSON:
/// a transcript is MBs, and the desktop only hands it to the frontend verbatim.
#[derive(Clone)]
struct RequestBodies {
    request_messages: RawJson,
    compressed_messages: Option<RawJson>,
}

/// Bodies behind the large-compression and record tiles, copied out of the
/// backend before its window drops them. Memory only, never persisted, and
/// replaced as the tiles move on. `None` means a fetch found the request
/// without bodies (aged out, or a backend restart), so it is not refetched.
static TILE_BODIES: Mutex<Vec<(String, Option<RequestBodies>)>> = Mutex::new(Vec::new());

/// Drop held bodies no tile shows anymore and return the tile ids not held yet.
fn tile_bodies_to_fetch(
    held: &mut Vec<(String, Option<RequestBodies>)>,
    mut wanted: Vec<String>,
) -> Vec<String> {
    wanted.dedup();
    held.retain(|(id, _)| wanted.contains(id));
    wanted.retain(|id| !held.iter().any(|(h, _)| h == id));
    wanted
}

/// Runs on the observer tick right after the tiles update, so a new pick is
/// copied while it is still in the backend's window. Fetches only when a tile
/// points at a request not held yet, which is rare: a tile moves only for a
/// bigger compression, a stale pick or a new record.
fn capture_tile_bodies(state: &AppState, log_full_messages: bool) {
    if !log_full_messages {
        // A runtime too old for --log-messages: hold nothing.
        TILE_BODIES.lock().clear();
        return;
    }
    let missing = tile_bodies_to_fetch(&mut TILE_BODIES.lock(), state.activity_tile_request_ids());
    if missing.is_empty() {
        return;
    }
    // A failed pull is not retried: it serializes every body in the backend's
    // window on its event loop, and one that timed out on a large transcript
    // would time out again on every tick until the request aged out.
    let found =
        fetch_request_bodies_from(&backend_data_base_url(), &missing).unwrap_or_else(|err| {
            log::debug!("tile bodies pull failed: {err}");
            missing.into_iter().map(|id| (id, None)).collect()
        });
    TILE_BODIES.lock().extend(found);
}

fn fetch_request_bodies_from(
    base_url: &str,
    ids: &[String],
) -> Result<Vec<(String, Option<RequestBodies>)>, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        request_id: Option<String>,
        #[serde(default)]
        request_messages: Option<RawJson>,
        #[serde(default)]
        compressed_messages: Option<RawJson>,
    }
    #[derive(serde::Deserialize)]
    struct Feed {
        transformations: Vec<Entry>,
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(TRANSFORMATIONS_FEED_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())?;
    // No include_messages=0: this is the one pull that wants the bodies.
    let response = client
        .get(format!(
            "{base_url}/transformations/feed?limit={TILE_BODIES_FEED_LIMIT}"
        ))
        .send()
        .map_err(|err| err.to_string())?;
    if !response.status().is_success() {
        return Err(format!("proxy returned HTTP {}", response.status()));
    }
    let mut feed: Feed = response.json().map_err(|err| err.to_string())?;
    Ok(ids
        .iter()
        .map(|id| {
            let bodies = feed
                .transformations
                .iter_mut()
                .find(|e| e.request_id.as_deref() == Some(id.as_str()))
                .and_then(|e| {
                    Some(RequestBodies {
                        request_messages: e.request_messages.take()?,
                        compressed_messages: e.compressed_messages.take(),
                    })
                });
            (id.clone(), bodies)
        })
        .collect())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CompressionDiffResponse {
    // None when the desktop holds no text for this request (see TILE_BODIES).
    request_messages: Option<RawJson>,
    compressed_messages: Option<RawJson>,
}

/// What the observer copied out for one tile request, asked for when the user
/// expands its Activity row.
#[tauri::command]
fn get_compression_diff(request_id: String) -> CompressionDiffResponse {
    let held = TILE_BODIES
        .lock()
        .iter()
        .find(|(id, _)| *id == request_id)
        .and_then(|(_, bodies)| bodies.clone());
    CompressionDiffResponse {
        request_messages: held.as_ref().map(|b| b.request_messages.clone()),
        compressed_messages: held.and_then(|b| b.compressed_messages),
    }
}

#[tauri::command]
async fn uninstall_and_quit(app: AppHandle) -> Result<Vec<String>, String> {
    // Prevent the launch-time OSS-plugin worker from mutating Claude's hook
    // cache after cleanup has restored it.
    SHUTTING_DOWN.store(true, Ordering::Release);
    // Before the cleanup, which removes the device identity it is keyed by.
    pricing::report_funnel_step_before_exit(
        "app_uninstall_requested",
        std::time::Duration::from_secs(2),
    );
    {
        let state: tauri::State<'_, AppState> = app.state();
        stop_headroom_for_exit(&state);
        // Plugin addons live in the hosts' plugin registries, outside Headroom's
        // own footprint that perform_full_cleanup() wipes, so remove them here
        // while we still have the ToolManager. Best-effort.
        for plugin_id in ["ponytail", "caveman", "chisle"] {
            if let Err(err) = state.tool_manager.uninstall_plugin(plugin_id) {
                log::warn!("uninstall: removing {plugin_id} plugin failed: {err:#}");
            }
        }

        // Same story for the other addon integrations: MarkItDown's managed
        // blocks/permission and the MCP registrations (serena, context7,
        // codebase-memory) live in the host agents' own configs. Unregister
        // via the Python helpers while the runtime and MCP ledger still
        // exist; perform_full_cleanup() strips whatever a broken runtime
        // leaves behind. All best-effort.
        let _ = client_adapters::disable_markitdown_integration(
            &state.tool_manager.markitdown_shim_path(),
        );
        if state.tool_manager.serena_installed() {
            if let Err(err) = state.tool_manager.uninstall_serena() {
                log::warn!("uninstall: removing serena failed: {err:#}");
            }
        }
        if state.tool_manager.context7_installed() {
            if let Err(err) = state.tool_manager.uninstall_context7() {
                log::warn!("uninstall: removing context7 failed: {err:#}");
            }
        }
        if state.tool_manager.codebase_memory_installed() {
            if let Err(err) = state.tool_manager.uninstall_codebase_memory() {
                log::warn!("uninstall: removing codebase-memory failed: {err:#}");
            }
        }
    }

    // Turn off the login item if it was ever enabled, so the system stops
    // listing Headroom as a background item even if the user later reinstalls.
    if let Some(manager) = autolaunch(&app) {
        let _ = manager.disable();
    }

    // The cleanup reverts every client setup itself. Left unset, the exit
    // handler's clear_client_setups ran after it and its write_setup_state
    // recreated `<app data>/config/client-setup.json` in the directory the
    // cleanup just purged.
    EXIT_CLEAR_DONE.store(true, Ordering::Release);
    let mut removed = client_adapters::perform_full_cleanup();

    // Trash the running .app bundle itself once we exit. Best-effort and
    // macOS-only; everything above only removed Headroom's on-disk footprint
    // (config, runtime, caches), not the application.
    #[cfg(target_os = "macos")]
    if let Some(bundle) = schedule_app_bundle_trash() {
        removed.push(bundle.display().to_string());
    }

    // Same on Windows, via the NSIS uninstaller.
    #[cfg(target_os = "windows")]
    if let Some(uninstaller) = schedule_windows_uninstaller() {
        removed.push(uninstaller.display().to_string());
    }

    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(std::time::Duration::from_secs(2)));
    }

    let handle = app.clone();
    // Give the frontend a moment to receive the command response before the
    // process exits, so the confirmation toast can render.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        handle.exit(0);
    });

    Ok(removed)
}

#[tauri::command]
async fn quit_headroom(app: AppHandle) {
    exit_headroom(&app);
}

/// How recently an agent must have sent a request for Quit to ask first. Long
/// enough to catch a session idle between prompts; Codex's app-server also
/// polls `/v1/models`, which counts.
const QUIT_CONFIRM_TRAFFIC_WINDOW: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// True when quitting would strand open agent sessions. Quit stops 6767 and
/// switches every client back to its provider, but a running Claude Code or
/// Codex reads its base URL only at start, so it keeps calling the dead port
/// until restarted. Pause keeps 6767 forwarding direct, so the Quit buttons
/// offer it instead. A window spectating another one's 6767 strands nothing.
fn quit_strands_sessions(state: &AppState) -> bool {
    !state.runtime_is_paused()
        && !proxy_intercept::SPECTATING_TWIN.load(Ordering::Acquire)
        && proxy_intercept::client_traffic_within(QUIT_CONFIRM_TRAFFIC_WINDOW)
}

#[tauri::command]
fn quit_needs_confirm(state: tauri::State<'_, AppState>) -> bool {
    quit_strands_sessions(&state)
}

/// When the tray's Quit last handed the confirm to the dashboard.
static TRAY_QUIT_HANDED_OFF_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Whether the tray's Quit may hand off to the dashboard's confirm again. Not
/// within a minute of the last hand-off: a dashboard that cannot show the
/// dialog (CrashFallback after a render crash, a dead webview) swallows it,
/// and the tray is then the user's only way out, so their second Quit quits.
fn tray_quit_may_hand_off(handed_off_at: Option<std::time::Instant>) -> bool {
    handed_off_at.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(60))
}

fn launched_from_autostart() -> bool {
    std::env::args().any(|arg| arg == AUTOSTART_LAUNCH_ARG)
}

/// The crash guard: a second copy of this binary that the app starts at launch
/// and that does nothing until the app is gone. Quit and pause unwire every
/// client; a crash, a force quit or a `kill -9` does not, and left Claude Code
/// and Codex pointed at a dead 127.0.0.1:6767, failing with ECONNREFUSED until
/// Headroom was opened again. The guard then unwires them the way quit does,
/// and the next launch wires them back.
///
/// It waits on its stdin, a pipe whose write end only the app holds and never
/// writes to, so the read returns once the OS closes that end, which happens
/// however the app dies. Runs before `logging::init` so a guard idling beside
/// the app never rotates the log under it; it opens the log only to report.
fn handle_crash_guard_flag() {
    if !std::env::args().any(|arg| arg == CRASH_GUARD_ARG) {
        return;
    }
    let log = logging::log_path();
    let log_start = std::fs::metadata(&log).map_or(0, |m| m.len());
    let started = std::time::Instant::now();
    let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0u8; 1]);
    let intercept_answers = || {
        let intercept =
            std::net::SocketAddr::from(([127, 0, 0, 1], proxy_intercept::INTERCEPT_PORT));
        std::net::TcpStream::connect_timeout(&intercept, std::time::Duration::from_secs(1)).is_ok()
    };
    let unwired = client_adapters::unwire_clients_after_crash(intercept_answers);
    // After a quit stop_headroom already swept, so this finds nothing; the
    // orphan rule spares a relaunched instance's backend.
    #[cfg(unix)]
    if !intercept_answers() {
        state::reap_orphaned_backend(&tool_manager::ManagedRuntime::bootstrap_root(
            &storage::app_data_dir(),
        ));
    }
    if !unwired.is_empty() {
        // RUST-KV carried nothing else, so a crash, a kill mid-quit (the
        // relauncher's force-kill, a logout deadline) and a force quit all
        // read alike. A teardown step logged after we started means the
        // app was quitting when it died.
        let last_step = log_text_since(&log, log_start)
            .as_deref()
            .and_then(last_exit_step)
            .map_or_else(|| "none".to_string(), |step| logging::scrub_home(&step));
        sentry::configure_scope(|scope| {
            scope.set_extra("app_ran_secs", started.elapsed().as_secs().into());
            scope.set_extra("last_exit_step", last_step.into());
            // Grouped by the attached stacktrace, every OS and build opened
            // its own issue for this one condition (RUST-KV/KW/MN/MP).
            scope.set_fingerprint(Some(&["crash-guard-unwired"]));
        });
        let _ = logging::init();
        // The guard read the setting at launch; the user may have changed it
        // since, in the app it has been idling beside.
        analytics::set_sharing_enabled(!client_adapters::is_usage_data_disabled());
        log::info!("crash guard: unwired {unwired:?}");
        log::warn!("crash guard: Headroom exited without quitting; unwired its clients");
        if let Some(client) = sentry::Hub::current().client() {
            client.flush(Some(std::time::Duration::from_secs(2)));
        }
    }
    std::process::exit(0);
}

/// The app log written since `from` (its length when the guard started), at
/// most the last 256 KiB. A log shorter than `from` was rotated meanwhile, so
/// all of it is new.
pub(crate) fn log_text_since(log: &Path, from: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    let from = if len < from { 0 } else { from };
    file.seek(SeekFrom::Start(from.max(len.saturating_sub(256 * 1024))))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last quit/restart step the app logged (`run_exit_teardown`'s
/// `exit: ...` markers, `restart_app`, the idle update applier).
fn last_exit_step(log: &str) -> Option<String> {
    const TARGET: &str = "headroom_desktop_lib: ";
    log.lines().rev().find_map(|line| {
        let msg = &line[line.find(TARGET)? + TARGET.len()..];
        ["exit: ", "restart_app: ", "update: idle"]
            .iter()
            .any(|marker| msg.starts_with(marker))
            .then(|| msg.chars().take(200).collect())
    })
}

/// The executable that outlives this run: an AppImage runs from a mount that
/// is torn down with the app, so anything that must find the app after it
/// exits (the crash guard, the Claude Code statusline) takes the image itself.
pub(crate) fn own_executable() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("APPIMAGE")
            .filter(|image| !image.is_empty())
            // Only our own image: a shell started from another AppImage leaks
            // its APPIMAGE/APPDIR into a .deb launch (RUST-CN), and the guard
            // would start that app. tauri-utils' current_exe makes the same check.
            .filter(
                |_| match (std::env::var_os("APPDIR"), std::env::current_exe()) {
                    (Some(dir), Ok(exe)) => !dir.is_empty() && exe.starts_with(dir),
                    _ => false,
                },
            )
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe().ok()
    }
}

/// Starts the crash guard (`handle_crash_guard_flag`). Best-effort: without
/// it a crash leaves the clients wired, as it always did.
fn spawn_crash_guard() {
    let Some(exe) = own_executable() else {
        log::warn!("crash guard: no executable path to start it from");
        return;
    };
    // RUST-M9: Windows denied this spawn (os error 5) on the first launch of a
    // freshly installed build, the scanner hold persisted writes retry through.
    match client_adapters::retry_transient_denied(|| spawn_crash_guard_process(&exe)) {
        // 0.9.49's first launches showed the hold can outlast those ~1.5s:
        // keep trying off the launch path rather than run unguarded.
        Err(err) if client_adapters::is_transient_denied(&err) => {
            std::thread::spawn(move || {
                keep_crash_guard(retry_denied_after(&CRASH_GUARD_LATE_RETRIES, err, || {
                    spawn_crash_guard_process(&exe)
                }))
            });
        }
        other => keep_crash_guard(other),
    }
}

/// About two minutes of late retries for the crash guard's spawn.
const CRASH_GUARD_LATE_RETRIES: [std::time::Duration; 6] = [
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(8),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(30),
    std::time::Duration::from_secs(60),
];

fn keep_crash_guard<P>(pipe: std::io::Result<P>) {
    match pipe {
        // Never written to and never closed: the OS closes it when we die,
        // and that is the guard's signal.
        Ok(pipe) => std::mem::forget(pipe),
        Err(err) => log::warn!("crash guard: failed to start: {err}"),
    }
}

/// Retries `op` after each delay while it keeps failing with a transient
/// denial (`client_adapters::is_transient_denied`), starting from `err`.
fn retry_denied_after<T>(
    delays: &[std::time::Duration],
    err: std::io::Error,
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut result = Err(err);
    for delay in delays {
        match &result {
            Err(err) if client_adapters::is_transient_denied(err) => std::thread::sleep(*delay),
            _ => break,
        }
        result = op();
    }
    result
}

/// Detached like the relauncher (`spawn_detached`), which a quitting macOS app
/// otherwise takes down with it. The pipe reaches the guard as fd 3 first: a
/// shell without job control points a background job's stdin at /dev/null,
/// whose immediate EOF would read as a crash at every launch.
#[cfg(unix)]
fn spawn_crash_guard_process(exe: &Path) -> std::io::Result<std::process::ChildStdin> {
    use std::os::unix::process::CommandExt;
    let script = format!(
        "exec 3<&0; {}",
        detached_script(&format!("exec \"$0\" {CRASH_GUARD_ARG} 0<&3 3<&-"))
    );
    let mut shell = crate::proc::command("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg(exe)
        .stdin(std::process::Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pipe = shell.stdin.take();
    // The shell only backgrounds the guard and exits at once; reap it.
    let _ = shell.wait();
    pipe.ok_or_else(|| std::io::Error::other("no stdin pipe"))
}

/// A Windows child outlives its parent unless a job ties them together, and
/// the app is in none (`winproc` puts only the backend in its job).
#[cfg(windows)]
fn spawn_crash_guard_process(exe: &Path) -> std::io::Result<std::process::ChildStdin> {
    let mut guard = crate::proc::command(exe)
        .arg(CRASH_GUARD_ARG)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    guard
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("no stdin pipe"))
}

/// Handle `--uninstall` and exit; return normally otherwise.
///
/// Exists for package managers that delete the app themselves and so cannot
/// rely on the app being alive to clean up after itself: a Homebrew cask calls
/// this from its `uninstall script:` stanza, and the NSIS uninstaller calls it
/// from `NSIS_HOOK_PREUNINSTALL`, both *before* the binary is removed.
///
/// Scope differs by platform because the packagers do:
/// - macOS/Linux: revert our edits to *other* tools (agent configs, shell rc
///   blocks, hooks, MCP registrations, keychain, backup files) and leave
///   Headroom's own data alone. A cask's `uninstall` must not destroy user
///   data, that is what `zap` is for.
/// - Windows: full cleanup, data included. There is no `zap` counterpart, the
///   NSIS uninstaller is the only uninstall a user gets, and everything it
///   cannot reach itself (the multi-GB managed runtime, model caches,
///   ~\.headroom) would otherwise survive and be inherited by a reinstall.
///   The installer's own uninstall-before-upgrade step does not call it (see
///   installer/hooks.nsh), so a manual upgrade keeps the user's data.
///
/// Quitting a *running* instance already reverts the routing layer via
/// `clear_client_setups`, so this mainly covers the case where the app was
/// force-killed or never launched, plus the pieces quitting does not touch.
fn handle_uninstall_flag() {
    if !std::env::args().any(|arg| arg == UNINSTALL_LAUNCH_ARG) {
        return;
    }

    #[cfg(target_os = "windows")]
    let removed = client_adapters::perform_full_cleanup();
    #[cfg(not(target_os = "windows"))]
    let removed = client_adapters::revert_external_mutations();
    for path in &removed {
        println!("removed {path}");
    }
    println!("Headroom: reverted {} item(s).", removed.len());
    std::process::exit(0);
}

fn exit_headroom(app: &AppHandle) {
    SHUTTING_DOWN.store(true, Ordering::Release);
    {
        let state: tauri::State<'_, AppState> = app.state();
        stop_headroom_for_exit(&state);
        // Mark the quit-time clear as done so the RunEvent::Exit handler skips
        // its redundant clear_client_setups(). A second call would wipe the
        // remembered_clients snapshot we just saved (configured_clients is now
        // empty, so the re-save is skipped while the disable loop still removes
        // remembered entries), leaving connectors disabled on next launch.
        if !proxy_intercept::SPECTATING_TWIN.load(Ordering::Acquire)
            && !EXIT_CLEAR_DONE.swap(true, Ordering::AcqRel)
        {
            let _ = client_adapters::clear_client_setups();
        }
    }

    // Whether a trial user who stopped had quit: half of those who stop after a day or two leave no app check-in
    // after it (2026-10-26). The funnel row keys this install for that join.
    pricing::report_funnel_step_before_exit(
        "app_quit_requested",
        std::time::Duration::from_secs(2),
    );
    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(std::time::Duration::from_secs(2)));
    }
    app.exit(0);
}

/// Stops the backend at most once per process. See `EXIT_STOP_DONE`.
fn stop_headroom_for_exit(state: &AppState) {
    if !EXIT_STOP_DONE.swap(true, Ordering::AcqRel) {
        log::info!("exit: stop_headroom");
        state.stop_headroom();
    }
}

/// The teardown every exit runs: the RunEvent exit arm, and the Windows
/// updater's `on_before_exit`, which exits through `std::process::exit` and so
/// never reaches that arm. `installer_follows` is that hook: the installer
/// kills every running copy of our exe, the window serving 6767 included, so
/// a spectator must unwire like any window. A parameter, not a cleared
/// `SPECTATING_TWIN`: the bind loop re-sets that flag every 15s, and one pass
/// landing while `stop_headroom` runs left the clients on a dead 6767.
fn run_exit_teardown(state: &AppState, installer_follows: bool) {
    SHUTTING_DOWN.store(true, Ordering::Release);
    // Step markers: this teardown runs on the UI thread, so a step that blocks
    // freezes the app mid-quit and emits nothing (Sentry only receives
    // warn!/error!). The last marker in the log names the step that hung.
    stop_headroom_for_exit(state);
    // The window serving 6767 owns the clients and their Codex threads; see
    // `proxy_intercept::SPECTATING_TWIN`.
    if !installer_follows && proxy_intercept::SPECTATING_TWIN.load(Ordering::Acquire) {
        log::info!("exit: another Headroom window serves 6767; leaving the clients wired");
        return;
    }
    // Gracefully reverse every client's base-URL override (and shell blocks) on
    // quit so Claude Code / Codex fall back to talking directly to their native
    // providers while Headroom is not running, instead of pointing at a
    // now-dead proxy on 6767. The snapshot is remembered so the next launch's
    // restore_client_setups re-applies it. Guarded to run once: the exit
    // handler fires for both ExitRequested and Exit, and a second
    // clear_client_setups wipes the remembered snapshot.
    if !EXIT_CLEAR_DONE.swap(true, Ordering::AcqRel) {
        log::info!("exit: clear_client_setups");
        if let Err(err) = client_adapters::clear_client_setups() {
            log::warn!("exit: clear_client_setups failed: {err}");
        }
    }
    // Hand Codex threads back to the native provider so its history menu stays
    // whole while Headroom is not running. Cmd-Q / dock quit / signals skip
    // exit_headroom -> clear_client_setups, so this is the only retag they
    // get; the next launch re-applies the headroom tag via
    // restore_client_setups. Best-effort.
    log::info!("exit: retag_codex_threads_to_native");
    client_adapters::retag_codex_threads_to_native();
    log::info!("exit: teardown complete");
}

/// What a Linux logout, shutdown, reboot or `kill` sends (SIGTERM), plus a
/// closed launching terminal (SIGHUP) and Ctrl-C (SIGINT).
#[cfg(target_os = "linux")]
const EXIT_SIGNALS: [i32; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

/// Turns each signal into a normal quit. Their default action killed the
/// process with no RunEvent, so the exit teardown never ran and Claude Code /
/// Codex stayed routed to a dead 127.0.0.1:6767 after every reboot until
/// Headroom was opened by hand. The callback runs on the GTK main loop.
/// `Break` drops the source, which restores the default action, so the same
/// signal sent again still kills the app if the teardown hangs.
/// A signal the process inherited as ignored (`nohup` ignores SIGHUP, a
/// script's background job ignores SIGINT) stays ignored: GLib would replace
/// SIG_IGN with its own handler, so closing the terminal would quit the app and
/// unroute every client.
#[cfg(target_os = "linux")]
fn route_signals_to_exit(signals: &[i32], exit: impl Fn() + Clone + Send + 'static) {
    for &signum in signals {
        if signal_is_ignored(signum) {
            log::info!("exit: signal {signum} inherited as ignored, not routing it");
            continue;
        }
        let exit = exit.clone();
        glib::unix_signal_add(signum, move || {
            log::info!("exit: signal {signum}, quitting");
            exit();
            glib::ControlFlow::Break
        });
    }
}

#[cfg(target_os = "linux")]
fn signal_is_ignored(signum: i32) -> bool {
    // SAFETY: a null `act` only reads the current disposition into `old`.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::sigaction(signum, std::ptr::null(), &mut old) };
    read == 0 && old.sa_sigaction == libc::SIG_IGN
}

/// Tauri's build error is fatal either way, but on Windows the usual cause is a
/// missing WebView2 runtime and the old `.expect` panicked before any window
/// existed, so the user saw literally nothing (Sentry RUST-8J: 8 machines in 14
/// days, every one blocked on first run). Explain it, offer the download, then
/// panic as before so the event still reaches Sentry.
fn fatal_build_error(err: tauri::Error) -> ! {
    let message = err.to_string();
    #[cfg(target_os = "windows")]
    if is_missing_webview_runtime(&message) {
        let _ = show_webview2_dialog(concat!(
            "Headroom needs the Microsoft Edge WebView2 runtime, ",
            "which is not installed on this PC.\n\n",
            "Open the download page? Install the Evergreen Runtime, ",
            "then start Headroom again."
        ))
        .join();
    }
    panic!("error while building tauri application: {message}");
}

/// Matches `tauri_runtime::Error::WebviewRuntimeNotInstalled` by its Display
/// text, which is cheaper than taking a direct tauri-runtime dependency just to
/// name the variant.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_missing_webview_runtime(message: &str) -> bool {
    message.contains("webview runtime")
}

/// AppState::new only touches the data folder (creating it, loading state
/// from it), and its old `.expect` panicked before any window existed, so
/// the app just vanished (Sentry RUST-JA: three launches in 15s on a Windows
/// host denied access to %LOCALAPPDATA%\Headroom right after an update, fine
/// an hour later). Say why, then panic with the same message as before so the
/// event still reaches Sentry and keeps its group.
fn fatal_app_state_error(err: anyhow::Error) -> ! {
    #[cfg(target_os = "windows")]
    show_cannot_start_dialog(
        &format!(
            "Headroom could not open its data folder:\n\n{err:#}\n\n\
             If security software is blocking Headroom, allow it, then start Headroom again."
        ),
        windows_sys::Win32::UI::WindowsAndMessaging::MB_OK,
    );
    // RUST-Z3: a Mac denied ~/Library/Application Support/Headroom for 3h
    // vanished on each of 43 launches. osascript needs no app or window yet.
    #[cfg(target_os = "macos")]
    let _ = crate::proc::command("/usr/bin/osascript")
        .args(
            MACOS_CANNOT_START_ALERT
                .iter()
                .flat_map(|line| ["-e", line]),
        )
        .arg(format!(
            "Headroom could not open its data folder:\n\n{err:#}\n\n\
             Check that your Mac account can read and write this folder, then start Headroom again."
        ))
        .status();
    panic!("failed to create app state: {err:?}");
}

/// The text arrives as argv, so a path never needs AppleScript escaping.
#[cfg(target_os = "macos")]
const MACOS_CANNOT_START_ALERT: [&str; 3] = [
    "on run argv",
    "display alert \"Headroom cannot start\" message (item 1 of argv) as critical",
    "end run",
];

#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_cannot_start_alert_compiles() {
    // A syntax error would fail silently at the one moment it matters.
    let out = std::env::temp_dir().join(format!("hr-alert-{}.scpt", std::process::id()));
    let status = crate::proc::command("/usr/bin/osacompile")
        .arg("-o")
        .arg(&out)
        .args(
            MACOS_CANNOT_START_ALERT
                .iter()
                .flat_map(|line| ["-e", line]),
        )
        .status()
        .unwrap();
    let _ = std::fs::remove_file(&out);
    assert!(status.success());
}

/// On its own thread: a modal dialog pumps its thread's messages, and on the
/// event-loop thread that dispatches tao's windows, whose handler is either
/// already running (setup) or not registered yet, so tao panics "either event
/// handler is re-entrant" and the app dies once the dialog closes (Sentry
/// RUST-Q6).
#[cfg(target_os = "windows")]
fn show_webview2_dialog(text: &'static str) -> std::thread::JoinHandle<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_YESNO};

    std::thread::spawn(move || {
        if show_cannot_start_dialog(text, MB_YESNO) == IDYES {
            let _ =
                open_external_link_impl("https://developer.microsoft.com/microsoft-edge/webview2/");
        }
    })
}

/// MessageBoxW rather than a Tauri dialog: there is no webview left to render
/// one in, which is the whole problem.
#[cfg(target_os = "windows")]
fn show_cannot_start_dialog(text: &str, buttons: u32) -> i32 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_SETFOREGROUND,
    };

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let text = wide(text);
    let caption = wide("Headroom cannot start");
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            buttons | MB_ICONERROR | MB_SETFOREGROUND,
        )
    }
}

/// tauri-plugin-single-instance 2.4.1 on Windows hands a second launch off
/// only if it finds the first instance's message window. When the mutex
/// already exists but that window does not yet (launches in the same instant
/// land in the gap between the owner's CreateMutexW and CreateWindowExW), the
/// plugin falls through and the process runs as a full second instance: its
/// webview fails to create and it sits beside the real proxy as a spectator
/// (one host: six RUST-FW in one second, then three RUST-FE). The owner is the
/// only process with that window, so a process without one fell through:
/// finish the hand-off the plugin skipped. Runs after `build()`, where plugin
/// setup has already run, and before any window is created.
#[cfg(target_os = "windows")]
fn finish_single_instance_hand_off(app: &tauri::App) {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::{
        System::{DataExchange::COPYDATASTRUCT, Threading::GetCurrentProcessId},
        UI::WindowsAndMessaging::{
            FindWindowExW, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_ABORTIFHUNG,
            WM_COPYDATA,
        },
    };

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // The plugin's names and WM_COPYDATA payload, verbatim (2.4.1, no semver
    // feature): the owner's window proc parses exactly this.
    let id = &app.config().identifier;
    let class = wide(&format!("{id}-sic"));
    let name = wide(&format!("{id}-siw"));
    let me = unsafe { GetCurrentProcessId() };
    let deadline = Instant::now() + Duration::from_secs(5);
    let owner = loop {
        let mut foreign = std::ptr::null_mut();
        let mut after = std::ptr::null_mut();
        loop {
            let hwnd = unsafe {
                FindWindowExW(std::ptr::null_mut(), after, class.as_ptr(), name.as_ptr())
            };
            if hwnd.is_null() {
                break;
            }
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            if pid == me {
                return;
            }
            foreign = hwnd;
            after = hwnd;
        }
        if !foreign.is_null() {
            break foreign;
        }
        // No window anywhere: the owner has not created it yet. Past the
        // deadline, run as before rather than never starting.
        if Instant::now() >= deadline {
            log::warn!("single-instance: no hand-off window after 5s; starting anyway");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let args = std::env::args().collect::<Vec<String>>().join("|");
    let data = format!("{}|{args}\0", cwd.to_str().unwrap_or_default());
    let cds = COPYDATASTRUCT {
        dwData: 1542,
        cbData: data.len() as _,
        lpData: data.as_ptr() as _,
    };
    log::info!("single-instance: plugin fell through; handing off to the running instance");
    // A timeout, unlike the plugin's SendMessageW: a hung owner must not leave
    // an invisible process behind.
    unsafe {
        SendMessageTimeoutW(
            owner,
            WM_COPYDATA,
            0,
            &cds as *const _ as _,
            SMTO_ABORTIFHUNG,
            5_000,
            std::ptr::null_mut(),
        )
    };
    app.cleanup_before_exit();
    std::process::exit(0);
}

/// A Windows update relaunch can start this build while the old instance's
/// WebView2 browser is still shutting down in the same user data folder; the
/// windows then fail to create with 0x800700AA "The requested resource is in
/// use" (RUST-JB: three hosts, each on its first launch of a release out that
/// day), and the app runs without one while the RUST-K7 probe tells the user
/// to reinstall WebView2. That browser holds `EBWebView\lockfile` until it
/// exits, and a second launch has handed off by now, so a held lockfile is a
/// previous instance's: wait for it before `run()` creates the windows.
#[cfg(target_os = "windows")]
fn wait_for_webview_data_folder(app: &tauri::App) {
    use std::time::{Duration, Instant};
    // Tauri's default data_directory on Windows (tauri manager/webview.rs).
    let Ok(dir) = app.path().resolve(
        &app.config().identifier,
        tauri::path::BaseDirectory::LocalData,
    ) else {
        return;
    };
    let lockfile = dir.join("EBWebView").join("lockfile");
    if !webview_lockfile_held(&lockfile) {
        return;
    }
    let start = Instant::now();
    let outcome = loop {
        std::thread::sleep(Duration::from_millis(100));
        if !webview_lockfile_held(&lockfile) {
            break format!(
                "held at launch, freed after {}ms",
                start.elapsed().as_millis()
            );
        }
        if start.elapsed() >= Duration::from_secs(15) {
            let holders = crate::winproc::file_holders(&lockfile)
                .map_or_else(|| "unknown".to_string(), |holders| holders.join(", "));
            break format!("still held after 15s by {holders}");
        }
    };
    log::info!("webview data folder: {outcome}");
    // Rides on the RUST-JB event if the windows fail anyway.
    sentry::configure_scope(|scope| scope.set_extra("webview_data_folder", outcome.into()));
}

/// An exclusive open fails with a sharing violation while any process holds
/// the file; a missing lockfile is a free folder.
#[cfg(target_os = "windows")]
fn webview_lockfile_held(lockfile: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(lockfile)
        .is_err_and(|err| err.raw_os_error() == Some(32))
}

#[cfg(any(target_os = "linux", test))]
fn check_linux_display(
    display: Option<std::ffi::OsString>,
    wayland_display: Option<std::ffi::OsString>,
    mut stderr: impl std::io::Write,
) -> bool {
    // Shells can export an empty DISPLAY. Passing that through to tao with
    // no Wayland display makes GTK initialization panic on a headless host.
    if display.is_some_and(|s| !s.is_empty()) || wayland_display.is_some_and(|s| !s.is_empty()) {
        return true;
    }

    // A launch from a headless shell (RUST-MN: SSH into a cloud box) is
    // the user's setup, not a bug. Say so on the terminal and keep it out of Sentry.
    let msg =
        "Headroom requires a graphical display. Set DISPLAY or WAYLAND_DISPLAY before launching.";
    let _ = writeln!(stderr, "{msg}");
    log::info!("{msg}");
    false
}

pub fn run() {
    // The VS Code wrapper is a signed copy of this binary (claude_wrapper.rs):
    // it runs the Python wrapper and exits before anything of the app starts.
    #[cfg(windows)]
    if let Some(code) = claude_wrapper::run_as_wrapper() {
        std::process::exit(code);
    }
    // Launched through a symlink (`~/.local/bin/headroom` -> the bundle binary),
    // tauri's current_exe() refuses the path on macOS, so every update check
    // failed (RUST-KR/KS). Handing the updater an `executable_path` does not
    // help: its builder evaluates current_exe()? anyway. Re-exec the resolved
    // binary before anything starts instead. The running image is then the very
    // file tauri resolves, which the `process-relaunch-dangerous-allow-symlink-
    // macos` feature cannot promise. Falls through to the old failure if exec
    // does.
    #[cfg(target_os = "macos")]
    if let Some(real) = std::env::current_exe()
        .ok()
        .and_then(|exe| symlink_free_exe(&exe))
    {
        use std::os::unix::process::CommandExt;
        // proc::command like every spawn (check-no-console.sh); the
        // PYTHONIOENCODING it sets is what every child gets anyway.
        let _ = crate::proc::command(real)
            .args(std::env::args_os().skip(1))
            .exec();
    }

    // Before Sentry: its before_send reads this for every event.
    analytics::set_sharing_enabled(!client_adapters::is_usage_data_disabled());
    let _sentry = sentry::init((
        SENTRY_DSN.unwrap_or(""),
        sentry::ClientOptions {
            release: sentry::release_name!(),
            attach_stacktrace: true,
            before_send: Some(std::sync::Arc::new(logging::before_send)),
            ..Default::default()
        },
    ));

    logging::tag_panics_with_their_location();

    // Before the logger: the guard idles beside the app for its whole life.
    handle_crash_guard_flag();

    // Initialize the panic-safe file logger after Sentry so warn!/error!
    // records flow into Sentry too. Failure here cannot abort startup.
    let _ = logging::init();

    // Attribute every later event (including panics from threads that never
    // touched the Sentry scope) to this install. Off-thread on purpose: see
    // logging::spawn_install_id_resolver.
    logging::spawn_install_id_resolver();

    // Linux AppImage launches export PYTHONHOME pointing into the transient
    // /tmp/.mount_* squashfs (RUST-5C/RUST-1M: the managed venv's python
    // resolved its stdlib there and exited 1 before the proxy port opened,
    // bricking every start). Nothing we spawn ever wants the host's
    // PYTHONHOME; scrub it once here so every child -- proxy, health checks,
    // addons -- starts clean, instead of auditing each spawn site.
    std::env::remove_var("PYTHONHOME");

    // Must come before any Tauri/state setup: this path never shows a window and
    // never starts the proxy, it just undoes our edits to other tools and exits.
    handle_uninstall_flag();

    // Raise the open-file soft limit to the hard limit. macOS launches GUI apps
    // with RLIMIT_NOFILE soft = 256, which the intercept proxy exhausts under
    // bursty load (each proxied request holds a client + backend FD), producing
    // EMFILE on accept(). The hard limit is far higher; the kernel clamps to
    // kern.maxfilesperproc if rlim_max is RLIM_INFINITY.
    #[cfg(unix)]
    unsafe {
        let mut lim = std::mem::zeroed::<libc::rlimit>();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 && lim.rlim_cur < lim.rlim_max {
            lim.rlim_cur = lim.rlim_max;
            let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }

    #[cfg(target_os = "linux")]
    if !check_linux_display(
        std::env::var_os("DISPLAY"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::io::stderr(),
    ) {
        std::process::exit(1);
    }

    // Raw pre-upgrade snapshot of the user-state files, before AppState::new
    // can parse (and a schema change silently reset) any of them. See check 14
    // of docs/beta-smoke-test.md.
    storage::snapshot_state_on_version_change(&storage::app_data_dir(), env!("CARGO_PKG_VERSION"));

    // Did the restart that led here actually relaunch us, or did the user have
    // to open the app themselves? Only this launch can tell.
    storage::report_unfinished_restart(&storage::app_data_dir());

    let state = AppState::new().unwrap_or_else(|err| fatal_app_state_error(err));

    let mut builder =
        tauri::Builder::default().plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Second launch: focus the existing window and exit the new process.
            let _ = show_primary_window(app, true);
            // On Windows/Linux the OS answers a `headroom://` link by spawning
            // a NEW process with the URL in argv; the running instance is never
            // notified, and the new one dies here. Replay argv into the primary
            // instance's deep-link plugin so `on_open_url` fires and the magic
            // link is actually redeemed instead of just raising the launcher.
            // No cfg guard: `handle_cli_arguments` already no-ops off
            // Windows/Linux, and compiling it everywhere keeps macOS CI
            // checking the call.
            use tauri_plugin_deep_link::DeepLinkExt;
            app.deep_link().handle_cli_arguments(args.into_iter());
        }));

    // tauri-plugin-autostart canonicalizes current_exe() while initializing and
    // fails with ENOENT when the bundle path no longer resolves - the .app was
    // moved, replaced mid-launch, or sits on an unmounted volume. Builder::build
    // turns any plugin init failure into a panic, so that bricked startup
    // entirely (RUST-6Q). Autostart is optional; launching is not. Every
    // `autolaunch()` caller handles the plugin being absent.
    if exe_path_resolvable(std::env::current_exe()) {
        builder = builder.plugin(
            tauri_plugin_autostart::Builder::new()
                .args([AUTOSTART_LAUNCH_ARG])
                .build(),
        );
    } else {
        log::warn!(
            "autostart plugin skipped: current_exe() does not resolve (bundle moved or replaced); \
             launching without login-item support"
        );
    }

    let builder = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_deep_link::init());

    #[allow(unused_mut)]
    let mut context = tauri::generate_context!();
    // Without the runtime, Tauri answers each config window it cannot create
    // with a modal dialog of its own, inside the event handler (RUST-Q6, see
    // show_webview2_dialog), and the app then ran windowless anyway. Say it
    // once ourselves and keep running without them, so configured clients
    // keep their proxy.
    #[cfg(target_os = "windows")]
    if tauri::webview_version().is_err() {
        for window in &mut context.config_mut().app.windows {
            window.create = false;
        }
        show_webview2_dialog(concat!(
            "Headroom needs the Microsoft Edge WebView2 runtime, ",
            "which is not installed on this PC.\n\n",
            "Open the download page? Install the Evergreen Runtime, ",
            "then quit Headroom from its tray icon and start it again."
        ));
    }

    let app = builder
        .setup(move |app| {
            // A previous bootstrap attempt that never reached a verdict: the
            // app was quit, crashed, or killed mid-install, so neither
            // bootstrap_completed nor the error branch ever ran. Production
            // funnel data (2026-08-26) shows these silent deaths outnumber
            // classified failures ~4:1; this is the only signal they leave.
            //
            // Taken here, not before the builder: single-instance exits a
            // second launch from its plugin setup, which runs before this
            // closure. A second process on Windows/Linux (a shortcut clicked
            // during a slow install, any headroom:// link) used to take the
            // running install's marker first and file a false abandon.
            let state: tauri::State<'_, AppState> = app.state();
            if let Some(abandoned) = state.tool_manager.take_abandoned_bootstrap() {
                // The tail of the previous run's app log usually holds the last
                // thing the install did before dying. Same 12KB cap as
                // capture_upgrade_failure: Sentry drops extras past ~16KB.
                // Connection-pool debug lines are dropped first so the budget
                // goes to the install rather than to health polling (RUST-9Y).
                let log_tail = std::fs::read_to_string(logging::log_path())
                    .ok()
                    .map(|s| {
                        tail_bytes_for_sentry(&strip_connection_noise(&s), SENTRY_EXTRA_TAIL_BYTES)
                    })
                    .unwrap_or_else(|| "app log unreadable".into());
                sentry::with_scope(
                    |scope| {
                        let fp = ["bootstrap_abandoned", abandoned.step.as_str()];
                        scope.set_fingerprint(Some(fp.as_slice()));
                        scope.set_tag("abandoned_step", &abandoned.step);
                        scope.set_extra("percent", u64::from(abandoned.percent).into());
                        scope.set_extra("app_log_tail", log_tail.into());
                        // File it under the build that died, not this one.
                        if !abandoned.version.is_empty() {
                            let release =
                                format!("{}@{}", env!("CARGO_PKG_NAME"), abandoned.version);
                            scope.add_event_processor(move |mut event| {
                                event.release = Some(release.clone().into());
                                Some(event)
                            });
                        }
                    },
                    || {
                        sentry::capture_message(
                            &format!(
                                "bootstrap_abandoned (died at \"{}\" {}%)",
                                abandoned.step, abandoned.percent
                            ),
                            sentry::Level::Warning,
                        );
                    },
                );
                // Funnel mirror of the capture, so the server-side stall query
                // can tell "died mid-install but came back" from "gone for
                // good". Unknown step names are ignored by servers that
                // predate this one.
                pricing::report_funnel_step(app.handle(), "bootstrap_abandoned");
            }
            // A WebView2 runtime that is registered but broken passes Tauri's
            // "installed" check, then fails to create the config windows, and
            // Tauri only logs that: the app ran with a tray icon and no window
            // at all (Sentry RUST-K7, HRESULT 0x80070002 file not found). A
            // getter is the probe: it errors on a window the runtime never
            // created. Keep running afterwards so configured clients keep
            // their proxy.
            #[cfg(target_os = "windows")]
            if app
                .get_webview_window("main")
                .is_some_and(|window| window.is_visible().is_err())
            {
                show_webview2_dialog(concat!(
                    "Headroom could not open its window because the Microsoft ",
                    "Edge WebView2 runtime on this PC failed to start.\n\n",
                    "Open the download page? Reinstall the Evergreen Runtime, ",
                    "then quit Headroom from its tray icon and start it again."
                ));
            }
            #[cfg(target_os = "macos")]
            {
                // Accessory policy makes this a menu-bar-only app (no dock icon).
                // Do NOT also call set_dock_visibility(false): it uses Carbon's
                // TransformProcessType, which Apple warns must not be mixed with
                // setActivationPolicy on the same process and intermittently
                // registers a dock icon. LSUIElement=true in Info.plist already
                // covers the packaged bundle.
                app.set_activation_policy(ActivationPolicy::Accessory);

                // The tray dropdown must open on whatever Space/desktop the
                // user is currently on. A plain NSWindow stays bound to the
                // Space it was last shown on, so with multiple desktops (or
                // "Displays have separate Spaces") show() revealed it on the
                // wrong desktop. CanJoinAllSpaces is the standard menu-bar
                // popover behavior and fixes both cases.
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.set_visible_on_all_workspaces(true);
                }
            }

            // Windows and Linux render an extra preview-build notice in the
            // callout banner that macOS never shows, and their scrollbars take
            // layout width (macOS overlays them), so the same 760x560 frame
            // clips the bottom of Home. Give those platforms the banner's
            // height back. Applied here rather than in tauri.conf.json because
            // Tauri's platform config overlay replaces the whole `windows`
            // array, which would duplicate every field just to change one.
            // The launcher needs the same treatment: it is fixed-size too, and
            // the wider system font wrapping its headline to three lines pushed
            // the install screen into `.intro-shell`'s scroll fallback.
            // The dashboard is also resizable there (issue #153), never below
            // this frame, and reopens at the size the user left it.
            #[cfg(not(target_os = "macos"))]
            {
                use tauri::LogicalSize;
                if let Some(window) = app.get_webview_window("main") {
                    let placement = load_main_window_placement();
                    let (width, height) = placement.size.unwrap_or(MAIN_WINDOW_DEFAULT_SIZE);
                    let _ = window.set_min_size(Some(LogicalSize::new(
                        MAIN_WINDOW_DEFAULT_SIZE.0,
                        MAIN_WINDOW_DEFAULT_SIZE.1,
                    )));
                    let _ = window.set_resizable(true);
                    let _ = window.set_size(LogicalSize::new(width, height));
                    *MAIN_WINDOW_PLACEMENT.lock() = placement;
                }
                if let Some(window) = app.get_webview_window("launcher") {
                    let _ = window.set_size(LogicalSize::new(
                        LAUNCHER_WINDOW_WIDTH,
                        LAUNCHER_WINDOW_HEIGHT + PREVIEW_NOTICE_EXTRA_HEIGHT,
                    ));
                    let _ = window.center();
                }
            }

            let launched_from_autostart = launched_from_autostart();
            // Login items written by older builds still lack ProcessType; this
            // takes effect at the next login (see ensure_launch_agent_interactive).
            #[cfg(target_os = "macos")]
            match ensure_launch_agent_interactive(&autostart_launch_agent_path(app.handle())) {
                Ok(true) => log::info!("autostart: LaunchAgent now runs Interactive"),
                Ok(false) => {}
                Err(err) => {
                    log::warn!("autostart: marking the LaunchAgent Interactive failed: {err:#}")
                }
            }
            // Autostart is opt-in. Users enable it explicitly from Settings or
            // the onboarding's open-at-login step, which avoids triggering macOS's "Background item added" prompt
            // on first launch.

            #[cfg(target_os = "linux")]
            route_signals_to_exit(&EXIT_SIGNALS, {
                let handle = app.handle().clone();
                move || handle.exit(0)
            });

            app.manage(TraySessionSavings(Mutex::new(TraySavingsToday::default())));
            setup_tray(app.handle())?;
            spawn_tray_runtime_icon_updater(app.handle().clone());
            spawn_tray_savings_updater(app.handle().clone());
            spawn_proxy_watchdog(app.handle().clone());
            spawn_idle_update_applier(app.handle().clone());
            spawn_activity_observer(app.handle().clone());
            spawn_claude_projects_warmer(app.handle().clone());
            wsl_probe::spawn_probe();
            let state: tauri::State<'_, AppState> = app.state();
            let app_handle = app.handle().clone();
            crate::logging::set_sentry_headroom_ai_version(
                state.tool_manager.installed_headroom_version(),
            );
            // Per install, so the trial users whose app stops checking in can
            // be split into "never relaunched at login" and "quit" (paired
            // with `app_quit_requested`).
            if launched_from_autostart {
                pricing::report_funnel_step(&app_handle, "launched_at_login");
            }

            // Absorb the open-source `headroom` Claude Code plugin. Its hooks
            // run a bare `headroom init hook ensure`, which exits 127 here
            // because the app ships no `headroom` on PATH. When the plugin is
            // present and no real CLI is visible, replace only that exact hook
            // command with `exit 0`, and its `Bash|PowerShell` matcher with
            // one no tool has (/ship refuses while any shell hook exists).
            // No global PATH changes, nothing pointing
            // at a file of ours that could later go missing, and the same
            // rewrite works on Windows, macOS, and Linux.
            // `HEADROOM_ABSORB_OSS_PLUGIN=0` opts out and restores.
            //
            // Off the setup closure: nothing downstream waits on the result,
            // and the CLI probe execs `headroom --version`. That must never sit
            // on the main thread's launch path.
            // A plugin update lands a fresh version dir with the bare command
            // back, so one pass at startup is not enough for a tray app that
            // stays up for weeks. Re-check on a slow timer; the check itself is
            // a receipt read that returns immediately for everyone we are not
            // already managing.
            const OSS_PLUGIN_RECHECK_INTERVAL: std::time::Duration =
                std::time::Duration::from_secs(300);
            std::thread::spawn(move || {
                client_adapters::absorb_oss_plugin();
                loop {
                    std::thread::sleep(OSS_PLUGIN_RECHECK_INTERVAL);
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        return;
                    }
                    if client_adapters::oss_plugin_hook_needs_absorbing() {
                        client_adapters::absorb_oss_plugin();
                    }
                }
            });
            // Wire up the bearer-triggered identity-pusher worker. The
            // intercept thread sends a signal here every time it captures a
            // bearer whose value differs from what was previously in the
            // slot; the worker calls `pricing::warm_and_push_identity`,
            // which warms the OAuth profile cache and posts the populated
            // IdentityPayload to `desktop/grace/start`. Throttled to one
            // OAuth fetch per 24 h once the identity is complete.
            //
            // Each iteration is wrapped in `catch_unwind` so a panic inside
            // the HTTP / parsing stack doesn't silently kill the worker
            // thread (which would leave bearer signals piling up in the
            // channel forever). On panic we log + report and resume the
            // recv loop on the next signal.
            // Warm the paywall-first flag cache once per launch. Fire-and-forget:
            // get_launch_flags waits on its own fetch only until one has failed
            // on this install, then serves cached-or-false.
            std::thread::Builder::new()
                .name("paywall-flag-fetch".into())
                .spawn(pricing::refresh_paywall_first_flag)
                .ok();

            let (fresh_bearer_tx, fresh_bearer_rx) = std::sync::mpsc::channel::<()>();
            let app_handle_for_pusher = app.handle().clone();
            std::thread::Builder::new()
                .name("identity-pusher".into())
                .spawn(move || {
                    while fresh_bearer_rx.recv().is_ok() {
                        // Coalesce: drain any signals that piled up while
                        // we were processing the previous one.
                        while fresh_bearer_rx.try_recv().is_ok() {}
                        let app_handle = app_handle_for_pusher.clone();
                        let result =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                                let state: tauri::State<'_, AppState> = app_handle.state();
                                pricing::warm_and_push_identity(&state);
                            }));
                        if result.is_err() {
                            log::error!(
                                "identity-pusher worker panicked during warm_and_push_identity"
                            );
                            sentry::capture_message(
                                "identity-pusher worker panicked",
                                sentry::Level::Error,
                            );
                        }
                    }
                })
                .expect("spawn identity pusher");

            // Background pricing loop. Two jobs: (1) liveness - an idle app
            // (no agent traffic) otherwise makes zero backend calls after
            // launch, so the server cannot tell "running but idle" from "quit";
            // get_pricing_status GETs desktop/account, which refreshes
            // last_active_at, and re-evaluates the server-silent / auth-silent
            // alarms. (2) The gate: the webview poll was the ONLY trigger that
            // applied a trial wall to a running app, and it stalls when the
            // hidden window naps. Skipped whenever something else fetched
            // status inside the interval, so the fleet call rate is unchanged.
            let app_handle_for_ping = app.handle().clone();
            std::thread::Builder::new()
                .name("pricing-loop".into())
                .spawn(move || loop {
                    std::thread::sleep(PRICING_LOOP_INTERVAL);
                    if pricing::status_fetched_within(PRICING_LOOP_INTERVAL) {
                        continue;
                    }
                    let app_handle = app_handle_for_ping.clone();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let state: tauri::State<'_, AppState> = app_handle.state();
                        if let Ok(status) = pricing::get_pricing_status(&state) {
                            state.apply_pricing_gates(&status);
                        }
                    }));
                    if result.is_err() {
                        log::error!("pricing loop panicked");
                    }
                })
                .expect("spawn pricing loop");

            // Start the intercept layer before anything else touches port 6767.
            proxy_intercept::spawn(
                std::sync::Arc::clone(&state.claude_bearer_token),
                std::sync::Arc::clone(&state.codex_rate_limits),
                std::sync::Arc::clone(&state.codex_plan_tier),
                std::sync::Arc::clone(&state.proxy_bypass),
                std::sync::Arc::clone(&state.claude_only_bypass),
                std::sync::Arc::clone(&state.codex_bypass),
                fresh_bearer_tx,
                std::sync::Arc::clone(&state.intercept_bind_error),
            );
            let quiet_relaunch =
                storage::take_quiet_relaunch(&storage::app_data_dir(), chrono::Utc::now());
            if state.should_present_on_launch() && !launched_from_autostart && !quiet_relaunch {
                let _ = show_primary_window(app.handle(), true);
            }
            if state.tool_manager.python_runtime_installed() {
                state.set_runtime_starting(true);
            }
            // Strip noisy traffic_learner error_recovery patterns before the
            // proxy starts re-flushing them. See memory_scrubber for context.
            std::thread::spawn(|| {
                memory_scrubber::scrub_all(&headroom_memory_db_path());
            });
            std::thread::spawn(move || {
                let state: tauri::State<'_, AppState> = app_handle.state();
                state.warm_runtime_on_launch(&app_handle);
            });
            // Before anything is wired back, so a crash from here on is covered.
            spawn_crash_guard();
            // Restore previously connected client integrations in the background.
            std::thread::spawn(|| {
                client_adapters::restore_client_setups();
                // restore_client_setups only retags Codex threads for clients in
                // `remembered_clients`, which a plain Cmd-Q / dock quit /
                // app-update restart never populates (only pause and the
                // Settings "Quit" do). The update restart into 0.9.48 is the one
                // that must move pre-0.9.48 `headroom` threads to `openai`, or
                // they drop out of the Codex history menu.
                if client_adapters::is_codex_enabled() {
                    client_adapters::retag_codex_threads_to_native();
                }
            });

            // headroom:// deep link — Polar's checkout success page redirects
            // here. Triggers an immediate pricing refresh so the gate releases
            // within seconds of payment instead of waiting for the 5s poll.
            use tauri_plugin_deep_link::DeepLinkExt;
            let deep_link_app = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                // NOTE: never call `eprintln!`/`println!` here. When macOS
                // launches the app fresh via a URL scheme, stderr is not
                // connected to a valid fd and any stdio write panics with
                // EIO. Use `log::*` (panic-safe file logger) instead.
                //
                // This callback is invoked synchronously from tao's
                // `application:openURLs:` handler, which is `extern "C"` -
                // any panic that escapes here aborts the whole process via
                // `panic_cannot_unwind`. Wrap the body in `catch_unwind` so
                // an internal failure degrades gracefully instead.
                let deep_link_app = deep_link_app.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    for url in event.urls() {
                        if url.scheme() == "headroom" {
                            handle_headroom_deep_link(&deep_link_app, &url);
                            // Only handle the first headroom:// URL in the batch.
                            break;
                        }
                    }
                }));
                if result.is_err() {
                    sentry::capture_message("deep link callback panicked", sentry::Level::Error);
                }
            });

            // Cold start on Windows/Linux: the OS passes the URL as argv and
            // the plugin parses it during its own init - before the listener
            // above existed - so the launching URL only survives in
            // `get_current()`. Always `None` on macOS, which delivers via
            // `RunEvent::Opened` after setup.
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    if url.scheme() == "headroom" {
                        handle_headroom_deep_link(&app.handle().clone(), &url);
                        break;
                    }
                }
            }
            Ok(())
        })
        .on_window_event(handle_window_event)
        .manage(state)
        .manage(PendingAppUpdate::new(None::<TauriPendingUpdate>))
        .invoke_handler(tauri::generate_handler![
            get_dashboard_state,
            get_app_update_configuration,
            check_for_app_update,
            install_app_update,
            restart_app,
            show_app_update_notification,
            show_notification,
            take_notification_action,
            install_addon,
            set_addon_enabled,
            uninstall_addon,
            prefetch_bootstrap_artifacts,
            start_bootstrap,
            get_bootstrap_progress,
            get_bootstrap_failure_report,
            get_runtime_upgrade_progress,
            retry_runtime_upgrade,
            retry_runtime_upgrade_with_rebuild,
            dismiss_runtime_upgrade_failure,
            get_runtime_status,
            get_headroom_logs,
            get_headroom_request_count,
            get_intercept_request_counts_by_agent,
            get_running_agent_process_counts,
            get_client_local_activity_ages,
            claude_desktop_installed,
            get_gated_bypass_bytes,
            install_claude_code_cli,
            open_claude_code,
            get_launch_flags,
            get_rtk_activity,
            get_tool_logs,
            get_claude_code_projects,
            get_claude_usage,
            get_claude_profile,
            get_headroom_pricing_status,
            report_funnel_step,
            take_pending_magic_link,
            request_headroom_auth_code,
            verify_headroom_auth_code,
            sign_out_headroom_account,
            activate_headroom_account,
            create_headroom_checkout_session,
            change_headroom_subscription_plan,
            reactivate_headroom_subscription,
            apply_headroom_referral_code,
            get_headroom_billing_portal_url,
            submit_headroom_cancellation_intent,
            get_activity_feed,
            mark_tip_seen,
            dismiss_tip,
            apply_tip,
            list_live_learnings,
            list_live_learnings_for_projects,
            delete_live_learning,
            list_applied_patterns,
            list_applied_patterns_for_projects,
            delete_applied_pattern,
            get_headroom_learn_status,
            get_headroom_learn_prereq_status,
            get_transformations_feed,
            start_headroom_learn,
            apply_client_setup,
            repair_client_setups,
            detect_unrouted_clients,
            detect_oss_remnants,
            get_client_connectors,
            disable_client_setup,
            clear_client_setups,
            get_upstream_override,
            save_upstream_override,
            pause_headroom,
            start_headroom,
            force_restart_headroom,
            get_debug_overrides,
            show_dashboard_window,
            open_headroom_dashboard,
            open_external_link,
            submit_contact_request,
            hide_launcher_animated,
            start_main_window_drag,
            complete_setup_wizard,
            accept_terms,
            get_autostart_enabled,
            set_autostart_enabled,
            set_rtk_enabled,
            get_auto_learn_enabled,
            set_auto_learn_enabled,
            get_compression_diff,
            get_claude_statusline_enabled,
            set_claude_statusline_enabled,
            get_vscode_wrapper_enabled,
            set_vscode_wrapper_enabled,
            get_usage_data_enabled,
            set_usage_data_enabled,
            uninstall_and_quit,
            quit_headroom,
            quit_needs_confirm,
            #[cfg(debug_assertions)]
            debug_force_proxy_bypass
        ])
        .build(context)
        .unwrap_or_else(|err| fatal_build_error(err));
    #[cfg(target_os = "windows")]
    finish_single_instance_hand_off(&app);
    #[cfg(target_os = "windows")]
    wait_for_webview_data_folder(&app);
    // A second launch has exited by now, so only the primary counts as one.
    app.state::<AppState>().record_launch();
    app.run(|app, event| {
        // macOS never spawns a second process when the user opens an
        // already-running app from Finder or a pinned Dock icon, so the
        // single-instance hand-off above never fires there; AppKit sends
        // applicationShouldHandleReopen instead. Without this arm a
        // relaunch did nothing visible while the app sat in the menu bar.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            if let Err(err) = show_primary_window(app, false) {
                log::warn!("reopen: could not show window: {err}");
            }
            return;
        }
        // Tear down the proxy on every exit path (Cmd-Q, dock quit, a Linux
        // SIGTERM/SIGHUP/SIGINT via route_signals_to_exit, or our explicit
        // quit/restart commands). Without this, the proxy outlives the
        // desktop and the next launch reuses an orphan.
        if matches!(
            event,
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
        ) {
            let state: tauri::State<'_, AppState> = app.state();
            run_exit_teardown(&state, false);
        }
    });
}

/// How many recent days of savings travel with the milestone/heartbeat post.
const SAVINGS_REPORT_DAYS: usize = 30;

/// The output-reduction percent + method the savings report should carry. Two
/// states withhold the percent and say why in the method label instead:
///
/// - `inactive`: the desktop requests the shaper, but the wheel's rollout gate
///   can block it by channel (all stable installs on the 0.37.0 wheel). A
///   blocked shaper produces no live reduction, so the ledger-recomputed figure
///   would report an "estimated" percentage for a feature that never ran.
/// - `low_coverage`: the estimate covers too thin a slice of this machine's
///   shaped traffic to describe it. The counters that prove it travel
///   separately (see `savings_report`), so the floor can be tuned on real data.
///
/// Unknown rollout state (older wheels without the block) reports as before.
/// The tile shows an addon user the estimate until the holdout is ready, but
/// that figure books the addon's savings as Headroom's, so the fleet never
/// gets it: the report stays what it was before the tile fell back to it.
fn reportable_output_reduction(
    reduction: Option<&crate::models::OutputReduction>,
) -> Option<&crate::models::OutputReduction> {
    reduction.filter(|o| o.alongside_addon.is_none() || o.method == "measured")
}

fn reported_output_reduction(
    reduction: Option<&crate::models::OutputReduction>,
    shaper_active: Option<bool>,
) -> (Option<f64>, Option<String>) {
    if shaper_active == Some(false) {
        return (None, Some("inactive".to_string()));
    }
    let Some(reduction) = reduction else {
        return (None, None);
    };
    if !reduction.publishable {
        return (None, Some("low_coverage".to_string()));
    }
    (
        Some(reduction.reduction_percent),
        Some(reduction.method.clone()),
    )
}

/// Projects the dashboard's real savings figures into the payload
/// headroom-web stores for the admin profile. Must be called on the dashboard
/// BEFORE `maybe_inject_fake_daily_savings`, or demo data reaches the server.
///
/// `None` until `/stats-history` has hydrated `savings_breakdown`. The first
/// dashboard render each session fires a report immediately, which on a cold
/// launch beats the backend; a snapshot built then would carry zero rate
/// denominators, and the server overwrites its stored snapshot
/// unconditionally, so those zeros clobber the previous good report and the
/// admin profile renders blank rates (user 1681, 2026-09-02). The milestone
/// heartbeat still posts without the snapshot; history readiness makes the
/// first complete snapshot due even if the lifetime total stays flat.
fn savings_report(dashboard: &DashboardState) -> Option<pricing::SavingsReport> {
    let breakdown = dashboard.savings_breakdown.as_ref()?;
    let output_reduction = reportable_output_reduction(dashboard.output_reduction.as_ref());
    let (output_reduction_percent, output_reduction_method) =
        reported_output_reduction(output_reduction, dashboard.output_shaper_active);
    Some(pricing::SavingsReport {
        lifetime_savings_usd: dashboard.lifetime_estimated_savings_usd,
        lifetime_tokens_saved: dashboard.lifetime_estimated_tokens_saved,
        total_input_tokens: breakdown.total_input_tokens,
        cache_read_tokens: breakdown.cache_read_tokens,
        total_input_cost_usd: breakdown.total_input_cost_usd,
        cache_savings_usd: breakdown.cache_savings_usd,
        output_reduction_percent,
        output_reduction_method,
        // Unconditional, unlike the percent: a withheld `low_coverage` figure
        // is exactly the case the server needs the denominator for.
        output_reduction_requests: output_reduction.map(|o| o.requests),
        output_reduction_coverage_percent: output_reduction.and_then(|o| o.coverage_percent),
        reread_tokens: dashboard.reread_tokens,
        reread_compressed_tokens: dashboard.reread_compressed_tokens,
        ccr_retrievals: dashboard.ccr_retrievals,
        days: recent_savings_days(&dashboard.daily_savings),
    })
}

/// The most recent `SAVINGS_REPORT_DAYS` days that saw any traffic, oldest
/// first. Empty days are skipped so a user who was away for a week still
/// reports a full window of real activity.
fn savings_day_end<Tz: chrono::TimeZone>(
    date: &str,
    timezone: &Tz,
) -> Option<chrono::DateTime<Utc>> {
    let next_day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()?
        .succ_opt()?;
    // A DST transition can skip midnight. In that case the local day ends
    // at the first valid hour of the following date.
    (0..=3).find_map(|hour| {
        timezone
            .from_local_datetime(&next_day.and_hms_opt(hour, 0, 0)?)
            .earliest()
            .map(|at| at.with_timezone(&Utc))
    })
}

fn recent_savings_days(points: &[DailySavingsPoint]) -> Vec<pricing::SavingsDay> {
    // The counters use local day keys, exact for the merged series' recent
    // (local-tracker) buckets and approximate for its older UTC rollup days —
    // same boundary caveat the server's UserDailySaving already documents.
    let counters = usage_counters::recent_days();
    let mut days: Vec<_> = points
        .iter()
        .filter(|point| point.estimated_tokens_saved > 0 || point.total_tokens_sent > 0)
        .rev()
        .take(SAVINGS_REPORT_DAYS)
        .map(|point| {
            let day_counters = counters.get(&point.date);
            pricing::SavingsDay {
                // Backend rollups are UTC-keyed: they end at UTC midnight, sent
                // explicitly because the server keeps a stored end on nil, so
                // only a value repairs a local end stamped by older builds.
                // Local-tracker buckets (new-input evidence) end at local
                // midnight; anything else stays unstated.
                day_ends_at: if point.utc_keyed {
                    savings_day_end(&point.date, &Utc)
                } else {
                    (point.new_input_tokens > 0)
                        .then(|| savings_day_end(&point.date, &chrono::Local))
                        .flatten()
                },
                date: point.date.clone(),
                savings_usd: point.estimated_savings_usd,
                output_savings_usd: point.output_savings_usd,
                tokens_saved: point.estimated_tokens_saved,
                tokens_sent: point.total_tokens_sent,
                actual_cost_usd: point.actual_cost_usd,
                cache_read_tokens: point.cache_read_tokens,
                cache_savings_usd: point.cache_savings_usd,
                cache_read_cost_usd: point.cache_read_cost_usd,
                new_input_tokens: (point.new_input_tokens > 0).then_some(point.new_input_tokens),
                output_sampled_tokens_saved: point.output_sampled_tokens_saved,
                output_baseline_tokens: point.output_baseline_tokens,
                client_requests: day_counters.map(|c| c.client_requests.clone()),
                rate_limit_429s: day_counters.map(|c| c.rate_limit_429s.clone()),
                failed_requests: day_counters.map(|c| c.failed_requests.clone()),
                failure_kinds: day_counters.map(|c| c.failure_kinds.clone()),
            }
        })
        .collect();
    days.reverse();
    days
}

fn is_prerelease_version(version: &str) -> bool {
    version.contains('-')
}

fn beta_channel_enabled_from(env: Option<&str>, sentinel_exists: bool) -> bool {
    let env_yes = matches!(
        env.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1") | Some("true") | Some("yes")
    );
    env_yes || sentinel_exists
}

fn beta_channel_enabled() -> bool {
    let env = std::env::var(BETA_CHANNEL_ENV).ok();
    let sentinel_exists = crate::storage::app_data_dir()
        .join(BETA_CHANNEL_SENTINEL)
        .exists();
    beta_channel_enabled_from(env.as_deref(), sentinel_exists)
}

fn select_updater_endpoints<'a>(
    configured_stable: Option<&'a str>,
    configured_staging: Option<&'a str>,
    prefer_staging: bool,
) -> Option<&'a str> {
    if prefer_staging {
        configured_staging.or(configured_stable)
    } else {
        configured_stable
    }
}

fn release_updater_config(
    current_version: &str,
    beta_channel_enabled: bool,
) -> Result<Option<ReleaseUpdaterConfig>, String> {
    resolve_release_updater_config(
        current_version,
        beta_channel_enabled,
        UPDATER_PUBLIC_KEY,
        UPDATER_ENDPOINTS,
        UPDATER_STAGING_ENDPOINTS,
        cfg!(debug_assertions),
    )
}

fn resolve_release_updater_config(
    current_version: &str,
    beta_channel_enabled: bool,
    configured_pubkey: Option<&str>,
    configured_stable: Option<&str>,
    configured_staging: Option<&str>,
    debug_assertions: bool,
) -> Result<Option<ReleaseUpdaterConfig>, String> {
    let configured_pubkey = configured_pubkey
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let configured_stable = configured_stable
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let configured_staging = configured_staging
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let prefer_staging = is_prerelease_version(current_version) || beta_channel_enabled;
    let configured_endpoints =
        select_updater_endpoints(configured_stable, configured_staging, prefer_staging);

    match (configured_pubkey, configured_endpoints) {
        (Some(pubkey), Some(endpoint_spec)) => {
            build_release_updater_config(pubkey, endpoint_spec).map(Some)
        }
        (Some(_), None) => Err(
            "Updater public key is configured, but HEADROOM_UPDATER_ENDPOINTS is missing."
                .to_string(),
        ),
        (None, Some(_)) => Err(
            "HEADROOM_UPDATER_ENDPOINTS is configured, but HEADROOM_UPDATER_PUBLIC_KEY is missing."
                .to_string(),
        ),
        (None, None) => {
            if debug_assertions {
                Ok(None)
            } else {
                build_release_updater_config(DEFAULT_UPDATER_PUBLIC_KEY, DEFAULT_UPDATER_ENDPOINT)
                    .map(Some)
            }
        }
    }
}

fn build_release_updater_config(
    pubkey: &str,
    endpoint_spec: &str,
) -> Result<ReleaseUpdaterConfig, String> {
    let endpoints = parse_updater_endpoint_list(endpoint_spec)?;

    if endpoints.is_empty() {
        return Err("HEADROOM_UPDATER_ENDPOINTS did not include any valid URLs.".into());
    }

    Ok(ReleaseUpdaterConfig {
        pubkey: pubkey.to_string(),
        endpoints,
    })
}

fn parse_updater_endpoint_list(raw: &str) -> Result<Vec<reqwest::Url>, String> {
    let values = if let Ok(json) = serde_json::from_str::<Vec<String>>(raw) {
        let values = json
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        if !values.is_empty() {
            values
        } else {
            Vec::new()
        }
    } else {
        raw.split([',', '\n'])
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    };

    if values.is_empty() {
        return Err(
            "HEADROOM_UPDATER_ENDPOINTS must be a JSON array or comma-separated list of HTTPS URLs."
                .into(),
        );
    }

    values
        .into_iter()
        .map(|value| {
            let url = reqwest::Url::parse(&value)
                .map_err(|err| format!("Invalid updater URL {value}: {err}"))?;
            if url.scheme() != "https" {
                return Err(format!("Updater endpoint {} must use HTTPS.", url.as_str()));
            }
            Ok(url)
        })
        .collect()
}

pub fn headroom_memory_db_path() -> std::path::PathBuf {
    crate::storage::memory_db_path(&crate::storage::app_data_dir())
}

/// Which coding agent a Headroom Learn run targets. Determines the session
/// source, the analysis backend, and which context/memory files get written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LearnAgent {
    Claude,
    Codex,
    Opencode,
    Grok,
}

impl LearnAgent {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "claude" => Ok(LearnAgent::Claude),
            "codex" => Ok(LearnAgent::Codex),
            "opencode" => Ok(LearnAgent::Opencode),
            "grok" => Ok(LearnAgent::Grok),
            other => Err(format!("Unknown Headroom Learn agent: {other}")),
        }
    }

    /// Stable Sentry tag value; inverse of `parse`.
    fn as_tag(self) -> &'static str {
        match self {
            LearnAgent::Claude => "claude",
            LearnAgent::Codex => "codex",
            LearnAgent::Opencode => "opencode",
            LearnAgent::Grok => "grok",
        }
    }
}

pub(crate) fn detect_headroom_learn_prereq_status() -> HeadroomLearnPrereqStatus {
    let claude_path = claude_cli::detect_claude_cli();
    let codex_path = client_adapters::detect_codex_cli();
    HeadroomLearnPrereqStatus {
        claude_cli_available: claude_path.is_some(),
        claude_cli_path: claude_path.map(|p| p.display().to_string()),
        codex_cli_available: codex_path.is_some(),
        codex_cli_path: codex_path.map(|p| p.display().to_string()),
        codex_logged_in: client_adapters::codex_logged_in(),
    }
}

fn check_headroom_learn_prereqs(
    agent: LearnAgent,
    platform_disabled_reason: Option<&str>,
    prereq: &HeadroomLearnPrereqStatus,
) -> Result<(), String> {
    if let Some(reason) = platform_disabled_reason {
        return Err(reason.to_string());
    }
    match agent {
        LearnAgent::Claude => {
            if !prereq.claude_cli_available {
                return Err(
                    "Install the Claude Code CLI (`claude`) to enable Headroom Learn.".into(),
                );
            }
        }
        LearnAgent::Codex => {
            if !prereq.codex_cli_available {
                return Err(
                    "Install the Codex CLI (`codex`) to enable Headroom Learn for Codex.".into(),
                );
            }
            if !prereq.codex_logged_in {
                return Err("Sign in to the Codex CLI with your ChatGPT account to enable Headroom Learn for Codex.".into());
            }
        }
        // OpenCode/Grok sessions are read directly from disk; the analysis
        // step still needs an LLM, which the desktop runs through the Claude
        // Code or Codex CLI (no API keys are available in the app env).
        LearnAgent::Opencode | LearnAgent::Grok => {
            if !(prereq.claude_cli_available
                || (prereq.codex_cli_available && prereq.codex_logged_in))
            {
                return Err(
                    "Headroom Learn analyzes sessions with the Claude Code or a signed-in Codex CLI - install one to enable it for this agent.".into(),
                );
            }
        }
    }
    Ok(())
}

/// Count entries in a `headroom memory export` JSON payload whose `created_at`
/// falls on the same local day as `now`. The export writes `created_at` as an
/// RFC3339-ish string without a timezone suffix (`2026-04-21T10:00:00`); we
/// parse those as UTC and bucket by the user's local day, like the sibling
/// reminders/learnings counters.
fn count_memories_created_today(
    json: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<usize, String> {
    let raw: Vec<serde_json::Value> =
        serde_json::from_str(json.trim()).map_err(|err| err.to_string())?;
    let today = crate::storage::user_day(now);
    Ok(raw
        .into_iter()
        .filter_map(|v| {
            v.get("created_at")
                .and_then(|c| c.as_str())
                .and_then(parse_memory_created_at)
        })
        .filter(|dt| crate::storage::user_day(*dt) == today)
        .count())
}

fn parse_memory_created_at(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    // The export omits timezone info (`2026-04-21T10:00:00`); treat as UTC.
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
            naive,
            chrono::Utc,
        ));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
            naive,
            chrono::Utc,
        ));
    }
    None
}

/// The backend's own port for the app's feed reads, like `/stats` (see
/// `state::backend_data_port`), and the intercept until that port is vetted.
/// Through the 6767 relay a traffic filter cutting the front door (AdGuard
/// for Windows on RUST-NG) failed every pull while the backend answered
/// each one, and the canary filed that as a dead feed (RUST-NH).
fn backend_data_base_url() -> String {
    let port = crate::state::backend_data_port().unwrap_or(crate::proxy_intercept::INTERCEPT_PORT);
    format!("http://127.0.0.1:{port}")
}

fn fetch_transformations_feed(limit: u32) -> Result<TransformationFeedResponse, String> {
    fetch_transformations_feed_from(&backend_data_base_url(), limit)
}

#[derive(serde::Deserialize)]
struct RawTransformationsFeedResponse {
    log_full_messages: bool,
    transformations: Vec<crate::models::TransformationFeedEvent>,
}

/// 2s was silently fatal on exactly the users whose data matters most. The feed
/// shipped every event's full message bodies (~160 KB each; now omitted via
/// `include_messages=0`), so `limit=100` measured 44 MB / 0.38s on a heavy machine
/// here -- and a machine with conversations a few times larger crosses 2s, at
/// which point the activity observer AND the zero-savings canary get nothing,
/// every tick, forever. Raising this costs the backend nothing: it serializes
/// the whole response either way, we were only throwing the result away. Half
/// the observer's 20s tick, so a slow fetch still cannot let ticks pile up.
const TRANSFORMATIONS_FEED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn fetch_transformations_feed_from(
    base_url: &str,
    limit: u32,
) -> Result<TransformationFeedResponse, String> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .tls_built_in_root_certs(false)
        .timeout(TRANSFORMATIONS_FEED_TIMEOUT)
        .build()
        .map_err(|err| err.to_string())?;
    // include_messages=0: the observer and the canary read ~400 B of numbers
    // per event; the bodies were ~44 MB per limit=100 pull, serialized on the
    // backend's event loop (RUST-86). Native since wheel 0.39.0 (#3672); a
    // wheel without it ignores the parameter and sends bodies as
    // before, which the deserializer already tolerates.
    let url = format!("{base_url}/transformations/feed?limit={limit}&include_messages=0");
    // The cause chain, not `to_string()`: reqwest's top line for a timeout,
    // a refusal and a reset alike is "error sending request for url", so the
    // canary's "timed out" check never matched and RUST-DT filed stalls as
    // "other" with nothing saying which.
    let response = client
        .get(url)
        .send()
        .map_err(|err| crate::pricing::transport_cause_chain(&err))?;
    if !response.status().is_success() {
        return Err(format!("proxy returned HTTP {}", response.status()));
    }
    let mut raw: RawTransformationsFeedResponse = response
        .json()
        .map_err(|err| crate::pricing::transport_cause_chain(&err))?;
    // One basis for every consumer (tiles, records, canary): see the method.
    for event in &mut raw.transformations {
        event.apply_new_input_basis();
    }
    Ok(TransformationFeedResponse {
        log_full_messages: raw.log_full_messages,
        transformations: raw.transformations,
        proxy_reachable: true,
    })
}

struct HeadroomLearnRunResult {
    success: bool,
    summary: String,
    error: Option<String>,
    output_tail: Vec<String>,
}

/// Detect `headroom.learn.analyzer` warnings that mean the LLM never produced
/// recommendations even though the CLI exited 0. Returns a user-facing message
/// joining all such warnings, or None if the run was clean.
fn extract_llm_failure_warnings(stderr: &str) -> Option<String> {
    const MARKER: &str = "LLM analysis failed:";
    let messages: Vec<String> = stderr
        .lines()
        .filter_map(|line| {
            line.split_once(MARKER)
                .map(|(_, rest)| format!("{} {}", MARKER, rest.trim()))
        })
        .collect();
    if messages.is_empty() {
        None
    } else {
        Some(messages.join("\n"))
    }
}

/// The scan had finished when it exited non-zero without a word on stderr
/// (RUST-ZC: something ended it with code 1 after it had printed the files it
/// wrote). The CLI prints `[WROTE]` only once every file of that project is on
/// disk. Analysis errors go to stderr, project errors to stdout (see
/// `learn_project_error`). Only the text
/// after the last project's banner counts, so a scan cut short in a later
/// project still fails.
fn learn_wrote_before_silent_exit(stdout: &str, stderr: &str) -> bool {
    stderr.trim().is_empty()
        && stdout
            .rsplit_once("\nPath: ")
            .is_some_and(|(_, last_project)| last_project.contains("\n  [WROTE] "))
}

/// The CLI skips a project on a scanner exception or a writer OSError, even
/// when it is the only project, and still exits zero. These diagnostics are
/// local only. Stop at each project's first write because the file echoed
/// after it can contain the very same lines.
fn learn_project_error(stdout: &str) -> Option<&str> {
    stdout.split("\nPath: ").skip(1).find_map(|project| {
        project
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("  [WROTE] "))
            .find(|line| {
                line.starts_with("  Skipping (could not scan sessions):")
                    || line.starts_with("  Warning: failed to write recommendations for ")
            })
            .map(str::trim)
    })
}

/// The normalized signature with only the text after the command capped. The
/// command is fixed per build, so it never splits an issue, but capping the
/// whole line let it eat the reason: a Windows CLI path left one letter of
/// Codex's verdict (RUST-R5), and Claude's `--settings` JSON left none, so
/// every Claude failure grouped into RUST-M8. Bounded, so a backtick pair in
/// the stdout fallback cannot uncap the user's text.
fn learn_failure_signature(head: &str) -> String {
    let normalized = normalize_learn_failure_signature(head);
    let command_end = normalized
        .find('`')
        .and_then(|open| {
            normalized[open + 1..]
                .find('`')
                .map(|close| open + close + 2)
        })
        .filter(|&end| end <= 400)
        .unwrap_or(0);
    let (command, reason) = normalized.split_at(command_end);
    format!("{command}{}", reason.chars().take(160).collect::<String>())
}

/// Strip the machine-specific part out of an LLM-failure signature so the same
/// failure groups as one Sentry issue across the fleet.
///
/// Upstream renders the reason as ``LLM analysis failed: `<cli> -p --output-format
/// stream-json --verbose` failed (exit N):``, where `<cli>` is the *resolved*
/// path to the agent binary on that machine. That path is different on every
/// host, and because the signature is the fingerprint, one failure class opened
/// one issue per user: RUST-A2 (`~\AppData\Roaming\npm\claude.CMD`) and
/// RUST-9Z (a bare `claude`) are the same thing seen twice. Rewriting the
/// program to its bare stem groups them while leaving every discriminator that
/// actually means something -- the flags and the exit code -- in place. (The
/// exit code stays: 1 and 3221226505/0xC0000409 really are different failures,
/// an error exit versus the CLI crashing.)
///
/// Leave reasons without a recognized command shape alone.
fn normalize_learn_failure_signature(signature: &str) -> String {
    // On the Windows shim retry Python prints the entire argv as a list,
    // without backticks. A user's path must not enter the fingerprint (which
    // is not scrubbed with the message), or crowd out the timeout itself.
    if let Some((_, argv)) = signature.split_once("Command '[") {
        if let Some((args, duration)) = argv.rsplit_once("]' timed out after ") {
            let cli = if args.contains(", 'exec'") {
                "Codex"
            } else {
                "Agent"
            };
            return format!("LLM analysis failed: {cli} command timed out after {duration}");
        }
    }
    let Some(open) = signature.find('`') else {
        return signature.to_string();
    };
    let rest = &signature[open + 1..];
    let Some(close) = rest.find('`') else {
        return signature.to_string();
    };
    let command = &rest[..close];
    // The analyzer joins argv without quotes, even under C:\Users\First Last.
    let end = command
        .rfind(" -p ")
        .max(command.rfind(" exec "))
        .or_else(|| command.find(char::is_whitespace))
        .unwrap_or(command.len());
    let (program, args) = command.split_at(end);
    let args = args.trim_start();
    // Both separators unconditionally: these strings arrive from Windows hosts
    // and are read on any platform, so `Path` (which does not treat `\` as a
    // separator off Windows) is the wrong tool.
    let stem = program.rsplit(['/', '\\']).next().unwrap_or(program);
    // Drop the executable suffix so `claude.CMD`, `claude.exe` and `claude` are
    // one program. Only the last dot, and only when it looks like an extension.
    let stem = match stem.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() && ext.chars().all(char::is_alphanumeric) => base,
        _ => stem,
    };
    let normalized_command = if args.is_empty() {
        stem.to_string()
    } else {
        format!("{stem} {args}")
    };
    format!(
        "{}`{normalized_command}`{}",
        &signature[..open],
        &rest[close + 1..]
    )
}

/// The agent whose CLI runs a learn scan's analysis, which is what every
/// failure hint must name. OpenCode and Grok sessions are read plugin-side and
/// analyzed through Claude Code when it is installed, else Codex (the prereq
/// check guarantees one of the two).
fn learn_analysis_agent(agent: LearnAgent, claude_installed: bool) -> LearnAgent {
    match agent {
        LearnAgent::Opencode | LearnAgent::Grok if claude_installed => LearnAgent::Claude,
        LearnAgent::Opencode | LearnAgent::Grok => LearnAgent::Codex,
        other => other,
    }
}

/// A learn failure's stderr up to upstream's `returned unparseable output`
/// marker. What follows it is the model's answer (RUST-B7), an analysis of the
/// user's own sessions that can quote an auth or limit line. That dump only
/// exists when the CLI exited 0, so it never holds the CLI's own verdict, and
/// the auth, limit and API classifiers must not read it.
fn learn_failure_diagnosis(stderr: &str) -> &str {
    stderr
        .split_once("returned unparseable output")
        .map_or(stderr, |(head, _)| head)
}

/// True when a `headroom learn` failure was the coding agent's CLI refusing to
/// run because nobody is signed in to it on this machine.
///
/// This is a user-environment condition, not an app bug: the analyzer shells
/// out to `claude` or `codex`, and if that CLI has no session it exits
/// non-zero with its own login prompt. RUST-B6 is the whole class -- four
/// events whose only content was `Not logged in - Please run /login`, which no
/// change on our side can resolve. It stays out of Sentry and becomes an
/// actionable message in the UI instead (see `learn_agent_auth_hint`).
fn learn_failure_is_agent_auth(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // Each needle is a full CLI phrase, not a bare word: "login" alone would
    // also match a project's own source lines echoed back in the output.
    const NEEDLES: &[&str] = &[
        "not logged in",
        "please run /login",
        "run /login",
        "please log in",
        "not authenticated",
        "authentication_error",
        "invalid api key",
        "oauth token has expired",
        "oauth session expired",
        "failed to authenticate",
        "credentials have expired",
        "session has expired",
        "please run `codex login`",
        "run `codex login`",
        "no credentials found",
        // `codex exec` with no login: `ERROR: unexpected status 401
        // Unauthorized: Missing bearer or basic authentication in header`.
        "missing bearer or basic authentication",
        // RUST-RT: `codex exec` with a revoked refresh token: `ERROR: Your
        // access token could not be refreshed. Please log out and sign in again.`
        "access token could not be refreshed",
        // RUST-T2: `codex exec` with neither a login nor OPENAI_API_KEY:
        // `Missing OpenAI API key.`
        "missing openai api key",
        // RUST-T6: OpenAI's verdict on a wrong key: `ERROR: unexpected status
        // 401 Unauthorized: Incorrect API key provided: ...`.
        "incorrect api key provided",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// The user-facing remedy for [`learn_failure_is_agent_auth`], naming the CLI
/// the run actually shelled out to. The hints take [`learn_analysis_agent`],
/// so only Claude and Codex reach them.
fn learn_agent_auth_hint(agent: LearnAgent) -> String {
    let (cli, command) = match agent {
        LearnAgent::Codex => ("Codex", "codex"),
        _ => ("Claude Code", "claude"),
    };
    format!(
        "{cli} is not signed in on this machine, so headroom learn could not run its analysis. \
         Open a terminal, run `{command}`, sign in, then start the scan again."
    )
}

/// The CLI line saying a `headroom learn` failure was the coding agent hitting
/// its plan's session/usage limit, or None when that is not the cause.
///
/// Same user-environment class as [`learn_failure_is_agent_auth`] -- nothing on
/// our side can change the outcome (RUST-BF: `You've hit your session limit
/// \u{b7} resets 9:10am (America/Chicago)`) -- but deliberately a separate
/// classifier, because the auth remedy ("run /login") is wrong advice for a
/// limit. Staying out of Sentry also sidesteps a grouping break: the reset
/// clock in the message lands in the fingerprint, so this class could never
/// group into one issue. Returns the matched line so the UI hint can echo the
/// CLI's own reset time.
fn learn_failure_agent_limit_line(text: &str) -> Option<&str> {
    // Full CLI phrases, like the auth needles: "limit" alone would match a
    // project's own source lines echoed back in the output.
    const NEEDLES: &[&str] = &[
        "hit your session limit",
        "session limit reached",
        "hit your usage limit",
        "usage limit reached",
        // RUST-EB: `You've hit your individual spend limit \u{b7} run
        // /usage-credits to raise it` -- a credit ceiling, not a session
        // window, and the organization variant words it differently again, so
        // match the two words the whole family shares. Still specific enough
        // not to hit a project's own source line echoed back.
        "spend limit",
        // RUST-EP: `You've hit your weekly limit \u{b7} resets 2am
        // (Europe/Berlin)` -- a fourth wording in three months.
        "weekly limit",
        // RUST-FV: `You're out of usage credits. Switch to another model, or
        // manage usage credits at claude.ai/settings/usage ...` -- a credit
        // ceiling worded without "limit" at all.
        "out of usage credits",
        // RUST-M8: `You're out of extra usage · resets 1:40pm
        // (Europe/Lisbon)` -- the extra-usage pool, same family.
        "out of extra usage",
        // RUST-QQ: Codex `ERROR: Your workspace is out of credits. Ask your
        // workspace owner to refill in order to continue.` -- the ChatGPT
        // workspace's credit pool.
        "out of credits",
        // RUST-W8: Codex on an Ollama Cloud model, `ERROR: stream
        // disconnected before completion: Add usage credits or subscribe and
        // save up to 66%: https://ollama.com/plans` -- Ollama's credit pool.
        "add usage credits",
    ];
    text.lines().map(str::trim).find(|line| {
        let lower = line.to_ascii_lowercase();
        NEEDLES.iter().any(|needle| lower.contains(needle))
            // Every wording so far is second-person ("You've hit your <window>
            // limit"), so match that shape too rather than waiting for the
            // fifth variant to file another Error. Still anchored: a project's
            // own source line echoed back says "limit", never "hit your".
            || (lower.contains("hit your") && lower.contains("limit"))
            // RUST-FM: `You've reached your Fable limit. Switch to another
            // model, or manage usage credits ...` -- same family, new verb.
            || (lower.contains("reached your") && lower.contains("limit"))
    })
}

/// The line on which the agent CLI relayed an error from its own API:
/// `API Error: 400 status code (no body)`, `API Error: Rate limit reached`,
/// `API Error: 502 Upstream service error ...`, `Credit balance is too low`.
/// Whatever the status, the exchange was between the user's CLI and the
/// user's account -- nothing we ship changes it -- and each new wording was
/// filing its own Sentry Error (RUST-FQ, FS, FF, FN, FP, G9 in one week).
/// Same user-environment class as [`learn_failure_is_agent_auth`]; the local
/// learn log keeps the full stderr.
///
/// One 400 is excluded: `prompt is too long` is OURS (RUST-BK, the digest
/// budget we build), and it must keep reporting until the wheel carries the
/// shrinking-digest retry (upstream #3404).
fn learn_failure_agent_api_error_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| {
        let lower = line.to_ascii_lowercase();
        if lower.contains("too long") {
            return false;
        }
        line.starts_with("API Error:")
            || lower.contains("credit balance is too low")
            // RUST-H7: `Your organization has disabled Claude subscription
            // access for Claude Code · Use an Anthropic API key instead, or
            // ask your admin to enable access` -- an org policy on the
            // user's account, and the line names its own remedy.
            || lower.contains("disabled claude subscription access")
            // RUST-HH: `Usage credits are required for long context requests.`
            // -- the account is not entitled to the >200k window its CLI asked
            // for, which is an entitlement on their side, not a prompt we built
            // too big: the digest is capped at _MAX_DIGEST_TOKENS (80k) and
            // every item inside it is truncated to 120-300 chars, so it cannot
            // reach 200k. Deliberately NOT worded with "credit balance", which
            // is the exhausted-balance line above; this one fires with a full
            // balance and no long-context entitlement.
            || lower.contains("credits are required")
            // RUST-X7: `Fable 5.2 requires usage credits. Switch to another
            // model, or manage usage credits ...` -- the same entitlement,
            // worded per model.
            || lower.contains("requires usage credits")
            // RUST-M8: `Your account is on hold and can't use Claude Code.
            // View details or appeal: https://claude.ai/restricted` -- an
            // account restriction, and the line carries its own appeal link.
            || lower.contains("account is on hold")
            // RUST-XS: `Claude Code can't use your Claude subscription, usually
            // because a payment is past due · Pay or renew at
            // https://claude.ai/settings/billing ...` -- billing on the
            // user's account, and the line names its own remedy.
            || lower.contains("use your claude subscription")
            // RUST-Q2/Q4: Codex relaying OpenAI's `ERROR: Selected model is
            // at capacity. Please try a different model.` -- the provider out
            // of capacity for the model the user's Codex config selects.
            || lower.contains("model is at capacity")
    })
}

/// True when upstream's `` `<cli>` failed (exit N): `` line, N as Python prints
/// it (unsigned on Windows), is a session teardown exit: something outside
/// ended the agent CLI mid-analysis and the next scan redoes it. RUST-XN:
/// `codex exec` ended with 1073807364 (DBG_TERMINATE_PROCESS) while `headroom
/// learn` itself exited 1, so the learn exit check below never saw it.
fn learn_failure_agent_cli_torn_down(text: &str) -> bool {
    text.split_once("failed (exit ")
        .and_then(|(_, rest)| rest.split(')').next())
        .is_some_and(|code| child_exit_is_session_teardown(&format!("exit code: {code}")))
}

fn learn_run_is_session_teardown(exit_code: Option<i32>, diagnosis: &str) -> bool {
    // The outer process can also fail to initialize under App Control.
    exit_code.is_some_and(child_code_is_session_teardown)
        || learn_failure_agent_cli_torn_down(diagnosis)
}

/// The user-facing remedy for [`learn_failure_agent_api_error_line`].
fn learn_agent_api_error_hint(agent: LearnAgent, line: &str) -> String {
    let (cli, command) = match agent {
        LearnAgent::Codex => ("Codex", "codex"),
        _ => ("Claude Code", "claude"),
    };
    format!(
        "{cli}'s API refused the request (\"{line}\"), so headroom learn could not run its \
         analysis. Start the scan again later; if it keeps failing, run `{command}` in a \
         terminal to check the account."
    )
}

/// The user-facing remedy for [`learn_failure_agent_limit_line`], echoing the
/// CLI's own line so the reset time survives to the UI.
fn learn_agent_limit_hint(agent: LearnAgent, limit_line: &str) -> String {
    let cli = match agent {
        LearnAgent::Codex => "Codex",
        _ => "Claude Code",
    };
    format!(
        "{cli} hit your plan's usage limit, so headroom learn could not run its analysis \
         (\"{limit_line}\"). Start the scan again after the limit resets."
    )
}

/// True when a `headroom learn` failure was the agent CLI's own backend
/// rejecting the user's configured model override -- the same
/// user-environment class as [`learn_failure_is_agent_auth`] (RUST-BQ:
/// `[claude-code:unrecognized_model] {"model":"mimo-v2.5",...}` from a
/// custom model/router setup). Nothing on our side can change the outcome,
/// and the model name would land in the fingerprint, so this class could
/// never group into one Sentry issue anyway. The default failure message
/// echoes the CLI's own line, which names the rejected model.
///
/// A CLI too old for the model the user's own config selects is the same
/// class (RUST-DE: "Claude Code 2.1.228 does not support this model; version
/// 2.1.251 or newer is required. Run 'claude update'"). We never pin a model
/// for the Claude agent -- `ANTHROPIC_MODEL` is explicitly removed before the
/// spawn -- the remedy is in the CLI's own line, and the version pair in it
/// would split the fingerprint per machine.
///
/// A model the backend does not know is the same class again (RUST-KE:
/// "There's an issue with the selected model (zen/claude-opus-5-5). It may not
/// exist or you may not have access to it. Run /model to pick a different
/// model."), with the model name in the line.
///
/// So is a model the user's Codex config selects that their ChatGPT plan
/// does not include (RUST-NM: `ERROR: {"detail":"The 'gpt-5.6-sol' model is
/// not supported when using Codex with a ChatGPT account."}`).
///
/// And Codex's own RUST-DE: a CLI older than the model its config selects
/// (RUST-SV: `ERROR: {"detail":"The 'gpt-6-astra' model requires a newer
/// version of Codex. Please upgrade to the latest app or CLI and try again."}`).
fn learn_failure_is_agent_model_rejected(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    lowered.contains("unrecognized_model")
        || lowered.contains("does not support this model")
        || lowered.contains("issue with the selected model")
        || lowered.contains("model is not supported when using codex")
        || lowered.contains("requires a newer version of codex")
}

/// True when a `headroom learn` failure was the agent CLI exhausting its own
/// API retries: `{"type":"system","subtype":"api_retry","attempt":8,
/// "max_retries":10,"retry_delay_ms":38510,"error_status":null,"error":
/// "unknown",...}` repeated until it gave up (RUST-EW). The CLI never reached
/// its backend, so the outcome is the user's network or an upstream outage --
/// the same user-environment class as the auth and limit lines above.
///
/// `error_status` must be null, and that is load-bearing: a retry storm around
/// a REAL status -- a 400 for a prompt we built too long (RUST-BK) -- is ours
/// and has to keep reporting. Suppressing this class also un-fragments it: the
/// retry event carries `retry_delay_ms`, `attempt` and a session UUID, and the
/// failure signature is built from that line, so every storm opened a brand
/// new issue.
///
/// Every retry line has to be statusless, not just one of them: a run that
/// blipped statuslessly and THEN failed on a real 400 carries both shapes, and
/// an `any()` over the null one would suppress the report we most need. One
/// retry around a real status anywhere disqualifies the whole run.
fn learn_failure_is_agent_api_unreachable(text: &str) -> bool {
    // RUST-F4: upstream's own idle watchdog (`produced no output for 180s.
    // Check network connectivity, ...`) -- the CLI never answered at all.
    if text.contains("produced no output for") {
        return true;
    }
    // RUST-P2: codex's own give-up once `learn_codex_retries` bounds its
    // connection retries; unbounded, the same run waited out the 900s cap.
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("ERROR: Connection failed:"))
    {
        return true;
    }
    // RUST-WZ: codex giving up on the 5xx our backend answers when IT never
    // reached the provider. The proxy's own failure reporting covers the
    // cases that are ours (see `with_unreachable_cause`).
    let mut lines = text.lines().peekable();
    let mut upstream_unreachable = false;
    while let Some(line) = lines.next() {
        if !line.trim_start().starts_with("ERROR: unexpected status ") {
            continue;
        }
        // Keep the status and its body together, including SSE's `data:`
        // lines. A prior network retry must not hide a later internal error
        // or a 400 caused by the prompt we built.
        let mut diagnostic = line.to_string();
        while lines
            .peek()
            .is_some_and(|line| !line.trim_start().starts_with("ERROR:"))
        {
            diagnostic.push('\n');
            diagnostic.push_str(lines.next().unwrap());
        }
        if !line.trim_start().starts_with("ERROR: unexpected status 5")
            || !(diagnostic.contains("\"upstream_unreachable\"")
                || diagnostic.contains("\"upstream_timeout\""))
        {
            return false;
        }
        upstream_unreachable = true;
    }
    if upstream_unreachable {
        return true;
    }
    let mut statusless = false;
    for line in text
        .lines()
        .filter(|line| line.contains("\"subtype\":\"api_retry\""))
    {
        if !line.contains("\"error_status\":null") {
            return false;
        }
        statusless = true;
    }
    statusless
}

/// The user-facing remedy for [`learn_failure_is_agent_api_unreachable`].
fn learn_agent_api_unreachable_hint(agent: LearnAgent) -> String {
    let cli = match agent {
        LearnAgent::Codex => "Codex",
        _ => "Claude Code",
    };
    format!(
        "{cli} could not reach its API -- it retried and gave up -- so headroom learn could not \
         run its analysis. Check this machine's connection, then start the scan again."
    )
}

const LEARN_CLI_TIMEOUT_SECS: u32 = 900;

/// The agent CLI was still working when the analyzer's wall clock ran out:
/// codex (RUST-ZB), codex through its Windows shim (RUST-TM) and claude
/// (RUST-Z4) each word it differently. Still reported, since the cap is ours.
fn learn_failure_is_agent_timeout(text: &str) -> bool {
    // A CLI exiting immediately can itself relay a shorter timeout from a
    // tool or service. Only the analyzer's own verdict gets our retry hint.
    let codex = format!("` did not respond within {LEARN_CLI_TIMEOUT_SECS}s.");
    let claude = format!("` exceeded the {LEARN_CLI_TIMEOUT_SECS}s hard cap.");
    let shim = format!("]' timed out after {LEARN_CLI_TIMEOUT_SECS} seconds");
    text.lines().any(|line| {
        let Some((_, reason)) = line
            .split_once("LLM analysis failed: ")
            .or_else(|| line.split_once("Analysis failed: "))
        else {
            return false;
        };
        (reason.starts_with('`') && (reason.contains(&codex) || reason.contains(&claude)))
            || (reason.starts_with("Command '[") && reason.trim_end().ends_with(&shim))
    })
}

/// The user-facing remedy for [`learn_failure_is_agent_timeout`]. Upstream's
/// own advice is to raise a variable `execute_headroom_learn_run` sets itself.
fn learn_agent_timeout_hint(agent: LearnAgent) -> String {
    let cli = match agent {
        LearnAgent::Codex => "Codex",
        _ => "Claude Code",
    };
    format!(
        "{cli} did not finish the analysis within {} minutes, so headroom learn stopped it. \
         Start the scan again. If it keeps happening, pick a faster model in {cli} first.",
        LEARN_CLI_TIMEOUT_SECS / 60
    )
}

/// The analysis model answered with something that is not the JSON document
/// the analyzer asked it for, so upstream's `json.loads` rejected it and
/// `headroom learn` exited 1 (RUST-B7).
///
/// Same user-environment class as the auth, limit and unreachable arms: the
/// answer is the model's, no release of ours changes it, and re-running the
/// scan is the remedy. Reporting it is actively harmful on top of that --
/// upstream's error DUMPS the answer it could not parse, and that answer is
/// the model's analysis of the user's own sessions, so every event carried
/// project content (once a CLAUDE.md, once a set of database passwords) into
/// `stderr_head_redacted` / `stderr_tail_redacted`. Redaction only covers what
/// it can recognise, and there is nothing left to diagnose from the dump
/// anyway: the parse failed, and that is the whole finding.
fn learn_failure_is_agent_unparseable_output(text: &str) -> bool {
    text.contains("returned unparseable output")
}

/// The agent CLI is older than a flag upstream's analyzer passes it (RUST-K9:
/// ``error: unknown option '--include-partial-messages'`` from a stale
/// `/usr/local/bin/claude`). Same class as RUST-DE's too-old-for-the-model
/// line: the user's install, fixed by updating it, not by a release of ours.
///
/// Only a flag current CLIs accept counts. Any other unknown flag is upstream
/// passing something no CLI has, which is ours to fix and must reach Sentry.
/// A wheel bump that makes `learn/analyzer.py` pass a new flag adds it here,
/// as does a sitecustomize vendor (`--tools`/`--strict-mcp-config`: learn no
/// tools, RUST-KK).
fn learn_failure_is_agent_cli_outdated(text: &str) -> bool {
    const CURRENT_FLAGS: &[&str] = &[
        "--include-partial-messages",
        "--tools",
        "--strict-mcp-config",
        "--output-format",
        "--verbose",
        "--skip-git-repo-check",
        "--json",
    ];
    // Commander (Claude Code) and clap (Codex) wording, respectively.
    CURRENT_FLAGS.iter().any(|flag| {
        text.contains(&format!("error: unknown option '{flag}'"))
            || text.contains(&format!("error: unexpected argument '{flag}'"))
    })
}

/// Codex could not load the user's own config: a `model_catalog_json` file
/// that does not parse (RUST-PA: Ollama's launcher wrote
/// `~/.codex/ollama-launch-models.json` without a field Codex now requires),
/// or a `~/.codex/config.toml` whose values Codex's schema rejects (RUST-TB:
/// a root key appended under a trailing `[features]` table).
/// Also Codex's own Windows sandbox refusing to start a session ("elevated
/// Windows sandbox requires effective `:root` read access", openai/codex#46114,
/// a Codex bug Headroom cannot fix from its side).
/// Every `codex exec` on the machine fails the same way until the user fixes
/// that file, and the failure tail shown in the app already names it.
fn learn_failure_is_agent_config_broken(text: &str) -> bool {
    text.contains("failed to parse model_catalog_json")
        || text.contains("Error loading config.toml")
        || text.contains("windows sandbox failed:")
}

/// The agent's Windows launcher points at a program that is not there: npm's
/// `claude.cmd` shim runs `node_modules\@anthropic-ai\claude-code\bin\claude.exe`
/// and cmd.exe could not find it (RUST-TX). Detection smoke-tests the shim with
/// `--version` just before the scan, so the exe went missing mid-run (a Claude
/// Code update swapping it) or the install is broken; the tail names the path.
/// English only: cmd.exe localizes this line, so other locales still report.
fn learn_failure_is_agent_install_broken(text: &str) -> bool {
    text.contains("is not recognized as an internal or external command")
}

/// The user-facing remedy for [`learn_failure_is_agent_cli_outdated`].
fn learn_agent_cli_outdated_hint(agent: LearnAgent) -> String {
    let (cli, update) = match agent {
        LearnAgent::Codex => ("Codex", "Update the Codex CLI"),
        _ => ("Claude Code", "Run `claude update`"),
    };
    format!(
        "The {cli} CLI on this machine is too old for headroom learn. {update}, then start \
         the scan again."
    )
}

/// The user-facing remedy for [`learn_failure_is_agent_unparseable_output`].
fn learn_agent_unparseable_output_hint(agent: LearnAgent) -> String {
    let cli = match agent {
        LearnAgent::Codex => "Codex",
        _ => "Claude Code",
    };
    format!(
        "{cli} answered with something other than the analysis headroom learn asked for, so \
         there was nothing to read from it. Start the scan again."
    )
}

/// The text a learn failure is fingerprinted on.
///
/// Upstream's first stderr line is a marker whose reason is EMPTY -- ``LLM
/// analysis failed: `claude -p ...` failed (exit 1):`` -- because the child
/// CLI writes its diagnosis to its own stream, which upstream appends on the
/// FOLLOWING line. Fingerprinting the marker alone collapsed every distinct
/// cause onto one issue with nothing in it to tell them apart (RUST-74, then
/// RUST-B6). The marker's next non-empty line is the actual reason, so join
/// it in.
///
/// The marker is not always the FIRST line: upstream's own logging can precede
/// it -- RUST-BC's stderr opens with an onnxruntime C-API warning from
/// `_ort.py`, which is unrelated to the failure and titled the issue anyway.
/// Preamble like that is per-machine, so fingerprinting it merges every
/// distinct failure on the hosts that emit it. Scan for the marker instead of
/// only checking line one.
///
/// stderr only at the call site: stdout echoes written memory files back
/// verbatim and must never reach a Sentry title.
///
/// Python log records are unwrapped first. When the run imports the wheel's
/// `proxy/server.py`, its module-level `basicConfig` puts
/// `<asctime> - <logger> - <LEVEL> - ` on every record, so the first line
/// became an INFO line with a timestamp in it: a fingerprint unique per event,
/// titled with no cause (RUST-KQ, a 900s hard cap that is RUST-KK's class).
fn learn_failure_signature_source(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(learn_log_record_message)
        .collect();
    let Some(first) = lines.first() else {
        return "no output".to_string();
    };
    // Only the `failed (exit N):` marker is followed by a one-line diagnosis
    // worth grouping on. Other markers also end at a colon but introduce a
    // DUMP -- `returned unparseable output. First 2000 chars:` (RUST-B7) is
    // followed by the model's raw output, which is derived from the user's
    // sessions and must not become a Sentry title. With no marker at all the
    // first line is still the best guess.
    let Some(marker) = lines
        .iter()
        .position(|line| learn_marker_expects_reason_line(line))
    else {
        // An uncaught exception opens with the same header every time, which
        // put every distinct crash on one issue (RUST-HJ). Python prints the
        // exception itself last.
        if lines.contains(&"Traceback (most recent call last):") {
            return learn_quoted_paths_elided(lines[lines.len() - 1]);
        }
        return first.to_string();
    };
    match lines.get(marker + 1) {
        // RUST-KT: `codex exec` opens its stderr with this banner and states
        // its verdict last, as `ERROR: ...` after its `Reconnecting...` retries.
        // The status variant ends `, url: ..., cf-ray: ..., request id: ...`,
        // unique per request, so it is cut there. Codex 0.163 words an
        // app-server refusal `Error: turn/start: ...` instead (RUST-QV), its
        // `, data: {...}` tail carrying a per-run character count. Codex 0.45
        // prints a status body as indented JSON, so its line ends `{` and the
        // cause is the body's `"message"` line.
        Some(&"Reading prompt from stdin...") => {
            let after = &lines[marker + 1..];
            let reason = after
                .iter()
                .rposition(|l| {
                    (l.starts_with("ERROR: ") && !l.starts_with("ERROR: Reconnecting"))
                        || l.starts_with("Error: ")
                })
                .map_or("Reading prompt from stdin...".to_string(), |at| {
                    let l = after[at];
                    let l = l.split_once(", url: ").map_or(l, |(head, _)| head);
                    let l = l.split_once(", data: ").map_or(l, |(head, _)| head);
                    match after[at + 1..]
                        .iter()
                        .find(|m| m.starts_with("\"message\": "))
                    {
                        Some(message) if l.ends_with('{') => format!("{l} {message}"),
                        _ => l.to_string(),
                    }
                });
            format!("{} {reason}", lines[marker])
        }
        Some(reason) => format!("{} {reason}", lines[marker]),
        None => lines[marker].to_string(),
    }
}

/// `line` with every single-quoted path cut to `...`. An OSError names its file
/// as `'<path>'`, and a home directory in a fingerprint splits one cause per
/// user and puts their username in the title.
fn learn_quoted_paths_elided(line: &str) -> String {
    line.split('\'')
        .enumerate()
        .map(|(i, part)| {
            if i % 2 == 1 && (part.contains('/') || part.contains('\\')) {
                "..."
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("'")
}

/// A stderr line with any Python log-record prefix removed: the message of a
/// WARNING-or-worse record, None for DEBUG/INFO chatter, any other line as is.
fn learn_log_record_message(line: &str) -> Option<&str> {
    let mut parts = line.splitn(4, " - ");
    let (Some(asctime), Some(_logger), Some(level), Some(message)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Some(line);
    };
    if !asctime.starts_with(|c: char| c.is_ascii_digit()) {
        return Some(line);
    }
    match level {
        "DEBUG" | "INFO" => None,
        "WARNING" | "ERROR" | "CRITICAL" => Some(message.trim()),
        _ => Some(line),
    }
}

/// True for upstream's ``... `<cli> ...` failed (exit N):`` marker, whose
/// reason -- the child CLI's own stderr -- lands on the next line.
fn learn_marker_expects_reason_line(line: &str) -> bool {
    line.ends_with("):") && line.contains(" failed (exit ")
}

/// Turn a `headroom learn` stdout line into the step shown under the scan timer,
/// or None to leave the current step alone.
///
/// Deliberately a whitelist, not a pass-through: after `[WROTE]` the CLI prints
/// the whole written file back, so "show the last line" would put memory-file
/// contents in the UI.
fn learn_step_label(line: &str) -> Option<String> {
    let line = line.trim();
    if let Some(model) = line.strip_prefix("Analyzing with ") {
        // The long phase: one LLM call, minutes of silence. Name the backend so
        // it's clear whose session is running.
        let model = model.trim_end_matches('.');
        let backend = match model {
            "claude-cli" => "Claude Code",
            "codex-cli" => "ChatGPT Codex",
            "gemini-cli" => "Gemini",
            other => other,
        };
        return Some(format!("Analyzing with {backend}"));
    }
    if let Some(count) = line.strip_prefix("Recommendations: ") {
        return Some(format!("Found {count} patterns"));
    }
    if let Some(path) = line
        .strip_prefix("[WROTE] ")
        .or_else(|| line.strip_prefix("[WOULD WRITE] "))
    {
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path);
        return Some(format!("Updating {name}"));
    }
    if line.starts_with("No conversation data")
        || line.starts_with("No failures or patterns")
        || line.starts_with("No actionable patterns")
    {
        return Some(line.to_string());
    }
    None
}

/// Run the scan, forwarding its stage lines to the run status as they arrive.
///
/// Equivalent to `command.output()` for the caller: the full streams are
/// reassembled so the existing success/failure handling is unchanged. The only
/// difference is that stdout is observed line by line on the way through, since
/// a scan runs a headless agent session against the user's own hooks and a bare
/// timer gives them no way to see that.
fn stream_headroom_learn_output(
    state: &AppState,
    command: &mut Command,
) -> std::io::Result<std::process::Output> {
    use std::io::{BufRead, BufReader, Read};

    let mut child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    // stderr drains on its own thread: a child that fills one pipe while we
    // read the other would deadlock.
    let mut stderr_pipe = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    });

    let mut stdout = Vec::new();
    if let Some(pipe) = child.stdout.take() {
        // split() over lines(): keeps the bytes verbatim, so one non-UTF-8 byte
        // can't abort the capture the caller depends on.
        for chunk in BufReader::new(pipe).split(b'\n') {
            let Ok(chunk) = chunk else { break };
            if let Some(step) = learn_step_label(&String::from_utf8_lossy(&chunk)) {
                state.set_headroom_learn_step(step);
            }
            stdout.extend_from_slice(&chunk);
            stdout.push(b'\n');
        }
    }

    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn execute_headroom_learn_run(
    state: &AppState,
    agent: LearnAgent,
    project_path: Option<&str>,
) -> HeadroomLearnRunResult {
    // `run_id` keys the run-status + log file; `project_name` is the user-facing
    // label. Codex isn't project-organized, so it uses a stable "codex" id.
    let (run_id, project_name): (&str, String) = match agent {
        LearnAgent::Claude => {
            let path = project_path.unwrap_or("");
            let name = Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path)
                .to_string();
            (path, name)
        }
        LearnAgent::Codex => ("codex", "ChatGPT Codex sessions".to_string()),
        LearnAgent::Opencode => ("opencode", "OpenCode sessions".to_string()),
        LearnAgent::Grok => ("grok", "Grok sessions".to_string()),
    };
    // A learn run lasts up to 15 minutes off Scripts\headroom.exe; mid-upgrade
    // it would hold the files pip replaces and then be killed by the venv
    // sweep with nothing to show for it.
    if let Err(message) = refuse_venv_cli_during_upgrade(state) {
        return HeadroomLearnRunResult {
            success: false,
            summary: format!("headroom learn skipped for {project_name}."),
            error: Some(message),
            output_tail: Vec::new(),
        };
    }
    let entrypoint = state.tool_manager.headroom_entrypoint();
    if !entrypoint.exists() {
        return HeadroomLearnRunResult {
            success: false,
            summary: format!("headroom learn failed for {project_name}."),
            error: Some(format!(
                "Headroom entrypoint not found at {}",
                entrypoint.display()
            )),
            output_tail: Vec::new(),
        };
    }
    // Pre-flight: the Claude scan passes --project to the CLI, where Click's
    // Path(readable=True) rejects a missing/unreadable dir with exit 2. That's a
    // user-environment condition (project moved/deleted, or macOS TCC blocking
    // ~/Documents et al.), not an app bug, so short-circuit here instead of
    // spawning and reporting the failure to Sentry. read_dir mirrors Click's
    // readability check and surfaces both the missing-path and TCC-denied cases.
    if let LearnAgent::Claude = agent {
        let path = project_path.unwrap_or_default();
        if path.is_empty() || std::fs::read_dir(path).is_err() {
            return HeadroomLearnRunResult {
                success: false,
                summary: format!("headroom learn failed for {project_name}."),
                error: Some(format!(
                    "Project path is not readable: {path}\n\
                     It may have been moved or deleted, or Headroom needs \
                     Files & Folders / Full Disk Access to read it."
                )),
                output_tail: Vec::new(),
            };
        }
    }

    // Heal a start-only learn block before the wheel's writer runs: it only
    // replaces start..end and silently writes nothing otherwise. Personal
    // files only; the team-shared CLAUDE.md is git-tracked and never touched.
    if let LearnAgent::Claude = agent {
        let path = project_path.unwrap_or_default();
        for file in [
            Path::new(path).join("CLAUDE.local.md"),
            crate::tool_manager::claude_project_memory_file(path),
        ] {
            crate::tool_manager::repair_headroom_learn_block_file(&file);
        }
    }

    // Analysis CLI, not the agent's own binary. Resolved once, so the spawn
    // below and the failure hints cannot disagree about which CLI ran.
    let claude_path = match agent {
        LearnAgent::Codex => None,
        _ => claude_cli::detect_claude_cli(),
    };
    let analysis_agent = learn_analysis_agent(agent, claude_path.is_some());
    let cli_path = match analysis_agent {
        LearnAgent::Codex => client_adapters::detect_codex_cli(),
        _ => claude_path,
    };

    let mut command = crate::proc::command(&entrypoint);
    command.arg("learn").arg("--apply");
    // The analysis CLI is killed after this long with no stream event. Upstream
    // defaults to 60s, which kills a healthy run: the digest is large, it is
    // routed through our own proxy, and the model can think past a minute
    // before the first token (RUST-6W: 14 kills across 8 unrelated machines,
    // every release from 0.8.2 to 0.8.6). Same failure the /stats probe had at
    // 500ms -- a cap tight enough to turn "slow" into "broken".
    //
    // The idle cap is what catches a genuine hang: a wedged CLI stops
    // streaming, and 180s of silence kills it whatever the wall clock says.
    command.env("HEADROOM_LEARN_CLI_IDLE_TIMEOUT_SECS", "180");
    // The hard cap bounds a run that IS still streaming. Upstream's 300s
    // default was sized for a small digest; a user with 1600 sessions and
    // 69k calls (RUST-B8) needs the model to read and write for longer than
    // that while producing events the whole time, and the cap killed a
    // healthy run at five minutes with a hint to raise this very variable.
    // Fifteen minutes: this is a background job with its own step timer in
    // the UI, and the idle cap above still ends a stall within three.
    command.env(
        "HEADROOM_LEARN_CLI_TIMEOUT_SECS",
        LEARN_CLI_TIMEOUT_SECS.to_string(),
    );
    // The analysis is one `claude -p --tools ""` request that nothing reads
    // back, and Claude Code writes `-p` prompts to the 1h cache at 2x input.
    // Direct, this bills the digest at 1x; through our proxy it still gets a
    // 5m breakpoint, so 1.25x (measured 2026-10-19). Other CLIs ignore it.
    command.env("DISABLE_PROMPT_CACHING", "1");
    match agent {
        LearnAgent::Claude => {
            // Per-project Claude scan; writes CLAUDE.md / MEMORY.md for the
            // passed --project.
            command
                .arg("--project")
                .arg(project_path.unwrap_or_default())
                .arg("--agent")
                .arg("claude")
                .env("HEADROOM_LEARN_CLI", "claude");
        }
        LearnAgent::Codex => {
            // Codex scans all of ~/.codex/sessions (no --project) and writes
            // ~/.codex/AGENTS.md + instructions.md. Force --model codex-cli so
            // analysis runs through `codex exec` on the user's ChatGPT
            // subscription rather than auto-detecting an API key or the claude CLI.
            command
                .arg("--agent")
                .arg("codex")
                .arg("--model")
                .arg("codex-cli")
                .env("HEADROOM_LEARN_CLI", "codex");
        }
        LearnAgent::Opencode | LearnAgent::Grok => {
            command.arg("--agent").arg(match agent {
                LearnAgent::Opencode => "opencode",
                _ => "grok",
            });
            // Session parsing is plugin-side; the analysis LLM runs through
            // whichever supported CLI is installed (mirrors the prereq check).
            if analysis_agent == LearnAgent::Claude {
                command.env("HEADROOM_LEARN_CLI", "claude");
            } else {
                command
                    .arg("--model")
                    .arg("codex-cli")
                    .env("HEADROOM_LEARN_CLI", "codex");
            }
        }
    }
    command
        // Run from an app-owned directory. For Claude the project is passed
        // explicitly via --project, so CWD is irrelevant; running elsewhere also
        // avoids getcwd() EPERM in spawned CLI shells when the project lives in a
        // TCC-protected location. The entrypoint's parent (inside Application
        // Support) is always accessible.
        .current_dir(
            entrypoint
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("/")),
        )
        .env("PYTHONNOUSERSITE", "1")
        // Loads the backend's sitecustomize vendors, among them the learn
        // rule-field coercion (RUST-K5).
        .env("PYTHONPATH", state.tool_manager.sitecustomize_dir())
        // The live step line depends on stage output arriving as it happens.
        // click.echo already flushes per call, but a plain print() anywhere in
        // the CLI would sit in an 8KB pipe buffer until exit.
        .env("PYTHONUNBUFFERED", "1")
        .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
        .env("PIP_NO_INPUT", "1")
        // Force the selected CLI backend: the analyzer picks LiteLLM over
        // HEADROOM_LEARN_CLI / --model codex-cli when any of these keys is set
        // in the parent env.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        // Don't pin ANTHROPIC_MODEL here: it's a LiteLLM identifier that the
        // analyzer never reads on the CLI path. Worse, it's inherited by the
        // spawned `claude -p` subprocess, where Claude Code's CLI does honor it —
        // and "claude-sonnet-4-6" is not a valid Claude Code model alias,
        // routing the call to a slow/hung path past 120s.
        .env_remove("ANTHROPIC_MODEL");
    if let Some(cli) = cli_path.as_ref() {
        command.env("PATH", claude_cli::path_for_cli(cli));
    }
    // Seed a step before the first line arrives: session scanning is silent, and
    // an empty line that pops in later would shift the row.
    state.set_headroom_learn_step("Reading sessions".into());
    let output = stream_headroom_learn_output(state, &mut command);
    finish_headroom_learn_run(
        state,
        agent,
        run_id,
        &project_name,
        analysis_agent,
        cli_path.as_deref(),
        output,
    )
}

fn finish_headroom_learn_run(
    state: &AppState,
    agent: LearnAgent,
    run_id: &str,
    project_name: &str,
    analysis_agent: LearnAgent,
    cli_path: Option<&Path>,
    output: std::io::Result<std::process::Output>,
) -> HeadroomLearnRunResult {
    let (summary, success, error, output_tail, stdout, stderr, status_copy) = match output {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let merged = if stderr.trim().is_empty() {
                stdout.clone()
            } else if stdout.trim().is_empty() {
                stderr.clone()
            } else {
                format!("{stdout}\n{stderr}")
            };
            let output_tail = crate::state::tail_lines(&merged, 32);
            if output.status.success() || learn_wrote_before_silent_exit(&stdout, &stderr) {
                if let Some(warnings) = extract_llm_failure_warnings(&stderr) {
                    // The CLI exits 0 here: the analyzer logged a WARNING and
                    // returned zero recommendations. Without this capture the
                    // whole class is invisible to us: users report a bare
                    // "failed (exit 1):" and we have no idea whether it was a
                    // usage limit, a dead local route, or our own 400. Warning
                    // (not Error) because some causes are user-environment;
                    // fingerprinted on the reason so the split is visible.
                    let first_line = warnings
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("no reason");
                    let raw_signature: String = first_line.chars().take(160).collect();
                    // Fingerprint and title on the normalized form: the raw one
                    // carries the machine's resolved CLI path and split one
                    // failure class per user (RUST-A2/RUST-9Z). The unmodified
                    // text stays in `reason` and `stderr_tail` below.
                    let signature = learn_failure_signature(first_line);
                    // Same user-environment carve-out as the non-zero-exit
                    // branch below (RUST-B6, RUST-BF): when the agent CLI has no
                    // signed-in session or its plan hit a usage limit, nothing
                    // on our side can change the outcome.
                    // Never the model's dumped answer (see
                    // `learn_failure_diagnosis`).
                    let diagnosis = learn_failure_diagnosis(&stderr);
                    let agent_not_signed_in = learn_failure_is_agent_auth(diagnosis);
                    let agent_limit_line =
                        learn_failure_agent_limit_line(diagnosis).map(str::to_string);
                    // RUST-EW, third cause in the same class: the CLI never
                    // reached its own API.
                    let agent_api_unreachable = learn_failure_is_agent_api_unreachable(diagnosis);
                    // RUST-B7, fourth: the model's answer was not the JSON the
                    // analyzer asked for.
                    let agent_unparseable = learn_failure_is_agent_unparseable_output(&stderr);
                    // Fifth: the CLI's own API said no (status, rate limit,
                    // credit balance).
                    let agent_api_error_line =
                        learn_failure_agent_api_error_line(diagnosis).map(str::to_string);
                    // Sixth: the CLI is too old for upstream's flags (RUST-K9).
                    let agent_cli_outdated = learn_failure_is_agent_cli_outdated(diagnosis);
                    if !agent_not_signed_in
                        && agent_limit_line.is_none()
                        && !agent_api_unreachable
                        && !agent_unparseable
                        && !agent_cli_outdated
                        && !learn_failure_is_agent_config_broken(diagnosis)
                        && !learn_failure_is_agent_install_broken(diagnosis)
                        && agent_api_error_line.is_none()
                    {
                        sentry::with_scope(
                            |scope| {
                                scope.set_tag("flow", "headroom_learn");
                                scope.set_tag("learn_outcome", "llm_analysis_failed");
                                scope.set_tag("learn_agent", agent.as_tag());
                                scope.set_extra("reason", warnings.clone().into());
                                scope.set_extra("raw_signature", raw_signature.clone().into());
                                scope.set_extra("project_name", project_name.to_string().into());
                                // The marker line ends at its colon: upstream
                                // appends the child's stderr, and `claude -p
                                // --output-format stream-json` writes its diagnosis
                                // to stdout, so `reason` arrives empty and every
                                // distinct cause -- usage limit, dead local route,
                                // our own 400 -- collapses onto one fingerprint
                                // (RUST-74: 14 events over six users' machines with
                                // nothing in them to tell apart). The analyzer's
                                // surrounding log lines are the only context left
                                // on this side of the process boundary.
                                //
                                // stderr ONLY. stdout echoes written memory files
                                // back verbatim (see `learn_step_label`), and that
                                // is the user's project content -- it must never
                                // reach Sentry.
                                // Pre-redacted, and under a `_redacted` key so
                                // it can be allowlisted in the project's
                                // Sentry `safeFields` without also un-scrubbing
                                // the raw `stderr_tail` that already-shipped
                                // builds keep sending. Same reasoning as
                                // `proxy_log_tail`: one `sk-ant-…` anywhere in
                                // the value and the scrubber replaces the whole
                                // field with `[Filtered]`, which is how RUST-BC
                                // arrived undiagnosable.
                                scope.set_extra(
                                    "stderr_tail_redacted",
                                    crate::tool_manager::redact_sensitive(
                                        &crate::state::tail_lines(&stderr, 32).join("\n"),
                                    )
                                    .into(),
                                );
                                scope.set_fingerprint(Some(
                                    ["headroom_learn_llm_failure", signature.as_str()].as_slice(),
                                ));
                            },
                            || {
                                sentry::capture_message(
                                    &format!(
                                        "headroom learn produced no recommendations: {signature}"
                                    ),
                                    sentry::Level::Warning,
                                );
                            },
                        );
                    }
                    let (summary, detail) = if agent_not_signed_in {
                        (
                            format!("headroom learn needs a signed-in agent for {project_name}."),
                            learn_agent_auth_hint(analysis_agent),
                        )
                    } else if let Some(line) = &agent_limit_line {
                        (
                            format!(
                                "headroom learn hit the agent's usage limit for {project_name}."
                            ),
                            learn_agent_limit_hint(analysis_agent, line),
                        )
                    } else if let Some(line) = &agent_api_error_line {
                        (
                            format!("headroom learn could not reach the agent's API for {project_name}."),
                            learn_agent_api_error_hint(analysis_agent, line),
                        )
                    } else if agent_cli_outdated {
                        (
                            format!("headroom learn needs a newer agent CLI for {project_name}."),
                            learn_agent_cli_outdated_hint(analysis_agent),
                        )
                    } else if learn_failure_is_agent_timeout(diagnosis) {
                        (
                            format!("headroom learn failed for {project_name}."),
                            learn_agent_timeout_hint(analysis_agent),
                        )
                    } else {
                        (
                            format!(
                                "headroom learn could not produce recommendations for {project_name}."
                            ),
                            warnings,
                        )
                    };
                    (
                        summary,
                        false,
                        Some(detail),
                        output_tail,
                        stdout,
                        stderr,
                        output.status.to_string(),
                    )
                } else if let Some(message) = learn_project_error(&stdout) {
                    (
                        format!("headroom learn failed for {project_name}."),
                        false,
                        Some(message.to_string()),
                        output_tail,
                        stdout,
                        stderr,
                        output.status.to_string(),
                    )
                } else {
                    (
                        format!("headroom learn completed for {project_name}."),
                        true,
                        None,
                        output_tail,
                        stdout,
                        stderr,
                        output.status.to_string(),
                    )
                }
            } else {
                let fail_tail = if output_tail.is_empty() {
                    "No output captured.".to_string()
                } else {
                    output_tail.join("\n")
                };
                let exit_code_str = output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".into());
                let signal_num: Option<i32> = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        output.status.signal()
                    }
                    #[cfg(not(unix))]
                    {
                        None
                    }
                };
                // First non-empty line of stderr (or stdout if stderr empty),
                // truncated, used both in the message and the fingerprint so
                // events group by failure mode instead of the capture-site stack.
                let signature_source = if !stderr.trim().is_empty() {
                    stderr.as_str()
                } else {
                    stdout.as_str()
                };
                // Same normalization as the exit-0 branch above, and for the
                // same reason: when upstream's first stderr line is the
                // command-shaped reason, the resolved CLI path in it would
                // split one failure class per machine. A no-op on any line that
                // is not command-shaped.
                // The marker line's reason sits on the NEXT line, so join it in
                // when the first line ends at its dangling colon -- but only
                // for stderr. `signature_source` falls back to stdout when
                // stderr is empty, and stdout echoes written memory files back
                // verbatim (see `learn_step_label`): that is the user's project
                // content and must never reach a Sentry title.
                let signature_head = if stderr.trim().is_empty() {
                    signature_source
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("no output")
                        .to_string()
                } else {
                    learn_failure_signature_source(signature_source)
                };
                let signature = learn_failure_signature(&signature_head);
                // Redacted before Sentry sees them: the agent CLI's stderr on an
                // auth failure is exactly where a key can appear, and one
                // `sk-ant-…` costs the WHOLE field to the scrubber (RUST-BC's
                // stderr arrived `[Filtered]`, so the failure could not be
                // diagnosed at all). `stdout_head` stays raw and stays scrubbed:
                // it echoes the user's memory files, which we do not want
                // readable in Sentry even when it survives.
                let stderr_head = crate::tool_manager::redact_sensitive(
                    &stderr.chars().take(2000).collect::<String>(),
                );
                // Never the bytes, only the shape: enough to tell "the CLI
                // printed nothing" from "it printed and still failed".
                let stdout_line_count = stdout.lines().count() as u64;
                let stderr_tail = crate::state::tail_lines(&stderr, 32).join("\n");
                let cli_path_str = cli_path
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "not_found".into());
                let summary_msg =
                    format!("headroom learn failed (exit={exit_code_str}) {signature}");
                let fingerprint: [&str; 3] =
                    ["headroom_learn", exit_code_str.as_str(), signature.as_str()];
                // Defense in depth against a TOCTOU race: the path can become
                // unreadable between the pre-flight read_dir check and the CLI
                // run. Click reports that as exit 2 with "is not readable" — a
                // user-environment condition, not an app bug, so don't report it.
                //
                // The agent CLI having no signed-in session is the same class
                // (RUST-B6), as is its plan hitting a usage limit (RUST-BF).
                // Matched against the whole stderr rather than the signature:
                // upstream's marker line ends before the child's diagnosis,
                // which can land several lines further down.
                // Never the model's dumped answer, though (see
                // `learn_failure_diagnosis`).
                let diagnosis = learn_failure_diagnosis(&stderr);
                let agent_not_signed_in = learn_failure_is_agent_auth(diagnosis);
                let agent_limit_line =
                    learn_failure_agent_limit_line(diagnosis).map(str::to_string);
                let agent_model_rejected = learn_failure_is_agent_model_rejected(diagnosis);
                let agent_api_unreachable = learn_failure_is_agent_api_unreachable(diagnosis);
                let agent_api_error_line =
                    learn_failure_agent_api_error_line(diagnosis).map(str::to_string);
                // RUST-3F: this used to read `signature.contains(...)`, which is
                // exactly the mistake the paragraph above warns about. Click
                // prints its usage banner FIRST and the diagnosis LAST:
                //
                //   Usage: headroom learn [OPTIONS]
                //   Try 'headroom learn --help' for help.
                //
                //   Error: Invalid value for '--project': Path '...' is not readable.
                //
                // so the signature is always "Usage: headroom learn [OPTIONS]"
                // and never the verdict. The suppression never fired and every
                // ejected external volume filed an event. Match the whole
                // stderr, like the three siblings below.
                let path_unreadable = diagnosis.contains("is not readable");
                let agent_unparseable = learn_failure_is_agent_unparseable_output(&stderr);
                let agent_cli_outdated = learn_failure_is_agent_cli_outdated(diagnosis);
                // Windows ending the session (a 3am update restart) killed the
                // run mid-analysis; the next scan redoes it (RUST-QK).
                let session_teardown =
                    learn_run_is_session_teardown(output.status.code(), diagnosis);
                let user_env_condition = path_unreadable
                    || session_teardown
                    || agent_cli_outdated
                    || learn_failure_is_agent_config_broken(diagnosis)
                    || learn_failure_is_agent_install_broken(diagnosis)
                    || agent_not_signed_in
                    || agent_limit_line.is_some()
                    || agent_api_error_line.is_some()
                    || agent_model_rejected
                    || agent_api_unreachable
                    || agent_unparseable;
                if !user_env_condition {
                    sentry::with_scope(
                        |scope| {
                            scope.set_tag("flow", "headroom_learn");
                            scope.set_tag("learn_agent", agent.as_tag());
                            scope.set_tag("exit_code", &exit_code_str);
                            scope.set_extra("exit_status", output.status.to_string().into());
                            scope.set_extra(
                                "signal",
                                signal_num
                                    .map(|s| s.to_string().into())
                                    .unwrap_or(serde_json::Value::Null),
                            );
                            // STDERR ONLY. `fail_tail` is the tail of stdout
                            // MERGED with stderr, and stdout echoes the user's
                            // memory files back verbatim -- RUST-B7 shipped a
                            // user's CLAUDE.md, and on another host their
                            // database passwords, into Sentry through these
                            // two extras. The reason for a failure is always on
                            // stderr; stdout only ever carried the banner and
                            // the user's own project content.
                            scope.set_extra(
                                "stderr_tail_redacted",
                                crate::tool_manager::redact_sensitive(&stderr_tail).into(),
                            );
                            scope.set_extra("stderr_head_redacted", stderr_head.into());
                            scope.set_extra("stdout_lines", stdout_line_count.into());
                            scope.set_extra("cli_path", cli_path_str.into());
                            scope.set_extra("project_name", project_name.to_string().into());
                            scope.set_fingerprint(Some(fingerprint.as_slice()));
                        },
                        || {
                            sentry::capture_message(&summary_msg, sentry::Level::Error);
                        },
                    );
                }
                // A missing agent session has a remedy the user can act on;
                // the raw exit status and output tail do not name it.
                let user_error = if agent_not_signed_in {
                    learn_agent_auth_hint(analysis_agent)
                } else if let Some(line) = &agent_limit_line {
                    learn_agent_limit_hint(analysis_agent, line)
                } else if let Some(line) = &agent_api_error_line {
                    learn_agent_api_error_hint(analysis_agent, line)
                } else if agent_api_unreachable {
                    learn_agent_api_unreachable_hint(analysis_agent)
                } else if agent_unparseable {
                    learn_agent_unparseable_output_hint(analysis_agent)
                } else if agent_cli_outdated {
                    learn_agent_cli_outdated_hint(analysis_agent)
                } else if learn_failure_is_agent_timeout(diagnosis) {
                    learn_agent_timeout_hint(analysis_agent)
                } else {
                    format!(
                        "headroom learn exited with {}.\n{}",
                        output.status, fail_tail
                    )
                };
                let user_summary = if agent_not_signed_in {
                    format!("headroom learn needs a signed-in agent for {project_name}.")
                } else if agent_limit_line.is_some() {
                    format!("headroom learn hit the agent's usage limit for {project_name}.")
                } else if agent_api_error_line.is_some() {
                    format!("headroom learn could not reach the agent's API for {project_name}.")
                } else if agent_unparseable {
                    format!("headroom learn could not read the analysis for {project_name}.")
                } else if agent_cli_outdated {
                    format!("headroom learn needs a newer agent CLI for {project_name}.")
                } else {
                    format!("headroom learn failed for {project_name}.")
                };
                (
                    user_summary,
                    false,
                    Some(user_error),
                    output_tail,
                    stdout,
                    stderr,
                    output.status.to_string(),
                )
            }
        }
        Err(err) => {
            // App Control refusing the venv's exe is machine policy, already
            // counted once per session by the start path (RUST-G0); RUST-T1.
            if !is_windows_app_control_block(&err.to_string()) {
                sentry::capture_message(
                    &format!("headroom learn spawn failed: {err}"),
                    sentry::Level::Error,
                );
            }
            (
                format!("headroom learn failed for {project_name}."),
                false,
                Some(format!("Could not start headroom learn: {err}")),
                Vec::new(),
                String::new(),
                String::new(),
                "spawn_error".to_string(),
            )
        }
    };

    let log_path = state.tool_manager.headroom_learn_log_path(run_id);
    let log_content = format!(
        "[{}] headroom learn --agent {} (target={})\nstatus: {}\n\n--- stdout ---\n{}\n\n--- stderr ---\n{}\n",
        Utc::now().to_rfc3339(),
        match agent {
            LearnAgent::Claude => "claude",
            LearnAgent::Codex => "codex",
            LearnAgent::Opencode => "opencode",
            LearnAgent::Grok => "grok",
        },
        run_id,
        status_copy,
        stdout,
        stderr
    );
    // The log's mtime is also the project's last-run timestamp. Publish the
    // new timestamp only with a complete log, even on a full disk.
    if let Err(err) = client_adapters::atomic_write(&log_path, log_content.as_bytes()) {
        log::info!("Could not save headroom learn log: {err}");
    }

    HeadroomLearnRunResult {
        success,
        summary,
        error,
        output_tail,
    }
}

/// Usage this high gets its reset time, in the tray menu and the Claude Code
/// statusline.
pub(crate) const TRAY_USAGE_RESET_SHOWN_AT_PERCENT: f64 = 80.0;

fn tray_savings_line(today: TraySavingsToday) -> String {
    format!(
        "Saved today: ${:.2}, {} tokens",
        today.usd,
        tool_manager::compact_token_count(today.tokens)
    )
}

/// One line per plan, as last reported: Claude from the
/// `anthropic-ratelimit-unified-*` headers or the usage fetch, Codex from
/// `x-codex-*`, both kept across launches. A window whose reset time has
/// passed is back at 0; a plan with nothing reported gets no line.
fn tray_usage_lines(
    claude: Option<ClaudePlanUsage>,
    codex: Option<Vec<LabeledPlanWindow>>,
    now: i64,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(claude) = claude {
        let windows = [
            ("5h".to_string(), claude.five_hour),
            ("week".to_string(), claude.seven_day),
        ];
        lines.extend(plan_usage_line(
            "Claude",
            windows.into_iter().filter_map(|(l, w)| Some((l, w?))),
            now,
        ));
    }
    if let Some(codex) = codex {
        lines.extend(plan_usage_line(
            "Codex",
            codex.into_iter().map(|w| (w.label, w.window)),
            now,
        ));
    }
    lines
}

/// Codex's windows from a captured snapshot, its weekly one labelled "week".
fn codex_plan_windows(codex: &CodexRateLimitSnapshot) -> Vec<LabeledPlanWindow> {
    [&codex.primary, &codex.secondary]
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let label = match w.window_minutes? {
                10_080 => "week".to_string(),
                minutes => w
                    .window_label
                    .clone()
                    .unwrap_or_else(|| format!("{minutes}m")),
            };
            Some(LabeledPlanWindow {
                label,
                window: PlanWindow {
                    used_percent: w.used_percent,
                    resets_at: codex.captured_at + w.seconds_until_reset?,
                },
            })
        })
        .collect()
}

fn plan_usage_line(
    plan: &str,
    windows: impl Iterator<Item = (String, PlanWindow)>,
    now: i64,
) -> Option<String> {
    let parts: Vec<String> = windows
        .map(|(label, window)| {
            // Whole percents, cut not rounded, as the statusline shows them.
            let used = if now >= window.resets_at {
                0.0
            } else {
                window.used_percent.clamp(0.0, 100.0).trunc()
            };
            if used < TRAY_USAGE_RESET_SHOWN_AT_PERCENT {
                return format!("{label} {used:.0}%");
            }
            let resets = chrono::DateTime::from_timestamp(window.resets_at, 0)
                .map(|at| at.with_timezone(&Local))
                .map(|at| {
                    let format = if window.resets_at - now < 86_400 {
                        "%H:%M"
                    } else {
                        "%a %H:%M"
                    };
                    at.format(format).to_string()
                })
                .unwrap_or_default();
            format!("{label} {used:.0}% (resets {resets})")
        })
        .collect();
    (!parts.is_empty()).then(|| format!("{plan} usage: {}", parts.join(", ")))
}

/// Sets the savings line and puts `usage` under it as disabled items,
/// replacing the ones `items` holds. Reuses them while the count holds, so
/// the open menu updates in place instead of jumping.
/// A tray update that failed because the event loop is gone: the app is
/// quitting, or the main thread died, which the panic hook already reported
/// (RUST-PE then RUST-PF on one Windows host: softbuffer's GDI assert, then
/// every tray update; RUST-PG). Nothing left for the tray loop to report.
fn tray_update_failure_level(err: &tauri::Error) -> log::Level {
    let event_loop_gone = matches!(err, tauri::Error::FailedToReceiveMessage)
        || (matches!(err, tauri::Error::Runtime(_))
            && err.to_string().contains("failed to send message"));
    if event_loop_gone {
        log::Level::Info
    } else {
        log::Level::Warn
    }
}

fn update_tray_menu_info(
    app: &AppHandle,
    savings: &str,
    usage: &[String],
    items: &mut Vec<tauri::menu::MenuItem<tauri::Wry>>,
) -> tauri::Result<()> {
    let (Some(menu), Some(savings_item)) = (TRAY_MENU.get(), TRAY_SAVINGS_ITEM.get()) else {
        return Ok(());
    };
    savings_item.set_text(savings)?;
    if items.len() != usage.len() {
        for item in items.drain(..) {
            menu.remove(&item)?;
        }
        for (i, line) in usage.iter().enumerate() {
            let item = tauri::menu::MenuItem::new(app, line, false, None::<&str>)?;
            menu.insert(&item, i + 1)?;
            items.push(item);
        }
        return Ok(());
    }
    for (item, line) in items.iter().zip(usage) {
        item.set_text(line)?;
    }
    Ok(())
}

/// The tray's pause/resume item, kept here so the tray updater loop can flip its
/// label. `TrayIcon` has no menu getter.
static TRAY_PAUSE_ITEM: std::sync::OnceLock<tauri::menu::MenuItem<tauri::Wry>> =
    std::sync::OnceLock::new();
/// Whether the signed-in account can refer friends (the server sent it a
/// referral code). Written by every pricing refresh, read by the tray loop.
pub(crate) static TRAY_REFERRAL_AVAILABLE: AtomicBool = AtomicBool::new(false);

/// Shows the tray's invite item exactly while the account can refer, so a free
/// user is never offered an invite they cannot send. `item` is the one shown.
fn sync_tray_invite_item(
    app: &AppHandle,
    item: &mut Option<tauri::menu::MenuItem<tauri::Wry>>,
) -> tauri::Result<()> {
    let Some(menu) = TRAY_MENU.get() else {
        return Ok(());
    };
    match (TRAY_REFERRAL_AVAILABLE.load(Ordering::Relaxed), item.take()) {
        (true, None) => {
            let invite = tauri::menu::MenuItem::with_id(
                app,
                "invite",
                "Invite friends, get a free month",
                true,
                None::<&str>,
            )?;
            let after_pause = menu
                .items()?
                .iter()
                .position(|existing| existing.id() == "pause")
                .map_or(0, |pos| pos + 1);
            menu.insert(&invite, after_pause)?;
            *item = Some(invite);
        }
        (false, Some(shown)) => menu.remove(&shown)?,
        (_, unchanged) => *item = unchanged,
    }
    Ok(())
}

/// The tray menu and its savings line, for `update_tray_menu_info`.
static TRAY_MENU: std::sync::OnceLock<tauri::menu::Menu<tauri::Wry>> = std::sync::OnceLock::new();
static TRAY_SAVINGS_ITEM: std::sync::OnceLock<tauri::menu::MenuItem<tauri::Wry>> =
    std::sync::OnceLock::new();

/// The libraries libappindicator-sys tries, in its order. When none loads it
/// panics, which killed every launch on a Linux without one (RUST-VQ: CachyOS).
#[cfg(any(target_os = "linux", all(test, unix)))]
const APPINDICATOR_LIBRARIES: [&str; 4] = [
    "libayatana-appindicator3.so.1",
    "libappindicator3.so.1",
    "libayatana-appindicator3.so",
    "libappindicator3.so",
];

#[cfg(any(target_os = "linux", all(test, unix)))]
fn any_library_loads(names: &[&str]) -> bool {
    names.iter().any(|name| {
        let Ok(name) = std::ffi::CString::new(*name) else {
            return false;
        };
        // Left open: the tray's own loader opens the same library next, and
        // unloading a GObject library is not safe.
        // SAFETY: `name` is a valid C string; the handle is only null-checked.
        !unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY) }.is_null()
    })
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    // Same as a GNOME without the AppIndicator extension: no icon, the window
    // and a relaunch still work. Every tray consumer handles a missing tray.
    #[cfg(target_os = "linux")]
    if !any_library_loads(&APPINDICATOR_LIBRARIES) {
        log::info!(
            "tray: neither libayatana-appindicator3 nor libappindicator3 is installed; running without a tray icon"
        );
        return Ok(());
    }
    // Opens Headroom like "show"; enabled so it reads as the menu's headline.
    let savings = tauri::menu::MenuItem::with_id(
        app,
        "savings",
        tray_savings_line(TraySavingsToday::default()),
        true,
        None::<&str>,
    )?;
    let show = tauri::menu::MenuItem::with_id(app, "show", "Show Headroom", true, None::<&str>)?;
    // Text flips to "Resume Headroom" while paused, from the tray updater loop.
    let pause = tauri::menu::MenuItem::with_id(app, "pause", "Pause Headroom", true, None::<&str>)?;
    let quit = tauri::menu::MenuItem::with_id(app, "quit", "Quit Headroom", true, None::<&str>)?;
    let separator = tauri::menu::PredefinedMenuItem::separator(app)?;
    let info_separator = tauri::menu::PredefinedMenuItem::separator(app)?;
    let menu = tauri::menu::Menu::with_items(
        app,
        &[&savings, &info_separator, &show, &pause, &separator, &quit],
    )?;
    let _ = TRAY_PAUSE_ITEM.set(pause.clone());
    let _ = TRAY_SAVINGS_ITEM.set(savings);
    let _ = TRAY_MENU.set(menu.clone());
    #[cfg(target_os = "macos")]
    let popup_menu = menu.clone();
    let mut tray_builder = tauri::tray::TrayIconBuilder::with_id("headroom-tray")
        .icon_as_template(false)
        .tooltip("Headroom")
        .show_menu_on_left_click(false)
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                let _ = toggle_main_window(tray.app_handle(), Some(rect));
            }

            // macOS only. With a menu attached, Windows and Linux open it
            // themselves on right-click; popping a second one here raced the
            // built-in and left the tray with no usable menu at all, so there
            // was no way to quit from the tray. macOS has no menu attached (see
            // below), so it attaches one only for the click: `show_menu` is a
            // performClick that blocks until the menu closes, drops it under the
            // icon and clears the highlight tray-icon set on mouse-down (a
            // `window.popup_menu` left the icon stuck highlighted).
            #[cfg(target_os = "macos")]
            if let TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tray.set_menu(Some(popup_menu.clone()));
                let _ = tray.with_inner_tray_icon(|inner| inner.show_menu());
                let _ = tray.set_menu(None::<tauri::menu::Menu<tauri::Wry>>);
            }
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" | "savings" => {
                if show_primary_window(app, false).unwrap_or(false) {
                    let app_bg = app.clone();
                    std::thread::spawn(move || ensure_runtime_ready_for_tray(&app_bg));
                }
            }
            "pause" => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let paused = {
                        let state: tauri::State<'_, AppState> = app.state();
                        state.runtime_is_paused()
                    };
                    let result = if paused {
                        start_headroom(app).await
                    } else {
                        pause_headroom(app).await
                    };
                    if let Err(err) = result {
                        // A quit during the resume cuts its start short (RUST-T4).
                        log_headroom_start_failure("tray pause toggle failed", &err);
                    }
                });
            }
            "invite" => {
                if show_primary_window(app, false).unwrap_or(false) {
                    let _ = app.emit("open-view", "invite");
                }
            }
            "quit" => {
                // The dashboard asks first. Onboarding and the terms gate
                // have no dialog; checking them first keeps the window from
                // flashing up before the quit.
                let state = app.state::<AppState>();
                if tray_quit_may_hand_off(*TRAY_QUIT_HANDED_OFF_AT.lock())
                    && quit_strands_sessions(&state)
                    && onboarding_complete(app)
                    && state.accepted_terms_version() >= state::REQUIRED_TERMS_VERSION
                    && show_primary_window(app, false).unwrap_or(false)
                {
                    *TRAY_QUIT_HANDED_OFF_AT.lock() = Some(std::time::Instant::now());
                    let _ = app.emit("open-view", "confirm-quit");
                } else {
                    exit_headroom(app);
                }
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(icon.clone());
    }
    // macOS 27 opens an NSStatusItem's attached menu on ANY click, before
    // tray-icon's click overlay sees it, so `show_menu_on_left_click(false)`
    // stopped working and a left click showed the menu instead of the
    // dashboard. Attach it everywhere else; macOS opens it on right-click above.
    #[cfg(not(target_os = "macos"))]
    {
        tray_builder = tray_builder.menu(&menu);
    }

    // tray-icon uses File::create on predictable PNG names, including on
    // every icon update. Its /tmp/tray-icon fallback can belong to another
    // user (RUST-YS) or contain links to files we must never truncate.
    #[cfg(target_os = "linux")]
    {
        let Some(base) = dirs::runtime_dir().or_else(dirs::cache_dir) else {
            log::info!("tray: no per-user icon directory; running without a tray icon");
            return Ok(());
        };
        let tray_builder = tray_builder.temp_dir_path(base.join("Headroom/tray-icon"));
        if let Err(err) = tray_builder.build(app) {
            log::info!("tray: could not create the tray icon ({err}); running without a tray icon");
        }
    }
    #[cfg(not(target_os = "linux"))]
    tray_builder.build(app)?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayRuntimeVisual {
    Off,
    Booting,
    Running,
    Paused,
    Unhealthy,
    Disconnected,
    /// The pricing gate's full bypass: the backend is stopped on purpose and
    /// traffic goes direct, so nothing is broken and nothing is restarting.
    Gated,
}

struct TrayRuntimeIcons {
    off: tauri::image::Image<'static>,
    paused: tauri::image::Image<'static>,
    running_rgba: Vec<u8>,
    running_dims: (u32, u32),
    booting_frames: Vec<tauri::image::Image<'static>>,
}

fn debounced_tray_runtime_visual(
    raw_visual: TrayRuntimeVisual,
    last_non_booting: Option<TrayRuntimeVisual>,
    unhealthy_streak: &mut u8,
) -> TrayRuntimeVisual {
    const UNHEALTHY_DEBOUNCE_TICKS: u8 = 8;

    if raw_visual == TrayRuntimeVisual::Unhealthy {
        *unhealthy_streak = unhealthy_streak.saturating_add(1);
        if *unhealthy_streak < UNHEALTHY_DEBOUNCE_TICKS
            && matches!(
                last_non_booting,
                Some(TrayRuntimeVisual::Running) | Some(TrayRuntimeVisual::Disconnected)
            )
        {
            return last_non_booting.expect("checked Some above");
        }
        return TrayRuntimeVisual::Unhealthy;
    }

    *unhealthy_streak = 0;
    raw_visual
}

/// The tray state `runtime` reads as, before debouncing. `backend_answers`
/// re-probes the backend directly and runs only on a missed proxy probe.
fn tray_raw_visual(
    runtime: &crate::models::RuntimeStatus,
    connector_enabled: bool,
    backend_answers: impl FnOnce() -> bool,
) -> TrayRuntimeVisual {
    let connected = if connector_enabled {
        TrayRuntimeVisual::Running
    } else {
        TrayRuntimeVisual::Disconnected
    };
    if runtime.running {
        connected
    } else if runtime.starting {
        TrayRuntimeVisual::Booting
    } else if runtime.paused {
        TrayRuntimeVisual::Paused
    } else if runtime.bypassed {
        // The gate stopped the backend on purpose, so both probes miss. Not
        // Paused: its Resume clears the bypass only for the next pricing poll
        // to set it again.
        TrayRuntimeVisual::Gated
    } else if runtime.installed && !runtime.proxy_reachable {
        // The fast reachability probe (1.5s via the 6767 intercept) missed,
        // but it flaps on transient upstream-connectivity blips and brief
        // backend busyness (compression / embedding) while the process is
        // perfectly alive. Mirror the watchdog's tolerance instead of
        // immediately flashing "proxy unreachable, attempting restart":
        // re-probe the backend /readyz directly, and treat an `ok` or
        // upstream-only-503 outcome as healthy (the process is fine; only the
        // cached upstream probe is down). Only a genuinely non-answering
        // backend shows Unhealthy. This probe runs only on the rare
        // !proxy_reachable tick, so its cost is off the happy path.
        if backend_answers() {
            connected
        } else {
            TrayRuntimeVisual::Unhealthy
        }
    } else {
        TrayRuntimeVisual::Off
    }
}

/// When the user last switched a connector off in the app.
static LAST_USER_CONNECTOR_DISABLE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Whether a tray move into Disconnected from `last_non_booting` deserves the
/// "your coding tools were disconnected" notification. Not when the user just
/// switched their last connector off: they are looking at the window where
/// they did it. The window covers the loop's lag in noticing (a 2s connector
/// re-check plus a 5s idle tick); a real disconnect inside it still changes
/// the icon and tooltip, it only goes unannounced.
///
/// Nor while the clients are unwired from an unidentified 6767 holder:
/// reconnecting would route them to that listener, and the port-reclaim
/// rewire brings them back on its own.
///
/// Nor while Headroom cannot read its own data folder: the setup state then
/// loads as the empty default, which reads as every client disconnected. The
/// Home banner names the real cause (`env_fault`).
fn disconnect_notice_due(last_non_booting: Option<TrayRuntimeVisual>) -> bool {
    const USER_DISABLE_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
    last_non_booting == Some(TrayRuntimeVisual::Running)
        && !client_adapters::clients_unwired_for_port_holder()
        && !env_fault::state_unreadable()
        && !LAST_USER_CONNECTOR_DISABLE
            .lock()
            .is_some_and(|at| at.elapsed() < USER_DISABLE_WINDOW)
}

fn spawn_tray_runtime_icon_updater(app: AppHandle) {
    let icons = match build_tray_runtime_icons() {
        Ok(icons) => icons,
        Err(err) => {
            sentry::capture_message(
                &format!("failed to build runtime tray icons: {err}"),
                sentry::Level::Warning,
            );
            return;
        }
    };

    std::thread::spawn(move || {
        let mut frame_index = 0usize;
        let mut last_non_booting: Option<TrayRuntimeVisual> = None;
        let mut last_displayed_dollars: Option<u32> = None;
        // Live savings pulse (RC-only): tokens seen at the previous tick, the
        // countdown of accent-tinted frames still to draw, and whether the
        // last tick drew one (so the next tick restores the plain icon fast).
        let pulse_enabled = live_savings_pulse_enabled();
        let mut last_seen_tokens: Option<u64> = None;
        let mut pulse_frames_left: usize = 0;
        let mut pulse_drawn_last_tick = false;
        let mut tip_dot_drawn = false;
        let mut last_tooltip: Option<String> = None;
        let mut last_pause_label: Option<&str> = None;
        let mut last_menu_info: Option<(String, Vec<String>)> = None;
        let mut usage_items: Vec<tauri::menu::MenuItem<tauri::Wry>> = Vec::new();
        let mut invite_item: Option<tauri::menu::MenuItem<tauri::Wry>> = None;
        let mut unhealthy_streak: u8 = 0;
        let mut last_connector_check = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(60))
            .unwrap_or_else(std::time::Instant::now);
        let mut cached_connector_enabled: bool = client_adapters::is_claude_code_enabled()
            || client_adapters::any_gate_exempt_client_enabled();

        loop {
            // Quitting stops the backend on purpose, which this loop would
            // otherwise read as the connector dropping out and announce with a
            // "Headroom is disconnected" notification on the way out the door.
            if SHUTTING_DOWN.load(Ordering::Acquire) {
                return;
            }
            // Re-check connectors at most every ~2s, regardless of whether the
            // tick rate is booting-fast (260ms) or idle-slow (1500ms). Time-based
            // instead of tick-count based so the cadence stays correct across the
            // adaptive sleep below. "Connected" means any supported connector
            // (Claude Code or Codex) is routing through Headroom.
            if last_connector_check.elapsed() >= std::time::Duration::from_secs(2) {
                cached_connector_enabled = client_adapters::is_claude_code_enabled()
                    || client_adapters::any_gate_exempt_client_enabled();
                last_connector_check = std::time::Instant::now();
            }

            let raw_visual = {
                let state: tauri::State<'_, AppState> = app.state();
                tray_raw_visual(&state.runtime_status(), cached_connector_enabled, || {
                    let outcome = probe_backend_readyz_outcome_with_timeout(
                        std::time::Duration::from_secs(5),
                    );
                    outcome == "ok" || readyz_failure_is_upstream_only(&outcome)
                })
            };
            let visual =
                debounced_tray_runtime_visual(raw_visual, last_non_booting, &mut unhealthy_streak);

            // The Linux tray is optional. Losing it must not also silence
            // the only notification when a tool stops routing through us.
            if visual == TrayRuntimeVisual::Disconnected
                && disconnect_notice_due(last_non_booting)
                && !SHUTTING_DOWN.load(Ordering::Acquire)
            {
                let _ = show_notification_impl(
                    &app,
                    "Headroom",
                    "Your coding tools were disconnected. Open Headroom to reconnect them.",
                    Some("connectors".into()),
                );
            }

            let tray = app.tray_by_id("headroom-tray");
            let has_tray = tray.is_some();
            if let Some(tray) = tray {
                let today = {
                    let savings_state: tauri::State<'_, TraySessionSavings> = app.state();
                    let today = *savings_state.0.lock();
                    today
                };
                let tooltip: String = match visual {
                    TrayRuntimeVisual::Booting => "Headroom: starting".into(),
                    TrayRuntimeVisual::Running if pulse_enabled => format!(
                        "Headroom: active, {} tokens saved today",
                        tool_manager::compact_token_count(today.tokens)
                    ),
                    TrayRuntimeVisual::Running => "Headroom: active".into(),
                    TrayRuntimeVisual::Paused => {
                        "Headroom: paused, your coding tools connect directly".into()
                    }
                    TrayRuntimeVisual::Unhealthy => {
                        "Headroom: proxy not responding, restarting".into()
                    }
                    // No connector enabled at all (any_gate_exempt_client_enabled
                    // covers Codex, OpenCode and Grok), not just Claude/Codex.
                    TrayRuntimeVisual::Disconnected => "Headroom: no coding tools connected".into(),
                    TrayRuntimeVisual::Gated => {
                        "Headroom: paused by your plan, your coding tools connect directly".into()
                    }
                    TrayRuntimeVisual::Off => "Headroom: off".into(),
                };

                let pause_label = if visual == TrayRuntimeVisual::Paused {
                    "Resume Headroom"
                } else {
                    "Pause Headroom"
                };
                if last_pause_label != Some(pause_label) {
                    if let Some(item) = TRAY_PAUSE_ITEM.get() {
                        let _ = item.set_text(pause_label);
                        last_pause_label = Some(pause_label);
                    }
                }

                let codex_live = {
                    let state: tauri::State<'_, AppState> = app.state();
                    let codex = state.codex_rate_limits.lock().clone();
                    codex
                }
                .map(|snapshot| codex_plan_windows(&snapshot))
                .filter(|windows| !windows.is_empty());
                // Kept for the next launch, which has no snapshot until
                // Codex's first response.
                let codex = match codex_live {
                    Some(windows) => {
                        claude_statusline::record_codex_plan_usage(windows.clone());
                        Some(windows)
                    }
                    None => claude_statusline::codex_plan_usage(),
                };
                let menu_info = (
                    tray_savings_line(today),
                    tray_usage_lines(
                        claude_statusline::plan_usage(),
                        codex,
                        Utc::now().timestamp(),
                    ),
                );
                if last_menu_info.as_ref() != Some(&menu_info) {
                    if let Err(err) =
                        update_tray_menu_info(&app, &menu_info.0, &menu_info.1, &mut usage_items)
                    {
                        log::log!(
                            tray_update_failure_level(&err),
                            "tray menu info update failed: {err}"
                        );
                    }
                    last_menu_info = Some(menu_info);
                }
                if let Err(err) = sync_tray_invite_item(&app, &mut invite_item) {
                    log::log!(
                        tray_update_failure_level(&err),
                        "tray invite item update failed: {err}"
                    );
                }

                let mut icon_changed = false;
                match visual {
                    TrayRuntimeVisual::Booting => {
                        let icon =
                            icons.booting_frames[frame_index % icons.booting_frames.len()].clone();
                        let _ = tray.set_icon(Some(icon));
                        icon_changed = true;
                        frame_index = (frame_index + 1) % icons.booting_frames.len();
                    }
                    TrayRuntimeVisual::Running => {
                        let dollars = {
                            let d = today.usd.floor() as u32;
                            #[cfg(debug_assertions)]
                            let d = d.max(1);
                            d
                        };
                        // Blip only when saved tokens actually rose since the
                        // last tick: a request that saved nothing stays silent.
                        if pulse_enabled && last_seen_tokens.is_some_and(|t| today.tokens > t) {
                            pulse_frames_left = TRAY_PULSE_FRAMES.len();
                        }
                        last_seen_tokens = Some(today.tokens);
                        let pulse = if pulse_frames_left > 0 {
                            pulse_frames_left -= 1;
                            Some(TRAY_PULSE_FRAMES[pulse_frames_left])
                        } else {
                            None
                        };
                        let changed_visual = last_non_booting != Some(TrayRuntimeVisual::Running);
                        let changed_dollars = last_displayed_dollars != Some(dollars);
                        let tip_dot = app.state::<AppState>().tip_unseen();
                        if changed_visual
                            || changed_dollars
                            || pulse.is_some()
                            || pulse_drawn_last_tick
                            || tip_dot != tip_dot_drawn
                        {
                            let (bw, bh) = icons.running_dims;
                            let base = match pulse {
                                Some(strength) => tint_toward_accent(&icons.running_rgba, strength),
                                None => icons.running_rgba.clone(),
                            };
                            let base = if tip_dot {
                                add_badge_dot(base, bw, bh, UNREAD_DOT_RGB)
                            } else {
                                base
                            };
                            tip_dot_drawn = tip_dot;
                            let (new_rgba, new_w, new_h) =
                                build_running_with_savings(&base, bw, bh, dollars);
                            let _ = tray.set_icon(Some(tauri::image::Image::new_owned(
                                new_rgba, new_w, new_h,
                            )));
                            icon_changed = true;
                            last_displayed_dollars = Some(dollars);
                        }
                        pulse_drawn_last_tick = pulse.is_some();
                    }
                    TrayRuntimeVisual::Off => {
                        if last_non_booting != Some(TrayRuntimeVisual::Off) {
                            let _ = tray.set_icon(Some(icons.off.clone()));
                            icon_changed = true;
                        }
                    }
                    TrayRuntimeVisual::Paused => {
                        if last_non_booting != Some(TrayRuntimeVisual::Paused) {
                            let _ = tray.set_icon(Some(icons.paused.clone()));
                            icon_changed = true;
                            last_displayed_dollars = None;
                        }
                    }
                    // No red badge: that means broken, and the gate is not.
                    TrayRuntimeVisual::Gated => {
                        if last_non_booting != Some(TrayRuntimeVisual::Gated) {
                            let _ = tray.set_icon(Some(icons.paused.clone()));
                            icon_changed = true;
                            last_displayed_dollars = None;
                        }
                    }
                    TrayRuntimeVisual::Unhealthy => {
                        if last_non_booting != Some(TrayRuntimeVisual::Unhealthy) {
                            let _ = tray.set_icon(Some(icons.off.clone()));
                            icon_changed = true;
                            last_displayed_dollars = None;
                        }
                    }
                    TrayRuntimeVisual::Disconnected => {
                        if last_non_booting != Some(TrayRuntimeVisual::Disconnected) {
                            let _ = tray.set_icon(Some(icons.off.clone()));
                            icon_changed = true;
                            last_displayed_dollars = None;
                        }
                    }
                }

                // set_icon clobbers the tooltip on macOS, so re-apply whenever
                // we just swapped the icon — not only on tooltip text change.
                let tooltip_changed = last_tooltip.as_deref() != Some(tooltip.as_str());
                if icon_changed || tooltip_changed {
                    match tray.set_tooltip(Some(tooltip.as_str())) {
                        Ok(()) => last_tooltip = Some(tooltip.clone()),
                        // Windows returns E_FAIL (0x80004005) while the
                        // notification area is busy -- explorer restarting, or
                        // a shell extension holding it. Caching the tooltip
                        // anyway froze the wrong hover text until the text
                        // happened to change again; leaving `last_tooltip`
                        // stale keeps `tooltip_changed` true so the next tick
                        // retries and the failure heals itself (RUST-7P).
                        Err(err) => log::warn!("tray: set_tooltip failed: {err}"),
                    }
                }
            }
            last_non_booting = Some(visual);

            // Only transitional states need quick polling. In steady state the
            // tray icon is unchanged, and `runtime_status()` is one of the few
            // always-on paths that can still hit the local proxy / filesystem.
            let sleep = if !has_tray {
                // No icon to animate while booting.
                std::time::Duration::from_secs(5)
            } else if pulse_drawn_last_tick {
                // Mid-blip: the next frame (or the plain icon) is due now.
                std::time::Duration::from_millis(160)
            } else {
                match visual {
                    TrayRuntimeVisual::Booting => std::time::Duration::from_millis(260),
                    TrayRuntimeVisual::Unhealthy => std::time::Duration::from_millis(1500),
                    _ => std::time::Duration::from_secs(5),
                }
            };
            std::thread::sleep(sleep);
        }
    });
}

/// Busy, not wedged: response bytes through the intercept within the last 10s
/// prove the backend's event loop was alive a moment ago, so a starving
/// /readyz is not a reason to kill it. A backend that just died leaves that
/// same fresh stamp behind, though, so the stamp alone reset the strikes once
/// and delayed every crash respawn by a poll (~9s, Windows rc9 pass). A dead
/// backend refuses connections on its port; a busy one still accepts them.
fn backend_busy_not_wedged() -> bool {
    busy_not_wedged_verdict(
        proxy_intercept::backend_traffic_within(std::time::Duration::from_secs(10)),
        state::proxy_port_accepts_connection,
    )
}

/// The port probe costs up to 1s, so it only runs when there was traffic.
fn busy_not_wedged_verdict(recent_traffic: bool, port_accepts: impl FnOnce() -> bool) -> bool {
    recent_traffic && port_accepts()
}

/// Should the watchdog expect the Python proxy to be reachable right now?
///
/// All five inputs are required to be in their "ready" state for the proxy
/// to be supposed-up. Pulled out as a pure function so the truth table is
/// trivially testable — every clause is load-bearing and removing one
/// silently turns the watchdog into a thrash loop. Specifically `bypass`
/// being false matters: when the pricing gate has flipped on `proxy_bypass`
/// the Rust intercept is routing direct to api.anthropic.com, so a missing
/// Python is intentional, not a failure.
fn watchdog_should_be_up(
    installed: bool,
    paused: bool,
    starting: bool,
    upgrading: bool,
    bypass: bool,
) -> bool {
    installed && !paused && !starting && !upgrading && !bypass
}

/// Backoff schedule for the self-heal auto-resume loop after the watchdog has
/// given up and auto-paused. Keyed by the number of failed resume attempts so
/// far: 30s, 1m, 2m, then a 5m cap for all later attempts. Retries continue
/// indefinitely at the cap so a transient outage (laptop slept on battery,
/// transient network) self-heals whenever it clears, without hammering restart.
fn auto_resume_backoff(failed_attempts: u32) -> std::time::Duration {
    let secs = match failed_attempts {
        0 => 30,
        1 => 60,
        2 => 120,
        _ => 300,
    };
    std::time::Duration::from_secs(secs)
}

/// Wait before the watchdog re-downloads a lost base interpreter again: 1m,
/// 5m, 15m, then hourly. Each try may fetch the ~30 MB base, and antivirus
/// that quarantines it again would otherwise loop that download.
fn lost_base_retry_backoff(retries: u32) -> std::time::Duration {
    let mins = match retries {
        0 => 1,
        1 => 5,
        2 => 15,
        _ => 60,
    };
    std::time::Duration::from_secs(mins * 60)
}

/// Give-ups in a row whose start died before opening its port before the
/// watchdog rebuilds the runtime: the first plus the 30s, 1m and 2m retries,
/// so about four minutes of the same death.
const AUTO_REBUILD_AFTER_STRIKES: u32 = 4;

/// True when the backend's last start exited on its own before it opened its
/// port, for a reason a fresh runtime can fix. Every self-heal retry repeats
/// such a death until the runtime is replaced: a package pip lost, a truncated
/// file, a half-installed wheel, shapes the start path's targeted repairs only
/// partly name. The machine's own verdicts (endpoint protection, a denied
/// loopback socket, a port someone else holds) are left out: a rebuild
/// changes none of them and re-downloads the runtime for nothing.
pub(crate) fn startup_death_needs_rebuild(last_startup_error: Option<&str>) -> bool {
    let Some(err) = last_startup_error else {
        return false;
    };
    let key = startup_error_fingerprint_key(Some(err));
    err.contains("exited with status")
        && err.contains("before opening port")
        && !is_environmental_startup_key(key)
        && key != Some("startup_port_conflict")
}

/// Claims the watchdog's runtime rebuild once per app version, persisted in
/// `marker`: a rebuild that did not fix the runtime will not fix it on the next
/// episode or launch either, and each one re-downloads it. Refuses when the
/// marker cannot be written, since then nothing would bound it.
fn claim_auto_rebuild(marker: &std::path::Path, app_version: &str) -> bool {
    if std::fs::read_to_string(marker).is_ok_and(|claimed| claimed.trim() == app_version) {
        return false;
    }
    client_adapters::atomic_write(marker, app_version.as_bytes()).is_ok()
}

/// The auto-pause notification. "It keeps retrying, or click Resume" is the
/// wrong advice when the machine itself refuses the runtime (App Control,
/// antivirus, a denied socket): no retry gets past that, so name the cause
/// and send the user to the in-app hint that says what to change.
fn auto_pause_notification_body(startup_error: Option<&str>) -> String {
    let hint = startup_error
        .filter(|err| is_environmental_startup_key(startup_error_fingerprint_key(Some(err))))
        .and_then(state::classify_startup_error);
    match hint {
        Some(hint) => {
            let lead = hint.find(". ").map_or(hint.as_str(), |end| &hint[..=end]);
            format!("{lead} Open Headroom to see how to fix it.")
        }
        None => "Headroom couldn't restart its proxy, so requests pass through unoptimized. \
                 It keeps retrying, or open Headroom and click Resume."
            .to_string(),
    }
}

/// A backend whose upstream pool is wedged still answers /readyz, but fails
/// every request with a PoolTimeout until it restarts (user 6153 on
/// 2026-12-07: 147 of 148 Codex requests, all day). One desktop never has the
/// pool's 500 connections in use at once, so a few pool timeouts close
/// together mean a wedge, and a restart is the fix a user would make.
struct PoolWedgeWatch {
    count: u64,
    last_three: [Option<std::time::Instant>; Self::STRIKES],
    last_restart: Option<std::time::Instant>,
}

impl PoolWedgeWatch {
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);
    const STRIKES: usize = 3;
    const MIN_RESTART_GAP: std::time::Duration = std::time::Duration::from_secs(30 * 60);

    fn new(count: u64) -> Self {
        Self {
            count,
            last_three: [None; Self::STRIKES],
            last_restart: None,
        }
    }

    /// Fed the running pool-timeout count each tick; true when the backend
    /// should be restarted now.
    fn should_restart(&mut self, count: u64, now: std::time::Instant) -> bool {
        // A rolling window counts strikes on both sides of any poll boundary.
        // We only need the third newest observation to decide.
        let new_strikes = count.saturating_sub(self.count).min(Self::STRIKES as u64) as usize;
        self.count = count;
        self.last_three.rotate_left(new_strikes);
        self.last_three[Self::STRIKES - new_strikes..].fill(Some(now));
        let wedged = self.last_three[0].is_some_and(|at| now.duration_since(at) < Self::WINDOW);
        let rested = self
            .last_restart
            .is_none_or(|at| now.duration_since(at) >= Self::MIN_RESTART_GAP);
        wedged && rested
    }

    fn restarted(&mut self, now: std::time::Instant) {
        self.last_restart = Some(now);
        self.last_three.fill(None);
    }

    fn reset_strikes(&mut self, count: u64) {
        self.count = count;
        self.last_three.fill(None);
    }
}

fn restart_pool_wedge(
    state: &AppState,
    observed_pid: Option<u32>,
    pool_wedge: &mut PoolWedgeWatch,
) -> bool {
    if !state.stop_headroom_for_pool_wedge(observed_pid) {
        return false;
    }
    pool_wedge.restarted(std::time::Instant::now());
    // warn -> Sentry: one event per restart says how often this fires.
    log::warn!(
        "watchdog: stopped backend with a wedged upstream pool (PoolTimeout); starting replacement"
    );
    // Re-read the live pause and pricing gates in the normal start path,
    // since either can change during the stop.
    if let Err(err) = state.ensure_headroom_running() {
        log::info!("watchdog: restart after pool wedge failed: {err:#}");
    }
    true
}

/// Every 5s, check whether the Python proxy is actually reachable while the
/// app thinks the runtime should be up. If it isn't, try to restart via
/// `ensure_headroom_running`. After 3 consecutive failures (~15s down) we
/// give up: pause the runtime, flip `proxy_bypass=true` so the Rust intercept
/// passes traffic straight through to api.anthropic.com, and notify the user.
/// The user's client settings stay wired so Resume can bring Python back up.
fn spawn_proxy_watchdog(app: AppHandle) {
    const POLL: std::time::Duration = std::time::Duration::from_secs(5);
    const MAX_CONSECUTIVE_FAILURES: u32 = 3;
    // If a tick takes far longer than POLL of wall time, the system was
    // suspended (laptop sleep, App Nap throttle). Don't blame Python for
    // not responding to the first probe after resume — uvicorn's event
    // loop may need a beat to catch up before /readyz answers.
    const RESUME_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(30);

    std::thread::spawn(move || {
        let mut consecutive_failures: u32 = 0;
        // Wall-clock (not `Instant`) timestamp of the previous tick. On macOS
        // `Instant`/`mach_absolute_time` FREEZES while the system is asleep, so
        // a laptop that slept for minutes (common on battery) would measure as
        // only a few seconds of monotonic time and the `just_resumed` guard
        // below would never fire — the watchdog would count the sleep as 3
        // backend failures and auto-pause a perfectly healthy process. The
        // wall clock advances across sleep, so the resume gap is real.
        let mut last_tick_wall = std::time::SystemTime::now();
        // Self-heal scheduling after a give-up auto-pause. `auto_pause_next_retry`
        // is the earliest Instant at which we re-attempt a resume; `auto_pause_failed`
        // counts failed attempts to grow the backoff (see `auto_resume_backoff`).
        let mut auto_pause_next_retry: Option<std::time::Instant> = None;
        let mut auto_pause_failed: u32 = 0;
        // Re-download retries for a base interpreter lost after launch.
        let mut lost_base_next_retry: Option<std::time::Instant> = None;
        let mut lost_base_retries: u32 = 0;
        // Consecutive give-ups whose last start died before opening its port.
        let mut rebuild_strikes: u32 = 0;
        // Set after a forced kill+restart of a hung process. Prevents the
        // hung-kill path from looping forever if the new process also hangs:
        // on the second trip through MAX_CONSECUTIVE_FAILURES we fall through
        // to the permanent give-up path instead. Resets when the proxy
        // recovers so a later hang triggers another rescue attempt.
        let mut hung_kill_attempted = false;
        // Last observed wall-clock jump (sleep/suspend): when it was seen and
        // how large it was. Carried into the give-up Sentry event so triage
        // can tell post-wake episodes apart from genuine wedges.
        let mut last_wall_jump: Option<(std::time::Instant, u64)> = None;
        // Fire the one-shot Kompress model prefetch the first time we observe a
        // healthy proxy this launch. `maybe_prefetch_kompress` is itself guarded
        // and no-ops when the model is already cached; this flag just avoids
        // spawning a throwaway thread on every subsequent tick.
        let mut kompress_prefetch_spawned = false;
        // One-shot tiktoken vocab-cache seeding, deliberately NOT gated on a
        // healthy proxy: the machines that need it most are the ones whose
        // backend boot is wedged on a stalled vocab download (RUST-5D) and
        // would never reach the healthy branch.
        let mut tiktoken_prefetch_spawned = false;
        // The proxy's stdout/stderr logs were capped only at spawn, and a proxy
        // runs for days or weeks. Checked every ~5 minutes of ticks.
        let mut ticks_since_log_cap: u32 = 0;
        let mut pool_wedge = PoolWedgeWatch::new(proxy_intercept::pool_timeout_count());
        let mut last_backend_pid = None;

        loop {
            std::thread::sleep(POLL);
            if SHUTTING_DOWN.load(Ordering::Acquire) {
                return;
            }
            ticks_since_log_cap += 1;
            if ticks_since_log_cap * POLL.as_secs().max(1) as u32 >= 300 {
                ticks_since_log_cap = 0;
                let state: tauri::State<'_, AppState> = app.state();
                state.tool_manager.cap_live_proxy_logs();
            }
            let now_wall = std::time::SystemTime::now();
            let elapsed = now_wall
                .duration_since(last_tick_wall)
                .unwrap_or(std::time::Duration::ZERO);
            last_tick_wall = now_wall;
            let just_resumed = elapsed > RESUME_THRESHOLD;

            let state: tauri::State<'_, AppState> = app.state();
            let runtime = state.runtime_status();
            let pool_timeout_count = proxy_intercept::pool_timeout_count();
            let backend_changed = last_backend_pid
                .replace(runtime.headroom_pid)
                .is_some_and(|pid| pid != runtime.headroom_pid);
            if just_resumed || backend_changed {
                pool_wedge.reset_strikes(pool_timeout_count);
            }

            // Self-heal: if a previous give-up auto-paused the runtime, keep
            // trying to bring it back on a backoff instead of staying dead
            // until the user intervenes. A deliberate user pause
            // (auto_paused=false) is never retried here. We clear the pause and
            // hard-restart, then let the normal path below own the outcome:
            // it either observes the proxy recover or re-gives-up, which
            // reschedules the next retry with a longer backoff.
            if runtime.auto_paused {
                pool_wedge.reset_strikes(pool_timeout_count);
                // Not mid-upgrade: its stop_headroom would kill the proxy boot
                // validation is waiting on and roll back a good upgrade ("Retry
                // update" from the auto-paused state is exactly this). The
                // upgrade owns the lifecycle until it ends; retry after.
                let due = !state.runtime_upgrade_in_progress()
                    && auto_pause_next_retry
                        .map(|t| std::time::Instant::now() >= t)
                        .unwrap_or(true);
                if due {
                    log::info!(
                        "watchdog: auto-resume attempt (failed_attempts={auto_pause_failed}); killing wedged proxy and restarting"
                    );
                    // Replace the wedged child outright — `resume_runtime` ->
                    // `ensure_headroom_running` no-ops on an alive-but-hung
                    // process (try_wait says running), so a plain resume can't
                    // fix it. stop_headroom SIGKILLs the group and reaps orphans.
                    state.stop_headroom();
                    consecutive_failures = 0;
                    hung_kill_attempted = false;
                    if let Err(err) = state.resume_runtime() {
                        // resume_runtime already cleared the auto_paused flag;
                        // the normal path will re-give-up and reschedule.
                        log::info!("watchdog: auto-resume resume_runtime failed: {err:#}");
                    }
                    auto_pause_next_retry = None;
                }
                continue;
            }

            if !tiktoken_prefetch_spawned && runtime.installed {
                tiktoken_prefetch_spawned = true;
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    let state: tauri::State<'_, AppState> = app_clone.state();
                    if let Err(err) = state.tool_manager.prefetch_tiktoken_encodings() {
                        // warn -> Sentry: fleet signal for vocab-fetch
                        // failures — but once per MACHINE, not per launch. A
                        // firewalled CDN would otherwise re-report on every
                        // start, forever.
                        let marker = state
                            .tool_manager
                            .logs_dir()
                            .join("tiktoken-prefetch.warned");
                        if marker.exists() {
                            log::info!("tiktoken prefetch failed (repeat): {err:#}");
                        } else {
                            // direct-write: Headroom's own marker; only its existence matters
                            let _ = std::fs::write(&marker, b"1");
                            log::warn!("tiktoken prefetch failed: {err:#}");
                        }
                    }
                });
            }

            // Only care when the runtime is supposed to be up: installed,
            // not paused by the user, not mid-boot, not mid-upgrade, and not
            // intentionally bypassed. When `proxy_bypass` is set the pricing
            // gate has stopped Python on purpose; the Rust intercept is
            // routing direct to api.anthropic.com, so trying to restart the
            // backend would just thrash and eventually trip the auto-pause
            // path below.
            let bypass_active = state
                .proxy_bypass
                .load(std::sync::atomic::Ordering::Acquire);
            let should_be_up = watchdog_should_be_up(
                runtime.installed,
                runtime.paused,
                runtime.starting,
                state.runtime_upgrade_in_progress(),
                bypass_active,
            );
            if !should_be_up {
                pool_wedge.reset_strikes(pool_timeout_count);
                // The failed start (or the launch) that found the base gone
                // started one re-download; if that one failed (offline, a
                // login launch before the network is up) nothing retried
                // until the next launch. A base deleted under a running
                // backend has had no first try at all.
                if !runtime.installed
                    && !state.bootstrap_progress().running
                    && state.tool_manager.base_interpreter_lost()
                {
                    let now = std::time::Instant::now();
                    match lost_base_next_retry {
                        None => lost_base_next_retry = Some(now + lost_base_retry_backoff(0)),
                        Some(at) if now >= at => {
                            state.redownload_lost_base_interpreter(&app);
                            lost_base_retries += 1;
                            lost_base_next_retry =
                                Some(now + lost_base_retry_backoff(lost_base_retries));
                        }
                        Some(_) => {}
                    }
                }
                if consecutive_failures > 0 {
                    log::debug!(
                        "watchdog: skip restart (installed={}, paused={}, starting={}, upgrading={}, bypass={}); resetting failure counter",
                        runtime.installed,
                        runtime.paused,
                        runtime.starting,
                        state.runtime_upgrade_in_progress(),
                        bypass_active
                    );
                }
                consecutive_failures = 0;
                continue;
            }

            let pool_wedged =
                pool_wedge.should_restart(pool_timeout_count, std::time::Instant::now());
            if runtime.proxy_reachable {
                consecutive_failures = 0;
                hung_kill_attempted = false;
                if auto_pause_failed > 0 {
                    pricing::report_funnel_step(&app, "runtime_auto_recovered");
                }
                // Healthy again — reset the self-heal backoff so a future
                // wedge starts its retries fresh at 30s.
                auto_pause_failed = 0;
                rebuild_strikes = 0;
                auto_pause_next_retry = None;
                lost_base_next_retry = None;
                lost_base_retries = 0;
                // End of "down episode" — re-arm Sentry capture so a future
                // crash fires a fresh event.
                WATCHDOG_DOWN_CAPTURED.store(false, Ordering::Release);
                if pool_wedged && restart_pool_wedge(&state, runtime.headroom_pid, &mut pool_wedge)
                {
                    continue;
                }
                if !kompress_prefetch_spawned {
                    kompress_prefetch_spawned = true;
                    let app_clone = app.clone();
                    std::thread::spawn(move || {
                        let state: tauri::State<'_, AppState> = app_clone.state();
                        state.maybe_prefetch_kompress();
                    });
                }
                continue;
            }

            // System resumed from sleep/throttle — give Python one POLL to
            // catch up before counting failures. Without this, the watchdog
            // probes a still-paged-out uvicorn 3× in 15s and auto-pauses a
            // process that would have recovered on its own.
            if just_resumed {
                log::info!(
                    "watchdog: probe skipped (system resumed after {elapsed:?}); resetting failure counter"
                );
                last_wall_jump = Some((std::time::Instant::now(), elapsed.as_secs()));
                consecutive_failures = 0;
                continue;
            }

            // Tolerant confirmation before counting a strike. The status
            // probe (`headroom_proxy_reachable`, 5s via the 6767 intercept)
            // can still miss on a busy backend on a contended machine while
            // it is perfectly healthy; this leg goes straight to 6768.
            // (This once compounded with a `nice`-wrapped backend, dropped
            // 2026-08-17; the tolerance stays as defense in depth, since an
            // oversubscribed box starves a default-priority process too.)
            // Re-probe the backend's /readyz directly with a 5s budget — if it
            // answers, the process is alive and merely busy, not down.
            let tolerant_outcome =
                probe_backend_readyz_outcome_with_timeout(std::time::Duration::from_secs(5));
            // A backend answers on 6768 but this process never selected a
            // port (it started as a spectator, then took 6767 over from a
            // window that died without stopping its backend). The intercept
            // forwards nothing to an unselected port and no strike is ever
            // counted, so adopt it here; ensure_headroom_running vets argv
            // before selecting.
            // /readyz's upstream HEAD can also exhaust the same pool as
            // client requests. An upstream-only 503 still allows pool
            // recovery when the intercept has separately seen strikes.
            let upstream_only = readyz_failure_is_upstream_only(&tolerant_outcome);
            if tolerant_outcome == "ok" || upstream_only {
                if !crate::backend_port::selected() {
                    if let Err(err) = state.ensure_headroom_running() {
                        log::info!("watchdog: adopting unselected backend failed: {err:#}");
                    }
                } else if pool_wedged
                    && restart_pool_wedge(&state, runtime.headroom_pid, &mut pool_wedge)
                {
                    consecutive_failures = 0;
                    hung_kill_attempted = false;
                    continue;
                }
            }
            if tolerant_outcome == "ok" {
                log::info!(
                    "watchdog: backend /readyz answered on tolerant 5s re-probe; not counting failure"
                );
                consecutive_failures = 0;
                continue;
            }
            // A 503 whose only failing check is upstream connectivity means the
            // process itself is alive and healthy — only the cached upstream
            // probe is down (network blip / sleep-wake). /readyz is a readiness
            // signal, not a liveness one; don't count it as the process dying.
            if upstream_only {
                log::info!(
                    "watchdog: backend /readyz 503 with only upstream unhealthy (transient connectivity); not counting failure"
                );
                consecutive_failures = 0;
                continue;
            }

            consecutive_failures = consecutive_failures.saturating_add(1);
            log::info!(
                "watchdog: proxy unreachable (failure {consecutive_failures}/{MAX_CONSECUTIVE_FAILURES}, bypass={bypass_active}), attempting restart"
            );

            if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                // Busy, not wedged: if the backend delivered response bytes
                // through the 6767 intercept within the last few seconds, its
                // event loop is demonstrably alive — /readyz is just starving
                // behind heavy streaming load (30+ concurrent Claude Code
                // sessions saturate the pre-upstream semaphore and the probe
                // misses its window). Force-killing here truncates every
                // in-flight SSE stream ("Connection closed mid-response"), so
                // hold off as long as bytes keep moving. A truly wedged or
                // dead backend delivers nothing and ages past the window.
                if backend_busy_not_wedged() {
                    log::info!(
                        "watchdog: probes failing but backend streamed bytes within 10s; busy not wedged, resetting counter"
                    );
                    consecutive_failures = 0;
                    continue;
                }
                // Before pausing, probe the backend directly on its loopback
                // port. `is_headroom_proxy_reachable` goes through the Rust
                // intercept on 6767, which forwards to Python on 6768 with a
                // 1.5s timeout — a slow cold-boot (ONNX embedder downloading
                // model.onnx from huggingface during lifespan startup) can
                // make 6767 time out while the backend was about to recover.
                // If the backend now answers /readyz directly, treat the 3
                // intercept failures as a transient blip rather than a dead
                // process: reset the counter and keep probing. We're already
                // 15s into the down episode, so one extra POLL of patience is
                // cheap compared to auto-pausing a process that just came up.
                // 5s budget + one retry on bare http_503: this is the probe
                // whose verdict decides a force-kill, so it gets the honest
                // budget, not the 1.5s reachability one (see
                // classify_backend_readyz / Sentry RUST-2X).
                let (backend_readyz_outcome, readyz_body) = classify_backend_readyz(|| {
                    probe_backend_readyz_with_body(std::time::Duration::from_secs(5))
                });
                if backend_readyz_outcome == "ok" {
                    log::info!(
                        "watchdog: backend /readyz answers ok after {consecutive_failures} intercept failures; skipping auto-pause and resetting counter"
                    );
                    consecutive_failures = 0;
                    continue;
                }
                // Upstream-only 503: process alive and answering, only the
                // cached upstream-connectivity probe is failing. Bypassing to
                // Anthropic routes to the same unreachable upstream and buys
                // nothing, and the process self-heals on the next 30s upstream
                // re-check — so keep it up instead of auto-pausing. Backstops
                // the same guard at the tolerant re-probe above.
                if readyz_failure_is_upstream_only(&backend_readyz_outcome) {
                    log::info!(
                        "watchdog: backend /readyz 503 (upstream-only) after {consecutive_failures} failures; process healthy, skipping auto-pause"
                    );
                    consecutive_failures = 0;
                    continue;
                }
                // Wedged backend: /readyz never responds ("timeout", the event
                // loop is held), or it 503s with a *core* component unhealthy
                // (startup/cache/memory/etc. failed to initialize), or it 503s
                // with a body we couldn't read/parse (bare "http_503" — the
                // status line came back but the body read timed out under load).
                // All three mean the process is alive and answering HTTP but not
                // ready, a state a clean restart may clear. ensure_headroom_running
                // returns Ok immediately when try_wait says the child is still
                // alive, so the three restart attempts above were all no-ops.
                // Kill the stuck process and start fresh before giving up
                // permanently. Once per down episode (hung_kill_attempted) so a
                // persistently-wedged new process doesn't loop; it falls through
                // to the give-up path below.
                if (backend_readyz_outcome == "timeout"
                    || backend_readyz_outcome == "http_503"
                    || readyz_failure_has_core_unhealthy(&backend_readyz_outcome))
                    && !hung_kill_attempted
                {
                    log::info!(
                        "watchdog: backend wedged ({backend_readyz_outcome}) after {consecutive_failures} failures; force-killing and restarting"
                    );
                    hung_kill_attempted = true;
                    // Wedges leave no diagnostics (the proxy log just goes
                    // silent), so ask the backend for a faulthandler dump of
                    // all Python threads before killing it.
                    state.dump_backend_stacks();
                    state.stop_headroom();
                    consecutive_failures = 0;
                    match state.ensure_headroom_running() {
                        Ok(()) => port_conflict::note_proxy_started(),
                        Err(err) => {
                            // Through the classifier, not the log bridge: the
                            // bridged warn carried the whole error chain (argv,
                            // ports, prior attempts) in its text, so one
                            // condition opened an issue per machine and none
                            // could be resolved (RUST-E2). This is the same
                            // "unable to keep headroom running" the launch path
                            // already classifies -- endpoint protection, a
                            // denied loopback socket and a port conflict each
                            // get their own remedy and their own issue.
                            log::info!("watchdog: hung-kill restart failed: {err:#}");
                            if !port_conflict::note_proxy_failed(&err, false) {
                                capture_headroom_start_failure("watchdog hung-kill restart", &err);
                            }
                            state.redownload_lost_base_interpreter(&app);
                        }
                    }
                    continue;
                }
                // Cold-boot rescue. "refused" means the backend port never
                // bound; combined with a tracked child that is still alive,
                // that is the signature of a process mid-cold-boot — uvicorn's
                // lifespan is synchronously pulling multi-GB model weights from
                // HuggingFace (kompress-base, ModernBERT, MiniLM) before it
                // binds. A watchdog-initiated restart spawns via
                // `start_headroom_background`, which returns before /readyz is
                // up and clears `starting` immediately, so the 15s give-up
                // clock ticks against a download that legitimately needs
                // minutes (see Sentry `proxy_unreachable_post_boot`). Hand the
                // child to the same boot-validation loop the launch path uses:
                // it waits out HF-cache growth / CPU / log activity under a
                // 600s ceiling, so a real download survives while a genuine
                // pre-bind hang still stalls out (~90s) and falls through to
                // the auto-pause below. Scoped to "refused" on purpose: a bound
                // "timeout" is the deadlock the hung-kill path already owns, and
                // a bound child would let /livez answer green and thrash this
                // loop forever.
                if backend_readyz_outcome == "refused" && state.tracked_child_alive() {
                    log::info!(
                        "watchdog: backend refused after {consecutive_failures} failures but tracked child is alive; waiting out cold boot before auto-pausing"
                    );
                    let outcome = state.wait_for_boot_validation(|_elapsed, _active| {});
                    if outcome.is_ok() {
                        log::info!(
                            "watchdog: cold boot completed (backend reachable); resetting failure counter"
                        );
                        consecutive_failures = 0;
                        hung_kill_attempted = false;
                        WATCHDOG_DOWN_CAPTURED.store(false, Ordering::Release);
                        continue;
                    }
                    log::info!(
                        "watchdog: cold-boot wait ended without reachability ({}); proceeding to auto-pause",
                        outcome.label()
                    );
                }
                // `runtime` is this tick's snapshot and the cold-boot wait
                // above can run for minutes. A user pause, pricing bypass or
                // upgrade that landed since owns the lifecycle now: giving up
                // anyway overwrote a deliberate pause with an auto-pause that
                // the self-heal then resumed without the cleared client setups.
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }
                if !watchdog_should_be_up(
                    state.tool_manager.python_runtime_installed(),
                    state.runtime_is_paused(),
                    state.runtime_is_starting(),
                    state.runtime_upgrade_in_progress(),
                    state.proxy_bypass.load(Ordering::Acquire),
                ) {
                    log::info!(
                        "watchdog: runtime paused, bypassed or upgrading during the down episode; skipping auto-pause"
                    );
                    consecutive_failures = 0;
                    hung_kill_attempted = false;
                    continue;
                }
                // info! not warn!/error!: this is the documented recovery
                // path (flip bypass, pause runtime, notify user). FileLogger
                // forwards both warn! and error! to Sentry as capture_message,
                // which would produce a payload-less duplicate of the
                // structured event built by capture_watchdog_give_up below —
                // that one already carries the exit status, log tail, and
                // backend probe.
                log::info!(
                    "watchdog: giving up after {MAX_CONSECUTIVE_FAILURES} failures; pausing runtime and bypassing to Anthropic"
                );
                // Flip bypass FIRST so the Rust intercept passes new
                // requests straight through to Anthropic instead of returning
                // 502 in the window between Python being torn down and the
                // user noticing. See proxy_intercept.rs:161 — without this,
                // every request lands on the unreachable backend branch.
                //
                // "First" means before the diagnostic capture below, not just
                // before stop_headroom: capture_watchdog_give_up re-probes the
                // backend and sleeps ~4s to sample a CPU rate, so capturing
                // first held every request on the dead-backend branch for that
                // whole window purely to decide a Sentry level. Storing the
                // flag tears nothing down, so the capture still observes the
                // same pre-teardown state.
                state
                    .proxy_bypass
                    .store(true, std::sync::atomic::Ordering::Release);
                // Capture once per down episode, BEFORE stop_headroom tears
                // down the tracked child and the proxy log handle, so the
                // exit status and log tail reflect the failure we're about
                // to recover from. `bypass_active` is the snapshot read at the
                // top of this tick, so the flip above does not change what is
                // reported.
                capture_watchdog_give_up(
                    &state,
                    consecutive_failures,
                    bypass_active,
                    backend_readyz_outcome,
                    readyz_body,
                    last_wall_jump.map(|(at, gap)| (at.elapsed().as_secs(), gap)),
                );
                state.set_runtime_paused(true);
                // Mark this as an AUTO pause (distinct from a user pause) so the
                // self-heal loop above will keep retrying and the UI shows the
                // "stopped unexpectedly" banner with a Resume button.
                state.set_runtime_auto_paused(true);
                state.stop_headroom();
                // Once per down episode. Every failed self-heal retry ends back
                // here, so a backend that never starts re-notified at 30s, 1m,
                // 2m and then every 5 minutes for as long as the app ran.
                let startup_error = state.last_startup_error.lock().clone();
                if auto_pause_failed == 0 {
                    let _ = show_notification_impl(
                        &app,
                        "Headroom paused",
                        &auto_pause_notification_body(startup_error.as_deref()),
                        Some("connectors".into()),
                    );
                    // Server-side count of machines stuck here; the way out is
                    // `runtime_auto_recovered` below, or savings landing again.
                    pricing::report_funnel_step(&app, "runtime_auto_paused");
                }
                // Last resort for a runtime that dies the same way at every
                // start: rebuild it. See `startup_death_needs_rebuild`.
                rebuild_strikes = if startup_death_needs_rebuild(startup_error.as_deref()) {
                    rebuild_strikes.saturating_add(1)
                } else {
                    0
                };
                if rebuild_strikes >= AUTO_REBUILD_AFTER_STRIKES
                    && claim_auto_rebuild(
                        &state.tool_manager.logs_dir().join("auto-rebuild.attempted"),
                        &app.package_info().version.to_string(),
                    )
                {
                    log::warn!(
                        "watchdog: backend died before opening its port on every start; \
                         rebuilding the runtime"
                    );
                    let app_clone = app.clone();
                    std::thread::spawn(move || {
                        let state: tauri::State<'_, AppState> = app_clone.state();
                        // Owns the lifecycle until it ends; the auto-resume
                        // above stands down meanwhile and restarts it after.
                        state.run_upgrade_with_ui(&app_clone, true);
                    });
                }
                // Arm the self-heal: first retry after 30s, backing off on
                // repeated failures (auto_resume_backoff). The retry runs in the
                // `runtime.auto_paused` branch at the top of the loop.
                auto_pause_next_retry =
                    Some(std::time::Instant::now() + auto_resume_backoff(auto_pause_failed));
                auto_pause_failed = auto_pause_failed.saturating_add(1);
                consecutive_failures = 0;
                continue;
            }

            // Otherwise try to bring it back. When we own no child, tear down
            // whatever holds the backend port first (identity-verified inside
            // stop_headroom) — exactly what the auto-pause self-heal does. A
            // bare ensure_headroom_running can short-circuit Ok on its own
            // (cached/laxer) reachability view and "restart" nothing, letting
            // strikes reach give-up without a single spawn attempt (RUST-53).
            if !state.tracked_child_alive() {
                // Busy, not wedged (see the give-up guard above). An ADOPTED
                // backend is untracked too, so without this it was killed on
                // strike 1 and every in-flight stream cut. Skip the respawn as
                // well: its pre-flight reclaims an orphan that misses /readyz.
                // A dead backend delivers nothing and ages past the window.
                if backend_busy_not_wedged() {
                    log::info!(
                        "watchdog: untracked backend streamed bytes within 10s; busy not wedged, resetting counter"
                    );
                    consecutive_failures = 0;
                    continue;
                }
                state.stop_headroom();
            }
            match state.ensure_headroom_running() {
                Ok(()) => port_conflict::note_proxy_started(),
                Err(err) => {
                    // info! not warn!: FileLogger forwards warn!/error! to
                    // Sentry as a payload-less capture_message. This fires on
                    // every failed retry during a down episode; the structured,
                    // actionable signal is capture_watchdog_give_up above, sent
                    // once per episode after MAX_CONSECUTIVE_FAILURES.
                    log::info!("watchdog: ensure_headroom_running failed: {err:#}");
                    // In-session retry: don't bump the launch counter.
                    port_conflict::note_proxy_failed(&err, false);
                    state.redownload_lost_base_interpreter(&app);
                }
            }
        }
    });
}

fn spawn_tray_savings_updater(app: AppHandle) {
    // The tray icon's dollar badge only redraws when the integer value
    // changes (see `changed_dollars` in `spawn_tray_runtime_icon_updater`),
    // so polling faster than the number ticks up is wasted work. 20s is
    // fast enough that the badge feels live during active traffic and slow
    // enough that `build_dashboard` runs ~3x/min instead of 12x/min.
    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
    // Samples before sleeping: the tray headline otherwise reads $0.00 for the
    // first 20s after launch.
    std::thread::spawn(move || loop {
        let state: tauri::State<'_, AppState> = app.state();
        // Drains the heartbeat too: the Home poll runs only while a window is
        // visible, so a menu-bar user uploaded their day's rows once per launch.
        // User 2157's 0.9.42 sent none for three days of 86% failed Codex
        // requests, and the stuck-host alert never saw them (2026-10-24).
        let (dashboard, pending_milestones) = state.dashboard_with_pending_milestones();
        report_pending_milestones(&state, &dashboard, &pending_milestones);
        let today_key = Local::now().format("%Y-%m-%d").to_string();
        // Both Headroom layers, matching the home chart's headline total.
        let savings = dashboard
            .hourly_savings
            .iter()
            .filter(|p| p.hour.starts_with(&today_key))
            .fold(TraySavingsToday::default(), |acc, p| TraySavingsToday {
                usd: acc.usd + p.estimated_savings_usd + p.output_savings_usd,
                tokens: acc.tokens + p.estimated_tokens_saved + p.output_tokens_saved,
            });
        let savings_state: tauri::State<'_, TraySessionSavings> = app.state();
        *savings_state.0.lock() = savings;
        let _ = app.emit("savings-today-updated", savings);
        std::thread::sleep(INTERVAL);
    });
}

fn build_tray_runtime_icons() -> anyhow::Result<TrayRuntimeIcons> {
    let decoded = image::load_from_memory_with_format(
        include_bytes!("../icons/32x32.png"),
        image::ImageFormat::Png,
    )?
    .to_rgba8();
    let width = decoded.width();
    let height = decoded.height();
    let rgba = decoded.into_vec();

    let off_rgba = add_badge_dot(
        to_grayscale_strength(&rgba, 1.0),
        width,
        height,
        BROKEN_DOT_RGB,
    );
    // Paused intentionally has no badge — distinguishes "user chose off" from
    // "broken and needs attention" at a glance.
    let paused_rgba = to_grayscale_strength(&rgba, 1.0);
    let booting_base = to_grayscale_strength(&rgba, 0.5);
    let booting_90 = rotate_90_cw(&booting_base, width, height);
    let booting_180 = rotate_90_cw(&booting_90, width, height);
    let booting_270 = rotate_90_cw(&booting_180, width, height);

    Ok(TrayRuntimeIcons {
        off: tauri::image::Image::new_owned(off_rgba, width, height),
        paused: tauri::image::Image::new_owned(paused_rgba, width, height),
        running_rgba: rgba,
        running_dims: (width, height),
        booting_frames: vec![
            tauri::image::Image::new_owned(booting_base, width, height),
            tauri::image::Image::new_owned(booting_90, width, height),
            tauri::image::Image::new_owned(booting_180, width, height),
            tauri::image::Image::new_owned(booting_270, width, height),
        ],
    })
}

fn to_grayscale_strength(rgba: &[u8], strength: f32) -> Vec<u8> {
    let s = strength.clamp(0.0, 1.0);
    let mut out = rgba.to_vec();
    for pixel in out.as_chunks_mut::<4>().0 {
        let r = pixel[0] as f32;
        let g = pixel[1] as f32;
        let b = pixel[2] as f32;
        let gray = 0.299 * r + 0.587 * g + 0.114 * b;
        pixel[0] = (r * (1.0 - s) + gray * s).round() as u8;
        pixel[1] = (g * (1.0 - s) + gray * s).round() as u8;
        pixel[2] = (b * (1.0 - s) + gray * s).round() as u8;
    }
    out
}

/// Accent strengths for the tray blip, drawn last-to-first as the countdown
/// in `spawn_tray_runtime_icon_updater` falls: bright, then fading out.
const TRAY_PULSE_FRAMES: [f32; 3] = [0.2, 0.45, 0.8];

/// Blend every non-transparent pixel toward the savings-badge green.
fn tint_toward_accent(rgba: &[u8], strength: f32) -> Vec<u8> {
    const ACCENT: [f32; 3] = [80.0, 210.0, 100.0];
    let s = strength.clamp(0.0, 1.0);
    let mut out = rgba.to_vec();
    for pixel in out.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            continue;
        }
        for (channel, accent) in pixel.iter_mut().take(3).zip(ACCENT) {
            *channel = (*channel as f32 * (1.0 - s) + accent * s).round() as u8;
        }
    }
    out
}

fn rotate_90_cw(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; rgba.len()];
    let w = width as usize;
    let h = height as usize;

    for y in 0..h {
        for x in 0..w {
            let src_idx = (y * w + x) * 4;
            let dst_x = h - 1 - y;
            let dst_y = x;
            let dst_idx = (dst_y * w + dst_x) * 4;
            out[dst_idx..dst_idx + 4].copy_from_slice(&rgba[src_idx..src_idx + 4]);
        }
    }
    out
}

/// Red means broken (off, unhealthy, disconnected); blue means something new
/// waits in Activity, the macOS unread colour, so a tip never reads as a fault.
const BROKEN_DOT_RGB: [u8; 3] = [217, 76, 76];
const UNREAD_DOT_RGB: [u8; 3] = [0, 122, 255];

fn add_badge_dot(mut rgba: Vec<u8>, width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let w = width as i32;
    let h = height as i32;
    let cx = w - 5;
    let cy = 5;
    let radius = 3i32;

    for y in 0..h {
        for x in 0..w {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= radius * radius {
                let idx = ((y as usize * width as usize) + x as usize) * 4;
                rgba[idx..idx + 3].copy_from_slice(&rgb);
                rgba[idx + 3] = 255;
            }
        }
    }

    rgba
}

fn handle_window_event(window: &Window, event: &WindowEvent) {
    match event {
        WindowEvent::Focused(false) => {
            if window.label() != "main" {
                return;
            }
            // An update install steals focus with a privilege prompt; hiding
            // underneath it strands the user mid-flow.
            // WSLg has no system tray, so a window hidden on blur had no way
            // back short of relaunching from a terminal.
            let may_hide = !INSTALLING_UPDATE.load(Ordering::Acquire)
                && !proxy_intercept::is_wsl()
                && !MAIN_WINDOW_WINDOWED.load(Ordering::Acquire);
            let window = window.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(
                    MAIN_WINDOW_BLUR_HIDE_DELAY_MS,
                ));

                // Windows derives this event from WebView2 focus, which the
                // start of every sidebar drag also takes while the window
                // stays focused. Recording there consumed the drag's origin
                // before the window moved, so no drag was ever saved
                // (0.9.40-rc.3 on win-test); only a real blur records.
                if !matches!(window.is_focused(), Ok(false)) {
                    return;
                }
                #[cfg(not(target_os = "macos"))]
                record_main_window_placement(&window);
                if may_hide && matches!(window.is_visible(), Ok(true)) {
                    let _ = window.hide();
                }
            });
        }
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            let _ = window.hide();
        }
        _ => {}
    }
}

/// Today's savings as the tray and the home chart's live figure see them:
/// both Headroom layers, sampled every 20s from the dashboard.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TraySavingsToday {
    usd: f64,
    tokens: u64,
}

struct TraySessionSavings(Mutex<TraySavingsToday>);

// Returns a (possibly wider) RGBA image with whole-dollar savings stacked
// vertically to the right of the base icon. Returns the base unchanged when
// dollars == 0.
fn build_running_with_savings(
    base: &[u8],
    base_w: u32,
    base_h: u32,
    dollars: u32,
) -> (Vec<u8>, u32, u32) {
    if dollars == 0 {
        return (base.to_vec(), base_w, base_h);
    }

    const CHAR_W: usize = 3;
    const CHAR_H: usize = 5;
    const H_MARGIN: usize = 2; // pixel gap between icon and text column

    let text = if dollars >= 1000 {
        format!("{}K", dollars / 1000)
    } else {
        dollars.to_string()
    };
    let chars: Vec<u8> = text.bytes().collect();
    let n = chars.len();

    // 2-digit values get a slightly larger gap since there's room.
    let row_gap_px: usize = if n <= 2 { 2 } else { 1 };

    // Largest dot size that fits: n*CHAR_H*dot + (n-1)*row_gap_px <= base_h
    let available = (base_h as usize).saturating_sub(n.saturating_sub(1) * row_gap_px);
    let max_dot = if n <= 2 { 3 } else { 2 };
    let dot = (available / (n * CHAR_H)).clamp(1, max_dot);

    let col_px_w = CHAR_W * dot + H_MARGIN;
    let new_w = base_w + col_px_w as u32;
    let h = base_h as usize;
    let bw = base_w as usize;
    let nw = new_w as usize;

    let mut out = vec![0u8; nw * h * 4];

    // Copy base icon into left portion.
    for y in 0..h {
        let src = y * bw * 4;
        let dst = y * nw * 4;
        out[dst..dst + bw * 4].copy_from_slice(&base[src..src + bw * 4]);
    }

    // Stack digits vertically in the right column, centred on the icon height.
    let total_h = n * CHAR_H * dot + n.saturating_sub(1) * row_gap_px;
    let y0 = h.saturating_sub(total_h) / 2;
    let x0 = bw + H_MARGIN;

    for (ci, &c) in chars.iter().enumerate() {
        let glyph = pixel_char(c);
        let cy = y0 + ci * (CHAR_H * dot + row_gap_px);
        for (row, cols) in glyph.iter().enumerate() {
            for (col, &on) in cols.iter().enumerate() {
                if on == 0 {
                    continue;
                }
                for dy in 0..dot {
                    for dx in 0..dot {
                        let px = x0 + col * dot + dx;
                        let py = cy + row * dot + dy;
                        if px < nw && py < h {
                            let i = (py * nw + px) * 4;
                            out[i] = 80;
                            out[i + 1] = 210;
                            out[i + 2] = 100;
                            out[i + 3] = 240;
                        }
                    }
                }
            }
        }
    }

    // macOS menu bars accept wide status images; everywhere else the tray
    // cell is square and the shell squashes a wide image into it, distorting
    // the icon. Pad to square so downscaling stays uniform.
    if cfg!(target_os = "macos") {
        return (out, new_w, base_h);
    }
    let side = nw.max(h);
    let mut square = vec![0u8; side * side * 4];
    let y_off = (side - h) / 2;
    for y in 0..h {
        let src = y * nw * 4;
        let dst = (y + y_off) * side * 4;
        square[dst..dst + nw * 4].copy_from_slice(&out[src..src + nw * 4]);
    }
    (square, side as u32, side as u32)
}

// Each glyph is [[col0, col1, col2]; 5 rows], top to bottom.
fn pixel_char(c: u8) -> [[u8; 3]; 5] {
    match c {
        b'0' => [[1, 1, 1], [1, 0, 1], [1, 0, 1], [1, 0, 1], [1, 1, 1]],
        b'1' => [[0, 1, 0], [1, 1, 0], [0, 1, 0], [0, 1, 0], [1, 1, 1]],
        b'2' => [[1, 1, 1], [0, 0, 1], [1, 1, 1], [1, 0, 0], [1, 1, 1]],
        b'3' => [[1, 1, 1], [0, 0, 1], [1, 1, 1], [0, 0, 1], [1, 1, 1]],
        b'4' => [[1, 0, 1], [1, 0, 1], [1, 1, 1], [0, 0, 1], [0, 0, 1]],
        b'5' => [[1, 1, 1], [1, 0, 0], [1, 1, 1], [0, 0, 1], [1, 1, 1]],
        b'6' => [[1, 1, 1], [1, 0, 0], [1, 1, 1], [1, 0, 1], [1, 1, 1]],
        b'7' => [[1, 1, 1], [0, 0, 1], [0, 0, 1], [0, 0, 1], [0, 0, 1]],
        b'8' => [[1, 1, 1], [1, 0, 1], [1, 1, 1], [1, 0, 1], [1, 1, 1]],
        b'9' => [[1, 1, 1], [1, 0, 1], [1, 1, 1], [0, 0, 1], [1, 1, 1]],
        b'K' => [[1, 0, 1], [1, 1, 0], [1, 0, 0], [1, 1, 0], [1, 0, 1]],
        _ => [[0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0], [0, 0, 0]],
    }
}

fn toggle_main_window(app: &AppHandle, anchor_rect: Option<Rect>) -> tauri::Result<()> {
    // Teardown in flight: uninstall deletes the managed runtime while we are
    // still alive, so onboarding_complete() flips false and a tray click here
    // would hide the uninstall progress and pop Get Started over a teardown the
    // user cannot dismiss. Ignore clicks once we are on the way out.
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return Ok(());
    }

    if !onboarding_complete(app) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.hide();
        }
        show_launcher_window(app)?;
        return Ok(());
    }

    hide_launcher_window(app)?;

    let Some(window) = app.get_webview_window("main") else {
        return Err(tauri::Error::WebviewNotFound);
    };

    if window.is_visible()? {
        window.hide()?;
    } else {
        show_main_window(app, anchor_rect, false)?;
        // Start/verify headroom in the background so the window appears immediately.
        let app_bg = app.clone();
        std::thread::spawn(move || ensure_runtime_ready_for_tray(&app_bg));
    }

    Ok(())
}

fn ensure_runtime_ready_for_tray(app: &AppHandle) {
    let state: tauri::State<'_, AppState> = app.state();
    if state.runtime_is_paused() {
        return;
    }
    match state.ensure_headroom_running() {
        Ok(()) => port_conflict::note_proxy_started(),
        Err(err) => {
            // The managed runtime can disappear out from under a running app
            // (disk cleanup, AV quarantine, a wiped Application Support dir), or
            // race away between the onboarding_complete gate and this call. In
            // that case ensure_headroom_running bails "managed python not found"
            // -- a recoverable not-installed state, not a startup crash, so
            // capturing it as one produced misleading Sentry noise (RUST-1M).
            // Route back to the setup window, which re-runs bootstrap to restore
            // the runtime, instead of treating it as a failed start.
            if !state.tool_manager.python_runtime_installed() {
                log::warn!(
                    "ensure_runtime_ready_for_tray: managed runtime missing; routing to setup: {err:#}"
                );
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
                let _ = show_launcher_window(app);
                return;
            }
            // Tray open is in-session (not a fresh launch); pass false so the
            // launch counter is preserved instead of double-counting clicks.
            let handled = port_conflict::note_proxy_failed(&err, false);
            if !handled {
                capture_headroom_start_failure("ensure_runtime_ready_for_tray failed", &err);
            }
        }
    }
}

fn onboarding_complete(app: &AppHandle) -> bool {
    let state: tauri::State<'_, AppState> = app.state();
    if !state.tool_manager.python_runtime_installed() {
        return false;
    }
    state.setup_wizard_satisfied()
}

#[tauri::command]
fn complete_setup_wizard(state: tauri::State<'_, AppState>) {
    state.mark_setup_wizard_complete();
}

#[tauri::command]
async fn accept_terms(app: AppHandle, version: u32) {
    // Local acceptance is the authoritative gate (works offline / pre-signin).
    {
        let state: tauri::State<'_, AppState> = app.state();
        state.mark_terms_accepted(version);
    }
    // Best-effort: tell the server now. `fetch_grace_start` is blocking, so
    // run it off the IPC thread; failures are swallowed and the value rides
    // along on the next identity push regardless.
    std::thread::spawn(move || {
        let state: tauri::State<'_, AppState> = app.state();
        crate::pricing::push_terms_acceptance(&state, version);
    });
}

fn show_main_window(
    app: &AppHandle,
    anchor_rect: Option<Rect>,
    windowed: bool,
) -> tauri::Result<()> {
    let Some(window) = app.get_webview_window("main") else {
        return Err(tauri::Error::WebviewNotFound);
    };

    // A hide without a blur (Esc, close) leaves its open's drag origin behind.
    MAIN_WINDOW_DRAG_ORIGIN.lock().take();
    let saved = user_placed_main_window_position(&window);
    MAIN_WINDOW_AT_SAVED_SPOT.store(saved.is_some(), Ordering::Release);
    if let Some(position) = saved {
        window.set_position(Position::Physical(position))?;
    } else if let Some(rect) = anchor_rect {
        position_tray_window(&window, rect)?;
    } else {
        #[cfg(target_os = "linux")]
        position_near_panel(&window)?;
    }

    // macOS stays a menu-bar popover: an accessory app has no Dock icon to
    // bring a window back from.
    let windowed = windowed && cfg!(not(target_os = "macos"));
    MAIN_WINDOW_WINDOWED.store(windowed, Ordering::Release);
    window.show()?;
    // After show(): the shell re-adds the button of a window it shows.
    #[cfg(not(target_os = "macos"))]
    let _ = window.set_skip_taskbar(!windowed);
    let _ = window.unminimize();
    window.set_focus()?;
    Ok(())
}

/// Which window a "bring Headroom up" request means: the dashboard once
/// onboarding is done, the setup launcher before. Returns true when the
/// dashboard was shown. Used by manual (re)launch, the second-instance
/// hand-off and the tray "Show" item. Manual relaunch used to raise the
/// launcher's "Get started" screen unconditionally, whose only button hides
/// the window; on Windows, where the tray icon sits behind the overflow
/// chevron, that left returning users with no visible way to the dashboard
/// (and its Upgrade button). `windowed`: see `MAIN_WINDOW_WINDOWED`.
fn show_primary_window(app: &AppHandle, windowed: bool) -> tauri::Result<bool> {
    if onboarding_complete(app) {
        hide_launcher_window(app)?;
        show_main_window(app, None, windowed)?;
        Ok(true)
    } else {
        show_launcher_window(app)?;
        Ok(false)
    }
}

fn show_launcher_window(app: &AppHandle) -> tauri::Result<()> {
    // Choke point for every "route back to setup" path (tray click, tray menu,
    // ensure_runtime_ready_for_tray, show_dashboard_window, second instance).
    // During uninstall the runtime is already gone, so all of them would raise
    // the onboarding window on top of a quitting app.
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return Ok(());
    }

    let Some(window) = app.get_webview_window("launcher") else {
        return Err(tauri::Error::WebviewNotFound);
    };

    let _ = window.center();
    window.show()?;
    let _ = window.unminimize();
    let _ = window.center();
    window.set_focus()?;
    Ok(())
}

fn hide_launcher_window(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("launcher") {
        // No is_visible() guard: NSWindow.isVisible false-negatives (miniaturized
        // window, hidden app) made the guard skip real hides, leaving the launcher
        // stuck on screen. hide() on an already-hidden window is a no-op anyway.
        window.hide()?;
    }
    Ok(())
}

/// Where the user put the dashboard on Windows and Linux, which had no way to
/// move or resize it (issue #153). macOS keeps the menu-bar popover: anchored
/// under the status item on every open, fixed size, never recorded here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, serde::Deserialize)]
#[serde(default)]
struct MainWindowPlacement {
    /// Physical outer position, set by the first sidebar drag. While None
    /// every open anchors to the tray icon.
    position: Option<(i32, i32)>,
    /// Logical inner size, None at the default size.
    size: Option<(f64, f64)>,
}

static MAIN_WINDOW_PLACEMENT: Mutex<MainWindowPlacement> = Mutex::new(MainWindowPlacement {
    position: None,
    size: None,
});
/// Whether the dashboard stands at its saved position: this open restored it,
/// or a drag put it there. False while it is anchored to the tray.
static MAIN_WINDOW_AT_SAVED_SPOT: AtomicBool = AtomicBool::new(false);
/// Opened from the Start menu or a shortcut on Windows and Linux, the
/// dashboard is a taskbar window that stays up on blur: as a tray popover it
/// vanished on the first click elsewhere, and the tray icon sits behind the
/// overflow chevron (user report). A tray open makes it a popover again.
static MAIN_WINDOW_WINDOWED: AtomicBool = AtomicBool::new(false);
/// Outer position when the user grabbed the sidebar, so a click that never
/// moved the window does not pin it away from the tray.
static MAIN_WINDOW_DRAG_ORIGIN: Mutex<Option<PhysicalPosition<i32>>> = Mutex::new(None);

#[tauri::command]
async fn start_main_window_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    let origin = window.outer_position().ok();
    note_main_window_drag_start(origin);
    window.start_dragging().map_err(|err| err.to_string())?;
    // Windows only posts the drag here, so this returns while it runs.
    #[cfg(target_os = "windows")]
    if let (Some(origin), Ok(size)) = (origin, window.outer_size()) {
        std::thread::spawn(move || snap_main_window_after_drag(&window, origin, size));
    }
    Ok(())
}

/// How close, in logical pixels, a dropped dashboard must be to a work-area
/// edge before it snaps to it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MAIN_WINDOW_SNAP_REACH: f64 = 40.0;

/// Waits for the button that started the drag to come up, then snaps the
/// dashboard to the work-area edges it was dropped near, so a drop by the
/// tray lands neatly in the bottom-right corner (user request). Linux is not
/// covered: GTK hands the move to the window manager and reports no release.
#[cfg(target_os = "windows")]
fn snap_main_window_after_drag(
    window: &tauri::WebviewWindow,
    origin: PhysicalPosition<i32>,
    origin_size: PhysicalSize<u32>,
) {
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};

    // GetAsyncKeyState reads the physical button; the drag is on the primary.
    let primary = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
        VK_RBUTTON
    } else {
        VK_LBUTTON
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while unsafe { GetAsyncKeyState(i32::from(primary)) } < 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(30));
    }
    let (Ok(position), Ok(size), Ok(scale), Ok(Some(monitor))) = (
        window.outer_position(),
        window.outer_size(),
        window.scale_factor(),
        window.current_monitor(),
    ) else {
        return;
    };
    // A click that never moved it, or a drop Windows itself tiled (maximized
    // at the top edge, Snap Layouts in a corner), which changes the size.
    if position == origin || size != origin_size {
        return;
    }
    let area = monitor.work_area();
    let target = snap_to_work_area_edges(
        MonitorBounds {
            x: area.position.x,
            y: area.position.y,
            width: i32::try_from(area.size.width).unwrap_or(i32::MAX),
            height: i32::try_from(area.size.height).unwrap_or(i32::MAX),
        },
        position,
        size,
        (MAIN_WINDOW_SNAP_REACH * scale).round() as i32,
    );
    if target != position {
        let _ = window.set_position(Position::Physical(target));
    }
}

/// Moves each axis to the nearer work-area edge, inset by the tray gap, when
/// the window lies within `reach` of it; otherwise leaves it where it is.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn snap_to_work_area_edges(
    work_area: MonitorBounds,
    position: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    reach: i32,
) -> PhysicalPosition<i32> {
    let snap = |at: i32, len: u32, start: i32, span: i32| {
        let len = i32::try_from(len).unwrap_or(i32::MAX);
        let near = start.saturating_add(TRAY_WINDOW_VERTICAL_GAP);
        let far = start
            .saturating_add(span)
            .saturating_sub(len)
            .saturating_sub(TRAY_WINDOW_VERTICAL_GAP);
        if at.abs_diff(far) <= reach.unsigned_abs() {
            far
        } else if at.abs_diff(near) <= reach.unsigned_abs() {
            near
        } else {
            at
        }
    };
    PhysicalPosition::new(
        snap(position.x, size.width, work_area.x, work_area.width),
        snap(position.y, size.height, work_area.y, work_area.height),
    )
}

/// Keeps the FIRST grab since the last focus loss: a later click that never
/// moved the window (or either half of a title-bar double-click) re-read the
/// origin at the dragged-to spot, and the drag was forgotten.
fn note_main_window_drag_start(at: Option<PhysicalPosition<i32>>) {
    if let Some(at) = at {
        MAIN_WINDOW_DRAG_ORIGIN.lock().get_or_insert(at);
    }
}

/// The saved position, while its top-left corner (the logo the user drags it
/// by) is on a connected monitor. An unplugged display falls back to the tray.
fn user_placed_main_window_position(
    window: &tauri::WebviewWindow,
) -> Option<PhysicalPosition<i32>> {
    let (x, y) = MAIN_WINDOW_PLACEMENT.lock().position?;
    window
        .available_monitors()
        .ok()?
        .into_iter()
        .map(monitor_bounds_from_monitor)
        .any(|bounds| point_within_monitor(bounds, x.saturating_add(40), y.saturating_add(40)))
        .then(|| PhysicalPosition::new(x, y))
}

#[cfg(not(target_os = "macos"))]
fn main_window_placement_path() -> std::path::PathBuf {
    storage::config_file(&storage::app_data_dir(), "window-placement.json")
}

#[cfg(not(target_os = "macos"))]
fn load_main_window_placement() -> MainWindowPlacement {
    let path = main_window_placement_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return MainWindowPlacement::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        log::warn!("window placement: unreadable, using the default: {err}");
        let _ = std::fs::copy(&path, path.with_extension("json.corrupt"));
        MainWindowPlacement::default()
    })
}

/// Runs once the dashboard has really lost focus, just before the blur hides it.
#[cfg(not(target_os = "macos"))]
fn record_main_window_placement(window: &Window) {
    // Taken first so an origin never outlives the focus it was grabbed in.
    let drag_origin = MAIN_WINDOW_DRAG_ORIGIN.lock().take();
    // Maximized (Aero Snap: dragged to the top edge) it stands at about
    // (-8,-8) at the work area's size; saved, the next launch opened a normal
    // window that size with three resize edges off-screen.
    if window.is_minimized().unwrap_or(false) || window.is_maximized().unwrap_or(false) {
        return;
    }
    let (Ok(position), Ok(size), Ok(scale)) = (
        window.outer_position(),
        window.inner_size(),
        window.scale_factor(),
    ) else {
        return;
    };
    let size = size.to_logical::<f64>(scale);
    let mut placement = MAIN_WINDOW_PLACEMENT.lock();
    let next = next_main_window_placement(
        *placement,
        MAIN_WINDOW_AT_SAVED_SPOT.load(Ordering::Acquire),
        drag_origin,
        position,
        (size.width, size.height),
        MAIN_WINDOW_DEFAULT_SIZE,
    );
    MAIN_WINDOW_AT_SAVED_SPOT.store(
        next.position == Some((position.x, position.y)),
        Ordering::Release,
    );
    if next == *placement {
        return;
    }
    *placement = next;
    if let Ok(bytes) = serde_json::to_vec(&next) {
        if let Err(err) = client_adapters::atomic_write(&main_window_placement_path(), &bytes) {
            log::warn!("window placement: saving failed: {err}");
        }
    }
}

/// While the window stands at its saved spot (`at_saved`), its position is
/// wherever it is now (a later drag, or a resize from its left or top edge).
/// Otherwise only a drag that actually moved it places it, and the saved
/// spot is kept: an open that fell back to the tray because that spot's
/// monitor was unplugged must not overwrite it with the tray's.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn next_main_window_placement(
    previous: MainWindowPlacement,
    at_saved: bool,
    drag_origin: Option<PhysicalPosition<i32>>,
    position: PhysicalPosition<i32>,
    size: (f64, f64),
    default_size: (f64, f64),
) -> MainWindowPlacement {
    let moved = drag_origin.is_some_and(|origin| origin != position);
    let size = (size.0.round(), size.1.round());
    MainWindowPlacement {
        position: if at_saved || moved {
            Some((position.x, position.y))
        } else {
            previous.position
        },
        size: (size != default_size).then_some(size),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MonitorBounds {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn position_tray_window(window: &tauri::WebviewWindow, rect: Rect) -> tauri::Result<()> {
    let scale_factor = window.scale_factor()?;
    let tray_rect = physical_rect_from_rect(rect, scale_factor);
    let window_size = window
        .outer_size()
        .unwrap_or_else(|_| PhysicalSize::new(MAIN_WINDOW_WIDTH, MAIN_WINDOW_HEIGHT));
    let monitor_bounds = resolve_monitor_bounds(window, tray_rect);
    let target = compute_tray_window_position(tray_rect, window_size, monitor_bounds);

    window.set_position(Position::Physical(target))
}

/// Linux tray backends (libappindicator/StatusNotifier) never report click
/// events or an icon rect, so `show_main_window` gets no anchor there and the
/// window stays wherever the config's `center: true` put it. Drop it into the
/// panel corner instead.
#[cfg(target_os = "linux")]
fn position_near_panel(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    let Some(monitor) = window
        .current_monitor()?
        .or_else(|| window.primary_monitor().ok().flatten())
    else {
        return Ok(());
    };
    let area = monitor.work_area();
    let work_area = MonitorBounds {
        x: area.position.x,
        y: area.position.y,
        width: i32::try_from(area.size.width).unwrap_or(i32::MAX),
        height: i32::try_from(area.size.height).unwrap_or(i32::MAX),
    };
    let window_size = window
        .outer_size()
        .unwrap_or_else(|_| PhysicalSize::new(MAIN_WINDOW_WIDTH, MAIN_WINDOW_HEIGHT));

    window.set_position(Position::Physical(compute_panel_corner_position(
        work_area,
        window_size,
    )))
}

/// Top-right of the work area (which already excludes the panel), inset by the
/// same gap the tray-anchored path uses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn compute_panel_corner_position(
    work_area: MonitorBounds,
    window_size: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let window_width = i32::try_from(window_size.width).unwrap_or(i32::MAX);
    let inset_x = work_area
        .width
        .saturating_sub(window_width)
        .saturating_sub(TRAY_WINDOW_VERTICAL_GAP)
        .max(0);

    PhysicalPosition::new(
        work_area.x.saturating_add(inset_x),
        work_area.y.saturating_add(TRAY_WINDOW_VERTICAL_GAP),
    )
}

fn physical_rect_from_rect(rect: Rect, scale_factor: f64) -> PhysicalRect {
    let (x, y) = match rect.position {
        Position::Physical(position) => (position.x, position.y),
        Position::Logical(position) => (
            (position.x * scale_factor).round() as i32,
            (position.y * scale_factor).round() as i32,
        ),
    };
    let (width, height) = match rect.size {
        tauri::Size::Physical(size) => (
            i32::try_from(size.width).unwrap_or(i32::MAX),
            i32::try_from(size.height).unwrap_or(i32::MAX),
        ),
        tauri::Size::Logical(size) => (
            (size.width * scale_factor).round() as i32,
            (size.height * scale_factor).round() as i32,
        ),
    };

    PhysicalRect {
        x,
        y,
        width,
        height,
    }
}

fn resolve_monitor_bounds(
    window: &tauri::WebviewWindow,
    tray_rect: PhysicalRect,
) -> Option<MonitorBounds> {
    let anchor_x = tray_rect.x + (tray_rect.width / 2);
    let anchor_y = tray_rect.y + (tray_rect.height / 2);

    if let Ok(monitors) = window.available_monitors() {
        if let Some(bounds) = monitors
            .into_iter()
            .map(monitor_bounds_from_monitor)
            .find(|bounds| point_within_monitor(*bounds, anchor_x, anchor_y))
        {
            return Some(bounds);
        }
    }

    window
        .current_monitor()
        .ok()
        .flatten()
        .map(monitor_bounds_from_monitor)
}

fn monitor_bounds_from_monitor(monitor: tauri::Monitor) -> MonitorBounds {
    MonitorBounds {
        x: monitor.position().x,
        y: monitor.position().y,
        width: i32::try_from(monitor.size().width).unwrap_or(i32::MAX),
        height: i32::try_from(monitor.size().height).unwrap_or(i32::MAX),
    }
}

fn point_within_monitor(bounds: MonitorBounds, x: i32, y: i32) -> bool {
    let max_x = bounds.x.saturating_add(bounds.width);
    let max_y = bounds.y.saturating_add(bounds.height);
    x >= bounds.x && x < max_x && y >= bounds.y && y < max_y
}

fn compute_tray_window_position(
    tray_rect: PhysicalRect,
    window_size: PhysicalSize<u32>,
    monitor_bounds: Option<MonitorBounds>,
) -> PhysicalPosition<i32> {
    let window_width = i32::try_from(window_size.width).unwrap_or(i32::MAX);
    let window_height = i32::try_from(window_size.height).unwrap_or(i32::MAX);
    let centered_x = tray_rect
        .x
        .saturating_add(tray_rect.width / 2)
        .saturating_sub(window_width / 2);
    let below_y = tray_rect
        .y
        .saturating_add(tray_rect.height)
        .saturating_add(TRAY_WINDOW_VERTICAL_GAP);

    if let Some(bounds) = monitor_bounds {
        let max_x = bounds
            .x
            .saturating_add(bounds.width.saturating_sub(window_width).max(0));
        let clamped_x = centered_x.clamp(bounds.x, max_x);

        let max_y = bounds
            .y
            .saturating_add(bounds.height.saturating_sub(window_height).max(0));
        let above_y = tray_rect
            .y
            .saturating_sub(window_height)
            .saturating_sub(TRAY_WINDOW_VERTICAL_GAP);
        let target_y =
            if below_y.saturating_add(window_height) <= bounds.y.saturating_add(bounds.height) {
                below_y
            } else {
                above_y.clamp(bounds.y, max_y)
            };

        return PhysicalPosition::new(clamped_x, target_y);
    }

    PhysicalPosition::new(centered_x, below_y)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::bundle_folder_accepts_writes;
    use super::client_setup_failure_is_reportable;
    #[cfg(target_os = "macos")]
    use super::ensure_launch_agent_interactive;
    use super::{agent_process_counts_from_lines, claude_sessions_touched_since};
    use super::{
        aggregate_live_learnings, app_update_notification_body, auto_resume_backoff,
        beta_channel_enabled_from, build_release_updater_config, build_watchdog_give_up_report,
        check_headroom_learn_prereqs, child_state_fingerprint_key, classify_backend_readyz,
        classify_bootstrap_failure, classify_update_check, classify_upgrade_error,
        client_setup_error_kind, compute_panel_corner_position, compute_tray_window_position,
        conflicting_openssl_dirs, count_memories_created_today, cpu_rate_indicates_burn,
        debounced_tray_runtime_visual, delete_applied_pattern_in,
        empty_live_learnings_for_projects, exe_path_resolvable, extract_llm_failure_warnings,
        fake_override, feed_failure_is_persistent, feed_pull_limit, fetch_request_bodies_from,
        fetch_transformations_feed_from, first_savings_body, format_token_count,
        give_up_startup_key, install_pending_update, is_blocked_runtime_dll_signal,
        is_disk_full_signal, is_endpoint_protection_signal, is_environmental_startup_key,
        is_loopback_socket_denied_signal, is_missing_headroom_module_signal,
        is_network_download_signal, is_port_conflict_failure, is_prerelease_version,
        is_windows_app_control_block, learn_agent_auth_hint, learn_agent_cli_outdated_hint,
        learn_agent_limit_hint, learn_agent_unparseable_output_hint, learn_analysis_agent,
        learn_failure_agent_api_error_line, learn_failure_agent_limit_line,
        learn_failure_diagnosis, learn_failure_is_agent_api_unreachable,
        learn_failure_is_agent_auth, learn_failure_is_agent_cli_outdated,
        learn_failure_is_agent_config_broken, learn_failure_is_agent_install_broken,
        learn_failure_is_agent_model_rejected, learn_failure_is_agent_unparseable_output,
        learn_failure_signature, learn_failure_signature_source, learn_step_label,
        lost_base_retry_backoff, missing_dependency_modules, noop_app_update_progress_emitter,
        normalize_learn_failure_signature, onboarding_recovery_copy, parse_live_learnings,
        parse_magic_link_auth, parse_updater_endpoint_list, pattern_matches_project,
        persistent_zero_spend, physical_rect_from_rect, read_applied_patterns_for_project,
        readyz_failed_checks_csv, readyz_failure_has_core_unhealthy,
        readyz_failure_is_upstream_only, readyz_outcome_fingerprint_key, recent_savings_days,
        resolve_release_updater_config, savings_report, select_updater_endpoints,
        snap_to_work_area_edges, startup_error_fingerprint_key, store_checked_update,
        strip_connection_noise, tail_bytes_for_sentry, take_pending_magic_link,
        upgrade_pip_network_refused, user_message_for, watchdog_should_be_up,
        zero_spend_affected_days, AppUpdateProgress, AppUpdateProgressEmitter, AvailableAppUpdate,
        BootstrapFailureKind, DailySavingsPoint, HeadroomLearnPrereqStatus,
        InstallPendingUpdateFuture, InstallableAppUpdate, LearnAgent, MonitorBounds,
        PendingAppUpdate, PhysicalRect, TrayRuntimeVisual, DEFAULT_UPDATER_ENDPOINT,
        DEFAULT_UPDATER_PUBLIC_KEY, PENDING_MAGIC_LINK,
    };
    use super::{bootstrap_capture_key, bootstrap_other_category};
    #[cfg(target_os = "macos")]
    use super::{dir_is_read_only, is_read_only_filesystem, on_other_volumes, symlink_free_exe};
    use super::{
        environmental_capture_flag, ENDPOINT_PROTECTION_CAPTURED, LOOPBACK_SOCKET_DENIED_CAPTURED,
    };
    use super::{take_fresh_notification_action, NOTIFICATION_ACTION_TTL};
    use parking_lot::Mutex;
    use serde_json::json;
    use std::sync::Arc;
    use tauri::{LogicalPosition, LogicalSize, PhysicalSize, Position, Rect, Size};

    struct FakePendingUpdate {
        metadata: AvailableAppUpdate,
        install_result: Result<(), String>,
    }

    impl InstallableAppUpdate for FakePendingUpdate {
        fn metadata(&self) -> AvailableAppUpdate {
            self.metadata.clone()
        }

        fn install(self, _progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
            Box::pin(async move { self.install_result })
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn symlink_free_exe_resolves_a_symlinked_launch_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let macos = dir.path().join("Headroom.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("bundle dirs");
        let exe = macos.join("headroom-desktop");
        std::fs::write(&exe, b"").expect("write exe");
        let bin = dir.path().join(".local/bin");
        std::fs::create_dir_all(&bin).expect("bin dir");
        let link = bin.join("headroom");
        std::os::unix::fs::symlink(&exe, &link).expect("symlink");

        // RUST-KR/KS: launched as ~/.local/bin/headroom -> the bundle binary.
        let real = exe.canonicalize().unwrap();
        assert_eq!(symlink_free_exe(&link), Some(real.clone()));
        // The re-exec'd process sees no symlink, so it never execs again.
        assert_eq!(symlink_free_exe(&real), None);
        // A symlinked directory counts too, as it does for tauri.
        let apps = dir.path().join("Applications");
        std::os::unix::fs::symlink(dir.path(), &apps).expect("dir symlink");
        let via_dir = apps.join("Headroom.app/Contents/MacOS/headroom-desktop");
        assert_eq!(symlink_free_exe(&via_dir), Some(real));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn login_launch_agent_runs_interactive_not_as_a_clamped_standard_job() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Headroom.plist");
        // auto-launch 0.5.0's LaunchAgent, byte for byte: no ProcessType, so
        // launchd ran it as a utility-clamped Standard job (RUST-86).
        let written = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
            <plist version=\"1.0\">\n  <dict>\n  <key>Label</key>\n  <string>Headroom</string>\n  \
            <key>ProgramArguments</key>\n  <array><string>/Applications/Headroom.app/Contents/MacOS/headroom-desktop</string><string>--autostart</string></array>\n  \
            <key>RunAtLoad</key>\n  <true/>\n  </dict>\n</plist>";
        std::fs::write(&path, written).expect("write plist");

        assert!(ensure_launch_agent_interactive(&path).expect("rewrite"));
        let agent = plist::Value::from_file(&path).expect("still a plist");
        let dict = agent.as_dictionary().expect("dict");
        let string = |key: &str| dict.get(key).and_then(plist::Value::as_string);
        assert_eq!(string("ProcessType"), Some("Interactive"));
        // Everything launchd needs to start the app is kept.
        assert_eq!(string("Label"), Some("Headroom"));
        assert_eq!(
            dict.get("RunAtLoad").and_then(plist::Value::as_boolean),
            Some(true)
        );
        let args: Vec<_> = dict
            .get("ProgramArguments")
            .and_then(plist::Value::as_array)
            .expect("args")
            .iter()
            .filter_map(plist::Value::as_string)
            .collect();
        assert_eq!(
            args,
            [
                "/Applications/Headroom.app/Contents/MacOS/headroom-desktop",
                "--autostart"
            ]
        );
        // Every launch runs this; once marked, it is not rewritten again.
        assert!(!ensure_launch_agent_interactive(&path).expect("idempotent"));

        // Autostart off: nothing is created.
        let missing = dir.path().join("missing.plist");
        assert!(!ensure_launch_agent_interactive(&missing).expect("no-op"));
        assert!(!missing.exists());

        // A file that does not parse is left as it is.
        let garbage = dir.path().join("garbage.plist");
        std::fs::write(&garbage, b"not a plist").expect("write");
        assert!(ensure_launch_agent_interactive(&garbage).is_err());
        assert_eq!(std::fs::read(&garbage).expect("read"), b"not a plist");
    }

    #[test]
    fn exe_path_resolvable_rejects_a_bundle_that_no_longer_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("Headroom");
        std::fs::write(&exe, b"").expect("write exe");
        assert!(exe_path_resolvable(Ok(exe.clone())));

        // The RUST-6Q shape: the .app was moved or replaced while launching, so
        // the path the process was started from no longer canonicalizes.
        std::fs::remove_file(&exe).expect("remove exe");
        assert!(!exe_path_resolvable(Ok(exe)));

        assert!(!exe_path_resolvable(Err(std::io::Error::from(
            std::io::ErrorKind::NotFound
        ))));

        // Sanity: a healthy process (this test binary) passes.
        assert!(exe_path_resolvable(std::env::current_exe()));
    }

    fn sample_available_update(version: &str) -> AvailableAppUpdate {
        AvailableAppUpdate {
            current_version: "0.2.9".into(),
            version: version.into(),
            published_at: Some("2026-04-02T12:00:00Z".into()),
            notes: Some("Bug fixes.".into()),
        }
    }

    fn daily_point(
        date: &str,
        savings_usd: f64,
        tokens_saved: u64,
        cost_usd: f64,
        tokens_sent: u64,
    ) -> DailySavingsPoint {
        DailySavingsPoint {
            date: date.into(),
            estimated_savings_usd: savings_usd,
            estimated_tokens_saved: tokens_saved,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            actual_cost_usd: cost_usd,
            total_tokens_sent: tokens_sent,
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

    #[test]
    fn savings_day_end_preserves_local_boundaries_on_both_sides_of_utc() {
        let west = chrono::FixedOffset::west_opt(7 * 3600).unwrap();
        let east = chrono::FixedOffset::east_opt(14 * 3600).unwrap();
        assert_eq!(
            crate::savings_day_end("2026-09-08", &west)
                .unwrap()
                .to_rfc3339(),
            "2026-09-09T07:00:00+00:00"
        );
        assert_eq!(
            crate::savings_day_end("2026-09-10", &east)
                .unwrap()
                .to_rfc3339(),
            "2026-09-10T10:00:00+00:00"
        );
        assert!(crate::savings_day_end("invalid", &west).is_none());
    }

    #[test]
    fn recent_savings_days_keeps_last_30_active_days_oldest_first() {
        let mut points: Vec<_> = (1..=40)
            .map(|i| daily_point(&format!("2026-06-{i:02}"), 0.5, 1_000, 1.0, 9_000))
            .collect();
        // Two idle days in the middle must not consume window slots.
        points[35] = daily_point("2026-06-36", 0.0, 0, 0.0, 0);
        points[36] = daily_point("2026-06-37", 0.0, 0, 0.0, 0);

        let days = recent_savings_days(&points);

        assert_eq!(days.len(), 30);
        assert_eq!(days.first().unwrap().date, "2026-06-09");
        assert_eq!(days.last().unwrap().date, "2026-06-40");
        assert!(days.iter().all(|d| d.tokens_saved == 1_000));
    }

    #[test]
    fn recent_savings_days_reports_the_rollup_read_cost() {
        // The server rates the input layer against spend minus read cost; it
        // needs the rollup's priced figure, and null where there is none.
        let mut exact = daily_point("2026-06-01", 7.23, 1_000, 54.48, 9_000);
        exact.cache_savings_usd = Some(324.72);
        exact.cache_read_cost_usd = Some(8.33);
        let mut legacy = daily_point("2026-06-02", 1.0, 1_000, 5.0, 9_000);
        legacy.cache_savings_usd = Some(9.0);

        let days = recent_savings_days(&[exact, legacy]);
        assert_eq!(days[0].cache_read_cost_usd, Some(8.33));
        assert_eq!(days[1].cache_read_cost_usd, None);
        let json = serde_json::to_value(&days[1]).unwrap();
        assert!(json.get("cache_read_cost_usd").unwrap().is_null());
    }

    #[test]
    fn recent_savings_days_reports_new_input_only_where_sampled() {
        // The server rates the day like the Input chip: tokens_saved over
        // tokens_saved + new_input_tokens. An unsampled day must arrive as
        // null, never 0, or it would read as "100% removed".
        let mut sampled = daily_point("2026-06-01", 1.0, 2_000, 5.0, 90_000);
        sampled.new_input_tokens = 6_000;
        let rollup = daily_point("2026-06-02", 1.0, 1_000, 5.0, 9_000);

        let days = recent_savings_days(&[sampled, rollup]);
        assert_eq!(days[0].new_input_tokens, Some(6_000));
        assert_eq!(days[0].tokens_saved, 2_000);
        assert_eq!(days[1].new_input_tokens, None);
        let json = serde_json::to_value(&days[1]).unwrap();
        assert!(json.get("new_input_tokens").unwrap().is_null());
    }

    #[test]
    fn recent_savings_days_is_empty_without_traffic() {
        let points = vec![daily_point("2026-06-01", 0.0, 0, 0.0, 0)];
        assert!(recent_savings_days(&points).is_empty());
    }

    fn dashboard_for_report(
        breakdown: Option<crate::models::SavingsBreakdown>,
    ) -> crate::models::DashboardState {
        crate::models::DashboardState {
            app_version: "test".into(),
            launch_experience: crate::models::LaunchExperience::Dashboard,
            bootstrap_complete: true,
            python_runtime_installed: true,
            lifetime_requests: 1,
            first_prompt_request_seen: true,
            lifetime_estimated_savings_usd: 307.66,
            lifetime_estimated_tokens_saved: 63_712_824,
            session_requests: 0,
            session_estimated_savings_usd: 0.0,
            session_estimated_tokens_saved: 0,
            session_savings_pct: 0.0,
            output_reduction: None,
            output_shaper_active: None,
            output_warmup: None,
            learner_progress: None,
            reread_tokens: None,
            reread_compressed_tokens: None,
            ccr_retrievals: None,
            savings_breakdown: breakdown,
            daily_savings: Vec::new(),
            hourly_savings: Vec::new(),
            savings_history_loaded: false,
            tools: Vec::new(),
            clients: Vec::new(),
            recent_usage: Vec::new(),
            required_terms_version: 1,
            accepted_terms_version: 1,
            terms_url: String::new(),
            tip_unseen: false,
        }
    }

    #[test]
    fn savings_report_withheld_until_history_hydrates() {
        // A report built before /stats-history answers would post zero rate
        // denominators, which the server stores over a previous good snapshot.
        assert!(savings_report(&dashboard_for_report(None)).is_none());
    }

    #[test]
    fn savings_report_uploads_after_history_loads_and_retries_without_token_growth() {
        use std::time::{Duration, Instant};

        let mut dashboard = dashboard_for_report(None);
        let mut reporter = crate::pricing::SavingsReporter::default();
        let mut attempts = Vec::new();
        let start = Instant::now();
        let total = dashboard.lifetime_estimated_tokens_saved;
        let mut poll = |dashboard: &crate::models::DashboardState, seconds, success| {
            reporter.report_if_due(
                total,
                false,
                start + Duration::from_secs(seconds),
                || savings_report(dashboard),
                |reported_total, snapshot| {
                    assert_eq!(reported_total, total);
                    attempts.push((seconds, snapshot.map(|s| s.total_input_tokens)));
                    success
                },
            );
        };

        poll(&dashboard, 0, true);
        dashboard.savings_breakdown = Some(crate::models::SavingsBreakdown {
            total_input_tokens: 200,
            ..Default::default()
        });
        poll(&dashboard, 5, false);
        poll(&dashboard, 10, true);
        poll(&dashboard, 65, true);
        poll(&dashboard, 665, true);
        dashboard
            .savings_breakdown
            .as_mut()
            .unwrap()
            .total_input_tokens = 500;
        poll(&dashboard, 670, true);

        assert_eq!(
            attempts,
            vec![(0, None), (5, Some(200)), (65, Some(200)), (670, Some(500))]
        );
    }

    #[test]
    fn savings_report_carries_breakdown_denominators() {
        let breakdown = crate::models::SavingsBreakdown {
            compression_savings_usd: 100.0,
            output_savings_usd: 0.0,
            tool_schema_savings_usd: 0.0,
            tool_schema_tokens_saved: 0,
            cache_savings_usd: 30.0,
            cache_read_tokens: 2_000,
            total_input_tokens: 1_000,
            total_input_cost_usd: 11.09,
            model_rates: Vec::new(),
        };
        let report =
            savings_report(&dashboard_for_report(Some(breakdown))).expect("hydrated report");
        assert_eq!(report.total_input_cost_usd, 11.09);
        assert_eq!(report.cache_savings_usd, 30.0);
        assert_eq!(report.lifetime_savings_usd, 307.66);
        assert_eq!(report.lifetime_tokens_saved, 63_712_824);
    }

    #[test]
    fn zero_spend_ignores_days_with_only_cli_filtering_savings() {
        // CLI/RTK filtering inflates the token total but never the compression
        // dollar figure (those tokens never reach a model request), so a day with
        // token savings but zero compression-USD is not an anomaly.
        let days = vec![daily_point("2026-06-16", 0.0, 5_000, 0.0, 0)];
        assert!(zero_spend_affected_days(&days, "2026-01-01", "2099-01-01").is_empty());
    }

    #[test]
    fn zero_spend_flags_compression_savings_with_no_spend() {
        // On a spend-reporting proxy (the 06-15 day proves it reports), a separate
        // compression-savings day that recorded zero spend is the genuine anomaly.
        let days = vec![
            daily_point("2026-06-15", 0.20, 9_000, 0.50, 12_000),
            daily_point("2026-06-16", 0.12, 5_000, 0.0, 0),
        ];
        assert_eq!(
            zero_spend_affected_days(&days, "2026-01-01", "2099-01-01"),
            vec!["2026-06-16"]
        );
    }

    #[test]
    fn zero_spend_suppressed_when_proxy_never_reports_spend() {
        // Old proxy that omits spend fields: every day lands at zero spend, so a
        // compression-savings day is a reporting gap, not an anomaly (RUST-3S/3V).
        let days = vec![
            daily_point("2026-06-15", 0.20, 9_000, 0.0, 0),
            daily_point("2026-06-16", 0.12, 5_000, 0.0, 0),
        ];
        assert!(zero_spend_affected_days(&days, "2026-01-01", "2099-01-01").is_empty());
    }

    #[test]
    fn zero_spend_ignores_compression_days_that_recorded_spend() {
        let days = vec![daily_point("2026-06-16", 0.12, 5_000, 0.34, 8_000)];
        assert!(zero_spend_affected_days(&days, "2026-01-01", "2099-01-01").is_empty());
    }

    #[test]
    fn zero_spend_ignores_pre_schema_cutoff_days() {
        // Pre-v6 records deserialize spend fields as 0; never flag them even when
        // the proxy otherwise reports spend (the 06-16 day).
        let days = vec![
            daily_point("2026-06-16", 0.20, 9_000, 0.50, 12_000),
            daily_point("2026-04-12", 0.12, 5_000, 0.0, 0),
        ];
        assert!(zero_spend_affected_days(&days, "2026-01-01", "2099-01-01").is_empty());
    }

    #[test]
    fn zero_spend_ignores_days_older_than_min_date() {
        // Regression (RUST-3S/3V): historical zero-spend days are immutable
        // (written by a backend that predated spend reporting) and re-fired
        // the alert on every launch. Only days >= min_date may flag.
        let days = vec![
            daily_point("2026-06-15", 0.20, 9_000, 0.50, 12_000),
            daily_point("2026-06-16", 0.12, 5_000, 0.0, 0),
            daily_point("2026-07-03", 0.08, 2_000, 0.0, 0),
        ];
        assert_eq!(
            zero_spend_affected_days(&days, "2026-07-02", "2099-01-01"),
            vec!["2026-07-03"]
        );
    }

    #[test]
    fn zero_spend_ignores_the_live_day() {
        // RUST-4S: the current day's rollup is mid-accumulation (cost/token
        // counters lag the savings accumulator), so its savings-with-zero-spend
        // is not an anomaly. Only the most recent *settled* day (< the boundary)
        // may flag; a desynced live day at/after the boundary is excluded.
        let days = vec![
            daily_point("2026-07-13", 0.20, 9_000, 0.50, 12_000),
            daily_point("2026-07-14", 0.12, 5_000, 0.0, 0),
            daily_point("2026-07-15", 0.08, 2_000, 0.0, 0),
        ];
        // Boundary = 2026-07-15 (today): 07-14 settled and flags, 07-15 excluded.
        assert_eq!(
            zero_spend_affected_days(&days, "2026-07-14", "2026-07-15"),
            vec!["2026-07-14"]
        );
    }

    #[test]
    fn zero_spend_requires_desync_to_persist_across_probes() {
        use std::time::{Duration, Instant};
        let mut first_seen = std::collections::BTreeMap::new();
        let window = Duration::from_secs(600);
        let t0 = Instant::now();

        // First sighting never fires.
        assert!(!persistent_zero_spend(
            &mut first_seen,
            &["2026-07-13"],
            t0,
            window
        ));
        // Still inside the window: no fire.
        assert!(!persistent_zero_spend(
            &mut first_seen,
            &["2026-07-13"],
            t0 + Duration::from_secs(60),
            window
        ));
        // Backend healed (day dropped out), then re-desynced: timer restarts.
        assert!(!persistent_zero_spend(&mut first_seen, &[], t0, window));
        assert!(!persistent_zero_spend(
            &mut first_seen,
            &["2026-07-13"],
            t0 + window,
            window
        ));
        // Same day still desynced a full window later: fire.
        assert!(persistent_zero_spend(
            &mut first_seen,
            &["2026-07-13"],
            t0 + window + window,
            window
        ));
    }

    #[test]
    fn exit_paths_stop_the_backend_once_per_exit() {
        // Quit stops the backend, then the RunEvent arm fires for both
        // ExitRequested and Exit. Each repeat re-ran the orphan sweep (three
        // PowerShell CIM queries on Windows) on the UI thread. A lock-held stop
        // clears `starting`, so a repeat that still ran would clear it again.
        let base_dir =
            std::env::temp_dir().join(format!("headroom-exit-stop-once-{}", uuid::Uuid::new_v4()));
        let state = crate::state::AppState::new_in(base_dir.clone()).expect("app state");
        super::EXIT_STOP_DONE.store(false, std::sync::atomic::Ordering::SeqCst);

        state.set_runtime_starting(true);
        super::stop_headroom_for_exit(&state);
        assert!(
            !state.runtime_is_starting(),
            "the first exit path stops the backend"
        );

        state.set_runtime_starting(true);
        super::stop_headroom_for_exit(&state);
        assert!(
            state.runtime_is_starting(),
            "a repeat in the same exit must not stop again"
        );
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_exit_signal_routes_to_the_exit_teardown() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        super::route_signals_to_exit(&[libc::SIGHUP], move || flag.store(true, Ordering::SeqCst));
        // Without the route, SIGHUP's default action kills this test process.
        unsafe { libc::raise(libc::SIGHUP) };
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !fired.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            fired.load(Ordering::SeqCst),
            "SIGHUP never reached the exit route"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_exit_signal_inherited_as_ignored_stays_ignored() {
        // `nohup` hands the app SIGHUP as SIG_IGN; routing it would let GLib
        // install its own handler, so a closed terminal would quit the app.
        // SIGUSR2 stands in so the SIGHUP test above cannot race this one.
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_IGN) };
        super::route_signals_to_exit(&[libc::SIGUSR2], || {});
        let still_ignored = super::signal_is_ignored(libc::SIGUSR2);
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_DFL) };
        assert!(still_ignored, "an inherited SIG_IGN was replaced");
    }

    #[test]
    fn linux_display_check_explains_empty_and_unset_displays() {
        for (x11, wayland, expected) in [
            (None, None, false),
            (Some(""), None, false),
            (None, Some(""), false),
            (Some(""), Some(""), false),
            (Some(":0"), Some(""), true),
            (Some(""), Some("wayland-0"), true),
        ] {
            let mut stderr = Vec::new();
            let configured = super::check_linux_display(
                x11.map(Into::into),
                wayland.map(Into::into),
                &mut stderr,
            );
            assert_eq!(configured, expected, "X11={x11:?}, Wayland={wayland:?}");
            if expected {
                assert!(stderr.is_empty());
            } else {
                assert!(String::from_utf8(stderr)
                    .unwrap()
                    .contains("Set DISPLAY or WAYLAND_DISPLAY"));
            }
        }
    }

    // The builder hides its path and building it requires a live GTK loop.
    // Pin the override at the call site so it cannot silently fall back to
    // the shared temporary directory on machines without XDG_RUNTIME_DIR.
    #[test]
    fn linux_tray_never_builds_in_the_shared_temp_directory() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, setup) = source.split_once("\nfn setup_tray(").unwrap();
        let (setup, _) = setup.split_once("\n}").unwrap();
        let (linux, _) = setup
            .split_once("#[cfg(not(target_os = \"linux\"))]")
            .unwrap();
        let (selection, build) = linux
            .split_once("tray_builder.temp_dir_path(base.join(")
            .expect("per-user icon path");
        let (_, missing) = selection
            .split_once("let Some(base) = dirs::runtime_dir().or_else(dirs::cache_dir) else")
            .expect("per-user base or skip the tray");
        assert!(missing.contains("return Ok(());"));
        assert!(build.contains("if let Err(err) = tray_builder.build(app)"));
    }

    #[cfg(unix)]
    #[test]
    fn tray_library_probe_skips_a_missing_library() {
        let missing = "libheadroom-no-such-library.so.1";
        assert!(!super::any_library_loads(&[missing]));
        let present = if cfg!(target_os = "macos") {
            "/usr/lib/libSystem.B.dylib"
        } else {
            "libc.so.6"
        };
        assert!(super::any_library_loads(&[missing, present]));
        assert_eq!(super::APPINDICATOR_LIBRARIES.len(), 4);
    }

    #[test]
    fn tray_visual_keeps_running_during_brief_unhealthy_probe_blips() {
        let mut unhealthy_streak = 0;

        for _ in 0..7 {
            assert_eq!(
                debounced_tray_runtime_visual(
                    TrayRuntimeVisual::Unhealthy,
                    Some(TrayRuntimeVisual::Running),
                    &mut unhealthy_streak,
                ),
                TrayRuntimeVisual::Running
            );
        }

        assert_eq!(
            debounced_tray_runtime_visual(
                TrayRuntimeVisual::Unhealthy,
                Some(TrayRuntimeVisual::Running),
                &mut unhealthy_streak,
            ),
            TrayRuntimeVisual::Unhealthy
        );
    }

    #[test]
    fn tray_visual_resets_unhealthy_streak_after_recovery() {
        let mut unhealthy_streak = 0;

        assert_eq!(
            debounced_tray_runtime_visual(
                TrayRuntimeVisual::Unhealthy,
                Some(TrayRuntimeVisual::Running),
                &mut unhealthy_streak,
            ),
            TrayRuntimeVisual::Running
        );
        assert_eq!(
            debounced_tray_runtime_visual(
                TrayRuntimeVisual::Running,
                Some(TrayRuntimeVisual::Running),
                &mut unhealthy_streak,
            ),
            TrayRuntimeVisual::Running
        );
        assert_eq!(unhealthy_streak, 0);
    }

    fn runtime_status_for_tray(json: serde_json::Value) -> crate::models::RuntimeStatus {
        let mut status = serde_json::json!({
            "platform": "macos", "supportTier": "supported", "installed": true,
            "running": false, "starting": false, "paused": false, "autoPaused": false,
            "bypassed": false, "proxyReachable": false, "headroomLearnSupported": true,
            "rtk": { "installed": false, "enabled": false, "pathConfigured": false,
                     "hookConfigured": false },
        });
        status
            .as_object_mut()
            .unwrap()
            .extend(json.as_object().unwrap().clone());
        serde_json::from_value(status).expect("runtime status")
    }

    #[test]
    fn tray_shows_a_gated_backend_as_gated_not_unhealthy() {
        // Full bypass stops the backend on purpose, so both probes miss. That
        // is the plan pausing Headroom, not a proxy that is restarting.
        let gated = runtime_status_for_tray(serde_json::json!({ "bypassed": true }));
        assert_eq!(
            super::tray_raw_visual(&gated, true, || false),
            TrayRuntimeVisual::Gated
        );
        // A backend that is supposed to be up and does not answer still is.
        let down = runtime_status_for_tray(serde_json::json!({}));
        assert_eq!(
            super::tray_raw_visual(&down, true, || false),
            TrayRuntimeVisual::Unhealthy
        );
        // A user pause (the watchdog's give-up sets bypass too) keeps Resume.
        let paused =
            runtime_status_for_tray(serde_json::json!({ "bypassed": true, "paused": true }));
        assert_eq!(
            super::tray_raw_visual(&paused, true, || false),
            TrayRuntimeVisual::Paused
        );
    }

    #[test]
    fn disconnect_monitor_survives_a_missing_tray() {
        // The updater needs a running Tauri app. Check the loop wiring as
        // well as the edge trigger: a missing tray used to end the thread.
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, updater) = source
            .split_once("\nfn spawn_tray_runtime_icon_updater(")
            .unwrap();
        let (updater, _) = updater.split_once("\n}").unwrap();
        let (monitor, icons) = updater.split_once("app.tray_by_id(").unwrap();
        assert!(monitor.contains("disconnect_notice_due(last_non_booting)"));
        assert!(monitor.contains("show_notification_impl("));
        assert!(!icons.contains("break;"));
        assert!(icons.contains("\n            last_non_booting = Some(visual);"));
        assert!(!super::disconnect_notice_due(None));
        assert!(!super::disconnect_notice_due(Some(
            TrayRuntimeVisual::Disconnected
        )));
    }

    #[test]
    #[serial_test::serial]
    fn switching_a_connector_off_does_not_announce_a_disconnect() {
        assert!(
            super::disconnect_notice_due(Some(TrayRuntimeVisual::Running)),
            "a disconnect nobody asked for is announced"
        );
        *super::LAST_USER_CONNECTOR_DISABLE.lock() = Some(std::time::Instant::now());
        assert!(
            !super::disconnect_notice_due(Some(TrayRuntimeVisual::Running)),
            "the user just switched it off in the app"
        );
        *super::LAST_USER_CONNECTOR_DISABLE.lock() = None;
        // "Open Headroom to reconnect them" would route the clients to the
        // unidentified 6767 holder the unwire keeps them from.
        // Under the HOME lock: an apply_client_setup elsewhere is refused
        // while the flag is set.
        let _env_lock = crate::test_env_lock::lock_home();
        crate::client_adapters::set_clients_unwired_for_port_holder(true);
        let due = super::disconnect_notice_due(Some(TrayRuntimeVisual::Running));
        crate::client_adapters::set_clients_unwired_for_port_holder(false);
        assert!(!due, "announced a port-holder unwire as a disconnect");
        // An unreadable data folder loads the setup as the empty default,
        // which reads as every client disconnected (RUST-R1/R2).
        let fault = crate::env_fault::hold_read_fault();
        let due = super::disconnect_notice_due(Some(TrayRuntimeVisual::Running));
        drop(fault);
        assert!(!due, "announced an unreadable data folder as a disconnect");
    }

    #[test]
    fn unrouted_nudge_and_feed_canary_stand_down_while_paused_or_gated() {
        let base_dir =
            std::env::temp_dir().join(format!("headroom-unrouted-gate-{}", uuid::Uuid::new_v4()));
        let state = crate::state::AppState::new_in(base_dir.clone()).expect("app state");
        assert!(!super::unrouted_usage_expected(&state));
        assert!(!super::feed_canary_stands_down(&state));

        state.set_runtime_paused(true);
        assert!(
            super::unrouted_usage_expected(&state),
            "paused: going direct is the intended state"
        );
        state.set_runtime_paused(false);

        // The pricing gate's full bypass stops the backend on purpose, so the
        // agent goes direct and every feed pull is a 503.
        state
            .proxy_bypass
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(super::unrouted_usage_expected(&state), "gated: no leak");
        assert!(
            super::feed_canary_stands_down(&state),
            "gated: a dead feed is expected"
        );
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn tray_savings_icon_shape_matches_platform() {
        let base = vec![255u8; 32 * 32 * 4];
        let (out, w, h) = super::build_running_with_savings(&base, 32, 32, 1);
        assert_eq!(out.len(), (w * h * 4) as usize);
        if cfg!(target_os = "macos") {
            // Menu bar accepts wide images: icon column plus text column.
            assert!(w > h);
            assert_eq!(h, 32);
        } else {
            // Square tray cells squash non-square images; output must be square.
            assert_eq!(w, h);
            assert!(w > 32);
        }
        // Zero dollars: base passes through untouched on every platform.
        let (out0, w0, h0) = super::build_running_with_savings(&base, 32, 32, 0);
        assert_eq!((w0, h0), (32, 32));
        assert_eq!(out0, base);
    }

    #[test]
    fn updater_endpoint_parser_accepts_json_arrays() {
        let parsed = parse_updater_endpoint_list(
            r#"["https://updates.example.com/latest.json", " https://backup.example.com/feed "]"#,
        )
        .expect("json endpoint list");

        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].as_str(),
            "https://updates.example.com/latest.json"
        );
        assert_eq!(parsed[1].as_str(), "https://backup.example.com/feed");
    }

    #[test]
    fn updater_endpoint_parser_accepts_comma_or_newline_lists() {
        let parsed = parse_updater_endpoint_list(
            "https://updates.example.com/latest.json,\nhttps://backup.example.com/feed",
        )
        .expect("delimited endpoint list");

        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].as_str(),
            "https://updates.example.com/latest.json"
        );
        assert_eq!(parsed[1].as_str(), "https://backup.example.com/feed");
    }

    #[test]
    fn updater_endpoint_parser_rejects_empty_or_insecure_values() {
        let empty = parse_updater_endpoint_list(" \n , ").expect_err("empty list should fail");
        assert!(empty.contains("HEADROOM_UPDATER_ENDPOINTS"));

        let insecure = parse_updater_endpoint_list("http://updates.example.com/latest.json")
            .expect_err("http endpoint should fail");
        assert!(insecure.contains("must use HTTPS"));
    }

    #[test]
    fn prerelease_versions_are_detected() {
        assert!(is_prerelease_version("0.2.44-rc.1"));
        assert!(is_prerelease_version("0.2.44-staging"));
        assert!(!is_prerelease_version("0.2.44"));
        assert!(!is_prerelease_version("1.0.0"));
    }

    #[test]
    fn beta_channel_enabled_from_recognises_truthy_env_values() {
        assert!(beta_channel_enabled_from(Some("1"), false));
        assert!(beta_channel_enabled_from(Some("true"), false));
        assert!(beta_channel_enabled_from(Some("TRUE"), false));
        assert!(beta_channel_enabled_from(Some(" yes "), false));
    }

    #[test]
    fn beta_channel_enabled_from_rejects_other_env_values() {
        assert!(!beta_channel_enabled_from(None, false));
        assert!(!beta_channel_enabled_from(Some(""), false));
        assert!(!beta_channel_enabled_from(Some("0"), false));
        assert!(!beta_channel_enabled_from(Some("false"), false));
        assert!(!beta_channel_enabled_from(Some("no"), false));
    }

    #[test]
    fn beta_channel_enabled_from_honours_sentinel_file() {
        assert!(beta_channel_enabled_from(None, true));
        assert!(beta_channel_enabled_from(Some("0"), true));
    }

    #[test]
    fn select_updater_endpoints_uses_stable_when_not_preferring_staging() {
        assert_eq!(
            select_updater_endpoints(Some("https://stable"), Some("https://staging"), false),
            Some("https://stable")
        );
        assert_eq!(
            select_updater_endpoints(Some("https://stable"), None, false),
            Some("https://stable")
        );
        assert_eq!(
            select_updater_endpoints(None, Some("https://staging"), false),
            None
        );
    }

    #[test]
    fn select_updater_endpoints_prefers_staging_when_available() {
        assert_eq!(
            select_updater_endpoints(Some("https://stable"), Some("https://staging"), true),
            Some("https://staging")
        );
    }

    #[test]
    fn select_updater_endpoints_falls_back_to_stable_when_staging_missing() {
        assert_eq!(
            select_updater_endpoints(Some("https://stable"), None, true),
            Some("https://stable")
        );
        assert_eq!(select_updater_endpoints(None, None, true), None);
    }

    #[test]
    fn resolve_release_updater_config_picks_stable_for_stable_version_with_beta_off() {
        let config = resolve_release_updater_config(
            "0.3.0",
            false,
            Some(DEFAULT_UPDATER_PUBLIC_KEY),
            Some("https://stable.example.com/latest.json"),
            Some("https://staging.example.com/latest.json"),
            false,
        )
        .expect("config")
        .expect("Some(config)");

        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(
            config.endpoints[0].as_str(),
            "https://stable.example.com/latest.json"
        );
    }

    #[test]
    fn resolve_release_updater_config_picks_staging_when_beta_channel_on() {
        let config = resolve_release_updater_config(
            "0.3.0",
            true,
            Some(DEFAULT_UPDATER_PUBLIC_KEY),
            Some("https://stable.example.com/latest.json"),
            Some("https://staging.example.com/latest.json"),
            false,
        )
        .expect("config")
        .expect("Some(config)");

        assert_eq!(
            config.endpoints[0].as_str(),
            "https://staging.example.com/latest.json"
        );
    }

    #[test]
    fn resolve_release_updater_config_picks_staging_for_prerelease_even_with_beta_off() {
        let config = resolve_release_updater_config(
            "0.3.1-rc.2",
            false,
            Some(DEFAULT_UPDATER_PUBLIC_KEY),
            Some("https://stable.example.com/latest.json"),
            Some("https://staging.example.com/latest.json"),
            false,
        )
        .expect("config")
        .expect("Some(config)");

        assert_eq!(
            config.endpoints[0].as_str(),
            "https://staging.example.com/latest.json"
        );
    }

    #[test]
    fn resolve_release_updater_config_falls_back_to_stable_when_staging_unconfigured() {
        let config = resolve_release_updater_config(
            "0.3.0",
            true,
            Some(DEFAULT_UPDATER_PUBLIC_KEY),
            Some("https://stable.example.com/latest.json"),
            None,
            false,
        )
        .expect("config")
        .expect("Some(config)");

        assert_eq!(
            config.endpoints[0].as_str(),
            "https://stable.example.com/latest.json"
        );
    }

    #[test]
    fn resolve_release_updater_config_returns_default_feed_when_nothing_configured_in_release() {
        let config = resolve_release_updater_config("0.3.0", false, None, None, None, false)
            .expect("config")
            .expect("Some(config)");

        assert_eq!(config.endpoints[0].as_str(), DEFAULT_UPDATER_ENDPOINT);
    }

    #[test]
    fn resolve_release_updater_config_disables_updates_in_debug_when_unconfigured() {
        let result = resolve_release_updater_config("0.3.0", true, None, None, None, true)
            .expect("debug config resolves to None");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_release_updater_config_errors_when_pubkey_missing() {
        let err = resolve_release_updater_config(
            "0.3.0",
            false,
            None,
            Some("https://stable.example.com/latest.json"),
            None,
            false,
        )
        .expect_err("missing pubkey error");
        assert!(err.contains("HEADROOM_UPDATER_PUBLIC_KEY"));
    }

    #[test]
    fn resolve_release_updater_config_errors_when_endpoints_missing() {
        let err = resolve_release_updater_config(
            "0.3.0",
            false,
            Some(DEFAULT_UPDATER_PUBLIC_KEY),
            None,
            None,
            false,
        )
        .expect_err("missing endpoints error");
        assert!(err.contains("HEADROOM_UPDATER_ENDPOINTS"));
    }

    #[test]
    fn updater_release_config_accepts_official_default_feed() {
        let config =
            build_release_updater_config(DEFAULT_UPDATER_PUBLIC_KEY, DEFAULT_UPDATER_ENDPOINT)
                .expect("official updater config");

        assert_eq!(config.pubkey, DEFAULT_UPDATER_PUBLIC_KEY);
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(
            config.endpoints[0].as_str(),
            "https://github.com/gglucass/headroom-desktop/releases/latest/download/latest.json"
        );
    }

    // The override is opt-in AND build-gated: a stable build must ignore the
    // env var entirely so a shipped release can never be talked into faking a
    // setup failure for a healthy user.
    #[test]
    fn fake_overrides_are_inert_unless_this_is_an_rc_build() {
        let is_rc = env!("CARGO_PKG_VERSION").contains("-rc");
        std::env::set_var("HEADROOM_FAKE_OVERRIDE_PROBE", "no_traffic");
        let resolved = fake_override("HEADROOM_FAKE_OVERRIDE_PROBE");
        std::env::remove_var("HEADROOM_FAKE_OVERRIDE_PROBE");

        if is_rc {
            assert_eq!(resolved.as_deref(), Some("no_traffic"));
        } else {
            assert_eq!(resolved, None, "stable builds must ignore HEADROOM_FAKE_*");
        }
    }

    #[test]
    fn live_savings_pulse_is_rc_only_with_env_kill_switch() {
        assert!(super::live_savings_pulse_enabled_from("0.9.18-rc.1", None));
        assert!(super::live_savings_pulse_enabled_from(
            "0.9.18-rc.1",
            Some("1")
        ));
        assert!(!super::live_savings_pulse_enabled_from(
            "0.9.18-rc.1",
            Some(" 0 ")
        ));
        assert!(!super::live_savings_pulse_enabled_from("0.9.18", None));
        assert!(!super::live_savings_pulse_enabled_from("0.9.18", Some("1")));
    }

    #[test]
    fn tip_dot_is_drawn_top_right_in_the_unread_blue() {
        let (w, h) = (32u32, 32u32);
        let dotted =
            super::add_badge_dot(vec![0u8; (w * h * 4) as usize], w, h, super::UNREAD_DOT_RGB);
        let pixel = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            dotted[i..i + 4].to_vec()
        };
        assert_eq!(pixel(w - 5, 5), vec![0, 122, 255, 255]);
        assert_eq!(
            pixel(2, h - 2),
            vec![0, 0, 0, 0],
            "the rest of the icon is untouched"
        );
    }

    #[test]
    fn tint_toward_accent_blends_opaque_pixels_only() {
        let base = vec![10u8, 20, 30, 255, 10, 20, 30, 0];
        assert_eq!(super::tint_toward_accent(&base, 0.0), base);
        let full = super::tint_toward_accent(&base, 1.0);
        assert_eq!(&full[..4], &[80, 210, 100, 255]);
        assert_eq!(&full[4..], &[10, 20, 30, 0], "transparent pixels untouched");
        let half = super::tint_toward_accent(&base, 0.5);
        assert_eq!(&half[..4], &[45, 115, 65, 255]);
    }

    #[test]
    fn fake_override_treats_blank_and_unset_alike() {
        std::env::set_var("HEADROOM_FAKE_OVERRIDE_BLANK", "   ");
        let blank = fake_override("HEADROOM_FAKE_OVERRIDE_BLANK");
        std::env::remove_var("HEADROOM_FAKE_OVERRIDE_BLANK");

        assert_eq!(blank, None);
        assert_eq!(fake_override("HEADROOM_FAKE_OVERRIDE_NEVER_SET"), None);
    }

    #[test]
    fn onboarding_recovery_copy_blames_a_stale_environment_only_when_something_is_connected() {
        let (title, body) = onboarding_recovery_copy(true);
        assert_eq!(title, "Headroom isn't seeing any traffic");
        assert!(
            body.contains("Restart your terminal or editor"),
            "got: {body}"
        );

        // Telling a user with no connector to restart their terminal sends them
        // after a problem they don't have: there is no routing to pick up.
        let (title, body) = onboarding_recovery_copy(false);
        assert_eq!(title, "Headroom isn't connected to anything yet");
        assert!(!body.contains("Restart"), "got: {body}");
        assert!(body.contains("turn on the connector"), "got: {body}");
    }

    #[test]
    fn app_update_notification_body_mentions_the_target_version() {
        assert_eq!(
            app_update_notification_body("0.3.0"),
            "Headroom 0.3.0 is ready to install. Open Headroom to review the release and install it."
        );
        assert_eq!(
            app_update_notification_body("   "),
            "A Headroom update is ready to install. Open Headroom to review the release and install it."
        );
    }

    #[test]
    fn a_notification_action_is_taken_once_and_only_while_fresh() {
        let shown = std::time::Instant::now();
        let slot = Mutex::new(Some(("billing".to_string(), shown)));
        assert_eq!(
            take_fresh_notification_action(&slot, shown + std::time::Duration::from_secs(60)),
            Some("billing".to_string())
        );
        assert_eq!(
            take_fresh_notification_action(&slot, shown),
            None,
            "taken once"
        );

        let stale = Mutex::new(Some(("billing".to_string(), shown)));
        assert_eq!(
            take_fresh_notification_action(&stale, shown + NOTIFICATION_ACTION_TTL),
            None
        );
        assert!(
            stale.lock().is_none(),
            "a stale action is dropped, not kept"
        );
    }

    #[test]
    fn macos_notifications_do_not_wait_for_clicks() {
        // Normalize CRLF: Windows checkouts embed \r\n, breaking the \n-joined
        // patterns below.
        let source = include_str!("lib.rs").replace('\r', "");
        let source = source.as_str();
        let start = source
            .find("#[cfg(target_os = \"macos\")]\nfn show_notification_impl")
            .expect("macOS notification implementation exists");
        let rest = &source[start..];
        let end = rest
            .find("\n#[cfg(not(target_os = \"macos\"))]")
            .expect("non-macOS notification implementation follows macOS implementation");
        let macos_impl = &rest[..end];

        assert!(
            macos_impl.contains(".asynchronous(true)"),
            "macOS notifications must be fire-and-forget so they do not spin a click-wait run loop"
        );
        assert!(
            !macos_impl.contains(".wait_for_click("),
            "wait_for_click caused Headroom to hold a full CPU core while notifications were pending"
        );
    }

    #[test]
    fn store_checked_update_tracks_available_update_metadata() {
        let pending = Mutex::new(None);
        let metadata = sample_available_update("0.3.0");

        let result = store_checked_update(
            Ok(Some(FakePendingUpdate {
                metadata: metadata.clone(),
                install_result: Ok(()),
            })),
            &pending,
        )
        .expect("available update");

        assert_eq!(result, Some(metadata.clone()));
        let stored = pending.lock();
        assert_eq!(
            stored.as_ref().expect("pending update").metadata(),
            metadata
        );
    }

    #[test]
    fn store_checked_update_clears_pending_update_when_feed_is_current() {
        let pending = Mutex::new(Some(FakePendingUpdate {
            metadata: sample_available_update("0.3.0"),
            install_result: Ok(()),
        }));

        let result =
            store_checked_update::<FakePendingUpdate>(Ok(None), &pending).expect("no update");

        assert_eq!(result, None);
        assert!(pending.lock().is_none());
    }

    #[test]
    fn store_checked_update_preserves_pending_update_when_check_errors() {
        let existing = sample_available_update("0.3.0");
        let pending = Mutex::new(Some(FakePendingUpdate {
            metadata: existing.clone(),
            install_result: Ok(()),
        }));

        let error =
            store_checked_update::<FakePendingUpdate>(Err("feed unavailable".into()), &pending)
                .expect_err("check failure should bubble up");

        assert_eq!(error, "feed unavailable");
        let stored = pending.lock();
        assert_eq!(
            stored.as_ref().expect("pending update").metadata(),
            existing
        );
    }

    #[test]
    fn classify_update_check_treats_a_missing_platform_as_no_update() {
        // What a Windows install saw while a release was mid-flight, before
        // the workflows moved the manifest publish to the end.
        let missing =
            classify_update_check::<()>(Err(tauri_plugin_updater::Error::TargetsNotFound(vec![
                "windows-x86_64-nsis".into(),
                "windows-x86_64".into(),
            ])))
            .expect("a platform-less manifest is not an error");
        assert!(missing.is_none());

        assert!(
            classify_update_check::<()>(Err(tauri_plugin_updater::Error::TargetNotFound(
                "linux-x86_64".into()
            )))
            .expect("single-target miss is not an error")
            .is_none()
        );

        let real = classify_update_check::<()>(Err(tauri_plugin_updater::Error::Network(
            "connection reset".into(),
        )))
        .expect_err("other failures still bubble up");
        assert!(real.contains("connection reset"), "{real}");
    }

    /// The privilege prompt a .deb install raises steals focus, and the blur
    /// handler hides the window 150ms later. The flag is what keeps "Restart
    /// now" on screen instead of behind an unexplained tray click.
    #[test]
    #[serial_test::serial]
    fn install_pending_update_holds_the_window_open_while_it_runs() {
        struct FlagObservingUpdate(Arc<Mutex<Option<bool>>>);

        impl InstallableAppUpdate for FlagObservingUpdate {
            fn metadata(&self) -> AvailableAppUpdate {
                sample_available_update("0.3.0")
            }

            fn install(self, _progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
                Box::pin(async move {
                    *self.0.lock() =
                        Some(super::INSTALLING_UPDATE.load(std::sync::atomic::Ordering::Acquire));
                    Ok(())
                })
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let pending = PendingAppUpdate::new(Some(FlagObservingUpdate(Arc::clone(&seen))));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .expect("install");

        assert_eq!(
            *seen.lock(),
            Some(true),
            "window would hide behind the privilege prompt mid-install"
        );
        assert!(
            !super::INSTALLING_UPDATE.load(std::sync::atomic::Ordering::Acquire),
            "flag outlived the install, so the window can never auto-hide again"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn annotate_bare_not_found_names_the_swap_state_only_on_a_bare_enoent() {
        assert_eq!(
            super::annotate_bare_not_found(
                "No such file or directory (os error 2)".into(),
                false,
                true
            ),
            "No such file or directory (os error 2) \
             [bundle present after: false, another install running: true]"
        );
        let with_path = "No such file or directory (os error 2) at path \"/tmp/x\"";
        assert_eq!(
            super::annotate_bare_not_found(with_path.into(), true, false),
            with_path
        );
    }

    /// An installer whose swap deletes the bundle and fails (RUST-WB).
    #[cfg(target_os = "macos")]
    struct LosingUpdate(std::path::PathBuf);

    #[cfg(target_os = "macos")]
    impl InstallableAppUpdate for LosingUpdate {
        fn metadata(&self) -> AvailableAppUpdate {
            sample_available_update("0.3.0")
        }
        fn bundle_path(&self) -> Option<std::path::PathBuf> {
            Some(self.0.clone())
        }
        fn install(self, _progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
            Box::pin(async move {
                std::fs::remove_dir_all(&self.0).unwrap();
                Err("swap failed".into())
            })
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[serial_test::serial]
    fn install_pending_update_refuses_to_swap_without_a_safety_copy() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("Headroom.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"old").unwrap();
        // One unreadable file makes clonefile fail with EACCES.
        let unreadable = bundle.join("Contents/unreadable");
        std::fs::write(&unreadable, b"x").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        let pending = PendingAppUpdate::new(Some(LosingUpdate(bundle.clone())));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let error = runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .unwrap_err();
        assert!(error.starts_with(super::NO_BUNDLE_COPY_MESSAGE), "{error}");
        assert!(
            error.ends_with("(Permission denied (os error 13))"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(bundle.join("Contents/Info.plist")).unwrap(),
            b"old",
            "the swap ran without a safety copy and lost the app"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[serial_test::serial]
    fn install_pending_update_restores_a_bundle_lost_by_an_idle_install() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("Headroom.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"old").unwrap();
        let pending = PendingAppUpdate::new(Some(LosingUpdate(bundle.clone())));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let error = runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .unwrap_err();
        assert_eq!(error, "swap failed [bundle restored]");
        assert_eq!(
            std::fs::read(bundle.join("Contents/Info.plist")).unwrap(),
            b"old"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundle_safety_copy_restores_a_bundle_the_swap_lost() {
        let root = std::env::temp_dir().join(format!("hr-bundle-copy-{}", std::process::id()));
        let bundle = root.join("Headroom.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents").join("Info.plist"), b"old").unwrap();
        let copy = root.join("copy");

        let mut kept = super::BundleSafetyCopy::take(&bundle, copy.clone()).expect("APFS clone");
        let kept_path = kept.copy.clone();
        assert!(!kept.restore_if_lost(), "bundle still there");
        drop(kept);
        assert!(!kept_path.exists(), "copy removed after a clean install");

        let mut lost = super::BundleSafetyCopy::take(&bundle, copy.clone()).expect("APFS clone");
        std::fs::remove_dir_all(&bundle).unwrap();
        assert!(lost.restore_if_lost());
        assert_eq!(
            std::fs::read(bundle.join("Contents").join("Info.plist")).unwrap(),
            b"old"
        );
        drop(lost);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundle_safety_copy_preserves_a_failed_restore_across_later_attempts() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("Applications");
        let bundle = parent.join("Headroom.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"old").unwrap();
        let copy = root.path().join("copy");
        let mut first = super::BundleSafetyCopy::take(&bundle, copy.clone()).expect("APFS clone");
        let preserved = first.copy.clone();
        // The installer lost the bundle and its parent now refuses a restore.
        std::fs::remove_dir_all(&parent).unwrap();
        std::fs::write(&parent, b"blocked").unwrap();
        assert!(!first.restore_if_lost());
        drop(first);
        assert_eq!(
            std::fs::read(preserved.join("Contents/Info.plist")).unwrap(),
            b"old"
        );

        std::fs::remove_file(&parent).unwrap();
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents/Info.plist"), b"new").unwrap();
        let second = super::BundleSafetyCopy::take(&bundle, copy).expect("next APFS clone");
        let second_path = second.copy.clone();
        assert_eq!(
            std::fs::read(preserved.join("Contents/Info.plist")).unwrap(),
            b"old",
            "a retry discarded the only preserved copy of the old bundle"
        );
        drop(second);
        assert!(!second_path.exists());
        assert!(preserved.exists());
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_requires_a_checked_update() {
        let pending = PendingAppUpdate::new(None::<FakePendingUpdate>);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let error = runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .expect_err("missing update should fail");

        assert_eq!(
            error,
            "The downloaded update is no longer staged. Check for updates again, then retry."
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_only_acknowledges_the_requested_version() {
        let updates = PendingAppUpdate::new(Some(FakePendingUpdate {
            metadata: sample_available_update("0.3.0"),
            install_result: Ok(()),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let install = |version| {
            runtime.block_on(install_pending_update(
                &updates,
                version,
                noop_app_update_progress_emitter(),
            ))
        };

        assert_eq!(install("0.3.0"), Ok(()));
        // A caller that raced the successful install can acknowledge the same version.
        assert_eq!(install("0.3.0"), Ok(()));
        // A failed install of a newer release consumes only its pending handle.
        *updates.pending.lock() = Some(FakePendingUpdate {
            metadata: sample_available_update("0.4.0"),
            install_result: Err("download dropped".into()),
        });
        assert_eq!(install("0.4.0"), Err("download dropped".into()));
        assert!(install("0.4.0").is_err(), "only 0.3.0 is on disk");

        // Another check racing the request can replace its pending handle.
        *updates.pending.lock() = Some(FakePendingUpdate {
            metadata: sample_available_update("0.5.0"),
            install_result: Ok(()),
        });
        assert!(install("0.4.0").is_err(), "0.5.0 was never requested");
        assert_eq!(install("0.5.0"), Ok(()));
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_serializes_a_rechecked_update() {
        struct OrderedUpdate {
            version: &'static str,
            events: Arc<Mutex<Vec<&'static str>>>,
            started: &'static str,
            finished: &'static str,
            ready: Option<tokio::sync::oneshot::Sender<()>>,
        }
        impl InstallableAppUpdate for OrderedUpdate {
            fn metadata(&self) -> AvailableAppUpdate {
                sample_available_update(self.version)
            }
            fn install(self, _progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
                Box::pin(async move {
                    self.events.lock().push(self.started);
                    if let Some(ready) = self.ready {
                        ready.send(()).unwrap();
                    }
                    tokio::task::yield_now().await;
                    self.events.lock().push(self.finished);
                    Ok(())
                })
            }
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let (ready, started) = tokio::sync::oneshot::channel();
        let pending = PendingAppUpdate::new(Some(OrderedUpdate {
            version: "0.3.0",
            events: Arc::clone(&events),
            started: "first started",
            finished: "first finished",
            ready: Some(ready),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let first =
                install_pending_update(&pending, "0.3.0", noop_app_update_progress_emitter());
            let rechecked = async {
                started.await.unwrap();
                // A concurrent feed check stages another handle mid-download.
                *pending.pending.lock() = Some(OrderedUpdate {
                    version: "0.4.0",
                    events: Arc::clone(&events),
                    started: "second started",
                    finished: "second finished",
                    ready: None,
                });
                install_pending_update(&pending, "0.4.0", noop_app_update_progress_emitter()).await
            };
            let (first, second) = tokio::join!(biased; first, rechecked);
            first.unwrap();
            second.unwrap();
        });
        assert_eq!(
            *events.lock(),
            [
                "first started",
                "first finished",
                "second started",
                "second finished"
            ]
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_runs_the_installer_and_clears_the_slot() {
        let pending = PendingAppUpdate::new(Some(FakePendingUpdate {
            metadata: sample_available_update("0.3.0"),
            install_result: Ok(()),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .expect("install succeeds");

        assert!(pending.pending.lock().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_forwards_progress_to_emitter() {
        struct ProgressEmittingFake {
            metadata: AvailableAppUpdate,
            events: Vec<AppUpdateProgress>,
        }

        impl InstallableAppUpdate for ProgressEmittingFake {
            fn metadata(&self) -> AvailableAppUpdate {
                self.metadata.clone()
            }

            fn install(self, progress: AppUpdateProgressEmitter) -> InstallPendingUpdateFuture {
                Box::pin(async move {
                    for event in self.events {
                        progress(event);
                    }
                    Ok(())
                })
            }
        }

        let pending = PendingAppUpdate::new(Some(ProgressEmittingFake {
            metadata: sample_available_update("0.3.0"),
            events: vec![
                AppUpdateProgress::Downloading {
                    downloaded: 1_024,
                    total: Some(2_048),
                },
                AppUpdateProgress::Downloading {
                    downloaded: 2_048,
                    total: Some(2_048),
                },
                AppUpdateProgress::Installing,
            ],
        }));
        let captured: Arc<Mutex<Vec<AppUpdateProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_for_emit = Arc::clone(&captured);
        let emitter: AppUpdateProgressEmitter = Arc::new(move |event| {
            captured_for_emit.lock().push(event);
        });

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        runtime
            .block_on(install_pending_update(&pending, "0.3.0", emitter))
            .expect("install succeeds");

        let events = captured.lock().clone();
        assert_eq!(
            events,
            vec![
                AppUpdateProgress::Downloading {
                    downloaded: 1_024,
                    total: Some(2_048),
                },
                AppUpdateProgress::Downloading {
                    downloaded: 2_048,
                    total: Some(2_048),
                },
                AppUpdateProgress::Installing,
            ]
        );
    }

    #[test]
    fn app_update_progress_serializes_with_phase_tag() {
        let downloading = serde_json::to_value(&AppUpdateProgress::Downloading {
            downloaded: 1024,
            total: Some(4096),
        })
        .expect("serialize downloading");
        assert_eq!(
            downloading,
            serde_json::json!({
                "phase": "downloading",
                "downloaded": 1024,
                "total": 4096,
            })
        );

        let installing =
            serde_json::to_value(&AppUpdateProgress::Installing).expect("serialize installing");
        assert_eq!(installing, serde_json::json!({ "phase": "installing" }));

        let unknown_total = serde_json::to_value(&AppUpdateProgress::Downloading {
            downloaded: 512,
            total: None,
        })
        .expect("serialize downloading with unknown total");
        assert_eq!(
            unknown_total,
            serde_json::json!({
                "phase": "downloading",
                "downloaded": 512,
                "total": null,
            })
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_pending_update_returns_install_failures_after_taking_the_slot() {
        let pending = PendingAppUpdate::new(Some(FakePendingUpdate {
            metadata: sample_available_update("0.3.0"),
            install_result: Err("signature mismatch".into()),
        }));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let error = runtime
            .block_on(install_pending_update(
                &pending,
                "0.3.0",
                noop_app_update_progress_emitter(),
            ))
            .expect_err("install failure");

        assert_eq!(error, "signature mismatch");
        assert!(pending.pending.lock().is_none());
    }

    #[test]
    fn tray_window_position_clamps_to_right_monitor_edge() {
        let target = compute_tray_window_position(
            PhysicalRect {
                x: 1430,
                y: 0,
                width: 24,
                height: 24,
            },
            PhysicalSize::new(760, 560),
            Some(MonitorBounds {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
            }),
        );

        assert_eq!(target.x, 680);
        assert_eq!(target.y, 34);
    }

    #[test]
    fn panel_corner_position_hugs_the_work_area_top_right() {
        // Work area starts below a 28px top panel on a second monitor.
        let target = compute_panel_corner_position(
            MonitorBounds {
                x: 1440,
                y: 28,
                width: 1440,
                height: 872,
            },
            PhysicalSize::new(760, 560),
        );

        assert_eq!(target.x, 2110);
        assert_eq!(target.y, 38);
    }

    #[test]
    fn panel_corner_position_stays_on_screen_when_window_is_wider() {
        let target = compute_panel_corner_position(
            MonitorBounds {
                x: 0,
                y: 0,
                width: 600,
                height: 400,
            },
            PhysicalSize::new(760, 560),
        );

        assert_eq!(target.x, 0);
        assert_eq!(target.y, 10);
    }

    #[test]
    fn only_a_drag_that_moved_the_dashboard_unpins_it_from_the_tray() {
        use super::{next_main_window_placement, MainWindowPlacement, PhysicalPosition};
        let at = |x, y| PhysicalPosition::new(x, y);
        let default_size = (760.0, 632.0);
        // Within one open: at the saved spot exactly when one is saved.
        let place = |previous: MainWindowPlacement, origin, position, size| {
            let at_saved = previous.position.is_some();
            next_main_window_placement(previous, at_saved, origin, position, size, default_size)
        };
        let anchored = MainWindowPlacement::default();

        // A click on the sidebar that never moved it, or plain focus loss.
        assert_eq!(
            place(anchored, Some(at(5, 5)), at(5, 5), default_size),
            anchored
        );
        assert_eq!(place(anchored, None, at(9, 9), default_size), anchored);

        // A real drag, then a resize from the left edge without one.
        let dragged = place(anchored, Some(at(5, 5)), at(300, 200), default_size);
        assert_eq!(dragged.position, Some((300, 200)));
        assert_eq!(dragged.size, None);
        let resized = place(dragged, None, at(250, 200), (810.2, 700.0));
        assert_eq!(resized.position, Some((250, 200)));
        assert_eq!(resized.size, Some((810.0, 700.0)));

        // The saved spot's monitor was unplugged, so this open anchored to
        // the tray: losing focus there keeps the saved spot for the next open
        // rather than saving the tray's.
        let fell_back = next_main_window_placement(
            resized,
            false,
            None,
            at(10, 10),
            (810.0, 700.0),
            default_size,
        );
        assert_eq!(fell_back.position, Some((250, 200)));
        // Dragged from there, the new spot is saved.
        let moved_on = next_main_window_placement(
            resized,
            false,
            Some(at(10, 10)),
            at(40, 60),
            (810.0, 700.0),
            default_size,
        );
        assert_eq!(moved_on.position, Some((40, 60)));

        // Every field is optional, so an older or newer file still loads.
        let parsed: MainWindowPlacement =
            serde_json::from_str(r#"{"size":[900.0,700.0],"later":1}"#).unwrap();
        assert_eq!(parsed.position, None);
        assert_eq!(parsed.size, Some((900.0, 700.0)));
    }

    #[test]
    fn a_click_after_a_drag_keeps_the_drag() {
        use super::{
            next_main_window_placement, note_main_window_drag_start, MainWindowPlacement,
            PhysicalPosition, MAIN_WINDOW_DRAG_ORIGIN,
        };
        let at = |x, y| PhysicalPosition::new(x, y);
        *MAIN_WINDOW_DRAG_ORIGIN.lock() = None;
        // Dragged from (5,5) to (300,200), then the sidebar clicked in place
        // before the dashboard lost focus.
        note_main_window_drag_start(Some(at(5, 5)));
        note_main_window_drag_start(Some(at(300, 200)));
        let origin = MAIN_WINDOW_DRAG_ORIGIN.lock().take();
        let placed = next_main_window_placement(
            MainWindowPlacement::default(),
            false,
            origin,
            at(300, 200),
            (760.0, 632.0),
            (760.0, 632.0),
        );
        assert_eq!(placed.position, Some((300, 200)));
    }

    /// Windows reports the dashboard's focus from WebView2, and the start of
    /// every sidebar drag takes it while the window stays focused: recording
    /// on that event consumed the drag's origin before the window moved, so
    /// no drag was ever saved (0.9.40-rc.3 on win-test). Needs a real window,
    /// so this pins the order in source: placement is recorded only after the
    /// delayed still-unfocused check the blur-hide already relies on.
    #[test]
    fn placement_records_only_on_a_blur_that_outlasts_the_hide_delay() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, handler) = source
            .split_once("fn handle_window_event(")
            .expect("handler present");
        let handler = &handler[..handler.find("\n}\n").expect("handler end")];
        let delay = handler
            .find("MAIN_WINDOW_BLUR_HIDE_DELAY_MS")
            .expect("blur delay");
        let recheck = handler.find("window.is_focused()").expect("recheck");
        let record = handler
            .find("record_main_window_placement(")
            .expect("records placement");
        assert!(delay < recheck && recheck < record, "{handler}");
        assert_eq!(handler.matches("record_main_window_placement(").count(), 1);
    }

    /// Dragged to the top edge on Windows, the resizable dashboard snaps to
    /// maximized at (-8,-8) and the work area's size (win-test, 0.9.40-rc.3);
    /// recording that frame reopened it as a normal window filling the screen.
    #[test]
    fn placement_skips_a_maximized_dashboard() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, record) = source
            .split_once("fn record_main_window_placement(")
            .expect("record present");
        let record = &record[..record.find("\n}\n").expect("record end")];
        let guard = record.find("is_maximized()").expect("maximized guard");
        let read = record.find("window.outer_position()").expect("reads frame");
        assert!(guard < read, "{record}");
    }

    /// A 1920x1040 work area (taskbar below it): a drop near the bottom-right
    /// corner lands 10px inside it, one near no edge stays put.
    #[test]
    fn dropped_dashboard_snaps_to_nearby_work_area_edges() {
        let area = MonitorBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let size = PhysicalSize::new(760, 632);
        let snap =
            |x, y| snap_to_work_area_edges(area, tauri::PhysicalPosition::new(x, y), size, 40);
        assert_eq!(snap(1130, 380), tauri::PhysicalPosition::new(1150, 398));
        assert_eq!(snap(600, 200), tauri::PhysicalPosition::new(600, 200));
        assert_eq!(snap(-20, 30), tauri::PhysicalPosition::new(10, 10));
        assert_eq!(snap(1090, 398), tauri::PhysicalPosition::new(1090, 398));
    }

    #[test]
    fn tray_window_position_moves_above_when_bottom_would_overflow() {
        let target = compute_tray_window_position(
            PhysicalRect {
                x: 500,
                y: 730,
                width: 24,
                height: 24,
            },
            PhysicalSize::new(760, 560),
            Some(MonitorBounds {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
            }),
        );

        assert_eq!(target.x, 132);
        assert_eq!(target.y, 160);
    }

    #[test]
    fn logical_tray_rects_are_converted_with_scale_factor() {
        let rect = Rect {
            position: Position::Logical(LogicalPosition::new(100.0, 20.0)),
            size: Size::Logical(LogicalSize::new(12.0, 12.0)),
        };

        let physical = physical_rect_from_rect(rect, 2.0);

        assert_eq!(
            physical,
            PhysicalRect {
                x: 200,
                y: 40,
                width: 24,
                height: 24,
            }
        );
    }

    #[test]
    fn first_savings_body_leads_with_tokens_below_the_quotable_threshold() {
        for usd in [0.004, 0.015, 0.32] {
            let small = first_savings_body(usd, 2_431);
            assert!(small.contains("2,431 tokens"), "{small}");
            assert!(!small.contains('$'), "{small}");
            assert!(!small.to_lowercase().contains("cent"), "{small}");
        }

        let real_money = first_savings_body(1.5, 124_500);
        assert!(
            real_money.starts_with("$1.50 saved across 124k tokens"),
            "{real_money}"
        );
    }

    #[test]
    fn format_token_count_scales_by_magnitude() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(950), "950");
        assert_eq!(format_token_count(1_240), "1,240");
        assert_eq!(format_token_count(99_999), "99,999");
        assert_eq!(format_token_count(124_500), "124k");
        assert_eq!(format_token_count(1_240_000), "1.2M");
    }

    fn learn_prereq(
        claude: bool,
        codex_cli: bool,
        codex_logged_in: bool,
    ) -> HeadroomLearnPrereqStatus {
        HeadroomLearnPrereqStatus {
            claude_cli_available: claude,
            claude_cli_path: claude.then(|| "/usr/bin/claude".to_string()),
            codex_cli_available: codex_cli,
            codex_cli_path: codex_cli.then(|| "/usr/bin/codex".to_string()),
            codex_logged_in,
        }
    }

    /// The three tail sites used to slice on a raw byte offset, which panics
    /// when the cut lands mid-codepoint. These inputs carry non-ASCII routinely
    /// (Windows paths with accented usernames, Python's startup banner), so the
    /// crash reporter could take the process down while building its report.
    #[test]
    fn sentry_tail_never_splits_a_codepoint() {
        // A 3-byte codepoint repeated: every offset that is not a multiple of 3
        // is mid-character, so most caps land on one.
        let text = "\u{2500}".repeat(8_000);
        assert_eq!(text.len(), 24_000);
        for cap in [11_999, 12_000, 12_001, 1, 2, 23_999] {
            let tail = tail_bytes_for_sentry(&text, cap);
            assert!(tail.len() <= cap + 64, "cap {cap} respected (plus prefix)");
            assert!(tail.contains("[truncated "), "cap {cap} announces the cut");
            assert!(
                tail.trim_start_matches(|c| c != '\u{2500}').is_empty()
                    || tail.ends_with('\u{2500}'),
                "cap {cap} produced valid text"
            );
        }
        // Under the cap the text is returned whole, with no prefix.
        assert_eq!(tail_bytes_for_sentry("short", 12_000), "short");
        assert_eq!(tail_bytes_for_sentry("", 12_000), "");
    }

    /// RUST-9Y arrived with 12KB of connection-pool debug lines and nothing
    /// about the install it was supposed to be reporting on.
    #[test]
    fn abandoned_bootstrap_tail_drops_connection_pool_noise() {
        let log = "2026-08-27 18:06:32.282 DEBUG reqwest::connect: starting new connection: http://localhost:6767/\n                   2026-08-27 18:06:33.000 INFO installing pip into the managed venv\n                   2026-08-27 18:06:33.100 DEBUG reqwest::connect: starting new connection: http://127.0.0.1:6767/\n                   2026-08-27 18:06:34.000 WARN pip install attempt 1 failed";
        let stripped = strip_connection_noise(log);
        assert!(!stripped.contains("starting new connection"));
        assert!(stripped.contains("installing pip into the managed venv"));
        assert!(stripped.contains("pip install attempt 1 failed"));
        // A connection *failure* is signal, not noise, and stays.
        let failure = "DEBUG reqwest::connect: connection refused for http://localhost:6767/";
        assert_eq!(strip_connection_noise(failure), failure);
    }

    /// RUST-A2 and RUST-9Z are one failure class that opened two issues because
    /// the fingerprint carried each machine's resolved CLI path.
    #[test]
    fn learn_failure_signatures_group_across_machines() {
        let windows = normalize_learn_failure_signature(
            "LLM analysis failed: `~\\AppData\\Roaming\\npm\\claude.CMD -p --output-format stream-json --verbose` failed (exit 1):",
        );
        let bare = normalize_learn_failure_signature(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):",
        );
        let posix = normalize_learn_failure_signature(
            "LLM analysis failed: `/Users/x/.nvm/versions/node/v22/bin/claude -p --output-format stream-json --verbose` failed (exit 1):",
        );
        assert_eq!(windows, bare);
        assert_eq!(posix, bare);
        assert_eq!(
            bare,
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):"
        );

        // The exit code still discriminates: an error exit and a Windows crash
        // (0xC0000409) are different failures and must stay different issues.
        assert_ne!(
            bare,
            normalize_learn_failure_signature(
                "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 3221226505):",
            )
        );
        // So does the agent.
        assert_ne!(
            bare,
            normalize_learn_failure_signature(
                "LLM analysis failed: `codex -p --output-format stream-json --verbose` failed (exit 1):",
            )
        );
    }

    /// RUST-R5: the cap ran before normalization, so a Windows CLI path left
    /// "E" of Codex's verdict. Only the reason is capped, after the command.
    #[test]
    fn learn_failure_signature_keeps_the_reason_past_a_long_command() {
        let verdict = "ERROR: stream disconnected before completion: Incomplete response returned, reason: max_output_tokens";
        let windows = learn_failure_signature(&format!(
            "LLM analysis failed: `C:\\Users\\someone\\AppData\\Roaming\\npm\\codex.CMD exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1): {verdict}"
        ));
        assert!(windows.ends_with(verdict), "{windows}");
        assert_eq!(
            windows,
            learn_failure_signature(&format!(
                "LLM analysis failed: `/opt/homebrew/bin/codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1): {verdict}"
            ))
        );
        // Claude's --settings JSON no longer crowds the reason out (RUST-M8).
        let claude = learn_failure_signature(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose --include-partial-messages --tools  --strict-mcp-config --settings {\"disableAllHooks\":true}` failed (exit 1): Prompt is too long",
        );
        assert!(claude.ends_with("Prompt is too long"), "{claude}");
        // The reason itself is still capped, and so is a line with no command.
        let long = "x".repeat(500);
        assert_eq!(
            learn_failure_signature(&format!(
                "LLM analysis failed: `codex exec` failed (exit 1): {long}"
            ))
            .chars()
            .count(),
            "LLM analysis failed: `codex exec`".len() + 160
        );
        assert_eq!(learn_failure_signature(&long).chars().count(), 160);
        assert_eq!(
            learn_failure_signature(&format!("`{long}` {long}"))
                .chars()
                .count(),
            160
        );
    }

    #[test]
    fn learn_timeout_fingerprints_exclude_windows_shim_paths() {
        let signatures = |user: &str| {
            let shim = format!(
                r"LLM analysis failed: Command '['C:\\Users\\{user}\\AppData\\Roaming\\npm\\codex.CMD', 'exec', '--skip-git-repo-check', '-c', 'features.unbounded_connection_retries=false']' timed out after 900 seconds"
            );
            let claude = format!(
                r"Analysis failed: `C:\Users\{user}\AppData\Roaming\npm\claude.CMD -p --verbose` exceeded the 900s hard cap."
            );
            [
                learn_failure_signature(&shim),
                learn_failure_signature(&claude),
            ]
        };
        let pair = signatures("First Last");
        assert_eq!(pair, signatures("other"));
        let [codex, claude] = pair;
        assert!(
            codex.contains("Codex") && codex.ends_with("900 seconds"),
            "{codex}"
        );
        assert!(
            claude.contains("`claude -p --verbose`") && claude.ends_with("900s hard cap."),
            "{claude}"
        );
    }

    /// Anything not command-shaped passes through untouched -- the normalizer
    /// must never eat a reason it does not recognize.
    #[test]
    fn learn_failure_signature_normalization_is_a_no_op_off_the_command_shape() {
        for raw in [
            "no reason",
            "Credit balance is too low",
            "LLM analysis failed: usage limit reached",
            "unterminated `backtick",
        ] {
            assert_eq!(normalize_learn_failure_signature(raw), raw);
        }
    }

    #[test]
    fn check_headroom_learn_prereqs_passes_when_cli_available() {
        let prereq = learn_prereq(true, false, false);
        assert!(check_headroom_learn_prereqs(LearnAgent::Claude, None, &prereq).is_ok());
    }

    #[test]
    fn check_headroom_learn_prereqs_returns_install_message_when_cli_missing() {
        let prereq = learn_prereq(false, false, false);
        let err = check_headroom_learn_prereqs(LearnAgent::Claude, None, &prereq).unwrap_err();
        assert!(
            err.contains("Install the Claude Code CLI"),
            "expected install hint, got: {err}"
        );
    }

    #[test]
    fn check_headroom_learn_prereqs_prefers_platform_message_over_cli_check() {
        let prereq = learn_prereq(false, false, false);
        let err =
            check_headroom_learn_prereqs(LearnAgent::Claude, Some("Linux not supported"), &prereq)
                .unwrap_err();
        assert_eq!(err, "Linux not supported");
    }

    #[test]
    fn check_headroom_learn_prereqs_codex_passes_when_cli_present_and_logged_in() {
        let prereq = learn_prereq(false, true, true);
        assert!(check_headroom_learn_prereqs(LearnAgent::Codex, None, &prereq).is_ok());
    }

    #[test]
    fn check_headroom_learn_prereqs_codex_requires_cli_install() {
        let prereq = learn_prereq(true, false, false);
        let err = check_headroom_learn_prereqs(LearnAgent::Codex, None, &prereq).unwrap_err();
        assert!(
            err.contains("Install the Codex CLI"),
            "expected codex install hint, got: {err}"
        );
    }

    #[test]
    fn check_headroom_learn_prereqs_codex_requires_login_when_cli_present() {
        let prereq = learn_prereq(false, true, false);
        let err = check_headroom_learn_prereqs(LearnAgent::Codex, None, &prereq).unwrap_err();
        assert!(
            err.contains("Sign in to the Codex CLI"),
            "expected codex sign-in hint, got: {err}"
        );
    }

    /// A full feed pull is ~44 MB and the observer reads ~0.25% of it, so an
    /// idle tick must not pay for it and a busy one must pay only for what it
    /// has not seen -- but an unseen producer must not be able to hide behind
    /// unchanged counters forever either (RUST-86).
    #[test]
    fn feed_pull_skips_idle_ticks_but_never_stalls_past_the_gap() {
        use std::time::Duration;
        // First tick of the process: the window predates us, take all of it.
        assert_eq!(
            feed_pull_limit(None, 0),
            Some(crate::ACTIVITY_OBSERVER_LIMIT)
        );
        // Nothing forwarded since the last pull, and well inside the gap.
        assert_eq!(
            feed_pull_limit(Some((42, Duration::from_secs(20))), 42),
            None
        );
        // New traffic: pull immediately rather than waiting out the gap, and
        // only wide enough for the delta plus the late-arrival margin. The
        // floor holds for a delta this small.
        assert_eq!(
            feed_pull_limit(Some((42, Duration::from_secs(20))), 43),
            Some(crate::ACTIVITY_OBSERVER_PULL_MIN)
        );
        // A burst sizes the window itself, still capped at what the backend
        // will serve.
        assert_eq!(
            feed_pull_limit(Some((0, Duration::from_secs(20))), 30),
            Some(30 + crate::ACTIVITY_OBSERVER_PULL_MARGIN)
        );
        assert_eq!(
            feed_pull_limit(Some((0, Duration::from_secs(20))), 5_000),
            Some(crate::ACTIVITY_OBSERVER_LIMIT)
        );
        // Counters idle but the gap elapsed: pull the full window, in case
        // something reached the backend without passing the intercept.
        assert_eq!(
            feed_pull_limit(Some((42, crate::ACTIVITY_OBSERVER_MAX_FEED_GAP)), 42),
            Some(crate::ACTIVITY_OBSERVER_LIMIT)
        );
    }

    /// A backend restart 503s the feed for its whole down window, and every
    /// launch starts in one. Only a failure that outlives that is the dead
    /// feed the canary reports (RUST-DD).
    #[test]
    fn feed_failure_reports_only_after_it_outlives_a_backend_restart() {
        use std::time::Duration;
        // The observed RUST-DD window: 503 at :07, backend back at :18.
        assert!(!feed_failure_is_persistent(Duration::from_secs(11)));
        // A slow cold boot is still a restart, not a dead feed.
        assert!(!feed_failure_is_persistent(Duration::from_secs(120)));
        // Failing across at least two forced pulls with no success between.
        assert!(feed_failure_is_persistent(crate::FEED_FETCH_FAILURE_GRACE));
        assert!(feed_failure_is_persistent(Duration::from_secs(3600)));
    }

    #[test]
    fn fetch_transformations_feed_decodes_proxy_response() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = serde_json::json!({
                "log_full_messages": true,
                "transformations": [{
                    "request_id": "req-1",
                    "timestamp": "2026-04-21T10:00:00Z",
                    "provider": "anthropic",
                    "model": "claude-sonnet-4-6",
                    "input_tokens_original": 1000,
                    "input_tokens_optimized": 250,
                    "tokens_saved": 750,
                    "savings_percent": 75.0,
                    "transforms_applied": ["interceptor:ast-grep"],
                    "uncached_input_tokens": 2000,
                    "cache_write_tokens": 250,
                    "cache_read_tokens": 90000
                }, {
                    "request_id": "req-no-split",
                    "tokens_saved": 31,
                    "savings_percent": 3.1
                }, {
                    "request_id": "req-all-cached",
                    "tokens_saved": 500,
                    "savings_percent": 2.0,
                    "uncached_input_tokens": 0,
                    "cache_write_tokens": 0
                }]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });

        let result =
            fetch_transformations_feed_from(&format!("http://127.0.0.1:{port}"), 50).unwrap();
        server.join().unwrap();

        assert!(result.proxy_reachable);
        assert!(result.log_full_messages);
        assert_eq!(result.transformations.len(), 3);
        let event = &result.transformations[0];
        assert_eq!(event.request_id.as_deref(), Some("req-1"));
        assert_eq!(event.provider.as_deref(), Some("anthropic"));
        assert_eq!(event.tokens_saved, Some(750));
        assert_eq!(event.transforms_applied, vec!["interceptor:ast-grep"]);
        // New-input basis: 750 / (750 + 2000 + 250), not the feed's 75%, and
        // the in/out pair is the overview's baseline -> new input, not the
        // transcript's 1000 -> 250.
        assert_eq!(event.savings_percent, Some(25.0));
        assert_eq!(event.input_tokens_original, Some(3000));
        assert_eq!(event.input_tokens_optimized, Some(2250));
        // No split reported (vendor unbound): the feed's figures stand.
        assert_eq!(result.transformations[1].savings_percent, Some(3.1));
        // Nothing new entered context: no percent and no pair, like the chart.
        let cached = &result.transformations[2];
        assert_eq!(cached.savings_percent, None);
        assert_eq!(cached.input_tokens_original, None);
        assert_eq!(cached.input_tokens_optimized, None);
    }

    #[test]
    fn fetch_request_bodies_copies_tile_requests_out_of_the_window() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap();
            let body = serde_json::json!({
                "log_full_messages": true,
                "transformations": [
                    {"request_id": "hr_1", "request_messages": [{"role": "user", "content": "a"}],
                     "compressed_messages": null},
                    {"request_id": "hr_2", "request_messages": [{"role": "user", "content": "long"}],
                     "compressed_messages": [{"role": "user", "content": "short"}]},
                    {"request_id": "hr_aged", "request_messages": null, "compressed_messages": null}
                ]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf[..n])
                .lines()
                .next()
                .unwrap()
                .to_string()
        });

        let ids = ["hr_2", "hr_1", "hr_aged", "hr_gone"].map(String::from);
        let found = fetch_request_bodies_from(&format!("http://127.0.0.1:{port}"), &ids).unwrap();
        // Bodies only come without include_messages=0, and only the window holds them.
        assert_eq!(
            server.join().unwrap(),
            "GET /transformations/feed?limit=20 HTTP/1.1"
        );

        let get = |id: &str| found.iter().find(|(i, _)| i == id).unwrap().1.as_ref();
        let hr_2 = get("hr_2").unwrap();
        assert_eq!(
            hr_2.request_messages.get(),
            r#"[{"content":"long","role":"user"}]"#
        );
        assert_eq!(
            hr_2.compressed_messages.as_ref().unwrap().get(),
            r#"[{"content":"short","role":"user"}]"#
        );
        assert!(get("hr_1").unwrap().compressed_messages.is_none());
        // Aged out of the window, or not in it at all: held as None, not refetched.
        assert!(get("hr_aged").is_none() && get("hr_gone").is_none());
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn tile_bodies_follow_the_tiles() {
        use super::tile_bodies_to_fetch;
        let mut held = vec![("old".to_string(), None), ("kept".to_string(), None)];
        // The record and the compression tile can be the same request.
        let missing = tile_bodies_to_fetch(&mut held, vec!["kept".into(), "new".into()]);
        assert_eq!(missing, vec!["new".to_string()]);
        assert_eq!(held.len(), 1, "a tile that moved on drops its bodies");
        assert!(tile_bodies_to_fetch(&mut held, vec!["kept".into(), "kept".into()]).is_empty());
        assert!(tile_bodies_to_fetch(&mut held, vec![]).is_empty());
        assert!(held.is_empty());
    }

    #[test]
    fn new_input_basis_zeroes_negative_saved_and_rates_against_new_input() {
        let mut event = crate::models::TransformationFeedEvent {
            tokens_saved: Some(-40),
            savings_percent: Some(9.0),
            uncached_input_tokens: Some(100),
            cache_write_tokens: Some(0),
            ..serde_json::from_str("{}").unwrap()
        };
        event.apply_new_input_basis();
        assert_eq!(event.savings_percent, Some(0.0));
        assert_eq!(event.input_tokens_original, Some(100));
        assert_eq!(event.input_tokens_optimized, Some(100));
        // saved 300 against 100 new input: 300 / (300 + 100), pair 400 -> 100.
        event.tokens_saved = Some(300);
        event.apply_new_input_basis();
        assert_eq!(event.savings_percent, Some(75.0));
        assert_eq!(event.input_tokens_original, Some(400));
        assert_eq!(event.input_tokens_optimized, Some(100));
    }

    #[test]
    fn fetch_transformations_feed_returns_error_on_non_2xx_status() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let response =
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(response.as_bytes()).unwrap();
        });

        let err =
            fetch_transformations_feed_from(&format!("http://127.0.0.1:{port}"), 50).unwrap_err();
        server.join().unwrap();
        assert!(
            err.contains("503"),
            "expected status code in error, got: {err}"
        );
    }

    /// A local instant on 2026-04-22 (or `day`), converted to UTC the way
    /// the export stores it, so these tests hold in any timezone.
    fn local_instant(day: u32, hour: u32, min: u32) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Local
            .with_ymd_and_hms(2026, 4, day, hour, min, 0)
            .earliest()
            .expect("local time exists")
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn count_memories_created_today_buckets_by_local_day() {
        // `created_at` is UTC without a suffix; "today" is the user's local
        // day, like the sibling reminders/learnings counters.
        let naive = |dt: chrono::DateTime<chrono::Utc>| dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        let json = serde_json::json!([
            {"id":"a","created_at":naive(local_instant(22, 0, 30))},
            {"id":"b","created_at":naive(local_instant(22, 23, 59))},
            {"id":"c","created_at":naive(local_instant(21, 23, 0))},
            {"id":"d","created_at":null},
            {"id":"e"}
        ])
        .to_string();
        let now = local_instant(22, 12, 0);
        assert_eq!(count_memories_created_today(&json, now).unwrap(), 2);
    }

    #[test]
    fn count_memories_created_today_accepts_rfc3339_with_tz() {
        let west = chrono::FixedOffset::west_opt(9 * 3600).unwrap();
        let json = serde_json::json!([
            {"id":"a","created_at":local_instant(22, 10, 0).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)},
            {"id":"b","created_at":local_instant(22, 11, 0).with_timezone(&west).to_rfc3339()}
        ])
        .to_string();
        let now = local_instant(22, 12, 0);
        assert_eq!(count_memories_created_today(&json, now).unwrap(), 2);
    }

    #[test]
    fn count_memories_created_today_handles_empty_and_errors() {
        let now = chrono::Utc::now();
        assert_eq!(count_memories_created_today("[]", now).unwrap(), 0);
        assert!(count_memories_created_today("not json", now).is_err());
    }

    #[test]
    fn pattern_matches_project_requires_path_boundary() {
        assert!(pattern_matches_project(
            "File `/x/a/b/foo.py` missing",
            &[],
            "/x/a/b",
        ));
        // /x/ab must not match when root is /x/a
        assert!(!pattern_matches_project(
            "File `/x/ab/foo.py` missing",
            &[],
            "/x/a",
        ));
    }

    #[test]
    fn pattern_matches_project_via_entity_refs() {
        assert!(pattern_matches_project(
            "Command failed",
            &["/x/a/tool.py".to_string()],
            "/x/a",
        ));
    }

    #[test]
    fn parse_live_learnings_filters_and_parses() {
        let json = serde_json::to_string(&json!([
            {
                "id": "1",
                "content": "Pattern mentioning /x/a/foo.py",
                "created_at": "2026-04-22T10:00:00Z",
                "importance": 0.8,
                "metadata": {
                    "source": "traffic_learner",
                    "category": "environment",
                    "evidence_count": 3
                },
                "entity_refs": []
            },
            {
                "id": "2",
                "content": "Unrelated project /y/z",
                "metadata": {"source": "traffic_learner", "category": "environment"},
                "entity_refs": []
            },
            {
                "id": "3",
                "content": "/x/a/bar.py",
                "metadata": {"source": "other"},
                "entity_refs": []
            }
        ]))
        .unwrap();

        let learnings = parse_live_learnings(&json, "/x/a").unwrap();
        assert_eq!(learnings.len(), 1);
        assert_eq!(learnings[0].id, "1");
        assert_eq!(learnings[0].category, "environment");
        assert_eq!(learnings[0].evidence_count, 3);
        assert_eq!(learnings[0].importance, 0.8);
    }

    #[test]
    fn aggregate_live_learnings_returns_entry_per_path_including_empty() {
        let json = serde_json::to_string(&json!([
            {
                "id": "a1",
                "content": "Pattern in /x/a/foo.py",
                "metadata": {"source": "traffic_learner", "category": "environment"},
                "entity_refs": []
            },
            {
                "id": "b1",
                "content": "Pattern in /x/b/bar.py",
                "metadata": {"source": "traffic_learner", "category": "environment"},
                "entity_refs": []
            }
        ]))
        .unwrap();

        let paths = vec![
            "/x/a".to_string(),
            "/x/b".to_string(),
            "/x/empty".to_string(),
        ];
        let map = aggregate_live_learnings(&json, &paths).unwrap();

        assert_eq!(map.len(), 3, "one entry per requested path");
        assert_eq!(map.get("/x/a").unwrap().len(), 1);
        assert_eq!(map.get("/x/a").unwrap()[0].id, "a1");
        assert_eq!(map.get("/x/b").unwrap().len(), 1);
        assert_eq!(map.get("/x/b").unwrap()[0].id, "b1");
        assert!(
            map.get("/x/empty").unwrap().is_empty(),
            "paths with no matches get an empty Vec, not a missing key",
        );
    }

    #[test]
    fn aggregate_live_learnings_bubbles_json_errors() {
        let paths = vec!["/x/a".to_string()];
        let err = aggregate_live_learnings("not json", &paths).unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn empty_live_learnings_for_projects_fills_each_path_with_empty_vec() {
        let paths = vec!["/x/a".to_string(), "/x/b".to_string()];
        let map = empty_live_learnings_for_projects(&paths);
        assert_eq!(map.len(), 2);
        assert!(map.get("/x/a").unwrap().is_empty());
        assert!(map.get("/x/b").unwrap().is_empty());
    }

    #[test]
    fn fetch_transformations_feed_returns_error_when_proxy_unreachable() {
        // Bind and immediately drop a listener so we know the port is free.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let err =
            fetch_transformations_feed_from(&format!("http://127.0.0.1:{port}"), 50).unwrap_err();
        // The cause chain, so a refusal is told apart from a timeout.
        assert!(err.contains(" <- "), "expected the cause chain, got: {err}");
    }

    // ── classify_bootstrap_failure ───────────────────────────────────────────

    fn make_command_failure(stderr: &str) -> crate::tool_manager::CommandFailure {
        crate::tool_manager::CommandFailure {
            program: "/usr/bin/pip".into(),
            args: vec!["install".into()],
            stdout: String::new(),
            stderr: stderr.into(),
            exit_code: Some(1),
            signal: None,
        }
    }

    #[test]
    fn classify_bootstrap_failure_flags_unresolvable_pin_as_unsupported_pin() {
        // The exact shape from RUST-1G/RUST-6S: our lock pinned a version with
        // no Intel-macOS wheel, so every retry failed identically while the
        // user was told to check their internet connection.
        let err: anyhow::Error = make_command_failure(
            "ERROR: Could not find a version that satisfies the requirement \
             onnxruntime==1.27.0 (from versions: 1.23.0, 1.23.1, 1.23.2)\n\
             ERROR: No matching distribution found for onnxruntime==1.27.0",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::UnsupportedPin
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_denied_writes_as_permission() {
        let err: anyhow::Error = make_command_failure(
            "ERROR: Could not install packages due to an OSError: \
             [Errno 13] Permission denied: '/Users/x/Library/Application Support/\
             Headroom/headroom/runtime/venv/lib/python3.12/site-packages/foo'\n\
             Check the permissions.",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::Permission
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_a_foreign_openssl_as_ssl_library_conflict() {
        // Verbatim from the RUST-8K event (host GIDI, 0.8.7, Windows 10.0.26200):
        // the abort line, then ensurepip's own traceback. This landed in `Other`,
        // whose message sends the user back to Try again -- 25 times.
        let err: anyhow::Error = make_command_failure(
            "OPENSSL_Uplink(00007FF926407C58,08): no OPENSSL_Applink\r\n\
             Traceback (most recent call last):\r\n\
             \x20 File \"<frozen runpy>\", line 198, in _run_module_as_main\r\n\
             \x20 File \"ensurepip\\__init__.py\", line 200, in _bootstrap\r\n\
             \x20   return _run_pip([*args, *_PACKAGE_NAMES], additional_paths)",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SslLibraryConflict
        ));
    }

    #[test]
    fn ssl_library_conflict_does_not_tell_the_user_to_retry() {
        // The whole point of the kind: `Other` says "click Try again", which is
        // what kept this host looping. Guard the property, not the wording.
        let message = user_message_for(BootstrapFailureKind::SslLibraryConflict);
        assert!(
            message.contains("keep hitting it"),
            "message must say retrying will not help: {message}"
        );
        assert!(
            message.contains("libcrypto-3-x64.dll"),
            "message must name the file the user has to find: {message}"
        );
    }

    #[test]
    fn conflicting_openssl_dirs_names_every_path_dir_holding_one() {
        let root = tempfile::tempdir().expect("tempdir");
        let guilty = root.path().join("some-other-app");
        let innocent = root.path().join("plain");
        std::fs::create_dir_all(&guilty).expect("mkdir");
        std::fs::create_dir_all(&innocent).expect("mkdir");
        std::fs::write(guilty.join("libcrypto-3-x64.dll"), b"x").expect("write");

        let path_var = std::env::join_paths([&innocent, &guilty])
            .expect("join_paths")
            .into_string()
            .expect("utf8");
        let hits = conflicting_openssl_dirs(&path_var);

        assert_eq!(hits, vec![guilty.display().to_string()]);
        // An empty result is meaningful too -- it says the library was injected
        // rather than found on PATH -- so it must not be a false negative.
        assert!(conflicting_openssl_dirs(&innocent.display().to_string()).is_empty());
    }

    #[test]
    fn classify_bootstrap_failure_flags_app_control_as_app_control_blocked() {
        // RUST-8K, third cause, verbatim: Smart App Control / WDAC refused
        // the venv python. The spawn dies with an io::Error (no
        // CommandFailure), so the chain is the haystack.
        let err =
            anyhow::anyhow!("An Application Control policy has blocked this file. (os error 4551)")
                .context("starting python.exe -m venv --without-pip")
                .context("creating Headroom-managed virtualenv");
        assert_eq!(
            classify_bootstrap_failure(&err).as_str(),
            "app_control_blocked"
        );
        // Localized Windows prose keeps only the numeric code.
        let localized = anyhow::anyhow!("정책에 의해 차단되었습니다. (os error 4551)");
        assert_eq!(
            classify_bootstrap_failure(&localized).as_str(),
            "app_control_blocked"
        );
    }

    #[test]
    fn classify_bootstrap_failure_flags_a_silently_blocked_ctypes_as_app_control() {
        // RUST-8K/GR verbatim tail: the retry on a host whose first attempt
        // was refused `select`. `_ctypes` was refused too, but platformdirs
        // swallows that ImportError, so only its registry fallback shows.
        let err: anyhow::Error = make_command_failure(
            "  File \"~\\AppData\\Local\\Temp\\tmpaqz25su7\\pip-25.0.1-py3-none-any.whl\\pip\\_vendor\\platformdirs\\windows.py\", line 209, in get_win_folder_from_registry\n\
             FileNotFoundError: [WinError 2] The system cannot find the file specified",
        )
        .into();
        assert_eq!(
            classify_bootstrap_failure(&err).as_str(),
            "app_control_blocked"
        );
        // Localized DLL verdict with no code: startup already read it as a
        // block, bootstrap told the user to check their internet.
        let localized: anyhow::Error = make_command_failure(
            "ImportError: DLL load failed while importing select: \
             Eine Anwendungssteuerungsrichtlinie hat diese Datei blockiert.",
        )
        .into();
        assert_eq!(
            classify_bootstrap_failure(&localized).as_str(),
            "app_control_blocked"
        );
        assert_eq!(
            crate::tool_manager::pip_failure_category(&crate::tool_manager::compact_pip_failure(
                &err
            )),
            "app-control"
        );
    }

    #[test]
    fn classify_bootstrap_failure_flags_a_removed_download_or_ssl_as_security_software() {
        // RUST-8K, 2026-10-14, verbatim tail: the wheel pip downloaded was gone
        // when its conflict check opened it, on every attempt. Filed `other`,
        // which told the user to check their internet; they left.
        let removed: anyhow::Error = make_command_failure(
            "ERROR: Error while checking for conflicts. Please file an issue on pip's issue tracker\n\
             FileNotFoundError: [Errno 2] No such file or directory: \
             '~\\AppData\\Local\\Temp\\pip-unpack-hczdp5my\\python_dateutil-2.9.0.post0-py2.py3-none-any.whl'\n\
             ERROR: Could not install packages due to an OSError: [Errno 2] No such file or directory: \
             '~\\AppData\\Local\\Temp\\pip-unpack-hczdp5my\\python_dateutil-2.9.0.post0-py2.py3-none-any.whl'",
        )
        .into();
        assert_eq!(
            classify_bootstrap_failure(&removed).as_str(),
            "security_software"
        );
        assert!(is_endpoint_protection_signal(&format!("{removed:#}")));
        // RUST-8K, 2026-10-07: `_ssl` would not load. That host's retry hours
        // later went through, so this is not App Control's permanent wall.
        let ssl: anyhow::Error = make_command_failure(
            "ImportError: cannot import name 'HTTPSHandler' from 'urllib.request' \
             (~\\AppData\\Local\\Headroom\\headroom\\runtime\\python\\Lib\\urllib\\request.py). \
             Did you mean: 'HTTPHandler'?",
        )
        .into();
        assert_eq!(
            classify_bootstrap_failure(&ssl).as_str(),
            "security_software"
        );
        // A missing file anywhere else is not a removed download.
        let other: anyhow::Error = make_command_failure(
            "ERROR: Could not install packages due to an OSError: [Errno 2] No such file or \
             directory: '/opt/x/site-packages/foo/RECORD'",
        )
        .into();
        assert_eq!(classify_bootstrap_failure(&other).as_str(), "other");
    }

    #[test]
    fn classify_bootstrap_failure_names_a_full_disk() {
        let pip: anyhow::Error = make_command_failure(
            "WARNING: Retrying after connection timed out\n\
             ERROR: Could not install packages due to an OSError: [Errno 28] No space left on device",
        )
        .into();
        assert_eq!(classify_bootstrap_failure(&pip).as_str(), "disk_full");
        let ours = anyhow::anyhow!(
            "extract python runtime: There is not enough space on the disk. (os error 112)"
        );
        assert_eq!(classify_bootstrap_failure(&ours).as_str(), "disk_full");
        let message = user_message_for(BootstrapFailureKind::DiskFull);
        assert!(
            message.contains("disk space") && message.contains("Try again"),
            "{message}"
        );
    }

    #[test]
    fn security_software_message_offers_a_retry_and_the_quarantine() {
        let message = user_message_for(BootstrapFailureKind::SecuritySoftware);
        assert!(message.contains("Try again"), "{message}");
        assert!(message.contains("quarantine"), "{message}");
    }

    #[test]
    fn classify_bootstrap_failure_flags_a_source_build_as_source_build() {
        // Unreachable while every install passes `--only-binary=:all:`; if it
        // fires, a wheel we promised is missing for this machine.
        let err: anyhow::Error = make_command_failure(
            "  error: subprocess-exited-with-error\n\
             error: command '/usr/bin/clang' failed with exit code 1\n\
             ERROR: Failed building wheel for hnswlib",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SourceBuild
        ));
    }

    #[test]
    fn permission_and_source_build_win_over_the_network_heuristic() {
        // Same trap as `unsupported_pin_wins_over_the_network_heuristic`: pip
        // names every index it consulted before it names the real failure.
        for (stderr, expected) in [
            (
                "WARNING: Retrying after connection timed out\n\
                 ERROR: Could not install packages due to an OSError: \
                 [Errno 13] Permission denied",
                "permission",
            ),
            (
                "WARNING: Retrying after connection timed out\n\
                 ERROR: Failed building wheel for hnswlib",
                "build",
            ),
        ] {
            let err: anyhow::Error = make_command_failure(stderr).into();
            assert_eq!(classify_bootstrap_failure(&err).as_str(), expected);
        }
    }

    #[test]
    fn no_failure_message_ever_asks_the_user_to_install_a_compiler() {
        // Needing a toolchain to install a desktop app is our bug, never the
        // user's homework -- `PIP_ONLY_BINARY` exists so it cannot be theirs.
        for kind in [
            BootstrapFailureKind::SslInterception,
            BootstrapFailureKind::NoUsableTempDir,
            BootstrapFailureKind::NetworkDownload,
            BootstrapFailureKind::UnsupportedPin,
            BootstrapFailureKind::Permission,
            BootstrapFailureKind::AppControlBlocked,
            BootstrapFailureKind::SecuritySoftware,
            BootstrapFailureKind::SourceBuild,
            BootstrapFailureKind::Other,
        ] {
            let msg = user_message_for(kind).to_ascii_lowercase();
            for banned in ["xcode", "command line tools", "compiler", "cargo", "rustup"] {
                assert!(
                    !msg.contains(banned),
                    "{} message tells the user about {banned}: {msg}",
                    kind.as_str()
                );
            }
        }
    }

    #[test]
    fn only_retryable_failures_mention_the_network() {
        // The bug behind RUST-1G was not the bad pin, it was that every cause
        // printed "check your internet connection" over a button that could
        // never work. Only NetworkDownload is actually retryable.
        for kind in [
            BootstrapFailureKind::UnsupportedPin,
            BootstrapFailureKind::Permission,
            BootstrapFailureKind::AppControlBlocked,
            BootstrapFailureKind::SecuritySoftware,
            BootstrapFailureKind::SourceBuild,
            BootstrapFailureKind::DiskFull,
        ] {
            let msg = user_message_for(kind).to_ascii_lowercase();
            assert!(
                !msg.contains("internet connection"),
                "{} blames the network: {msg}",
                kind.as_str()
            );
        }
        assert!(user_message_for(BootstrapFailureKind::NetworkDownload)
            .to_ascii_lowercase()
            .contains("internet connection"));
    }

    /// These messages show on every platform, so none may assume a Mac.
    #[test]
    fn cross_platform_failure_messages_do_not_assume_a_mac() {
        for kind in [
            BootstrapFailureKind::SslInterception,
            BootstrapFailureKind::NoUsableTempDir,
            BootstrapFailureKind::NetworkDownload,
            BootstrapFailureKind::UnsupportedPin,
            BootstrapFailureKind::Permission,
            BootstrapFailureKind::SecuritySoftware,
            BootstrapFailureKind::SourceBuild,
            BootstrapFailureKind::Other,
        ] {
            let msg = user_message_for(kind);
            for mac_only in ["your Mac", "this Mac"] {
                assert!(
                    !msg.contains(mac_only),
                    "{} message says {mac_only}: {msg}",
                    kind.as_str()
                );
            }
        }
        assert!(
            user_message_for(BootstrapFailureKind::NoUsableTempDir).contains("%TEMP%"),
            "Windows users need the folder that actually applies to them"
        );
    }

    #[test]
    fn unsupported_pin_wins_over_the_network_heuristic() {
        // pip echoes every index it consulted before reporting the resolution
        // failure, so a timeout word in that preamble must not steal the
        // classification and send the user to their network settings.
        let err: anyhow::Error = make_command_failure(
            "WARNING: Retrying after connection timed out\n\
             ERROR: No matching distribution found for onnxruntime==1.27.0",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::UnsupportedPin
        ));
    }

    #[test]
    fn total_index_fetch_failure_is_network_not_unsupported_pin() {
        // Verbatim shape from RUST-90/91 (one Intel mac behind TLS-breaking
        // middleware): pip could not fetch ANY index URL, so resolution said
        // "(from versions: none)" for a pin that exists everywhere. The user
        // needs their network fixed; the updater cannot help.
        let err: anyhow::Error = make_command_failure(
            "Could not fetch URL https://pypi.org/simple/aiohappyeyeballs/: \
             There was a problem confirming the ssl certificate: \
             HTTPSConnectionPool(host='pypi.org', port=443): Max retries \
             exceeded with url: /simple/aiohappyeyeballs/ (Caused by \
             SSLError(SSLEOFError(8, '[SSL: UNEXPECTED_EOF_WHILE_READING]'))) - skipping\n\
             ERROR: Could not find a version that satisfies the requirement \
             aiohappyeyeballs==2.6.2 (from versions: none)\n\
             ERROR: No matching distribution found for aiohappyeyeballs==2.6.2",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::NetworkDownload
        ));
    }

    #[test]
    fn unsupported_pin_message_sends_the_user_to_the_updater_not_the_network() {
        // The whole point: retrying is futile, so the copy must not imply it.
        let msg = user_message_for(BootstrapFailureKind::UnsupportedPin);
        assert!(msg.contains("Check for updates"));
        assert!(!msg.contains("internet connection"));
    }

    #[test]
    fn classify_bootstrap_failure_flags_certificate_verify_failed_as_ssl_interception() {
        let err: anyhow::Error = make_command_failure(
            "ssl.SSLError: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SslInterception
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_self_signed_with_hyphen_as_ssl_interception() {
        let err: anyhow::Error = make_command_failure(
            "Could not fetch URL: self-signed certificate in certificate chain",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SslInterception
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_self_signed_without_hyphen_as_ssl_interception() {
        let err: anyhow::Error = make_command_failure(
            "Could not fetch URL: self signed certificate in certificate chain",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SslInterception
        ));
    }

    /// Our own reqwest download (python-build-standalone) says it the rustls
    /// way. It also carries "error sending request", which read as a
    /// temporary network hiccup and sent the user to Try again forever.
    #[test]
    fn classify_bootstrap_failure_flags_rustls_unknown_issuer_as_ssl_interception() {
        let err = anyhow::anyhow!(
            "error sending request for url (https://github.com/astral-sh/python-build-standalone/releases/x.tar.gz): \
             client error (Connect): invalid peer certificate: UnknownIssuer"
        )
        .context("downloading https://github.com/astral-sh/python-build-standalone/releases/x.tar.gz");
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::SslInterception
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_no_usable_temporary_directory() {
        let err: anyhow::Error = make_command_failure(
            "FileNotFoundError: [Errno 2] No usable temporary directory found in \
             ['/var/folders/lp/.../T/', '/tmp', '/var/tmp', '/usr/tmp', \
             '/Users/x/Library/Application Support/Headroom/headroom']",
        )
        .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::NoUsableTempDir
        ));
    }

    #[test]
    fn classify_bootstrap_failure_flags_pip_connection_reset_as_network() {
        let err: anyhow::Error =
            make_command_failure("ConnectionResetError: [Errno 54] Connection reset by peer")
                .into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::NetworkDownload
        ));
    }

    /// The dedupe key must carry the fingerprint's category. RUST-6S's cut
    /// index page is `other/network` by pip's full output but `other` by its
    /// compact tail, so keyed off the tail it shared `other:other` with a
    /// genuinely unclassified failure, and whichever came second within 24h
    /// was suppressed though it was a different Sentry issue.
    #[test]
    fn bootstrap_capture_key_matches_the_fingerprint_category() {
        let err: anyhow::Error = make_command_failure(concat!(
            "WARNING: Retrying (Retry(total=9)) after connection broken by ",
            "'ProtocolError('Connection aborted.', RemoteDisconnected('Remote end closed ",
            "connection without response'))': /simple/protobuf/\n",
            "ERROR: Exception:\n",
            "Traceback (most recent call last):\n",
            "  File \"~\\pip\\_internal\\index\\collector.py\", line 231, in parse_links\n",
            "    data = json.loads(page.content)\n",
            "  File \"~\\python\\Lib\\json\\decoder.py\", line 354, in raw_decode\n",
            "    obj, end = self.scan_once(s, idx)\n",
            "               ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n",
            "json.decoder.JSONDecodeError: Unterminated string starting at: line 1 column ",
            "6420301 (char 6420300)\n",
        ))
        .into();
        let kind = classify_bootstrap_failure(&err);
        assert!(matches!(kind, BootstrapFailureKind::Other));
        assert_eq!(bootstrap_other_category(&err), "network");
        assert_eq!(bootstrap_capture_key(&err, kind), "other:network");
    }

    #[test]
    fn classify_bootstrap_failure_returns_other_for_unrelated_command_errors() {
        let err: anyhow::Error =
            make_command_failure("ModuleNotFoundError: No module named 'headroom'").into();
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::Other
        ));
    }

    #[test]
    fn classify_bootstrap_failure_returns_other_for_unrecognized_non_command_chain() {
        let err = anyhow::anyhow!("something unexpected went wrong");
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::Other
        ));
    }

    // ── read_applied_patterns_for_project + delete_applied_pattern ───────────

    fn write_claude_md_with_headroom_block(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("CLAUDE.md");
        let content = "\
# Project notes

Some unrelated content.

<!-- headroom:learn:start -->
## Headroom Learned Patterns
*Auto-generated by `headroom learn`*

### First Section
- First bullet.
- Second bullet.

### Second Section
- Third bullet.
<!-- headroom:learn:end -->
";
        std::fs::write(&path, content).expect("write CLAUDE.md");
        path
    }

    #[test]
    fn read_applied_patterns_returns_empty_when_no_files_exist() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let result = read_applied_patterns_for_project(tmp.path().to_str().unwrap());
        assert!(result.claude_md.is_empty(), "no CLAUDE.md → empty sections");
        // memory.md lives under ~/.claude — we don't override HOME here, so we
        // can't assert it's empty. The CLAUDE.md side covers the parsing path.
    }

    #[test]
    fn read_applied_patterns_parses_claude_md_headroom_block() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_claude_md_with_headroom_block(tmp.path());

        let result = read_applied_patterns_for_project(tmp.path().to_str().unwrap());
        let titles: Vec<&str> = result.claude_md.iter().map(|s| s.title.as_str()).collect();
        assert!(
            titles.contains(&"First Section"),
            "first section parsed, got titles: {titles:?}"
        );
        assert!(
            titles.contains(&"Second Section"),
            "second section parsed, got titles: {titles:?}"
        );
        let first = result
            .claude_md
            .iter()
            .find(|s| s.title == "First Section")
            .expect("first section");
        assert_eq!(first.bullets.len(), 2);
    }

    #[tokio::test]
    async fn read_applied_patterns_prefers_claude_local_md_over_legacy_claude_md() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_claude_md_with_headroom_block(tmp.path());
        let local = tmp.path().join("CLAUDE.local.md");
        std::fs::write(
            &local,
            "<!-- headroom:learn:start -->\n\
             ## Headroom Learned Patterns\n\
             ### Local Section\n\
             - Local bullet.\n\
             <!-- headroom:learn:end -->\n",
        )
        .expect("write CLAUDE.local.md");

        let result = read_applied_patterns_for_project(tmp.path().to_str().unwrap());
        let titles: Vec<&str> = result.claude_md.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["Local Section"],
            "CLAUDE.local.md block wins over the legacy CLAUDE.md block"
        );

        // Deletes must target the same file the read came from.
        delete_applied_pattern_in(
            &tmp.path().join("memory.db"),
            tmp.path().to_str().unwrap(),
            "claude",
            "Local Section",
            "Local bullet.",
        )
        .expect("delete bullet from CLAUDE.local.md");
        let on_disk = std::fs::read_to_string(&local).unwrap();
        assert!(
            !on_disk.contains("Local bullet."),
            "bullet removed from CLAUDE.local.md, got:\n{on_disk}"
        );
    }

    #[tokio::test]
    async fn delete_applied_pattern_removes_one_bullet_and_keeps_section() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_claude_md_with_headroom_block(tmp.path());

        delete_applied_pattern_in(
            &tmp.path().join("memory.db"),
            tmp.path().to_str().unwrap(),
            "claude",
            "First Section",
            "First bullet.",
        )
        .expect("delete bullet");

        let result = read_applied_patterns_for_project(tmp.path().to_str().unwrap());
        let first = result
            .claude_md
            .iter()
            .find(|s| s.title == "First Section")
            .expect("First Section preserved when one of two bullets deleted");
        assert_eq!(first.bullets, vec!["Second bullet.".to_string()]);
        assert!(
            result.claude_md.iter().any(|s| s.title == "Second Section"),
            "other sections preserved"
        );
    }

    #[tokio::test]
    async fn delete_applied_pattern_drops_last_section_and_keeps_block_parseable() {
        // Regression: deleting the last bullet in the last section used to
        // truncate the block's trailing end marker, leaving the file
        // unparseable. After the fix, the block must still be reparseable
        // and the surviving section intact.
        let tmp = tempfile::tempdir().expect("tempdir");
        write_claude_md_with_headroom_block(tmp.path());

        delete_applied_pattern_in(
            &tmp.path().join("memory.db"),
            tmp.path().to_str().unwrap(),
            "claude",
            "Second Section",
            "Third bullet.",
        )
        .expect("delete bullet");

        let result = read_applied_patterns_for_project(tmp.path().to_str().unwrap());
        let titles: Vec<&str> = result.claude_md.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["First Section"],
            "Second Section dropped, First Section preserved"
        );
        let first = result
            .claude_md
            .iter()
            .find(|s| s.title == "First Section")
            .expect("First Section");
        assert_eq!(
            first.bullets,
            vec!["First bullet.".to_string(), "Second bullet.".to_string()]
        );

        // The on-disk file should still contain the end marker so a future
        // read won't return an empty result.
        let on_disk = std::fs::read_to_string(tmp.path().join("CLAUDE.md")).unwrap();
        assert!(
            on_disk.contains("<!-- headroom:learn:end -->"),
            "end marker preserved on disk, got:\n{on_disk}"
        );
    }

    #[tokio::test]
    async fn delete_applied_pattern_rejects_unknown_file_kind() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_claude_md_with_headroom_block(tmp.path());

        let err = delete_applied_pattern_in(
            &tmp.path().join("memory.db"),
            tmp.path().to_str().unwrap(),
            "garbage",
            "First Section",
            "First bullet.",
        )
        .expect_err("unknown file_kind rejected");
        assert!(
            err.contains("Unknown file_kind"),
            "expected Unknown file_kind error, got: {err}"
        );
    }

    #[test]
    fn delete_applied_pattern_forgets_the_learned_rule_in_memory_db() {
        // The backend's traffic learner rebuilds every `Learned:` section from
        // memory.db on its next flush, so a bullet deleted only from the file
        // came back. Its source row has to go too; unrelated rows stay.
        let tmp = tempfile::tempdir().expect("tempdir");
        let rule = "Run tests with `uv run pytest` in /x/proj";
        std::fs::write(
            tmp.path().join("CLAUDE.local.md"),
            format!(
                "<!-- headroom:learn:start -->\n\
                 ## Headroom Learned Patterns\n\
                 ### Learned: environment\n\
                 - {rule}\n\
                 - Keep this rule\n\
                 <!-- headroom:learn:end -->\n"
            ),
        )
        .expect("write CLAUDE.local.md");
        let db = tmp.path().join("memory.db");
        let conn = rusqlite::Connection::open(&db).expect("open db");
        conn.execute(
            "CREATE TABLE memories (id TEXT PRIMARY KEY, content TEXT, metadata TEXT)",
            [],
        )
        .expect("create table");
        let learner = r#"{"source":"traffic_learner","category":"environment","evidence_count":7}"#;
        for (id, content, meta) in [
            ("deleted", rule, learner),
            ("kept", "Keep this rule", learner),
            ("other-source", rule, r#"{"source":"user"}"#),
        ] {
            conn.execute(
                "INSERT INTO memories (id, content, metadata) VALUES (?1, ?2, ?3)",
                [id, content, meta],
            )
            .expect("insert row");
        }

        delete_applied_pattern_in(
            &db,
            tmp.path().to_str().unwrap(),
            "claude",
            "Learned: environment",
            rule,
        )
        .expect("delete learned bullet");

        let ids: Vec<String> = conn
            .prepare("SELECT id FROM memories ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, vec!["kept".to_string(), "other-source".to_string()]);
        let on_disk = std::fs::read_to_string(tmp.path().join("CLAUDE.local.md")).unwrap();
        assert!(
            !on_disk.contains(rule),
            "bullet removed from file:\n{on_disk}"
        );
        assert!(on_disk.contains("- Keep this rule"));
    }

    #[test]
    fn watchdog_should_be_up_requires_runtime_installed() {
        // Even if every other gate is "ready", a missing runtime means the
        // watchdog should not expect Python to be reachable yet.
        assert!(!watchdog_should_be_up(false, false, false, false, false));
    }

    #[test]
    fn watchdog_should_be_up_when_all_gates_clear() {
        // Installed, not paused, not booting, not upgrading, not bypassed —
        // this is the one input combination that must return true.
        assert!(watchdog_should_be_up(true, false, false, false, false));
    }

    #[test]
    fn watchdog_should_be_up_respects_user_pause() {
        assert!(!watchdog_should_be_up(true, true, false, false, false));
    }

    #[test]
    fn watchdog_should_be_up_skips_during_boot() {
        assert!(!watchdog_should_be_up(true, false, true, false, false));
    }

    #[test]
    fn watchdog_should_be_up_skips_during_runtime_upgrade() {
        assert!(!watchdog_should_be_up(true, false, false, true, false));
    }

    /// Critical regression guard. Removing the bypass clause from
    /// `watchdog_should_be_up` would silently turn the watchdog into a thrash
    /// loop the moment the pricing gate fires — it would keep restarting
    /// Python while the bypass forwarder is doing its job, eventually
    /// tripping the auto-pause path that strips Claude Code's env var.
    #[test]
    fn watchdog_should_be_up_skips_when_pricing_gate_bypassed() {
        assert!(!watchdog_should_be_up(true, false, false, false, true));
    }

    /// The installer kills the window serving 6767 too, so the updater's
    /// teardown must unwire a spectator. Clearing `SPECTATING_TWIN` did not
    /// hold: the bind loop re-sets it every 15s, and a pass landing during
    /// `stop_headroom` skipped the unwire. Needs a twin and an installer, so
    /// pinned in source.
    #[test]
    fn updater_teardown_unwires_a_spectator_without_the_shared_flag() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, hook) = source
            .split_once(".on_before_exit(move || {")
            .expect("updater hook present");
        let hook = &hook[..hook.find("})").expect("hook end")];
        assert!(hook.contains("run_exit_teardown(&state, true);"), "{hook}");
        assert!(!hook.contains("SPECTATING_TWIN"), "{hook}");
        let (_, teardown) = source
            .split_once("fn run_exit_teardown(state: &AppState, installer_follows: bool) {")
            .expect("teardown present");
        assert!(teardown.contains(
            "if !installer_follows && proxy_intercept::SPECTATING_TWIN.load(Ordering::Acquire) {"
        ));
    }

    /// A second launch on Windows/Linux (a shortcut clicked during a slow first
    /// install, or any headroom:// link) runs until single-instance exits it
    /// from its plugin setup, which Tauri runs before the app's own `.setup`.
    /// Taking the bootstrap marker any earlier let that side process delete a
    /// running install's marker and file a false bootstrap_abandoned. Needs a
    /// real second process, so pinned in source.
    #[test]
    fn abandoned_bootstrap_is_taken_only_after_single_instance_can_exit() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, run) = source.split_once("\npub fn run() {").expect("run present");
        let run = &run[..run.find("\n}\n").expect("run end")];
        let setup = run.find(".setup(move |app| {").expect("setup closure");
        let take = run
            .find(".take_abandoned_bootstrap()")
            .expect("run takes the marker");
        assert!(
            setup < take,
            "the marker must be taken inside .setup, after plugin setup"
        );
    }

    /// The watchdog loop needs a running app, so these pin its ordering in
    /// source. The cold-boot wait runs for minutes; a user pause that lands
    /// meanwhile must not be overwritten by the give-up's auto-pause, which
    /// the self-heal then resumes without the client setups the pause cleared.
    #[test]
    fn watchdog_give_up_rechecks_live_state_after_the_cold_boot_wait() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, watchdog) = source
            .split_once("fn spawn_proxy_watchdog(")
            .expect("watchdog present");
        let (_, after_wait) = watchdog
            .split_once("state.wait_for_boot_validation(")
            .expect("cold-boot wait present");
        let before_give_up = &after_wait[..after_wait
            .find("\"watchdog: giving up after")
            .expect("give-up present")];
        for live in [
            "SHUTTING_DOWN.load(",
            "state.runtime_is_paused()",
            "state.runtime_upgrade_in_progress()",
        ] {
            assert!(
                before_give_up.contains(live),
                "give-up must re-read {live} after the wait: {before_give_up}"
            );
        }
    }

    /// An adopted backend (relaunch after a crash) is untracked, so the RUST-53
    /// teardown read it as dead on strike 1 and killed it mid-stream before the
    /// busy-not-wedged guard at give-up ever ran. The guard must also skip the
    /// respawn: the spawn pre-flight reclaims an orphan that misses /readyz.
    /// A backend killed mid-stream leaves a fresh traffic stamp; with its port
    /// closed it must count as dead, not busy (Windows rc9 pass: +9s respawn).
    #[test]
    fn recent_traffic_from_a_dead_backend_is_not_busy() {
        assert!(!super::busy_not_wedged_verdict(true, || false));
        assert!(super::busy_not_wedged_verdict(true, || true));
        let mut probed = false;
        assert!(!super::busy_not_wedged_verdict(false, || {
            probed = true;
            true
        }));
        assert!(!probed, "no traffic must not pay for the port probe");
    }

    #[test]
    fn watchdog_does_not_tear_down_a_busy_untracked_backend() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, watchdog) = source
            .split_once("fn spawn_proxy_watchdog(")
            .expect("watchdog present");
        let (_, teardown) = watchdog
            .split_once("if !state.tracked_child_alive() {")
            .expect("RUST-53 teardown present");
        let before_stop = &teardown[..teardown
            .find("state.stop_headroom();")
            .expect("teardown stops the backend")];
        assert!(
            before_stop.contains("backend_busy_not_wedged()") && before_stop.contains("continue;"),
            "busy guard must precede the untracked teardown: {before_stop}"
        );
    }

    /// resume_runtime un-pauses before it starts the backend, so a failed
    /// start used to leave the app unpaused with the clients the pause cleared
    /// still unrouted for the rest of the session.
    #[test]
    fn resume_restores_client_setups_even_when_the_backend_start_fails() {
        let source = include_str!("lib.rs").replace('\r', "");
        for name in [
            "fn start_headroom_blocking(",
            "fn force_restart_headroom_blocking(",
        ] {
            let (_, body) = source.split_once(name).expect("fn present");
            let body = &body[..body.find("\n}\n").expect("fn end")];
            let resume = body.find("resume_runtime()").expect("resumes");
            let restore = body.find("restore_client_setups").expect("restores");
            assert!(
                resume < restore && !body[resume..restore].contains('?'),
                "{name} must restore clients before propagating a resume error: {body}"
            );
        }
    }

    /// Attribute and body of one Tauri command. Where a command runs (main
    /// thread, async worker, blocking pool) needs a running app to observe, so
    /// the tests below pin it in source. Note that `#[tauri::command(async)]`
    /// on a sync fn runs the body inline on an async worker, not the blocking
    /// pool, so it only trades a UI freeze for worker starvation.
    fn tauri_command_source<'a>(source: &'a str, name: &str) -> (&'a str, &'a str) {
        let at = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("{name} present"));
        let attr = source[..at]
            .rfind("#[tauri::command")
            .unwrap_or_else(|| panic!("{name} attribute"));
        let end = at + source[at..].find("\n}\n").expect("command end");
        (&source[attr..at], &source[at..end])
    }

    /// pip, npx and asset downloads run for minutes; on an async worker two
    /// clicks on a 2-core machine froze the dashboard and runtime status.
    #[test]
    fn addon_commands_run_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        for name in ["install_addon", "set_addon_enabled", "uninstall_addon"] {
            let (_, body) = tauri_command_source(&source, name);
            assert!(
                body.contains("run_lifecycle_command("),
                "{name} must run on the blocking pool: {body}"
            );
        }
    }

    /// The transcript walk visits up to 40k entries; as a sync command it
    /// froze every webview and the tray on entering post_install.
    #[test]
    fn local_activity_ages_walk_runs_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (attr, body) = tauri_command_source(&source, "get_client_local_activity_ages");
        assert!(
            attr.trim_end().ends_with("async") && body.contains("spawn_blocking("),
            "the walk must leave the main thread for the blocking pool: {body}"
        );
    }

    /// An ungate starts the backend, and `ensure_headroom_running` waits out a
    /// cold boot (minutes). Awaited inline, the paywall stayed up and every
    /// other pricing refresh was skipped until Python opened its port.
    #[test]
    fn pricing_status_poll_applies_gates_off_the_ipc_path() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, body) = tauri_command_source(&source, "get_headroom_pricing_status");
        let detached = body
            .find("std::thread::spawn(")
            .expect("gates run on a detached thread");
        let gates = body
            .find("apply_pricing_gates(")
            .expect("gates still applied");
        assert!(
            body.contains("spawn_blocking(") && detached < gates,
            "the fetch belongs on the blocking pool and the gate on its own thread: {body}"
        );
    }

    #[test]
    fn learn_project_reads_run_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        for (command, read) in [
            ("get_headroom_learn_status", ".headroom_learn_status("),
            ("get_claude_code_projects", ".list_claude_code_projects("),
            ("open_claude_code", ".list_claude_code_projects("),
            (
                "list_applied_patterns",
                "read_applied_patterns_for_project(",
            ),
            (
                "list_applied_patterns_for_projects",
                "read_applied_patterns_for_project(",
            ),
        ] {
            let (attr, body) = tauri_command_source(&source, command);
            let before_read = body.split_once(read).expect("project read").0;
            assert!(
                attr.trim_end().ends_with("async") && before_read.contains("spawn_blocking("),
                "{command} must move project I/O off the UI and async workers: {body}"
            );
        }
    }

    /// A forced Re-check runs the CLI smoke tests and a `$SHELL -ilc` probe
    /// per missing CLI (up to 2s each with a heavy rc file).
    #[test]
    fn learn_prereq_probe_runs_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (attr, body) = tauri_command_source(&source, "get_headroom_learn_prereq_status");
        assert!(
            attr.trim_end().ends_with("async") && body.contains("spawn_blocking("),
            "the probe must leave the main thread for the blocking pool: {body}"
        );
    }

    /// Serena stats run `ps`, read today's logs and probe four ports on a
    /// cache miss, and the /readyz probe waits up to 5s; polled every 4s.
    #[test]
    fn activity_feed_runs_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, body) = tauri_command_source(&source, "get_activity_feed");
        assert!(
            body.contains("spawn_blocking("),
            "the snapshot must not block an async worker: {body}"
        );
    }

    /// Every Learn click re-probes both CLIs uncached, with a `$SHELL -ilc`
    /// fallback per missing one (2-4s without codex, even for a Claude run).
    #[test]
    fn learn_start_probes_prereqs_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, body) = tauri_command_source(&source, "start_headroom_learn");
        assert!(
            body.contains("spawn_blocking(detect_headroom_learn_prereq_status)")
                && !body.contains("detect_headroom_learn_prereq_status()"),
            "the prereq probe must not block an async worker: {body}"
        );
    }

    /// The observer runs from launch, before sign-in. Probing Codex there ran
    /// an XProtect-flagged `codex` and macOS showed "Malware Blocked" over the
    /// sign-in screen of a fresh install (2026-11-12).
    #[test]
    fn activity_observer_never_probes_codex() {
        let source = include_str!("lib.rs").replace('\r', "");
        let start = source
            .find("\nfn run_activity_observation(")
            .expect("observer fn");
        let body = &source[start..start + source[start..].find("\n}\n").expect("fn end")];
        assert!(
            body.contains("state.claude_cli_available()")
                && !body.contains("learn_prereq")
                && !body.to_lowercase().contains("codex"),
            "the observer must not run codex: {body}"
        );
    }

    /// curl|bash (or irm|iex) runs 30-60s with no timeout; a sync body under
    /// `command(async)` pinned an async worker for all of it.
    #[test]
    fn claude_code_cli_install_runs_on_the_blocking_pool() {
        let source = include_str!("lib.rs").replace('\r', "");
        let (attr, body) = tauri_command_source(&source, "install_claude_code_cli");
        assert!(
            attr.trim_end().ends_with("async") && body.contains("spawn_blocking("),
            "the installer must run on the blocking pool: {attr}{body}"
        );
    }

    /// reqwest's blocking client panics on an async worker in a debug build
    /// (RUST-NA/NB/NC, "Cannot drop a runtime in a context where blocking is
    /// not allowed") and parks the worker for the whole request in release.
    /// Every async command that reaches a blocking HTTP call leaves the worker.
    #[test]
    fn async_commands_keep_blocking_http_off_async_workers() {
        let source = include_str!("lib.rs").replace('\r', "");
        let source = &source[..source.find("#[cfg(test)]\nmod tests").expect("tests")];
        let blocking_http = [
            "pricing::",
            "fetch_transformations_feed(",
            "list_client_connectors(",
            "client_adapters::apply_client_setup(",
            "verify_client_setup(",
            ".dashboard()",
        ];
        let mut checked = Vec::new();
        for (at, _) in source.match_indices("#[tauri::command") {
            let fn_at = at + source[at..].find("fn ").expect("command fn");
            let end = fn_at + source[fn_at..].find("\n}\n").expect("command end");
            let (attr, body) = (&source[at..fn_at], &source[fn_at..end]);
            let is_async = attr.contains("(async)") || attr.trim_end().ends_with("async");
            // Fire-and-forget: posts from its own thread.
            let scanned = body.replace("pricing::report_funnel_step", "");
            if !is_async || !blocking_http.iter().any(|m| scanned.contains(m)) {
                continue;
            }
            assert!(
                body.contains("spawn_blocking(") || body.contains("std::thread::spawn("),
                "blocking HTTP on an async worker: {body}"
            );
            checked.push(&body[3..body.find('(').expect("fn name")]);
        }
        for name in [
            "get_launch_flags",
            "get_client_connectors",
            "activate_headroom_account",
            "apply_client_setup",
        ] {
            assert!(checked.contains(&name), "{name} not scanned: {checked:?}");
        }
    }

    #[test]
    fn auto_resume_backoff_escalates_then_caps() {
        use std::time::Duration;
        // 30s -> 1m -> 2m for the first three attempts, then a 5m cap that holds
        // for all later attempts so a persistent outage retries indefinitely
        // without hammering restart.
        assert_eq!(auto_resume_backoff(0), Duration::from_secs(30));
        assert_eq!(auto_resume_backoff(1), Duration::from_secs(60));
        assert_eq!(auto_resume_backoff(2), Duration::from_secs(120));
        assert_eq!(auto_resume_backoff(3), Duration::from_secs(300));
        assert_eq!(auto_resume_backoff(50), Duration::from_secs(300));
    }

    #[test]
    fn lost_base_retry_backoff_escalates_to_hourly() {
        use std::time::Duration;
        assert_eq!(lost_base_retry_backoff(0), Duration::from_secs(60));
        assert_eq!(lost_base_retry_backoff(1), Duration::from_secs(300));
        assert_eq!(lost_base_retry_backoff(2), Duration::from_secs(900));
        assert_eq!(lost_base_retry_backoff(3), Duration::from_secs(3600));
        assert_eq!(lost_base_retry_backoff(40), Duration::from_secs(3600));
    }

    /// Every reqwest client must decide, explicitly, whether it honors the
    /// user's system proxy. reqwest 0.12 delegates proxy discovery to
    /// hyper-util, which has no loopback exemption anywhere:
    ///
    /// - Windows reads HKCU `Internet Settings\ProxyServer` and applies it to
    ///   http AND https, taking its bypass list only from `ProxyOverride`.
    ///   WinINET's `<local>` token is copied through as a literal string that
    ///   can never match `127.0.0.1`, so even a correctly configured corporate
    ///   proxy fails to exempt loopback.
    /// - macOS reads `HTTPProxy`/`HTTPSProxy` and ignores `ExceptionsList` and
    ///   `ExcludeSimpleHostnames` entirely, so the user's own bypass list is
    ///   not consulted at all.
    ///
    /// A user with any system proxy enabled therefore has our /readyz, /livez,
    /// /stats and feed polls sent to that proxy, and a healthy backend reads as
    /// unreachable. That is the same class as the v2rayN `socks4://` crashes
    /// (RUST-9F/9T/AT/AS/AY/B3/B5), which only ever got fixed for the backend
    /// child's env, not for our own HTTP calls.
    ///
    /// So: a client that talks to loopback calls `.no_proxy()`. A client that
    /// talks to the internet must keep honoring the proxy (corporate networks
    /// need it) and says so with a `// proxy-ok:` comment above the builder.
    /// Adding a client without either is the regression this guards.
    ///
    /// Loopback clients also call `.tls_built_in_root_certs(false)`: every
    /// other build loads the OS trust store (~130ms on macOS), and the /stats,
    /// feed and readyz polls build a client every few seconds over plain http.
    /// A `// roots-ok: <why>` comment in the chain exempts one that needs them.
    #[test]
    fn every_reqwest_client_decides_about_the_system_proxy() {
        // Split so this needle does not match its own source line.
        let needle = concat!("Client::", "builder()");
        let sources = [
            ("analytics.rs", include_str!("analytics.rs")),
            ("client_adapters.rs", include_str!("client_adapters.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("pricing.rs", include_str!("pricing.rs")),
            ("proxy_intercept.rs", include_str!("proxy_intercept.rs")),
            ("state.rs", include_str!("state.rs")),
            ("tool_manager.rs", include_str!("tool_manager.rs")),
        ];

        let mut undecided = Vec::new();
        let mut loads_trust_store = Vec::new();
        let mut decided = 0usize;
        for (name, source) in sources {
            let lines: Vec<&str> = source.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if !line.contains(needle) {
                    continue;
                }
                // The builder chain runs to its `.build()`; 40 lines is well
                // clear of the longest one (the asset downloader, at 5).
                let end = (i..lines.len().min(i + 40))
                    .find(|&j| lines[j].contains(".build()"))
                    .unwrap_or(i);
                let chain = lines[i..=end].join("\n");
                let marked = i > 0 && lines[i - 1].contains("proxy-ok:");
                if chain.contains(".no_proxy()") || marked {
                    decided += 1;
                } else {
                    undecided.push(format!("{name}:{}", i + 1));
                }
                if chain.contains(".no_proxy()")
                    && !chain.contains(".tls_built_in_root_certs(false)")
                    && !chain.contains("roots-ok:")
                {
                    loads_trust_store.push(format!("{name}:{}", i + 1));
                }
            }
        }
        assert!(
            loads_trust_store.is_empty(),
            "loopback reqwest client(s) loading the OS trust store: {loads_trust_store:?}. \
             Add .tls_built_in_root_certs(false) next to .no_proxy()."
        );

        assert!(
            undecided.is_empty(),
            "reqwest client(s) with no system-proxy decision: {undecided:?}. \
             Add .no_proxy() if it talks to 127.0.0.1, or a `// proxy-ok: <why>` \
             comment above the builder if it must honor the user's proxy."
        );
        // Tripwire against the scan silently matching nothing (a rename of the
        // builder API, or the include_str! paths drifting).
        assert!(
            decided >= 15,
            "expected to find the known reqwest clients, found only {decided}"
        );
    }

    /// Ordering guard for the give-up path. `capture_watchdog_give_up`
    /// re-probes the backend and sleeps ~4s to sample a CPU rate, so running it
    /// before the bypass flip holds every in-flight request on the unreachable
    /// backend branch for that whole window — purely to decide a Sentry level.
    /// Setting the flag tears nothing down, so it must come first.
    #[test]
    fn watchdog_give_up_flips_bypass_before_capturing_diagnostics() {
        let source = include_str!("lib.rs");
        let start = source
            .find("fn spawn_proxy_watchdog")
            .expect("watchdog implementation exists");
        let body = &source[start..];

        let bypass_flip = body
            .find(".store(true, std::sync::atomic::Ordering::Release)")
            .expect("give-up path flips proxy_bypass");
        let capture = body
            .find("capture_watchdog_give_up(")
            .expect("give-up path captures diagnostics");

        assert!(
            bypass_flip < capture,
            "proxy_bypass must be set before capture_watchdog_give_up, which sleeps ~4s"
        );
    }

    #[test]
    fn is_port_conflict_failure_matches_non_headroom_bail() {
        assert!(is_port_conflict_failure(
            "port 6768 is occupied by a non-headroom process (python3.1 pid 1073); ..."
        ));
    }

    #[test]
    fn tray_updates_after_the_event_loop_died_log_below_sentry() {
        assert_eq!(
            crate::tray_update_failure_level(&tauri::Error::FailedToReceiveMessage),
            log::Level::Info
        );
        assert_eq!(
            crate::tray_update_failure_level(&tauri::Error::WebviewNotFound),
            log::Level::Warn
        );
    }

    #[test]
    fn start_failure_cut_short_by_exit_logs_below_sentry() {
        // RUST-N0: the auto-learn toggle restarted the proxy as the user quit.
        assert_eq!(
            crate::start_failure_log_level(
                "app is shutting down; stopped the headroom proxy mid-startup"
            ),
            log::Level::Info
        );
        assert_eq!(
            crate::start_failure_log_level(
                "headroom exited with exit status: 1 before opening port 6768"
            ),
            log::Level::Warn
        );
        // RUST-PW: Portuguese Windows, App Control blocked the venv launcher.
        assert_eq!(
            crate::start_failure_log_level(
                "starting headroom background process: headroom.exe proxy --port 6768: \
                 Uma politica de Controle de Aplicativo bloqueou este arquivo. (os error 4551)"
            ),
            log::Level::Info
        );
    }

    #[test]
    fn is_port_conflict_failure_matches_already_running_message() {
        // Distinct from a foreign-process conflict: a stale headroom child
        // still bound to the port.
        assert!(is_port_conflict_failure(
            "spawn aborted: headroom proxy already running on port 6768"
        ));
    }

    #[test]
    fn is_port_conflict_failure_rejects_unrelated_errors() {
        // Generic startup failures must NOT route to the rate-limited port-
        // conflict fingerprint — they need the Error-level capture.
        assert!(!is_port_conflict_failure(
            "ModuleNotFoundError: No module named 'headroom'"
        ));
        assert!(!is_port_conflict_failure(
            "venv interpreter exited with status 1"
        ));
        assert!(!is_port_conflict_failure(""));
    }

    #[test]
    fn headroom_start_failure_category_collapses_the_argv_grab_bag() {
        // RUST-9F/AF/AH/AJ/AK: one condition, five issues, because the
        // un-fingerprinted message carried the program path and full argv.
        use super::headroom_start_failure_category as cat;

        // The exit status is the bug class and survives; the port does not.
        assert_eq!(
            cat("exited with status exit code: 0xffffffff before opening port 6768"),
            "exited-0xffffffff"
        );
        assert_eq!(
            cat("exited with status exit status: 1 before opening port 6768"),
            "exited-1"
        );
        // A different port is the SAME bug -- this is what used to split.
        assert_eq!(
            cat("exited with status exit status: 1 before opening port 6767"),
            "exited-1"
        );
        assert_eq!(
            cat("exited with status signal: 6 (SIGABRT) before opening port 6768"),
            "exited-signal: 6 (SIGABRT)"
        );
        // The two non-exit shapes stay separate: a wedged start and a crashed
        // one are different bugs.
        assert_eq!(
            cat("never opened port 6768 within 45000ms"),
            "startup-timeout"
        );
        assert_eq!(
            cat("wait check failed: No child processes (os error 10)"),
            "wait-check-failed"
        );
        assert_eq!(cat("something upstream changed"), "other");
    }

    #[test]
    fn a_backend_the_session_teardown_ended_is_not_a_give_up() {
        // RUST-T5 verbatim: DBG_TERMINATE_PROCESS, as std formats it.
        assert!(crate::child_exit_is_session_teardown(
            "exit code: 1073807364"
        ));
        assert!(crate::child_exit_is_session_teardown(
            "exit code: 0xc000013a"
        ));
        // A child that could not start may be App Control, not a logoff.
        assert!(!crate::child_exit_is_session_teardown(
            "exit code: 0xc0000142"
        ));
        assert!(!crate::child_exit_is_session_teardown("exit code: 0"));
        assert!(!crate::child_exit_is_session_teardown("exit code: 1"));
        assert!(!crate::child_exit_is_session_teardown("exit status: 1"));
        assert!(!crate::child_exit_is_session_teardown(
            "still_alive_or_untracked"
        ));
    }

    #[test]
    fn build_watchdog_give_up_report_uses_exit_status_when_present() {
        let report = build_watchdog_give_up_report(
            3,
            false,
            false,
            Some("exit status: 1".to_string()),
            Some("Traceback (most recent call last):\n  ...".to_string()),
            None,
            None,
            false,
            None,
            None,
            "ok".to_string(),
        );
        assert_eq!(report.tracked_child_exit_status, "exit status: 1");
        assert_eq!(report.consecutive_failures, 3);
        assert_eq!(
            report.message,
            "proxy_unreachable_post_boot (auto_paused after 3 failures)"
        );
        assert_eq!(
            report.log_tail.as_deref(),
            Some("Traceback (most recent call last):\n  ...")
        );
    }

    #[test]
    fn build_watchdog_give_up_report_falls_back_when_child_untracked() {
        // headroom_process_exited returns None when no Child handle is held
        // or the OS hasn't reaped the child. Payload must still be useful.
        let report = build_watchdog_give_up_report(
            5,
            true,
            false,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            "refused".to_string(),
        );
        assert_eq!(report.tracked_child_exit_status, "still_alive_or_untracked");
        assert!(report.bypass_active);
        assert!(report.log_tail.is_none());
    }

    #[test]
    fn build_watchdog_give_up_report_drops_empty_log_tail() {
        // tail_log_file returns "" when the log file is missing or unreadable.
        // Empty tails must not become an empty `proxy_log_tail` Sentry extra.
        let report = build_watchdog_give_up_report(
            3,
            false,
            false,
            None,
            Some(String::new()),
            None,
            None,
            false,
            None,
            None,
            "timeout".to_string(),
        );
        assert!(report.log_tail.is_none());
    }

    #[test]
    fn build_watchdog_give_up_report_propagates_upgrade_flag() {
        let report = build_watchdog_give_up_report(
            3,
            false,
            true,
            None,
            None,
            None,
            None,
            false,
            None,
            None,
            "timeout".to_string(),
        );
        assert!(report.runtime_upgrade_in_progress);
    }

    #[test]
    fn build_watchdog_give_up_report_carries_last_startup_error() {
        let report = build_watchdog_give_up_report(
            3,
            false,
            false,
            None,
            None,
            Some("Address already in use (os error 48)".to_string()),
            None,
            false,
            None,
            None,
            "refused".to_string(),
        );
        assert_eq!(
            report.last_startup_error.as_deref(),
            Some("Address already in use (os error 48)")
        );
    }

    #[test]
    fn build_watchdog_give_up_report_drops_empty_last_startup_error() {
        let report = build_watchdog_give_up_report(
            3,
            false,
            false,
            None,
            None,
            Some(String::new()),
            None,
            false,
            None,
            None,
            "ok".to_string(),
        );
        assert!(report.last_startup_error.is_none());
    }

    #[test]
    fn build_watchdog_give_up_report_carries_diagnostic_fields() {
        // Busy-event-loop signature: process alive, port still binds,
        // backend /readyz times out, log silent for ~30s.
        let report = build_watchdog_give_up_report(
            3,
            false,
            false,
            None,
            None,
            None,
            Some(54321),
            true,
            Some(120),
            Some(30),
            "timeout".to_string(),
        );
        assert_eq!(report.tracked_pid, Some(54321));
        assert!(report.port_accepts_tcp);
        assert_eq!(report.process_cpu_secs, Some(120));
        assert_eq!(report.log_silent_secs, Some(30));
        assert_eq!(report.backend_readyz_outcome, "timeout");
    }

    #[test]
    fn readyz_failed_checks_csv_lists_only_unhealthy_sorted() {
        let body = serde_json::json!({
            "checks": {
                "startup": { "ready": true },
                "upstream": { "ready": false },
                "memory": { "ready": false },
                "cache": { "ready": true },
            }
        });
        assert_eq!(readyz_failed_checks_csv(&body), "memory,upstream");
    }

    /// RUST-5E: a sleep-wake `upstream` blip on a machine where the kompress
    /// model never loaded produced `http_503:kompress,upstream`, which is not
    /// upstream-*only*, so the watchdog force-killed a healthy backend and
    /// auto-paused. Soft checks must not reach the outcome string.
    #[test]
    fn readyz_failed_checks_csv_drops_optional_checks() {
        let body = serde_json::json!({
            "checks": {
                "upstream": { "ready": false },
                // 0.33+ backends flag it; older ones only have the name.
                "kompress": { "ready": false, "optional": true },
                "embeddings": { "ready": false, "optional": true },
            }
        });
        assert_eq!(readyz_failed_checks_csv(&body), "upstream");
        assert!(readyz_failure_is_upstream_only(&format!(
            "http_503:{}",
            readyz_failed_checks_csv(&body)
        )));

        let legacy = serde_json::json!({
            "checks": { "upstream": { "ready": false }, "kompress": { "ready": false } }
        });
        assert_eq!(readyz_failed_checks_csv(&legacy), "upstream");

        // A genuinely wedged core still reports, optional siblings or not.
        let wedged = serde_json::json!({
            "checks": { "memory": { "ready": false }, "kompress": { "ready": false } }
        });
        assert_eq!(readyz_failed_checks_csv(&wedged), "memory");
    }

    #[test]
    fn readyz_failed_checks_csv_empty_when_all_ready_or_no_checks() {
        let all_ready = serde_json::json!({ "checks": { "upstream": { "ready": true } } });
        assert_eq!(readyz_failed_checks_csv(&all_ready), "");
        let no_checks = serde_json::json!({ "ready": false });
        assert_eq!(readyz_failed_checks_csv(&no_checks), "");
    }

    #[test]
    fn client_setup_error_kind_buckets_by_io_shape() {
        let enospc =
            anyhow::Error::new(std::io::Error::from_raw_os_error(28)).context("creating backup");
        assert_eq!(client_setup_error_kind(&enospc), "no_space");

        let exists = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
            .context("renaming codex config");
        assert_eq!(client_setup_error_kind(&exists), "already_exists");

        let not_found = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(client_setup_error_kind(&not_found), "not_found");

        // No io::Error in the chain -> "other".
        assert_eq!(client_setup_error_kind(&anyhow::anyhow!("boom")), "other");
    }

    #[test]
    fn a_client_setup_refused_for_a_port_holder_is_not_reported() {
        // RUST-5A: the designed refusal while another program holds 6767 went
        // to Sentry at Error on every Connect click.
        let refused = anyhow::anyhow!(crate::client_adapters::PORT_HOLDER_REFUSAL);
        assert!(!client_setup_failure_is_reportable(&refused));
        // The platform's own disk-full code: ENOSPC (28) on unix,
        // ERROR_DISK_FULL (112) on Windows, where 28 is ERROR_OUT_OF_PAPER.
        let disk_full_code = if cfg!(windows) { 112 } else { 28 };
        let disk_full = anyhow::Error::new(std::io::Error::from_raw_os_error(disk_full_code))
            .context("creating backup");
        assert!(!client_setup_failure_is_reportable(&disk_full));
        // A real code failure still is.
        let exists = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
            .context("renaming codex config");
        assert!(client_setup_failure_is_reportable(&exists));
    }

    #[test]
    fn readyz_fingerprint_key_buckets_shapes_and_drops_cardinality() {
        assert_eq!(readyz_outcome_fingerprint_key("ok"), "readyz_ok");
        assert_eq!(readyz_outcome_fingerprint_key("timeout"), "readyz_timeout");
        assert_eq!(readyz_outcome_fingerprint_key("refused"), "readyz_refused");
        // high-cardinality tails collapse to one bucket
        assert_eq!(readyz_outcome_fingerprint_key("http_503"), "readyz_503");
        assert_eq!(
            readyz_outcome_fingerprint_key("http_503:memory,upstream"),
            "readyz_503"
        );
        assert_eq!(
            readyz_outcome_fingerprint_key("http_500"),
            "readyz_http_other"
        );
        assert_eq!(
            readyz_outcome_fingerprint_key("error: connection reset by peer"),
            "readyz_error"
        );
    }

    #[test]
    fn child_state_fingerprint_key_splits_alive_from_untracked() {
        // exit_status present -> the child died, regardless of pid.
        assert_eq!(
            child_state_fingerprint_key("exited_with_1", Some(42)),
            "child_exited"
        );
        assert_eq!(
            child_state_fingerprint_key("exited_with_1", None),
            "child_exited"
        );
        // "still_alive_or_untracked" splits on pid presence: a tracked pid is a
        // genuinely-alive (mid-boot) child; None is no handle / backend absent.
        assert_eq!(
            child_state_fingerprint_key("still_alive_or_untracked", Some(42)),
            "child_alive"
        );
        assert_eq!(
            child_state_fingerprint_key("still_alive_or_untracked", None),
            "child_untracked"
        );
    }

    #[test]
    fn classify_backend_readyz_retries_bare_503_once() {
        // Bare http_503 = unreadable body under load; a second read that
        // parses must win (RUST-2X: upstream-only blips were misclassified
        // as wedged-core and force-killed).
        let mut calls = 0;
        let (outcome, body) = classify_backend_readyz(|| {
            calls += 1;
            if calls == 1 {
                ("http_503".to_string(), None)
            } else {
                ("http_503:upstream".to_string(), Some("{...}".to_string()))
            }
        });
        assert_eq!(calls, 2);
        assert_eq!(outcome, "http_503:upstream");
        assert_eq!(body.as_deref(), Some("{...}"));

        // Two bare results stand as a wedge signal.
        let mut calls = 0;
        let (outcome, _) = classify_backend_readyz(|| {
            calls += 1;
            ("http_503".to_string(), None)
        });
        assert_eq!(calls, 2);
        assert_eq!(outcome, "http_503");

        // Anything other than bare http_503 is accepted on the first probe.
        for first in ["ok", "http_503:upstream", "timeout", "refused"] {
            let mut calls = 0;
            let (outcome, _) = classify_backend_readyz(|| {
                calls += 1;
                (first.to_string(), None)
            });
            assert_eq!(calls, 1);
            assert_eq!(outcome, first);
        }
    }

    #[test]
    fn pool_wedge_restarts_on_close_strikes_and_rests_between_restarts() {
        let t0 = std::time::Instant::now();
        let min = |m: u64| t0 + std::time::Duration::from_secs(m * 60);
        let mut watch = super::PoolWedgeWatch::new(5);
        assert!(
            !watch.should_restart(7, min(1)),
            "two strikes are not a wedge"
        );
        assert!(
            !watch.should_restart(7, min(11)),
            "strikes spread past the window age out"
        );
        assert!(
            watch.should_restart(10, min(12)),
            "three in a window restart"
        );
        watch.restarted(min(12));
        assert!(
            !watch.should_restart(20, min(20)),
            "a wedge right after a restart waits out the gap"
        );
        assert!(
            !watch.should_restart(20, min(43)),
            "strikes held back by the gap are stale once the pool recovers"
        );
        assert!(watch.should_restart(23, min(44)));
    }

    #[test]
    fn pool_wedge_counts_close_strikes_across_the_watchdogs_startup_window() {
        let t0 = std::time::Instant::now();
        let min = |m: u64| t0 + std::time::Duration::from_secs(m * 60);
        let mut watch = super::PoolWedgeWatch::new(0);
        assert!(!watch.should_restart(2, min(9)));
        assert!(watch.should_restart(3, min(10)));
    }

    #[test]
    fn pool_wedge_recovery_preserves_a_pause_or_gate_changed_during_the_stop() {
        let (_, recovery) = include_str!("lib.rs")
            .split_once("fn restart_pool_wedge(")
            .expect("pool wedge recovery present");
        let (recovery, _) = recovery
            .split_once("fn spawn_proxy_watchdog(")
            .expect("end of pool wedge recovery");
        assert!(recovery.contains("state.stop_headroom_for_pool_wedge(observed_pid)"));
        assert!(recovery.contains("state.ensure_headroom_running()"));
        assert!(!recovery.contains("state.resume_runtime()"));
    }

    #[test]
    fn pool_wedge_recovery_can_run_when_readyz_reports_only_upstream_unhealthy() {
        let (_, watchdog) = include_str!("lib.rs")
            .split_once("fn spawn_proxy_watchdog(")
            .expect("watchdog present");
        let (_, reprobe) = watchdog
            .split_once("let tolerant_outcome =")
            .expect("direct readiness probe present");
        let (reprobe, _) = reprobe
            .split_once("if tolerant_outcome == \"ok\" {")
            .expect("end of common re-probe handling");
        assert!(reprobe.contains("if tolerant_outcome == \"ok\" || upstream_only"));
        assert!(reprobe.contains("readyz_failure_is_upstream_only(&tolerant_outcome)"));
        assert!(reprobe.contains("else if pool_wedged"));
        assert!(
            reprobe.contains("restart_pool_wedge(&state, runtime.headroom_pid, &mut pool_wedge)")
        );
    }

    #[test]
    fn readyz_failure_is_upstream_only_matches_only_upstream() {
        assert!(readyz_failure_is_upstream_only("http_503:upstream"));
        assert!(!readyz_failure_is_upstream_only("http_503:upstream,memory"));
        assert!(!readyz_failure_is_upstream_only("http_503:memory"));
        assert!(!readyz_failure_is_upstream_only("http_503"));
        assert!(!readyz_failure_is_upstream_only("ok"));
        assert!(!readyz_failure_is_upstream_only("timeout"));
    }

    #[test]
    fn readyz_failure_has_core_unhealthy_ignores_upstream_only() {
        assert!(readyz_failure_has_core_unhealthy("http_503:memory"));
        assert!(readyz_failure_has_core_unhealthy(
            "http_503:upstream,memory"
        ));
        assert!(readyz_failure_has_core_unhealthy(
            "http_503:startup,upstream"
        ));
        assert!(!readyz_failure_has_core_unhealthy("http_503:upstream"));
        assert!(!readyz_failure_has_core_unhealthy("http_503"));
        assert!(!readyz_failure_has_core_unhealthy("ok"));
        assert!(!readyz_failure_has_core_unhealthy("timeout"));
    }

    #[test]
    fn cpu_rate_indicates_burn_separates_spin_from_boundary_tick() {
        // Real spin: ~1 CPU-sec per wall-sec over the window.
        assert!(cpu_rate_indicates_burn(100, 104, 4.0));
        // Lone boundary tick: a single +1 over a ~4s window is rate 0.25.
        assert!(!cpu_rate_indicates_burn(100, 101, 4.0));
        // Idle: counter flat.
        assert!(!cpu_rate_indicates_burn(100, 100, 4.0));
        // Exactly at the 0.5 threshold does not count (strictly greater).
        assert!(!cpu_rate_indicates_burn(100, 102, 4.0));
        assert!(cpu_rate_indicates_burn(100, 103, 4.0));
    }

    #[test]
    fn cpu_rate_indicates_burn_guards_degenerate_inputs() {
        // Zero elapsed: avoid divide-by-zero, report not burning.
        assert!(!cpu_rate_indicates_burn(100, 200, 0.0));
        // `ps` counter going backwards (pid reuse / sampling skew): saturating
        // sub yields 0, not a panic or huge rate.
        assert!(!cpu_rate_indicates_burn(200, 100, 4.0));
    }

    #[test]
    fn learn_agent_tags_round_trip_with_parse() {
        // The Sentry tag values are a grouping contract: renaming one silently
        // splits every historical event for that agent into a new bucket.
        for agent in [
            LearnAgent::Claude,
            LearnAgent::Codex,
            LearnAgent::Opencode,
            LearnAgent::Grok,
        ] {
            assert_eq!(LearnAgent::parse(agent.as_tag()), Ok(agent));
        }
    }

    /// RUST-74 arrived with `reason` = "LLM analysis failed: `claude -p ...`
    /// failed (exit 1):" and nothing after the colon, 14 events over six users'
    /// machines that no fix could be aimed at. The capture now attaches the
    /// analyzer's stderr tail -- and must attach ONLY that: stdout echoes
    /// written memory files back verbatim (see `learn_step_label`), so reading
    /// it here would start shipping users' project content to Sentry.
    #[test]
    fn learn_llm_failure_capture_attaches_stderr_tail_and_never_stdout() {
        let source = include_str!("lib.rs");
        let (_, after) = source
            .split_once(r#"set_tag("learn_outcome", "llm_analysis_failed")"#)
            .expect("capture block present");
        let block = &after[..after.find("capture_message").expect("capture block end")];
        assert!(
            block.contains("tail_lines(&stderr"),
            "the analyzer's stderr tail is the only cause context we have: {block}"
        );
        assert!(
            !block.contains("&stdout") && !block.contains("&merged"),
            "stdout carries memory-file contents and must never reach Sentry: {block}"
        );
    }

    #[test]
    fn learn_failure_is_agent_auth_matches_the_cli_login_prompts() {
        // RUST-B6 verbatim: four events whose only content was the child CLI
        // saying nobody is signed in.
        let stderr = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nNot logged in \u{b7} Please run /login\n";
        assert!(learn_failure_is_agent_auth(stderr));
        assert!(learn_failure_is_agent_auth(
            "Error: not authenticated. Please run `codex login`."
        ));
        assert!(learn_failure_is_agent_auth(
            "AuthenticationError: invalid API key"
        ));
        assert!(learn_failure_is_agent_auth("Your OAuth token has expired."));
        // RUST-BN verbatim: expired session the CLI could not refresh.
        assert!(learn_failure_is_agent_auth(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nFailed to authenticate: OAuth session expired and could not be refreshed"
        ));
        // RUST-RT verbatim: Codex's verdict on a revoked refresh token.
        assert!(learn_failure_is_agent_auth(
            "ERROR: Your access token could not be refreshed. Please log out and sign in again."
        ));
        // RUST-T2 verbatim: Codex with no login and no API key.
        assert!(learn_failure_is_agent_auth(
            "LLM analysis failed: `codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1):\nMissing OpenAI API key.\n\nSet the environment variable OPENAI_API_KEY and re-run this command."
        ));
        // RUST-T6 verbatim: Codex's verdict on a key OpenAI never issued.
        assert!(learn_failure_is_agent_auth(
            "ERROR: unexpected status 401 Unauthorized: Incorrect API key provided: ollama-l******odex. You can find your API key at https://platform.openai.com/account/api-keys."
        ));
    }

    #[test]
    fn learn_failure_is_agent_auth_does_not_swallow_real_failures() {
        // None of these are auth: the "run /login" remedy would be wrong
        // advice. (The usage-limit line is user-environment too, but it is the
        // LIMIT classifier's job, with its own remedy.)
        for stderr in [
            "LLM analysis failed: `claude -p` did not respond within 120s.",
            "ModuleNotFoundError: No module named 'headroom.learn'",
            "Error: rate limit exceeded, try again later",
            "usage limit reached for this session",
            "",
        ] {
            assert!(!learn_failure_is_agent_auth(stderr), "for: {stderr}");
        }
    }

    #[test]
    fn learn_failure_unparseable_output_is_the_models_answer_not_ours() {
        // RUST-B7, verbatim shape: upstream appends the answer it could not
        // parse, which is the model's analysis of the user's own sessions.
        let stderr = "LLM analysis failed: `claude -p --output-format stream-json --verbose` \
                      returned unparseable output. First 2000 chars:\n```json\n{\n  \
                      \"context_file_rules\": [";
        assert!(learn_failure_is_agent_unparseable_output(stderr));
        // A CLI that failed on its own terms still reports: its diagnosis is
        // on stderr and there is something for us to act on.
        assert!(!learn_failure_is_agent_unparseable_output(
            "LLM analysis failed: `claude -p` failed (exit 1):\nAPI Error: 400 prompt too long"
        ));
        assert!(!learn_failure_is_agent_unparseable_output(""));
    }

    #[test]
    fn learn_failure_agent_limit_line_matches_the_cli_limit_messages() {
        // RUST-BF verbatim: the child CLI's diagnosis on the line after
        // upstream's marker.
        let stderr = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nYou've hit your session limit \u{b7} resets 9:10am (America/Chicago)\n";
        let line = learn_failure_agent_limit_line(stderr).expect("should match");
        // The matched line (not the marker) so the hint carries the reset time.
        assert!(line.starts_with("You've hit your session limit"), "{line}");
        assert!(line.contains("resets 9:10am"), "{line}");

        assert!(learn_failure_agent_limit_line("usage limit reached for this session").is_some());
        assert!(learn_failure_agent_limit_line("You've hit your usage limit.").is_some());

        // RUST-EB verbatim: a credit ceiling, worded so that none of the
        // session/usage needles above touch it. It reached Sentry as an Error
        // and handed the user the raw exit status instead of the reset time.
        let spend = "You've hit your individual spend limit \u{b7} run /usage-credits to raise it, or visit claude.ai/admin-settings/usage \u{b7} your session limit resets 9:30pm (America/Sao_Paulo)";
        assert_eq!(learn_failure_agent_limit_line(spend), Some(spend));
    }

    #[test]
    fn learn_failure_agent_limit_line_does_not_swallow_real_failures() {
        // None of these is a usage window. The first two keep reporting; the
        // login prompt is the auth class and the credit balance the API-error
        // class (learn_failure_agent_api_error_line), each with its own hint.
        for stderr in [
            "LLM analysis failed: `claude -p` did not respond within 120s.",
            "Error: rate limit exceeded, try again later",
            "Not logged in \u{b7} Please run /login",
            "Credit balance is too low",
            // "limit" in a project's own echoed source must not match.
            "const SESSION_LIMIT = 5;",
            "",
        ] {
            assert!(
                learn_failure_agent_limit_line(stderr).is_none(),
                "for: {stderr}"
            );
        }
    }

    #[test]
    fn learn_failure_agent_limit_line_matches_the_weekly_window() {
        // RUST-EP verbatim: a fourth wording, matched by none of the needles.
        let weekly = "You've hit your weekly limit \u{b7} resets 2am (Europe/Berlin)";
        assert_eq!(learn_failure_agent_limit_line(weekly), Some(weekly));
        // The shape rule, not the needle: any future window wording.
        assert!(learn_failure_agent_limit_line("You've hit your Opus limit for today").is_some());
    }

    #[test]
    fn learn_failure_agent_limit_line_matches_the_reached_wording() {
        // RUST-FM verbatim.
        let fable = "You've reached your Fable limit. Switch to another model, or manage usage credits at claude.ai/admin-settings/usage, to continue.";
        assert_eq!(learn_failure_agent_limit_line(fable), Some(fable));
        // RUST-FV verbatim: no "limit" in it at all.
        let credits = "You're out of usage credits. Switch to another model, or manage usage credits at claude.ai/settings/usage?from=cc_cli_limit_message, to continue.";
        assert_eq!(learn_failure_agent_limit_line(credits), Some(credits));
        // RUST-M8 verbatim.
        let extra = "You're out of extra usage \u{b7} resets 1:40pm (Europe/Lisbon)";
        assert_eq!(learn_failure_agent_limit_line(extra), Some(extra));
        // RUST-QQ verbatim (Codex).
        let workspace = "ERROR: Your workspace is out of credits. Ask your workspace owner to refill in order to continue.";
        assert_eq!(learn_failure_agent_limit_line(workspace), Some(workspace));
        // RUST-W8 verbatim (Codex on an Ollama Cloud model), after its
        // reconnect lines.
        let ollama = "ERROR: stream disconnected before completion: Add usage credits or subscribe and save up to 66%: https://ollama.com/plans (ref: 2ba04edb-7d50-4461-abb3-b144d71d7ea3)";
        let stderr = format!("ERROR: Reconnecting... 5/5\n{ollama}\n");
        assert_eq!(learn_failure_agent_limit_line(&stderr), Some(ollama));
    }

    #[test]
    fn learn_failure_agent_cli_torn_down_reads_the_clis_own_exit() {
        // RUST-XN verbatim: Python prints the Windows code unsigned.
        let codex = "LLM analysis failed: `~\\AppData\\Roaming\\npm\\codex.CMD exec \
                     --skip-git-repo-check` failed (exit 1073807364):\r\nReading prompt from stdin...";
        assert!(super::learn_failure_agent_cli_torn_down(codex));
        assert!(super::learn_failure_agent_cli_torn_down(
            "`claude -p` failed (exit 3221225786):"
        ));
        // An ordinary failure, and one App Control may have caused, still report.
        for stderr in [
            "`claude -p` failed (exit 1):\nAPI Error: 500",
            "`codex exec` failed (exit 3221225794):",
            "Usage: headroom learn [OPTIONS]",
        ] {
            assert!(
                !super::learn_failure_agent_cli_torn_down(stderr),
                "{stderr}"
            );
        }
    }

    #[test]
    fn learn_run_reports_dll_init_failure_from_either_process() {
        use super::learn_run_is_session_teardown;

        // App Control can end headroom learn itself before Python emits stderr.
        assert!(!learn_run_is_session_teardown(
            Some(crate::state::STATUS_DLL_INIT_FAILED),
            ""
        ));
        assert!(!learn_run_is_session_teardown(
            Some(1),
            "LLM analysis failed: `codex exec` failed (exit 3221225794):"
        ));
        assert!(learn_run_is_session_teardown(Some(1073807364), ""));
        assert!(learn_run_is_session_teardown(
            Some(1),
            "LLM analysis failed: `codex exec` failed (exit 1073807364):"
        ));
    }

    #[test]
    fn learn_failure_agent_api_error_line_matches_the_cli_api_relay() {
        // One week of RUST-FQ/FS/FF/FN/FP/G9, verbatim: the child CLI's
        // diagnosis on the line after upstream's marker.
        let marker = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\n";
        for diagnosis in [
            "API Error: 400 status code (no body)",
            "API Error: Rate limit reached",
            "API Error: 502 Upstream service error. The upstream provider is temporarily unavailable.",
            "API Error: 404 {\"type\":\"error\",\"error\":{\"type\":\"not_found_error\"}}",
            "Credit balance is too low",
            "Your organization has disabled Claude subscription access for Claude Code \u{b7} Use an Anthropic API key instead, or ask your admin to enable access",
            // RUST-HH verbatim: the account may not use the >200k window its
            // CLI asked for. Our digest is capped well under that, so the
            // entitlement is the whole cause.
            "Usage credits are required for long context requests.",
            // RUST-X7 verbatim: the model the CLI picked needs credits.
            "Fable 5.2 requires usage credits. Switch to another model, or manage usage credits at https://claude.ai/settings/usage?from=cc_cli_limit_message, to continue.",
            // RUST-M8 verbatim: an account restriction with its own appeal link.
            "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted",
            // RUST-Q2/Q4 verbatim, from `codex exec`.
            "ERROR: Selected model is at capacity. Please try a different model.",
            // RUST-XS verbatim: billing on the account, with its own remedy.
            "Claude Code can't use your Claude subscription, usually because a payment is past due \u{b7} Pay or renew at https://claude.ai/settings/billing (if you just paid, try again shortly), or use an Anthropic API key instead",
        ] {
            let stderr = format!("{marker}{diagnosis}\n  Analysis failed: ...\n");
            assert_eq!(
                learn_failure_agent_api_error_line(&stderr),
                Some(diagnosis),
                "for: {diagnosis}"
            );
        }
        // Not the class: our own analyzer verdicts, and a project's echoed
        // source mentioning the words.
        for stderr in [
            "Usage: headroom learn [OPTIONS]",
            "returned unparseable output. First 2000 chars:",
            "const API_ERROR = 'API Error: fake';",
            "Prompt is too long",
            // RUST-BK: a 400 that is ours (the digest we build), in both the
            // CLI's raw shape and the API's JSON body.
            "API Error: 400 prompt too long",
            "API Error: 400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 213462 tokens > 200000 maximum\"}}",
            "",
        ] {
            assert!(
                learn_failure_agent_api_error_line(stderr).is_none(),
                "for: {stderr}"
            );
        }
    }

    #[test]
    fn learn_failure_is_agent_api_unreachable_matches_the_idle_watchdog() {
        // RUST-F4 verbatim: upstream's own idle timeout, no CLI output at all.
        assert!(learn_failure_is_agent_api_unreachable(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` produced no output for 180s. Check network connectivity, raise HEADROOM_LEARN_CLI_IDLE_TIMEOUT_SECS, or try a different backend with --model <litellm-model-name>."
        ));
    }

    #[test]
    fn learn_failure_is_agent_api_unreachable_matches_codex_giving_up() {
        // RUST-P2: codex 0.160.0 against a dead route with its retries
        // bounded, verbatim after the analyzer's marker and the prompt elision.
        assert!(learn_failure_is_agent_api_unreachable(
            "LLM analysis failed: `codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1):\nReading prompt from stdin...\n[prompt omitted]\nERROR: Reconnecting... 5/5\nERROR: Connection failed: error sending request\n"
        ));
        // The unbounded run is still reported: past the bound, a 900s
        // timeout is a codex that was busy, not one that could not connect.
        assert!(!learn_failure_is_agent_api_unreachable(
            "LLM analysis failed: `codex exec --skip-git-repo-check` did not respond within 900s. Check network connectivity, raise HEADROOM_LEARN_CLI_TIMEOUT_SECS, or try a different backend with --model <litellm-model-name>."
        ));
        // RUST-WZ, real tail: our backend never reached OpenAI, so codex's
        // last word is the backend's 502.
        assert!(learn_failure_is_agent_api_unreachable(
            "ERROR: Reconnecting... 5/5\nERROR: unexpected status 502 Bad Gateway: event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"connection_error\", \"message\": \"Failed to connect to upstream API. (request_id=hr_1794754342_000641)\", \"code\": \"upstream_unreachable\"}, \"request_id\": \"hr_1794754342_000641\"}, url: http://127.0.0.1:6767/v1/responses\n"
        ));
        // A 5xx that is our backend's own fault keeps reporting.
        assert!(!learn_failure_is_agent_api_unreachable(
            "ERROR: unexpected status 500 Internal Server Error: {\"error\": {\"type\": \"api_error\", \"code\": \"internal_error\"}}\n"
        ));
    }

    #[test]
    fn learn_failure_is_agent_api_unreachable_only_on_a_statusless_retry_storm() {
        // RUST-EW verbatim: claude-cli retried its API ten times, never got a
        // status back, and gave up. Nothing on our side changes that.
        let storm = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\n{\"type\":\"system\",\"subtype\":\"api_retry\",\"attempt\":8,\"max_retries\":10,\"retry_delay_ms\":38510,\"error_status\":null,\"error\":\"unknown\",\"session_id\":\"083b154e\"}\n";
        assert!(learn_failure_is_agent_api_unreachable(storm));
        // A retry storm around a REAL status is OURS (RUST-BK: a prompt we
        // built too long) and must keep reporting.
        let ours = "{\"type\":\"system\",\"subtype\":\"api_retry\",\"attempt\":1,\"max_retries\":10,\"error_status\":400,\"error\":\"prompt is too long\"}";
        assert!(!learn_failure_is_agent_api_unreachable(ours));
        // Mixed: a statusless blip, then the real 400. The run is still OURS,
        // so the null line must not buy it a suppression.
        assert!(!learn_failure_is_agent_api_unreachable(&format!(
            "{storm}{ours}\n"
        )));
        for stderr in [
            "LLM analysis failed: `claude -p` did not respond within 120s.",
            "API Error: 400 status code (no body)",
            "",
        ] {
            assert!(
                !learn_failure_is_agent_api_unreachable(stderr),
                "for: {stderr}"
            );
        }
    }

    #[test]
    fn learn_network_retry_does_not_hide_a_later_prompt_or_internal_error() {
        let network = "ERROR: unexpected status 502 Bad Gateway: event: error\ndata: {\"error\": {\"code\": \"upstream_unreachable\"}}\n";
        assert!(learn_failure_is_agent_api_unreachable(network));
        for final_error in [
            "ERROR: unexpected status 400 Bad Request: {\"error\": {\"message\": \"prompt is too long\"}}\n",
            "ERROR: unexpected status 500 Internal Server Error: {\"error\": {\"code\": \"internal_error\"}}\n",
        ] {
            assert!(
                !learn_failure_is_agent_api_unreachable(&format!("{network}{final_error}")),
                "the final failure must remain actionable: {final_error}"
            );
        }
        assert!(learn_failure_is_agent_api_unreachable(&format!(
            "{network}ERROR: unexpected status 504 Gateway Timeout: {{\"error\": {{\"code\": \"upstream_timeout\"}}}}\n"
        )));
    }

    #[test]
    fn learn_failure_is_agent_config_broken_matches_a_bad_model_catalog() {
        // RUST-PA verbatim, minus the analyzer's log prefix.
        assert!(learn_failure_is_agent_config_broken(
            "LLM analysis failed: `codex exec --skip-git-repo-check` failed (exit 1):\nWARNING: failed to clean up stale arg0 temp dirs: Permission denied (os error 13)\nError: failed to parse model_catalog_json path `~/.codex/ollama-launch-models.json` as JSON: missing field `supports_reasoning_summaries` at line 422 column 5\n"
        ));
        // RUST-TB verbatim: our compact tip's line appended under `[features]`.
        assert!(learn_failure_is_agent_config_broken(
            "LLM analysis failed: `codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1):\nError loading config.toml: invalid type: integer `150000`, expected a boolean\nin `features`\n"
        ));
        // A customer 2026-12-10 verbatim (Windows 11, wheel 0.45.0): openai/codex#46114.
        assert!(learn_failure_is_agent_config_broken(
            "LLM analysis failed: `codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1): Reading prompt from stdin... 2026-12-10T22:31:52.170841Z ERROR codex_core::session: Failed to create session: failed to load AGENTS.md instructions for environment `local`: fs sandbox helper failed with status exit code: 1: windows sandbox failed: elevated Windows sandbox requires effective `:root` read access"
        ));
        assert!(!learn_failure_is_agent_config_broken(
            "LLM analysis failed: `codex exec` failed (exit 1):\nError: stream disconnected\n"
        ));
    }

    #[test]
    fn learn_failure_is_agent_install_broken_matches_a_shim_without_its_exe() {
        // RUST-TX verbatim: npm's claude.cmd pointing at a missing claude.exe.
        assert!(learn_failure_is_agent_install_broken(
            "LLM analysis failed: `~\\AppData\\Roaming\\npm\\claude.CMD -p --output-format stream-json` failed (exit 1):\r\n'\"~\\AppData\\Roaming\\npm\\\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\"' is not recognized as an internal or external command,\r\noperable program or batch file.\r\n"
        ));
        assert!(!learn_failure_is_agent_install_broken(
            "LLM analysis failed: `claude -p` failed (exit 1):\nAPI Error: 500\n"
        ));
    }

    #[test]
    fn learn_failure_is_agent_cli_outdated_matches_an_unknown_flag_only() {
        // RUST-K9 verbatim: a stale CLI that predates upstream's stream flag.
        assert!(learn_failure_is_agent_cli_outdated(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose --include-partial-messages` failed (exit 1):\nerror: unknown option '--include-partial-messages'\n"
        ));
        assert!(learn_failure_is_agent_cli_outdated(
            "LLM analysis failed: `codex exec --json` failed (exit 2):\nerror: unexpected argument '--json' found\n"
        ));
        assert!(learn_failure_is_agent_cli_outdated(
            "error: unknown option '--tools'"
        ));
        for stderr in [
            "Error: No such option: --foo",
            // A flag no CLI has is an upstream break, not a stale install.
            "error: unknown option '--include-partial-mesages'",
            "error: unexpected argument '--made-up' found",
            "API Error: 400 status code (no body)",
            "",
        ] {
            assert!(
                !learn_failure_is_agent_cli_outdated(stderr),
                "for: {stderr}"
            );
        }
    }

    #[test]
    fn learn_failure_is_agent_model_rejected_matches_the_cli_tag_only() {
        // RUST-BQ verbatim: a custom model override the CLI's backend rejects.
        assert!(learn_failure_is_agent_model_rejected(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\n[claude-code:unrecognized_model] {\"model\":\"mimo-v2.5\",\"query_source\":\"generate_session_title\"}\nAPI Error: 400 status code (no body)"
        ));
        // RUST-DE verbatim: the user's CLI is older than the model needs.
        assert!(learn_failure_is_agent_model_rejected(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nAPI Error: 400 Claude Code 2.1.228 does not support this model; version 2.1.251 or newer is required. Run 'claude update', or update the Claude desktop app, then try again."
        ));
        // RUST-KE verbatim: a model name the backend does not know.
        assert!(learn_failure_is_agent_model_rejected(
            "LLM analysis failed: `claude -p --output-format stream-json --verbose --include-partial-messages` failed (exit 1):\nThere's an issue with the selected model (zen/claude-opus-5-5). It may not exist or you may not have access to it. Run /model to pick a different model."
        ));
        // RUST-NM verbatim: a Codex model the user's ChatGPT plan lacks.
        assert!(learn_failure_is_agent_model_rejected(
            "LLM analysis failed: `codex exec --skip-git-repo-check` failed (exit 1):\nERROR: {\"detail\":\"The 'gpt-5.6-sol' model is not supported when using Codex with a ChatGPT account.\"}"
        ));
        // RUST-SV verbatim: a Codex CLI older than the model its config picks.
        assert!(learn_failure_is_agent_model_rejected(
            "LLM analysis failed: `codex exec --skip-git-repo-check -c features.unbounded_connection_retries=false` failed (exit 1):\nERROR: {\"detail\":\"The 'gpt-6-astra' model requires a newer version of Codex. Please upgrade to the latest app or CLI and try again.\"}"
        ));
        // These must keep reporting: they are ours to fix (or transient).
        for stderr in [
            "LLM analysis failed: `claude -p` did not respond within 120s.",
            "API Error: 400 status code (no body)",
            "Prompt is too long",
            "",
        ] {
            assert!(
                !learn_failure_is_agent_model_rejected(stderr),
                "for: {stderr}"
            );
        }
    }

    #[test]
    fn learn_agent_limit_hint_echoes_the_reset_time_and_names_the_cli() {
        let hint = learn_agent_limit_hint(
            LearnAgent::Claude,
            "You've hit your session limit \u{b7} resets 9:10am (America/Chicago)",
        );
        assert!(hint.contains("Claude Code"), "{hint}");
        assert!(hint.contains("resets 9:10am"), "{hint}");
        assert!(learn_agent_limit_hint(LearnAgent::Codex, "usage limit reached").contains("Codex"));
    }

    #[test]
    fn learn_failure_signature_source_joins_the_dangling_marker_line() {
        // Upstream's marker ends at a colon and appends the child's real
        // diagnosis on the next line. Fingerprinting the marker alone put every
        // distinct cause on one issue (RUST-74, then RUST-B6).
        let stderr = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nNot logged in \u{b7} Please run /login\n";
        let signature = learn_failure_signature_source(stderr);
        assert!(signature.contains("Not logged in"), "got: {signature}");

        // Two different causes behind the same marker must not collapse.
        let other = "LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nCredit balance is too low\n";
        assert_ne!(signature, learn_failure_signature_source(other));
    }

    #[test]
    fn learn_failure_signature_source_never_joins_a_dump_marker() {
        // RUST-B7: "First 2000 chars:" introduces the model's raw output,
        // derived from the user's own sessions. It ends at a colon like the
        // exit marker does, but must never be pulled into a Sentry title.
        let stderr = "LLM analysis failed: `claude -p --output-format stream-json --verbose` \
                      returned unparseable output. First 2000 chars:\n\
                      {\"type\":\"assistant\",\"text\":\"The auth module in src/login.ts ...\"}\n";
        let signature = learn_failure_signature_source(stderr);
        assert!(signature.ends_with("First 2000 chars:"), "got: {signature}");
        assert!(!signature.contains("login.ts"), "got: {signature}");
    }

    #[test]
    fn learn_failure_signature_source_skips_unrelated_stderr_preamble() {
        // RUST-BC: an onnxruntime C-API warning from upstream's own logger is
        // the first stderr line on any host with onnxruntime < 1.24. It has
        // nothing to do with the failure, and fingerprinting it merged every
        // distinct learn failure on those machines onto one issue.
        let preamble = "onnxruntime 1.20 exposes an older C API than Rust detection requires (1.24+); leaving ORT_DYLIB_PATH unset and using Python detection\n";
        let stderr = format!(
            "{preamble}LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nCredit balance is too low\n"
        );
        let signature = learn_failure_signature_source(&stderr);
        assert!(
            signature.contains("Credit balance is too low"),
            "got: {signature}"
        );
        assert!(!signature.contains("onnxruntime"), "got: {signature}");

        // Two causes behind the same preamble must still not collapse.
        let other = format!(
            "{preamble}LLM analysis failed: `claude -p --output-format stream-json --verbose` failed (exit 1):\nNot logged in \u{b7} Please run /login\n"
        );
        assert_ne!(signature, learn_failure_signature_source(&other));

        // No marker anywhere: the first line is still all there is.
        assert!(
            learn_failure_signature_source(preamble).starts_with("onnxruntime 1.20"),
            "preamble-only stderr should fall back to line one"
        );
    }

    /// RUST-3F: the "project path is not readable" suppression matched the
    /// SIGNATURE, and Click puts its usage banner first and the verdict last,
    /// so the signature never contains the verdict and the suppression never
    /// fired. Every ejected external volume filed an event. Locks in the shape
    /// that makes signature-matching wrong, so the guard cannot drift back.
    #[test]
    fn learn_failure_click_unreadable_project_is_invisible_to_the_signature() {
        let stderr = "Usage: headroom learn [OPTIONS]\n\
                      Try 'headroom learn --help' for help.\n\
                      \n\
                      Error: Invalid value for '--project': Path \
                      '/Volumes/zodlightning/sites/nutribaba' is not readable.\n";
        let signature = learn_failure_signature(&learn_failure_signature_source(stderr));
        assert!(
            !signature.contains("is not readable"),
            "signature must not be what the guard tests: {signature}"
        );
        // ...but the raw stderr always is, which is what the guard now reads.
        assert!(stderr.contains("is not readable"), "{stderr}");
    }

    #[test]
    fn learn_failure_signature_source_unwraps_python_log_records() {
        // RUST-KQ: the wheel's basicConfig format put a timestamped INFO line
        // first, so every event got its own fingerprint and no cause in the title.
        let stderr = "2026-09-30 23:57:46,378 - headroom.learn.analyzer - INFO - HEADROOM_LEARN_CLI=claude \u{2014} using claude CLI backend\n\
                      2026-10-01 00:12:47,900 - headroom.learn.analyzer - WARNING - LLM analysis failed: `claude -p --output-format stream-json --verbose` exceeded the 900s hard cap.\n  \
                      Analysis failed: `claude -p --output-format stream-json --verbose` exceeded the 900s hard cap.\n";
        assert_eq!(
            learn_failure_signature_source(stderr),
            "LLM analysis failed: `claude -p --output-format stream-json --verbose` exceeded the 900s hard cap."
        );
        // A logged `failed (exit N):` marker still joins its reason line.
        let marker = "2026-10-01 00:12:47,900 - headroom.learn.analyzer - WARNING - LLM analysis failed: `claude -p` failed (exit 1):\nCredit balance is too low\n";
        assert_eq!(
            learn_failure_signature_source(marker),
            "LLM analysis failed: `claude -p` failed (exit 1): Credit balance is too low"
        );
    }

    #[test]
    fn learn_failure_signature_source_takes_codex_verdict_not_its_banner() {
        // RUST-KT: codex's stderr after the marker, prompt echo dropped by the
        // wheel (#3928; the learn_prompt_echo vendor before 0.41.0). The banner line grouped every Codex failure
        // as one cause-less issue; the request ids would split one per event.
        let codex = |verdict: &str| {
            format!(
                "2026-10-01 14:09:48,279 - headroom.learn.analyzer - WARNING - LLM analysis failed: `codex exec --skip-git-repo-check` failed (exit 1):\n\
                 Reading prompt from stdin...\nOpenAI Codex v0.159.2\n--------\nmodel: gpt-5.6-sol\n--------\nuser\n[prompt omitted]\n\
                 2026-10-01T12:14:29.724211Z ERROR codex_api::endpoint::responses_websocket: failed to connect to websocket: HTTP error: 401 Unauthorized\n\
                 ERROR: Reconnecting... 5/5\n{verdict}\n"
            )
        };
        let stderr = codex("ERROR: unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.openai.com/v1/responses, cf-ray: a43b638e9ffc8239-AMS, request id: req_ffc7141fa5204c0fb9aab93aa7a9bd22");
        let signature = learn_failure_signature_source(&stderr);
        assert_eq!(
            signature,
            "LLM analysis failed: `codex exec --skip-git-repo-check` failed (exit 1): ERROR: unexpected status 401 Unauthorized: Missing bearer or basic authentication in header"
        );
        assert!(learn_failure_is_agent_auth(&stderr));
        let other = codex("ERROR: stream disconnected before completion");
        assert!(learn_failure_signature_source(&other)
            .ends_with("stream disconnected before completion"));
        assert!(!learn_failure_is_agent_auth(&other));
        // RUST-QV: Codex 0.163's app-server refusal, character count cut.
        let too_large = codex("Error: turn/start: turn/start failed: Input exceeds the maximum length of 1048576 characters. (code -32602), data: {\"input_error_code\":\"input_too_large\",\"max_chars\":1048576,\"actual_chars\":1786526}");
        assert!(learn_failure_signature_source(&too_large).ends_with(
            "failed (exit 1): Error: turn/start: turn/start failed: Input exceeds the maximum length of 1048576 characters. (code -32602)"
        ));
        // RUST-QV on 0.9.43: Codex 0.45's indented JSON status body.
        let json_body = codex("ERROR: unexpected status 400 Bad Request: {\n  \"error\": {\n    \"message\": \"Unsupported model\",\n    \"type\": \"invalid_request_error\",\n    \"param\": null,\n    \"code\": null\n  }\n}");
        assert!(learn_failure_signature_source(&json_body).ends_with(
            "failed (exit 1): ERROR: unexpected status 400 Bad Request: { \"message\": \"Unsupported model\","
        ));
        // No verdict line (a wheel without the vendor cut it off): as before.
        assert!(learn_failure_signature_source(
            "LLM analysis failed: `codex exec` failed (exit 1):\nReading prompt from stdin...\nOpenAI Codex\n"
        )
        .ends_with("Reading prompt from stdin..."));
    }

    #[test]
    fn learn_failure_signature_source_names_a_tracebacks_exception() {
        // RUST-HJ: every uncaught exception was titled by the header.
        let opencode = "Traceback (most recent call last):\n  File \"~/x/headroom/learn/plugins/opencode.py\", line 115, in discover_projects\n    cursor.execute(\nsqlite3.OperationalError: no such table: session\n";
        assert_eq!(
            learn_failure_signature_source(opencode),
            "sqlite3.OperationalError: no such table: session"
        );
        let denied = "Traceback (most recent call last):\n  File \"learn.py\", line 9, in learn\nPermissionError: [Errno 13] Permission denied: '/Users/ann/.claude/projects/-/memory'\n";
        assert_eq!(
            learn_failure_signature_source(denied),
            "PermissionError: [Errno 13] Permission denied: '...'"
        );
        assert_eq!(
            super::learn_quoted_paths_elided("ModuleNotFoundError: No module named 'headroom'"),
            "ModuleNotFoundError: No module named 'headroom'"
        );
    }

    #[test]
    fn learn_failure_signature_source_leaves_a_self_contained_line_alone() {
        let stderr = "ModuleNotFoundError: No module named 'headroom'\nTraceback follows\n";
        assert_eq!(
            learn_failure_signature_source(stderr),
            "ModuleNotFoundError: No module named 'headroom'"
        );
        assert_eq!(learn_failure_signature_source("   \n\n"), "no output");
    }

    #[test]
    fn learn_agent_auth_hint_names_the_cli_the_run_shelled_out_to() {
        let hint = learn_agent_auth_hint(LearnAgent::Claude);
        assert!(hint.contains("Claude Code"), "got: {hint}");
        assert!(hint.contains("`claude`"), "got: {hint}");
        assert!(learn_agent_auth_hint(LearnAgent::Codex).contains("`codex`"));
    }

    /// OpenCode and Grok scans run their analysis on Claude Code, else Codex.
    /// A failure hint that named the scanned agent sent the user to sign in to
    /// a CLI the scan never used.
    #[test]
    fn learn_hints_name_the_cli_the_analysis_ran_on() {
        for agent in [LearnAgent::Opencode, LearnAgent::Grok] {
            let hint = learn_agent_auth_hint(learn_analysis_agent(agent, true));
            assert!(hint.contains("Claude Code"), "got: {hint}");
            assert!(hint.contains("`claude`"), "got: {hint}");

            let codex = learn_analysis_agent(agent, false);
            assert!(learn_agent_auth_hint(codex).contains("`codex`"));
            let outdated = learn_agent_cli_outdated_hint(codex);
            assert!(outdated.contains("Codex CLI"), "got: {outdated}");
        }
        assert_eq!(
            learn_analysis_agent(LearnAgent::Claude, false),
            LearnAgent::Claude
        );
        assert_eq!(
            learn_analysis_agent(LearnAgent::Codex, true),
            LearnAgent::Codex
        );
    }

    /// Upstream dumps the model's unparseable answer after the marker, and
    /// that answer is an analysis of the user's own sessions: a rule quoting
    /// "not authenticated" or a usage-limit line is not the CLI's verdict,
    /// which only exists when the CLI failed and so left no answer to dump.
    #[test]
    fn learn_failure_classifiers_ignore_the_dumped_model_answer() {
        let stderr = "WARNING - LLM analysis failed: `claude -p --output-format stream-json \
                      --verbose` returned unparseable output. Head and tail of the output:\n\
                      Rules: `gh` says not authenticated in CI; Invalid API key in .env.\n\
                      You've hit your usage limit \u{b7} resets 9am\n\
                      API Error: 500 from the staging deploy\n\
                      error: unknown option '--verbose'\n\
                      Path 'fixtures' is not readable.\n\
                        Analysis failed: `claude -p` returned unparseable output.\n";
        assert!(learn_failure_is_agent_unparseable_output(stderr));
        let diagnosis = learn_failure_diagnosis(stderr);
        assert!(!learn_failure_is_agent_auth(diagnosis), "{diagnosis}");
        assert_eq!(learn_failure_agent_limit_line(diagnosis), None);
        assert_eq!(learn_failure_agent_api_error_line(diagnosis), None);
        assert!(!learn_failure_is_agent_cli_outdated(diagnosis));
        assert!(!diagnosis.contains("is not readable"), "{diagnosis}");
        assert!(learn_agent_unparseable_output_hint(LearnAgent::Claude).contains("scan again"));

        // A CLI that failed on its own terms keeps its whole diagnosis.
        let auth = "LLM analysis failed: `claude -p` failed (exit 1):\nNot logged in \u{b7} Please run /login\n";
        assert_eq!(learn_failure_diagnosis(auth), auth);

        // The run reads every classifier but the dump marker off the diagnosis.
        let source = include_str!("lib.rs").replace('\r', "");
        let (_, run) = source
            .split_once("fn finish_headroom_learn_run(")
            .expect("run fn present");
        let run = &run[..run.find("\nfn ").expect("run fn end")];
        for raw in [
            "learn_failure_is_agent_auth(&stderr)",
            "learn_failure_agent_limit_line(&stderr)",
            "learn_failure_agent_api_error_line(&stderr)",
            "learn_failure_is_agent_model_rejected(&stderr)",
            "learn_failure_is_agent_api_unreachable(&stderr)",
            "learn_failure_is_agent_cli_outdated(&stderr)",
            "stderr.contains(\"is not readable\")",
        ] {
            assert!(!run.contains(raw), "{raw} still reads the dumped answer");
        }
    }

    #[test]
    fn extract_llm_failure_warnings_returns_none_for_clean_stderr() {
        let stderr =
            "2026-05-04 09:00:00,000 - headroom.learn.analyzer - INFO - using claude CLI backend\n";
        assert!(extract_llm_failure_warnings(stderr).is_none());
    }

    #[test]
    fn extract_llm_failure_warnings_extracts_single_timeout() {
        let stderr = "2026-05-03 22:18:50,070 - headroom.learn.analyzer - WARNING - LLM analysis failed: `claude -p` did not respond within 120s. Check network connectivity or try a different backend with --model <litellm-model-name>.\n";
        let extracted = extract_llm_failure_warnings(stderr).expect("warning extracted");
        assert!(extracted.starts_with("LLM analysis failed:"));
        assert!(extracted.contains("did not respond within 120s"));
    }

    #[test]
    fn extract_llm_failure_warnings_joins_multiple_lines() {
        let stderr = "\
2026-05-03 22:18:50,070 - headroom.learn.analyzer - WARNING - LLM analysis failed: `claude -p` did not respond within 120s.
2026-05-03 22:20:50,749 - headroom.learn.analyzer - WARNING - LLM analysis failed: `claude -p` did not respond within 120s.
";
        let extracted = extract_llm_failure_warnings(stderr).expect("warnings extracted");
        assert_eq!(extracted.matches("LLM analysis failed:").count(), 2);
        assert!(extracted.contains('\n'));
    }

    fn fake_learn_run(
        state: &crate::state::AppState,
        stdout: &str,
        stderr: &str,
        code: i32,
    ) -> super::HeadroomLearnRunResult {
        #[cfg(unix)]
        let status = <std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(
            code << 8,
        );
        #[cfg(windows)]
        let status =
            <std::process::ExitStatus as std::os::windows::process::ExitStatusExt>::from_raw(
                code as u32,
            );
        super::finish_headroom_learn_run(
            state,
            LearnAgent::Codex,
            "codex",
            "ChatGPT Codex sessions",
            LearnAgent::Codex,
            None,
            Ok(std::process::Output {
                status,
                stdout: stdout.as_bytes().to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            }),
        )
    }

    #[test]
    fn learn_publishes_a_new_log_without_truncating_the_previous_run() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::new_in(dir.path().into()).unwrap();
        let log = state.tool_manager.headroom_learn_log_path("codex");
        let previous = dir.path().join("previous.log");
        assert!(fake_learn_run(&state, "first scan", "", 0).success);
        // Keep a reference to the original file across replacement. A
        // truncate-in-place would change this file as well.
        std::fs::hard_link(&log, &previous).unwrap();
        assert!(fake_learn_run(&state, "second scan", "", 0).success);
        assert!(std::fs::read_to_string(&previous)
            .unwrap()
            .contains("first scan"));
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .contains("second scan"));
    }

    #[test]
    fn learn_reports_skipped_projects_even_if_the_cli_succeeds_or_writes_later() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::new_in(dir.path().into()).unwrap();
        let banner = "[codex] codex\r\nPath: C:\\x\r\n====\r\n";
        let warning = "  Warning: failed to write recommendations for C:\\x: Permission denied";
        let skipped = "  Skipping (could not scan sessions): Access denied";
        let wrote = format!("{banner}  [WROTE] AGENTS.md\r\n{warning}\r\n{skipped}");
        let failed = fake_learn_run(&state, &format!("{banner}{warning}"), "", 0);
        assert!(!failed.success);
        assert_eq!(failed.error.as_deref(), Some(warning.trim()));
        let partial = fake_learn_run(&state, &format!("{banner}{skipped}\r\n{wrote}"), "", 1);
        assert!(!partial.success);
        assert_eq!(partial.error.as_deref(), Some(skipped.trim()));
        // Identical lines inside the file are just content.
        assert!(fake_learn_run(&state, &wrote, "", 1).success);
    }

    /// RUST-ZC: exit 1 with an empty stderr after the patterns were on disk
    /// told the user the scan had failed.
    #[test]
    fn a_scan_that_wrote_its_patterns_survives_a_silent_exit() {
        let banner =
            "\r\n====\r\n[codex] codex\r\nPath: C:\\x\r\n====\r\n  Analyzing with codex-cli...\r\n";
        let wrote = "  Recommendations: 3\r\n\r\n  [WROTE] C:\\Users\\x\\.codex\\AGENTS.md\r\n  - a rule\r\n";
        let done = format!("{banner}{wrote}");
        assert!(super::learn_wrote_before_silent_exit(&done, "\r\n"));
        // A failure that names itself stays a failure, as does a scan ended
        // before it wrote anything (RUST-YK) or in a later project.
        assert!(!super::learn_wrote_before_silent_exit(&done, "Traceback"));
        assert!(!super::learn_wrote_before_silent_exit(banner, ""));
        assert!(!super::learn_wrote_before_silent_exit(
            &format!("{done}{banner}"),
            ""
        ));
    }

    #[test]
    fn learn_timeout_hint_replaces_both_exit_and_warning_advice() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::new_in(dir.path().into()).unwrap();
        let timeout = "WARNING - LLM analysis failed: `codex exec` did not respond within 900s. Raise HEADROOM_LEARN_CLI_TIMEOUT_SECS";
        for code in [1, 0] {
            let run = fake_learn_run(&state, "", timeout, code);
            assert!(!run.success);
            let error = run.error.unwrap();
            assert!(
                error.contains("15 minutes") && error.contains("Codex"),
                "{error}"
            );
            assert!(!error.contains("HEADROOM_LEARN_CLI_TIMEOUT_SECS"));
        }
    }

    #[test]
    fn learn_timeout_hint_does_not_hide_a_short_service_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::new_in(dir.path().into()).unwrap();
        let nested = "Analysis failed: `codex exec` failed (exit 1):\nERROR: service did not respond within 10 seconds";
        let run = fake_learn_run(&state, "", nested, 1);
        assert!(run.error.unwrap().contains("10 seconds"));
    }

    #[test]
    fn learn_failure_is_agent_timeout_matches_each_cli_wording() {
        for stderr in [
            // RUST-ZB, RUST-Z4 and RUST-TM, shortened.
            "Analysis failed: `codex exec --skip-git-repo-check` did not respond within 900s. Check network connectivity",
            "Analysis failed: `claude -p --verbose` exceeded the 900s hard cap. Raise HEADROOM_LEARN_CLI_TIMEOUT_SECS",
            "Analysis failed: Command '['codex.CMD', 'exec']' timed out after 900 seconds",
        ] {
            assert!(super::learn_failure_is_agent_timeout(stderr), "{stderr}");
        }
        // The idle watchdog has its own, connection-shaped remedy.
        assert!(!super::learn_failure_is_agent_timeout(
            "Analysis failed: `claude -p` produced no output for 180s. Check network connectivity"
        ));
        assert!(super::learn_agent_timeout_hint(LearnAgent::Codex).contains("Codex"));
    }

    #[test]
    fn learn_step_label_maps_the_cli_stages() {
        assert_eq!(
            learn_step_label("  Analyzing with claude-cli...").as_deref(),
            Some("Analyzing with Claude Code")
        );
        assert_eq!(
            learn_step_label("  Recommendations: 7").as_deref(),
            Some("Found 7 patterns")
        );
        assert_eq!(
            learn_step_label("  [WROTE] /Users/x/proj/CLAUDE.md").as_deref(),
            Some("Updating CLAUDE.md")
        );
        assert_eq!(
            learn_step_label("  No conversation data found.").as_deref(),
            Some("No conversation data found.")
        );
    }

    #[test]
    fn learn_step_label_ignores_decoration_and_written_file_contents() {
        // After [WROTE] the CLI echoes the file back. None of it may reach the
        // UI, or the step line ends on a random memory bullet.
        for line in [
            "",
            "============================================================",
            "[claude] headroom-desktop",
            "Path: /Users/x/proj",
            "  ──────────────────────────────────────────────────",
            "  - Working test command: cargo test --lib",
            "  ## Headroom Learned Patterns",
        ] {
            assert_eq!(learn_step_label(line), None, "line leaked: {line:?}");
        }
    }

    /// Audit #108: saving the provider panel while paused restarted the proxy
    /// and re-routed every client, silently undoing the user's pause. An
    /// auto-pause (crashed proxy) still restarts.
    #[test]
    fn an_upstream_save_keeps_only_a_user_pause() {
        let base_dir =
            std::env::temp_dir().join(format!("headroom-upstream-pause-{}", uuid::Uuid::new_v4()));
        let state = crate::state::AppState::new_in(base_dir.clone()).expect("app state");
        assert!(!super::keeps_user_pause(&state));
        state.set_runtime_paused(true);
        assert!(super::keeps_user_pause(&state));
        state.set_runtime_auto_paused(true);
        assert!(!super::keeps_user_pause(&state));
        let _ = std::fs::remove_dir_all(base_dir);
    }

    /// Review of #108: pausing takes Headroom's ANTHROPIC_BASE_URL out of
    /// ~/.claude/settings.json, so a provider saved while paused wrote its
    /// token and model ids for Claude Code to send straight to Anthropic (or
    /// the user's own gateway) until Resume. Off still saves: it only takes
    /// Headroom's values back out.
    #[test]
    #[serial_test::serial]
    fn a_user_paused_provider_save_writes_no_token() {
        assert_provider_save_writes_no_token(|state| state.set_runtime_paused(true));
    }

    /// Integration review: the port-holder unwire takes ANTHROPIC_BASE_URL out
    /// the same way without pausing, so the same save leaked the same token.
    #[test]
    #[serial_test::serial]
    fn a_provider_save_during_a_port_holder_unwire_writes_no_token() {
        assert_provider_save_writes_no_token(|_| {
            crate::client_adapters::set_clients_unwired_for_port_holder(true)
        });
    }

    /// Runs `setup` under the HOME lock, which every test that wires a client
    /// holds, so the port-holder flag it may set reaches no other test.
    fn assert_provider_save_writes_no_token(setup: impl FnOnce(&crate::state::AppState)) {
        let _env_lock = crate::test_env_lock::lock_home();
        let home = tempfile::tempdir().expect("temp home");
        let prev_home = std::env::var_os("HOME");
        let prev_data_dir = std::env::var_os("HEADROOM_DATA_DIR");
        std::env::set_var("HOME", home.path());
        std::env::set_var("HEADROOM_DATA_DIR", home.path().join("data"));
        let settings = home.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, "{}").unwrap();

        let state = crate::state::AppState::new_in(home.path().join("state")).expect("app state");
        setup(&state);
        let preset = crate::client_adapters::provider_preset("glm").expect("glm preset");
        let mut glm = crate::state::UpstreamOverride {
            mode: crate::state::UpstreamOverrideMode::Override,
            base_url: preset.base_url.into(),
            provider: "glm".into(),
            model: preset.model.into(),
            small_model: preset.small_model.into(),
            context_window: preset.context_window.into(),
            ..Default::default()
        };
        let refused = super::apply_upstream_save(&state, &mut glm, Some("sk-glm"));
        let env =
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&settings).unwrap())
                .unwrap()["env"]
                .clone();
        let token = crate::upstream_override::read_token();
        let mut off = crate::state::UpstreamOverride::default();
        let off_saved = super::apply_upstream_save(&state, &mut off, None);
        crate::client_adapters::set_clients_unwired_for_port_holder(false);

        match prev_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        match prev_data_dir {
            Some(value) => std::env::set_var("HEADROOM_DATA_DIR", value),
            None => std::env::remove_var("HEADROOM_DATA_DIR"),
        }
        assert!(refused.is_err(), "a paused provider save went through");
        assert!(env["ANTHROPIC_AUTH_TOKEN"].is_null(), "{env}");
        assert_eq!(token, None);
        assert_eq!(off_saved, Ok(()));
    }

    #[test]
    fn venv_cli_is_refused_while_an_install_guard_holds_the_venv() {
        // Launch recovery and the MCP self-heal pip into the live venv under the
        // install guard without setting runtime_upgrade_in_progress.
        let base_dir =
            std::env::temp_dir().join(format!("headroom-venv-cli-guard-{}", uuid::Uuid::new_v4()));
        let state = crate::state::AppState::new_in(base_dir.clone()).expect("app state");
        assert!(super::refuse_venv_cli_during_upgrade(&state).is_ok());
        state
            .runtime_upgrade_installing
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        assert!(super::refuse_venv_cli_during_upgrade(&state).is_err());
        let _ = std::fs::remove_dir_all(base_dir);
    }

    #[test]
    fn stream_headroom_learn_output_reassembles_both_streams_and_forwards_steps() {
        let base_dir =
            std::env::temp_dir().join(format!("headroom-learn-stream-{}", uuid::Uuid::new_v4()));
        let state = crate::state::AppState::new_in(base_dir.clone()).expect("app state");
        state.mark_headroom_learn_running_for_test();

        let mut command = crate::proc::command("sh");
        command.arg("-c").arg(
            "printf '[claude] proj\\n  Analyzing with claude-cli...\\n  Recommendations: 3\\n'; \
             printf 'warn line\\n' >&2; exit 7",
        );
        let output = super::stream_headroom_learn_output(&state, &mut command).expect("spawned");

        // Same contract as `command.output()`: exit status and both streams intact.
        assert_eq!(output.status.code(), Some(7));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Analyzing with claude-cli..."), "{stdout}");
        assert!(stdout.contains("Recommendations: 3"), "{stdout}");
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim(), "warn line");
        // Last recognized line wins; the decorative header is not a step.
        assert_eq!(
            state.headroom_learn_status(None).current_step.as_deref(),
            Some("Found 3 patterns")
        );

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn classify_bootstrap_failure_flags_github_504_as_network() {
        // Mirrors the reqwest chain produced when error_for_status hits a 504 on
        // a GitHub release asset (the install_rtk download path).
        let err = anyhow::anyhow!(
            "HTTP status server error (504 Gateway Time-out) for url \
             (https://github.com/rtk-ai/rtk/releases/download/v0.42.0/rtk-aarch64-apple-darwin.tar.gz)"
        )
        .context("downloading https://github.com/rtk-ai/rtk/releases/download/v0.42.0/rtk-aarch64-apple-darwin.tar.gz");
        assert!(matches!(
            classify_bootstrap_failure(&err),
            BootstrapFailureKind::NetworkDownload
        ));
    }

    #[test]
    fn is_network_download_signal_matches_transient_failures() {
        for sample in [
            "HTTP status server error (504 Gateway Time-out)",
            "error sending request for url (https://pypi.org/...)",
            "tcp connect error: Connection refused (os error 61)",
            "dns error: failed to lookup address information",
            "operation timed out",
            "reading download body: request or response body error: error reading a body from \
             connection: peer closed connection without sending TLS close_notify",
            "  ERROR: HTTP error 403 while getting https://files.pythonhosted.org/x.whl",
        ] {
            assert!(is_network_download_signal(sample), "should match: {sample}");
        }
    }

    #[test]
    fn is_network_download_signal_ignores_config_failures() {
        assert!(!is_network_download_signal("CERTIFICATE_VERIFY_FAILED"));
        assert!(!is_network_download_signal(
            "No usable temporary directory found"
        ));
        assert!(!is_network_download_signal(
            "checksum mismatch for ...: expected abc, got def"
        ));
    }

    // Endpoint-protection signature matcher: kept conservative on purpose, so
    // every match here represents a pattern we believe is high-confidence AV/
    // EDR interference. Adding looser patterns dilutes the user-facing hint.

    #[test]
    fn is_endpoint_protection_signal_matches_code_signature_failures() {
        assert!(is_endpoint_protection_signal(
            "dyld[1234]: code signature invalid for '/path/to/_mmh3.so'"
        ));
        assert!(is_endpoint_protection_signal(
            "ERROR: code signature could not be verified for headroom_core"
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_dlopen_not_permitted() {
        let raw = "ImportError: dlopen(/Users/x/site-packages/torch/lib/libtorch.dylib, 0x0006): \
                   tried: '/Users/x/site-packages/torch/lib/libtorch.dylib' (operation not permitted)";
        assert!(is_endpoint_protection_signal(raw));

        // "Library not loaded" variant of the same dyld error.
        let raw2 = "Library not loaded: @rpath/libonnxruntime.dylib \
                    Reason: tried: '...' (operation not permitted)";
        assert!(is_endpoint_protection_signal(raw2));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_sigkill_signatures() {
        assert!(is_endpoint_protection_signal(
            "command exited with signal=9 (no stderr)"
        ));
        assert!(is_endpoint_protection_signal("headroom: Killed: 9"));
        assert!(is_endpoint_protection_signal(
            "exit code 137 from /venv/bin/python -m headroom.proxy.server"
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_fresh_so_permission_denial() {
        assert!(is_endpoint_protection_signal(
            "open() Operation not permitted on /Users/x/site-packages/mmh3.cpython-312-darwin.so"
        ));
        assert!(is_endpoint_protection_signal(
            "Operation not permitted: cannot exec /venv/lib/libtorch_python.dylib"
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_windows_app_control() {
        assert!(is_endpoint_protection_signal(
            "An Application Control policy has blocked this file. (os error 4551)"
        ));
        // Localized Windows prose: only the numeric code survives.
        assert!(is_endpoint_protection_signal(
            "차단되었습니다. (os error 4551)"
        ));
    }

    /// The exact strings RUST-AD and RUST-AC carried: one Windows host, one
    /// App Control policy, filed as two issues because the two call sites
    /// prefix the same error differently and neither set a fingerprint. Both
    /// must reach the endpoint-protection branch of
    /// `capture_headroom_start_failure`, which is what collapses them.
    #[test]
    fn a_windows_app_control_block_is_recognised_at_proxy_start() {
        // Spanish Windows, verbatim from the event. Only "os error 4551"
        // survives localization, so that is what has to carry the match.
        let resume = "apply_client_setup: resume_runtime failed: starting headroom background \
                      process: ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe \
                      proxy --port 6768 --no-http2 --log-messages --no-ccr --learn \
                      --no-memory-tools --no-memory-context --memory-db-path \
                      ~\\AppData\\Local\\Headroom\\memory.db: Una directiva de Control de \
                      aplicaciones bloqueó este archivo. (os error 4551)";
        let autostart = "headroom auto-start failed after bootstrap: starting headroom \
                         background process: ...: Una directiva de Control de aplicaciones \
                         bloqueó este archivo. (os error 4551)";

        assert!(is_endpoint_protection_signal(resume), "RUST-AD unmatched");
        assert!(
            is_endpoint_protection_signal(autostart),
            "RUST-AC unmatched"
        );

        // A port conflict must NOT be swallowed by the new branch: it has its
        // own fingerprint and its own remediation.
        assert!(!is_endpoint_protection_signal(
            "starting headroom background process: port 6768 is occupied by a \
             non-headroom process"
        ));
    }

    /// RUST-BB/BA/5C verbatim: the App Control verdict seen from inside
    /// Python. No `os error 4551` -- CPython's ImportError carries Windows'
    /// localized prose and nothing else -- so the code-based match above
    /// missed it and one host was filed as three Error-level issues.
    #[test]
    fn an_app_control_block_on_a_stdlib_dll_is_recognised_from_the_import_error() {
        let chain = "unable to keep headroom running in background (prior attempts: \
                     ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe \
                     proxy --port 6768 exited with status exit code: 0xffffffff before opening \
                     port 6768) (onnx probe: onnxruntime imports cleanly): python.exe -m \
                     headroom.proxy.server exited with status exit code: 1 before opening port 6768\n\
                     --- log tail ---\n  File \"...\\Lib\\sqlite3\\dbapi2.py\", line 27, in <module>\n    \
                     from _sqlite3 import *\nImportError: DLL load failed while importing _sqlite3: \
                     Una directiva de Control de aplicaciones bloqueó este archivo.\n--- end log ---";
        assert!(is_blocked_runtime_dll_signal(chain));
        assert!(is_endpoint_protection_signal(chain));
        assert_eq!(
            startup_error_fingerprint_key(Some(chain)),
            Some("startup_endpoint_protection")
        );

        // Any locale: the structural half needs no prose at all.
        assert!(is_blocked_runtime_dll_signal(
            "ImportError: DLL load failed while importing _ssl: 지정된 모듈을 찾을 수 없습니다."
        ));
        // RUST-C8/CY verbatim: our own extension, German Windows.
        let core = "  File \"...\\headroom\\transforms\\error_detection.py\", line 41, in <module>\n    \
                    from headroom._core import (\nImportError: DLL load failed while importing _core: \
                    Eine Anwendungssteuerungsrichtlinie hat diese Datei blockiert.";
        assert!(is_blocked_runtime_dll_signal(core));
        assert!(is_endpoint_protection_signal(core));

        // RUST-5C's `last_startup_error` carries the same verdict without the
        // `while`, in the copy upstream re-wraps into the error chain. Both
        // spellings must reach the same verdict or the give-up escalates to
        // Error for a block we already reported once.
        let no_while = "ImportError: DLL load failed importing _sqlite3: \
                        Una directiva de Control de aplicaciones bloqueó este archivo.";
        assert!(is_blocked_runtime_dll_signal(no_while));
        assert_eq!(
            startup_error_fingerprint_key(Some(no_while)),
            Some("startup_endpoint_protection")
        );
        // Still module-scoped, so the looser anchor cannot pull in a
        // third-party load failure or a bare "DLL load failed:".
        assert!(!is_blocked_runtime_dll_signal(
            "ImportError: DLL load failed importing onnxruntime_pybind11_state: not found."
        ));
        assert!(!is_blocked_runtime_dll_signal(
            "ImportError: DLL load failed: The specified module could not be found."
        ));
    }

    #[test]
    fn a_third_party_dll_load_failure_is_not_endpoint_protection() {
        // onnxruntime/torch failing to load is usually a missing Visual C++
        // runtime, which has its own hint; it must not be sold as antivirus.
        for raw in [
            "ImportError: DLL load failed while importing onnxruntime_pybind11_state: \
             The specified module could not be found.",
            "ImportError: DLL load failed while importing _C: The specified module could not be found.",
            "ModuleNotFoundError: No module named '_sqlite3'",
        ] {
            assert!(!is_blocked_runtime_dll_signal(raw), "for: {raw}");
            assert!(!is_endpoint_protection_signal(raw), "for: {raw}");
        }
    }

    /// RUST-CY verbatim: asyncio's `socket.socketpair()` fallback refused a
    /// loopback listen (WSAEACCES) on a Russian-locale Windows 11 host, so the
    /// proxy exited 1 before bind() on 0.37.0 and on the 0.35.0 rollback
    /// alike. One machine filed RUST-CW, CX, CY, CZ, a RUST-5C regression and
    /// a RUST-2Z regression in three minutes, all at Error, none classified.
    #[test]
    fn a_denied_loopback_socket_is_recognised_by_code_alone() {
        let chain = "unable to keep headroom running in background (prior attempts: headroom.exe: \
                     exited with status exit code: 1 before opening port 6768): exited with status \
                     exit code: 1 before opening port 6768 (python.exe -m headroom.proxy.server \
                     --port 6768; log: ...)\n--- log tail ---\n  File \"...\\Lib\\socket.py\", line \
                     616, in _fallback_socketpair\n    lsock.listen()\nPermissionError: [WinError \
                     10013] Сделана попытка доступа к сокету методом, запрещенным правами доступа\n\
                     --- end log ---";
        assert!(is_loopback_socket_denied_signal(chain));
        // The Rust spelling, should the intercept or a probe ever hit it.
        assert!(is_loopback_socket_denied_signal(
            "bind 127.0.0.1:6767: An attempt was made to access a socket in a way forbidden by \
             its access permissions. (os error 10013)"
        ));
        // Its own bucket, not the endpoint-protection one: the code does not
        // prove which of its two causes applies, and that hint names one.
        assert!(!is_endpoint_protection_signal(chain));
        assert_eq!(
            startup_error_fingerprint_key(Some(chain)),
            Some("startup_loopback_socket_denied")
        );
        assert!(is_environmental_startup_key(Some(
            "startup_loopback_socket_denied"
        )));
        assert!(is_environmental_startup_key(Some(
            "startup_endpoint_protection"
        )));
        assert!(!is_environmental_startup_key(Some("startup_port_conflict")));
        assert!(!is_environmental_startup_key(None));
        // The give-up skips its twin report through these flags, so each
        // environmental key needs the one its start-time capture sets.
        assert!(std::ptr::eq(
            environmental_capture_flag(Some("startup_endpoint_protection")).unwrap(),
            &ENDPOINT_PROTECTION_CAPTURED
        ));
        assert!(std::ptr::eq(
            environmental_capture_flag(Some("startup_loopback_socket_denied")).unwrap(),
            &LOOPBACK_SOCKET_DENIED_CAPTURED
        ));
        assert!(environmental_capture_flag(Some("startup_port_conflict")).is_none());
        assert!(environmental_capture_flag(None).is_none());

        // Neighbouring Winsock codes are other conditions with other hints.
        for other in [
            "bind failed (os error 10048)",
            "python.exe -m headroom.proxy.server exited with status exit code: 1 before \
             opening port 6768",
            "PermissionError: [Errno 13] Permission denied: '/tmp/x'",
        ] {
            assert!(!is_loopback_socket_denied_signal(other), "for: {other}");
        }
    }

    #[test]
    fn give_up_startup_key_reads_app_control_verdict_off_the_log_tail() {
        // RUST-G1 verbatim: the spawn succeeded, the import died, and only the
        // log tail carries the Application Control verdict.
        let lse = "unable to keep headroom running in background (prior attempts: headroom.exe: \
                   exited with status exit code: 1 before opening port 6768)";
        let tail = "Error: Proxy dependencies not installed. Run: pip install headroom-ai[proxy]\n\
                    Details: DLL load failed while importing unicodedata: An Application Control \
                    policy has blocked this file.";
        assert_eq!(startup_error_fingerprint_key(Some(lse)), None);
        assert_eq!(
            give_up_startup_key(Some(lse), Some(tail)),
            Some("startup_endpoint_protection")
        );
        // A startup error that classifies on its own wins over the tail.
        assert_eq!(
            give_up_startup_key(Some("No module named 'encodings'"), Some(tail)),
            Some("startup_runtime_missing_stdlib")
        );
        // Non-environmental keys are not read off the tail.
        assert_eq!(
            give_up_startup_key(Some(lse), Some("No module named 'encodings'")),
            None
        );
        assert_eq!(give_up_startup_key(None, None), None);
    }

    #[test]
    fn socket_buffer_exhaustion_is_out_of_memory_not_the_exit_1_bucket() {
        // RUST-C8 on 0.9.69, verbatim lines: litellm's warning alone is not it.
        let litellm = "LiteLLM: Failed to fetch remote model cost map from \
            https://raw.githubusercontent.com/x.json: [WinError 10055] An operation on a socket \
            could not be performed because the system lacked sufficient buffer space";
        assert!(!super::is_out_of_memory_signal(litellm));
        let fatal = format!(
            "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
             {litellm}\n    lsock.bind((host, 0))\nOSError: [WinError 10055] An operation on a \
             socket could not be performed because the system lacked sufficient buffer space or \
             because a queue was full"
        );
        assert_eq!(
            startup_error_fingerprint_key(Some(&fatal)),
            Some("startup_out_of_memory")
        );
    }

    #[test]
    fn out_of_memory_stays_environmental_through_watchdog_give_up() {
        let death = "exited with status exit code: 1 before opening port 6768";
        let tail = "OpenBLAS error: Memory allocation still failed after 10 retries, giving up.";
        let startup_error = format!("{death}\n--- log tail ---\n{tail}");
        for (error, log_tail) in [
            (Some(startup_error.as_str()), None),
            (Some(death), Some(tail)),
        ] {
            let key = give_up_startup_key(error, log_tail);
            assert_eq!(key, Some("startup_out_of_memory"));
            // This is the predicate that keeps repeated startup failures at
            // Warning in capture_watchdog_give_up.
            assert!(is_environmental_startup_key(key));
        }
        assert_eq!(
            super::auto_pause_notification_body(Some(&startup_error)),
            "Your computer ran out of memory while Headroom's runtime was starting. \
             Open Headroom to see how to fix it."
        );
        assert!(!super::startup_death_needs_rebuild(Some(&startup_error)));
    }

    #[test]
    fn environmental_upgrade_reports_keep_the_machine_cause() {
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
        let memory = "OpenBLAS error: Memory allocation still failed after 10 retries, giving up.";
        let cut = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
            .context("reading download body")
            .context("installing signed runtime");
        sentry::Hub::run(hub, || {
            // Boot validation can carry the startup error in either channel.
            for (err, diagnostics) in [
                (anyhow::anyhow!(memory), None),
                (
                    anyhow::anyhow!("new runtime did not start"),
                    Some(super::UpgradeBootDiagnostics {
                        ensure_error: Some(memory.into()),
                        ..Default::default()
                    }),
                ),
            ] {
                super::capture_upgrade_failure(
                    &err,
                    false,
                    "boot_validation",
                    Some("not_started"),
                    None,
                    None,
                    None,
                    None,
                    diagnostics,
                );
            }
            super::capture_upgrade_failure(
                &cut, true, "install", None, None, None, None, None, None,
            );
            // A refusal after a failed recovery files nothing: its cause did.
            super::capture_upgrade_failure(
                &anyhow::Error::new(crate::tool_manager::RecoveryIncomplete),
                false,
                "install",
                None,
                None,
                None,
                None,
                None,
                None,
            );
        });
        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 3);
        for event in &events[..2] {
            assert_eq!(event.level, sentry::Level::Warning);
            assert_eq!(
                event.fingerprint.as_ref(),
                &["runtime_upgrade", "boot_validation", "out_of_memory"]
            );
        }
        assert_eq!(events[2].level, sentry::Level::Warning);
        assert_eq!(
            events[2].fingerprint.as_ref(),
            &["runtime_upgrade", "install", "network"]
        );
        let hint = classify_upgrade_error(&cut).expect("interrupted download hint");
        assert!(hint.contains("network") && !hint.contains("PyPI"), "{hint}");
        assert_eq!(
            classify_upgrade_error(&anyhow::anyhow!("smoke test log: reading download body")),
            None
        );
    }

    #[test]
    fn missing_headroom_module_signal_only_fires_for_our_own_package() {
        // RUST-CY verbatim: the venv kept `headroom` but lost a submodule, so
        // every launch died on the same import until the wheel was reinstalled.
        let tail = "  File \"~/venv/lib/python3.12/site-packages/headroom/providers/registry.py\", \
                    line 12, in <module>\n    from headroom.providers.claude import DEFAULT_API_URL\n\
                    ModuleNotFoundError: No module named 'headroom.providers.claude'\n";
        assert!(is_missing_headroom_module_signal(tail));
        assert_eq!(
            startup_error_fingerprint_key(Some(tail)),
            Some("startup_venv_missing_module")
        );
        // RUST-CY on 0.9.61 Windows: the same tear seen through `from headroom import`.
        let from_import = "    from headroom import savings_ledger\nImportError: cannot import name \
                           'savings_ledger' from 'headroom' (~\\venv\\Lib\\site-packages\\headroom\\__init__.py)\n";
        assert!(is_missing_headroom_module_signal(from_import));
        // Third RUST-C8 shape: the base interpreter lost its stdlib. Its own
        // bucket, and bootstrap re-downloads the runtime on the next launch.
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
                 Fatal Python error: init_fs_encoding: failed to get the Python codec of the \
                 filesystem encoding\nModuleNotFoundError: No module named 'encodings'"
            )),
            Some("startup_runtime_missing_stdlib")
        );
        // A missing dependency is a requirements problem and a DLL load failure
        // is the MSVC runtime one; reinstalling our wheel fixes neither.
        for other in [
            "ModuleNotFoundError: No module named 'opentelemetry'",
            "ImportError: DLL load failed while importing onnxruntime_pybind11_state",
            "(onnx probe: import onnxruntime failed (exit 1): ModuleNotFoundError: No module \
             named 'onnxruntime')",
            "ImportError: cannot import name 'HTTPSHandler' from 'urllib.request'",
        ] {
            assert!(!is_missing_headroom_module_signal(other), "for: {other}");
        }
    }

    #[test]
    fn only_a_runtime_death_at_startup_earns_the_watchdog_rebuild() {
        // RUST-BA (0.9.30, macOS) and the Windows spelling of the same death.
        for death in [
            "unable to keep headroom running in background: exited with status exit status: 1 \
             before opening port 6768 (...)\n--- log tail ---\n\
             ModuleNotFoundError: No module named 'httpcore'",
            "unable to keep headroom running in background: exited with status exit code: 1 \
             before opening port 6768",
        ] {
            assert!(
                super::startup_death_needs_rebuild(Some(death)),
                "for: {death}"
            );
        }
        // The machine's own verdicts: a rebuild changes none of them.
        for other in [
            "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
             ImportError: DLL load failed while importing unicodedata: An Application \
             Control policy has blocked this file.",
            "exited with status exit status: 1 before opening port 6768\n--- log tail ---\n\
             Library not loaded: onnxruntime.dylib (code signature invalid)",
            "headroom proxy already running on port 6768",
            // RUST-BA on 0.9.58: no memory for the runtime, verbatim tail.
            "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
             OpenBLAS error: Memory allocation still failed after 10 retries, giving up.",
        ] {
            assert!(
                !super::startup_death_needs_rebuild(Some(other)),
                "for: {other}"
            );
        }
        assert!(!super::startup_death_needs_rebuild(None));
    }

    #[test]
    fn the_auto_pause_notification_names_a_machine_block() {
        let blocked = "unable to keep headroom running in background: exited with status exit \
                       code: 1 before opening port 6768\n--- log tail ---\nImportError: DLL load \
                       failed while importing _core: An Application Control policy has blocked \
                       this file.\n--- end log ---";
        assert_eq!(
            super::auto_pause_notification_body(Some(blocked)),
            "Windows is blocking Headroom's runtime, so Headroom can't start and your agents \
             run without compression. Open Headroom to see how to fix it."
        );
        // Ours to fix, so the retry advice stands.
        let crashed = "python.exe -m headroom.proxy.server exited with status exit code: 1 \
                       before opening port 6768";
        for err in [Some(crashed), None] {
            assert!(super::auto_pause_notification_body(err).contains("click Resume"));
        }
    }

    #[test]
    fn a_ready_update_waits_for_sixty_five_quiet_awake_minutes() {
        let mut minutes = 0;
        for _ in 0..super::IDLE_UPDATE_MINUTES {
            minutes = super::idle_minutes_after(minutes, false, false);
        }
        assert_eq!(minutes, super::IDLE_UPDATE_MINUTES);
        // One request, or one wake from sleep, and the clock starts over: the
        // owner of a laptop that just woke is about to use it.
        assert_eq!(super::idle_minutes_after(minutes, true, false), 0);
        assert_eq!(super::idle_minutes_after(minutes, false, true), 0);
    }

    #[test]
    fn a_second_tray_quit_within_a_minute_quits_instead_of_asking_again() {
        let now = std::time::Instant::now();
        assert!(super::tray_quit_may_hand_off(None));
        // A crashed or dead dashboard never shows the dialog; the retry quits.
        assert!(!super::tray_quit_may_hand_off(Some(now)));
        assert!(super::tray_quit_may_hand_off(
            now.checked_sub(std::time::Duration::from_secs(61))
        ));
    }

    #[test]
    fn the_idle_check_stages_only_quiet_releases_where_a_silent_install_works() {
        assert!(super::quiet_install_allowed(Some("Stability fixes"), true));
        assert!(super::quiet_install_allowed(None, true));
        assert!(!super::quiet_install_allowed(
            Some("Must-take fix <!-- headroom:loud -->"),
            true
        ));
        // A .deb, Windows or a read-only bundle stays behind the user's click.
        assert!(!super::quiet_install_allowed(
            Some("Stability fixes"),
            false
        ));
    }

    #[test]
    fn the_watchdog_rebuild_is_claimed_once_per_app_version() {
        let dir = std::env::temp_dir().join(format!("auto-rebuild-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("auto-rebuild.attempted");
        assert!(super::claim_auto_rebuild(&marker, "0.9.31"));
        assert!(
            !super::claim_auto_rebuild(&marker, "0.9.31"),
            "twice in one version"
        );
        assert!(
            super::claim_auto_rebuild(&marker, "0.9.32"),
            "a new version gets one"
        );
        // No marker can be written: no bound, so no rebuild.
        let unwritable = dir.join("a-directory");
        std::fs::create_dir_all(&unwritable).unwrap();
        assert!(!super::claim_auto_rebuild(&unwritable, "0.9.33"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dependency_modules_names_third_party_packages_only() {
        // RUST-BA verbatim (0.9.30, macOS): the venv lost httpcore, and the
        // litellm warning above the traceback names it too without the marker.
        let tail = "LiteLLM: Failed to fetch remote model cost map: No module named 'httpcore'. \
                    Falling back to local backup.\n\
                    File \"~/venv/lib/python3.12/site-packages/headroom/proxy/upstream_pinning.py\", \
                    line 69, in <module>\n    import httpcore\n\
                    ModuleNotFoundError: No module named 'httpcore'";
        assert_eq!(missing_dependency_modules(tail), ["httpcore"]);
        assert_eq!(
            startup_error_fingerprint_key(Some(tail)),
            Some("startup_venv_missing_dependency")
        );
        // A submodule maps to its top-level package; repeats collapse.
        assert_eq!(
            missing_dependency_modules(
                "ModuleNotFoundError: No module named 'google.protobuf'\n\
                 ModuleNotFoundError: No module named 'google'"
            ),
            ["google"]
        );
        // RUST-XV: a package's own data file gone, on macOS and Windows.
        for tail in [
            "FileNotFoundError: [Errno 2] No such file or directory: '/Users/u/Library/\
             Application Support/Headroom/headroom/runtime/venv/lib/python3.12/site-packages/\
             litellm/litellm_core_utils/tokenizers/anthropic_tokenizer.json'",
            "FileNotFoundError: [Errno 2] No such file or directory: 'C:\\\\Users\\\\u\\\\\
             venv\\\\Lib\\\\site-packages\\\\litellm\\\\litellm_core_utils\\\\x.json'",
        ] {
            assert_eq!(missing_dependency_modules(tail), ["litellm"], "for: {tail}");
        }
        // Our own package and the base stdlib have their own repairs; a
        // missing file outside site-packages is not a torn package.
        for own in [
            "ModuleNotFoundError: No module named 'headroom.providers.claude'",
            "ModuleNotFoundError: No module named 'encodings'",
            "ImportError: DLL load failed while importing onnxruntime_pybind11_state",
            "FileNotFoundError: [Errno 2] No such file or directory: \
             '/Users/u/venv/lib/python3.12/site-packages/headroom/data.json'",
            "FileNotFoundError: [Errno 2] No such file or directory: '~\\\\AppData\\\\Local\\\\Temp\\\\x'",
        ] {
            assert!(missing_dependency_modules(own).is_empty(), "for: {own}");
        }
    }

    #[test]
    fn missing_dependency_modules_reads_python_quoted_package_paths() {
        let tail = "FileNotFoundError: [Errno 2] No such file or directory: \
                    \"/Users/O'Neil/site-packages-copy/venv/lib/python3.12/site-packages/litellm/tokenizer.json\"";
        assert_eq!(missing_dependency_modules(tail), ["litellm"]);
        let other = "FileNotFoundError: [Errno 2] No such file or directory: \
                     '/tmp/site-packages-copy/config.json'";
        assert!(missing_dependency_modules(other).is_empty());
    }

    #[test]
    fn startup_error_fingerprint_key_only_names_causes_with_a_remedy() {
        assert_eq!(startup_error_fingerprint_key(None), None);
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "python.exe -m headroom.proxy.server exited with status exit code: 1 \
                 before opening port 6768"
            )),
            None,
            "an unclassified crash keeps the fingerprint the existing issues carry"
        );
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "starting headroom background process: port 6768 is occupied by a \
                 non-headroom process"
            )),
            Some("startup_port_conflict")
        );
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "python.exe -m headroom.proxy.server exited with status exit code: 1 \
                 before opening port 6768\n--- log tail ---\nPermissionError: [WinError 10013]"
            )),
            Some("startup_loopback_socket_denied")
        );
        // RUST-CY on 0.9.64 Windows: venv files read back as zeros. Its own
        // key, and still one the watchdog rebuilds the runtime for.
        let zeroed = "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
                      File \"~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Lib\\site-packages\\\
                      httpx\\_decoders.py\", line 31, in <module>\n    import zstandard\n\
                      SyntaxError: source code string cannot contain null bytes";
        assert_eq!(
            startup_error_fingerprint_key(Some(zeroed)),
            Some("startup_venv_zero_filled_file")
        );
        assert!(super::startup_death_needs_rebuild(Some(zeroed)));
        // RUST-XR verbatim: an Intel Mac's runtime on Apple Silicon.
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "starting headroom background process: ~/Library/Application Support/Headroom/\
                 headroom/runtime/venv/bin/python3 -m headroom.proxy.server --port 6768: \
                 Bad CPU type in executable (os error 86)"
            )),
            Some("startup_runtime_wrong_cpu")
        );
    }

    #[test]
    fn onnx_native_crash_gets_its_own_startup_key() {
        // RUST-C7: `<no Python frame>` is faulthandler reporting a native abort
        // during the import -- nothing a retry or a reinstall changes.
        let crashed = "unable to keep headroom running in background (onnx probe: import \
                       onnxruntime failed (exit 1): <no Python frame>) (prior attempts: \
                       python.exe: exited with status exit code: 1 before opening port 6768)";
        assert_eq!(
            startup_error_fingerprint_key(Some(crashed)),
            Some("startup_onnx_native_crash")
        );
        // A missing module is a venv problem with a key of its own -- the
        // dependency repair, not the Kompress retry.
        let missing = "(onnx probe: import onnxruntime failed (exit 1): ModuleNotFoundError: \
                       No module named 'onnxruntime')";
        assert_eq!(
            startup_error_fingerprint_key(Some(missing)),
            Some("startup_venv_missing_dependency")
        );
        // A killed probe stays with the endpoint-protection verdict, which
        // names the remedy.
        let killed = "(onnx probe: import onnxruntime failed (killed))";
        assert_eq!(
            startup_error_fingerprint_key(Some(killed)),
            Some("startup_endpoint_protection")
        );
        // A clean probe says nothing about the startup failure at all.
        assert_eq!(
            startup_error_fingerprint_key(Some("(onnx probe: onnxruntime imports cleanly)")),
            None
        );
        // RUST-BA on 0.9.58: the machine had no memory for the runtime.
        assert_eq!(
            startup_error_fingerprint_key(Some(
                "exited with status exit code: 1 before opening port 6768\n--- log tail ---\n\
                 OpenBLAS error: Memory allocation still failed after 10 retries, giving up."
            )),
            Some("startup_out_of_memory")
        );
    }

    #[test]
    fn is_endpoint_protection_signal_matches_a_killed_onnx_probe() {
        // RUST-C7 verbatim: both spawn variants 0xffffffff, probe timed out.
        assert!(is_endpoint_protection_signal(
            "unable to keep headroom running in background (onnx probe: import onnxruntime \
             failed (killed): command timed out after 15000ms) (prior attempts: headroom.exe: \
             exited with status exit code: 0xffffffff before opening port 6768)"
        ));
        // A clean probe or a real import error is not endpoint protection.
        assert!(!is_endpoint_protection_signal(
            "(onnx probe: onnxruntime imports cleanly)"
        ));
        assert!(!is_endpoint_protection_signal(
            "(onnx probe: import onnxruntime failed (exit 1): ModuleNotFoundError: No module named 'onnxruntime')"
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_a_denied_backend_spawn() {
        // RUST-G2/G3/G4 verbatim (path scrubbed): CreateProcess on our venv
        // exe refused outright, after the transient-AV retry.
        assert!(is_endpoint_protection_signal(
            "starting headroom background process: ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe proxy --port 6768 --no-http2: Access is denied. (os error 5)"
        ));
        // Localized text, same code.
        assert!(is_endpoint_protection_signal(
            "starting headroom background process: ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe -m headroom.proxy.server: Zugriff verweigert (os error 5)"
        ));
        // A denied WRITE elsewhere in a chain is a permissions problem, not AV.
        assert!(!is_endpoint_protection_signal(
            "writing ~\\AppData\\Local\\Headroom\\state.json: Access is denied. (os error 5)"
        ));
        // RUST-29 on 0.9.36 verbatim: the venv redirector ran, the base
        // interpreter it execs did not (exit 101, no Windows reason).
        assert!(is_endpoint_protection_signal(
            "repairing stale headroom requirements: command failed (exit 101): ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe -m pip install --upgrade\nstdout:\n\nstderr:\nUnable to create process using '\"~\\AppData\\Local\\Headroom\\headroom\\runtime\\python\\python.exe\" -m pip install --upgrade'\n"
        ));
        // distlib's headroom.exe launcher, same words: the venv python is
        // missing, a broken install of ours, not a block.
        assert!(!is_endpoint_protection_signal(
            "Fatal error in launcher: Unable to create process using '\"~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe\"  \"~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe\" proxy': The system cannot find the file specified."
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_does_not_overmatch_benign_errors() {
        // Bare "killed" with no signal marker — could be OOM, user pkill, etc.
        assert!(!is_endpoint_protection_signal(
            "process killed before completing"
        ));
        // "Library not loaded" without the "not permitted" gate — ordinary
        // missing-dep error, very common during dev.
        assert!(!is_endpoint_protection_signal(
            "Library not loaded: @rpath/libfoo.dylib — Reason: image not found"
        ));
        // "Operation not permitted" without a fresh-extension context — could
        // be any random filesystem permission issue.
        assert!(!is_endpoint_protection_signal(
            "Operation not permitted on /private/var/db/foo.txt"
        ));
        // Generic network/disk errors must not falsely trigger.
        assert!(!is_endpoint_protection_signal(
            "Could not resolve host: pypi.org"
        ));
        assert!(!is_endpoint_protection_signal("ENOSPC: no space left"));
        // Neighbouring NTSTATUS: a DLL that is missing, not one that refused.
        assert!(!is_endpoint_protection_signal(
            "exited with status exit code: 0xc0000135 before opening port 6768"
        ));
    }

    #[test]
    fn an_integrity_policy_exit_code_is_an_app_control_block() {
        // RUST-SE, verbatim reason from the event.
        let raw = "headroom.exe: exited with status exit code: 0xc0e90002 before opening port 6768";
        assert!(is_windows_app_control_block(raw));
        assert_eq!(
            startup_error_fingerprint_key(Some(raw)),
            Some("startup_endpoint_protection")
        );
    }

    /// `capture_upgrade_failure` reads a boot-validation `ensure_error` with
    /// this matcher. RUST-2Z's 0.9.57 App Control event must leave the defect
    /// fingerprint; its 0.9.56 access violation (RUST-V2's crash) must not.
    #[test]
    fn a_boot_validation_spawn_error_names_app_control_but_not_a_crash() {
        assert!(is_windows_app_control_block(
            r"starting headroom background process: ~\AppData\Local\Headroom\headroom\runtime\venv\Scripts\headroom.exe proxy --port 6768: An Application Control policy has blocked this file. (os error 4551)"
        ));
        assert!(!is_windows_app_control_block(
            "unable to keep headroom running in background (onnx probe: onnxruntime imports cleanly) (prior attempts: headroom.exe: exited with status exit code: 0xc0000005 before opening port 6768): exited with status exit code: 0x80000001 before opening port 6768\n--- fatal markers ---\nWindows fatal exception: access violation"
        ));
    }

    #[test]
    fn is_endpoint_protection_signal_matches_dll_init_failed_exit() {
        let raw = "python.exe: exited with status exit code: 0xc0000142 before opening port 6768";
        assert!(is_endpoint_protection_signal(raw));
        assert_eq!(
            startup_error_fingerprint_key(Some(raw)),
            Some("startup_endpoint_protection")
        );
    }

    #[test]
    fn missing_webview_runtime_is_recognised_from_tauris_own_message() {
        // Verbatim Display text of tauri_runtime::Error::WebviewRuntimeNotInstalled
        // (tauri-runtime 2.11.3), which is what Sentry RUST-8J reports.
        assert!(super::is_missing_webview_runtime(
            "Could not find the webview runtime, make sure it is installed"
        ));
        // Any other build failure must keep the plain panic, no dialog.
        assert!(!super::is_missing_webview_runtime("window not found"));
        assert!(!super::is_missing_webview_runtime(
            "the event loop has been closed"
        ));
    }

    #[test]
    fn is_disk_full_signal_matches_pip_enospc_failures() {
        assert!(is_disk_full_signal(
            "ERROR: Could not install packages due to an OSError: [Errno 28] No space left on device"
        ));
        assert!(is_disk_full_signal(
            "OSError: [Errno 28] No space left on device"
        ));
        assert!(is_disk_full_signal("ENOSPC: no space left"));
        assert!(is_disk_full_signal("disk full"));
        let precheck = "insufficient disk space for runtime upgrade: 84 MB free, 1024 MB required";
        assert!(is_disk_full_signal(precheck));
        let hint = classify_upgrade_error(&anyhow::anyhow!(precheck)).expect("must classify");
        assert!(hint.contains("disk space"), "{hint}");
        // Case-insensitive.
        assert!(is_disk_full_signal("NO SPACE LEFT ON DEVICE"));
    }

    #[test]
    fn is_disk_full_signal_does_not_overmatch() {
        assert!(!is_disk_full_signal("network unreachable"));
        assert!(!is_disk_full_signal("permission denied"));
        assert!(!is_disk_full_signal("Could not resolve host: pypi.org"));
    }

    #[test]
    fn classify_upgrade_error_returns_endpoint_protection_hint_before_other_classifiers() {
        // Even when the error contains a "network" keyword (which would
        // otherwise hit the network classifier), the AV signal wins because
        // it's a more specific match for the actual cause.
        let err =
            anyhow::anyhow!("network unreachable during install — child exited with signal=9");
        let hint = classify_upgrade_error(&err).expect("must classify");
        assert!(
            hint.contains("endpoint protection"),
            "expected EDR hint, got: {hint}"
        );
    }

    #[test]
    fn classify_upgrade_error_ignores_the_networkx_package_name() {
        // pip lists every pin on stdout (networkx among them) and names the
        // file it failed on in stderr; neither is a network error.
        let pip_failure = |stderr: &str| {
            anyhow::Error::new(crate::tool_manager::CommandFailure {
                program: "python".into(),
                args: vec!["-m".into(), "pip".into(), "install".into()],
                stdout: "Requirement already satisfied: networkx==3.6.1 in /v/site-packages\n"
                    .into(),
                stderr: stderr.into(),
                exit_code: Some(1),
                signal: None,
            })
            .context("upgrading Headroom's bundled dependencies in place")
        };
        let disk_full = pip_failure(
            "ERROR: Could not install packages due to an OSError: [Errno 28] \
             No space left on device: '/v/site-packages/networkx/__init__.py'",
        );
        let hint = classify_upgrade_error(&disk_full).expect("must classify");
        assert!(
            hint.contains("disk space"),
            "expected disk hint, got: {hint}"
        );

        // RUST-Z1 verbatim: tempfile's wording, no ENOSPC anywhere.
        let no_tempdir = pip_failure(
            "FileNotFoundError: [Errno 2] No usable temporary directory found in \
             ['/var/folders/kl/x/T/', '/tmp', '/var/tmp', '/usr/tmp']",
        );
        let hint = classify_upgrade_error(&no_tempdir).expect("must classify");
        assert!(hint.contains("disk is full"), "got: {hint}");

        let file_lock = pip_failure(
            "ERROR: Could not install packages due to an OSError: [WinError 32] \
             The process cannot access the file because it is being used by another \
             process: 'C:\\v\\site-packages\\networkx\\__init__.py'",
        );
        assert_eq!(classify_upgrade_error(&file_lock), None);

        // A real network failure still gets the PyPI hint.
        let offline = pip_failure("OSError: [Errno 51] Network is unreachable");
        let hint = classify_upgrade_error(&offline).expect("must classify");
        assert!(hint.contains("PyPI"), "expected network hint, got: {hint}");
    }

    #[test]
    fn an_upgrade_the_network_refused_groups_apart_from_the_defects() {
        let failure = |args: &[&str], stderr: &str| {
            anyhow::Error::new(crate::tool_manager::CommandFailure {
                program: "python3".into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                stdout: String::new(),
                stderr: stderr.into(),
                exit_code: Some(1),
                signal: None,
            })
            .context("repairing stale headroom requirements")
        };
        let pip = ["-m", "pip", "install"];
        // RUST-29 on 0.9.47-rc.7: the release-train guest's network-deny run.
        let url = "https://files.pythonhosted.org/packages/fb/e2/79c688af8b210d232694e31e59da9f6ec747bae31c3f5946e4e9b98860d5/click-8.4.2-py3-none-any.whl";
        let forbidden = failure(
            &pip,
            &format!(
                "  ERROR: HTTP error 403 while getting {url} (from https://pypi.org/simple/click/)\n\
                 ERROR: Could not install requirement click==8.4.2 from {url} because of \
                 HTTP error 403 Client Error: Forbidden for url: {url}\n"
            ),
        );
        assert!(upgrade_pip_network_refused(&forbidden));
        // RUST-29 / RUST-W5 on 0.9.59: pypi.org reset every index lookup, so
        // only urllib3's retry warnings precede "(from versions: none)".
        let reset = failure(
            &pip,
            "WARNING: Retrying (Retry(total=9, connect=None, read=None, redirect=None, \
             status=None)) after connection broken by 'ProtocolError('Connection aborted.', \
             RemoteDisconnected('Remote end closed connection without response'))': \
             /simple/headroom-ai/\n\
             ERROR: Could not find a version that satisfies the requirement \
             headroom-ai==0.41.0 (from versions: none)\n\
             ERROR: No matching distribution found for headroom-ai==0.41.0\n",
        );
        assert!(upgrade_pip_network_refused(&reset));

        // The open WinError 32 question must keep reopening RUST-29.
        let file_lock = failure(
            &pip,
            "ERROR: Could not install packages due to an OSError: [WinError 32] The process \
             cannot access the file because it is being used by another process: \
             'C:\\v\\Scripts\\headroom.exe'",
        );
        assert!(!upgrade_pip_network_refused(&file_lock));
        let corrupt = |e: &anyhow::Error| {
            crate::tool_manager::is_corrupt_base_stdlib_signal(&format!("{e:#}"))
        };
        assert!(!corrupt(&file_lock));
        // RUST-29 on 0.9.48: pip died on a base that lost `linecache.py`.
        assert!(corrupt(&failure(
            &pip,
            "  File \"~\\AppData\\Local\\Headroom\\headroom\\runtime\\python\\Lib\\traceback.py\", \
             line 5, in <module>\n    import linecache\n\
             ModuleNotFoundError: No module named 'linecache'\n",
        )));

        // Only pip's network words count: a smoke test's stderr is not pip.
        let smoke = failure(&["-c", "import headroom"], "TimeoutError: timed out");
        assert!(!upgrade_pip_network_refused(&smoke));
    }

    #[test]
    fn classify_upgrade_error_reads_pips_offline_stderr_as_unreachable_pypi() {
        // pip's stderr when DNS is down, per platform: the retry warning, then
        // a "no matching distribution" that must not read as a resolver bug.
        for errno in [
            "[Errno -3] Temporary failure in name resolution",
            "[Errno 8] nodename nor servname provided, or not known",
            "[Errno 11001] getaddrinfo failed",
        ] {
            let stderr = format!(
                "WARNING: Retrying (Retry(total=4, connect=None, read=None, redirect=None, \
                 status=None)) after connection broken by 'NewConnectionError('<pip._vendor.\
                 urllib3.connection.HTTPSConnection object at 0x7f2c1c3b5a90>: Failed to \
                 establish a new connection: {errno}')': /simple/headroom-ai/\n\
                 ERROR: Could not find a version that satisfies the requirement \
                 headroom-ai==0.39.0 (from versions: none)\n\
                 ERROR: No matching distribution found for headroom-ai==0.39.0\n"
            );
            let err = anyhow::Error::new(crate::tool_manager::CommandFailure {
                program: "python".into(),
                args: vec!["-m".into(), "pip".into(), "install".into()],
                stdout: String::new(),
                stderr,
                exit_code: Some(1),
                signal: None,
            })
            .context("upgrading Headroom's bundled dependencies in place");
            let hint = classify_upgrade_error(&err).expect("must classify");
            assert!(
                hint.contains("PyPI"),
                "{errno}: expected network hint, got: {hint}"
            );
        }

        // RUST-29 on 0.9.47-rc.7, verbatim: a web filter refused one wheel.
        let forbidden = anyhow::Error::new(crate::tool_manager::CommandFailure {
            program: "python".into(),
            args: vec!["-m".into(), "pip".into(), "install".into()],
            stdout: String::new(),
            stderr: "  ERROR: HTTP error 403 while getting https://files.pythonhosted.org/\
                     packages/fb/e2/click-8.4.2-py3-none-any.whl\n"
                .into(),
            exit_code: Some(1),
            signal: None,
        })
        .context("repairing stale headroom requirements");
        let hint = classify_upgrade_error(&forbidden).expect("must classify");
        assert!(hint.contains("PyPI"), "got: {hint}");

        // A genuine resolver conflict keeps its own hint.
        let conflict =
            anyhow::anyhow!("ERROR: ResolutionImpossible: for help visit https://pip.pypa.io");
        let hint = classify_upgrade_error(&conflict).expect("must classify");
        assert!(hint.contains("resolve dependencies"), "got: {hint}");
    }

    /// The gate is only as good as the name it matches on, and that name is not
    /// the executable's: the Linux .deb ships `/usr/bin/headroom-desktop` while
    /// the kernel reports `headroom`. Check the derivation against what `ps`
    /// actually says about this very process.
    #[cfg(target_os = "macos")]
    #[test]
    fn relauncher_expect_name_matches_what_ps_reports() {
        let expect = super::relauncher_expect_name();
        assert!(!expect.is_empty(), "no name to gate the force-kill on");

        let out = crate::proc::command("ps")
            .args(["-o", "comm=", "-p", &std::process::id().to_string()])
            .output()
            .expect("run ps");
        let reported = String::from_utf8_lossy(&out.stdout).trim().to_string();

        assert!(
            reported.contains(&expect),
            "gate would never fire: ps reports {reported:?}, gate matches on {expect:?}"
        );
    }

    /// The force-kill must sit behind the identity check, not beside it: this
    /// script SIGKILLs a pid it resolved up to 10 seconds earlier.
    #[cfg(target_os = "macos")]
    #[test]
    fn relauncher_force_kill_is_gated_on_identity() {
        let script = super::relauncher_script(4242, "headroom", "true");
        let gate = script
            .find("ps -o comm= -p 4242")
            .expect("no identity check");
        let kill = script.find("kill -9 4242").expect("no force-kill");
        assert!(
            gate < kill,
            "force-kill runs before the identity check: {script}"
        );
        assert!(
            script[gate..kill].contains("*headroom*)"),
            "force-kill is not inside the matching case arm: {script}"
        );
    }

    /// The verify-screen callout must never claim an agent is running when it
    /// is not: only argv[0]'s basename, or an agent script run by node/bun
    /// (the npm install shape), may count — never a filename later in the
    /// command line (`grep claude`, an editor on a file named "claude").
    #[test]
    fn agent_process_counts_match_binaries_and_interpreter_scripts_only() {
        let lines = [
            "/usr/local/bin/claude --resume",
            "node /Users/x/.nvm/versions/node/v20/bin/claude",
            "bun /home/y/.local/bin/opencode run",
            "codex exec",
            "grep claude proxy.log",
            "vim claude",
            "node server.js",
            "/Applications/Headroom.app/Contents/MacOS/headroom-desktop",
        ];
        let counts = agent_process_counts_from_lines(lines.into_iter());
        assert_eq!(counts.get("claude_code"), Some(&2));
        assert_eq!(counts.get("codex"), Some(&1));
        assert_eq!(counts.get("opencode"), Some(&1));
        assert_eq!(counts.get("grok_build"), None);
    }

    #[test]
    fn agent_process_counts_strip_windows_image_extensions() {
        let counts =
            agent_process_counts_from_lines(["claude.exe", "node.exe", "codex.EXE"].into_iter());
        assert_eq!(counts.get("claude_code"), Some(&1));
        assert_eq!(counts.get("codex"), Some(&1));
        assert_eq!(counts.len(), 2);
    }

    /// Installer failures must surface the installer's words, not curl's
    /// progress bars; blank output still yields a usable message upstream.
    #[test]
    fn last_nonempty_lines_keeps_the_tail_and_drops_noise() {
        let text = "step one\n\n  progress 42%  \nerror: no network\n\n";
        assert_eq!(
            super::last_nonempty_lines(text, 2),
            "progress 42% error: no network"
        );
        assert_eq!(super::last_nonempty_lines("\n \n", 3), "");
    }

    /// Terminal.app is asked to open a script that starts the binary in the
    /// chosen folder, so the session runs under the user's login shell in a
    /// window of its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn claude_terminal_command_opens_the_binary_in_terminal() {
        use std::os::unix::fs::PermissionsExt;
        let claude = std::path::Path::new("/Users/me/.local/bin/claude");
        let dir = std::path::Path::new("/Users/me/it's mine");
        let command = super::claude_terminal_command(claude, dir).expect("command");
        assert_eq!(command.get_program(), "/usr/bin/open");
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[..2], ["-a", "Terminal"]);
        let script = std::path::Path::new(args[2]);
        assert_eq!(
            std::fs::read_to_string(script).expect("script"),
            "#!/bin/sh\ncd '/Users/me/it'\\''s mine' && exec '/Users/me/.local/bin/claude'\n"
        );
        let mode = std::fs::metadata(script)
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// Claude Code asks whether to trust any folder it has not, with "No,
    /// exit" selected, so the terminal starts in the newest trusted project.
    #[test]
    fn latest_trusted_claude_project_skips_folders_claude_code_would_ask_about() {
        fn project(path: &str) -> crate::models::ClaudeCodeProject {
            crate::models::ClaudeCodeProject {
                id: path.into(),
                project_path: path.into(),
                display_name: path.into(),
                last_worked_at: String::new(),
                session_count: 1,
                sessions_today: 0,
                last_learn_ran_at: None,
                has_persisted_learnings: false,
                active_days_since_last_learn: 0,
                last_learn_pattern_count: None,
            }
        }
        let newest_first = [project("/u/me"), project("/u/me/new"), project("/u/me/old")];
        let claude_json = serde_json::json!({ "projects": {
            "/u/me": { "hasTrustDialogAccepted": false },
            "/u/me/new": { "allowedTools": [] },
            "/u/me/old": { "hasTrustDialogAccepted": true },
        }});
        assert_eq!(
            super::latest_trusted_claude_project(&newest_first, &claude_json),
            Some(std::path::PathBuf::from("/u/me/old"))
        );
        assert_eq!(
            super::latest_trusted_claude_project(&newest_first, &serde_json::Value::Null),
            None
        );
    }

    /// The unrouted-usage nudge keys on session mtimes newer than app start;
    /// an unparseable `last_worked_at` must read as untouched, not as fresh.
    #[test]
    fn claude_sessions_touched_since_compares_rfc3339_and_ignores_junk() {
        fn project(last_worked_at: &str) -> crate::models::ClaudeCodeProject {
            crate::models::ClaudeCodeProject {
                id: "p".into(),
                project_path: "/tmp/p".into(),
                display_name: "p".into(),
                last_worked_at: last_worked_at.into(),
                session_count: 1,
                sessions_today: 1,
                last_learn_ran_at: None,
                has_persisted_learnings: false,
                active_days_since_last_learn: 0,
                last_learn_pattern_count: None,
            }
        }
        let since = chrono::Utc::now();
        let before = (since - chrono::Duration::minutes(5)).to_rfc3339();
        let after = (since + chrono::Duration::minutes(5)).to_rfc3339();

        assert!(!claude_sessions_touched_since(&[project(&before)], since));
        assert!(claude_sessions_touched_since(
            &[project(&before), project(&after)],
            since
        ));
        assert!(!claude_sessions_touched_since(
            &[project("not-a-date")],
            since
        ));
        assert!(!claude_sessions_touched_since(&[], since));
    }

    #[test]
    fn first_run_codex_report_skips_expected_direct_traffic() {
        let skips = |provider: &str, routed: &str, home_env: &str| {
            super::codex_unrouted_is_expected(&[
                ("codex_session_provider", provider.to_string()),
                ("codex_config_routed", routed.to_string()),
                ("codex_home_env", home_env.to_string()),
            ])
        };
        // RUST-KC on 0.9.30: an `openai` thread with our config on disk.
        assert!(skips("openai", "true", "false"));
        // RUST-KC on 0.9.35: the user's own provider, routed config or not.
        assert!(skips("other", "true", "false"));
        assert!(skips("other", "false", "true"));
        // Read our config and still never arrived: the routing bug to report.
        assert!(!skips("headroom", "true", "false"));
        assert!(!skips("unknown", "true", "false"));
        assert!(!skips("openai", "false", "false"));
        assert!(!skips("openai", "true", "true"));
    }

    #[test]
    fn hourly_codex_check_skips_only_the_users_own_provider() {
        // The hourly badge check skips just this; an `openai` thread that
        // predates setup still needs a restart, which is what it tells the user.
        let own = |provider: &str| {
            super::codex_ran_on_own_provider(&[
                ("codex_config_routed", "true".to_string()),
                ("codex_session_provider", provider.to_string()),
            ])
        };
        assert!(own("other"));
        for routed in ["openai", "headroom", "unknown"] {
            assert!(!own(routed), "{routed}");
        }
        assert!(
            !super::codex_ran_on_own_provider(&[]),
            "Claude Code has no tags"
        );
    }

    #[test]
    fn a_start_the_apps_own_exit_cut_short_is_not_reported() {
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
        sentry::Hub::run(hub, || {
            // 2026-10-02, rc.1 -> rc.3: a relaunch while the proxy started.
            let cut_short = anyhow::anyhow!(
                "{}; stopped the headroom proxy mid-startup",
                crate::tool_manager::START_CUT_SHORT_BY_EXIT
            );
            super::capture_headroom_start_failure(
                "headroom auto-start failed during launch",
                &cut_short,
            );
            super::capture_headroom_start_failure(
                "headroom auto-start failed during launch",
                &anyhow::anyhow!("wait check failed: interrupted"),
            );
            // RUST-K0 on 0.9.50-rc.6: the base lost linecache.py.
            let lost_stdlib = crate::tool_manager::HeadroomStartupFailure {
                program: "python3".into(),
                args: Vec::new(),
                log_path: String::new(),
                log_tail: "Fatal Python error: init_fs_encoding: failed to get the Python \
                           codec of the filesystem encoding"
                    .into(),
                reason: "exited with status exit status: 1 before opening port 6768".into(),
            };
            super::capture_headroom_start_failure(
                "headroom auto-start failed during launch",
                &anyhow::Error::new(lost_stdlib),
            );
        });
        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 2, "only the real failures report");
        assert!(events[0]
            .message
            .as_deref()
            .is_some_and(|m| m.contains("wait check failed")));
        assert_eq!(events[0].level, sentry::Level::Error);
        assert_eq!(events[1].level, sentry::Level::Warning, "machine fault");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn webview_lockfile_reads_held_only_while_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("hr-ebwebview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let lockfile = dir.join("lockfile");
        assert!(!super::webview_lockfile_held(&lockfile), "missing is free");
        // How Chromium holds it: write, share read, delete on close.
        let held = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .share_mode(1) // FILE_SHARE_READ
            .custom_flags(0x0400_0000) // FILE_FLAG_DELETE_ON_CLOSE
            .open(&lockfile)
            .expect("hold lockfile");
        assert!(super::webview_lockfile_held(&lockfile));
        drop(held);
        assert!(!super::webview_lockfile_held(&lockfile));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrouted_usage_copy_names_the_agent() {
        use super::unrouted_usage_copy as copy;
        assert!(copy(true, false).0.contains("Claude Code"));
        assert!(copy(false, true).0.contains("Codex"));
        assert!(!copy(false, true).1.contains("Claude"));
        assert!(copy(true, true).1.contains("Claude Code and Codex"));
    }

    /// An app that exited on its own must be relaunched without any kill at all.
    #[cfg(target_os = "macos")]
    #[test]
    fn relauncher_skips_the_kill_when_the_app_already_exited() {
        let dir = std::env::temp_dir().join(format!("hr-relaunch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let marker = dir.join("launched");

        // A pid that is dead for certain: spawn, reap, then reuse its number.
        let mut done = crate::proc::command("true").spawn().expect("spawn true");
        let dead = done.id();
        done.wait().expect("reap");

        let script = super::relauncher_script(
            dead,
            "headroom",
            &format!("touch {}", super::shell_quote_path(&marker)),
        );
        let started = std::time::Instant::now();
        let status = crate::proc::command("/bin/sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run relauncher");

        assert!(status.success(), "relauncher failed: {script}");
        assert!(marker.exists(), "launch never ran: {script}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "waited on a pid that was already gone"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The relauncher only ever runs after we are dead, so a quoting slip in it
    /// is silent until a user updates and never comes back. Syntax-check the
    /// real snippets (both carry quotes, `$(...)`, and a path with a space).
    #[cfg(target_os = "macos")]
    #[test]
    fn relauncher_script_is_valid_shell() {
        use std::path::Path;
        let app = Path::new("/Applications/Headroom RC.app");
        let log = Path::new("/Users/a b/Library/Logs/Headroom/d.log");
        // The production snippets themselves, so the test cannot drift from them.
        let launches = [
            super::macos_relaunch_snippet(
                app,
                Path::new("/Users/a b/Headroom/restart-attempted"),
                log,
            ),
            super::macos_trash_snippet(app, log),
        ];
        for launch in launches {
            let script = super::relauncher_script(4242, "headroom", &launch);
            assert!(
                script.contains("kill -9 4242"),
                "lost the force-kill backstop: {script}"
            );
            // The detached form is what actually runs, so that is what gets
            // syntax-checked: the `( ... ) &` wrapper has to survive contact
            // with the quotes and `$(...)` inside it.
            let detached = super::detached_script(&script);
            let status = crate::proc::command("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(&detached)
                .status()
                .expect("run sh -n");
            assert!(status.success(), "sh rejected the script: {detached}");
        }
    }

    /// The helper's whole job starts once we are dead, so it has to outlive the
    /// process that spawned it. It did not on 2026-09-21: the app installed its
    /// update, exited cleanly, and nothing ever relaunched it.
    ///
    /// Checks the mechanism the fix rests on - the spawner returns at once and
    /// the work runs on after that spawner is gone. It cannot reproduce
    /// launchd's domain teardown from a test binary; what it does catch is the
    /// wrapper losing its `&`, which puts the work back inside the spawner's
    /// lifetime, the exact shape that failed.
    #[cfg(target_os = "macos")]
    #[test]
    fn detached_helper_outlives_the_process_that_spawned_it() {
        let dir = std::env::temp_dir().join(format!("headroom-detach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let marker = dir.join("survived");

        let script = super::detached_script(&format!(
            "sleep 0.6; touch {}",
            super::shell_quote_path(&marker)
        ));
        // A shell we wait on, standing in for the app that is quitting.
        let started = std::time::Instant::now();
        let status = crate::proc::command("/bin/sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("run spawner");
        let spawner_took = started.elapsed();

        assert!(status.success(), "spawner failed: {script}");
        assert!(
            spawner_took < std::time::Duration::from_millis(400),
            "spawner waited on the helper ({spawner_took:?}): the work is still inside its lifetime"
        );
        assert!(
            !marker.exists(),
            "helper finished before the spawner exited"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            marker.exists(),
            "helper died with the process that spawned it: {script}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The crash guard must read EOF once the app's end of its pipe closes,
    /// and not before. Started through a bare `( ... ) &`, a shell without job
    /// control hands a background job /dev/null for stdin, and the guard took
    /// that EOF for a crash and unwired every client at launch.
    #[cfg(unix)]
    #[test]
    fn crash_guard_reads_eof_only_once_the_app_end_closes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("scratch dir");
        let eof = dir.path().join("eof");
        let guard = dir.path().join("guard");
        std::fs::write(
            &guard,
            format!(
                "#!/bin/sh\ncat >/dev/null\necho \"$1\" > '{}'\n",
                eof.display()
            ),
        )
        .expect("write stand-in guard");
        std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let pipe = super::spawn_crash_guard_process(&guard).expect("start guard");
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !eof.exists(),
            "the guard saw EOF while the app still held the pipe"
        );

        drop(pipe);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !eof.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let arg = std::fs::read_to_string(&eof).expect("the guard never saw the pipe close");
        assert_eq!(arg.trim(), super::CRASH_GUARD_ARG);
    }

    /// RUST-M9: a denial that outlasts the launch-path retries is retried
    /// late, and anything else ends the wait at once.
    #[test]
    fn crash_guard_late_retry_waits_out_a_denial_only() {
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let delays = [std::time::Duration::ZERO; 3];
        let mut calls = 0;
        let started = super::retry_denied_after(&delays, denied(), || {
            calls += 1;
            if calls < 2 {
                Err(denied())
            } else {
                Ok(calls)
            }
        });
        assert_eq!(started.unwrap(), 2);

        let mut calls = 0;
        let gone = super::retry_denied_after(&delays, denied(), || -> std::io::Result<()> {
            calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert_eq!(gone.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(calls, 1, "a non-denial stops the retries");

        let mut calls = 0;
        let held = super::retry_denied_after(&delays, denied(), || -> std::io::Result<()> {
            calls += 1;
            Err(denied())
        });
        assert!(held.is_err());
        assert_eq!(calls, delays.len(), "one try per delay, then give up");
    }

    /// RUST-KV: the guard's report names the quit step the app died in, and
    /// reads only what this run wrote.
    #[test]
    fn crash_guard_reports_the_last_quit_step_of_this_run() {
        let dir = tempfile::tempdir().expect("scratch dir");
        let log = dir.path().join("headroom-desktop.log");
        let earlier =
            "2026-10-03 07:29:08.306 INFO  headroom_desktop_lib: exit: teardown complete\n";
        std::fs::write(&log, earlier).expect("write log");
        let start = earlier.len() as u64;
        let since = |from| super::log_text_since(&log, from).expect("read log");

        assert_eq!(super::last_exit_step(&since(start)), None);
        assert_eq!(
            super::last_exit_step(earlier).as_deref(),
            Some("exit: teardown complete")
        );

        let this_run = "2026-10-03 09:00:00.000 INFO  headroom_desktop_lib: restart_app: tearing down for relaunch\n\
             2026-10-03 09:00:00.100 INFO  headroom_desktop_lib: exit: stop_headroom\n\
             2026-10-03 09:00:00.200 DEBUG reqwest::connect: exit: not ours\n";
        std::fs::write(&log, format!("{earlier}{this_run}")).expect("append log");
        assert_eq!(
            super::last_exit_step(&since(start)).as_deref(),
            Some("exit: stop_headroom")
        );

        // Rotated while the app ran: the shorter file is all new.
        std::fs::write(&log, this_run).expect("rotate log");
        assert_eq!(
            super::last_exit_step(&since(start + 10_000)).as_deref(),
            Some("exit: stop_headroom")
        );
    }

    #[test]
    fn tray_usage_lines_show_each_plan_that_reported() {
        let now = 1_790_000_000;
        let claude = super::ClaudePlanUsage {
            five_hour: Some(super::PlanWindow {
                used_percent: 34.9,
                resets_at: now + 3_600,
            }),
            seven_day: Some(super::PlanWindow {
                used_percent: 62.0,
                resets_at: now + 300_000,
            }),
        };
        let window = |used, minutes, reset| crate::models::CodexUsageWindow {
            used_percent: used,
            window_label: Some(proxy_intercept_window_label(minutes)),
            window_minutes: Some(minutes),
            seconds_until_reset: Some(reset),
        };
        // Captured an hour ago: its 5h window reset half an hour ago.
        let codex = super::CodexRateLimitSnapshot {
            primary: Some(window(97.0, 300, 1_800)),
            secondary: Some(window(88.0, 10_080, 200_000)),
            captured_at: now - 3_600,
            ..Default::default()
        };

        assert_eq!(
            super::tray_usage_lines(None, None, now),
            Vec::<String>::new()
        );
        let lines =
            super::tray_usage_lines(Some(claude), Some(super::codex_plan_windows(&codex)), now);
        assert_eq!(lines[0], "Claude usage: 5h 34%, week 62%");
        assert!(
            lines[1].starts_with("Codex usage: 5h 0%, week 88% (resets "),
            "{lines:?}"
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(
            super::tray_savings_line(super::TraySavingsToday {
                usd: 14.2,
                tokens: 1_234_567
            }),
            "Saved today: $14.20, 1.2M tokens"
        );
    }

    fn proxy_intercept_window_label(minutes: i64) -> String {
        if minutes == 300 {
            "5h".into()
        } else {
            format!("{minutes}m")
        }
    }

    #[test]
    fn magic_link_auth_extracts_email_and_code() {
        let url = tauri::Url::parse("headroom://auth?email=a%40b.com&code=123456").unwrap();
        assert_eq!(
            parse_magic_link_auth(&url),
            Some(("a@b.com".to_string(), "123456".to_string()))
        );
    }

    #[test]
    fn magic_link_auth_ignores_the_checkout_return_url() {
        // Every other headroom:// URL must fall through to the pricing refresh.
        for raw in [
            "headroom://checkout-complete",
            "headroom://",
            "headroom://auth",
        ] {
            let url = tauri::Url::parse(raw).unwrap();
            assert_eq!(parse_magic_link_auth(&url), None, "{raw}");
        }
    }

    #[test]
    fn magic_link_auth_rejects_half_filled_links() {
        for raw in [
            "headroom://auth?email=a%40b.com",
            "headroom://auth?code=123456",
            "headroom://auth?email=&code=123456",
            "headroom://auth?email=a%40b.com&code=",
        ] {
            let url = tauri::Url::parse(raw).unwrap();
            assert_eq!(parse_magic_link_auth(&url), None, "{raw}");
        }
    }

    /// The slot is one-shot: a window reload re-runs the claim on mount, and a
    /// second hand-out would replay a code the server has already spent. Sole
    /// owner of PENDING_MAGIC_LINK in the suite, so no serialisation needed.
    #[test]
    fn pending_magic_link_is_handed_out_exactly_once() {
        assert_eq!(take_pending_magic_link(), None, "slot starts empty");

        *PENDING_MAGIC_LINK.lock().unwrap() = Some(("a@b.com".to_string(), "123456".to_string()));

        assert_eq!(
            take_pending_magic_link(),
            Some(("a@b.com".to_string(), "123456".to_string()))
        );
        assert_eq!(
            take_pending_magic_link(),
            None,
            "a reload must not replay a spent code"
        );
    }

    /// RUST-QR. `/dev` is devfs on every Mac, so it stands in for a second disk.
    #[cfg(target_os = "macos")]
    #[test]
    fn other_volume_guard_compares_devices() {
        let temp = std::env::temp_dir();
        assert!(!on_other_volumes(&temp, &temp));
        assert!(on_other_volumes(std::path::Path::new("/dev"), &temp));
        assert!(
            !on_other_volumes(std::path::Path::new("/nonexistent-headroom"), &temp),
            "an unreadable side must not block an install"
        );
    }

    /// The guard must fire on a read-only FILESYSTEM and on nothing else. A
    /// merely unwritable folder (an `/Applications` this user does not own) is
    /// the updater's admin-prompt path and still installs, so blocking it would
    /// break updates that work today.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_bundle_guard_fires_on_erofs_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            !dir_is_read_only(dir.path()),
            "a writable folder must not block an install"
        );

        let unwritable = dir.path().join("unwritable");
        std::fs::create_dir(&unwritable).expect("create");
        std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o555))
            .expect("chmod");
        assert!(
            !dir_is_read_only(&unwritable),
            "EACCES is the admin-prompt path, not a dead end, so it must not block"
        );
        // Leave it removable by the tempdir drop.
        std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");

        assert!(
            is_read_only_filesystem(&std::io::Error::from_raw_os_error(30)),
            "EROFS is what App Translocation and a mounted DMG return"
        );
        assert!(!is_read_only_filesystem(
            &std::io::Error::from_raw_os_error(13)
        ));
    }

    /// The counterpart of the guard above: EACCES does install, but only
    /// through the plugin's admin prompt, so it must never be the silent path.
    #[cfg(unix)]
    #[test]
    fn silent_install_needs_a_bundle_folder_that_takes_writes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("Headroom.app");
        std::fs::create_dir(&bundle).expect("create");
        assert!(bundle_folder_accepts_writes(Some(&bundle)));
        let image = dir.path().join("Headroom.AppImage");
        std::fs::File::create(&image).expect("create");
        assert!(
            bundle_folder_accepts_writes(Some(&image)),
            "a Linux AppImage is a file, checked the same way"
        );

        // A bundle another admin (or a pkg, as root) installed sits 755 in a
        // folder this user can write, but the plugin's swap renames it into
        // $TMPDIR, and moving a directory to a new parent needs write on the
        // directory itself to rewrite its '..': EACCES, then the admin prompt.
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        let accepts = bundle_folder_accepts_writes(Some(&bundle));
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(
            !accepts,
            "an unwritable bundle cannot move out of a writable folder without an admin prompt"
        );

        let locked = dir.path().join("Applications");
        std::fs::create_dir(&locked).expect("create");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        let accepts = bundle_folder_accepts_writes(Some(&locked.join("Headroom.app")));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(
            !accepts,
            "an unwritable folder installs only via an admin prompt, never silently"
        );
        assert!(
            !bundle_folder_accepts_writes(None),
            "no bundle found means nothing to swap"
        );
    }
}

#[cfg(test)]
mod output_reduction_report_tests {
    use super::{reportable_output_reduction, reported_output_reduction};
    use crate::models::OutputReduction;

    #[test]
    fn an_estimate_alongside_an_addon_never_reaches_the_server() {
        let with_addon = OutputReduction {
            alongside_addon: Some("Ponytail".to_string()),
            ..reduction()
        };
        assert!(reportable_output_reduction(Some(&with_addon)).is_none());
        let measured = OutputReduction {
            method: "measured".to_string(),
            ..with_addon
        };
        assert!(reportable_output_reduction(Some(&measured)).is_some());
        assert!(reportable_output_reduction(Some(&reduction())).is_some());
    }

    fn reduction() -> OutputReduction {
        OutputReduction {
            method: "estimated".to_string(),
            reduction_percent: 28.0,
            ci_low_percent: 20.0,
            ci_high_percent: 36.0,
            requests: 19_644,
            coverage_percent: Some(63.5),
            publishable: true,
            alongside_addon: None,
        }
    }

    #[test]
    fn blocked_shaper_reports_inactive_without_a_percent() {
        let (pct, method) = reported_output_reduction(Some(&reduction()), Some(false));
        assert_eq!(pct, None);
        assert_eq!(method.as_deref(), Some("inactive"));
    }

    #[test]
    fn active_shaper_reports_the_reduction_unchanged() {
        let (pct, method) = reported_output_reduction(Some(&reduction()), Some(true));
        assert_eq!(pct, Some(28.0));
        assert_eq!(method.as_deref(), Some("estimated"));
    }

    #[test]
    fn a_thinly_covered_estimate_withholds_the_percent_and_says_why() {
        let thin = OutputReduction {
            coverage_percent: Some(3.8),
            publishable: false,
            ..reduction()
        };
        let (pct, method) = reported_output_reduction(Some(&thin), Some(true));
        assert_eq!(pct, None);
        assert_eq!(method.as_deref(), Some("low_coverage"));
    }

    #[test]
    fn unknown_rollout_state_keeps_the_old_behavior() {
        let (pct, method) = reported_output_reduction(Some(&reduction()), None);
        assert_eq!(pct, Some(28.0));
        assert_eq!(method.as_deref(), Some("estimated"));
        let (none_pct, none_method) = reported_output_reduction(None, None);
        assert_eq!(none_pct, None);
        assert_eq!(none_method, None);
    }
}
