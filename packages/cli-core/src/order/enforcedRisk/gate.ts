import type { ExchangeLike } from '../../types';
import type { ExchangeName, Market, Order, OrderFillEvent, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { OpeningOrderSizing } from '@tealstreet/script-api-core/src/api/CoreApi.types';
import type {
  HostAdmittedOpening,
  HostOpeningAdmission,
  HostOpeningLeg,
} from '@tealstreet/script-api-core/src/adapter/HostBindings';
import type { CliEnforcedRiskHost, CliEnforcedRiskSettingsRead } from './host';
import type {
  CliAdmitInput,
  CliAdmitOutcome,
  CliAlgoStartInput,
  CliAlgoStartOutcome,
  CliAutoStopLeg,
  CliGateBase,
  EnforcedRiskReservations,
} from './policy';

import { OrderSide, OrderStopTriggerType, OrderType } from '@tealstreet/safe-cex/src/types';
import { getExchangeMetadata, resolveEnforcedRiskStopTrigger } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { ScriptValidationError } from '@tealstreet/script-api-core/src/order/ScriptValidationError';
import { cliSmallestOrder, cliTradeSpec, runningCliChases, runningCliTwaps } from './book';
import { cliEnforcedRiskHost } from './host';
import {
  answerCliSend,
  awaitCliFillSizes,
  hasFreshPositionsRead,
  heldCliLedger,
  heldCliSends,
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
  uncertainCliFill,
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
 * and applies the answer (the sent order, its reservation, the line to print). Where Auto SL is active for an
 * opening's side, the opening is admitted at send time (`CliAutoStopHost`). Inert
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

const isPolicyFailure = (error: unknown): error is Error =>
  error instanceof EnforcedRiskPolicyError || error instanceof EnforcedRiskReservationError;

const messageOf = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * The crate's answer. When it could not be asked, an opening refuses NotSent and a close passes unchecked
 * (undefined): a host failure never blocks a close (R3).
 */
const decide = <T>(run: () => T, opening: boolean, algo?: 'chase' | 'TWAP'): T | undefined => {
  try {
    return run();
  } catch (error) {
    if (!opening) return undefined;
    if (!isPolicyFailure(error)) throw error;
    return refuse(unavailable(error.message, algo));
  }
};

interface Gate {
  readonly host: CliEnforcedRiskHost;
  readonly account: string | undefined;
  readonly read: Exclude<CliEnforcedRiskSettingsRead, { readonly status: 'off' }>;
}

/**
 * A pushed revision may have moved the max loss, or an unread setting may be on: an opening waits for the read that
 * catches up rather than being decided by the one it supersedes. A close never waits (R3).
 */
const refuseUpdating = ({ read }: Gate, algo?: 'chase' | 'TWAP'): void => {
  if (read.status !== 'updating') return;
  refuse(unavailable(read.cause ?? 'your enforced risk settings are updating; try again in a moment', algo));
};

/**
 * The host and account an order is read for, or undefined when nothing could govern it: no host, the mode never
 * read or off. With the mode on and no policy registered, an opening refuses (fail closed); closes pass (R3).
 * An opening must still pass `refuseUpdating`, unless Auto SL's host waits for the read itself.
 */
const gateFor = (exchange: ExchangeLike, opening: boolean, algo?: 'chase' | 'TWAP'): Gate | undefined => {
  const host = cliEnforcedRiskHost();
  if (!host) return undefined;
  // parsing the stored settings is the crate's: a close never waits on it (R3), an opening refuses NotSent
  const read = decide(() => host.readSettings(), opening, algo);
  if (!read || read.status === 'off') return undefined;
  if (!enforcedRiskPolicyRegistered()) {
    if (!read.settings.enabled || !opening) return undefined;
    return refuse(unavailable('the enforced risk engine is not loaded', algo));
  }
  return { host, account: host.accountOf(exchange) || undefined, read };
};

/**
 * The order's market. Missing, nothing can be checked: with the mode on an opening refuses (fail closed) rather than
 * pass as ungoverned. Undefined: not governed here (a close, no host, or the mode off).
 */
const gatedMarket = (
  exchange: ExchangeLike,
  symbol: string,
  opening: boolean,
  algo?: 'chase' | 'TWAP',
): Market | undefined => {
  const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
  if (market || !opening) return market;
  const gate = gateFor(exchange, true, algo);
  if (!gate) return undefined;
  refuseUpdating(gate, algo);
  if (!gate.read.settings.enabled) return undefined;
  return refuse(unavailable(`the market for ${symbol} has not loaded; try again in a moment`, algo));
};

let sendSeq = 0;

/** Feed the evidence the store already holds to the account's ledger before a gate reads it. */
const feedEvidence = (exchange: ExchangeLike, market: Market, account: string | undefined): void => {
  exchange.syncAccountState?.();
  if (!account) return;
  settleAlgoStarts(account);
  noteCliPositions(account, exchange, market.symbol);
};

/** The stored read as the crate takes it: an `updating` one is the stored read, for what does not wait on it. */
const knownRead = (read: CliEnforcedRiskSettingsRead) =>
  read.status === 'updating' ? { ...read, status: 'known' as const } : read;

/** Everything the crate reads for one trade. */
const baseOf = (exchange: ExchangeLike, market: Market, gate: Gate): CliGateBase => {
  const { account } = gate;
  return {
    settings: knownRead(gate.host.readSettings()),
    ...(account ? { account } : {}),
    freshPositionsRead: hasFreshPositionsRead(exchange),
    trade: cliTradeSpec(exchange, market),
    chases: runningCliChases(exchange, market.symbol),
    twaps: runningCliTwaps(exchange, market.symbol),
    ledger: account ? heldCliLedger(account) : null,
    held: account ? heldCliSends(account) : [],
    sentBrackets: account ? sentBracketsOf(account, market.symbol) : {},
    at: Date.now(),
  };
};

/** As `baseOf`, for deciding a size: asks the engine for its smallest order, which no fill listener may do. */
const decisionBaseOf = (exchange: ExchangeLike, market: Market, gate: Gate): CliGateBase => {
  const base = baseOf(exchange, market, gate);
  return { ...base, trade: { ...base.trade, minimumAmount: cliSmallestOrder(exchange, market.symbol) } };
};

const admitInputOf = (
  exchange: ExchangeLike,
  market: Market,
  gate: Gate,
  order: PlaceOrderOpts,
  sendId: string,
  opening?: true,
): CliAdmitInput => {
  feedEvidence(exchange, market, gate.account);
  return {
    ...decisionBaseOf(exchange, market, gate),
    sendId,
    order: {
      symbol: order.symbol,
      side: order.side,
      type: order.type,
      amount: order.amount,
      ...(order.price !== undefined ? { price: order.price } : {}),
      ...(order.triggerPrice !== undefined ? { triggerPrice: order.triggerPrice } : {}),
      ...(order.stopLoss !== undefined ? { stopLoss: order.stopLoss } : {}),
      ...(order.reduceOnly ? { reduceOnly: true } : {}),
      ...(order.close ? { close: true } : {}),
      ...(order.timeInForce !== undefined ? { timeInForce: order.timeInForce } : {}),
      ...(opening ? { opening } : {}),
    },
  };
};

/** Store the crate's ledger and keep reading until the evidence releases what it holds. */
const keepLedger = (account: string, exchange: ExchangeLike, ledger: EnforcedRiskReservations): void => {
  writeCliLedger(account, ledger);
  // a resting reservation is released only by a venue read that no longer shows its order
  trackCliExchange(account, exchange);
  scheduleCliVenueReads(account);
};

/** The crate answered for a governed account: hold its ledger and keep reading until the evidence releases it. */
const holdLedger = (account: string | undefined, exchange: ExchangeLike, ledger: EnforcedRiskReservations): string => {
  if (!account) return refuse(unavailable('the engine admitted an order for no saved account'));
  keepLedger(account, exchange, ledger);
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

/** Auto SL's own stop the sent order carries, recorded as Auto SL's once the send is answered. */
interface OwnEntry extends CliAutoStopLeg {
  readonly symbol: string;
  readonly side: 'long' | 'short';
}

interface Admitted {
  readonly sent: PlaceOrderOpts;
  readonly account: string;
  /** Its reservations, already held: the decision and the reservation are one synchronous step. */
  readonly sendIds: readonly string[];
  /** Present only when it was sized down. */
  readonly sizing?: OpeningOrderSizing;
  readonly ownEntry?: OwnEntry;
}

const BITGET_VENUES: readonly string[] = ['bitget', 'bitgetusdc', 'bitgetinverse'];

/** An opening whose admission waits for the send: Auto SL's (tighten, then admit, as web does), or for a fill's size. */
interface Deferred {
  readonly deferred: true;
  /** Auto SL's host admits it; otherwise it only waits for the size of the last fill. */
  readonly autoStop: boolean;
  readonly market: Market;
  readonly order: PlaceOrderOpts;
  /** Its closing part was already sent (a script's split order): priced all as an opening. */
  readonly opening?: true;
}

const sideOf = (side: OrderSide): 'long' | 'short' => (side === OrderSide.Buy ? 'long' : 'short');

/**
 * The source of Auto SL's own stop on an entry, as web's `withAutoBracketTrigger` (TEAL-755): mark where the venue offers
 * it. The trader's own stop and planned stop keep theirs (TEAL-1163). KuCoin stays on last (the crate's
 * `MARK_UNMAINTAINABLE`) and takes one source for both legs, so the stop follows the trader's take profit there.
 */
const autoStopTriggers = (
  exchange: ExchangeLike,
  order: PlaceOrderOpts,
): Pick<PlaceOrderOpts, 'slTriggerType' | 'tpTriggerType'> => {
  if (exchange.name === 'kucoin') {
    if (order.takeProfit === undefined) return { slTriggerType: OrderStopTriggerType.LastPrice };
    const source = order.tpTriggerType ?? OrderStopTriggerType.LastPrice;
    return { slTriggerType: source, tpTriggerType: source };
  }
  const { bitgetAccountMode } = exchange;
  const slTriggerType = resolveEnforcedRiskStopTrigger(
    getExchangeMetadata(exchange.name as ExchangeName, { bitgetAccountMode, symbol: order.symbol }),
  );
  return slTriggerType ? { slTriggerType } : {};
};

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
    // a refusal after the book was read keeps the resting reservations it wrote, and the reads that release them
    if (outcome.ledger && gate.account) keepLedger(gate.account, exchange, outcome.ledger);
    return refuse(outcome.message);
  }
  const stopLoss = outcome.stopLoss ?? order.stopLoss;
  // Native Bitget refuses an Index trigger on every product and account mode. Refuse an Index stop here, before it is
  // reserved or Auto SL's source replaces it; an Index take-profit is passed through for the native refusal.
  if (
    BITGET_VENUES.includes(exchange.name) &&
    stopLoss !== undefined &&
    order.slTriggerType === OrderStopTriggerType.IndexPrice
  ) {
    // NotSent: keep the resting reservations the book read wrote, and release this send's own
    if (gate.account) {
      keepLedger(gate.account, exchange, outcome.ledger);
      if (outcome.reserved) releaseCliSend(gate.account, sendId);
    }
    return refuse('Bitget TP/SL cannot trigger from Index price. Choose Last or Mark price.');
  }
  const account = holdLedger(gate.account, exchange, outcome.ledger);
  storeSentBrackets(account, order.symbol, outcome.sentBrackets);
  if (outcome.reserved) noteCliSendReserved(account, exchange, sendId, order.symbol);

  const leg = outcome.autoStopLeg;
  // KuCoin sends the TP's source when one is set, so an opening's stop without a TP drops a stray TP source.
  const strayKucoinTpSource =
    !outcome.reduceOnly && exchange.name === 'kucoin' && stopLoss !== undefined && order.takeProfit === undefined;
  const { tpTriggerType: _strayTpSource, ...unbracketed } = order;
  const sent: PlaceOrderOpts = {
    ...(strayKucoinTpSource ? unbracketed : order),
    amount: outcome.amount,
    ...(outcome.reduceOnly ? { reduceOnly: true } : {}),
    ...(stopLoss !== undefined ? { stopLoss } : {}),
    // Auto SL's stop covers its own entry: a caller's position scope would make it the position's Full stop on fill
    // (Bybit), replacing the trader's, which the crate priced beside it
    ...(leg ? { ...autoStopTriggers(exchange, order), attachedStopScope: 'order' as const } : {}),
  };
  // past every refusal: the order goes, so say what it was sized down to
  if (outcome.sizing) gate.host.report(outcome.sizing.reason);
  return {
    sent,
    account,
    sendIds: outcome.reserved ? [sendId] : [],
    ...(outcome.sizing ? { sizing: outcome.sizing } : {}),
    ...(leg ? { ownEntry: { ...leg, symbol: order.symbol, side: sideOf(order.side) } } : {}),
  };
};

const autoStopActive = (gate: Gate, exchange: ExchangeLike, symbol: string, side: OrderSide): boolean =>
  gate.host.autoStop !== undefined &&
  gate.account !== undefined &&
  gate.host.autoStop.active(exchange, gate.account, symbol, sideOf(side));

/**
 * One order, decided by the crate and reserved, or deferred to its send where Auto SL is active for its side.
 * Undefined when the mode does not govern it (R3: a reduce-only order or close always passes and reserves nothing).
 * Throws `EnforcedRiskRefusalError` when nothing may be sent.
 */
const admitGated = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): Admitted | Deferred | undefined => {
  const opening = !(order.reduceOnly || order.close);
  const gate = gateFor(exchange, opening);
  if (!gate) return undefined;
  const autoStop = opening && autoStopActive(gate, exchange, order.symbol, order.side);
  if (autoStop || (waitsForFillSize(order) && gate.account && uncertainCliFill(gate.account, order.symbol)))
    return { deferred: true, autoStop, market, order };
  if (opening) refuseUpdating(gate);
  const sendId = `cli-send:${++sendSeq}`;
  const outcome = decide(() => cliAdmitOrder(admitInputOf(exchange, market, gate, order, sendId)), opening);
  return outcome && applyAdmission(gate, exchange, order, sendId, outcome);
};

