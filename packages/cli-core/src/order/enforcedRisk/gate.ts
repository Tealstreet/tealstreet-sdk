import type { ExchangeLike } from '../../types';
import type { Market, OrderFillEvent, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { OpeningOrderSizing } from '@tealstreet/script-api-core/src/api/CoreApi.types';
import type { HostOpeningAdmission } from '@tealstreet/script-api-core/src/adapter/HostBindings';
import type { CliEnforcedRiskHost, CliEnforcedRiskSettingsRead } from './host';
import type {
  CliAdmitInput,
  CliAdmitOutcome,
  CliAlgoStartInput,
  CliGateBase,
  CliGateOrder,
  EnforcedRiskReservations,
} from './policy';

import { OrderSide } from '@tealstreet/safe-cex/src/types';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { ScriptValidationError } from '@tealstreet/script-api-core/src/order/ScriptValidationError';
import { cliTradeSpec, runningCliChases, runningCliTwaps } from './book';
import { cliEnforcedRiskHost } from './host';
import {
  answerCliSend,
  hasFreshPositionsRead,
  heldCliLedger,
  noteCliFill,
  noteCliPositions,
  noteCliSendReserved,
  releaseCliSend,
  resetCliLedgers,
  scheduleCliVenueReads,
  sentBracketsOf,
  storeSentBrackets,
  trackCliExchange,
  unansweredCliSend,
  writeCliLedger,
} from './ledger';
import {
  cliAdmitOrder,
  cliAlgoStart,
  cliGovernedAccount,
  EnforcedRiskPolicyError,
  EnforcedRiskReservationError,
  enforcedRiskPolicyRegistered,
} from './policy';

export type { CliAlgoStartInput } from './policy';

/**
 * Enforced risk mode in the standalone CLI (TEAL-471, TEAL-751). The trader's synced `trade.enforcedRiskMode`
 * setting governs CLI openings exactly as it governs the web app's, and the crate decides every one
 * (`cliAdmitOrder`, `cliAlgoStart`): this file only reads the store into data, keeps the per-account ledgers,
 * and applies the answer (the sent order, its reservation, the line to print). Where the REPL's Auto SL is active
 * for an opening's side, the opening is admitted at send time after the maintainer's tighten, as on web. Inert
 * unless the CLI registered a host (`setCliEnforcedRiskHost`); with a host but no policy, a governed opening refuses.
 */

/** A refusal under the mode: nothing was sent. */
export class EnforcedRiskRefusalError extends ScriptValidationError {
  readonly outcome = 'notSent' as const;
  constructor(message: string) {
    super(message);
    this.name = 'EnforcedRiskRefusalError';
  }
}

const refuse = (message: string): never => {
  throw new EnforcedRiskRefusalError(message);
};

// host failures, not policy: the crate could not be asked, or the Auto SL host could not answer
const unavailable = (reason: string, algo?: 'chase' | 'TWAP') =>
  algo
    ? `Not started. Enforced risk mode could not check this ${algo}: ${reason}.`
    : `Not sent. Enforced risk mode could not check this order: ${reason}.`;
const autoStopFailed = (reason: string) => `Not sent. Auto SL could not admit this order: ${reason}`;
const STALE_LEDGER = "Not sent. This account's reservations changed while Auto SL admitted this order. Send it again.";
const ACK_TIMED_OUT = "Not sent. The order's acknowledgement timed out before Auto SL admitted it.";
const scriptResized = (reason: string) =>
  `Not sent. ${reason} Under Auto SL a script order is sent only at the size and stop it is admitted with.`;

const isPolicyFailure = (error: unknown): error is Error =>
  error instanceof EnforcedRiskPolicyError || error instanceof EnforcedRiskReservationError;

const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** The crate's answer for an opening, or a NotSent refusal when it could not be asked. */
const decide = <T>(run: () => T, algo?: 'chase' | 'TWAP'): T => {
  try {
    return run();
  } catch (error) {
    if (!isPolicyFailure(error)) throw error;
    return refuse(unavailable(error.message, algo));
  }
};

interface Gate {
  readonly host: CliEnforcedRiskHost;
  readonly settings: CliEnforcedRiskSettingsRead;
  readonly account: string | undefined;
}

/**
 * The host, settings and account an OPENING is read for, or undefined when nothing could govern it: no host, the
 * mode never read or off. Closes never come here (R3). A settings read that throws, or the mode on with no policy
 * registered, refuses the opening NotSent (fail closed).
 */
const gateFor = (exchange: ExchangeLike, algo?: 'chase' | 'TWAP'): Gate | undefined => {
  const host = cliEnforcedRiskHost();
  if (!host) return undefined;
  let settings: CliEnforcedRiskSettingsRead;
  try {
    settings = host.readSettings();
  } catch (error) {
    return refuse(unavailable(messageOf(error), algo));
  }
  if (settings.status === 'off') return undefined;
  if (!enforcedRiskPolicyRegistered()) {
    if (!settings.settings.enabled) return undefined;
    return refuse(unavailable('the enforced risk engine is not loaded', algo));
  }
  return { host, settings, account: host.accountOf(exchange) || undefined };
};

let sendSeq = 0;

/** Feed the evidence the store already holds to the account's ledger before a gate reads it. */
const feedEvidence = (exchange: ExchangeLike, market: Market, account: string | undefined): void => {
  exchange.syncAccountState?.();
  if (!account) return;
  settleAlgoStarts(account);
  noteCliPositions(account, exchange, market.symbol);
};

/** Everything the crate reads for one trade. */
const baseOf = (exchange: ExchangeLike, market: Market, gate: Gate): CliGateBase => {
  const { account } = gate;
  return {
    settings: gate.settings,
    ...(account ? { account } : {}),
    freshPositionsRead: hasFreshPositionsRead(exchange),
    trade: cliTradeSpec(exchange, market),
    chases: runningCliChases(exchange, market.symbol),
    twaps: runningCliTwaps(exchange, market.symbol),
    ledger: account ? heldCliLedger(account) : null,
    sentBrackets: account ? sentBracketsOf(account, market.symbol) : {},
    at: Date.now(),
  };
};

const gateOrderOf = (order: PlaceOrderOpts): CliGateOrder => ({
  symbol: order.symbol,
  side: order.side,
  type: order.type,
  amount: order.amount,
  ...(order.price !== undefined ? { price: order.price } : {}),
  ...(order.triggerPrice !== undefined ? { triggerPrice: order.triggerPrice } : {}),
  ...(order.stopLoss !== undefined ? { stopLoss: order.stopLoss } : {}),
  ...(order.reduceOnly ? { reduceOnly: true } : {}),
  ...(order.close ? { close: true } : {}),
});

const admitInputOf = (
  exchange: ExchangeLike,
  market: Market,
  gate: Gate,
  order: PlaceOrderOpts,
  sendId: string,
): CliAdmitInput => {
  feedEvidence(exchange, market, gate.account);
  return { ...baseOf(exchange, market, gate), sendId, order: gateOrderOf(order) };
};

/** The crate answered for a governed account: hold its ledger and keep reading until the evidence releases it. */
const holdLedger = (account: string | undefined, exchange: ExchangeLike, ledger: EnforcedRiskReservations): string => {
  if (!account) return refuse(unavailable('the engine admitted an order for no saved account'));
  writeCliLedger(account, ledger);
  // a resting reservation is released only by a venue read that no longer shows its order
  trackCliExchange(account, exchange);
  scheduleCliVenueReads(account);
  return account;
};

/** A TWAP admitted at its gate that its manager does not show yet: its reservation stands in for it. */
interface PendingAlgoStart {
  readonly account: string;
  readonly exchange: ExchangeLike;
  readonly symbol: string;
  readonly side: PlaceOrderOpts['side'];
  readonly sendId: string;
  readonly at: number;
  /** The TWAP ids running when it was admitted: the new one is the one not among them. */
  readonly before: ReadonlySet<string>;
}

const pendingAlgoStarts = new Set<PendingAlgoStart>();
/** TWAPs a pending start already matched: each start claims its own, never another start's. */
const claimedTwaps = new Set<string>();
/** No TWAP by then: its start failed, or it already ended and its fills are in the position (web's bound too). */
const ALGO_START_WAIT_MS = 15_000;

const runningTwapIds = (exchange: ExchangeLike) =>
  [...twapManager.runningTwaps.values()].filter((twap) => (twap.exchange as unknown) === exchange).map((t) => t.id);

/** Release each admitted TWAP once its manager shows it (the book then counts it), or once it never appeared. */
const settleAlgoStarts = (account: string) => {
  const now = Date.now();
  for (const pending of pendingAlgoStarts) {
    if (pending.account !== account) continue;
    const started = [...twapManager.runningTwaps.values()].find(
      (twap) =>
        (twap.exchange as unknown) === pending.exchange &&
        !pending.before.has(twap.id) &&
        !claimedTwaps.has(twap.id) &&
        !twap.options.reduceOnly &&
        twap.options.activeMarket.symbol === pending.symbol &&
        twap.options.side === pending.side,
    );
    if (started) claimedTwaps.add(started.id);
    else if (now - pending.at < ALGO_START_WAIT_MS) continue;
    pendingAlgoStarts.delete(pending);
    releaseCliSend(account, pending.sendId);
  }
};

/** A new sign-in or a test: forget every ledger, admitted algo start, record and timer. */
export const resetCliEnforcedRiskLedgers = (): void => {
  pendingAlgoStarts.clear();
  claimedTwaps.clear();
  resetCliLedgers();
};

interface Admitted {
  readonly sent: PlaceOrderOpts;
  readonly account: string;
  /** Its reservations, already held: the decision and the reservation are one synchronous step. */
  readonly sendIds: readonly string[];
  /** Present only when it was sized down. */
  readonly sizing?: OpeningOrderSizing;
}

/** An Auto SL opening whose admission waits for the send: tighten, then admit, as web does. */
interface Deferred {
  readonly deferred: true;
  readonly market: Market;
  readonly order: PlaceOrderOpts;
}

/** Apply the crate's answer for `order`: the same for a synchronous admission and an Auto SL one at send time. */
const applyAdmission = (
  gate: Gate,
  exchange: ExchangeLike,
  order: PlaceOrderOpts,
  sendId: string,
  outcome: CliAdmitOutcome,
): Admitted | undefined => {
  if (outcome.kind === 'ungoverned') return undefined;
  if (outcome.kind === 'refused') {
    // a refusal after the book was read keeps the resting reservations it wrote
    if (outcome.ledger && gate.account) writeCliLedger(gate.account, outcome.ledger);
    return refuse(outcome.message);
  }
  const account = holdLedger(gate.account, exchange, outcome.ledger);
  storeSentBrackets(account, order.symbol, outcome.sentBrackets);
  if (outcome.reserved) noteCliSendReserved(account, exchange, sendId, order.symbol);
  const stopLoss = outcome.stopLoss ?? order.stopLoss;
  const sent: PlaceOrderOpts = {
    ...order,
    amount: outcome.amount,
    ...(outcome.reduceOnly ? { reduceOnly: true } : {}),
    ...(stopLoss !== undefined ? { stopLoss } : {}),
  };
  // past every refusal: the order goes, so say what it was sized down to
  if (outcome.sizing) gate.host.report(outcome.sizing.reason);
  return {
    sent,
    account,
    sendIds: outcome.reserved ? [sendId] : [],
    ...(outcome.sizing ? { sizing: outcome.sizing } : {}),
  };
};

const sideOf = (order: PlaceOrderOpts) => (order.side === OrderSide.Buy ? 'long' : 'short');

const autoStopActive = (gate: Gate, exchange: ExchangeLike, order: PlaceOrderOpts): boolean =>
  gate.host.autoStop !== undefined &&
  gate.account !== undefined &&
  gate.host.autoStop.active(exchange, gate.account, order.symbol, sideOf(order));

/**
 * One order, decided by the crate and reserved, or deferred to its send where Auto SL is active for its side.
 * Undefined when the mode does not govern it (R3: a reduce-only order or close always passes and reserves nothing).
 * Throws `EnforcedRiskRefusalError` when nothing may be sent.
 */
const admitGated = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): Admitted | Deferred | undefined => {
  if (order.reduceOnly || order.close) return undefined;
  const gate = gateFor(exchange);
  if (!gate) return undefined;
  if (autoStopActive(gate, exchange, order)) return { deferred: true, market, order };
  const sendId = `cli-send:${++sendSeq}`;
  const outcome = decide(() => cliAdmitOrder(admitInputOf(exchange, market, gate, order, sendId)));
  return applyAdmission(gate, exchange, order, sendId, outcome);
};

