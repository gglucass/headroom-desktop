import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  accountSyncNote,
  authMethodLabel,
  cachePricingStatus,
  claudePlanLabel,
  createPricingStatusOrder,
  formatPercentValue,
  formatRemainingDays,
  PRICING_CACHE_KEY,
  pricingTone,
  readCachedPricing,
  resolvedCodexPlanTier,
  subscriptionTierLabel,
  withLastPaidAccount,
  writeCachedPricing,
} from "./pricing";
import type { HeadroomPricingStatus } from "./types";

function makePricingStatus(
  overrides: Partial<HeadroomPricingStatus> = {}
): HeadroomPricingStatus {
  return {
    authenticated: false,
    localGraceStartedAt: "2026-04-01T08:00:00Z",
    localGraceEndsAt: "2026-04-04T08:00:00Z",
    localGraceActive: true,
    accountSyncError: null,
    needsAuthentication: false,
    optimizationAllowed: true,
    shouldNudge: false,
    nudgeLevel: 0,
    gateReason: null,
    gateMessage: "Headroom is active during your first 72 hours.",
    nudgeThresholdPercent: null,
    effectiveNudgeThresholdsPercent: null,
    disableThresholdPercent: null,
    effectiveDisableThresholdPercent: null,
    recommendedSubscriptionTier: null,
    claude: {
      authMethod: "unknown",
      email: null,
      displayName: null,
      accountUuid: null,
      organizationUuid: null,
      billingType: null,
      accountCreatedAt: null,
      subscriptionCreatedAt: null,
      hasExtraUsageEnabled: false,
      planTier: "free",
      planDetectionSource: null,
      weeklyUtilizationPct: null,
      fiveHourUtilizationPct: null,
      extraUsageMonthlyLimit: null,
    },
    account: null,
    launchDiscountActive: false,
    ...overrides,
  };
}

describe("pricing cache snapshot", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("formats plan and auth labels for known and unknown states", () => {
    expect(claudePlanLabel("free")).toBe("Claude Free");
    expect(claudePlanLabel("pro")).toBe("Claude Pro");
    expect(claudePlanLabel("max5x")).toBe("Claude Max");
    expect(claudePlanLabel("max20x")).toBe("Claude Ultra");
    expect(claudePlanLabel("unknown")).toBe("Unknown Claude plan");

    expect(subscriptionTierLabel("pro")).toBe("Pro");
    expect(subscriptionTierLabel("max5x")).toBe("Max");
    expect(subscriptionTierLabel("max20x")).toBe("Ultra");
    expect(subscriptionTierLabel(null)).toBe("No paid Headroom plan");

    expect(authMethodLabel("claude_ai_oauth")).toBe("Claude AI OAuth");
    expect(authMethodLabel("api_key")).toBe("API key");
    expect(authMethodLabel("unknown")).toBe("Unknown");
  });

  it("formats percentages and remaining days with stable fallbacks", () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-04-02T12:00:00Z"));

    expect(formatPercentValue(undefined)).toBe("Unknown");
    expect(formatPercentValue(Number.NaN)).toBe("Unknown");
    expect(formatPercentValue(18)).toBe("18%");
    expect(formatPercentValue(18.25)).toBe("18.3%");

    expect(formatRemainingDays(null)).toBeNull();
    expect(formatRemainingDays("not-a-date")).toBeNull();
    expect(formatRemainingDays("2026-04-03T12:00:00Z")).toBe(1);
    expect(formatRemainingDays("2026-04-03T12:00:01Z")).toBe(2);
  });

  it("derives pricing tone from access, nudges, and trial state", () => {
    expect(pricingTone(null)).toBe("neutral");
    expect(pricingTone(makePricingStatus({ optimizationAllowed: false }))).toBe("blocked");
    expect(pricingTone(makePricingStatus({ needsAuthentication: true }))).toBe("warning");
    expect(pricingTone(makePricingStatus({ shouldNudge: true }))).toBe("warning");
    expect(
      pricingTone(
        makePricingStatus({
          account: {
            email: "hello@example.com",
            trialStartedAt: "2026-04-01T08:00:00Z",
            trialEndsAt: "2026-04-08T08:00:00Z",
            trialActive: true,
            subscriptionActive: false,
            subscriptionTier: null,
            inviteCode: null,
            acceptedInvitesCount: 0,
            inviteBonusPercent: 0,
          },
        })
      )
    ).toBe("trial");
    expect(pricingTone(makePricingStatus())).toBe("healthy");
  });

  it("does not crash when pricing status is signed out", () => {
    expect(cachePricingStatus(makePricingStatus())).toEqual({
      planTier: "free",
      recommendedSubscriptionTier: undefined,
      subscriptionTier: undefined,
    });
  });

  it("preserves subscription tier when account data is present", () => {
    expect(
      cachePricingStatus(
        makePricingStatus({
          recommendedSubscriptionTier: "max5x",
          account: {
            email: "hello@example.com",
            trialStartedAt: null,
            trialEndsAt: null,
            trialActive: false,
            subscriptionActive: true,
            subscriptionTier: "pro",
            inviteCode: null,
            acceptedInvitesCount: 0,
            inviteBonusPercent: 0,
          },
        })
      )
    ).toEqual({
      planTier: "free",
      recommendedSubscriptionTier: "max5x",
      subscriptionTier: "pro",
    });
  });

  it("remembers the last known Codex plan across a status that does not know it", () => {
    const known = cachePricingStatus(makePricingStatus({ codexPlanTier: "plus" }));
    expect(known.codexPlanTier).toBe("plus");
    // After a restart, before auth.json or a Codex request names the plan.
    const restarted = makePricingStatus({ codexPlanTier: "unknown" });
    expect(cachePricingStatus(restarted, known).codexPlanTier).toBe("plus");
    expect(resolvedCodexPlanTier(restarted, known)).toBe("plus");
    // A newly named plan replaces the remembered one.
    expect(
      resolvedCodexPlanTier(makePricingStatus({ codexPlanTier: "prolite" }), known)
    ).toBe("prolite");
    expect(resolvedCodexPlanTier(null, {})).toBeUndefined();
  });
});