/** A close never waits for a fill's size, nor does a stop or take profit, sent reduce-only or not. */
const waitsForFillSize = (order: PlaceOrderOpts): boolean =>
  !(order.reduceOnly || order.close) &&
  order.type !== OrderType.StopLoss &&
  order.type !== OrderType.TakeProfit &&
  order.type !== OrderType.TrailingStopLoss;

/** Why an opening may be refused or cut now and not in a moment. */
const fillSizePending = (symbol: string) =>
  `The size of your last ${symbol} fill is not confirmed yet. Try again in a moment.`;

/** The answer to an opening the wait ran out on: what refuses or cuts it may be the stand-in size, so it says so. */
const withFillSizePending = (
  account: string | undefined,
  symbol: string,
  outcome: CliAdmitOutcome,
): CliAdmitOutcome => {
  if (!account || !uncertainCliFill(account, symbol)) return outcome;
  const note = fillSizePending(symbol);
  if (outcome.kind === 'refused') return { ...outcome, message: `${outcome.message} ${note}` };
  if (outcome.kind !== 'admitted' || !outcome.sizing) return outcome;
  return { ...outcome, sizing: { ...outcome.sizing, reason: `${outcome.sizing.reason} ${note}` } };
};

/** The most an opening waits for the size of the last fill on its symbol to be confirmed. */
const FILL_SIZE_WAIT_MS = 2_000;