/** Deferred admissions in flight per account: each is applied before the next one reads the ledger. */
const deferredQueues = new Map<string, Promise<unknown>>();

/**
 * The maintainer tightens, then admits on `buildInput()`, read only then; the answer applies synchronously once it
 * returns. A ledger that moved in between (a write the decision never saw) refuses rather than being overwritten.
 */
const admitWithAutoStop = async (
  exchange: ExchangeLike,
  { market, order }: Deferred,
  gate: Gate & { readonly account: string },
): Promise<Admitted | undefined> => {
  const { account } = gate;
  const sendId = `cli-send:${++sendSeq}`;
  let read: { readonly ledger: EnforcedRiskReservations | null } | undefined;
  const buildInput = (): CliAdmitInput => {
    const input = admitInputOf(exchange, market, gate, order, sendId);
    read = { ledger: heldCliLedger(account) };
    return input;
  };
  let outcome: CliAdmitOutcome;
  try {
    outcome = await gate.host.autoStop!.tightenThenAdmit({
      exchange,
      account,
      symbol: order.symbol,
      side: sideOf(order),
      order: gateOrderOf(order),
      buildInput,
    });
  } catch (error) {
    if (error instanceof EnforcedRiskRefusalError) throw error;
    if (isPolicyFailure(error)) return refuse(unavailable(error.message));
    return refuse(autoStopFailed(messageOf(error)));
  }
  if (outcome.kind === 'ungoverned') return undefined;
  const stale = !read || heldCliLedger(account) !== read.ledger;
  // a refusal still refuses; only its ledger is dropped when the decision did not read the current one
  if (outcome.kind === 'refused' && stale) return refuse(outcome.message);
  if (!read) return refuse(unavailable('Auto SL answered without reading the order'));
  if (stale) return refuse(STALE_LEDGER);
  return applyAdmission(gate, exchange, order, sendId, outcome);
};

