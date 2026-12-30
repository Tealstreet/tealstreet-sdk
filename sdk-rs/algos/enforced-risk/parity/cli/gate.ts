// The CLI gate's TypeScript as it shipped before TEAL-751 moved it into the crate, kept here only as the
// parity oracle for `cliFamilies.ts`; nothing else imports it. Change it only with `src/cli_gate.rs`,
// for a deliberate change of the CLI's rule.

import type { ExchangeLike } from '../../../../../packages/cli-core/src/types';
import type { Market, OrderFillEvent, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskBook,
  EnforcedRiskCandidate,
  EnforcedRiskLeg,
  EnforcedRiskOutcome,
  EnforcedRiskSend,
} from '@tealstreet/script-api-core/src/order/enforcedRisk';
import type { EnforcedRiskAccountPolicy } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';

import type { OpeningOrderSizing } from '@tealstreet/script-api-core/src/api/CoreApi.types';
import type { HostOpeningAdmission } from '@tealstreet/script-api-core/src/adapter/HostBindings';

import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { fillEventUnits } from '@tealstreet/safe-cex/src/exchanges/fillEventUnits';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { enforceOpeningRisk, readEnforcedRiskBudget } from '@tealstreet/script-api-core/src/order/enforcedRisk';
import {
  EnforcedRiskReservationError,
  reserveRestingEntries,
  withReservations,
} from '@tealstreet/script-api-core/src/order/enforcedRiskReservations';
import { marketEntryStopLimit } from '@tealstreet/script-api-core/src/order/enforcedRiskPlannedStopVenues';
import { resolveEnforcedRiskAccount } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { riskCurrencyOf } from '@tealstreet/script-api-core/src/order/riskCurrency';
import { ScriptValidationError } from '@tealstreet/script-api-core/src/order/ScriptValidationError';
import { buildCliEnforcedRiskBook } from './book';
import { cliEnforcedRiskHost } from './host';
import {
  answerCliSend,
  cliLedgerOf,
  hasFreshPositionsRead,
  isHedgedTrade,
  noteCliFill,
  noteCliPositions,
  noteSentBracket,
  releaseCliSend,
  reserveCliSends,
  resetCliLedgers,
  scheduleCliVenueReads,
  sentBracketsOf,
  trackCliExchange,
  unansweredCliSend,
  writeCliLedger,
} from './ledger';
import { cliRiskMessages } from './messages';

/**
 * Enforced risk mode in the standalone CLI (TEAL-471). The trader's synced `trade.enforcedRiskMode` setting governs
 * CLI openings exactly as it governs the web app's: every opening order goes through the shared core's
 * `enforceOpeningRisk` in `'cap'` mode (Sam, 2026-12-11), so an order too big for the max loss is sized down to
 * the largest size that fits and refused only when nothing fits, below the market minimum, or for the reasons a
 * web order is refused. A sized-down order is never silent. Reduce-only orders and closes always pass (R3), and
 * cancels never reach this file. Inert unless the CLI registered a host (`setCliEnforcedRiskHost`).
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

// the core's wording where the CLI, not the venue, is what cannot attach the stop (it never attaches one to a resting order)
const CORE_RESTING_NEEDS_STOP = "This venue can't attach a stop loss to a resting order of this type.";
const FLIP_REFUSED_PREFIX = 'Not sent: this order would flip the position, and its opening part is refused. ';
const FLIP_REFUSED_SUFFIX = ' A reduce-only close of the existing position goes through.';

/** The core's refusal as the CLI says it: the venue's own limit is left as the core words it. */
const refusalText = (message: string, book: EnforcedRiskBook) =>
  book.entryStopRefused?.resting
    ? message
    : message.replace(CORE_RESTING_NEEDS_STOP, cliRiskMessages.restingNeedsStop());

/** Only the reason a flip's opening part was refused: the close-only line already says what was sent. */
const flipRefusalReason = (message: string) =>
  message.startsWith(FLIP_REFUSED_PREFIX) && message.endsWith(FLIP_REFUSED_SUFFIX)
    ? message.slice(FLIP_REFUSED_PREFIX.length, message.length - FLIP_REFUSED_SUFFIX.length)
    : message;