/** After the wait a size by a stand-in price counts, and one nothing says refuses. Nothing here governs a close. */
const refuseUnsized = (exchange: ExchangeLike, market: Market, gate: Gate, algo?: 'chase' | 'TWAP'): void => {
  if (!gate.account || uncertainCliFill(gate.account, market.symbol) !== 'unsized') return;
  if (decide(() => cliGovernedAccount(baseOf(exchange, market, gate)), true, algo)?.kind !== 'governed') return;
  refuse(`Not ${algo ? 'started' : 'sent'}. ${fillSizePending(market.symbol)}`);
};

/**
 * An opening admitted at its send, once the size of the last fill is known. Under Auto SL its host waits, tightens and
 * admits; the answer applies as a synchronous one.
 */
const admitAtSend = async (
  exchange: ExchangeLike,
  { market, order, opening, autoStop: ownedStop }: Deferred,
  until: number,
): Promise<Admitted | undefined> => {
  const waiting = gateFor(exchange, true);
  if (!waiting) return undefined;
  const waits = waitsForFillSize(order);
  if (waits && waiting.account) await awaitCliFillSizes(waiting.account, exchange, order.symbol, until);
  const gate = gateFor(exchange, true);
  if (!gate) return undefined;
  if (waits) refuseUnsized(exchange, market, gate);
  const sendId = `cli-send:${++sendSeq}`;
  // read fresh at each call: the maintainer reads it again after its tighten, then admits and holds in one step
  const inputOf = () => decide(() => admitInputOf(exchange, market, gate, order, sendId, opening), true)!;
  const apply = (outcome: CliAdmitOutcome) =>
    applyAdmission(
      gate,
      exchange,
      order,
      sendId,
      waits ? withFillSizePending(gate.account, order.symbol, outcome) : outcome,
    );
  const { autoStop } = gate.host;
  if (autoStop && gate.account && (ownedStop || autoStopActive(gate, exchange, order.symbol, order.side))) {
    try {
      return await autoStop.tightenThenAdmit({ exchange, account: gate.account, inputOf, apply });
    } catch (error) {
      if (error instanceof EnforcedRiskRefusalError) throw error;
      return refuse(autoStopFailed(messageOf(error)));
    }
  }
  refuseUpdating(gate);
  return apply(decide(() => cliAdmitOrder(inputOf()), true)!);
};