/** An Auto SL opening at its send. Without a maintainer now, it is admitted as a synchronous one. */
const admitAtSend = async (exchange: ExchangeLike, deferred: Deferred): Promise<Admitted | undefined> => {
  const gate = gateFor(exchange);
  if (!gate) return undefined;
  const { account } = gate;
  if (!gate.host.autoStop || !account) {
    const sendId = `cli-send:${++sendSeq}`;
    const outcome = decide(() => cliAdmitOrder(admitInputOf(exchange, deferred.market, gate, deferred.order, sendId)));
    return applyAdmission(gate, exchange, deferred.order, sendId, outcome);
  }
  const previous = deferredQueues.get(account) ?? Promise.resolve();
  const run = previous.catch(() => undefined).then(() => admitWithAutoStop(exchange, deferred, { ...gate, account }));
  deferredQueues.set(account, run);
  try {
    return await run;
  } finally {
    if (deferredQueues.get(account) === run) deferredQueues.delete(account);
  }
};

/** An order the gate reserved, or deferred, and has not seen dispatched yet. */
interface PendingSend {
  readonly account?: string;
  readonly sendIds: readonly string[];
  readonly exchange: ExchangeLike;
  readonly deferred?: Deferred;
}

const pendingSends = new WeakMap<PlaceOrderOpts, PendingSend>();

