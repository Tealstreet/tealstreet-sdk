/**
 * Remote signing, hosted by whatever owns the exchange-server WebSocket.
 *
 * Main already keeps a NON-STARTED exchange per account and signs with it;
 * `.start()` only happens in the container (server mode) or the equivalent
 * web worker (non-server mode). This builds the same thing, with the same
 * `createExchange` main uses, from the options the host is sent at init — and
 * answers `sign-req` with the exchange's own `signHttpRequest`.
 *
 * Nothing about signing is reimplemented. `signHttpRequest` dispatches a real
 * axios request with a capturing adapter so the venue's own interceptor
 * produces the signature, and that stays true here — which is what stops the
 * two paths ever drifting. What changes is only the thread: measured 107ms
 * average and 746ms worst on main, 2ms off it, because every promise hop inside
 * that call was queueing behind the trade UI rendering.
 *
 * HOST-NEUTRAL ON PURPOSE. No `self`, `window`, `postMessage` or any
 * Worker/WebView global: the host is a dedicated Worker on web and a WebView on
 * React Native, and only the caller knows which. Keep it that way.
 */
import type { ExchangeName, ExchangeOptions, RemoteSignerRequest } from '@tealstreet/safe-cex/src/types';

import { createExchange } from '@tealstreet/safe-cex/src';
import { virtualClock } from '@tealstreet/safe-cex/src/utils/virtualClock';

/**
 * A sign request, recognised without parsing.
 *
 * Every frame the container emits is `JSON.stringify({t, d})`, so `t` is always
 * the first key and 15 characters settle it — no allocation, no `slice`, no
 * full-string scan. A false negative (the frame shape changes) degrades to the
 * pre-existing path: the request goes to the client and is signed there, slower
 * but correct. A false positive is impossible with a match this specific.
 */
export const SIGN_REQ_PREFIX = '{"t":"sign-req"';

export const isSignRequestFrame = (data: string): boolean => data.startsWith(SIGN_REQ_PREFIX);

/** Last clock pushed by main, plus when it landed, so the offset can be
 * re-derived after anything zeroes it. */
let lastSyncedServerTimeMs: number | null = null;
let lastSyncedAtMs = 0;

/**
 * Record the main thread's already-synced server time.
 *
 * `virtualClock.syncClientServerTimeInner` bails on
 * `typeof window === 'undefined'` — true in a dedicated worker — so its offset
 * would stay 0 and every HMAC timestamp would carry however wrong the user's
 * clock is. A WebView has a real `window`, so `virtualClock` self-syncs there
 * and this is simply never called.
 */
export function setSyncedClock(timeMs: number): void {
  lastSyncedServerTimeMs = timeMs;
  lastSyncedAtMs = Date.now();
  virtualClock.syncFromServerTime(timeMs);
}

/**
 * Re-derive the offset from the last push, right before it is used.
 *
 * `createExchange` calls `virtualClock.start()`, and its no-window branch —
 * always taken in a dedicated worker — sets `offsetMs = 0`, then
 * `scheduleNextSync` does it again on an interval. So a one-time push, whether
 * before or after construction, is wiped. Doing it at the point of use is the
 * only version that cannot be raced by that schedule, and it is arithmetic on
 * two numbers.
 */
function reapplySyncedClock(): void {
  if (lastSyncedServerTimeMs === null) return;
  virtualClock.syncFromServerTime(lastSyncedServerTimeMs + (Date.now() - lastSyncedAtMs));
}

export type SigningEngine = {
  signHttpRequest: (request: RemoteSignerRequest) => Promise<unknown>;
  signWsAuth: (request: RemoteSignerRequest) => Promise<unknown>;
};
type SigningExchange = Promise<SigningEngine>;

const signingExchanges = new Map<string, SigningExchange>();
const signingOptions = new Map<string, { exchangeName: string; options: Record<string, unknown> }>();

function signingExchangeFor(accountName: string): SigningExchange | undefined {
  let ex = signingExchanges.get(accountName);
  if (!ex) {
    const cfg = signingOptions.get(accountName);
    if (!cfg) return undefined;
    // A rejected promise must not be cached: a chunk-load failure or a
    // transient constructor throw would poison this account until a full
    // reload, and there is no fallback path to carry it.
    ex = Promise.resolve(
      createExchange(cfg.exchangeName as ExchangeName, cfg.options as ExchangeOptions),
    );
    ex.catch(() => signingExchanges.delete(accountName));
    signingExchanges.set(accountName, ex);
  }
  return ex;
}

/**
 * Register (or re-register) an account's signing credentials.
 *
 * Drops any cached exchange UNCONDITIONALLY. `init` runs again on an account
 * edit, and a cached instance would keep signing with the rotated-away key
 * indefinitely — silently, since a stale signature is rejected venue-side
 * rather than here. Gating the drop on the NEW options having credentials would
 * strand both the old exchange and the old secret whenever an account drops its
 * keys.
 *
 * `admit` is the host's own admission rule: it runs after the old state is gone
 * and refuses the account by throwing.
 */
