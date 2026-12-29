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

import { isFlowstackToken, isPastExpiry, REFUSED_PAUSE_MS, TokenRefusedError } from './accessTokens';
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
import { createTokenRenewal } from './tokenRenewal';
import { createUnansweredCalls } from './unansweredCalls';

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

/** A server that refuses a token closes the new socket at once; one still open after this accepted it. */
const NEW_SOCKET_PROOF_MS = 2_000;
/** Commands wait at most this long for the old connection to confirm it has read the earlier ones. */
const OLD_SOCKET_READ_MS = 3_000;
/**
 * How long the server may take to answer the resume proof. It waits up to 12 s for the old connection to end
 * (`TAKEOVER_WAIT` in its `session.rs`); giving up sooner would cut off a change that is about to succeed.
 */
const TAKEOVER_MS = 15_000;
/** Once it has answered, the accounts' first snapshots may take at least this long. */
const FIRST_SNAPSHOT_MS = 5_000;
/** While the connection changes, an account that neither connection has fed for this long is not current. */
const UNFED_MS = 5_000;
/** A call to the server unanswered for this long no longer holds the change of connection back. */
const CALL_ANSWER_MS = 15_000;

/** What became of the algos of an account that was removed while they ran. */
export interface RemovedAlgosReport extends AlgoStopReport {
  accountName: string;
  exchangeName: ExchangeName;
}

export interface CosignedClientOptions {
  /** The hosted account socket, e.g. `wss://host/account`. */
  url: string;
  /**
   * A current access token for that server; asked for on every connection attempt, from 2 minutes
   * before a token runs out until it returns one that ends later, and for a Flowstack session also when
   * the order route signs in or renews. An error it throws counts as temporary, except a
   * `TokenRefusedError`.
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

export type CosignedExchange = BaseExchange & {
  /**
   * Ask the server for a fresh read of the account's orders, for these symbols or all of them.
   * Resolves once the read is accepted; the orders follow in `store`.
   */
  refreshAccountOrders: (symbols?: string[]) => Promise<void>;
};

export interface CosignedAccount {
  exchange: CosignedExchange;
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
  /** The connection is changing, and the new one's first snapshot of the account has not come yet. */
  moving: boolean;
  /** When its last frame was applied. */
  fedAt: number;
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

/** One socket to the server, and what belongs to it alone. */
interface Connection {
  ws: ReconnectingWebSocket;
  /** The token of its latest dial. */
  token: string;
  /** Moves on at every open and close. */
  generation: number;
  responder: ReturnType<typeof createSignRequestResponder<Entry>>;
  lastInboundAt: number;
  /** The server spoke on it, so it had accepted the token. */
  served: boolean;
  /** The server has said which session it is. */
  sessionKnown: boolean;
  pings: number;
  pongs: number;
}

type Timer = ReturnType<typeof setTimeout>;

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
  let nextPortId = 0;
  let resumeId: string | null = null;
  let resumeProof: string | null = null;
  let tickTimer: ReturnType<typeof setTimeout> | undefined;
  const pulse = createPulse();
  /** How often the page has slept. */
  let sleeps = 0;
  let redialing = false;
  /** The last token known to be refused: it is never dialed again. */
  let refusedToken: string | undefined;
  const renewal = createTokenRenewal(getToken);
  /** The connection that will replace `main`, until it is ready to. */
  let next:
    { connection: Connection; openedAt?: number; awaitedPong?: number; giveUpAt?: number; timer?: Timer } | undefined;
  /** The connection `main` has just replaced, until every account has its snapshot on `main`. */
  let old: { connection: Connection; since: number; giveUpAt: number; timer?: Timer } | undefined;
  /** Commands for the server that wait while the connection changes. */
  let held: Array<{ entry: Entry; op: string; data: unknown }> = [];
  const unanswered = createUnansweredCalls<Connection>();
  let problem: ConnectionProblem | undefined;

