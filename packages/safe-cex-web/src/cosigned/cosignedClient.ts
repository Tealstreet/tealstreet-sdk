/**
 * A COSIGNED client for one page: the hosted server runs each account's streams and algos,
 * and this page keeps the secret, answers the server's signing requests and sends manual
 * orders itself. Order calls go through the returned exchange, whose store the server feeds.
 */
import type { BaseExchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { ExchangeName, ExchangeOptions } from '@tealstreet/safe-cex/src/types';
import type { ConnectionProblem } from './accessTokens';
import type { HostSignRefusalReport } from './signRefusal';

import { ReconnectingWebSocket } from '@tealstreet/reconnecting-websocket/src/ReconnectingWebsocket';
import { createExchange } from '@tealstreet/safe-cex/src';

import { isFlowstackToken, isPastExpiry, TokenRefusedError } from './accessTokens';
import { frameFedReady, ingestSourceFrame, setAccountDataSource } from './frameFed';
import {
  acceptFrameAccountSnapshot,
  configureFrameClient,
  forgetFrameAccount,
  processFrame,
  registerFrameAccount,
  requestFrameAccountSnapshot,
  resetAllFrameState,
} from './hostedFrameClient';
import { buildHostedInitPayload } from './hostedInitPayload';
import {
  answerEcho,
  appendQueryParam,
  DRAINING_CLOSE_CODE,
  notSentReply,
  PING_INTERVAL_MS,
  PONG_FRAME_PREFIX,
  PONG_TIMEOUT_MS,
  readSessionFrame,
  SESSION_FRAME_PREFIX,
  TOKEN_REFUSED_CLOSE_CODE,
  withResumeParams,
} from './hostedProtocol';
import { refusesCosignedInit } from './hostedVenues';
import { checkHyperliquidKey } from './hyperliquidKeyCheck';
import { hyperliquidSignerAddress } from './hyperliquidSigner';
import { respondToJoinProof } from './joinProofTransport';
import { createOrderRoute } from './orderRoute';
import { createOwedRemovals } from './owedRemovals';
import { createPulse } from './pulse';
import { forgetSigningAccount, isSignRequestFrame, keepSignerForStop, registerSigningExchange } from './signingHost';
import { algosRunning, createSentAlgoStarts, createSigningStops, type AlgoStopReport } from './signingStops';
import { createSignRequestResponder, type SignResponderAccount } from './signRequestResponder';

/** Engine events the server acts on. Order calls are not among them: the page sends those itself. */
const FORWARDED_OPS = [
  'callMethod',
  'updatePositions',
  'chaser:start',
  'chaser:terminate',
  'chaser:amend',
  'twap:start',
  'twap:resume',
  'twap:pause',
  'twap:stop',
  'twap:amend',
] as const;

/** Server events whose `data` is the emitted value itself. */
const VALUE_EVENTS: ReadonlySet<unknown> = new Set(['callMethod:done', 'updatePositions:done']);
/** Server events whose `data` is an argument list. */
const LIST_EVENTS: ReadonlySet<unknown> = new Set([
  'error',
  'warning',
  'log',
  'fill',
  'chaser:amended',
  'chaser:complete',
  'twap:complete',
]);

/** An account the server still does not list this long after its init is sent again. */
const REINIT_AFTER_MS = 30_000;

/** What became of the algos of an account that was removed while they ran. */
export interface RemovedAlgosReport extends AlgoStopReport {
  accountName: string;
  exchangeName: ExchangeName;
}

export interface CosignedClientOptions {
  /** The hosted account socket, e.g. `wss://host/account`. */
  url: string;
  /**
   * A current access token for that server; asked for on every connection attempt, and for a
   * Flowstack session also when the order route signs in or renews. An error it throws counts as
   * temporary, except a `TokenRefusedError`.
   */
  getToken: () => string | Promise<string>;
  /**
   * On every connect and drop, and whenever the reason it can't connect changes. A drop has no
   * `problem` until a new attempt fails.
   */
  onConnection?: (connected: boolean, problem?: ConnectionProblem) => void;
  /** A signing request this page refused, or one that is running slowly. */
  onSignIssue?: (report: HostSignRefusalReport) => void;
  /**
   * Whether orders can get through, each time `orderRouteOpen` changes: true once their connection is
   * open and signed in, false when it is lost, refused or cannot open, and when the client is closed.
   * Never called for a session whose orders go straight to the exchange.
   */
  onOrderRoute?: (open: boolean) => void;
  /**
   * Once per account removed while an algo ran for it, within 15 s. Tell the user about every
   * order in `open`: it may still rest on the exchange.
   */
  onRemovedAlgos?: (report: RemovedAlgosReport) => void;
}

export interface CosignedAccountOptions {
  accountName: string;
  exchangeName: ExchangeName;
  /** The account's safe-cex options. `secret` stays in this page. */
  options: ExchangeOptions;
  /** Every change of the account's `current`, including to false when the account is removed. */
  onCurrent?: (current: boolean) => void;
}

export interface CosignedAccount {
  exchange: BaseExchange;
  /**
   * Resolves with the server's first snapshot; rejects if the server refuses the account, or with a
   * `TokenRefusedError` if the access token is refused first. A later drop never changes it.
   */
  ready: Promise<void>;
  /**
   * Whether `exchange.store` holds the account's positions and orders as read on this connection.
   * False from the moment the connection drops until both have been read again, and for good once the
   * account is removed. It can also be false while connected: before the first complete read, after a
   * missed or refused frame, or while the server reports positions incomplete or orders stale.
   */
  readonly current: boolean;
  /**
   * Set when Hyperliquid could not say whether the signing key is approved for the account: a
   * message to show. The key may be fine. A key it says is not approved fails `addAccount`.
   */
  keyUnchecked?: string;
  dispose(): void;
}

interface Entry extends SignResponderAccount {
  accountName: string;
  instanceId: string;
  initPayload: Record<string, unknown>;
  exchangeName: ExchangeName;
  exchange: BaseExchange;
  attached: boolean;
  /** The store's rows follow a snapshot of this connection, with nothing missed since. */
  baseline: boolean;
  current: boolean;
  /** The page has slept, and no snapshot has come since: the rows and prices are from before. */
  slept: boolean;
  onCurrent?: (current: boolean) => void;
  initSentAt: number;
  publishing: boolean;
  /** Why this page could not answer the latest init's join, in words for the user. */
  joinRefusal?: string;
  algoStarts: ReturnType<typeof createSentAlgoStarts>;
  resolve(): void;
  refuse(error: Error): void;
  dispose(): void;
}

const TOKEN_REFUSED = 'The exchange server refused the access token';
// A browser never learns why a WebSocket failed to open, so this names both causes.
const UNREACHABLE = "Can't connect to the exchange server: it is out of reach, or it did not accept the access token";

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

let pageHasClient = false;

/** Opens the socket. One client per page: frame and signing state are shared by account name. */
export function createCosignedClient({
  url,
  getToken,
  onConnection,
  onSignIssue,
  onRemovedAlgos,
  onOrderRoute,
}: CosignedClientOptions) {
  if (pageHasClient) throw new Error('This page already has a COSIGNED client; add the account to it');
  pageHasClient = true;

  const accounts = new Map<string, Entry>();
  const adding = new Set<string>();
  const stops = createSigningStops<Entry>();
  /** `close()` was called; the socket stays only while removed accounts' algos stop. */
  let closing = false;
  let closed = false;
  let connected = false;
  let generation = 0;
  let nextPortId = 0;
  let resumeId: string | null = null;
  let resumeProof: string | null = null;
  let lastInboundAt = 0;
  let tickTimer: ReturnType<typeof setTimeout> | undefined;
  const pulse = createPulse();
  /** How often the page has slept. */
  let sleeps = 0;
  let redialing = false;
  /** The token of the latest dial, and the last one known to be refused: that one is never dialed again. */
  let dialedToken = '';
  let refusedToken: string | undefined;
  /** The server spoke on this connection, so it had accepted the token. */
  let served = false;
  let problem: ConnectionProblem | undefined;

  const orders = createOrderRoute(
    getToken,
    () => isFlowstackToken(dialedToken),
    (open) => {
      try {
        onOrderRoute?.(open);
      } catch (error) {
        // The host's own handler failed; the connection must still finish what it was doing.
        console.error('[cosigned] onOrderRoute failed', error);
      }
    },
  );

  function reportProblem(reason: ConnectionProblem['reason'], message: string): void {
    if (closing) return;
    const known = problem?.reason === reason && problem.message === message;
    problem = { reason, message };
    // A `ready` that already resolved ignores this: the account keeps its state and waits.
    if (reason === 'tokenRefused') for (const entry of accounts.values()) entry.refuse(new TokenRefusedError(message));
    if (!known) onConnection?.(false, problem);
  }

  /** The socket retries with backoff when this throws. */
  async function nextUrl(): Promise<string> {
    let token: string;
    try {
      token = await getToken();
      if (!token) throw new Error('getToken returned no token');
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (error instanceof TokenRefusedError) reportProblem('tokenRefused', message);
      else reportProblem('unavailable', `Could not get an access token: ${message}`);
      throw error;
    }
    if (token === refusedToken) {
      reportProblem('tokenRefused', TOKEN_REFUSED);
      throw new TokenRefusedError(TOKEN_REFUSED);
    }
    dialedToken = token;
    return withResumeParams(appendQueryParam(url, 'proxyToken', token), resumeId);
  }

  const ws = new ReconnectingWebSocket(nextUrl, undefined, {
    minReconnectionDelay: 1000 + Math.random() * 2000,
    maxReconnectionDelay: 10_000,
    connectionTimeout: 10_000,
    // Every open re-sends what the session needs, and a command must never reach a later connection.
    maxEnqueuedMessages: 0,
  });
  const isOpen = () => !closed && ws.readyState === ws.OPEN;
  const send = (message: object): boolean => {
    if (!isOpen()) return false;
    ws.send(JSON.stringify(message));
    return true;
  };
  const removals = createOwedRemovals(send);

  const responder = createSignRequestResponder<Entry>({
    accounts,
    stopping: stops.signing,
    isPage: true,
    generation: () => generation,
    isOpen,
    send,
    removalOwed: removals.has,
    report: (report) => onSignIssue?.(report),
    forward(portId, payload) {
      const entry = [...accounts.values()].find((candidate) => candidate.portId === portId);
      if (!entry) return;
      const { instanceId } = entry;
      // `isPage` leaves only admission proofs to hand on; anything else is refused, never left waiting.
      if (payload.op !== 'join_proof_request') {
        const id = isRecord(payload.data) ? payload.data.id : undefined;
        const data = { id, error: 'This page cannot sign this kind of request', reason: 'unsupported_type' };
        responder.acceptReply(portId, { instanceId, data, signRoute: payload.signRoute });
        return;
      }
      const token = payload.joinProofToken as number;
      void respondToJoinProof(
        payload.data as string,
        { accountName: entry.accountName, exchangeName: entry.exchangeName, instanceId },
        entry.exchange,
        () => accounts.get(entry.accountName) === entry,
        (response) => responder.acceptJoinProof(portId, token, instanceId, response),
        (message) => {
          entry.joinRefusal = message;
        },
      );
    },
  });

  configureFrameClient({
    requestSnapshot(accountName) {
      const entry = accounts.get(accountName);
      if (!entry?.attached) return false;
      return send({ t: 'msg', d: { op: 'sendSnapshot', accountName, instanceId: entry.instanceId } });
    },
  });

  function sendInit(entry: Entry): void {
    entry.joinRefusal = undefined;
    if (send({ t: 'init', d: entry.initPayload })) entry.initSentAt = performance.now();
  }

  /** The store itself says whether positions and orders are complete; this adds only the connection. */
  function updateCurrent(entry: Entry): void {
    // Removed, perhaps by the page while this frame was applied: it stays false.
    if (accounts.get(entry.accountName) !== entry) return;
    const { loaded } = entry.exchange.store;
    setCurrent(
      entry,
      entry.baseline && loaded.positions && loaded.positionsComplete === true && loaded.orders && !loaded.ordersStale,
    );
  }

  function setCurrent(entry: Entry, current: boolean): void {
    if (current === entry.current) return;
    entry.current = current;
    try {
      entry.onCurrent?.(current);
    } catch (error) {
      // The host's own handler failed; the connection's other accounts must still be told.
      console.error(`[cosigned] onCurrent failed for ${entry.accountName}`, error);
    }
  }

  /** Nothing sent, signed or decoded on one connection carries over to another. */
  function connectionChanged(): void {
    generation++;
    responder.connectionChanged();
    stops.connectionLost();
    // A closing client's frame state already belongs to the next one.
    if (closing) return;
    resetAllFrameState();
    for (const entry of accounts.values()) {
      entry.admissionRevision++;
      entry.attached = false;
      entry.baseline = false;
      entry.exchange.store.invalidateOrdersReadProof();
      updateCurrent(entry);
    }
  }

  /**
   * Called whenever something of ours runs. After a sleep the socket can look open for a long time, so
   * it is replaced at once. True when it was.
   */
  function noticeSleep(): boolean {
    if (closed) return false;
    const slept = pulse.overdue();
    pulse.beat();
    if (!slept) return false;
    sleeps++;
    for (const entry of accounts.values()) entry.slept = true;
    // Said here: the browser may have closed the socket already, and `reconnect` then reports no close.
    if (connected) {
      connected = false;
      connectionChanged();
      if (!closing) onConnection?.(false);
    }
    // Losing the connection can finish a `close()` that waited for algos to stop.
    if (closed) return true;
    redialing = true;
    try {
      ws.reconnect();
    } finally {
      redialing = false;
    }
    orders.reconnect();
    return true;
  }

  /** What an order may be priced or sized from. It can be asked while a request goes out, so it only reads. */
  function accountData(entry: Entry): number | undefined {
    if (!pulse.overdue()) return entry.slept ? undefined : sleeps;
    queueMicrotask(noticeSleep);
    return undefined;
  }

  function scheduleTick(): void {
    clearTimeout(tickTimer);
    tickTimer = setTimeout(() => {
      if (!noticeSleep() && isOpen()) {
        const now = Date.now();
        // A clock set back must not hide a silence.
        lastInboundAt = Math.min(lastInboundAt, now);
        if (now - lastInboundAt > PONG_TIMEOUT_MS) ws.reconnect();
        else if (send({ t: 'ping', d: { accounts: [...accounts.keys()] } })) removals.pingSent();
      }
      if (!closed) scheduleTick();
    }, PING_INTERVAL_MS);
  }

  const page = globalThis.document as Document | undefined;
  const onVisibility = () => {
    if (page?.visibilityState === 'visible') noticeSleep();
  };
  page?.addEventListener('visibilitychange', onVisibility);
  scheduleTick();

  function ingestFrame(entry: Entry, data: ArrayBuffer, snapshot: boolean): void {
    entry.publishing = true;
    try {
      const applied = ingestSourceFrame(entry.exchange, data, snapshot);
      entry.baseline = applied && (snapshot || entry.baseline);
      if (!applied) return;
    } finally {
      entry.publishing = false;
    }
    entry.algoStarts.frameApplied();
    const { loaded } = entry.exchange.store;
    // Not `current`: a list the server can't complete must not keep a position from being closed.
    if (entry.baseline && loaded.tickers && loaded.positions && loaded.orders) entry.slept = false;
    if (!snapshot) return;
    acceptFrameAccountSnapshot(entry.accountName, data);
    removals.readmitted(entry.accountName);
    entry.attached = true;
    entry.resolve();
  }

  function deliver(entry: Entry, payload: Record<string, unknown>): void {
    const { exchange } = entry;
    const { op, data } = payload;
    if (op === 'frame' && data instanceof ArrayBuffer) {
      try {
        ingestFrame(entry, data, payload.snapshot === true);
      } finally {
        updateCurrent(entry);
      }
    } else if (op === 'frame:gap') {
      entry.baseline = false;
      exchange.store.invalidateOrdersReadProof();
      updateCurrent(entry);
    } else if (VALUE_EVENTS.has(op)) {
      exchange.emitter.emit(op as string, data);
    } else if (op === 'engine-event') {
      const [event] = Array.isArray(data) ? data : [data];
      if (event) exchange.emitter.emit('engine-event', event, 'source');
    } else if (LIST_EVENTS.has(op)) {
      const args: unknown[] = Array.isArray(data) ? [...data] : [data];
      const initRefused = op === 'error' && isRecord(args[1]) && args[1].initRefused === true ? args[1] : undefined;
      if (initRefused?.kind === 'unverified' && entry.joinRefusal) args[0] = entry.joinRefusal;
      exchange.emitter.emit(op as string, ...args);
      if (initRefused) entry.refuse(new Error(String(args[0])));
    }
  }

  ws.onopen = () => {
    const presentedProof = resumeProof;
    connectionChanged();
    connected = true;
    served = false;
    problem = undefined;
    orders.warmUp();
    lastInboundAt = Date.now();
    // Always the first frame of a resumed session.
    if (presentedProof) send({ t: 'resume', d: { resumeProof: presentedProof } });
    removals.connectionOpened(resumeId !== null);
    for (const entry of accounts.values()) sendInit(entry);
    scheduleTick();
    if (!closing) onConnection?.(true);
  };

  ws.onclose = (event) => {
    // A draining server released the session instead of parking it.
    if (event.code === DRAINING_CLOSE_CODE) {
      resumeId = null;
      resumeProof = null;
    }
    // `noticeSleep` has dealt with the old connection, and an attempt it cuts short did not fail.
    if (redialing) return;
    const dropped = connected;
    connected = false;
    if (dropped) connectionChanged();
    const refused = event.code === TOKEN_REFUSED_CLOSE_CODE || (!dropped && isPastExpiry(dialedToken));
    if (refused) refusedToken = dialedToken;
    // A token that worked until now has only run out: the next attempt asks for a fresh one.
    if (refused && !(dropped && served)) reportProblem('tokenRefused', TOKEN_REFUSED);
    else if (!dropped) reportProblem('unavailable', UNREACHABLE);
    else if (!closing) onConnection?.(false);
  };

  ws.onmessage = (event: MessageEvent) => {
    const raw: unknown = event.data;
    // What arrived before the sleep is delivered after it, and is old.
    if (closed || noticeSleep() || typeof raw !== 'string') return;
    served = true;
    // Every frame shows the socket is alive, echoes included.
    lastInboundAt = Date.now();
    if (answerEcho(raw, send)) return;
    if (raw.startsWith(SESSION_FRAME_PREFIX)) {
      const session = readSessionFrame(raw);
      if (session?.resumeId) resumeId = session.resumeId;
      if (session) ({ resumeProof } = session);
      return;
    }
    let frame: { t?: unknown; d?: unknown };
    try {
      frame = JSON.parse(raw);
    } catch {
      return;
    }
    const data = isRecord(frame.d) ? frame.d : undefined;
    if (isSignRequestFrame(raw)) {
      responder.receive(raw, data);
    } else if (raw.startsWith(PONG_FRAME_PREFIX)) {
      removals.pongReceived();
      if (!Array.isArray(data?.accounts)) return;
      const held = new Set<unknown>(data.accounts);
      for (const entry of accounts.values())
        if (!held.has(entry.accountName) && performance.now() - entry.initSentAt > REINIT_AFTER_MS) sendInit(entry);
    } else if (frame.t === 'msg' && data?.op === 'account:stopped') {
      stops.settle(data.instanceId, data.data);
    } else if (frame.t === 'msg' && data) {
      const entry = accounts.get(data.accountName as string);
      if (!entry) return;
      // Until its removal is read, an unstamped frame may belong to the registration this one replaced.
      if (data.instanceId !== entry.instanceId && (data.instanceId !== undefined || removals.has(entry.accountName)))
        return;
      for (const payload of processFrame(data, entry.accountName, entry.instanceId)) deliver(entry, payload);
    }
  };

  function forwardToServer(entry: Entry, op: string, data: unknown): void {
    const { accountName, instanceId, exchange } = entry;
    noticeSleep();
    if (entry.attached && send({ t: 'msg', d: { op, data, instanceId, accountName } })) {
      entry.algoStarts.noteSent(op, data, exchange.store);
      return;
    }
    const reason = 'Not connected to the exchange server; nothing was sent.';
    const reply = notSentReply(op, data, instanceId, reason);
    // The caller attaches its reply listener around this event.
    queueMicrotask(() => {
      if (reply) exchange.emitter.emit(reply.op, reply.data);
      else exchange.emitter.emit('error', `${op} was not run: ${reason}`, { forceToast: true, outcome: 'notSent' });
    });
  }

  async function addAccount({
    accountName,
    exchangeName,
    options,
    onCurrent,
  }: CosignedAccountOptions): Promise<CosignedAccount> {
    if (closing) throw new Error('The COSIGNED client is closed');
    // Asked before anything is sent: an init carries the API key and passphrase.
    if (refusesCosignedInit(exchangeName)) throw new Error(`${exchangeName} cannot run COSIGNED`);
    if (options.signingMode === 'delegated') throw new Error('A DELEGATED account does not sign in this page');
    if (!options.key || !options.secret) throw new Error('A COSIGNED account needs its key and secret in this page');
    // The server would join, and orders would go out, but it could not say whose balance and orders to send back.
    if (/^hyperliquid(spot)?$/.test(exchangeName) && !options.applicationId && !options.vault)
      throw new Error('A Hyperliquid account needs the wallet that holds its funds in `applicationId`');
    if (accounts.has(accountName) || adding.has(accountName)) throw new Error(`${accountName} is already added`);
    adding.add(accountName);
    let exchange: BaseExchange;
    let keyUnchecked: string | undefined;
    try {
      keyUnchecked = await checkHyperliquidKey(exchangeName, options);
      // `workerMirror`: the server owns the streams, so this engine is fed frames and never `start()`ed.
      exchange = await createExchange(exchangeName, { ...options, workerMirror: true, transport: orders.transport });
      // The page's engine must be able to sign before the server is asked to run the account.
      const canSign = await frameFedReady(exchange);
      if (closing || !canSign) {
        exchange.dispose();
        throw new Error(
          closing ? 'The COSIGNED client is closed' : `${exchangeName} could not start its signer in this page`,
        );
      }
    } finally {
      adding.delete(accountName);
    }

    const instanceId = crypto.randomUUID();
    const initOptions = {
      ...options,
      hyperliquidSignerAddress: hyperliquidSignerAddress(exchangeName, { ...options }),
    };
    let resolve!: () => void;
    let refuse!: (error: Error) => void;
    const ready = new Promise<void>((onReady, onRefused) => {
      resolve = onReady;
      refuse = onRefused;
    });
    // The refusal also reaches the exchange's `error` event, so an unread `ready` is not a crash.
    ready.catch(() => undefined);

    const listeners = FORWARDED_OPS.map((op) => [op, (data: unknown) => forwardToServer(entry, op, data)] as const);
    const onNeedsSnapshot = () => requestFrameAccountSnapshot(accountName, true, entry.publishing);
    const entry: Entry = {
      accountName,
      exchangeName,
      instanceId,
      portId: ++nextPortId,
      initPayload: { ...buildHostedInitPayload(accountName, exchangeName, initOptions), instanceId },
      admissionRevision: 0,
      joinProofOnPage: true,
      exchange,
      attached: false,
      baseline: false,
      current: false,
      slept: false,
      onCurrent,
      initSentAt: -Infinity,
      publishing: false,
      algoStarts: createSentAlgoStarts(),
      resolve,
      refuse,
      dispose() {
        if (accounts.get(accountName) !== entry) return;
        const running = algosRunning(exchange.store, entry.algoStarts.unconfirmed());
        const stopping = removals.remove(accountName, running.length > 0) && running.length > 0;
        accounts.delete(accountName);
        entry.stopNoticesRetired = true;
        const report = (algos: AlgoStopReport) => {
          try {
            onRemovedAlgos?.({ accountName, exchangeName, ...algos });
          } catch (error) {
            // The host's own handler failed; the removal must still finish and free the socket.
            console.error(`[cosigned] onRemovedAlgos failed for ${accountName}`, algos, error);
          }
        };
        const shutDown = () => {
          try {
            exchange.dispose();
          } catch (error) {
            // The signer is already dropped; the report and the close must still happen.
            console.error(`[cosigned] ${accountName} did not shut down cleanly`, error);
          }
        };
        if (stopping) {
          const account = { ...entry, stopNoticesRetired: false };
          keepSignerForStop(accountName, instanceId);
          const wipe = () => {
            forgetSigningAccount(instanceId);
            shutDown();
          };
          stops.begin({ account, instanceId, running }, wipe, report);
        } else {
          forgetSigningAccount(accountName);
        }
        forgetFrameAccount(accountName);
        for (const [op, listener] of listeners) exchange.off(op, listener);
        exchange.off('frameFed:needsSnapshot', onNeedsSnapshot);
        refuse(new Error(`${accountName} was closed`));
        setCurrent(entry, false);
        if (stopping) return;
        shutDown();
        // Offline: the server stops them once it hears of the removal, but nobody signs their cancels.
        if (running.length > 0) report({ outcome: 'unknown', open: running });
      },
    };
    for (const [op, listener] of listeners) exchange.on(op, listener);
    exchange.on('frameFed:needsSnapshot', onNeedsSnapshot);
    registerFrameAccount(accountName, exchangeName, undefined);
    registerSigningExchange(accountName, exchange);
    setAccountDataSource(exchange, () => accountData(entry));
    accounts.set(accountName, entry);
    if (problem?.reason === 'tokenRefused') refuse(new TokenRefusedError(problem.message));
    sendInit(entry);
    return {
      exchange,
      ready,
      get current() {
        return entry.current;
      },
      keyUnchecked,
      dispose: entry.dispose,
    };
  }

  return {
    addAccount,
    /**
     * Whether an order sent now would find its connection open and signed in. It informs only: an order
     * is tried either way. Undefined until the first attempt to connect ends, and for a session whose
     * orders go straight to the exchange.
     */
    get orderRouteOpen(): boolean | undefined {
      return orders.open;
    },
    /**
     * Stops every account's session on the server, then closes the socket: at once, or when the
     * algos of the accounts it removed have stopped.
     */
    close(): void {
      if (closing) return;
      closing = true;
      for (const entry of [...accounts.values()]) entry.dispose();
      orders.end();
      pageHasClient = false;
      stops.whenIdle(() => {
        closed = true;
        clearTimeout(tickTimer);
        page?.removeEventListener('visibilitychange', onVisibility);
        ws.close();
        orders.dispose();
      });
    },
  };
}

export type CosignedClient = ReturnType<typeof createCosignedClient>;
