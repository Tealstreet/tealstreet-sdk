import type { ExchangeLike } from '../../types';
import type { Market, OrderFillEvent, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskBook,
  EnforcedRiskCandidate,
  EnforcedRiskLeg,
  EnforcedRiskOutcome,
  EnforcedRiskSend,
} from '@tealstreet/script-api-core/src/order/enforcedRisk';
import type { EnforcedRiskAccountPolicy } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';

import { OrderSide, OrderType, PositionMode } from '@tealstreet/safe-cex/src/types';
import { enforceOpeningRisk } from '@tealstreet/script-api-core/src/order/enforcedRisk';
import {
  EnforcedRiskReservationError,
  reserveRestingEntries,
  withReservations,
} from '@tealstreet/script-api-core/src/order/enforcedRiskReservations';
import { resolveEnforcedRiskAccount } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { riskCurrencyOf } from '@tealstreet/script-api-core/src/order/riskCurrency';
import { ScriptValidationError } from '@tealstreet/script-api-core/src/order/ScriptValidationError';
import { buildCliEnforcedRiskBook } from './book';
import { cliEnforcedRiskHost } from './host';
import {
  answerCliSend,
  cliLedgerOf,
  noteCliFill,
  noteCliPositions,
  noteSentBracket,
  releaseCliSend,
  reserveCliSends,
  sentBracketsOf,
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

const positive = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value) && value > 0;

/**
 * The account's policy for an order on this market, or undefined when the mode does not govern it (spot, options,
 * no host, mode off or exempt). Throws when the mode governs but the order's account cannot be named.
 */
const governedPolicy = (
  exchange: ExchangeLike,
  market: Pick<Market, 'isSpot' | 'option'>,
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
  return policy.kind === 'enforced' ? { account, policy, host } : undefined;
};

const plannedStopsOf = () => {
  const read = cliEnforcedRiskHost()?.readSettings();
  return read?.status === 'known' ? read.plannedStops : {};
};

/** The market's minimum order size in native units, or 0 (web's `nativeMinimumOf`; MEXC publishes base coins). */
const nativeMinimumOf = (market: Market, exchangeName: string): number => {
  const min = market.limits?.amount?.min;
  if (!positive(min)) return 0;
  if (exchangeName !== 'mexc') return min;
  return positive(market.contractSize) ? min / market.contractSize : 0;
};

const isHedged = (book: EnforcedRiskBook) => book.positions.some((p) => p.positionMode === PositionMode.Hedged);

interface ReadBook {
  readonly book: EnforcedRiskBook;
  readonly hedged: boolean;
}

/** The core's book with this process's reservations, every resting opening order reserved first (as web does). */
const readBook = (
  exchange: ExchangeLike,
  account: string,
  market: Market,
  policy: EnforcedRiskAccountPolicy,
): ReadBook => {
  exchange.syncAccountState?.();
  noteCliPositions(account, exchange, market.symbol);
  const base = buildCliEnforcedRiskBook({
    exchange,
    account,
    market,
    policy,
    plannedStops: plannedStopsOf(),
    sentBrackets: sentBracketsOf(account, market.symbol),
  });
  const hedged = isHedged(base);
  writeCliLedger(
    account,
    reserveRestingEntries(cliLedgerOf(account), base, account, market.symbol, { at: Date.now(), hedged }),
  );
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
    reason = cliRiskMessages.closeOnly(decision.reducingSize, requested, refused.send ? '' : ` ${refused.message}`);
  }
  return { requested, sent, reason, currency, ...(maxLoss !== undefined ? { maxLoss } : {}) };
};

