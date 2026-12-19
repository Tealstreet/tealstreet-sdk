// One Auto SL maintainer per venue account across the user's devices (TEAL-648, TEAL-751): the CLI contends for the
// news-gateway lease the browsers and phones hold (`llt/news-gateway/src/maintainer_lease.rs`), with the web's lease
// key so they share it. Stricter than the web client on purpose: there is no fallback. Only a live grant writes;
// standby, no answer, a closed socket or a lease error all stand down, so the CLI never places a second stop.

import { createHash, randomUUID } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';

import type { ExchangeAccountConfig } from '@tealstreet/cli-core';
import { getStoragePath, isRecord } from '../storage-context';
import type { GatewayFrame, GatewaySocket } from './gateway';

/** Holders renew this often; the gateway lets a lease lapse 8 s after the last claim. */
export const LEASE_HEARTBEAT_MS = 2_000;
/** A grant is trusted locally this long short of the expiry the gateway named. */
export const LEASE_SAFETY_MS = 1_000;
/** Another device's lease running out before the next beat is claimed this long after it lapses. */
const EXPIRY_MARGIN_MS = 50;
/** An answer older than this says nothing about who holds the lease now. */
export const GATEWAY_SILENCE_MS = 10_000;
/** No frame from the account's private stream for this long: this process is not maintaining it. */
export const FRAME_STALE_MS = 10_000;
/** Nothing ran for this long past a beat: the machine slept, and what was known is stale. */
const WAKE_GAP_MS = 3_000;
const MAX_PENDING_CLAIMS = 32;

/**
 * - `holder`: this process holds an unexpired grant; it maintains.
 * - `standby`: another device holds it; this one never writes.
 * - `pending`: no current answer (starting, a lapsed or lost grant, socket down, stale frames); never writes.
 */
export type LeaseStanding = 'holder' | 'standby' | 'pending';

export interface LeaseEvents {
  readonly onGranted: () => void;
  readonly onLost: () => void;
}

export interface PrivateSocketHealth {
  readonly privateHealthy?: boolean;
  readonly privateInitialized?: boolean;
  readonly privateCloseStreak?: number;
}

/** Web `privateStreamLive` (`autoStopMaintainerLease.ts`): only a frame proving the private stream is up renews. */
export const privateStreamLive = (health: PrivateSocketHealth | undefined, seenInitialized: boolean): boolean => {
  if (!health) return true;
  if (health.privateInitialized === true) return health.privateHealthy === true;
  if ((health.privateCloseStreak ?? 0) > 0) return false;
  return !seenInitialized;
};

/**
 * The account's lease key, byte for byte the web's `autoStopLeaseKey`: the venue account, the same on every device
 * holding its key. Never the label, never a secret (only a hash of the public key id leaves the device).
 */
export const autoStopLeaseKey = (
  account: Pick<ExchangeAccountConfig, 'exchange' | 'apiKey'> & Partial<ExchangeAccountConfig>,
): string | undefined => {
  if (!account.apiKey) return undefined;
  const identity = [
    account.exchange,
    Boolean(account.testnet),
    account.apiKey,
    account.applicationId ?? null,
    account.apiKeyIndex ?? null,
    account.vault ?? null,
    account.subaccount ?? null,
    account.orderlyExchangeId ?? null,
    account.paradexAddress ?? null,
    account.grvtTradingAccountId ?? null,
    account.bybitSiteId ?? null,
    Boolean(account.hyrotraderDemo),
  ];
  return `asl:${createHash('sha256')
    .update(JSON.stringify(['tealstreet-auto-stop-lease', identity]))
    .digest('hex')
    .slice(0, 40)}`;
};

const DEVICE_FILE = 'auto-stop-device.json';

/** One id per CLI install and user, kept across restarts so a restarted REPL renews its own lease. */
export const autoStopDeviceId = (): string => {
  const path = getStoragePath(DEVICE_FILE);
  try {
    if (existsSync(path)) {
      const raw: unknown = JSON.parse(readFileSync(path, 'utf-8'));
      if (isRecord(raw) && typeof raw.deviceId === 'string' && /^[\x21-\x7e]{1,128}$/.test(raw.deviceId))
        return raw.deviceId;
    }
  } catch {
    // unreadable: replaced below
  }
  const deviceId = `cli-${randomUUID()}`;
  writeFileSync(path, JSON.stringify({ deviceId }, null, 2), { mode: 0o600 });
  return deviceId;
};

interface Contender {
  account: string;
  readonly leaseKey: string;
  events: LeaseEvents;
  /** Local time the grant stops being trusted; 0 when not holding. */
  grantedUntil: number;
  lastClaimAt: number;
  lastAnswerAt: number;
  lastBeatAt: number;
  /** Last time this process ran for the contender at all: a beat or a frame. */
  lastAliveAt: number;
  lastFrameAt: number;
  /** It stopped renewing because its frames went stale, and released once. */
  stale: boolean;
  /** The host cannot write for it now (settings not current); it released once and claims nothing. */
  paused: boolean;
  /** The device the gateway last named, `null` for nobody, `undefined` before any answer. */
  holder: string | null | undefined;
  heartbeat?: ReturnType<typeof setTimeout>;
  reported: LeaseStanding;
}

