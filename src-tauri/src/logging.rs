// Panic-safe file logger.
//
// Background: macOS LaunchServices does not guarantee stderr is connected
// to a valid fd when it spawns the app to handle a URL scheme, file
// association, or login item. Rust's `eprintln!`/`println!` macros panic
// on write failure, and a panic that crosses an ObjC -> Rust callback
// (e.g. the deep-link handler) aborts the whole process.
//
// This logger writes to a file under the platform's log directory and
// forwards Warn/Error records to Sentry. All write failures are swallowed
// so a logging failure can never crash the app.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use log::{Level, Log, Metadata, Record, SetLoggerError};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const SENTRY_MESSAGE_CHAR_CAP: usize = 400;

struct FileLogger {
    file: Mutex<Option<File>>,
    path: PathBuf,
    records_since_rotate_check: std::sync::atomic::AtomicU64,
}

impl FileLogger {
    fn write_record(&self, record: &Record, display_level: Level) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        let Some(file) = guard.as_mut() else {
            return;
        };
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(
            file,
            "{ts} {level:<5} {target}: {msg}",
            level = display_level,
            target = record.target(),
            msg = record.args(),
        );
        let _ = file.flush();
    }

    fn rotate_if_needed(&self) {
        let metadata = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(_) => return,
        };
        if metadata.len() < MAX_LOG_BYTES {
            return;
        }
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        // Re-check under the lock: a rotator that passed the check above while
        // another rotated would otherwise delete the log that one just rotated.
        if fs::metadata(&self.path).map_or(true, |m| m.len() < MAX_LOG_BYTES) {
            return;
        }
        // Drop the current handle before renaming so Windows can't hold it open;
        // also necessary on macOS for log inspection while the app runs.
        *guard = None;
        let backup = self.path.with_extension("log.old");
        let _ = fs::remove_file(&backup);
        // direct-write: rotates Headroom's own log; a rename, not a rewrite
        if fs::rename(&self.path, &backup).is_err() {
            // Windows: a scanner or a log viewer holding the file refuses the
            // rename, and ignoring that left the log growing past its cap for
            // as long as the hold lasted. Copy aside and truncate instead.
            if fs::copy(&self.path, &backup).is_ok() {
                if let Ok(f) = OpenOptions::new().write(true).open(&self.path) {
                    let _ = f.set_len(0);
                }
            }
        }
        if let Ok(f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            *guard = Some(f);
        }
    }
}

fn is_transient_transport_error(msg: &str) -> bool {
    msg.contains("error sending request")
        || msg.contains("dns error")
        || msg.contains("connection refused")
        || msg.contains("connection reset")
        || msg.contains("operation timed out")
        || msg.contains("network is unreachable")
        || msg.contains("os error 50") // macOS: Network is down
        || msg.contains("os error 51") // macOS: Network is unreachable
        || msg.contains("os error 65") // macOS: No route to host
}

// The user's disk is full. Every persisted file (pricing state, usage counters,
// activity facts, client configs) fails the same way, from ~50 atomic_write
// callers, so this fragments into one un-fixable issue per call site. Nothing
// in the app can free space; the write is retried on the next tick and heals
// itself once the user clears the disk.
fn is_disk_full(msg: &str) -> bool {
    msg.contains("No space left on device") // unix ENOSPC
        || (cfg!(windows) && msg.contains("(os error 112)")) // Windows ERROR_DISK_FULL, not 1120-1129
}

// Non-2xx response from the update endpoint. Most commonly a transient 5xx
// from GitHub releases or a 404 during a tag-publish race — not actionable.
fn is_updater_endpoint_error(msg: &str) -> bool {
    msg.contains("update endpoint did not respond with a successful status code")
}

// tao panics with this on Windows session end (sign-out, shutdown, restart): the
// event loop reaches a window whose state the OS already tore down while handling
// WM_ENDSESSION. Our own teardown has run by then and the process is exiting
// either way, so nothing is lost and no release can change the outcome. Fixed in
// tao 0.37.0, which tauri-runtime-wry cannot take yet -- 2.11.4, the latest, still
// requires `tao ^0.35.0`. RUST-84 and RUST-8D are the same panic from two more
// hosts. Drop the event; re-check when tauri moves the pin.
fn is_windows_session_end_panic(msg: &str) -> bool {
    msg.contains("cannot move state from Destroyed")
}

// The whole machine is out of file descriptors (ENFILE). Like disk-full this
// is a system-wide resource the app cannot free -- it is not our per-process
// limit, so no leak of ours is the cause and no release can change the outcome
// -- and it fails every file touch identically, so it fragments into one
// un-fixable issue per call site (RUST-A3 on the usage-counters write, RUST-5T
// on the client-setup read, same class). Every affected read/write is retried
// on its next tick and heals once the machine has descriptors again.
//
// ENFILE only. EMFILE ("Too many open files", os error 24) is the PER-PROCESS
// limit and would mean we are leaking descriptors -- that one stays reportable.
//
// Windows' version is ERROR_NO_SYSTEM_RESOURCES (os error 1450, prose
// localized): the kernel pool is exhausted, so one profile scan filed four
// issues, one per file it could not open (RUST-PR/PS/PT/PV).
fn is_system_fd_exhaustion(msg: &str) -> bool {
    msg.contains("Too many open files in system") // unix ENFILE
        || msg.contains("(os error 1450)") // Windows ERROR_NO_SYSTEM_RESOURCES
}

// Environmental or otherwise unfixable-by-release: keep the local log, never
// send. One predicate so panics and log records answer it the same way.
fn is_unreportable(msg: &str) -> bool {
    is_disk_full(msg)
        || is_system_fd_exhaustion(msg)
        || is_windows_session_end_panic(msg)
        || msg.contains(crate::client_adapters::LOCKED_FILE_NOTE)
        || msg.contains(crate::env_fault::NOTE)
}