const positive = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value) && value > 0;

/**
 * The account's policy for an order on this market, or undefined when the mode does not govern it (spot, options,
 * no host, mode off or exempt). Throws when the mode governs but the order's account cannot be named.
 */
const governedPolicy = (
  exchange: ExchangeLike,
  market: Pick<Market, 'isSpot' | 'option'>,
  algo?: 'chase' | 'TWAP',
):
  | {
      account: string;
      policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>;
      host: NonNullable<ReturnType<typeof cliEnforcedRiskHost>>;
    }
  | undefined => {
  const host = cliEnforcedRiskHost();
  if (!host || market.isSpot || market.option) return undefined;
  const read = host.readSettings();
  if (read.status === 'off' || !read.settings.enabled) return undefined;
  const account = host.accountOf(exchange);
  if (!account) return refuse(cliRiskMessages.accountUnknown());
  const policy = resolveEnforcedRiskAccount(read.settings, account);
  if (policy.kind !== 'enforced') return undefined;
  // no fresh positions read and no countable fills: a send could never be released, and would count twice
  if (!hasFreshPositionsRead(exchange) && fillEventUnits(exchange.name) === undefined)
    return refuse(cliRiskMessages.cannotConfirmFills(exchange.name, algo));
  return { account, policy, host };
};

const plannedStopsOf = () => {
  const read = cliEnforcedRiskHost()?.readSettings();
  return read?.status === 'known' ? read.plannedStops : {};
};

/** The smallest order the venue takes, in order units, as its engine states it. */
const nativeMinimumOf = (exchange: ExchangeLike, symbol: string): number =>
  exchange.sliceMinimum?.(symbol, { reduceOnly: true })?.minimum ?? 0;

interface ReadBook {
  readonly book: EnforcedRiskBook;
  readonly hedged: boolean;
}

/**
 * Whether an outcome rests on a balance still to be read (web's `planOpening`): under a percentage max loss, everything
 * but an order that only closes. A fixed max loss never waits.
 */
const waitsForBalance = (
  book: EnforcedRiskBook,
  policy: Extract<EnforcedRiskAccountPolicy, { kind: 'enforced' }>,
  outcome: EnforcedRiskOutcome,
): boolean =>
  policy.maxLoss.kind === 'percentOfAdjustedBalance' &&
  !Number.isFinite(book.adjustedBalance) &&
  (!outcome.send || outcome.capped || outcome.sends.some((part) => !part.reduceOnly));

