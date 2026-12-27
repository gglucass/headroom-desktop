import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

import type { ActivityFeedResponse, AppliedPatterns, ClaudeCodeProject, DashboardState } from "./types";

/// All views the tray window can land on. Kept here (rather than in App.tsx)
/// so helpers and tests can import the union without pulling in App.tsx's
/// component tree.
export type TrayView =
  | "home"
  | "optimization"
  | "health"
  | "notifications"
  | "addons"
  | "upgrade"
  | "upgradeAuth"
  | "invite"
  | "settings";

/// The dashboard read. It rejects on failure on purpose: each caller decides
/// what a failed read means (the pollers keep the last known state). Falling
/// back to mockDashboard here zeroed every savings figure and reset the terms
/// gate on each failing 5s tick.
export function loadDashboard(): Promise<DashboardState> {
  return invoke<DashboardState>("get_dashboard_state");
}

/// O(1) structural fingerprint of an activity feed response. Used by the
/// polling effect to skip `setActivityFeed` when the snapshot is identical
/// two polls in a row (the common case between compressions). Each tile
/// contributes a stable id for its slot — `null` when absent — so any slot
/// flip shows up in the signature.
export function activityFeedSignature(feed: ActivityFeedResponse): string {
  const { tiles } = feed;
  const parts = [
    feed.proxyReachable ? 1 : 0,
    tiles.transformation
      ? `t:${tiles.transformation.requestId ?? tiles.transformation.timestamp ?? ""}`
      : "t:-",
    tiles.record ? `r:${tiles.record.observedAt}` : "r:-",
    tiles.rtkToday ? `b:${tiles.rtkToday.date}:${tiles.rtkToday.savedTokens}` : "b:-",
    tiles.serenaToday
      ? `s:${tiles.serenaToday.callsLine ?? ""}:${tiles.serenaToday.tokensLine ?? ""}`
      : "s:-",
    tiles.learningsMilestone ? `l:${tiles.learningsMilestone.observedAt}` : "l:-",
    tiles.weeklyRecap ? `wr:${tiles.weeklyRecap.weekStart}` : "wr:-",
    tiles.trainSuggestion
      ? `ts:${tiles.trainSuggestion.projectPath}:${tiles.trainSuggestion.observedAt}`
      : "ts:-",
    tiles.tips.length
      ? `tip:${tiles.tips.map((tip) => `${tip.kind}:${tip.observedAt}:${tip.seen ? 1 : 0}`).join(",")}`
      : "tip:-"
  ];
  return parts.join("|");
}

/// Stable JSON serializer for diff-and-set state updates. Lifted to its own
/// helper so callers can be tested without dragging the whole component tree
/// in.
export function serializeState(value: unknown): string {
  return JSON.stringify(value);
}

/// Whether this webview's window has focus, for both windows. Both are created
/// hidden (tauri.conf.json), so this starts false and is seeded from the window
/// once the listener is live. A hard-coded `true` that only the main window
/// ever updated kept the never-shown launcher, and an autostarted main window
/// until its first focus change, on the focused poll cadence all session.
export function useWindowFocused(): boolean {
  const [focused, setFocused] = useState(false);
  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    void (async () => {
      const win = getCurrentWindow();
      let sawEvent = false;
      const fn = await win.onFocusChanged(({ payload }) => {
        sawEvent = true;
        if (active) setFocused(payload);
      });
      if (!active) return fn();
      unlisten = fn;
      // Queried only after the listener is up, so no later change is missed
      // and a change that races this read is not overwritten by it.
      const value = await win.isFocused();
      if (active && !sawEvent) setFocused(value);
    })().catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);
  return focused;
}

/// Whether the Activity tab shows its unread-tip dot. `seenTips` is the feed's
/// tip set the user last looked at on Activity: `dashboardTipUnseen` refreshes
/// only on Home, so it can still be true from those tips, and a tip posted
/// since changes `tips` and shows its own dot.
export function activityDotVisible(
  dashboardTipUnseen: boolean,
  seenTips: string | null,
  tips: string,
  view: TrayView
): boolean {
  return dashboardTipUnseen && seenTips !== tips && view !== "notifications";
}

/// Runtime status poll cadence for the main window. It keeps a slow poll while
/// hidden: the "Headroom stopped running" notification only fires while the
/// window is hidden, so a focused-only poll could never raise it.
export function runtimeStatusPollMs(focused: boolean): number {
  return focused ? 3_000 : 30_000;
}