export interface AutoStopLeasesEnv {
  readonly gateway: Pick<GatewaySocket, 'send' | 'subscribeFrames' | 'subscribeStatus' | 'status'>;
  readonly deviceId: () => string;
  readonly now?: () => number;
}

export interface AutoStopLeases {
  /** Contend for `account`'s lease (Auto SL is on for it here). */
  contend(account: string, leaseKey: string, events: LeaseEvents): void;
  /** Stop contending; `release` tells the gateway so another device takes over at once. */
  leave(account: string, release: boolean): void;
  /** Every contender leaves and releases (REPL exit, logout). */
  leaveAll(): void;
  standing(account: string): LeaseStanding;
  /**
   * One of the account's store frames arrived; `health` is the store's `socketHealth`. True when it proves the
   * private stream live (`privateStreamLive`): only such a frame renews.
   */
  noteFrame(account: string, health?: PrivateSocketHealth): boolean;
  /**
   * The host cannot write for the account for a reason other than the lease: release once and stop claiming, so a
   * device that can write takes over. `resume` claims again at once.
   */
  pause(account: string): void;
  resume(account: string): void;
  /** The same lease passes to another account name (two saved accounts on one venue account): no release, no gap. */
  rename(from: string, to: string): void;
  contending(): string[];
  leaseKeyOf(account: string): string | undefined;
  dispose(): void;
}