/** A TWAP admitted at its gate that its manager does not show yet: its reservation stands in for it. */
interface PendingAlgoStart {
  readonly account: string;
  readonly exchange: ExchangeLike;
  readonly symbol: string;
  readonly side: OrderSide;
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

/** The core's book with this process's reservations, every resting opening order reserved first (as web does). */
const readBook = (
  exchange: ExchangeLike,
  account: string,
  market: Market,
  policy: EnforcedRiskAccountPolicy,
): ReadBook => {
  exchange.syncAccountState?.();
  settleAlgoStarts(account);
  noteCliPositions(account, exchange, market.symbol);
  const base = buildCliEnforcedRiskBook({
    exchange,
    account,
    market,
    policy,
    plannedStops: plannedStopsOf(),
    sentBrackets: sentBracketsOf(account, market.symbol),
  });
  const hedged = isHedgedTrade(account, exchange, market.symbol);
  writeCliLedger(
    account,
    reserveRestingEntries(cliLedgerOf(account), base, account, market.symbol, { at: Date.now(), hedged }),
  );
  // a resting reservation is released only by a venue read that no longer shows its order
  trackCliExchange(account, exchange);
  scheduleCliVenueReads(account);
  return { book: withReservations(base, cliLedgerOf(account), account, market.symbol), hedged };
};

/** Flat, the planned stop the decision uses is the farther of the plan and the stop the order carries. */
const withOwnStop = (book: EnforcedRiskBook, side: OrderSide, own: number | undefined): EnforcedRiskBook => {
  if (own === undefined) return book;
  const planned = book.plannedStops ?? {};
  return {
    ...book,
    plannedStops:
      side === OrderSide.Buy
        ? { ...planned, long: planned.long === undefined ? own : Math.min(planned.long, own) }
        : { ...planned, short: planned.short === undefined ? own : Math.max(planned.short, own) },
  };
};

/**
 * The core reads a planned stop only while flat, so beside a position whose stops are all sized an order's own stop goes
 * in as its attached one; the fold alone left it without a stop, and it was refused.
 */
const openingWithOwnStop = (book: EnforcedRiskBook, candidate: EnforcedRiskCandidate, own: number | undefined) => {
  const folded = withOwnStop(book, candidate.side, own);
  const outcome = enforceOpeningRisk(folded, candidate, 'cap');
  const sentWithIt =
    outcome.send && !outcome.capped && outcome.sends.every((part) => part.reduceOnly || part.bracketStop === own);
  const atOnce = candidate.legs.every((leg) => leg.marketFilled && leg.trigger === undefined);
  const attachable = atOnce || book.attachedStopOnResting === true;
  const side = candidate.side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
  if (
    own === undefined ||
    sentWithIt ||
    !attachable ||
    readEnforcedRiskBudget(book, side)?.stopState !== 'sizedLadder'
  )
    return { decisionBook: folded, candidate, outcome };
  const attached: EnforcedRiskCandidate = { ...candidate, attachedStop: own };
  return { decisionBook: book, candidate: attached, outcome: enforceOpeningRisk(book, attached, 'cap') };
};

interface Sizing {
  readonly requested: number;
  readonly sent: number;
  readonly reason: string;
  readonly maxLoss?: number;
  readonly currency: string;
}

/** What a capped outcome reports: requested and sent opening size and why. Undefined when nothing was sized down. */
const sizingOf = (
  book: EnforcedRiskBook,
  candidate: EnforcedRiskCandidate,
  outcome: Extract<EnforcedRiskOutcome, { send: true }>,
  sends: readonly EnforcedRiskSend[],
): Sizing | undefined => {
  const { decision } = outcome;
  if (!outcome.capped || decision.kind === 'allow') return undefined;
  const currency = riskCurrencyOf(book.ctx);
  const requested = decision.openingSize;
  const sent = sends.filter((part) => !part.reduceOnly).reduce((total, part) => total + part.nativeSize, 0);
  const maxLoss = decision.maxLoss;
  let reason: string;
  if (sent > 0 && maxLoss !== undefined) reason = cliRiskMessages.sizedDown(requested, sent, maxLoss, currency);
  else if (sent > 0) reason = cliRiskMessages.sizedDownMode(requested, sent);
  else {
    // a capped flip whose new size fits not at all still sends its closing part (R3), and says why
    const refused = enforceOpeningRisk(book, candidate, 'refuse');
    reason = cliRiskMessages.closeOnly(
      decision.reducingSize,
      requested,
      refused.send ? '' : ` ${refusalText(flipRefusalReason(refused.message), book)}`,
    );
  }
  return { requested, sent, reason, currency, ...(maxLoss !== undefined ? { maxLoss } : {}) };
};

const assertAboveMinimum = (sizing: Sizing | undefined, exchange: ExchangeLike, symbol: string): void => {
  if (!sizing || !(sizing.sent > 0)) return;
  const minimum = nativeMinimumOf(exchange, symbol);
  if (sizing.sent < minimum * (1 - 1e-9))
    refuse(
      cliRiskMessages.belowMinimum(
        sizing.maxLoss === undefined
          ? cliRiskMessages.mode()
          : cliRiskMessages.maxLossDescription(sizing.maxLoss, sizing.currency),
        sizing.sent,
        minimum,
      ),
    );
};

const tickerOf = (exchange: ExchangeLike, symbol: string) => exchange.store?.tickers?.find((t) => t.symbol === symbol);

/** Where a market order is assumed to fill: the far touch, else the last price. */
const marketFillPrice = (exchange: ExchangeLike, symbol: string, side: OrderSide): number => {
  const ticker = tickerOf(exchange, symbol);
  const touch = side === OrderSide.Buy ? ticker?.ask : ticker?.bid;
  if (positive(touch)) return touch;
  return positive(ticker?.last) ? ticker.last : NaN;
};

const legOf = (exchange: ExchangeLike, order: PlaceOrderOpts): EnforcedRiskLeg => {
  if (order.type === OrderType.Market && order.triggerPrice === undefined)
    return { price: marketFillPrice(exchange, order.symbol, order.side), nativeSize: order.amount, marketFilled: true };
  if (order.type === OrderType.Limit && order.triggerPrice === undefined)
    return { price: order.price ?? NaN, nativeSize: order.amount, marketFilled: false };
  // a trigger entry: it rests at its trigger, then fills at its limit or the market
  const trigger = order.triggerPrice ?? order.price ?? NaN;
  const limit = order.type === OrderType.Limit ? order.price : undefined;
  return limit !== undefined
    ? { price: limit, nativeSize: order.amount, marketFilled: false, trigger }
    : { price: trigger, nativeSize: order.amount, marketFilled: true, trigger };
};

/** An order the gate reserved and has not seen dispatched yet. */
interface PendingSend {
  readonly account: string;
  readonly sendIds: readonly string[];
  readonly exchange: ExchangeLike;
}

const pendingSends = new WeakMap<PlaceOrderOpts, PendingSend>();
let sendSeq = 0;

interface Admitted {
  readonly sent: PlaceOrderOpts;
  readonly account: string;
  /** Its reservations, already held: the decision and the reservation are one synchronous step. */
  readonly sendIds: readonly string[];
  /** Present only when it was sized down. */
  readonly sizing?: OpeningOrderSizing;
}

/**
 * One governed opening, decided and reserved. Undefined when the mode does not govern the order (R3: a reduce-only
 * order or close always passes and reserves nothing). Throws `EnforcedRiskRefusalError` when nothing may be sent.
 */
const admitGated = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): Admitted | undefined => {
  if (order.reduceOnly || order.close) return undefined;
  const governed = governedPolicy(exchange, market);
  if (!governed) return undefined;
  const { account, policy, host } = governed;
  const { book, hedged } = readBook(exchange, account, market, policy);
  const own = positive(order.stopLoss) ? order.stopLoss : undefined;
  const leg = legOf(exchange, order);
  const { decisionBook, candidate, outcome } = openingWithOwnStop(book, { side: order.side, legs: [leg] }, own);
  if (waitsForBalance(book, policy, outcome)) return refuse(cliRiskMessages.accountNotLoaded());
  if (!outcome.send) return refuse(refusalText(outcome.message, decisionBook));
  // one order in, one order out: a flip the core would split into a close and a new order is refused, as on web
  if (outcome.sends.length !== 1) return refuse(cliRiskMessages.flipRefused());
  const [part] = outcome.sends;
  let stopLoss = order.stopLoss;
  if (part.bracketStop === null && own !== undefined) refuse(cliRiskMessages.stopSlot());
  if (typeof part.bracketStop === 'number') {
    if (own !== undefined && own !== part.bracketStop) refuse(cliRiskMessages.stopSlot());
    stopLoss = part.bracketStop;
    // the engine refuses this order before sending it, so the gate says why and reserves nothing (TEAL-1038)
    if (leg.marketFilled && leg.trigger === undefined) {
      const limit = marketEntryStopLimit(exchange.name, market);
      if (part.nativeSize > limit)
        refuse(limit > 0 ? cliRiskMessages.marketStopOversized(limit) : cliRiskMessages.marketStopUnsupported());
    }
  }
  const sizing = sizingOf(decisionBook, candidate, outcome, outcome.sends);
  assertAboveMinimum(sizing, exchange, market.symbol);

  const sent: PlaceOrderOpts = {
    ...order,
    amount: part.nativeSize,
    ...(part.reduceOnly ? { reduceOnly: true } : {}),
    ...(stopLoss !== undefined ? { stopLoss } : {}),
  };
  const sendIds: string[] = [];
  if (part.reserve) {
    const sendId = `cli-send:${++sendSeq}`;
    try {
      reserveCliSends(account, exchange, [
        {
          sendId,
          clientIds: [],
          account,
          symbol: order.symbol,
          side: order.side,
          leg: !hedged ? 'net' : order.side === OrderSide.Buy ? 'long' : 'short',
          price: leg.price,
          nativeSize: part.nativeSize,
          marketFilled: leg.marketFilled,
          ...(leg.trigger !== undefined ? { trigger: leg.trigger } : {}),
          ...(part.reserve === 'close' ? { closeOnly: true as const } : {}),
          ...(part.bracketStop !== undefined ? { bracketStop: part.bracketStop } : {}),
        },
      ]);
    } catch (error) {
      if (error instanceof EnforcedRiskReservationError) refuse(cliRiskMessages.notSent(error.message));
      throw error;
    }
    sendIds.push(sendId);
  }
  if (!part.reduceOnly && typeof part.bracketStop === 'number')
    noteSentBracket(account, order.symbol, order.side, part.bracketStop);
  // past every refusal: the order goes, so say what it was sized down to
  if (sizing) host.report(sizing.reason);
  return {
    sent,
    account,
    sendIds,
    ...(sizing
      ? {
          sizing: {
            symbol: order.symbol,
            requestedSize: sizing.requested,
            sentSize: sizing.sent,
            ...(sizing.maxLoss !== undefined ? { maxLoss: sizing.maxLoss } : {}),
            currency: sizing.currency,
            reason: sizing.reason,
          },
        }
      : {}),
  };
};