/** The trader's size-less stop on a side Auto SL may hold: the slot changes hands just before it is sent. */
interface TraderFullStop {
  readonly account: string;
  readonly symbol: string;
  readonly side: 'long' | 'short';
}

/** An order the gate reserved, or deferred, and has not seen dispatched yet. */
interface PendingSend {
  readonly account?: string;
  readonly sendIds: readonly string[];
  readonly exchange: ExchangeLike;
  readonly deferred?: Deferred;
  readonly ownEntry?: OwnEntry;
}

const pendingSends = new WeakMap<PlaceOrderOpts, PendingSend>();

const pendingOf = (exchange: ExchangeLike, held: Admitted): PendingSend => ({
  account: held.account,
  sendIds: held.sendIds,
  exchange,
  ...(held.ownEntry ? { ownEntry: held.ownEntry } : {}),
});

/** Auto SL's own stops: sent through the same placement, never the trader's (web sends them apart too). */
const autoStopSends = new WeakSet<PlaceOrderOpts>();

/** Mark the maintainer's own stop before it is sent, so the trader's hand-off never takes it for theirs. */
export const asAutoStopSend = (order: PlaceOrderOpts): PlaceOrderOpts => {
  autoStopSends.add(order);
  return order;
};

/**
 * A stop the trader sets for the whole position (web `createStopLossOrder`, TEAL-645): Bybit keeps one Full slot per
 * position and may keep Auto SL's id in it, so the slot must become the trader's or Auto SL would move their stop.
 * Read from the order itself, so every send of it (a command's, a script's, a batch's, a retry) hands the slot over.
 */
const traderFullStopOf = (exchange: ExchangeLike, order: PlaceOrderOpts): TraderFullStop | undefined => {
  if (order.type !== OrderType.StopLoss || !(order.amount === 0 || order.close === true)) return undefined;
  if (autoStopSends.has(order) || handingOver.has(order)) return undefined;
  const host = cliEnforcedRiskHost();
  if (!host?.autoStop?.takeFullSlot) return undefined;
  const account = host.accountOf(exchange);
  // a sell stop guards a long
  return account
    ? { account, symbol: order.symbol, side: order.side === OrderSide.Sell ? 'long' : 'short' }
    : undefined;
};

const admittedAtSend = new WeakMap<PlaceOrderOpts, PlaceOrderOpts>();

/** What went to the venue for an order `prepareCliOrder` returned: Auto SL may size it and attach a stop at the send. */
export const cliOrderAsSent = (prepared: PlaceOrderOpts): PlaceOrderOpts => admittedAtSend.get(prepared) ?? prepared;

const sendChecks = new WeakMap<PlaceOrderOpts, (sent: PlaceOrderOpts) => void>();

/**
 * Asks `check` of an order `prepareCliOrder` returned as it goes out: Auto SL's admission may take seconds, in which the
 * price moves. A throw refuses the order and gives its reservation back.
 */
export const checkCliOrderAtSend = (prepared: PlaceOrderOpts, check: (sent: PlaceOrderOpts) => void): void => {
  sendChecks.set(prepared, check);
};