// Drop transient transport errors (offline laptop, flaky wifi, upstream blip)
// from Sentry. They still hit the local log file via write_record.
fn skip_sentry(target: &str, msg: &str) -> bool {
    // Environmental and target-agnostic: keep the local log, drop the event.
    if is_disk_full(msg) || is_system_fd_exhaustion(msg) {
        return true;
    }
    // A machine fault on Headroom's data folder: `env_fault` sends one event
    // per fault itself, so the line from whichever file tripped on it is a
    // duplicate (RUST-R1/R2 were one blocked folder seen from two files).
    // `is_unreportable` drops the same note from direct captures.
    if msg.contains(crate::env_fault::NOTE) {
        return true;
    }
    // A line announcing that a Sentry capture was skipped must never itself be
    // captured -- the bridge forwarding it re-created exactly the event the
    // skip existed to prevent, minus all its structure (RUST-AR: the
    // bootstrap_failed ENOSPC skip filed 7 events). Target-agnostic on
    // purpose: every capture site uses this phrasing.
    if msg.starts_with("skipping Sentry capture for") {
        return true;
    }
    // A settings file the user broke by hand: whichever flow tripped on it
    // (setup repair, a hook removal, teardown) correctly left it alone, and
    // the client that owns it cannot read it either (RUST-6X, RUST-Q7/Q8).
    if msg.contains(crate::client_adapters::UNPARSEABLE_SETTINGS) {
        return true;
    }
    // tiktoken prefetch is best-effort warm-up, same contract as the kompress
    // prefetch below: the proxy lazy-loads the tokenizer on first request if
    // the prefetch fails, and the dominant failure is the host's own
    // network/proxy environment (RUST-AP). Local log only; the repeat
    // suppression at the emit site already demotes follow-ups to info.
    if target.starts_with("headroom_desktop_lib") && msg.starts_with("tiktoken prefetch failed") {
        return true;
    }
    if target.starts_with("tauri_plugin_updater") {
        return is_transient_transport_error(msg) || is_updater_endpoint_error(msg);
    }
    // rustls-platform-verifier logs every CA file it cannot read and every
    // handshake it rejects, at warn/error, with no request context. The
    // failing request is reported by its own call site (updater, sign-in,
    // wheel download) with the context that makes it actionable; the crate's
    // line alone describes the machine: an unreadable /etc/ssl/certs entry
    // (RUST-FT, 28 events from one host) or a school web filter's MITM
    // certificate (RUST-G7, lightspeedsystems.com). Local log keeps them.
    if target.starts_with("rustls_platform_verifier") {
        return true;
    }
    // tao's Linux theme listener (platform_impl::linux::portal) logs this once
    // when the session bus drops (logout, a dbus restart) and stops following
    // light/dark changes until the next launch. No release of ours changes
    // that (RUST-MM: 6 Linux hosts, 0.9.31-0.9.51).
    if target.starts_with("tao::") && msg.starts_with("D-Bus message processing error") {
        return true;
    }
    // tauri-runtime-wry re-themes every webview when Windows' light/dark
    // setting changes, and logs WebView2's refusal at error: 0x8007139F
    // (ERROR_INVALID_STATE) for a webview it cannot update right now (RUST-W7,
    // one host). The window keeps its old theme until the next change, and no
    // release of ours changes that.
    if target.starts_with("tauri_runtime_wry") && msg.starts_with("failed to set theme") {
        return true;
    }
    // proxy_intercept bypass forwarders (plain + websocket-upgrade variant):
    // when CC is bypassing the local Python proxy and we re-issue directly to
    // the upstream API, transient network failures aren't actionable — client
    // already gets a 502 and CC retries. The upgrade variant was missed by the
    // original prefix and accumulated as RUST-2R (393 events, all transport).
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && (msg.starts_with("proxy_intercept bypass forward failed")
            || msg.starts_with("proxy_intercept bypass upgrade forward failed"))
    {
        return is_transient_transport_error(msg);
    }
    // The accept loop self-heals: it backs off and keeps accepting. A transient
    // EMFILE (or similar) under load isn't actionable as a Sentry event.
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && msg.starts_with("[proxy_intercept] accept error")
    {
        return true;
    }
    // A held intercept port reaches Sentry via the explicit once-per-error
    // capture at the emit site (RUST-62); this warn repeats on every 15s bind
    // retry and only duplicated it (RUST-5R). Local log only.
    //
    // Matched on the retry marker rather than one variant's prose: the emit
    // site now says three different things about a held port (draining after a
    // restart, stuck past the drain window, held by a named process), and
    // keying on any single wording is what made this fragile before. Every
    // bind-retry warn ends in the same "retrying in 15s" and every one of them
    // has an explicit capture at the emit site, so they all belong here.
    // `skips_foreign_port_bind_retry_warns` is the guard; keep its fixtures
    // copies of the real messages.
    //
    // The generic `[proxy_intercept] error: <e>; retrying` arm is in here for
    // the same reason, and used not to be (RUST-DR: 1068 events from ONE host
    // in four hours, a Windows box whose 6767 bind returns WSAEACCES forever).
    // That branch already reports every DISTINCT error once via the
    // `reported_errors` set at the emit site -- RUST-DS is that capture, 3
    // events for the same 1068 failures -- so the bridged warn was pure
    // duplicate volume on an infinite retry loop. Matched on the retry marker
    // instead of `starts_with("[proxy_intercept] port")` because the generic
    // arm backs off 1s/3s/15s and never says "in 15s"; every bind-retry warn
    // in the loop ends in "retrying" and every one has its own capture.
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && msg.starts_with("[proxy_intercept]")
        && msg.contains("retrying")
    {
        return true;
    }
    // Both unwires are reported by the same retry's once-per-error
    // `proxy_intercept_bind_failed` capture: the 10013 one by RUST-EQ, whose
    // `probe` extra tells a reserved range from another account's listener,
    // and the stranger-holder one by the foreign/unidentified capture (RUST-EE,
    // RUST-KD; Paseo is skipped there on purpose). Bridged, the warns filed
    // every such host a second time as RUST-RC and RUST-KF.
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && msg.starts_with("[proxy_intercept] unwired clients")
    {
        return true;
    }
    // report_codex_upstream_error logs the RAW upstream body locally and then
    // captures a separate, status-fingerprinted event with only the structural
    // summary. The bridge defeated both halves (RUST-5Q): the raw body — which
    // quotes the user's request fields — left the machine, and because this
    // line carries no fingerprint Sentry parameterized it into one grab-bag
    // mixing 400/403/503/507. The capture at the emit site is the Sentry path.
    // Matched as "<client> upstream error " rather than a per-client prefix
    // list: report_upstream_error emits one line per client_key
    // (claude-code/codex/opencode/grok-build), and a hardcoded list here is
    // exactly what let the bypass-forward variant slip through as RUST-2R.
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && msg
            .split_once(' ')
            .is_some_and(|(_, rest)| rest.starts_with("upstream error "))
    {
        return true;
    }
    // Kompress prefetch is best-effort; the proxy lazy-loads the model on first
    // request if this fails. These two variants carry no actionable detail (the
    // spawn error is rare and the restart self-heals on next request), so they
    // are pure noise. The "download error" variant is NOT suppressed — it
    // carries a classified cause and is the systemic signal worth tracking.
    // The restart variant, like the upgrade spawn warn below, is logged by
    // `log_headroom_start_failure` in lib.rs since 8446dbf4, so it arrives
    // under the crate root's target, not state's (RUST-RB).
    if (target.starts_with("headroom_desktop_lib::state") || target == "headroom_desktop_lib")
        && (msg.starts_with("kompress prefetch failed")
            || msg.starts_with("kompress prefetch: restart after download failed"))
    {
        return true;
    }
    // The download-error variant reaches Sentry via an explicit
    // category-fingerprinted capture_message at the emit site (RUST-3C
    // grab-bag split); the accompanying log::warn is local-only.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with("kompress prefetch download error")
    {
        return true;
    }
    // Same split for the /stats probe: the reason is in the message, so a
    // 15s timeout and an HTTP 404 grouped as one issue (RUST-6V) that no fix
    // could ever resolve. The category-fingerprinted capture at the emit site
    // is the Sentry path.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with("headroom /stats fetch failed")
    {
        return true;
    }
    // The direct-wheel fallback warn embeds the full PyPI URL, so message
    // grouping opened a fresh issue per wheel version and per platform tag for
    // one condition (RUST-22). `report_wheel_download_fallback` captures it
    // fingerprinted on the cause class instead; this line stays local.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("headroom wheel download failed")
    {
        return true;
    }
    // Boot-validation failure reaches Sentry via the fully-tagged Level::Error
    // capture at the same emit site (capture_runtime_upgrade_failure, RUST-4A:
    // versions, boot diagnostics, pip tail); this bridged warn double-reports
    // the same incident as RUST-2N with none of that context.
    // Its install-phase twin: `capture_upgrade_failure("install", ..)` files it
    // tagged (RUST-29), and the bridged copy groups on a head that embeds
    // `after {ms}ms`, so one host's three retries opened RUST-J1/J2/J3.
    if target.starts_with("headroom_desktop_lib::state")
        && (msg.starts_with("run_upgrade_with_ui: boot validation failed")
            || msg.starts_with("run_upgrade_with_ui: install failed after"))
    {
        return true;
    }
    // And the in-place rollback's: that upgrade's tagged capture carries
    // `rollback_restored`, and the rollback's own pip failure has its
    // fingerprinted capture, while this copy groups on a head cut at 400
    // chars before the cause (RUST-S5, RUST-SA: an App Control block already
    // filed as RUST-MR and RUST-NR seconds apart).
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("in-place upgrade rollback failed")
    {
        return true;
    }
    // Two more warns from the same incident: the new venv's spawn error and
    // the not-started short-circuit that follows it. Both already ride in the
    // tagged capture (`ensure_headroom_running_error`, outcome=not_started).
    // Bridged, the spawn warn grouped on its message, which embeds the venv
    // path and the prior-attempts wording, so one host filed RUST-CW and
    // RUST-CZ a minute apart with RUST-CX beside them.
    if (target.starts_with("headroom_desktop_lib::state") || target == "headroom_desktop_lib")
        && (msg.starts_with("run_upgrade_with_ui: new proxy failed to spawn")
            || msg.starts_with("run_upgrade_with_ui: skipping boot validation"))
    {
        return true;
    }
    // The retag summary's "unreadable" variant: when any candidate DB failed
    // to open, "no `threads` table found" proves nothing about a rename
    // (RUST-95 false-fired the rename canary on a machine whose sqlite files
    // all threw disk I/O errors). The canary itself ("has no `threads` table
    // ... renamed the table") stays reportable.
    if target.starts_with("headroom_desktop_lib::client_adapters")
        && msg.starts_with("codex retag ")
        && msg.contains("candidate(s) unreadable")
    {
        return true;
    }
    // The pip final-failure warn embeds pip's stderr tail, so message-based
    // grouping opened a fresh issue per tail for one underlying failure
    // (RUST-6M/6N/6P, all the same half-built venv). It reaches Sentry via the
    // per-category fingerprinted capture at the emit site instead.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("pip install attempt ")
        && msg.contains("failed (final)")
    {
        return true;
    }
    // Same split as the pip line above: one partial-plugin-install message
    // covered five unrelated causes under one fingerprint (RUST-6K), so it was
    // untriageable AND unresolvable -- any resolve regressed on the next
    // sibling shape. It reaches Sentry via the per-category fingerprinted
    // capture at the emit site instead.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.contains("installed for some hosts but not all")
    {
        return true;
    }
    // Ad-hoc codesign of venv native extensions is best-effort (EDR nicety):
    // codesign exits non-zero when a single .so can't be re-signed, but the
    // rest are signed and the smoke test is the real gate. A per-file failure
    // isn't actionable, so keep the log line but drop the Sentry event.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("ad-hoc codesign exited")
    {
        return true;
    }
    // Uninstall/cleanup teardown is best-effort by construction. It races a
    // still-exiting backend that re-creates a file mid-walk ("Directory not
    // empty"), a venv Windows still holds open ("Access is denied", RUST-6T),
    // and settings files we deliberately leave alone when they don't parse
    // (RUST-6X, now skipped for every flow above). The app is being removed
    // either way, so none of it is actionable in a release. Matched by prefix
    // across modules: the same teardown runs from client_adapters (files,
    // settings) and lib (plugins, MCP servers), and every sibling shape landed
    // as its own un-fixable issue.
    if msg.starts_with("cleanup: ") || msg.starts_with("uninstall: removing ") {
        return true;
    }
    // Codex thread retag is best-effort over every *.sqlite in the Codex dirs;
    // a Codex-owned DB corrupted on the user's disk ("database disk image is
    // malformed") is environmental and unfixable by a release. The retag
    // already skips the file; keep the local log, drop the Sentry event.
    // "disk I/O error" is the same environmental class (RUST-95/96: a
    // macOS-beta box failing every sqlite open); "database is locked" is NOT
    // skipped -- recurring lock contention would mean our busy_timeout
    // assumption went stale.
    if target.starts_with("headroom_desktop_lib::client_adapters")
        && msg.starts_with("codex retag")
        && msg.contains(" skipped for ")
    {
        return true;
    }
    // Every one of these lines is the sanitizer WORKING: it found tool_search
    // references with no matching entry in the tools array and dropped them, so
    // upstream never 400s and the session survives. Reporting a successful
    // mitigation as an error-level issue made it un-resolvable (RUST-5W kept
    // regressing, then escalated) -- any resolve reopens the moment another
    // client sends a stale reference. The rate is worth watching as a metric,
    // not as a defect. Keep the local log, which is what support threads read.
    if target.starts_with("headroom_desktop_lib::proxy_intercept")
        && msg.starts_with("[proxy_intercept] dropped ")
        && msg.contains("stale tool_search reference")
    {
        return true;
    }
    // The learn-block repair reaches Sentry via the fingerprinted capture at
    // the emit site, which carries the path, the file mtime and the size as
    // extras. This line bakes all three into the text, so one host's three
    // repos landed as RUST-ER + RUST-ES + RUST-ET in the same second -- and a
    // per-project group cannot answer the only question the warn exists for,
    // which is how many HOSTS see it. Same split as the sibling lines here.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("learn block in ")
        && msg.contains("end marker restored")
    {
        return true;
    }
    // The backend-port fallback reaches Sentry via the explicit capture at the
    // emit site (tool_manager), which carries occupant_cmd/occupant_pid tags and
    // both port numbers. This warn fires at the same instant with none of that
    // context, so one fallback landed as two issues (RUST-7E and RUST-7F, same
    // millisecond). Same split as the intercept-port line above.
    if target.starts_with("headroom_desktop_lib::tool_manager")
        && msg.starts_with("[backend_port] ")
    {
        return true;
    }
    // A host with no usable Secret Service (headless VM, xrdp session with no
    // login keyring) is the case this fallback exists FOR: the 0600 file is the
    // designed path, sign-in works, nothing is broken. It fired once per process
    // as a fresh error-level issue on every Linux box without a desktop keyring
    // (RUST-7G). Keep the local log so a support thread can see which store was
    // used; drop the Sentry event.
    if target.starts_with("headroom_desktop_lib::keychain")
        && msg.starts_with("OS credential store unusable")
    {
        return true;
    }
    // The machine-id digest is a deterministic value (sha256 of the hardware
    // UUID); the keychain write is a best-effort cache whose failure changes
    // nothing (next launch recomputes the same value). Dominant cause is a ghost
    // keychain entry from another app signature — environmental, unfixable here,
    // identical every launch. Keep the local log, drop the Sentry event (RUST-3P
    // / RUST-51: the earlier demote to log::warn still reached Sentry via this
    // logger, so it needs the explicit skip here).
    if target.starts_with("headroom_desktop_lib::device")
        && msg.starts_with("Could not persist machine id digest")
    {
        return true;
    }
    // A tray tooltip that would not apply is cosmetic: the icon, the menu and
    // every action still work, and the updater loop retries on the next tick
    // (the emit site no longer caches the tooltip on failure, so it heals
    // itself). Windows reports the busy notification area as a bare E_FAIL
    // whose text is OS-LOCALIZED -- "Error no especificado" opened RUST-7P as a
    // separate issue from the English wording, so this would fragment into one
    // un-fixable issue per language. Keep the local log, drop the Sentry event.
    if target.starts_with("headroom_desktop_lib") && msg.starts_with("tray: set_tooltip failed") {
        return true;
    }
    // tauri-runtime-wry logs a BARE `{e}` when webview.evaluate_script fails, so
    // every Tauri emit to a webview that is minimized, suspended or already torn
    // down bridges here as an error with no context and no call site. On one
    // Windows host that is a per-emit loop: RUST-6H took 988 events in 24h from
    // `Jan2022` alone, more than the entire fleet's Sentry volume over the same
    // window. Nothing is actionable -- the backend keeps proxying, only the UI
    // misses the event, and it heals when the webview comes back. Match the
    // known transient HRESULT rather than wry's generic prefix so webview
    // creation and startup failures still reach Sentry; keep the local log.
    if target.starts_with("tauri_runtime_wry")
        && msg.starts_with("WebView2 error:")
        && msg.contains("HRESULT(0x8007139F)")
    {
        return true;
    }
    // tauri-utils warns when APPDIR/APPIMAGE is set but the executable is not
    // under an AppImage mount. A .deb/.rpm install inherits those variables
    // from whatever AppImage the user launched us from (RUST-CN: 6 events in
    // 2 minutes on one CachyOS host, one per resource-dir lookup). A property
    // of the launching shell, not of anything we ship; keep the local log.
    if target.starts_with("tauri_utils") && msg.contains("not detected as an AppImage") {
        return true;
    }
    // The canary captures its own fully-scoped event at the emit site (flow
    // tag, sample/zero/strata/models extras, and the fixed `zero_savings_canary`
    // fingerprint that makes the fleet-wide event count the blast radius). This
    // log line fires in the same breath with none of that, so one detection
    // landed as two issues in the same millisecond: RUST-A5 (the capture) and
    // RUST-A4 (this warn, parameterized into its own group because the counts
    // and model list are baked into the text). Same split as the intercept-port
    // and backend-port lines above. Keep the local log -- it is what a support
    // thread reads -- and drop the Sentry twin.
    // The compression-quarantine canary joined the split late: its bridged twin
    // opened RUST-HE next to the capture, RUST-HD, in the same millisecond.
    if target.starts_with("headroom_desktop_lib::savings_canary")
        && (msg.starts_with("zero-savings canary:")
            || msg.starts_with("savings-basis canary:")
            || msg.starts_with("compression-quarantine canary:"))
    {
        return true;
    }
    // Third canary, same split: the emit site captures it under the fixed
    // `savings_rate_implausible` fingerprint with the dollar figures as extras.
    // The bridged twin bakes them into the text, which is what opened RUST-DX,
    // RUST-89 and RUST-8C for one condition. Keep the local line -- it is the
    // self-diagnosing one a support thread reads.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with("savings rate implausible:")
    {
        return true;
    }
    // Same split, same reason: the observer captures this one at the emit site
    // with the cause class as the fingerprint and the raw error as an extra.
    // The local line keeps the full error text -- which is exactly what would
    // parameterize the bridged twin into a fresh group per machine.
    if msg.starts_with("transformations feed fetch failed") {
        return true;
    }
    // Routing a missing managed runtime back to setup is the RECOVERY path, and
    // the emit site says so: `ensure_runtime_ready_for_tray` deliberately logs
    // instead of calling `capture_headroom_start_failure`, because capturing a
    // not-installed runtime as a startup crash was misleading noise (RUST-1M).
    // The log bridge defeated that intent -- the warn reached Sentry anyway as
    // RUST-8W, and because it interpolates `{err:#}` (program, full argv, log
    // tail) it fragmented per command line on top. The app re-runs bootstrap
    // from the setup window, so there is no failure left to report.
    if target.starts_with("headroom_desktop_lib")
        && msg.starts_with("ensure_runtime_ready_for_tray: managed runtime missing")
    {
        return true;
    }
    // The detached-proxy sweep in `stop_headroom` is best-effort teardown. On
    // unix a `pkill` that matched nothing (exit 1) is already treated as
    // success; on Windows the sweep script now states its own verdict, so a
    // residual "powershell exited with status" error is a crash-class exit
    // with nothing actionable in it: the app is stopping, and the next
    // launch's `reclaim_orphan_proxy` reaps whatever survived -- the same
    // reasoning that made the session-teardown exit codes an info log
    // (RUST-7N; RUST-6F/6G were the old per-command-pattern warnings).
    // Deliberately NARROW: the script's enumeration-failure verdict ("could
    // not enumerate processes") and the pkill refusal guard must still
    // report. Keep the local log either way.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with(
            "failed to clean detached headroom proxy processes: powershell exited with status",
        )
    {
        return true;
    }
    // The enumeration-failure verdict is captured explicitly by stop_headroom,
    // once per stop under a fixed fingerprint. Bridged, this line carried the
    // exe and args of each of the three command patterns, so one host's one
    // broken WMI opened RUST-9A, FH, FJ and FK at once.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with(
            "failed to clean detached headroom proxy processes: powershell could not enumerate processes",
        )
    {
        return true;
    }
    // The venv-lock-holder sweep runs the same query, so one broken WMI filed
    // it beside stop_headroom's capture in the same second (RUST-JX twin of
    // JW). The pip step it guards reports its own failure if a holder survives.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with(
            "killing venv lock holders before venv mutation failed: powershell could not enumerate processes",
        )
    {
        return true;
    }
    // Same for a timed-out sweep: stop_headroom captures it once per stop
    // under `proxy_sweep_timed_out`.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with(
            "failed to clean detached headroom proxy processes: powershell sweep timed out",
        )
    {
        return true;
    }
    // A powershell.exe the host will not start (RUST-PX/PY/PZ: os error 5,
    // AV/EDR or an execute-deny ACL; one stop filed three issues, one per
    // pattern's args) or not finish within 20s (RUST-PB) is the host's, and
    // nothing is left behind: the proxy tree dies with the app's kill-on-close
    // job, the next launch's reclaim_orphan_proxy reaps a port holder without
    // PowerShell, and the venv-lock sweep's pip step reports a holder that
    // survives. stop_headroom's timeout stays captured as proxy_sweep_timed_out.
    if target.starts_with("headroom_desktop_lib::state")
        && [
            "failed to clean detached headroom proxy processes: running powershell kill",
            "killing venv lock holders before venv mutation failed: running powershell kill",
            "killing venv lock holders before venv mutation failed: powershell sweep timed out",
        ]
        .iter()
        .any(|prefix| msg.starts_with(prefix))
    {
        return true;
    }
    // Stopping without the lifecycle lock is the DESIGNED path, not a failure:
    // `stop_headroom` deliberately caps its wait so a quit racing a launch can
    // never hang the app with the window stuck on "Restarting...". The pkill
    // sweep reaps whatever the racing spawn leaves behind. It fires on ordinary
    // quit-during-launch across unrelated hosts (RUST-7Z), and there is no fix
    // to ship -- the alternative is the unbounded wait this replaced.
    if target.starts_with("headroom_desktop_lib::state")
        && msg.starts_with("stop_headroom: lifecycle lock still held")
    {
        return true;
    }
    false
}