describe("pricing cache localStorage round-trip", () => {
  beforeEach(() => {
    localStorage.clear();
  });

  it("returns an empty object when nothing has been cached", () => {
    expect(readCachedPricing()).toEqual({});
  });

  it("round-trips a cached pricing snapshot through localStorage", () => {
    writeCachedPricing({
      planTier: "max5x",
      recommendedSubscriptionTier: "max20x",
      subscriptionTier: "pro",
    });

    expect(readCachedPricing()).toEqual({
      planTier: "max5x",
      recommendedSubscriptionTier: "max20x",
      subscriptionTier: "pro",
    });
  });

  it("returns an empty object when the stored value is not valid JSON", () => {
    localStorage.setItem(PRICING_CACHE_KEY, "{not json");
    expect(readCachedPricing()).toEqual({});
  });

  it("swallows write failures silently when localStorage throws", () => {
    const setItemSpy = vi
      .spyOn(Storage.prototype, "setItem")
      .mockImplementation(() => {
        throw new Error("QuotaExceededError");
      });

    // Should not throw — write is best-effort.
    expect(() =>
      writeCachedPricing({
        planTier: "pro",
        recommendedSubscriptionTier: undefined,
        subscriptionTier: undefined,
      })
    ).not.toThrow();

    setItemSpy.mockRestore();
  });

  it("returns an empty object when localStorage.getItem itself throws", () => {
    const getItemSpy = vi
      .spyOn(Storage.prototype, "getItem")
      .mockImplementation(() => {
        throw new Error("storage disabled");
      });

    expect(readCachedPricing()).toEqual({});

    getItemSpy.mockRestore();
  });
});