const pendingOf = (exchange: ExchangeLike, held: Admitted): PendingSend => ({
  account: held.account,
  sendIds: held.sendIds,
  exchange,
});

/** A deferred send admitted now: the order to send and the reservation to settle (none when ungoverned). */
const resolvePending = async (
  exchange: ExchangeLike,
  order: PlaceOrderOpts,
  pending: PendingSend | undefined,
): Promise<{ order: PlaceOrderOpts; pending: PendingSend | undefined }> => {
  if (!pending?.deferred) return { order, pending };
  const held = await admitAtSend(exchange, pending.deferred);
  return held ? { order: held.sent, pending: pendingOf(exchange, held) } : { order, pending: undefined };
};

/**
 * The enforced-risk step of `prepareCliOrder`, on the already rounded and clamped order. Returns the order to send:
 * unchanged when the mode does not govern it, otherwise sized to fit and carrying the stop it was checked against.
 * Throws `EnforcedRiskRefusalError` when nothing may be sent. The caller must read `exchange.placeOrder` after
 * this returns: the first reservation (or deferred Auto SL admission) on an exchange installs the wrapper.
 */
export const gateCliOrder = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): PlaceOrderOpts => {
  const admitted = admitGated(exchange, market, order);
  if (!admitted) return order;
  if ('deferred' in admitted) {
    // a fresh object, so this exact order is the one the wrapper finds
    const sent = { ...order };
    pendingSends.set(sent, { sendIds: [], exchange, deferred: { ...admitted, order: sent } });
    installCliEnforcedRiskSettlement(exchange);
    return sent;
  }
  if (admitted.sendIds.length > 0) {
    pendingSends.set(admitted.sent, pendingOf(exchange, admitted));
    installCliEnforcedRiskSettlement(exchange);
  }
  return admitted.sent;
};