export const createAutoStopLeases = (env: AutoStopLeasesEnv): AutoStopLeases => {
  const now = env.now ?? Date.now;
  const contenders = new Map<string, Contender>();
  const privateSeen = new Map<string, string>();
  const pendingClaims = new Map<string, number[]>();
  let disabled = false;

  const unknown = (contender: Contender) => {
    contender.grantedUntil = 0;
    contender.holder = undefined;
  };

  const slept = (contender: Contender, at: number) => at - contender.lastAliveAt > LEASE_HEARTBEAT_MS + WAKE_GAP_MS;

  const standingOf = (contender: Contender): LeaseStanding => {
    const at = now();
    if (disabled || contender.stale || contender.paused || slept(contender, at)) return 'pending';
    const me = env.deviceId();
    if (contender.holder === me) {
      if (contender.grantedUntil > at && env.gateway.status() === 'authed') return 'holder';
      if (contender.grantedUntil <= at) unknown(contender);
      return 'pending';
    }
    if (typeof contender.holder === 'string' && at - contender.lastAnswerAt < GATEWAY_SILENCE_MS) return 'standby';
    return 'pending';
  };

  const report = (contender: Contender) => {
    const next = standingOf(contender);
    const previous = contender.reported;
    if (next === previous) return;
    contender.reported = next;
    if (next === 'holder') contender.events.onGranted();
    else if (previous === 'holder') contender.events.onLost();
  };

  const claim = (contender: Contender) => {
    const sent = env.gateway.send({
      type: 'lease.claim',
      account: contender.leaseKey,
      device: env.deviceId(),
      visible: false,
    });
    if (!sent) return;
    const at = now();
    contender.lastClaimAt = at;
    const queue = pendingClaims.get(contender.leaseKey) ?? [];
    if (queue.length < MAX_PENDING_CLAIMS) queue.push(at);
    pendingClaims.set(contender.leaseKey, queue);
  };

  /** The oldest unanswered claim's send time: the gateway answers one socket's claims in order. */
  const answeredClaimAt = (key: string, at: number): number | undefined => {
    const queue = pendingClaims.get(key);
    while (queue && queue.length > 1 && at - queue[0] > GATEWAY_SILENCE_MS) queue.shift();
    return queue?.shift();
  };

  const release = (contender: Contender) =>
    env.gateway.send({ type: 'lease.release', account: contender.leaseKey, device: env.deviceId() });

  const current = (contender: Contender) => contenders.get(contender.account) === contender;

  const nextBeat = (contender: Contender, delay: number) => {
    clearTimeout(contender.heartbeat);
    const timer = setTimeout(() => {
      if (current(contender)) beat(contender);
    }, delay);
    (timer as { unref?: () => void }).unref?.();
    contender.heartbeat = timer;
  };

  const wake = (contender: Contender, at: number) => {
    if (slept(contender, at)) {
      unknown(contender);
      contender.lastFrameAt = Math.max(contender.lastFrameAt, at);
    }
    contender.lastAliveAt = at;
  };

  const beat = (contender: Contender) => {
    const at = now();
    wake(contender, at);
    contender.lastBeatAt = at;
    if (contender.paused) {
      // released when paused; claims again on `resume`
    } else if (at - contender.lastFrameAt < FRAME_STALE_MS) claim(contender);
    else if (!contender.stale) {
      // this process sees none of the account's private frames: hand the lease to a device that does
      contender.stale = true;
      if (contender.holder === env.deviceId()) release(contender);
      unknown(contender);
    }
    report(contender);
    nextBeat(contender, LEASE_HEARTBEAT_MS);
  };

  const onFrame = (frame: GatewayFrame) => {
    if (frame.type === 'lease.resync') {
      for (const contender of contenders.values()) {
        unknown(contender);
        beat(contender);
      }
      return;
    }
    if (frame.type === 'lease.error') {
      if (frame.code === 'disabled') disabled = true;
      for (const contender of contenders.values()) report(contender);
      return;
    }
    if (frame.type !== 'lease.state' || typeof frame.account !== 'string') return;
    const holder = typeof frame.holder === 'string' ? frame.holder : null;
    const at = now();
    const claimSentAt = typeof frame.expiresInMs === 'number' ? answeredClaimAt(frame.account, at) : undefined;
    for (const contender of [...contenders.values()]) {
      if (contender.leaseKey !== frame.account) continue;
      if (holder !== null) contender.lastAnswerAt = at;
      contender.holder = holder;
      if (holder !== env.deviceId()) contender.grantedUntil = 0;
      else if (typeof frame.expiresInMs === 'number')
        // counted from when the answered claim left: the gateway's clock started no earlier
        contender.grantedUntil = (claimSentAt ?? contender.lastClaimAt) + frame.expiresInMs - LEASE_SAFETY_MS;
      report(contender);
      if (holder === null) beat(contender);
      else if (
        holder !== env.deviceId() &&
        typeof frame.expiresInMs === 'number' &&
        frame.expiresInMs < LEASE_HEARTBEAT_MS
      )
        nextBeat(contender, Math.max(frame.expiresInMs, 0) + EXPIRY_MARGIN_MS);
    }
  };

  const onStatus = () => {
    // claims sent on a socket that closed are never answered
    pendingClaims.clear();
    if (env.gateway.status() === 'authed') {
      disabled = false;
      for (const contender of contenders.values()) beat(contender);
      return;
    }
    for (const contender of contenders.values()) {
      unknown(contender);
      report(contender);
    }
  };

  const offFrames = env.gateway.subscribeFrames('lease.', onFrame);
  const offStatus = env.gateway.subscribeStatus(onStatus);

  const leave = (account: string, sendRelease: boolean) => {
    const contender = contenders.get(account);
    if (!contender) return;
    contenders.delete(account);
    clearTimeout(contender.heartbeat);
    // even when this process lost track of it: the gateway releases only the device that holds it
    if (sendRelease) release(contender);
    if (contender.reported === 'holder') contender.events.onLost();
    if (contenders.size === 0) pendingClaims.clear();
  };

  return {
    contend: (account, leaseKey, events) => {
      const existing = contenders.get(account);
      if (existing?.leaseKey === leaseKey) {
        existing.events = events;
        return;
      }
      if (existing) leave(account, true);
      const at = now();
      const contender: Contender = {
        account,
        leaseKey,
        events,
        grantedUntil: 0,
        lastClaimAt: 0,
        lastAnswerAt: 0,
        lastBeatAt: at,
        lastAliveAt: at,
        lastFrameAt: at,
        stale: false,
        paused: false,
        holder: undefined,
        reported: 'pending',
      };
      contenders.set(account, contender);
      beat(contender);
    },
    leave,
    leaveAll: () => {
      for (const account of [...contenders.keys()]) leave(account, true);
    },
    standing: (account) => {
      const contender = contenders.get(account);
      if (!contender) return 'pending';
      report(contender);
      return contender.reported;
    },
    noteFrame: (account, health) => {
      const contender = contenders.get(account);
      const scope = contender?.leaseKey ?? '';
      const seen = privateSeen.get(account) === scope;
      if (health?.privateInitialized === true) privateSeen.set(account, scope);
      const live = privateStreamLive(health, seen);
      if (!contender || !live) return live;
      const at = now();
      wake(contender, at);
      contender.lastFrameAt = at;
      if (!contender.stale) {
        if (at - contender.lastBeatAt >= LEASE_HEARTBEAT_MS) beat(contender);
        return true;
      }
      // it maintains again: claim now, and know nothing until the gateway answers
      contender.stale = false;
      unknown(contender);
      beat(contender);
      return true;
    },
    pause: (account) => {
      const contender = contenders.get(account);
      if (!contender || contender.paused) return;
      contender.paused = true;
      if (contender.holder === env.deviceId()) release(contender);
      unknown(contender);
      report(contender);
    },
    resume: (account) => {
      const contender = contenders.get(account);
      if (!contender?.paused) return;
      contender.paused = false;
      unknown(contender);
      beat(contender);
    },
    rename: (from, to) => {
      const contender = contenders.get(from);
      if (!contender || from === to) return;
      contenders.delete(from);
      contender.account = to;
      contenders.set(to, contender);
      const seen = privateSeen.get(from);
      if (seen !== undefined) privateSeen.set(to, seen);
    },
    contending: () => [...contenders.keys()],
    leaseKeyOf: (account) => contenders.get(account)?.leaseKey,
    dispose: () => {
      for (const contender of contenders.values()) clearTimeout(contender.heartbeat);
      contenders.clear();
      pendingClaims.clear();
      offFrames();
      offStatus();
    },
  };
};