export function registerSigningAccount(
  accountName: string,
  exchangeName: string,
  options: Record<string, unknown>,
  admit?: (exchangeName: string, options: Record<string, unknown>) => void,
): void {
  forgetSigningAccount(accountName);
  admit?.(exchangeName, options);
  if (options.key && options.secret) {
    signingOptions.set(accountName, { exchangeName, options });
  }
}

/** Sign with an exchange the caller already runs, so one engine issues every nonce for the account. */
export function registerSigningExchange(accountName: string, exchange: SigningEngine): void {
  forgetSigningAccount(accountName);
  signingExchanges.set(accountName, Promise.resolve(exchange));
}

/**
 * Drop an account's signing state. Both maps hold a live exchange and the
 * account's SECRET, and the host outlives any single account — on web the
 * "worker" handed to the controller is a MessagePort whose `terminate?.()` is a
 * no-op — so nothing else would ever drop them.
 */
export function forgetSigningAccount(accountName: string): void {
  signingOptions.delete(accountName);
  signingExchanges.delete(accountName);
}

/** Keep a removed account's signer, now under `instanceId`: the same name may be added again. */
export function keepSignerForStop(accountName: string, instanceId: string): void {
  const exchange = signingExchanges.get(accountName);
  const options = signingOptions.get(accountName);
  forgetSigningAccount(accountName);
  if (exchange) signingExchanges.set(instanceId, exchange);
  if (options) signingOptions.set(instanceId, options);
}

/**
 * Build (if needed) and cache the account's signing exchange, reporting whether
 * this host can sign for it.
 *
 * Called before the caller's own `type === 'http'` check, deliberately: a
 * WS-auth `sign-req` arriving first then warms the exchange that the next HTTP
 * request needs, which is the behaviour that was measured.
 */
export function warmSigningExchange(accountName: string): boolean {
  return signingExchangeFor(accountName) !== undefined;
}

/** sign-req id -> when the host received it. Bounded by deleting on reply,
 * plus a cap so a request that is never answered cannot leak entries forever. */
const signReqReceivedAt = new Map<string, number>();
const SIGN_TIMING_CAP = 500;

/** Stamp a sign request's arrival. Call unconditionally, on arrival: the
 * timings are read by both the in-host path and the main-thread port path. */
export function noteSignRequestReceived(id: string | undefined): void {
  if (!id) return;
  if (signReqReceivedAt.size >= SIGN_TIMING_CAP) {
    // Insertion-ordered, so the first key is the oldest stamp.
    const oldest = signReqReceivedAt.keys().next();
    if (!oldest.done) signReqReceivedAt.delete(oldest.value);
  }
  signReqReceivedAt.set(id, Date.now());
}

/** Read and drop a sign request's arrival stamp. `undefined` means the caller
 * should omit the timing sidecar entirely. */
export function takeSignRequestReceivedAt(id: string | undefined): number | undefined {
  if (!id) return undefined;
  const receivedAt = signReqReceivedAt.get(id);
  signReqReceivedAt.delete(id);
  return receivedAt;
}

export type SignTiming = { workerMs?: number; portMs?: number; signMs?: number };
export type SignResult = { response: unknown; timing: SignTiming };

/**
 * Sign one request with the account's cached exchange.
 *
 * Rejects when the account has no credentials registered or the venue's own
 * signing throws. There is deliberately NO fallback to the main thread: it
 * would only ever cover "host healthy enough to forward, but signing threw" —
 * and the host owns the WebSocket the request arrived on, so a host sick enough
 * to matter has no `sign-req` to route anywhere. Routing around it would hide a
 * real bug behind the latency this exists to remove. Failing is already
 * handled: the container's `WebSocketRemoteSigner` counts an errored `sign-res`
 * and escalates to `onFatalFailure` after MAX_CONSECUTIVE_FAILURES.
 */
export async function signRequest(accountName: string, request: { id?: string; type?: string }): Promise<SignResult> {
  const startedAt = Date.now();
  const receivedAt = signReqReceivedAt.get(request.id ?? '');
  try {
    const exchange = signingExchangeFor(accountName);
    if (!exchange) throw new Error(`No signing credentials for ${accountName}`);
    const ex = await exchange;
    reapplySyncedClock();
    // Forward the entire ws-auth request unchanged, including formats added by
    // newer SDKs (including txflow-address/txflow-agent and kraken-sha512).
    // The device SDK owns format support and errors; never downgrade to another format.
    const response = request.type === 'ws-auth'
        ? await ex.signWsAuth(request as RemoteSignerRequest)
        : await ex.signHttpRequest(request as RemoteSignerRequest);
    return {
      response,
      timing: {
        workerMs: receivedAt === undefined ? undefined : Date.now() - receivedAt,
        portMs: 0,
        signMs: Date.now() - startedAt,
      },
    };
  } finally {
    if (request.id) signReqReceivedAt.delete(request.id);
  }
}