/** One order of a script admission: held, still deferred to `beforeSend`, or abandoned by a settle while deferred. */
interface ScriptSlot {
  pending?: PendingSend;
  deferred?: Deferred;
  abandoned?: boolean;
}

/**
 * `HostBindings.admitOpeningOrders` for the CLI's script adapter (TEAL-471): a script's `placeOrder` /
 * `placeOrders` is gated exactly as a command's order is, each opening reserved before the next is priced. The
 * adapter re-prepares the orders before dispatch, so the sends settle through `reserve`, not the wrapper. An Auto
 * SL opening is admitted in `beforeSend`; the adapter has already read its terms, so it goes only unchanged.
 * Undefined when nothing in the call is governed.
 */
export const admitCliOpeningOrders = (
  exchange: ExchangeLike,
  orders: readonly PlaceOrderOpts[],
): HostOpeningAdmission | undefined => {
  const admitted: (Admitted | Deferred | undefined)[] = [];
  const releaseAll = (slots: readonly (PendingSend | undefined)[]) => {
    for (const slot of slots) for (const sendId of slot?.sendIds ?? []) releaseCliSend(slot!.account!, sendId);
  };
  try {
    for (const order of orders) {
      const market = exchange.store?.markets?.find((m) => m.symbol === order.symbol);
      admitted.push(market ? admitGated(exchange, market, order) : undefined);
    }
  } catch (error) {
    releaseAll(admitted.map((held) => (held && !('deferred' in held) ? pendingOf(exchange, held) : undefined)));
    throw error;
  }
  if (admitted.every((held) => held === undefined)) return undefined;
  const batch = orders.length > 1;
  const sizing = admitted.flatMap((held) => (held && !('deferred' in held) && held.sizing ? [held.sizing] : []));
  const slots: ScriptSlot[] = admitted.map((held) =>
    !held ? {} : 'deferred' in held ? { deferred: held } : { pending: pendingOf(exchange, held) },
  );
  const admitDeferred = async () => {
    for (const slot of slots) {
      const { deferred } = slot;
      if (!deferred) continue;
      if (slot.abandoned) refuse(ACK_TIMED_OUT);
      const held = await admitAtSend(exchange, deferred);
      slot.deferred = undefined;
      // settled while it was still deferred (the acknowledgement timed out): it will never be sent
      if (slot.abandoned) {
        if (held) releaseAll([pendingOf(exchange, held)]);
        refuse(ACK_TIMED_OUT);
      }
      if (!held) continue;
      const { order } = deferred;
      if (
        held.sent.amount !== order.amount ||
        held.sent.stopLoss !== order.stopLoss ||
        held.sent.reduceOnly !== order.reduceOnly
      ) {
        releaseAll([pendingOf(exchange, held)]);
        refuse(scriptResized(held.sizing?.reason ?? ''));
      }
      slot.pending = pendingOf(exchange, held);
    }
  };
  return {
    orders: orders.map((order, index) => {
      const held = admitted[index];
      return held && !('deferred' in held) ? held.sent : order;
    }),
    ...(sizing.length > 0 ? { sizing } : {}),
    ...(slots.some((slot) => slot.deferred) ? { beforeSend: admitDeferred } : {}),
    reserve: () => (outcome) => {
      for (const slot of slots) {
        if (slot.deferred) slot.abandoned = true;
        else if (slot.pending) settle(slot.pending, outcome, batch);
      }
    },
  };
};