/**
 * The enforced-risk step of `prepareCliOrder`, on the already rounded and clamped order. Returns the order to send:
 * unchanged when the mode does not govern it, otherwise sized to fit and carrying the stop it was checked against.
 * Throws `EnforcedRiskRefusalError` when nothing may be sent. The caller must read `exchange.placeOrder` after
 * this returns: the first reservation on an exchange installs the settlement wrapper.
 */
export const gateCliOrder = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): PlaceOrderOpts => {
  const admitted = admitGated(exchange, market, order);
  if (!admitted) return order;
  const { sent, account, sendIds } = admitted;
  if (sendIds.length > 0) {
    pendingSends.set(sent, { account, sendIds, exchange });
    installCliEnforcedRiskSettlement(exchange);
  }
  return sent;
};

/**
 * `HostBindings.admitOpeningOrders` for the CLI's script adapter (TEAL-471): a script's `placeOrder` /
 * `placeOrders` is gated exactly as a command's order is, each opening reserved before the next is priced. The
 * adapter re-prepares the orders before dispatch, so the sends settle through `reserve`, not the wrapper.
 * Undefined when nothing in the call is governed.
 */
export const admitCliOpeningOrders = (
  exchange: ExchangeLike,
  orders: readonly PlaceOrderOpts[],
): HostOpeningAdmission | undefined => {
  const admitted: (Admitted | undefined)[] = [];
  try {
    for (const order of orders) {
      const market = exchange.store?.markets?.find((m) => m.symbol === order.symbol);
      admitted.push(market ? admitGated(exchange, market, order) : undefined);
    }
  } catch (error) {
    for (const held of admitted) for (const sendId of held?.sendIds ?? []) releaseCliSend(held!.account, sendId);
    throw error;
  }
  if (admitted.every((held) => held === undefined)) return undefined;
  const batch = orders.length > 1;
  const sizing = admitted.flatMap((held) => (held?.sizing ? [held.sizing] : []));
  return {
    orders: orders.map((order, index) => admitted[index]?.sent ?? order),
    ...(sizing.length > 0 ? { sizing } : {}),
    reserve: () => (outcome) => {
      for (const held of admitted)
        if (held) settle({ account: held.account, sendIds: held.sendIds, exchange }, outcome, batch);
    },
  };
};