/// Replace the user's home directory with `~` wherever it appears.
pub(crate) fn scrub_home(msg: &str) -> String {
    match dirs::home_dir() {
        Some(home) => scrub_home_path(msg, &home.to_string_lossy()),
        None => msg.to_string(),
    }
}

fn scrub_home_path(msg: &str, home: &str) -> String {
    let home = home.trim_end_matches(['/', '\\']);
    if home.is_empty() {
        return msg.to_string();
    }
    if !home.contains('\\') {
        return msg.replace(home, "~");
    }
    // Windows: a Python repr or a `{:?}` doubles every backslash, some tools
    // write forward slashes, and pip's normcase lowercases the whole path. The
    // native spelling alone missed all three and sent the username (Sentry
    // 140801318, 141261580).
    [
        home.replace('\\', r"\\"),
        home.to_string(),
        home.replace('\\', "/"),
    ]
    .iter()
    .fold(msg.to_string(), |out, form| {
        replace_ascii_ci(&out, form, "~")
    })
}

/// `str::replace`, ignoring ASCII case. ASCII lowercasing keeps every byte
/// offset, so a match in the lowered text splices the original at the same spot.
fn replace_ascii_ci(haystack: &str, needle: &str, with: &str) -> String {
    let lower = haystack.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    for (at, _) in lower.match_indices(&needle) {
        out.push_str(&haystack[last..at]);
        out.push_str(with);
        last = at + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

/// Last gate before an event leaves the process: drop what is environmental,
/// scrub what is personal.
///
/// `skip_sentry` and `scrub_home` are both reachable only from the `Log` impl,
/// so the ~40 direct `sentry::capture_message` sites bypassed both. RUST-6R is
/// what that costs: a disk-full warning that the `log::warn!` twin of the same
/// failure (RUST-7R) correctly suppresses, carrying an unscrubbed
/// `/Users/<name>/...` path. Only the target-agnostic rule is applied here -
/// the target-scoped ones need a `Record` that a direct capture does not have.
/// The signed-in account's plan, stamped onto every outgoing event by
/// [`sanitize_event`] as the `headroom.tier` tag. Process-wide on purpose:
/// `sentry::configure_scope` only touches the calling thread's hub, so a value
/// set from the `pricing-loop` thread never reached the intercept, watchdog,
/// or log-bridge captures.
///
/// No email: the privacy policy says it is not shared with Sentry. Support
/// finds a user's events through the install id (`user.id`), which the
/// database joins to the account (`trial_identities.machine_id_digest`).
static SENTRY_TIER: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Set the signed-in account's plan (`"none"` without one), or clear it on
/// sign-out.
pub(crate) fn set_sentry_tier(tier: Option<String>) {
    *SENTRY_TIER.write().unwrap_or_else(|e| e.into_inner()) = tier;
}

/// The headroom-ai wheel the runtime receipt names, stamped as the
/// `headroom_ai_version` tag. The app release alone does not say it: a host
/// whose wheel upgrade failed boot validation rolls back and keeps the old
/// wheel under the new app (RUST-HD on 0.9.53 ran pre-0.40 quarantine rules).
static SENTRY_HEADROOM_AI: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub(crate) fn set_sentry_headroom_ai_version(version: Option<String>) {
    *SENTRY_HEADROOM_AI
        .write()
        .unwrap_or_else(|e| e.into_inner()) = version;
}

/// sha256 of the hardware UUID, the same value `trial_identities.machine_id_digest`
/// stores, so a crash can be joined to an install even when nobody is signed in.
/// Sentry's own identity fields were empty on every fatal before this: RUST-HF/HG
/// named a hostname and an IP geo, and neither exists in our database, so the
/// crashing user was unidentifiable.
static SENTRY_INSTALL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Resolve the install id off the boot path. `device::current()` shells out to
/// ioreg/reg and reads the keychain, so it belongs on neither the first
/// milliseconds of `run()` nor inside [`sanitize_event`] - that runs in the
/// panic hook, where re-entering `device`'s own (non-reentrant) mutex would hang
/// a dying process instead of letting it die. A crash in the window before this
/// lands simply carries no id.
pub(crate) fn spawn_install_id_resolver() {
    std::thread::spawn(|| {
        let _ = SENTRY_INSTALL.set(crate::device::current().machine_id_digest);
    });
}

fn attach_sentry_user(event: &mut sentry::protocol::Event<'static>) {
    if let Some(install) = SENTRY_INSTALL.get() {
        let user = event.user.get_or_insert_with(Default::default);
        if user.id.is_none() {
            user.id = Some(install.clone());
        }
    }
    if let Some(version) = SENTRY_HEADROOM_AI
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        event
            .tags
            .entry("headroom_ai_version".into())
            .or_insert_with(|| version.clone());
    }
    let guard = SENTRY_TIER.read().unwrap_or_else(|e| e.into_inner());
    let Some(tier) = guard.as_ref() else {
        return;
    };
    event
        .tags
        .entry("headroom.tier".into())
        .or_insert_with(|| tier.clone());
}

/// Sentry's before_send: nothing leaves while the user has usage data off.
pub(crate) fn before_send(
    event: sentry::protocol::Event<'static>,
) -> Option<sentry::protocol::Event<'static>> {
    if echoes_env_fault(&event, crate::env_fault::active()) {
        return None;
    }
    crate::analytics::sharing_enabled()
        .then(|| sanitize_event(event))
        .flatten()
}