/** Release the reservations of prepared orders that will not be sent (a later check refused the command). */
export const releaseUnsentCliOrders = (orders: readonly PlaceOrderOpts[]): void => {
  for (const order of orders) {
    const pending = pendingSends.get(order);
    if (!pending) continue;
    pendingSends.delete(order);
    for (const sendId of pending.sendIds) releaseCliSend(pending.account!, sendId);
  }
};

const definitelyNotSent = (error: unknown): boolean => {
  const outcome = (error as { outcome?: unknown } | null)?.outcome;
  return outcome === 'notSent' || outcome === 'rejected';
};

const settle = (pending: PendingSend, result: { ids?: readonly string[]; error?: unknown }, batch: boolean) => {
  const { account } = pending;
  if (!account) return;
  for (const sendId of pending.sendIds) {
    if (result.error !== undefined) {
      if (definitelyNotSent(result.error)) releaseCliSend(account, sendId);
      else unansweredCliSend(account, sendId);
    } else if (!batch && result.ids && result.ids.length > 0) answerCliSend(account, sendId, result.ids);
    // a batch answer cannot be mapped to its legs: each waits for a venue read
    else unansweredCliSend(account, sendId);
  }
};

const installed = new WeakSet<object>();

/**
 * Settle each gated order by the venue's answer. The CLI's commands send what `prepareCliOrder` returns and never see
 * the reservation, so the exchange's own placement methods are wrapped once, here, on the first reservation; a
 * caller reads `exchange.placeOrder` only after preparing. A deferred Auto SL opening is admitted here first. Orders
 * the gate never saw (TWAP slices, chase re-prices, closes) pass through untouched.
 */