const assertAboveMinimum = (sizing: Sizing | undefined, market: Market, exchangeName: string): void => {
  if (!sizing || !(sizing.sent > 0)) return;
  const minimum = nativeMinimumOf(market, exchangeName);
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
  if (order.type === OrderType.Market)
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

/**
 * The enforced-risk step of `prepareCliOrder`, on the already rounded and clamped order. Returns the order to send:
 * unchanged when the mode does not govern it, otherwise sized to fit and carrying the stop it was checked against.
 * Throws `EnforcedRiskRefusalError` when nothing may be sent.
 */
export const gateCliOrder = (exchange: ExchangeLike, market: Market, order: PlaceOrderOpts): PlaceOrderOpts => {
  // R3: a reduce-only order or close cannot open, so it always passes and reserves nothing
  if (order.reduceOnly || order.close) return order;
  const governed = governedPolicy(exchange, market);
  if (!governed) return order;
  const { account, policy, host } = governed;
  const { book, hedged } = readBook(exchange, account, market, policy);
  const own = positive(order.stopLoss) ? order.stopLoss : undefined;
  const decisionBook = withOwnStop(book, order.side, own);
  const leg = legOf(exchange, order);
  const candidate: EnforcedRiskCandidate = { side: order.side, legs: [leg] };
  const outcome = enforceOpeningRisk(decisionBook, candidate, 'cap');
  if (!outcome.send) return refuse(outcome.message);
  // one order in, one order out: a flip the core would split into a close and a new order is refused, as on web
  if (outcome.sends.length !== 1) return refuse(cliRiskMessages.flipRefused());
  const [part] = outcome.sends;
  let stopLoss = order.stopLoss;
  if (part.bracketStop === null && own !== undefined) refuse(cliRiskMessages.stopSlot());
  if (typeof part.bracketStop === 'number') {
    if (own !== undefined && own !== part.bracketStop) refuse(cliRiskMessages.stopSlot());
    stopLoss = part.bracketStop;
  }
  const sizing = sizingOf(decisionBook, candidate, outcome, outcome.sends);
  assertAboveMinimum(sizing, market, exchange.name);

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
  if (sendIds.length > 0) {
    pendingSends.set(sent, { account, sendIds, exchange });
    installCliEnforcedRiskSettlement(exchange);
  }
  return sent;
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
 * Settle each gated order by the venue's answer. The CLI's commands call `exchange.placeOrder(prepareCliOrder(...))`
 * and never see the reservation, so the exchange's own placement methods are wrapped once, here. Orders the gate
 * never saw (TWAP slices, chase re-prices, closes) pass through untouched.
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
 * size to start; the running algo is then counted on the book from its manager, so it holds no reservation.
 */
export const gateCliAlgoStart = (exchange: ExchangeLike, input: CliAlgoStartInput): number => {
  if (input.reduceOnly) return input.nativeSize;
  const market = exchange.store?.markets?.find((m) => m.symbol === input.symbol);
  if (!market) return input.nativeSize;
  const governed = governedPolicy(exchange, market);
  if (!governed) return input.nativeSize;
  const { account, policy, host } = governed;
  const { book } = readBook(exchange, account, market, policy);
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
  let decisionBook = algoBook;
  let outcome = enforceOpeningRisk(decisionBook, candidate, 'cap');
  if (!outcome.send) return refuse(outcome.message);
  // an algo that wholly closes a one-way position carries no risk and starts as it is
  const closing = outcome.sends.reduce((total, part) => total + (part.reduceOnly ? part.nativeSize : 0), 0);
  if (outcome.sends.every((part) => part.reduceOnly) && closing >= input.nativeSize * (1 - 1e-9))
    return input.nativeSize;
  // an algo cannot be split into a close and a new order the other way: price all of it as an opening and cap that
  if (outcome.sends.length !== 1 || outcome.sends[0].reduceOnly) {
    decisionBook = { ...algoBook, reduceOnlyMarket: false };
    outcome = enforceOpeningRisk(decisionBook, candidate, 'cap');
    if (!outcome.send) return refuse(outcome.message);
  }
  if (outcome.sends.length !== 1 || outcome.sends[0].reduceOnly) return refuse(cliRiskMessages.flipRefused());
  const [part] = outcome.sends;
  if (typeof part.bracketStop === 'number') return refuse(cliRiskMessages.algoNeedsStop(input.kind));
  const sizing = sizingOf(decisionBook, candidate, outcome, outcome.sends);
  assertAboveMinimum(sizing, market, exchange.name);
  if (sizing) host.report(cliRiskMessages.algoSizedDown(input.kind, sizing.reason));
  return part.nativeSize;
};