/** A deferred send admitted now: the order to send and the reservation to settle (none when ungoverned). */
const resolvePending = async (
  exchange: ExchangeLike,
  order: PlaceOrderOpts,
  pending: PendingSend | undefined,
  until: number,
): Promise<{ order: PlaceOrderOpts; pending: PendingSend | undefined }> => {
  if (!pending?.deferred) return { order, pending };
  const held = await admitAtSend(exchange, pending.deferred, until);
  try {
    sendChecks.get(order)?.(held?.sent ?? order);
  } catch (error) {
    if (held) settle(pendingOf(exchange, held), { error: { outcome: 'notSent' } }, false);
    throw error;
  }
  if (held) admittedAtSend.set(order, held.sent);
  return held ? { order: held.sent, pending: pendingOf(exchange, held) } : { order, pending: undefined };
};

/**
 * The enforced-risk step of `prepareCliOrder`, on the already rounded and clamped order. Returns the order to send:
 * unchanged when the mode does not govern it, otherwise sized to fit and carrying the stop it was checked against.
 * Throws `EnforcedRiskRefusalError` when nothing may be sent. The caller must read `exchange.placeOrder` after
 * this returns: the first reservation (or deferred Auto SL admission) on an exchange installs the wrapper.
 */
export const gateCliOrder = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): PlaceOrderOpts => {
  const traderFullStop = traderFullStopOf(exchange, order);
  if (traderFullStop) {
    // asked while preparing too: `breakeven` prepares before it cancels the stop it replaces, so an order the hand-off
    // would refuse must not cost the position that stop. The send asks again as it takes the slot.
    const { account, symbol, side } = traderFullStop;
    const refused = cliEnforcedRiskHost()?.autoStop?.fullSlotRefusal?.(exchange, account, symbol, side);
    if (refused) refuse(refused);
    installCliEnforcedRiskSettlement(exchange);
    return order;
  }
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
      const market = gatedMarket(exchange, order.symbol, !(order.reduceOnly || order.close));
      admitted.push(market ? admitGated(exchange, market, order) : undefined);
    }
  } catch (error) {
    releaseAll(admitted.map((held) => (held && !('deferred' in held) ? pendingOf(exchange, held) : undefined)));
    throw error;
  }
  if (admitted.every((held) => held === undefined)) return undefined;
  const batch = orders.length > 1;
  const sizing = admitted.flatMap((held) => (held && !('deferred' in held) && held.sizing ? [held.sizing] : []));
  const slots: (PendingSend | undefined)[] = admitted.map((held) =>
    !held ? undefined : 'deferred' in held ? { sendIds: [], exchange, deferred: held } : pendingOf(exchange, held),
  );
  /** The call already settled (its dispatch timed out): a later admission holds nothing and sends nothing. */
  let settled = false;
  // each opening leg as the adapter split it, sent with the terms the crate admitted (its size and Auto SL's stop),
  // which the adapter takes before it freezes the order. Any close in the call already went, so every leg is admitted
  // all as an opening, against a position the store may still show open (an add earns no closing credit anyway)
  const admitDeferred = async (legs: readonly HostOpeningLeg[] = []) => {
    const until = Date.now() + FILL_SIZE_WAIT_MS;
    const admittedLegs: (HostAdmittedOpening | undefined)[] = [];
    for (const leg of legs) {
      const slot = slots[leg.index];
      if (!slot?.deferred) {
        admittedLegs.push(undefined);
        continue;
      }
      const held = await admitAtSend(exchange, { ...slot.deferred, order: leg.order, opening: true }, until);
      slots[leg.index] = held && pendingOf(exchange, held);
      if (settled) {
        releaseAll([slots[leg.index]]);
        slots[leg.index] = undefined;
        return refuse(unavailable('the order was settled before its admission finished'));
      }
      admittedLegs.push(held && { order: held.sent, ...(held.sizing ? { sizing: held.sizing } : {}) });
    }
    return admittedLegs;
  };
  const sentOrders = orders.map((order, index) => {
    const held = admitted[index];
    return held && !('deferred' in held) ? held.sent : order;
  });
  return {
    orders: sentOrders,
    ...(sizing.length > 0 ? { sizing } : {}),
    ...(slots.some((slot) => slot?.deferred) ? { beforeSend: admitDeferred } : {}),
    reserve: () => (outcome) => {
      settled = true;
      for (const [index, slot] of slots.entries()) {
        if (!slot || slot.deferred) continue;
        // an acknowledged dispatch names each order's own receipt: its opening settles on that, as a single send
        const own = outcome.results?.find((row) => row.index === index)?.parts.find((part) => part.kind === 'opening');
        if (own && own.outcome === 'accepted') settle(slot, { ids: own.orderIds }, false);
        // a failure that still placed part of the order (an entry beside a refused leg) keeps what it placed
        else if (own) settle(slot, { error: partError(own) }, false);
        // a native batch that failed: each order by the entry carrying its own client id
        else if (batch && outcome.error !== undefined)
          settleBatchFailure(slot, outcome.error, batchEntryOutcomes(outcome.error, sentOrders)?.[index]);
        else settle(slot, outcome, batch, batch ? idOfOrder(outcome.ids, orders.length, index) : outcome.ids);
      }
    },
  };
};

/**
 * A failed part as the settlement reads one: what it placed may be live, and the first id it placed is its entry (a
 * venue places a bracket's legs after their entry), as a single send's placement journal says.
 */
const partError = (part: { readonly outcome: string; readonly orderIds: readonly string[] }) => ({
  outcome: part.outcome,
  partialOrderIds: part.orderIds,
  ...(part.orderIds.length > 0
    ? { elements: [{ role: 'entry', status: 'placed', orderIds: [part.orderIds[0]] }] }
    : {}),
});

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