/** Release the reservations of prepared orders that will not be sent (a later check refused the command). */
export const releaseUnsentCliOrders = (orders: readonly PlaceOrderOpts[]): void => {
  for (const order of orders) {
    const pending = pendingSends.get(order);
    if (!pending) continue;
    pendingSends.delete(order);
    for (const sendId of pending.sendIds) releaseCliSend(pending.account, sendId);
  }
};

const definitelyNotSent = (error: unknown): boolean => {
  const outcome = (error as { outcome?: unknown } | null)?.outcome;
  return outcome === 'notSent' || outcome === 'rejected';
};

const settle = (pending: PendingSend, result: { ids?: readonly string[]; error?: unknown }, batch: boolean) => {
  for (const sendId of pending.sendIds) {
    if (result.error !== undefined) {
      if (definitelyNotSent(result.error)) releaseCliSend(pending.account, sendId);
      else unansweredCliSend(pending.account, sendId);
    } else if (!batch && result.ids && result.ids.length > 0) answerCliSend(pending.account, sendId, result.ids);
    // a batch answer cannot be mapped to its legs: each waits for a venue read
    else unansweredCliSend(pending.account, sendId);
  }
};

const installed = new WeakSet<object>();

/**
 * Settle each gated order by the venue's answer. The CLI's commands send what `prepareCliOrder` returns and never see
 * the reservation, so the exchange's own placement methods are wrapped once, here, on the first reservation; a
 * caller reads `exchange.placeOrder` only after preparing. Orders the gate never saw (TWAP slices, chase re-prices,
 * closes) pass through untouched.
 */