describe("createPricingStatusOrder", () => {
  function deferred<T>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((r) => {
      resolve = r;
    });
    return { promise, resolve };
  }

  afterEach(() => {
    vi.useRealTimers();
  });

  it("drops a poll issued before a sign-in that landed while it was in flight", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-09-29T12:00:00Z"));
    const order = createPricingStatusOrder();
    const poll = deferred<HeadroomPricingStatus>();
    const pending = order.fetch(() => poll.promise);

    vi.setSystemTime(new Date("2026-09-29T12:00:01Z"));
    order.wrote();
    poll.resolve(makePricingStatus({ authenticated: false }));

    expect(await pending).toBeNull();
  });

  it("still lands polls after the clock steps back past the last write", async () => {
    vi.useFakeTimers();
    // Signed in while the clock ran an hour fast, then NTP stepped it back.
    vi.setSystemTime(new Date("2026-09-29T13:00:00Z"));
    const order = createPricingStatusOrder();
    order.wrote();
    vi.setSystemTime(new Date("2026-09-29T12:00:00Z"));

    const upgraded = makePricingStatus({ authenticated: true });
    expect(await order.fetch(async () => upgraded)).toBe(upgraded);
  });

  it("lands the refresh after a plan change over an older in-flight poll", async () => {
    const order = createPricingStatusOrder();
    const poll = deferred<HeadroomPricingStatus>();
    const olderPoll = order.fetch(() => poll.promise);

    const newPlan = makePricingStatus({ authenticated: true });
    const refresh = order.fetch(async () => newPlan, true);
    expect(refresh).not.toBeNull();
    expect(await refresh).toBe(newPlan);

    // The poll read the account before the change committed.
    poll.resolve(makePricingStatus({ authenticated: false }));
    expect(await olderPoll).toBeNull();

    // Its slot is free again for the next scheduled poll.
    const next = makePricingStatus({ authenticated: true });
    expect(await order.fetch(async () => next)).toBe(next);
  });

  it("skips a poll while another is in flight", async () => {
    const order = createPricingStatusOrder();
    const poll = deferred<HeadroomPricingStatus>();
    const first = order.fetch(() => poll.promise);

    expect(order.fetch(async () => makePricingStatus())).toBeNull();
    poll.resolve(makePricingStatus());
    expect(await first).not.toBeNull();
  });
});

describe("withLastPaidAccount", () => {
  const paid = {
    email: "hello@example.com",
    trialStartedAt: null,
    trialEndsAt: null,
    trialActive: false,
    subscriptionActive: true,
    subscriptionTier: "pro" as const,
    inviteCode: null,
    acceptedInvitesCount: 0,
    inviteBonusPercent: 0,
  };
  const failedSync = makePricingStatus({
    authenticated: true,
    lastAccountEmail: paid.email,
    accountSyncError: "Headroom account connected, but your plan details are unavailable right now.",
  });

  beforeEach(() => {
    localStorage.clear();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("shows the last paid plan when a sync fails", () => {
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    expect(withLastPaidAccount(failedSync).account).toEqual(paid);
    expect(withLastPaidAccount(failedSync).accountSyncError).toBe(failedSync.accountSyncError);
  });

  it("still names the failed sync over the plan it keeps on screen", () => {
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    const blocked = withLastPaidAccount({
      ...failedSync,
      accountSyncError: "Could not sync your account: a proxy or firewall on this network answered instead of Headroom's server (status 403).",
    });
    expect(blocked.account).toEqual(paid);
    expect(accountSyncNote(blocked)).toContain("proxy or firewall");
    expect(accountSyncNote(makePricingStatus({ authenticated: true, account: paid }))).toBeNull();
    expect(accountSyncNote(makePricingStatus({ authenticated: true }))).toContain("Syncing");
    expect(accountSyncNote(makePricingStatus({ authenticated: false, accountSyncError: "x" }))).toBeNull();
  });

  it("only restores a paid plan for the account named by the failed sync", () => {
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    expect(withLastPaidAccount({ ...failedSync, lastAccountEmail: "other@example.com" }).account).toBeNull();
    expect(withLastPaidAccount({ ...failedSync, lastAccountEmail: null }).account).toBeNull();
    expect(withLastPaidAccount({ ...failedSync, lastAccountEmail: " HELLO@example.com " }).account).toEqual(paid);
  });

  it("stops showing a cached paid plan after its reported end date", () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-08T11:00:00Z"));
    const endingPlan = { ...paid, subscriptionEndsAt: "2026-12-08T12:00:00Z" };
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: endingPlan }));
    expect(withLastPaidAccount(failedSync).account).toEqual(endingPlan);

    vi.setSystemTime(new Date(endingPlan.subscriptionEndsAt));
    expect(withLastPaidAccount(failedSync).account).toBeNull();
  });

  it("forgets the plan once it lapses or the user signs out", () => {
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    withLastPaidAccount(
      makePricingStatus({ authenticated: true, account: { ...paid, subscriptionActive: false } })
    );
    expect(withLastPaidAccount(failedSync).account).toBeNull();

    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    withLastPaidAccount(makePricingStatus({ authenticated: false }));
    expect(withLastPaidAccount(failedSync).account).toBeNull();
  });

  it("leaves a still-syncing status alone", () => {
    withLastPaidAccount(makePricingStatus({ authenticated: true, account: paid }));
    const syncing = makePricingStatus({ authenticated: true });
    expect(withLastPaidAccount(syncing)).toBe(syncing);
  });
});