  const orders = createOrderRoute(
    getToken,
    () => isFlowstackToken(main.token),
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
  async function nextUrl(connection: Connection): Promise<string> {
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
    connection.token = token;
    renewal.use(token);
    return urlWith(token);
  }

  const urlWith = (token: string): string => withResumeParams(appendQueryParam(url, 'proxyToken', token), resumeId);

  const isOpenOn = ({ ws }: Connection): boolean => !closed && ws.readyState === ws.OPEN;
  const sendOn = (connection: Connection, message: object): boolean => {
    if (!isOpenOn(connection)) return false;
    connection.ws.send(JSON.stringify(message));
    return true;
  };

  /** Dials at once, with `firstToken` if there is one, and with a token of its own whenever it redials. */
  function connect(firstToken?: string): Connection {
    const connection = {
      ...{ token: firstToken ?? '', generation: 0, lastInboundAt: 0, served: false, sessionKnown: false },
      ...{ pings: 0, pongs: 0 },
    } as Connection;
    let first = firstToken;
    const dialUrl = (): Promise<string> => {
      const token = first;
      first = undefined;
      return token === undefined ? nextUrl(connection) : Promise.resolve(urlWith(token));
    };
    connection.responder = createResponder(connection);
    connection.ws = new ReconnectingWebSocket(dialUrl, undefined, {
      minReconnectionDelay: 1000 + Math.random() * 2000,
      maxReconnectionDelay: 10_000,
      connectionTimeout: 10_000,
      // Every open re-sends what the session needs, and a command must never reach a later connection.
      maxEnqueuedMessages: 0,
    });
    connection.ws.onopen = () => opened(connection);
    connection.ws.onclose = (event) => lost(connection, event.code);
    connection.ws.onmessage = (event: MessageEvent) => received(connection, event.data);
    return connection;
  }

  /** A signature goes back on the connection that asked, so each has its own responder. */
  function createResponder(connection: Connection): Connection['responder'] {
    const responder = createSignRequestResponder<Entry>({
      accounts,
      stopping: stops.signing,
      isPage: true,
      generation: () => connection.generation,
      isOpen: () => isOpenOn(connection),
      send: (message) => sendOn(connection, message),
      removalOwed: (accountName) => removals.has(accountName),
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
    return responder;
  }

  /** The connection in use. */
  let main: Connection = connect();
  const isOpen = () => isOpenOn(main);
  const send = (message: object): boolean => sendOn(main, message);
  const removals = createOwedRemovals(send);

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
    main.generation++;
    main.responder.connectionChanged();
    dropNext();
    dropOld();
    stops.connectionLost();
    // A closing client's frame state already belongs to the next one.
    if (closing) {
      unanswered.connectionReplaced();
      return;
    }
    resetAllFrameState();
    for (const entry of accounts.values()) {
      entry.admissionRevision++;
      entry.attached = false;
      entry.baseline = false;
      entry.moving = false;
      entry.exchange.store.invalidateOrdersReadProof();
      updateCurrent(entry);
    }
    unanswered.connectionReplaced();
    releaseHeld();
  }

  /** Sends what waited, or refuses it as not sent if the account lost its connection meanwhile. */
  function releaseHeld(): void {
    const waiting = held;
    held = [];
    for (const { entry, op, data } of waiting) forwardToServer(entry, op, data);
  }

  function dropNext(): void {
    if (!next) return;
    const { connection, timer } = next;
    next = undefined;
    clearTimeout(timer);
    connection.ws.close();
  }

  function dropOld(): void {
    if (!old) return;
    const { connection, timer } = old;
    old = undefined;
    clearTimeout(timer);
    connection.ws.close();
  }

  /** Opens the connection that will replace this one, once a token that ends later is to be had. */
  function renewIfDue(): void {
    // Without a session to resume, a second connection could not take the accounts over.
    if (closing || next || old || !connected || !resumeId || !resumeProof || !renewal.due()) return;
    const from = main;
    const { generation } = from;
    void renewal.ask(refusedToken).then((token) => {
      if (!token || closing || next || old || !connected || main !== from || from.generation !== generation) return;
      next = { connection: connect(token) };
    });
  }

  function giveUpNext(): void {
    // A browser can't say why a socket never opened, so the tries get ever further apart.
    renewal.failed(next?.openedAt === undefined ? REFUSED_PAUSE_MS : undefined);
    dropNext();
    releaseHeld();
  }

  /**
   * Changes the connection at a moment when nothing can be lost: no call unanswered, no removed account
   * still signing, and every command sent so far read, which the answer to one last ping shows.
   */
  function moveWhenQuiet(): void {
    if (next?.openedAt === undefined || next.awaitedPong !== undefined || stops.size > 0) return;
    const now = performance.now();
    if (now - next.openedAt < NEW_SOCKET_PROOF_MS) return;
    if (unanswered.hasSince(CALL_ANSWER_MS)) return;
    if (!ping()) return;
    clearTimeout(next.timer);
    next.awaitedPong = main.pings;
    next.giveUpAt = now + OLD_SOCKET_READ_MS;
    setMoveTimer();
  }

  /** The resume proof makes the server end the old connection and hand its accounts to this one. */
  function move(): void {
    if (!next) return;
    if (stops.size > 0) {
      clearTimeout(next.timer);
      next.awaitedPong = undefined;
      next.giveUpAt = undefined;
      releaseHeld();
      return;
    }
    const { connection, timer } = next;
    next = undefined;
    clearTimeout(timer);
    const since = performance.now();
    old = { connection: main, since, giveUpAt: since + TAKEOVER_MS };
    main = connection;
    main.lastInboundAt = Date.now();
    for (const entry of accounts.values()) entry.moving = entry.attached;
    startSession();
    setMoveTimer();
    orders.renew();
  }

  /** The new connection ended before the server read its proof, so the old one still serves every account. */
  function moveBack(): void {
    if (!old) return;
    const { connection, timer } = old;
    old = undefined;
    clearTimeout(timer);
    main.ws.close();
    main = connection;
    renewal.failed();
    removals.connectionOpened(true);
    for (const entry of accounts.values()) {
      entry.moving = false;
      if (!entry.attached) sendInit(entry);
      else if (!entry.baseline) requestFrameAccountSnapshot(entry.accountName, true, entry.publishing);
    }
    releaseHeld();
  }

  const isUnfed = (entry: Entry): boolean =>
    old !== undefined && entry.moving && performance.now() - Math.max(old.since, entry.fedAt) >= UNFED_MS;

  /**
   * The limits of a change, by the clock. Everything that runs asks, because a hidden page's timers may be a
   * minute late; what has just arrived is handled first, so an answer in hand still counts.
   */
  function checkMove(): void {
    if (next?.giveUpAt !== undefined && performance.now() >= next.giveUpAt) giveUpNext();
    if (!old) return;
    if (performance.now() >= old.giveUpAt) {
      takeoverLate();
      return;
    }
    for (const entry of accounts.values()) if (entry.baseline && isUnfed(entry)) lostData(entry);
  }

  function onMoveTimer(): void {
    if (noticeSleep()) return;
    checkMove();
    setMoveTimer();
  }

  function setMoveTimer(): void {
    const now = performance.now();
    // Again even just after it ran: a timer can come a moment before the clock reaches the limit.
    if (next?.giveUpAt !== undefined) {
      clearTimeout(next.timer);
      next.timer = setTimeout(onMoveTimer, Math.max(next.giveUpAt - now, 1));
    }
    if (!old) return;
    const dueAt = [...accounts.values()]
      .filter(({ moving, baseline }) => moving && baseline)
      .map(({ fedAt }) => Math.max(old!.since, fedAt) + UNFED_MS);
    clearTimeout(old.timer);
    old.timer = setTimeout(onMoveTimer, Math.max(Math.min(old.giveUpAt, ...dueAt) - now, 1));
  }

  /** Its rows no longer follow the server, until a snapshot comes. */
  function lostData(entry: Entry): void {
    entry.baseline = false;
    entry.exchange.store.invalidateOrdersReadProof();
    updateCurrent(entry);
  }

  /** The old connection has done its part once every account is served by the new one. */
  function finishMove(): void {
    if (!old || !main.sessionKnown || [...accounts.values()].some(({ moving }) => moving)) return;
    dropOld();
    unanswered.connectionReplaced(main);
    releaseHeld();
  }

  function takeoverLate(): void {
    if (!main.sessionKnown) {
      main.ws.reconnect();
      return;
    }
    // Connected, but these accounts are still being read: they are not current until they arrive.
    for (const entry of accounts.values()) {
      if (!entry.moving) continue;
      entry.moving = false;
      entry.attached = false;
      lostData(entry);
    }
    finishMove();
  }

  function ping(): boolean {
    if (!send({ t: 'ping', d: { accounts: [...accounts.keys()] } })) return false;
    main.pings++;
    removals.pingSent();
    return true;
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
      main.ws.reconnect();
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
      const slept = noticeSleep();
      if (!slept) {
        checkMove();
        orders.retryRenewal();
      }
      if (!slept && isOpen()) {
        const now = Date.now();
        // A clock set back must not hide a silence.
        main.lastInboundAt = Math.min(main.lastInboundAt, now);
        if (now - main.lastInboundAt > PONG_TIMEOUT_MS) main.ws.reconnect();
        else ping();
        renewIfDue();
        moveWhenQuiet();
      }
      // After the silence check, whose reason says more.
      unanswered.checkLimits();
      if (!closed) scheduleTick();
    }, PING_INTERVAL_MS);
  }