interface PlacementElement {
  readonly role?: unknown;
  readonly status?: unknown;
  readonly orderIds?: unknown;
}

/** web `placedEntryIds`: the venue ids of entry legs a failed write's journal shows placed. */
const placedEntryIds = (error: unknown): string[] => {
  const elements = (error as { elements?: unknown } | null)?.elements;
  if (!Array.isArray(elements)) return [];
  return (elements as PlacementElement[]).flatMap((element) =>
    element?.role === 'entry' && element.status === 'placed' && Array.isArray(element.orderIds)
      ? element.orderIds.filter((id): id is string => typeof id === 'string')
      : [],
  );
};

/** One order of a failed batch: the entry ids it placed, or that its entry was surely never placed. */
interface BatchEntryOutcome {
  readonly placed: readonly string[];
  readonly unsent: boolean;
}

/**
 * A failed batch's entry outcomes, per order: an order's is the one entry element carrying its own client order id. A
 * venue may plan a batch out of input order (Binance USD-M places regular orders before algo ones), so position
 * proves nothing; an order with no id, or none or several matching, is told apart from none. Where every order carries
 * attached legs (so each plans an entry element) and the journal holds one entry per order, all of them surely never
 * placed, the whole batch placed nothing, in any order (GRVT mints its own ids).
 */
const batchEntryOutcomes = (
  error: unknown,
  orders: readonly PlaceOrderOpts[],
): (BatchEntryOutcome | undefined)[] | undefined => {
  const elements = (error as { elements?: unknown } | null)?.elements;
  if (!Array.isArray(elements)) return undefined;
  const entries = (elements as (PlacementElement & { clientOrderId?: unknown })[]).filter(
    (element) => element?.role === 'entry',
  );
  const outcomeOf = (entry: PlacementElement): BatchEntryOutcome => {
    const ids = Array.isArray(entry.orderIds) ? entry.orderIds : [];
    return {
      placed: placedEntryIds({ elements: [entry] }),
      unsent: (entry.status === 'notSent' || entry.status === 'rejected') && ids.length === 0,
    };
  };
  const noneWent =
    entries.length === orders.length &&
    orders.every((order) => order.stopLoss !== undefined || order.takeProfit !== undefined) &&
    entries.every((entry) => outcomeOf(entry).unsent);
  return orders.map((order) => {
    if (noneWent) return { placed: [], unsent: true };
    const id = order.clientOrderId;
    if (!id || orders.filter((other) => other.clientOrderId === id).length !== 1) return undefined;
    const own = entries.filter((entry) => entry.clientOrderId === id);
    return own.length === 1 ? outcomeOf(own[0]) : undefined;
  });
};

/** Settle one order of a failed batch by its own entry outcome where the journal tells it apart. */
const settleBatchFailure = (pending: PendingSend, error: unknown, outcome: BatchEntryOutcome | undefined): void => {
  // its entry surely never went: nothing of this order is on the venue
  if (outcome?.unsent) settle(pending, { error: { outcome: 'notSent' } }, false, undefined, []);
  else settle(pending, { error }, true, undefined, outcome?.placed ?? []);
};

/** web `mayHaveTakenEffect`: anything but a definitive refusal that placed nothing may be on the venue. */
export const mayHaveTakenEffect = (error: unknown): boolean => {
  const partial = (error as { partialOrderIds?: unknown; partialOrderCount?: unknown } | null) ?? {};
  if (
    (Array.isArray(partial.partialOrderIds) && partial.partialOrderIds.length > 0) ||
    Number(partial.partialOrderCount) > 0
  )
    return true;
  return !definitelyNotSent(error);
};

/**
 * web's settle (TEAL-645): an entry that carried Auto SL's stop is Auto SL's, and so is the leg it leaves. `ownIds`
 * are this entry's own ids: a batch's only where it answered exactly one id per order, in order.
 */
const noteOwnEntry = (
  pending: PendingSend,
  result: { ids?: readonly string[]; error?: unknown },
  ownIds: readonly string[] | undefined,
  placed: readonly string[],
) => {
  const { account, ownEntry } = pending;
  const autoStop = cliEnforcedRiskHost()?.autoStop;
  if (!account || !ownEntry || !autoStop?.noteOwnEntry) return;
  const ids = result.error === undefined ? (ownIds ?? []) : [];
  autoStop.noteOwnEntry(pending.exchange, account, {
    ...ownEntry,
    entryIds: [...ids, ...placed],
    mayBePlaced: result.error === undefined || mayHaveTakenEffect(result.error),
  });
};

/** A batch that answered exactly one id per order, in order: the id `index` placed. Otherwise none is known. */
const idOfOrder = (ids: readonly string[] | undefined, orders: number, index: number): readonly string[] | undefined =>
  ids && ids.length === orders ? [ids[index]] : undefined;