/// While Headroom's data folder is unusable everything fails at once: one Mac
/// whose external home drive macOS blocked filed RUST-29, RUST-6S and RUST-RD
/// in one second (pip's interpreter and the MCP helper could not open their
/// own files there). `env_fault` reports that fault once; the rest is its echo.
/// Panics (Fatal) still go through.
fn echoes_env_fault(event: &sentry::protocol::Event<'static>, fault_active: bool) -> bool {
    fault_active
        && event.level < sentry::Level::Fatal
        && event.tags.get("flow").map(String::as_str) != Some("env_fault")
}

pub(crate) fn sanitize_event(
    mut event: sentry::protocol::Event<'static>,
) -> Option<sentry::protocol::Event<'static>> {
    let environmental = event.message.as_deref().is_some_and(is_unreportable)
        || event
            .logentry
            .as_ref()
            .is_some_and(|entry| is_unreportable(&entry.message))
        || event
            .exception
            .values
            .iter()
            .filter_map(|exception| exception.value.as_deref())
            .any(is_unreportable);
    if environmental || warning_repeat(&event) {
        return None;
    }
    attach_sentry_user(&mut event);
    // The fingerprint copies the panic's context, which can include a home
    // path. Derive it only from the scrubbed exception.
    let mut event = scrub_event(event);
    if let Some(key) = os_panic_fingerprint(&event) {
        event.fingerprint = key.to_vec().into();
    }
    Some(event)
}

/// Group a panic on an `io::Error` by its OS code. Its Debug text quotes the
/// OS's message in the OS's language, so tokio's "unexpected error when polling
/// the I/O driver" filed one issue per Windows locale: RUST-N9 (English), Q3,
/// WY, YB and ZQ. The words before the error stay in the key.
fn os_panic_fingerprint(
    event: &sentry::protocol::Event<'static>,
) -> Option<[std::borrow::Cow<'static, str>; 2]> {
    let exception = event.exception.values.first()?;
    if exception.ty != "panic" {
        return None;
    }
    let text = exception.value.as_deref()?;
    let (head, rest) = text.split_once("Os { code: ")?;
    let code = rest.split_once(',')?.0.trim().parse::<i32>().ok()?;
    Some([
        format!("panic: {}", head.trim()).into(),
        format!("os error {code}").into(),
    ])
}

/// Tag each panic's Sentry event with the source line that panicked. Windows
/// builds ship no PDBs, so their stacks read `<unknown>` all the way up and a
/// bare `PoisonError` panic (RUST-ZF) could be any lock in us, tauri or tao.
/// Wraps Sentry's own hook, so call it after `sentry::init`.
pub(crate) fn tag_panics_with_their_location() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let Some(at) = info.location() else {
            return report(info);
        };
        // A worker's first Sentry call clones the main hub's top scope. Keep
        // the tag off that hub even while the panic handler flushes.
        let panic_hub = sentry::Hub::new_from_top(sentry::Hub::current());
        panic_hub.configure_scope(|scope| scope.set_tag("panic_at", at));
        sentry::Hub::run(std::sync::Arc::new(panic_hub), || report(info));
    }));
}

/// Warnings (and below) already filed by this process in the last 24h, keyed by
/// fingerprint or digit-stripped message. Warnings were ~95% of the error
/// quota (week to 2026-09-29, ~550/day against a 5k/month Developer plan), and
/// most of it was one host repeating one warning: RUST-1H sent 710 from a single
/// Mac. Once per host per day keeps the issue's host count, which is the signal.
/// Errors and fatals are never throttled.
static WARNINGS_SENT: Mutex<Option<std::collections::HashMap<String, std::time::Instant>>> =
    Mutex::new(None);

fn warning_repeat(event: &sentry::protocol::Event<'static>) -> bool {
    if event.level > sentry::Level::Warning {
        return false;
    }
    let key = if event.fingerprint.iter().any(|part| part != "{{ default }}") {
        event.fingerprint.join("|")
    } else {
        let message = event
            .message
            .as_deref()
            .or(event.logentry.as_ref().map(|entry| entry.message.as_str()))
            .unwrap_or_default();
        // Timestamps and counts in the text would otherwise make every repeat new.
        message.chars().filter(|c| !c.is_ascii_digit()).collect()
    };
    let now = std::time::Instant::now();
    let day = std::time::Duration::from_secs(24 * 3600);
    let mut sent = WARNINGS_SENT.lock().unwrap_or_else(|e| e.into_inner());
    let sent = sent.get_or_insert_with(Default::default);
    match sent.get(&key) {
        Some(at) if now.duration_since(*at) < day => true,
        _ => {
            // Paths and hex ids survive the digit strip, so keys can be unique
            // per event; drop expired ones before the map grows for weeks.
            if sent.len() >= 1024 {
                sent.retain(|_, at| now.duration_since(*at) < day);
            }
            sent.insert(key, now);
            false
        }
    }
}

/// Replace the home directory with `~` in every free-text field, including the
/// ones `scope.set_extra`/`set_tag` fill in. The username is both a privacy leak
/// and a grouping key, so leaving it in splits one failure into one Sentry issue
/// per user.
pub(crate) fn scrub_event(
    mut event: sentry::protocol::Event<'static>,
) -> sentry::protocol::Event<'static> {
    if let Some(message) = event.message.as_deref() {
        event.message = Some(scrub_home(message));
    }
    if let Some(entry) = event.logentry.as_mut() {
        entry.message = scrub_home(&entry.message);
    }
    for exception in &mut event.exception.values {
        if let Some(value) = exception.value.as_deref() {
            exception.value = Some(scrub_home(value));
        }
    }
    // Tags carry paths too: `occupant_cmd` on the port-conflict events is a
    // process command line.
    for value in event.tags.values_mut() {
        *value = scrub_home(value);
    }
    for value in event.extra.values_mut() {
        scrub_json(value);
    }
    event
}

fn scrub_json(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = scrub_home(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(scrub_json),
        serde_json::Value::Object(map) => map.values_mut().for_each(scrub_json),
        _ => {}
    }
}

/// Group a log line carrying an OS error by its CODE, not by the OS's prose
/// around it. That prose is LOCALIZED, so one failure files one issue per
/// language: `failed to create webview ... HRESULT(0x80070057)` is RUST-E6
/// (Danish), RUST-DY (English) and, for its own code, RUST-8T (Portuguese) --
/// the same bug, un-triageable three times over; RUST-DV is the same shape with
/// a Rust `io::Error` (`... : 指定されたパスは無効です。 (os error 161)`).
///
/// Returns the stable text plus the code; the localized message still rides
/// along in the title. For `(os error N)` the prose sits between the last
/// `": "` and the code, so cut there. `None` for every other line, which keeps
/// Sentry's own grouping (and the archived state of every issue already grouped
/// that way) untouched.
fn os_failure_fingerprint(msg: &str) -> Option<[String; 2]> {
    const HRESULT: &str = "HRESULT(0x";
    if let Some(at) = msg.find(HRESULT) {
        let code: String = msg[at + HRESULT.len()..]
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect();
        if !code.is_empty() {
            return Some([msg[..at].trim().to_string(), format!("0x{code}")]);
        }
    }
    const OS_ERROR: &str = "(os error ";
    let at = msg.find(OS_ERROR)?;
    let code: String = msg[at + OS_ERROR.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if code.is_empty() {
        return None;
    }
    let before = msg[..at].trim_end();
    let head = cut_at_first_path(before.rfind(": ").map_or(before, |cut| &before[..cut]));
    // Digits out, as `warning_repeat` does for unfingerprinted text: the head
    // often names an atomic_write temp file (`.tmp.<pid>.<n>`), which made
    // every retry of one stuck write a new issue past the daily throttle.
    let head: String = head
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_digit())
        .collect();
    Some([head, format!("os error {code}")])
}

/// The call site before the first path in `head`. The file is the instance,
/// not the bug: one machine's protected dotfiles filed one issue per file
/// (RUST-TT/TV), as did one exhausted kernel pool (RUST-PR/PS/PT/PV). The path
/// still rides along in the title. A head that starts with a path is kept whole.
/// File paths are home-scrubbed (`~`) or Windows (`C:\`, `\\server`); a bare
/// `/` is not one, since `headroom /stats fetch failed` would cut to `headroom`.
fn cut_at_first_path(head: &str) -> &str {
    let mut at = 0;
    for word in head.split(' ') {
        let w = word
            .trim_start_matches(['\'', '"', '(', '[', '`'])
            .as_bytes();
        let rooted = matches!(w.first(), Some(b'~' | b'\\'));
        let drive = w.len() > 2 && w[0].is_ascii_alphabetic() && matches!(&w[1..3], b":\\" | b":/");
        if at > 0 && (rooted || drive) {
            return head[..at].trim_end();
        }
        at += word.len() + 1;
    }
    head
}

impl Log for FileLogger {
    fn enabled(&self, _meta: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let msg = format!("{}", record.args());
        let demote = record.level() <= Level::Warn && skip_sentry(record.target(), &msg);
        let display_level = if demote && record.level() == Level::Error {
            Level::Warn
        } else {
            record.level()
        };

        // Rotation must not depend on level: an info-heavy session can blow
        // past MAX_LOG_BYTES without ever logging a warning. Warn+ checks
        // every record; info/debug check every 64th to keep the stat off the
        // hot path.
        if display_level <= Level::Warn
            || self
                .records_since_rotate_check
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .is_multiple_of(64)
        {
            self.rotate_if_needed();
        }
        self.write_record(record, display_level);

        if record.level() <= Level::Warn {
            if demote {
                return;
            }
            let level = match record.level() {
                Level::Error => sentry::Level::Error,
                _ => sentry::Level::Warning,
            };
            // Home paths embed the local username; replace with ~ so it
            // never leaves the machine.
            let scrubbed = scrub_home(&msg);
            let truncated: String = scrubbed.chars().take(SENTRY_MESSAGE_CHAR_CAP).collect();
            match os_failure_fingerprint(&truncated) {
                Some(fp) => sentry::with_scope(
                    |scope| scope.set_fingerprint(Some(&[fp[0].as_str(), fp[1].as_str()])),
                    || sentry::capture_message(&truncated, level),
                ),
                None => sentry::capture_message(&truncated, level),
            };
        }
    }