export const installCliEnforcedRiskSettlement = (exchange: ExchangeLike): void => {
  if (installed.has(exchange)) return;
  installed.add(exchange);
  const { placeOrder, placeOrders } = exchange;
  if (typeof placeOrder === 'function')
    exchange.placeOrder = async function wrappedPlaceOrder(opts: PlaceOrderOpts) {
      const pending = pendingSends.get(opts);
      pendingSends.delete(opts);
      try {
        const ids = await placeOrder.call(exchange, opts);
        if (pending) settle(pending, { ids }, false);
        return ids;
      } catch (error) {
        if (pending) settle(pending, { error }, false);
        throw error;
      }
    };
  if (typeof placeOrders === 'function')
    exchange.placeOrders = async function wrappedPlaceOrders(opts: PlaceOrderOpts[]) {
      const pending = opts.flatMap((order) => {
        const found = pendingSends.get(order);
        pendingSends.delete(order);
        return found ? [found] : [];
      });
      try {
        const ids = await placeOrders.call(exchange, opts);
        for (const found of pending) settle(found, { ids }, true);
        return ids;
      } catch (error) {
        for (const found of pending) settle(found, { error }, true);
        throw error;
      }
    };
};

/** Every fill on a governed trade feeds the ledger, held or not (from the CLI's fill listener). */
export const noteCliEnforcedRiskFill = (exchange: ExchangeLike, fill: OrderFillEvent): void => {
  const market = exchange.store?.markets?.find((m) => m.symbol === fill.symbol);
  if (!market) return;
  let governed: ReturnType<typeof governedPolicy>;
  try {
    governed = governedPolicy(exchange, market);
  } catch {
    // an exchange no saved account runs has no ledger to journal into
    return;
  }
  if (governed) noteCliFill(governed.account, exchange, fill);
};

export interface CliAlgoStartInput {
  readonly symbol: string;
  readonly side: OrderSide;
  /** The whole algo's size, native. */
  readonly nativeSize: number;
  readonly reduceOnly: boolean;
  readonly kind: 'chase' | 'TWAP';
}

/**
 * An opening chase or TWAP under the mode (Sam, 2026-12-13): it never blocks for being an algo. The WHOLE algo is
 * gated at start as one opening at its assumed fill (a chase at its side's best price, a TWAP at the reference
 * price), capped to fit, and refused only where an ordinary order would be. No stop can ride an algo's children,
 * so a planned stop does not count for it, and a start the core would send with a bracket refuses. Returns the
 * size to start. A running algo is counted on the book from its manager; a TWAP, which starts after the command
 * returns, holds a reservation until the manager shows it.
 */