const settle = (
  pending: PendingSend,
  result: { ids?: readonly string[]; error?: unknown },
  batch: boolean,
  ownIds: readonly string[] | undefined = batch ? undefined : result.ids,
  // a failed batch's journal names entries of every order in it: only this order's, where they can be told apart
  placed: readonly string[] = batch ? [] : placedEntryIds(result.error),
) => {
  const { account } = pending;
  if (!account) return;
  // the order is out: a record that fails is told, and never becomes the order's own failure
  const record = (step: () => void) => {
    try {
      step();
    } catch (error) {
      cliEnforcedRiskHost()?.report(`Enforced risk mode could not record an order's answer: ${messageOf(error)}`);
    }
  };
  record(() => noteOwnEntry(pending, result, ownIds, placed));
  for (const sendId of pending.sendIds)
    record(() => {
      if (result.error !== undefined) {
        // a refusal that placed part of the order still holds what it placed
        if (!mayHaveTakenEffect(result.error)) releaseCliSend(account, sendId);
        else unansweredCliSend(account, sendId, placed);
      } else if (ownIds && ownIds.length > 0) answerCliSend(account, sendId, ownIds);
      // a batch answer that cannot be mapped to its orders: each waits for a venue read
      else unansweredCliSend(account, sendId);
    });
};

const installed = new WeakSet<object>();

/**
 * web `createStopLossOrder`'s hand-off (TEAL-645): refused while an own HyroTrader entry's bracket rests on the side
 * (it would replace this stop on fill), otherwise the slot is the trader's from now on, handed back to Auto SL only
 * if the send is refused for sure. A stop always goes when no Auto SL runs here (R3).
 */
const sendTraderFullStop = async <T>(
  exchange: ExchangeLike,
  stop: TraderFullStop,
  order: PlaceOrderOpts,
  send: () => Promise<T>,
): Promise<T> => {
  const taken = takeFullSlot(exchange, stop);
  // a venue whose placeOrder sends through its own placeOrders hands this order over once
  handingOver.add(order);
  try {
    const ids = await send();
    settleFullSlot(exchange, taken, true);
    return ids;
  } catch (error) {
    settleFullSlot(exchange, taken, mayHaveTakenEffect(error));
    throw error;
  } finally {
    handingOver.delete(order);
  }
};

/** Trader stops whose hand-off is in progress: a nested send of the same order is not another hand-off. */
const handingOver = new WeakSet<PlaceOrderOpts>();

/**
 * Each side's hand-offs still in flight. The slot goes back to Auto SL only once every overlapping trader stop on the
 * side was refused for sure, with every id any of them took: one that may have been placed keeps it theirs.
 */
interface SlotHandoff {
  readonly ids: Set<string>;
  open: number;
  kept: boolean;
}
const slotHandoffs = new Map<string, SlotHandoff>();

interface TakenSlot {
  readonly stop: TraderFullStop;
  readonly key: string;
}

/** The slot is the trader's from now on. Throws the refusal when it may not be. */
const takeFullSlot = (exchange: ExchangeLike, stop: TraderFullStop, edited?: readonly string[]): TakenSlot => {
  const autoStop = cliEnforcedRiskHost()?.autoStop;
  const { account, symbol, side } = stop;
  const handoff = edited
    ? autoStop?.takeFullSlot?.(exchange, account, symbol, side, edited)
    : autoStop?.takeFullSlot?.(exchange, account, symbol, side);
  if (handoff && 'refused' in handoff) return refuse(handoff.refused);
  const key = JSON.stringify([stop.account, stop.symbol, stop.side]);
  const state = slotHandoffs.get(key) ?? { ids: new Set<string>(), open: 0, kept: false };
  for (const id of handoff?.taken ?? []) state.ids.add(id);
  state.open++;
  slotHandoffs.set(key, state);
  return { stop, key };
};

/**
 * The trader moves a stop that may be Auto SL's own (`breakeven` edits the one covering the position): it is theirs from
 * the edit on, or Auto SL would move it back. Handed back only if the edit was refused for sure.
 */
export const editTraderStop = async (
  exchange: ExchangeLike,
  stop: Order,
  edit: () => Promise<string[]>,
): Promise<string[]> => {
  const host = cliEnforcedRiskHost();
  const account = host?.autoStop?.takeFullSlot ? host.accountOf(exchange) : undefined;
  if (!account) return edit();
  const trader: TraderFullStop = {
    account,
    symbol: stop.symbol,
    side: stop.side === OrderSide.Sell ? 'long' : 'short',
  };
  const taken = takeFullSlot(exchange, trader, [stop.id]);
  try {
    const ids = await edit();
    // an edit that cancels and places again answers a new id, which may still carry Auto SL's tag
    const renamed = ids.filter((id) => id !== stop.id);
    if (renamed.length > 0) host?.autoStop?.takeFullSlot?.(exchange, account, trader.symbol, trader.side, renamed);
    settleFullSlot(exchange, taken, true);
    return ids;
  } catch (error) {
    settleFullSlot(exchange, taken, mayHaveTakenEffect(error));
    throw error;
  }
};