    fn flush(&self) {
        if let Ok(mut g) = self.file.lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

/// Initialize the global logger. Safe to call once at startup. Subsequent
/// calls return Err but do not panic.
pub fn init() -> Result<PathBuf, SetLoggerError> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    let logger = FileLogger {
        file: Mutex::new(file),
        path: path.clone(),
        records_since_rotate_check: std::sync::atomic::AtomicU64::new(0),
    };
    log::set_boxed_logger(Box::new(logger))?;
    log::set_max_level(log::LevelFilter::Debug);
    Ok(path)
}

#[cfg(target_os = "macos")]
pub(crate) fn log_path() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join("Library/Logs/Headroom/headroom-desktop.log"))
        .unwrap_or_else(|| PathBuf::from("/tmp/headroom-desktop.log"))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn log_path() -> PathBuf {
    dirs::data_local_dir()
        .map(|d| d.join("headroom/headroom-desktop.log"))
        .unwrap_or_else(|| std::env::temp_dir().join("headroom-desktop.log"))
}

/// Recent desktop log text in chronological order, including one rotation.
pub(crate) fn recent_desktop_log(path: &Path) -> String {
    let mut text = Vec::new();
    for path in [path.with_extension("log.old"), path.to_path_buf()] {
        let _ = append_desktop_log_tail(&path, &mut text);
        text.push(b'\n');
    }
    String::from_utf8_lossy(&text).into_owned()
}