export const installCliEnforcedRiskSettlement = (exchange: ExchangeLike): void => {
  if (installed.has(exchange)) return;
  installed.add(exchange);
  const { placeOrder, placeOrders } = exchange;
  if (typeof placeOrder === 'function')
    exchange.placeOrder = async function wrappedPlaceOrder(opts: PlaceOrderOpts) {
      const prepared = pendingSends.get(opts);
      pendingSends.delete(opts);
      const { order, pending } = await resolvePending(exchange, opts, prepared);
      try {
        const ids = await placeOrder.call(exchange, order);
        if (pending) settle(pending, { ids }, false);
        return ids;
      } catch (error) {
        if (pending) settle(pending, { error }, false);
        throw error;
      }
    };
  if (typeof placeOrders === 'function')
    exchange.placeOrders = async function wrappedPlaceOrders(opts: PlaceOrderOpts[]) {
      const sends: PlaceOrderOpts[] = [];
      const pending: PendingSend[] = [];
      try {
        for (const opt of opts) {
          const prepared = pendingSends.get(opt);
          pendingSends.delete(opt);
          const resolved = await resolvePending(exchange, opt, prepared);
          sends.push(resolved.order);
          if (resolved.pending) pending.push(resolved.pending);
        }
      } catch (error) {
        // the batch will not go: what it admitted holds nothing, and the rest are never sent
        for (const found of pending) for (const sendId of found.sendIds) releaseCliSend(found.account!, sendId);
        for (const opt of opts) pendingSends.delete(opt);
        throw error;
      }
      try {
        const ids = await placeOrders.call(exchange, sends);
        for (const found of pending) settle(found, { ids }, true);
        return ids;
      } catch (error) {
        for (const found of pending) settle(found, { error }, true);
        throw error;
      }
    };
};

/**
 * Every fill on a governed trade feeds its account's ledger, held or not (from the CLI's fill listener). A step the
 * crate refuses is printed, never thrown into the listener.
 */
export const noteCliEnforcedRiskFill = (exchange: ExchangeLike, fill: OrderFillEvent): void => {
  const host = cliEnforcedRiskHost();
  if (!host || !enforcedRiskPolicyRegistered()) return;
  const market = exchange.store?.markets?.find((m) => m.symbol === fill.symbol);
  if (!market) return;
  let gate: Gate;
  try {
    const settings = host.readSettings();
    if (settings.status === 'off') return;
    gate = { host, settings, account: host.accountOf(exchange) || undefined };
  } catch {
    // no settings to read: nothing can be governed, and the listener must not throw
    return;
  }
  try {
    const governed = cliGovernedAccount(baseOf(exchange, market, gate));
    if (governed.kind === 'governed') noteCliFill(governed.account, exchange, fill);
  } catch (error) {
    if (!isPolicyFailure(error)) throw error;
    host.report(`Enforced risk mode could not count a ${fill.symbol} fill: ${error.message}`);
  }
};

/**
 * An opening chase or TWAP under the mode (Sam, 2026-12-13): the crate gates the WHOLE algo at start as one opening,
 * capped to fit. Returns the size to start. A running algo is counted from its manager; a TWAP, which starts after
 * the command returns, holds the reservation the crate took until the manager shows it.
 */
export const gateCliAlgoStart = (exchange: ExchangeLike, input: CliAlgoStartInput): number => {
  if (input.reduceOnly) return input.nativeSize;
  const market = exchange.store?.markets?.find((m) => m.symbol === input.symbol);
  if (!market) return input.nativeSize;
  const gate = gateFor(exchange, input.kind);
  if (!gate) return input.nativeSize;
  const sendId = `cli-algo:${++sendSeq}`;
  const outcome = decide(() => {
    feedEvidence(exchange, market, gate.account);
    return cliAlgoStart({ ...baseOf(exchange, market, gate), input, sendId });
  }, input.kind);
  if (outcome.kind === 'ungoverned') return input.nativeSize;
  if (outcome.kind === 'refused') {
    if (outcome.ledger && gate.account) writeCliLedger(gate.account, outcome.ledger);
    return refuse(outcome.message);
  }
  const account = holdLedger(gate.account, exchange, outcome.ledger);
  if (outcome.reserved) {
    noteCliSendReserved(account, exchange, sendId, input.symbol);
    pendingAlgoStarts.add({
      account,
      exchange,
      symbol: input.symbol,
      side: input.side,
      sendId,
      at: Date.now(),
      before: new Set(runningTwapIds(exchange)),
    });
  }
  if (outcome.report) gate.host.report(outcome.report);
  return outcome.nativeSize;
};