/** One hand-off settled: `placed` unless its send was refused for sure. */
const settleFullSlot = (exchange: ExchangeLike, { stop, key }: TakenSlot, placed: boolean) => {
  const state = slotHandoffs.get(key);
  if (!state) return;
  state.open--;
  if (placed) state.kept = true;
  if (state.open > 0) return;
  slotHandoffs.delete(key);
  if (!state.kept && state.ids.size > 0)
    cliEnforcedRiskHost()?.autoStop?.restoreFullSlot?.(exchange, stop.account, [...state.ids]);
};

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
      const traderFullStop = traderFullStopOf(exchange, opts);
      if (traderFullStop)
        return sendTraderFullStop(exchange, traderFullStop, opts, () => placeOrder.call(exchange, opts));
      const { order, pending } = await resolvePending(exchange, opts, prepared, Date.now() + FILL_SIZE_WAIT_MS);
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
      const pending: { readonly found: PendingSend; readonly index: number }[] = [];
      const taken: TakenSlot[] = [];
      const until = Date.now() + FILL_SIZE_WAIT_MS;
      const settleTaken = (placed: boolean) => {
        for (const slot of taken) settleFullSlot(exchange, slot, placed);
      };
      try {
        for (const opt of opts) {
          const prepared = pendingSends.get(opt);
          pendingSends.delete(opt);
          const resolved = await resolvePending(exchange, opt, prepared, until);
          if (resolved.pending) pending.push({ found: resolved.pending, index: sends.length });
          sends.push(resolved.order);
        }
        // as a single stop's: the slot is the trader's just before the send
        for (const send of sends) {
          const stop = traderFullStopOf(exchange, send);
          if (stop) taken.push(takeFullSlot(exchange, stop));
        }
      } catch (error) {
        settleTaken(false);
        // the batch will not go: what it admitted holds nothing, and the rest are never sent
        for (const { found } of pending) for (const sendId of found.sendIds) releaseCliSend(found.account!, sendId);
        // the legs after the refusal were reserved when prepared and will never reach the venue
        releaseUnsentCliOrders(opts);
        throw error;
      }
      try {
        const ids = await placeOrders.call(exchange, sends);
        settleTaken(true);
        for (const { found, index } of pending) settle(found, { ids }, true, idOfOrder(ids, sends.length, index));
        return ids;
      } catch (error) {
        settleTaken(mayHaveTakenEffect(error));
        const outcomes = batchEntryOutcomes(error, sends);
        for (const { found, index } of pending) settleBatchFailure(found, error, outcomes?.[index]);
        throw error;
      }
    };
};

/**
 * Every fill on a governed trade feeds its account's ledger, held or not (from the CLI's fill listener). A step the
 * crate refuses is printed, never thrown into the listener.
 */
export const noteCliEnforcedRiskFill = (exchange: ExchangeLike, fill: OrderFillEvent): void => {
  const market = exchange.store?.markets?.find((m) => m.symbol === fill.symbol);
  if (!market) return;
  const gate = gateFor(exchange, false);
  if (!gate) return;
  try {
    const governed = cliGovernedAccount(baseOf(exchange, market, gate));
    if (governed.kind === 'governed') noteCliFill(governed.account, exchange, fill);
  } catch (error) {
    if (!isPolicyFailure(error)) throw error;
    gate.host.report(`Enforced risk mode could not count a ${fill.symbol} fill: ${error.message}`);
  }
};

/** `gateCliAlgoStart` decides at once: an opening algo awaits this first, so the last fill's size is confirmed. */
export const awaitCliAlgoFillSizes = async (
  exchange: ExchangeLike,
  { symbol, reduceOnly, kind }: Pick<CliAlgoStartInput, 'symbol' | 'reduceOnly' | 'kind'>,
): Promise<void> => {
  const account = reduceOnly ? undefined : gateFor(exchange, true, kind)?.account;
  if (account) await awaitCliFillSizes(account, exchange, symbol, Date.now() + FILL_SIZE_WAIT_MS);
};

/**
 * An opening chase or TWAP under the mode (Sam, 2026-12-13): the crate gates the WHOLE algo at start as one opening,
 * capped to fit. Returns the size to start. A running algo is counted from its manager; a TWAP, which starts after
 * the command returns, holds the reservation the crate took until the manager shows it.
 */
export const gateCliAlgoStart = (exchange: ExchangeLike, input: CliAlgoStartInput): number => {
  const market = gatedMarket(exchange, input.symbol, !input.reduceOnly, input.kind);
  if (!market) return input.nativeSize;
  const gate = gateFor(exchange, !input.reduceOnly, input.kind);
  if (!gate) return input.nativeSize;
  if (!input.reduceOnly) {
    refuseUpdating(gate, input.kind);
    refuseUnsized(exchange, market, gate, input.kind);
  }
  const sendId = `cli-algo:${++sendSeq}`;
  // a side Auto SL runs is priced as a direct order is: at its frozen max loss, never mid-takeover (the maintainer's)
  const { autoStop } = gate.host;
  const viaAutoStop = !input.reduceOnly && autoStopActive(gate, exchange, input.symbol, input.side);
  if (viaAutoStop && !autoStop?.algoStart)
    return refuse(unavailable('auto stop loss cannot price it in this CLI session', input.kind));
  const outcome = decide(
    (): CliAlgoStartOutcome => {
      feedEvidence(exchange, market, gate.account);
      const gated = { ...decisionBaseOf(exchange, market, gate), input, sendId };
      return viaAutoStop ? autoStop!.algoStart!(exchange, gate.account!, gated) : cliAlgoStart(gated);
    },
    !input.reduceOnly,
    input.kind,
  );
  if (!outcome || outcome.kind === 'ungoverned') return input.nativeSize;
  const uncertain = !input.reduceOnly && gate.account && uncertainCliFill(gate.account, input.symbol);
  const pending = uncertain ? ` ${fillSizePending(input.symbol)}` : '';
  if (outcome.kind === 'refused') {
    if (outcome.ledger && gate.account) keepLedger(gate.account, exchange, outcome.ledger);
    return refuse(`${outcome.message}${pending}`);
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
  if (outcome.report) gate.host.report(`${outcome.report}${pending}`);
  return outcome.nativeSize;
};