fn append_desktop_log_tail(path: &Path, text: &mut Vec<u8>) -> std::io::Result<()> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Ok(());
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(MAX_LOG_BYTES)))?;
    file.take(MAX_LOG_BYTES).read_to_end(text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn recent_desktop_log_bounds_both_files_and_keeps_their_order() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("desktop.log");
        for (path, tail) in [
            (log.with_extension("log.old"), "parent announcement"),
            (log.clone(), "helper start"),
        ] {
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(b"expired prefix\n").unwrap();
            file.seek(SeekFrom::Start(super::MAX_LOG_BYTES + 32))
                .unwrap();
            file.write_all(tail.as_bytes()).unwrap();
        }

        let text = super::recent_desktop_log(&log);
        assert!(text.len() <= 2 * super::MAX_LOG_BYTES as usize + 2);
        assert!(!text.contains("expired prefix"));
        assert!(text.find("parent announcement\n").unwrap() < text.find("helper start\n").unwrap());
    }

    #[test]
    fn os_failure_fingerprint_groups_localized_failures_together() {
        let f = super::os_failure_fingerprint;
        // RUST-E6 (Danish) and RUST-DY (English): same code, same bug.
        let da = f(r#"failed to create webview: WebView2 error: WindowsError(Error { code: HRESULT(0x80070057), message: "Klassen er ikke registreret" })"#).unwrap();
        let en = f(r#"failed to create webview: WebView2 error: WindowsError(Error { code: HRESULT(0x80070057), message: "The parameter is incorrect." })"#).unwrap();
        assert_eq!(da, en);
        assert_eq!(da[1], "0x80070057");
        // A different code stays a different issue (RUST-8T).
        let other = f(r#"failed to create webview: WebView2 error: WindowsError(Error { code: HRESULT(0x80070578), message: "O identificador da janela e invalido" })"#).unwrap();
        assert_ne!(other, da);
        // Everything else keeps Sentry's own grouping.
        assert!(f("repair_client_setups: repaired codex_cli").is_none());
        assert!(f("WebView2 error: HRESULT(0xZZ) truncated").is_none());

        // RUST-DV: same shape from a Rust io::Error, prose before the code.
        let ja = f("pre-update snapshot: cannot create ~/config/pre-update: \u{6307}\u{5b9a} (os error 161)").unwrap();
        let en = f("pre-update snapshot: cannot create ~/config/pre-update: The specified path is invalid. (os error 161)").unwrap();
        assert_eq!(ja, en);
        assert_eq!(ja[0], "pre-update snapshot: cannot create");
        assert_eq!(ja[1], "os error 161");

        // RUST-TT/TV: one machine's protected dotfiles, one issue per file.
        // The call site and code group them, on either OS.
        let zprofile =
            f("skipping shell profile ~/.zprofile: Operation not permitted (os error 1)").unwrap();
        let zshrc =
            f("skipping shell profile ~/.zshrc: Operation not permitted (os error 1)").unwrap();
        let windows =
            f(r"skipping shell profile ~\.bashrc: Access is denied. (os error 1)").unwrap();
        assert_eq!(zprofile, zshrc);
        assert_eq!(zprofile, windows);
        assert_eq!(zprofile[0], "skipping shell profile");
        let drive = f(r"failed to read C:\Tools\x.json: Access is denied. (os error 5)").unwrap();
        assert_eq!(drive[0], "failed to read");
        // A head that is only a path keeps it rather than grouping on nothing.
        let bare = f("~/.zshrc: Operation not permitted (os error 1)").unwrap();
        assert_eq!(bare[0], "~/.zshrc");
        // A URL path is not a file: the call site keeps its own words.
        let url = f("headroom /stats fetch failed: connection refused (os error 61)").unwrap();
        assert_eq!(url[0], "headroom /stats fetch failed");

        // atomic_write's temp name carries the pid and a counter, so without
        // the digit strip every retry of one stuck write was a new issue and
        // slipped the once-per-day warning throttle.
        let first = f("failed to persist usage-counters.json: writing ~/config/usage-counters.json.tmp.47276.4810: Permission denied (os error 13)").unwrap();
        let retry = f("failed to persist usage-counters.json: writing ~/config/usage-counters.json.tmp.47276.4811: Permission denied (os error 13)").unwrap();
        assert_eq!(first, retry);
        assert_eq!(first[1], "os error 13");
    }

    #[test]
    fn scrub_home_catches_escaped_slashed_and_lowercased_windows_home() {
        let home = r"C:\Users\alice";
        let scrub = |msg: &str| super::scrub_home_path(msg, home);
        // pip's OSError repr doubles every backslash (Sentry 140801318).
        assert_eq!(
            scrub(r"ERROR: [WinError 32] 'C:\\Users\\alice\\AppData\\x.whl'"),
            r"ERROR: [WinError 32] '~\\AppData\\x.whl'"
        );
        assert_eq!(scrub(r"c:\users\alice\x"), r"~\x");
        assert_eq!(scrub("C:/Users/alice/x"), "~/x");
        assert_eq!(scrub(r"C:\Users\alice\x"), r"~\x");
        assert_eq!(scrub(r"C:\Users\bob\x"), r"C:\Users\bob\x");
    }

    #[test]
    fn concurrent_rotation_keeps_the_just_rotated_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("headroom-desktop.log");
        let backup = path.with_extension("log.old");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(super::MAX_LOG_BYTES)
            .unwrap();
        let logger = std::sync::Arc::new(super::FileLogger {
            file: std::sync::Mutex::new(None),
            path: path.clone(),
            records_since_rotate_check: std::sync::atomic::AtomicU64::new(0),
        });
        // Hold the lock so the second rotator passes the unlocked size check
        // and then waits, as it does behind a rotation already in progress.
        let guard = logger.file.lock().unwrap();
        let second = {
            let logger = logger.clone();
            std::thread::spawn(move || logger.rotate_if_needed())
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        // The first rotation lands while the second waits.
        std::fs::rename(&path, &backup).unwrap();
        std::fs::write(&path, b"fresh\n").unwrap();
        drop(guard);
        second.join().unwrap();
        assert_eq!(
            std::fs::metadata(&backup).unwrap().len(),
            super::MAX_LOG_BYTES,
            "the second rotation replaced the rotated log"
        );
    }

    use super::skip_sentry;

    #[test]
    fn skips_capture_skip_announcements_and_tiktoken_prefetch() {
        // RUST-AR: the skip announcement itself was bridged to Sentry.
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "skipping Sentry capture for bootstrap_failed (other): disk full (ENOSPC)"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "skipping Sentry capture for runtime_upgrade_failed (install): disk full (ENOSPC)"
        ));
        // RUST-AP: best-effort prefetch, lazy-load fallback exists.
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "tiktoken prefetch failed: tiktoken prefetch exited with exit code: 1"
        ));
        // A real bootstrap failure capture is not the skip announcement.
        assert!(!skip_sentry(
            "headroom_desktop_lib",
            "bootstrap_failed (install_runtime)"
        ));
    }

    #[test]
    fn skips_updater_transport_errors() {
        assert!(skip_sentry(
            "tauri_plugin_updater::updater",
            "failed to check for updates: error sending request for url (https://github.com/...)"
        ));
        assert!(skip_sentry(
            "tauri_plugin_updater",
            "dns error: failed to lookup address"
        ));
        assert!(skip_sentry(
            "tauri_plugin_updater::updater",
            "operation timed out"
        ));
    }

    #[test]
    fn skips_updater_endpoint_status_errors() {
        assert!(skip_sentry(
            "tauri_plugin_updater::updater",
            "update endpoint did not respond with a successful status code"
        ));
    }

    #[test]
    fn keeps_updater_non_transport_errors() {
        assert!(!skip_sentry(
            "tauri_plugin_updater::updater",
            "signature verification failed"
        ));
        assert!(!skip_sentry(
            "tauri_plugin_updater",
            "invalid release manifest"
        ));
    }

    #[test]
    fn skips_codex_retag_per_db_and_unreadable_warns_keeps_rename_canary() {
        // Per-DB skip (RUST-95/96: one machine's disk I/O errors): local only.
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag headroom->openai skipped for ~/.codex/goals_1.sqlite: disk I/O error"
        ));
        // Summary downgraded because candidates were unreadable: local only.
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag headroom->openai: no `threads` table found but 3 candidate(s) unreadable; skipping the rename signal"
        ));
        // The true schema-drift canary must still reach Sentry.
        assert!(!skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag headroom->openai: a state_*.sqlite is present but has no `threads` table under [\"~/.codex/sqlite\"]; the history menu may split. Codex likely renamed the table."
        ));
    }

    /// One detection, two issues: the fully-scoped capture at the emit site
    /// (RUST-A5) and this bridged log line (RUST-A4). The capture is the Sentry
    /// path; the warn is local only.
    #[test]
    fn skips_the_transformations_feed_fetch_log_twin() {
        assert!(super::skip_sentry(
            "headroom_desktop_lib",
            "transformations feed fetch failed (operation timed out); activity observation and the zero-savings canary see nothing on this machine"
        ));
        // A different feed problem still reaches Sentry through the bridge.
        assert!(!super::skip_sentry(
            "headroom_desktop_lib",
            "transformations feed returned an unparseable payload"
        ));
    }

    /// RUST-HD (the capture) and RUST-HE (this warn) for one detection.
    #[test]
    fn skips_the_compression_quarantine_canary_log_twin() {
        assert!(super::skip_sentry(
            "headroom_desktop_lib::savings_canary",
            "compression-quarantine canary: 48 of 560 requests (8.6%) were refused compression after 5 quarantine activation(s), 9.6 requests lost per activation; one slow compression worker starves every request behind it"
        ));
        // The capture's own message must still go through.
        assert!(!super::skip_sentry(
            "headroom_desktop_lib::savings_canary",
            "compression_quarantine_canary: 48 of 560 requests forwarded with NO compression (8.6%) after 5 timeout-debt quarantine(s)"
        ));
    }

    #[test]
    fn skips_the_zero_savings_canary_log_twin() {
        assert!(skip_sentry(
            "headroom_desktop_lib::savings_canary",
            "zero-savings canary: 32/32 requests over 10000 tokens saved nothing (models: anthropic/glm-5.3; strata: other|new_user_ask|xl|tools)"
        ));
        // The emit-site capture's own wording must still reach Sentry -- it is
        // the half that carries the fingerprint and the extras.
        assert!(!skip_sentry(
            "headroom_desktop_lib::savings_canary",
            "zero_savings_canary: 32/32 large requests compressed to nothing (models: anthropic/glm-5.3; strata: other|new_user_ask|xl|tools)"
        ));
    }

    /// ENFILE is a machine-wide resource we cannot free, and it fails every
    /// file touch identically (RUST-A3 writing, RUST-5T reading). EMFILE is the
    /// per-process limit and would mean we leak descriptors -- keep reporting it.
    /// RUST-R1/R2: one blocked data folder, seen from two files, was two
    /// issues. `env_fault` reports the fault once; the per-file lines drop.
    #[test]
    fn skips_lines_env_fault_already_reported() {
        let noted = format!(
            "failed to persist usage-counters.json: writing ~/Library/Application Support/Headroom/config/usage-counters.json.tmp.81367.851: Operation not permitted (os error 1){}",
            crate::env_fault::NOTE
        );
        assert!(skip_sentry("headroom_desktop_lib::usage_counters", &noted));
        // The same failure outside the data folder carries no note and is
        // still reported by its own call site.
        assert!(!skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "failed to write ~/.claude/settings.json: Operation not permitted (os error 1)"
        ));
    }

    #[test]
    fn skips_system_wide_fd_exhaustion_but_not_our_own() {
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "failed to persist usage-counters.json: writing ~/Library/Application Support/Headroom/config/usage-counters.json.tmp.22503.30753: Too many open files in system (os error 23)"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "load_setup_state: could not read ~/Library/Application Support/Headroom/config/client-setup.json twice (reading: Too many open files in system (os error 23))"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "failed to persist usage-counters.json: writing /tmp/x: Too many open files (os error 24)"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "skipping shell profile ~\\.zprofile: Insufficient system resources exist to complete the requested service. (os error 1450)"
        ));
    }

    #[test]
    fn skips_foreign_port_bind_retry_warns() {
        // Named foreign holder -- captured once at the emit site.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] port 6767 is held by Affinity (pid 54915); retrying in 15s (Address already in use (os error 48))"
        ));
        // Stuck past the drain window -- also captured once at the emit site.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] port 6767 still in use with nothing listening after 420s; retrying in 15s (Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048))"
        ));
        // The generic bind error, verbatim from the emit site (note: no
        // "in 15s" -- that arm backs off 1s/3s/15s). It has its own
        // once-per-distinct-error capture, so the warn is a duplicate. This
        // assertion used to be negated, which is what let RUST-DR reach 1068
        // events from a single host that can never bind.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] error: An attempt was made to access a socket in a way \
             forbidden by its access permissions. (os error 10013); retrying"
        ));
        // Its unwire, verbatim from the emit site: the same capture covers it
        // (RUST-RC).
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] unwired clients: Windows refused port 6767"
        ));
        // And the stranger-holder unwire, which fires beside the foreign
        // capture (RUST-KF beside RUST-EE).
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] unwired clients from the holder of port 6767"
        ));
        // The rule is scoped to the retry marker, not blanket-by-target: a
        // proxy_intercept warning that fires once and has no emit-site capture
        // still reaches Sentry. (The real non-retry lines this file knows about
        // -- the accept loop and the tool_search sanitizer -- have skip rules of
        // their own above, so this fixture is deliberately synthetic.)
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] bind loop exited unexpectedly"
        ));
    }

    #[test]
    fn skips_machine_id_digest_persist_failures() {
        assert!(skip_sentry(
            "headroom_desktop_lib::device",
            "Could not persist machine id digest (non-fatal, using computed value): duplicate item"
        ));
        // A different device.rs warning is not blanket-skipped.
        assert!(!skip_sentry(
            "headroom_desktop_lib::device",
            "hardware UUID unavailable"
        ));
    }

    #[test]
    fn skips_codex_retag_per_file_skip_lines() {
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag openai->headroom skipped for ~/.codex/logs_2.sqlite: database disk image is malformed"
        ));
        // A locked DB is still REPORTED -- by the per-pass capture in
        // client_adapters, which groups every file in one pass under one
        // fingerprint. This line names the file, so leaving it bridged filed
        // one issue per sqlite file a running Codex happened to hold
        // (RUST-EK/EM/EN, three in one second on one host).
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag openai->headroom skipped for ~/.codex/state_5.sqlite: database is locked"
        ));
        // The schema-drift signal is not a per-file skip line and stays.
        assert!(!skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "codex retag openai->headroom: a state_*.sqlite is present but has no `threads` table"
        ));
    }

    #[test]
    fn keeps_other_targets() {
        assert!(!skip_sentry(
            "headroom_desktop_lib::pricing",
            "error sending request: timeout"
        ));
        assert!(!skip_sentry("reqwest", "error sending request"));
    }

    #[test]
    fn skips_proxy_intercept_bypass_transport_errors() {
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "proxy_intercept bypass forward failed: error sending request for url (https://api.anthropic.com/v1/messages?beta=true)"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "proxy_intercept bypass forward failed: dns error: failed to lookup address"
        ));
    }

    #[test]
    fn keeps_proxy_intercept_non_transport_errors() {
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "proxy_intercept bypass forward failed: invalid header value"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "some other proxy_intercept warning"
        ));
    }

    #[test]
    fn skips_kompress_prefetch_best_effort_warnings() {
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "kompress prefetch failed: some error"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "kompress prefetch: restart after download failed: boom"
        ));
    }

    #[test]
    fn skips_uninstall_cleanup_removal_warnings() {
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "cleanup: removing /Users/x/Library/Application Support/Headroom failed: Directory not empty (os error 66)"
        ));
        // RUST-6X: the parse failed, so we left the file alone -- the safe
        // branch, reported as if it were a defect.
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "cleanup: stripping hook from ~/.claude/settings.local.json failed: parsing \
             ~/.claude/settings.local.json failed (JSON/JSON5); refusing to overwrite \
             potentially valid user settings"
        ));
        // RUST-Q8 / RUST-Q7: the same refusal from setup repair and a hook
        // removal, outside any teardown.
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "repair_client_setups: re-apply for claude_code failed: parsing \
             ~\\.claude\\settings.json failed (expected `,` or `]` at line 67 column 7); \
             refusing to overwrite potentially valid user settings: --> 66:7"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::client_adapters",
            "removing the Remote Control hooks failed: parsing ~\\.claude\\settings.json \
             failed (JSON/JSON5); refusing to overwrite potentially valid user settings"
        ));
        // RUST-6T: same teardown, different module -- the venv is still open on
        // Windows when uninstall_and_quit deletes it.
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "uninstall: removing serena failed: removing ~\\AppData\\Local\\Headroom\\headroom\\serena-venv: Access is denied. (os error 5)"
        ));
    }

    #[test]
    fn skips_wry_evaluate_script_failures_but_not_other_wry_errors() {
        // RUST-6H: 988 events in 24h from one Windows host, every one of them
        // this bare wry Display bridged from tauri-runtime-wry's `log::error!("{e}")`.
        assert!(skip_sentry(
            "tauri_runtime_wry",
            "WebView2 error: WindowsError(Error { code: HRESULT(0x8007139F), message: \"The group or resource is not in the correct state to perform the requested operation.\" })"
        ));
        // Other bare WebView2 errors may be creation/startup failures.
        assert!(!skip_sentry(
            "tauri_runtime_wry",
            "WebView2 error: WindowsError(Error { code: HRESULT(0x80004005), message: \"Unspecified error.\" })"
        ));
        assert!(!skip_sentry(
            "tauri_runtime_wry",
            "failed to navigate to url http://localhost:1420: some error"
        ));
        // And the string alone is not a licence to drop it from our own modules.
        assert!(!skip_sentry(
            "headroom_desktop_lib::state",
            "WebView2 error: something we emitted ourselves"
        ));
    }

    #[test]
    fn skips_tray_missing_runtime_route_to_setup() {
        // RUST-8W: the emit site already decided this is a recovery, not a
        // crash (RUST-1M); the log bridge sent it to Sentry regardless, with
        // the whole argv inlined so it fragmented per command line too.
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "ensure_runtime_ready_for_tray: managed runtime missing; routing to setup: unable to keep headroom running in background (prior attempts: ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe proxy --port 6768 exited with status exit code: 1)"
        ));
        // A real tray-path start failure still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib",
            "ensure_runtime_ready_for_tray failed: unable to keep headroom running in background"
        ));
    }

    #[test]
    fn skips_detached_proxy_sweep_failures() {
        // RUST-6F/6G: one issue per command pattern, from a best-effort sweep
        // during teardown that unix already treats as success when it matches
        // nothing.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: powershell exited with status Some(1) for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe' args '-m headroom.proxy.server'"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: powershell exited with status Some(1) for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe' args 'proxy --port'"
        ));
        // The refusal guard is a real bug (an unresolved runtime path would
        // turn the sweep into a loose substring kill), so it must still
        // report -- as the caller actually bridges it, prefix and all.
        assert!(!skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: refusing to pkill with an unresolved executable path \"\""
        ));
        // A failed Win32_Process enumeration is reported by stop_headroom's
        // own once-per-stop capture (fingerprint proxy_sweep_enumeration_failed);
        // the bridged twin, one per command pattern, is dropped (RUST-9A/FH/FJ/FK).
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: powershell could not enumerate processes (Win32_Process query failed) for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe' args 'proxy --port'"
        ));
        // RUST-JX: the venv-lock-holder sweep's twin of the same verdict.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "killing venv lock holders before venv mutation failed: powershell could not enumerate processes (Win32_Process query failed) for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv' args ''"
        ));
        // Same for a timed-out sweep (captured as proxy_sweep_timed_out).
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: powershell sweep timed out after 20s for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\headroom.exe' args 'proxy --port'"
        ));
        // RUST-PX/PY/PZ: powershell.exe itself refused to start.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "failed to clean detached headroom proxy processes: running powershell kill for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe' args '-m headroom.cli proxy': Access is denied. (os error 5)"
        ));
        // RUST-PB: the venv-lock sweep's timeout.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "killing venv lock holders before venv mutation failed: powershell sweep timed out after 20s for exe '~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv' args ''"
        ));
    }

    #[test]
    fn skips_platform_verifier_certificate_noise() {
        // RUST-FT and RUST-G7: the TLS crate's own per-file / per-handshake
        // lines; the request they belong to reports itself with context.
        assert!(skip_sentry(
            "rustls_platform_verifier::verification::others",
            "Error loading CA root certificate: failed to read PEM from file: Permission denied (os error 13) at '/etc/ssl/certs/2f6ced59.0'"
        ));
        assert!(skip_sentry(
            "rustls_platform_verifier::verification::apple",
            "failed to verify TLS certificate: invalid peer certificate: Other(OtherError(\"\u{201c}lightspeedsystems.com\u{201d} certificate is not trusted: -67843\"))"
        ));
    }

    #[test]
    fn skips_taos_dropped_session_bus() {
        // RUST-MM verbatim.
        assert!(skip_sentry(
            "tao::platform_impl::platform::portal",
            "D-Bus message processing error: Failed to read/write data, disconnected from D-Bus?"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::keychain",
            "D-Bus message processing error: Failed to read/write data, disconnected from D-Bus?"
        ));
    }

    #[test]
    fn skips_wrys_refused_theme_change() {
        // RUST-W7 verbatim.
        let msg = "failed to set theme: WebView2 error: WindowsError(Error { code: HRESULT(0x8007139F), message: \"The group or resource is not in the correct state to perform the requested operation.\" })";
        assert!(skip_sentry("tauri_runtime_wry", msg));
        assert!(!skip_sentry("headroom_desktop_lib", msg));
    }

    #[test]
    fn skips_stop_headroom_lifecycle_lock_fallback() {
        // RUST-7Z: the capped wait IS the fix for the unbounded one; quitting
        // during a launch takes this branch by design, on any platform.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "stop_headroom: lifecycle lock still held after 2s; stopping without it"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::state",
            "stop_headroom: something else entirely"
        ));
    }

    #[test]
    fn a_panic_reaches_sentry_with_the_line_that_panicked() {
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
        // Installs Sentry's panic hook, as sentry::init does at launch.
        let client = sentry::Client::from(
            sentry::ClientOptions {
                dsn: Some("https://public@sentry.invalid/1".parse().unwrap()),
                transport: Some(Arc::new(recorder.clone())),
                ..Default::default()
            }
            .add_integration(sentry::integrations::panic::PanicIntegration::default()),
        );
        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::new(client)),
            Arc::new(Default::default()),
        ));
        // Simulate a worker initializing from the main hub during capture.
        // Sentry keeps that snapshot for the lifetime of the worker.
        let main = Arc::downgrade(&hub);
        let (send, receive) = std::sync::mpsc::channel();
        hub.configure_scope(|scope| {
            scope.add_event_processor(move |event| {
                if event.level == sentry::Level::Fatal {
                    if let Some(main) = main.upgrade() {
                        let _ = send.send(sentry::Hub::new_from_top(main));
                    }
                }
                Some(event)
            });
        });
        super::tag_panics_with_their_location();
        sentry::Hub::run(hub, || {
            let _ = std::panic::catch_unwind(|| panic!("poisoned"));
            // The tag is that panic's own, not left on the thread's scope.
            sentry::capture_message("later", sentry::Level::Error);
        });
        let worker = receive.try_recv().expect("worker hub");
        worker.capture_message("worker", sentry::Level::Error);
        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 3);
        let at = events[0].tags.get("panic_at").expect("panic_at tag");
        assert!(at.contains("logging.rs:"), "{at}");
        assert!(!events[1].tags.contains_key("panic_at"));
        assert!(!events[2].tags.contains_key("panic_at"));
    }

    #[test]
    fn os_panic_fingerprint_uses_only_scrubbed_panic_context_and_a_numeric_code() {
        let _home_lock = crate::test_env_lock::lock_home();
        let home = dirs::home_dir().unwrap();
        let key = |ty: &str, code: &str| {
            let event = sentry::protocol::Event {
                exception: vec![sentry::protocol::Exception {
                    ty: ty.into(),
                    value: Some(format!(
                        "opening {}/settings: Os {{ code: {code}, kind: NotFound, message: \"missing\" }}",
                        home.display()
                    )),
                    ..Default::default()
                }]
                .into(),
                level: sentry::Level::Fatal,
                ..Default::default()
            };
            super::sanitize_event(event).unwrap().fingerprint.join("|")
        };
        assert_eq!(key("panic", "2"), "panic: opening ~/settings:|os error 2");
        assert_eq!(key("panic", "unknown"), "{{ default }}");
        assert_eq!(key("Other", "2"), "{{ default }}");
    }

    #[test]
    fn a_panic_on_an_os_error_groups_the_same_in_every_language() {
        // RUST-N9 and RUST-ZQ verbatim.
        let key = |value: &str| {
            let event = sentry::protocol::Event {
                exception: vec![sentry::protocol::Exception {
                    ty: "panic".into(),
                    value: Some(value.into()),
                    ..Default::default()
                }]
                .into(),
                level: sentry::Level::Fatal,
                ..Default::default()
            };
            super::sanitize_event(event).unwrap().fingerprint.join("|")
        };
        let english = key("unexpected error when polling the I/O driver: Os { code: 1450, kind: Uncategorized, message: \"Insufficient system resources exist to complete the requested service.\" }");
        let czech = key("unexpected error when polling the I/O driver: Os { code: 1450, kind: Uncategorized, message: \"K dokon\u{10d}en\u{ed} po\u{17e}adovan\u{e9} slu\u{17e}by nen\u{ed} k dispozici dostatek prost\u{159}edk\u{16f}.\" }");
        assert_eq!(english, czech);
        assert_eq!(
            english,
            "panic: unexpected error when polling the I/O driver:|os error 1450"
        );
        // Another code is another fault; any other panic keeps Sentry's grouping.
        assert_ne!(
            english,
            key("unexpected error when polling the I/O driver: Os { code: 6, kind: Uncategorized, message: \"x\" }")
        );
        assert_eq!(
            key("called `Result::unwrap()` on an `Err` value: PoisonError { .. }"),
            "{{ default }}"
        );
    }

    #[test]
    fn drops_the_windows_session_end_panic() {
        use super::is_unreportable;
        // RUST-84/8D: tao's WM_ENDSESSION panic. Arrives as a panic through
        // sentry's own integration, so skip_sentry never sees it -- sanitize_event
        // is the only gate, and it reads this predicate.
        assert!(is_unreportable("cannot move state from Destroyed"));
        assert!(!is_unreportable("cannot move state from Running"));
        // The disk-full rule this predicate absorbed still holds.
        assert!(is_unreportable("write failed: No space left on device"));
        assert!(!is_unreportable("write failed: permission denied"));
    }

    #[test]
    fn skips_codex_upstream_error_raw_body_warning() {
        // RUST-5Q: this line carries the raw upstream body (user request fields)
        // and no fingerprint, so Sentry grab-bagged 400/403/503/507 together.
        // The status-fingerprinted capture at the emit site is the Sentry path.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "codex upstream error 400 on /v1/responses: {\"error\":{\"message\":\"Unsupported value\"}}"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "codex upstream error 503 on /v1/responses: upstream connect error"
        ));
        // The Claude-side sibling logs the same shape under its client key.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "claude-code upstream error 400 on /v1/messages: {\"error\":{\"message\":\"max_tokens\"}}"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "some other proxy_intercept warning"
        ));
    }

    #[test]
    fn skips_bridged_pip_final_failure_warning() {
        // RUST-6M/6N/6P: the stderr tail is in the message, so message-based
        // grouping opened a new issue per tail. The per-category fingerprinted
        // capture at the emit site is the Sentry path.
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "pip install attempt 3/3 failed (final): exit=1; stderr tail: Check the permissions."
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "pip install attempt 3/3 failed (final): exit=1; stderr tail: No module named pip"
        ));
        // The retry line is log::info (never bridged) and any other pip warn
        // still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "pip install produced no usable venv"
        ));
    }

    #[test]
    fn partial_plugin_install_warn_is_local_only() {
        // RUST-6K: the bridged warn grouped five causes under one fingerprint.
        // It now reaches Sentry only via the fingerprinted capture at the emit
        // site, so the warn itself must be demoted to local-only.
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "ponytail installed for some hosts but not all: Codex: command failed (exit 1): \
             codex plugin add ponytail@ponytail"
        ));
        // Unrelated plugin warns still report.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "caveman smoke test failed after upgrade: stale receipt removed"
        ));
    }

    #[test]
    fn skips_adhoc_codesign_best_effort_warning() {
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "ad-hoc codesign exited Some(1) for 633 files: /path/_http_writer.so: replacing existing signature"
        ));
        // A genuine signing regression surfaces via the smoke-test gate, not
        // this best-effort line; an unrelated tool_manager warn still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "some other tool_manager warning"
        ));
    }

    #[test]
    fn skips_kompress_prefetch_download_error_warn() {
        // Sentry now gets this via the explicit category-fingerprinted
        // capture_message at the emit site (RUST-3C grab-bag split); the
        // bridged warn would double-report.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "kompress prefetch download error: [network] Max retries exceeded"
        ));
    }

    #[test]
    fn skips_tauri_utils_appimage_env_warning() {
        // RUST-CN: APPDIR leaked from the launching shell into a .deb install.
        assert!(skip_sentry(
            "tauri_utils",
            "`APPDIR` or `APPIMAGE` environment variable found but this application was not \
             detected as an AppImage; this might be a security issue."
        ));
        assert!(!skip_sentry(
            "tauri_utils",
            "some other tauri_utils warning"
        ));
    }

    #[test]
    fn skips_stats_fetch_failed_warn() {
        // RUST-6V: timeout and HTTP 404 shared one message shape, so Sentry
        // grouped two different bugs together. The fingerprinted capture at
        // the emit site is the Sentry path now.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "headroom /stats fetch failed (HTTP 404 Not Found); dashboard loses the layers"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "headroom /stats fetch failed (timed out after 15s); dashboard loses the layers"
        ));
        assert!(!skip_sentry(
            "headroom_desktop_lib::state",
            "some other state warning"
        ));
    }

    #[test]
    fn skips_wheel_download_fallback_warn() {
        // RUST-22: the full PyPI URL was the message, so every wheel bump and
        // every platform tag opened a new issue for one condition.
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "headroom wheel download failed (will fall back to pip index): downloading https://files.pythonhosted.org/packages/47/21/headroom_ai-0.37.0-cp310-abi3-macosx_11_0_arm64.whl"
        ));
        // The checksum-mismatch path is a hard failure, not this warn, and
        // must keep its own reporting.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "Headroom wheel failed checksum verification; refusing unverified fallback"
        ));
    }

    #[test]
    fn skips_bypass_upgrade_forward_transport_errors() {
        // The websocket-upgrade forwarder variant (RUST-2R) gets the same
        // transient-transport treatment as the plain bypass forwarder.
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "proxy_intercept bypass upgrade forward failed: error sending request for url (https://api.openai.com/v1/responses)"
        ));
        // Non-transport failures on the same path still report.
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "proxy_intercept bypass upgrade forward failed: builder error"
        ));
    }

    #[test]
    fn skips_boot_validation_failed_rollback_warn() {
        // capture_runtime_upgrade_failure at the same site carries the
        // fully-tagged event (RUST-4A); the bridged warn duplicated it as
        // RUST-2N.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "run_upgrade_with_ui: boot validation failed (timed_out); rolling back to Some(\"0.30.0\")"
        ));
        // RUST-J1 verbatim; RUST-29 is the tagged copy.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "run_upgrade_with_ui: install failed after 804ms (restored=false): failed to move \
             ~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv aside: 拒绝访问。 (os error 5)"
        ));
        // RUST-SA, path scrubbed.
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "in-place upgrade rollback failed (restoring Headroom dependencies from \
             ~\\AppData\\Local\\Headroom\\headroom\\downloads\\headroom-requirements.lock.backup: \
             command failed (exit 1)); keeping upgrade marker for recovery on next launch"
        ));
    }

    #[test]
    fn skips_upgrade_spawn_failure_and_not_started_warns() {
        // RUST-CZ: the spawn error, message-grouped on the venv path. Logged
        // from lib.rs's `log_headroom_start_failure` (RUST-RB).
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "run_upgrade_with_ui: new proxy failed to spawn: unable to keep headroom running in \
             background (prior attempts: headroom.exe: exited with status exit code: 1 before \
             opening port 6768): exited with status exit code: 1 before opening port 6768 \
             (~\\AppData\\Local\\Headroom\\headroom\\runtime\\venv\\Scripts\\python.exe -m headroom.proxy.server)"
        ));
        // RUST-CX: the short-circuit that follows it.
        assert!(skip_sentry(
            "headroom_desktop_lib::state",
            "run_upgrade_with_ui: skipping boot validation: no tracked child and no reachable proxy"
        ));
        // Same prefix from another module is not ours to drop.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "run_upgrade_with_ui: new proxy failed to spawn: x"
        ));
    }

    #[test]
    fn keeps_other_state_warnings() {
        assert!(!skip_sentry(
            "headroom_desktop_lib::state",
            "some other state warning"
        ));
    }

    #[test]
    fn skips_successful_stale_tool_reference_sanitisation() {
        assert!(skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] dropped 3 stale tool_search reference(s) [\"TaskCreate\"] from a \
             direct-forwarded request — absent from the tools array, upstream would 400 the \
             session permanently"
        ));
        // A genuine failure in the same module still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib::proxy_intercept",
            "[proxy_intercept] dropped connection while forwarding"
        ));
    }

    #[test]
    fn skips_backend_port_fallback_warn_but_not_siblings() {
        // The emit-site capture_message is the Sentry path for this event.
        assert!(skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "[backend_port] 6768 held by unknown process; falling back to 6770"
        ));
        // Other tool_manager warnings still report.
        assert!(!skip_sentry(
            "headroom_desktop_lib::tool_manager",
            "managed headroom exited unexpectedly"
        ));
    }

    #[test]
    fn skips_tray_tooltip_failures_in_any_locale() {
        // English and Spanish renderings of the same E_FAIL both drop.
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "tray: set_tooltip failed: tray icon error: Unspecified error (os error -2147467259)"
        ));
        assert!(skip_sentry(
            "headroom_desktop_lib",
            "tray: set_tooltip failed: tray icon error: Error no especificado (os error -2147467259)"
        ));
        // Other tray failures are not cosmetic and still report.
        assert!(!skip_sentry(
            "headroom_desktop_lib",
            "tray: set_icon failed: tray icon error: Unspecified error"
        ));
    }

    #[test]
    fn skips_keyring_fallback_but_not_other_keychain_failures() {
        assert!(skip_sentry(
            "headroom_desktop_lib::keychain",
            "OS credential store unusable (Couldn't access platform secure storage: \
             Secret Service: no result found); storing Headroom secrets in a 0600 file \
             under the app data dir instead"
        ));
        // A real keychain failure that is NOT the designed fallback still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib::keychain",
            "failed to write Headroom secret to the file store"
        ));
    }

    #[test]
    fn skips_disk_full_from_any_target() {
        assert!(skip_sentry(
            "headroom_desktop_lib::pricing",
            "Could not persist reconciled grace state: Failed to write pricing state \
             ~/config/headroom-pricing-state.json: writing \
             ~/config/headroom-pricing-state.json.tmp.47276.4810: \
             No space left on device (os error 28)"
        ));
        // Any other write failure from the same path still reports.
        assert!(!skip_sentry(
            "headroom_desktop_lib::pricing",
            "Could not persist reconciled grace state: Failed to write pricing state \
             ~/config/headroom-pricing-state.json: writing \
             ~/config/headroom-pricing-state.json.tmp.47276.4810: \
             Permission denied (os error 13)"
        ));
    }

    #[test]
    fn scrub_home_replaces_home_dir_with_tilde() {
        // scrub_home reads $HOME again internally, so a TestHome elsewhere
        // swapping it between our read and theirs makes the scrub a no-op.
        let _home_lock = crate::test_env_lock::lock_home();

        let home = dirs::home_dir().unwrap();
        let msg = format!(
            "cleanup: removing {}/Library/Application Support/x",
            home.display()
        );
        let scrubbed = super::scrub_home(&msg);
        assert_eq!(
            scrubbed,
            "cleanup: removing ~/Library/Application Support/x"
        );
        assert_eq!(super::scrub_home("no paths here"), "no paths here");
    }

    #[test]
    fn scrub_event_covers_message_tags_and_extras() {
        // scrub_home reads $HOME again internally, so a TestHome elsewhere
        // swapping it between our read and theirs makes the scrub a no-op.
        let _home_lock = crate::test_env_lock::lock_home();

        let home = dirs::home_dir().unwrap();
        let home = home.display().to_string();
        let mut event = sentry::protocol::Event::new();
        event.message = Some(format!("Failed to write {home}/Library/x.json"));
        event
            .tags
            .insert("occupant_cmd".into(), format!("{home}/bin/thing"));
        event.extra.insert(
            "error_chain".into(),
            serde_json::json!({"stderr": [format!("no such file: {home}/y")]}),
        );

        let scrubbed = super::scrub_event(event);

        assert_eq!(
            scrubbed.message.as_deref(),
            Some("Failed to write ~/Library/x.json")
        );
        assert_eq!(
            scrubbed.tags.get("occupant_cmd").map(String::as_str),
            Some("~/bin/thing")
        );
        let chain = serde_json::to_string(&scrubbed.extra["error_chain"]).unwrap();
        assert!(!chain.contains(&home), "home leaked in extras: {chain}");
        assert!(chain.contains("no such file: ~/y"), "{chain}");
    }

    #[test]
    fn sanitize_event_attaches_the_process_wide_tier_to_any_thread_capture() {
        super::set_sentry_tier(Some("Max5x".into()));
        let mut event = sentry::protocol::Event::new();
        event.message = Some("codex upstream error 401 on /v1/responses".into());
        // Captured from a thread that never touched the Sentry scope.
        let sent = std::thread::spawn(move || super::sanitize_event(event).unwrap())
            .join()
            .unwrap();
        // Never the email: the privacy policy promises Sentry does not get it.
        assert!(sent.user.and_then(|user| user.email).is_none());
        assert_eq!(
            sent.tags.get("headroom.tier").map(String::as_str),
            Some("Max5x")
        );

        super::set_sentry_headroom_ai_version(Some("0.39.0".into()));
        let sent = std::thread::spawn(|| super::sanitize_event(sentry::protocol::Event::new()))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(
            sent.tags.get("headroom_ai_version").map(String::as_str),
            Some("0.39.0")
        );
        super::set_sentry_headroom_ai_version(None);

        super::set_sentry_tier(None);
        let mut event = sentry::protocol::Event::new();
        event.message = Some("signed out".into());
        let sent = super::sanitize_event(event).unwrap();
        assert!(!sent.tags.contains_key("headroom.tier"));
    }

    #[test]
    fn a_data_folder_fault_silences_its_echoes_but_not_itself_or_panics() {
        let mut echo = sentry::protocol::Event::new();
        echo.level = sentry::Level::Error;
        assert!(super::echoes_env_fault(&echo, true));
        assert!(!super::echoes_env_fault(&echo, false));

        let mut own = echo.clone();
        own.tags.insert("flow".into(), "env_fault".into());
        assert!(!super::echoes_env_fault(&own, true));

        let mut panic = echo;
        panic.level = sentry::Level::Fatal;
        assert!(!super::echoes_env_fault(&panic, true));
    }

    #[test]
    fn sanitize_event_attributes_events_to_the_install_without_an_account() {
        let _ = super::SENTRY_INSTALL.set("f00dcafe".repeat(8));
        let mut event = sentry::protocol::Event::new();
        event.message = Some("panic: state() called before manage()".into());
        // Panic captures come off whatever thread died, never the scope's.
        let sent = std::thread::spawn(move || super::sanitize_event(event).unwrap())
            .join()
            .unwrap();
        assert_eq!(
            sent.user.unwrap().id.as_deref(),
            Some(super::SENTRY_INSTALL.get().unwrap().as_str())
        );
    }

    #[test]
    fn sanitize_event_drops_disk_full_from_direct_captures() {
        // The shape of RUST-6R: a direct capture_message that never passed
        // through skip_sentry.
        let mut full = sentry::protocol::Event::new();
        full.message = Some(
            "Could not persist reconciled grace state: Failed to write pricing state \
             ~/config/headroom-pricing-state.json: No space left on device (os error 28)"
                .into(),
        );
        assert!(super::sanitize_event(full).is_none());

        let mut other = sentry::protocol::Event::new();
        other.message = Some("Could not persist reconciled grace state: Permission denied".into());
        assert!(super::sanitize_event(other).is_some());

        // A data-folder fault env_fault classified: it reports the fault
        // once itself, so a direct capture of the failing write is a
        // per-file duplicate (pricing.rs's grace-state capture, lib.rs's
        // client_setup_failed).
        let mut fault = sentry::protocol::Event::new();
        fault.message = Some(format!(
            "Could not persist reconciled grace state: renaming .tmp: Operation not \
             permitted (os error 1){}",
            crate::env_fault::NOTE
        ));
        assert!(super::sanitize_event(fault).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sanitize_event_drops_writes_to_a_locked_file() {
        // RUST-4W on 0.9.35: the user locked headroom-pricing-state.json, so
        // every rename onto it fails EPERM.
        let dir = std::env::temp_dir().join(format!("locked_write_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, b"{}").unwrap();
        let chflags = |flag: &str| {
            assert!(crate::proc::command("chflags")
                .arg(flag)
                .arg(&path)
                .status()
                .unwrap()
                .success());
        };
        chflags("uchg");
        let err = crate::client_adapters::atomic_write(&path, b"{\"a\":1}").unwrap_err();
        chflags("nouchg");
        let _ = std::fs::remove_dir_all(&dir);

        let mut locked = sentry::protocol::Event::new();
        locked.message = Some(format!(
            "Could not persist reconciled grace state: Failed to write pricing state: {err:#}"
        ));
        assert!(super::sanitize_event(locked).is_none(), "{err:#}");
    }

    #[test]
    fn sanitize_event_sends_each_warning_once_per_day() {
        let event = |message: &str, level| {
            let mut event = sentry::protocol::Event::new();
            event.message = Some(message.into());
            event.level = level;
            event
        };
        let warn = sentry::Level::Warning;
        // The shape of RUST-D9: the same warning with a fresh timestamp each time.
        assert!(super::sanitize_event(event("unrouted at 2026-09-29 06:15:09", warn)).is_some());
        assert!(super::sanitize_event(event("unrouted at 2026-09-29 07:15:09", warn)).is_none());
        assert!(super::sanitize_event(event("unrouted since yesterday", warn)).is_some());
        let error = sentry::Level::Error;
        assert!(super::sanitize_event(event("bootstrap failed 1", error)).is_some());
        assert!(super::sanitize_event(event("bootstrap failed 1", error)).is_some());
    }
}