export const gateCliAlgoStart = (exchange: ExchangeLike, input: CliAlgoStartInput): number => {
  if (input.reduceOnly) return input.nativeSize;
  const market = exchange.store?.markets?.find((m) => m.symbol === input.symbol);
  if (!market) return input.nativeSize;
  const governed = governedPolicy(exchange, market, input.kind);
  if (!governed) return input.nativeSize;
  const { account, policy, host } = governed;
  const { book, hedged } = readBook(exchange, account, market, policy);
  const sideKey = input.side === OrderSide.Buy ? 'long' : 'short';
  const algoBook: EnforcedRiskBook = { ...book, plannedStops: { ...book.plannedStops, [sideKey]: undefined } };
  const ticker = tickerOf(exchange, input.symbol);
  const best = input.side === OrderSide.Buy ? ticker?.bid : ticker?.ask;
  const price =
    input.kind === 'chase' && positive(best) ? best : positive(book.referencePrice) ? book.referencePrice : NaN;
  const candidate: EnforcedRiskCandidate = {
    side: input.side,
    legs: [{ price, nativeSize: input.nativeSize, marketFilled: true }],
  };
  // from flat the core finds no stop: the planned one was set aside because no stop can ride an algo's children
  const refuseAlgo = (refused: Extract<EnforcedRiskOutcome, { send: false }>): never =>
    refuse(
      refused.decision.kind === 'refuse' &&
        refused.decision.reason === 'noStop' &&
        book.plannedStops?.[sideKey] !== undefined
        ? cliRiskMessages.algoNeedsStop(input.kind)
        : refusalText(refused.message, book),
    );
  let decisionBook = algoBook;
  let outcome = enforceOpeningRisk(decisionBook, candidate, 'cap');
  if (waitsForBalance(book, policy, outcome)) return refuse(cliRiskMessages.accountNotLoaded());
  if (!outcome.send) return refuseAlgo(outcome);
  // an algo that wholly closes a one-way position carries no risk and starts as it is
  const closing = outcome.sends.reduce((total, part) => total + (part.reduceOnly ? part.nativeSize : 0), 0);
  if (outcome.sends.every((part) => part.reduceOnly) && closing >= input.nativeSize * (1 - 1e-9))
    return input.nativeSize;
  // an algo cannot be split into a close and a new order the other way: price all of it as an opening and cap that
  if (outcome.sends.length !== 1 || outcome.sends[0].reduceOnly) {
    decisionBook = { ...algoBook, reduceOnlyMarket: false };
    outcome = enforceOpeningRisk(decisionBook, candidate, 'cap');
    if (!outcome.send) return refuseAlgo(outcome);
  }
  if (outcome.sends.length !== 1 || outcome.sends[0].reduceOnly) return refuse(cliRiskMessages.flipRefused());
  const [part] = outcome.sends;
  if (typeof part.bracketStop === 'number') return refuse(cliRiskMessages.algoNeedsStop(input.kind));
  const sizing = sizingOf(decisionBook, candidate, outcome, outcome.sends);
  assertAboveMinimum(sizing, exchange, market.symbol);
  // a TWAP starts after the command returns; its reservation stands in for it until its manager shows it
  if (input.kind === 'TWAP') {
    const sendId = `cli-algo:${++sendSeq}`;
    reserveCliSends(account, exchange, [
      {
        sendId,
        clientIds: [],
        account,
        symbol: input.symbol,
        side: input.side,
        leg: !hedged ? 'net' : input.side === OrderSide.Buy ? 'long' : 'short',
        price,
        nativeSize: part.nativeSize,
        marketFilled: true,
        bracketStop: null,
      },
    ]);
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
  if (sizing) host.report(cliRiskMessages.algoSizedDown(input.kind, sizing.reason));
  return part.nativeSize;
};