/// Gate for launcher-stage pollers. The launcher webview lives hidden all
/// session on every returning launch, parked on post_install, so each tick
/// checks the window is actually showing before spawning ps/tasklist or
/// polling the runtime for a screen nobody can see.
export function whenWindowVisible(poll: () => void | Promise<void>): () => Promise<void> {
  return async () => {
    if (!(await getCurrentWindow().isVisible().catch(() => false))) return;
    await poll();
  };
}

/// Gate for the post_install traffic-verification poll (1s ticks). Closing the
/// launcher only hides it, and a first-run user often closes it and goes off to
/// send the test prompt; skipping every hidden tick (0.9.27) meant their rows
/// never verified, so proxy_verified and the main window's verified marker
/// never landed (23% -> 7% of new signups). Hidden, it checks every 10th tick
/// until verified, for 30 minutes only: returning launches park this webview
/// hidden on post_install all session.
export function launcherVerifyTickDue(
  visible: boolean,
  tick: number,
  elapsedMs: number,
  verified: boolean
): boolean {
  if (visible) return true;
  return !verified && elapsedMs < 30 * 60_000 && tick % 10 === 0;
}

/// Per-run state for launcherVerifyTickDue. The persisted traffic marker is read
/// once, at start: the main window's own verify poller sets it on the same
/// test prompt, often before the hidden launcher's next 10th tick, and reading
/// it per tick then stopped the launcher before its rows verified, so
/// proxy_verified never landed for exactly the user this gate is for.
export function launcherVerifyGate(
  markerSet: () => boolean,
  startedAt = Date.now()
): (visible: boolean, launcherVerified: boolean, now?: number) => boolean {
  const verifiedAtStart = markerSet();
  let tick = 0;
  return (visible, launcherVerified, now = Date.now()) =>
    launcherVerifyTickDue(visible, tick++, now - startedAt, launcherVerified || verifiedAtStart);
}

/// Home dashboard poll gate, or null when it should not run. The tray hides on
/// blur, so focus stands in for visibility there. The launcher stays visible
/// while a first-run user is off in their terminal sending the test prompt,
/// and its post_install screen waits on this poll for their first savings, so
/// it gates on visibility instead: shown keeps polling, hidden skips.
export function homeDashboardPoll(
  windowLabel: string | null,
  focused: boolean,
  poll: () => void | Promise<void>
): (() => Promise<void>) | null {
  if (windowLabel === "launcher") return whenWindowVisible(poll);
  return focused ? async () => poll() : null;
}

// Slow project volumes can take longer than a Learn poll interval. Skip
// overlapping ticks, but let an explicit refresh after a scan supersede a
// read that started before the files changed.
export function createLearnReader<T>() {
  let pending: Promise<T> | undefined;
  return async (read: () => Promise<T>, force = false): Promise<T | undefined> => {
    if (pending && !force) return;
    const request = read();
    pending = request;
    try {
      const result = await request;
      if (pending === request) return result;
    } catch (error) {
      if (pending === request) throw error;
    } finally {
      if (pending === request) pending = undefined;
    }
  };
}

// Batch one IPC across all Learn panels. A terminal scan changes the project's
// timestamp without changing its path or the app's own completion signal.
export function useAppliedPatternsForProjects(
  enabled: boolean,
  projects: Pick<ClaudeCodeProject, "projectPath" | "lastLearnRanAt">[],
  finishedAt: string | null | undefined,
  refreshTick: number
) {
  const [applied, setApplied] = useState<Record<string, AppliedPatterns> | null>(null);
  const projectsKey = JSON.stringify(
    projects.map((project) => [project.projectPath, project.lastLearnRanAt]).sort()
  );
  useEffect(() => {
    if (!enabled) return;
    const entries: [string, string | null][] = JSON.parse(projectsKey);
    if (entries.length === 0) {
      setApplied({});
      return;
    }
    let active = true;
    invoke<Record<string, AppliedPatterns>>("list_applied_patterns_for_projects", {
      projectPaths: entries.map(([path]) => path)
    })
      .then((result) => {
        if (active) setApplied(result);
      })
      .catch(() => {
        if (active) setApplied(null);
      });
    return () => {
      active = false;
    };
  }, [enabled, projectsKey, finishedAt, refreshTick]);
  return applied;
}