  const page = globalThis.document as Document | undefined;
  const onVisibility = () => {
    if (page?.visibilityState === 'visible' && !noticeSleep()) checkMove();
  };
  page?.addEventListener('visibilitychange', onVisibility);
  scheduleTick();

  function ingestFrame(entry: Entry, data: ArrayBuffer, snapshot: boolean, connection: Connection): void {
    const arrived = entry.moving && connection === main;
    // What the old connection proved about orders does not hold on this one.
    if (arrived) entry.exchange.store.invalidateOrdersReadProof();
    entry.publishing = true;
    try {
      const applied = ingestSourceFrame(entry.exchange, data, snapshot);
      entry.baseline = applied && (snapshot || entry.baseline);
      if (!applied) return;
      entry.fedAt = performance.now();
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
    if (arrived) entry.moving = false;
    entry.resolve();
  }

  function deliver(entry: Entry, payload: Record<string, unknown>, connection: Connection): void {
    const { exchange } = entry;
    const { op, data } = payload;
    if (op === 'frame' && data instanceof ArrayBuffer) {
      try {
        ingestFrame(entry, data, payload.snapshot === true, connection);
      } finally {
        updateCurrent(entry);
      }
    } else if (op === 'frame:gap') {
      lostData(entry);
    } else if (VALUE_EVENTS.has(op)) {
      unanswered.answered(data);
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

  function opened(connection: Connection): void {
    if (connection === next?.connection) {
      next.openedAt = performance.now();
      next.timer = setTimeout(moveWhenQuiet, NEW_SOCKET_PROOF_MS);
      return;
    }
    if (connection !== main) return;
    connectionChanged();
    connected = true;
    connection.served = false;
    connection.sessionKnown = false;
    connection.pings = 0;
    connection.pongs = 0;
    problem = undefined;
    orders.warmUp();
    connection.lastInboundAt = Date.now();
    startSession();
    scheduleTick();
    if (!closing) onConnection?.(true);
  }

  /** The first frames of every connection in use. */
  function startSession(): void {
    // Always the first frame of a resumed session.
    if (resumeProof) send({ t: 'resume', d: { resumeProof } });
    removals.connectionOpened(resumeId !== null);
    for (const entry of accounts.values()) sendInit(entry);
  }

  function lost(connection: Connection, code: number): void {
    if (connection === next?.connection) {
      if (code === TOKEN_REFUSED_CLOSE_CODE) refusedToken = connection.token;
      giveUpNext();
      return;
    }
    const turnedDown = connection === main && code === TOKEN_REFUSED_CLOSE_CODE && !connection.served;
    // With the old one closed as well there is nothing to go back to: that is an ordinary drop.
    if (turnedDown && old && isOpenOn(old.connection)) {
      refusedToken = connection.token;
      moveBack();
      return;
    }
    if (connection !== main) {
      // Replaced: the server closes it, and it must not dial again.
      connection.ws.close();
      return;
    }
    // A draining server released the session instead of parking it.
    if (code === DRAINING_CLOSE_CODE) {
      resumeId = null;
      resumeProof = null;
    }
    // `noticeSleep` has dealt with the old connection, and an attempt it cuts short did not fail.
    if (redialing) return;
    const dropped = connected;
    connected = false;
    if (dropped) connectionChanged();
    const refused = code === TOKEN_REFUSED_CLOSE_CODE || (!dropped && isPastExpiry(connection.token));
    if (refused) refusedToken = connection.token;
    // A token that worked until now has only run out: the next attempt asks for a fresh one.
    if (refused && !(dropped && connection.served)) reportProblem('tokenRefused', TOKEN_REFUSED);
    else if (!dropped) reportProblem('unavailable', UNREACHABLE);
    else if (!closing) onConnection?.(false);
  }

  function received(connection: Connection, raw: unknown): void {
    // What arrived before the sleep is delivered after it, and is old.
    if (closed || noticeSleep() || typeof raw !== 'string') return;
    handle(connection, raw);
    // After it, so an answer that comes just past its limit still counts.
    unanswered.checkLimits();
    checkMove();
  }

  function handle(connection: Connection, raw: string): void {
    // The first frame it is sent must be the resume proof, so nothing is answered before that. A session
    // that starts without the proof can't take the accounts over.
    if (connection === next?.connection) {
      if (raw.startsWith(SESSION_FRAME_PREFIX)) giveUpNext();
      return;
    }
    const isMain = connection === main;
    // One that was dropped, not replaced, has nothing more to say.
    if (!isMain && connection !== old?.connection) return;
    connection.served = true;
    // Every frame shows the socket is alive, echoes included.
    connection.lastInboundAt = Date.now();
    // Here too, because a browser may run a hidden page's timers only once a minute.
    if (isMain) {
      renewIfDue();
      moveWhenQuiet();
      orders.retryRenewal();
    }
    if (answerEcho(raw, (message) => sendOn(connection, message))) return;
    if (raw.startsWith(SESSION_FRAME_PREFIX)) {
      const session = readSessionFrame(raw);
      if (!isMain) return;
      if (session?.resumeId) resumeId = session.resumeId;
      if (session) ({ resumeProof } = session);
      connection.sessionKnown = true;
      if (old) {
        old.giveUpAt = Math.max(old.giveUpAt, performance.now() + FIRST_SNAPSHOT_MS);
        // Only now is the new token known to work; until then the pauses between tries go on growing.
        renewal.use(connection.token);
      }
      finishMove();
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
      connection.responder.receive(raw, data);
    } else if (raw.startsWith(PONG_FRAME_PREFIX)) {
      if (!isMain) return;
      removals.pongReceived();
      connection.pongs++;
      if (next?.awaitedPong !== undefined && connection.pongs >= next.awaitedPong) move();
      if (!Array.isArray(data?.accounts)) return;
      const held = new Set<unknown>(data.accounts);
      for (const entry of accounts.values())
        if (!held.has(entry.accountName) && performance.now() - entry.initSentAt > REINIT_AFTER_MS) sendInit(entry);
    } else if (frame.t === 'msg' && data?.op === 'account:stopped') {
      stops.settle(data.instanceId, data.data);
      moveWhenQuiet();
    } else if (frame.t === 'msg' && data) {
      const entry = accounts.get(data.accountName as string);
      if (!entry) return;
      // Until its removal is read, an unstamped frame may belong to the registration this one replaced.
      if (data.instanceId !== entry.instanceId && (data.instanceId !== undefined || removals.has(entry.accountName)))
        return;
      // Frames count up on each connection, so one account follows one of them at a time.
      if (data.op === 'frame' && (isMain ? entry.moving && data.snapshot !== true : !entry.moving)) return;
      for (const payload of processFrame(data, entry.accountName, entry.instanceId))
        deliver(entry, payload, connection);
      finishMove();
      // The answer to the last open call may be what it waited for.
      moveWhenQuiet();
    }
  }

  function forwardToServer(entry: Entry, op: string, data: unknown): void {
    const { accountName, instanceId, exchange } = entry;
    if (!noticeSleep()) checkMove();
    const known = accounts.get(accountName) === entry && entry.attached;
    if (known && isOpen() && (entry.moving || next?.awaitedPong !== undefined)) {
      held.push({ entry, op, data });
      return;
    }
    if (known && send({ t: 'msg', d: { op, data, instanceId, accountName } })) {
      unanswered.sent(op, data, main, (event, reply) => exchange.emitter.emit(event, reply));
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
    let exchange: CosignedExchange;
    let keyUnchecked: string | undefined;
    try {
      keyUnchecked = await checkHyperliquidKey(exchangeName, options);
      // `workerMirror`: the server owns the streams, so this engine is fed frames and never `start()`ed.
      exchange = (await createExchange(exchangeName, {
        ...options,
        workerMirror: true,
        transport: orders.transport,
      })) as CosignedExchange;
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
      moving: false,
      fedAt: -Infinity,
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
        // Asked, it judges by the clock too: `onCurrent` may still wait for a timer.
        return entry.current && !isUnfed(entry);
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
        dropNext();
        dropOld();
        main.ws.close();
        orders.dispose();
      });
    },
  };
}

export type CosignedClient = ReturnType<typeof createCosignedClient>;
