// The CLI gate's TypeScript as it shipped before TEAL-751 moved it into the crate, kept here only as the
// parity oracle for `cliFamilies.ts`; nothing else imports it. Change it only with `src/cli_gate.rs`,
// for a deliberate change of the CLI's rule.

import type { ExchangeLike } from '../../../../../packages/cli-core/src/types';
import type { Balance, Market, Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskWorkingEntry } from '@tealstreet/script-api-core/src/order/enforcedRisk';
import type {
  EnforcedRiskAccountPolicy,
  EnforcedRiskPlannedStops,
} from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';

import { reduceOnlyMarket } from '@tealstreet/safe-cex/src/exchanges/base';
import { getBalanceSlice } from '@tealstreet/safe-cex/src/utils/getBalanceSlice';
import { nativeAmountRules } from '@tealstreet/safe-cex/src/utils/nativeAmountRules';
import { getMarginCurrency } from '@tealstreet/safe-cex/src/utils/sizing';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { TwapStatus } from '@tealstreet/safe-cex/src/webworker/twap/TwapStatus';
import { foldAttachedLegs } from '@tealstreet/script-api-core/src/order/enforcedRiskAttachedLegs';
import {
  entryStopRefusedOn,
  partialStopMinimum,
} from '@tealstreet/script-api-core/src/order/enforcedRiskPlannedStopVenues';
import { plannedStopFor } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';

/**
 * The CLI's read of one trade for the shared core (TEAL-471): the same inputs web's `buildEnforcedRiskBook` hands
 * `enforceOpeningRisk`, read from the CLI exchange's own store. Policy stays in the core.
 */

const positive = (value: unknown): value is number => typeof value === 'number' && Number.isFinite(value) && value > 0;

/**
 * Web's `isBalanceInQuote`: Bybit inverse on a unified account, and venues that report only a USD aggregate
 * where the margin coin should be. An unloaded balance proves nothing.
 */
export const cliBalanceInQuote = (exchangeName: string, market: Market, balance: Balance | undefined): boolean => {
  if (market.isInverse && exchangeName === 'bybitinverse') {
    const accountType = (balance?.info as { accountType?: unknown } | undefined)?.accountType;
    if (typeof accountType === 'string' && accountType.toUpperCase() === 'UNIFIED') return true;
  }
  if (!balance) return false;
  const marginCurrency = getMarginCurrency(market, market.quote);
  return marginCurrency !== market.quote && !balance.currencies?.[marginCurrency];
};

/**
 * Web's `lacksMarginRow` (TEAL-1132), the crate's `lacks_margin_row`: currencies are listed, but not the coin `market`
 * is margined in, so its balance is not read yet and the account's total is other money.
 */
const lacksMarginRow = (balance: Balance | undefined, market: Market): boolean => {
  const currency = getMarginCurrency(market);
  const rows = balance?.currencies;
  return (
    currency !== '' &&
    !currency.includes('USD') &&
    rows !== undefined &&
    Object.keys(rows).length > 0 &&
    !rows[currency] &&
    // Binance COIN-M lists no row for a coin the account holds none of: a real 0
    !(market.isInverse && balance?.info?.coinMargined)
  );
};

/** The native lot step, or undefined when the venue's units are unknown (MEXC without a contract size). */
export const cliNativeLotStep = (market: Market, exchangeName: string): number | undefined => {
  try {
    const { step } = nativeAmountRules(market, exchangeName);
    return positive(step) ? step : undefined;
  } catch {
    return undefined;
  }
};

/** Exact venue leaves when the adapter supplies them, zero included. */
export const cliNativeRemaining = (order: Pick<Order, 'remaining' | 'extra'>): number =>
  order.extra?.remainingNative ?? order.remaining;

const tickerLast = (exchange: ExchangeLike, symbol: string): number | undefined => {
  const last = exchange.store?.tickers?.find((t) => t.symbol === symbol)?.last;
  return positive(last) ? last : undefined;
};

/** A quanto's BTC price from this exchange's own tickers; never a static fallback. */
const btcPriceOf = (exchange: ExchangeLike): number | undefined => {
  for (const symbol of ['.BXBT', 'XBTUSDT', 'XBTUSD']) {
    const last = tickerLast(exchange, symbol);
    if (last !== undefined) return last;
  }
  return undefined;
};

/**
 * Running opening chases and TWAPs on the trade, at their unsent size: rows the order list cannot show. The CLI runs
 * both in-process, so they are read from the managers; a TWAP's own chase children are part of the TWAP.
 */
export const runningCliAlgoEntries = (
  exchange: ExchangeLike,
  symbol: string,
  reference: number | undefined,
): EnforcedRiskWorkingEntry[] => {
  const price = reference ?? NaN;
  const entries: EnforcedRiskWorkingEntry[] = [];
  for (const chase of chaserOrderManagerInstance.instances) {
    if ((chase.exchange as unknown) !== exchange) continue;
    const options = chase.options as { symbol: string; side: Order['side']; reduceOnly?: boolean; twapId?: string };
    if (options.symbol !== symbol || options.reduceOnly || options.twapId || chase.isStopped) continue;
    if (positive(chase.remainingSize))
      entries.push({ side: options.side, id: chase.id, price, nativeSize: chase.remainingSize, marketFilled: true });
  }
  for (const twap of twapManager.runningTwaps.values()) {
    if ((twap.exchange as unknown) !== exchange) continue;
    const { state, options } = twap;
    if (options.activeMarket.symbol !== symbol || options.reduceOnly) continue;
    if (state.status === TwapStatus.Completed) continue;
    const unsent = state.ordersSizes.reduce((total, size) => total + size, 0) + (state.inFlight?.size ?? 0);
    if (positive(unsent))
      entries.push({ side: options.side, id: twap.id, price, nativeSize: unsent, marketFilled: true });
  }
  return entries;
};

export interface CliBookInput {
  readonly exchange: ExchangeLike;
  readonly account: string;
  readonly market: Market;
  readonly policy: EnforcedRiskAccountPolicy;
  readonly plannedStops: EnforcedRiskPlannedStops;
  /** Brackets this process sent with opening orders on the trade, per side. */
  readonly sentBrackets?: { readonly long?: number; readonly short?: number };
}

const fartherLong = (a: number | undefined, b: number | undefined) =>
  a === undefined ? b : b === undefined ? a : Math.min(a, b);
const fartherShort = (a: number | undefined, b: number | undefined) =>
  a === undefined ? b : b === undefined ? a : Math.max(a, b);

/**
 * The book for one trade. Two inputs the CLI cannot fully supply fail closed rather than guess:
 * - `farthestBrackets` is the planned stop and every bracket this process sent. Web's server record of brackets
 *   sent from other devices is not read, so a resting entry whose stop loss is unreadable and farther than these
 *   is under-read only where another device sent it; one with no readable stop at all refuses (`unknownBracket`).
 * - `attachedStopOnResting` is false: the CLI attaches no stop to a resting opening order, so one refuses
 *   (`restingNeedsStop`). Market openings and reduce-only orders are unaffected.
 */
export const buildCliEnforcedRiskBook = ({
  exchange,
  account,
  market,
  policy,
  plannedStops,
  sentBrackets = {},
}: CliBookInput): EnforcedRiskBook => {
  const store = exchange.store ?? {};
  const { symbol } = market;
  const slice = lacksMarginRow(store.balance, market) ? null : getBalanceSlice(store.balance, market);
  const referencePrice = tickerLast(exchange, symbol);
  const long = plannedStopFor(plannedStops, account, symbol, 'long');
  const short = plannedStopFor(plannedStops, account, symbol, 'short');
  return {
    ctx: {
      market,
      balanceInQuote: cliBalanceInQuote(exchange.name, market, store.balance),
      ...(market.info?.isQuanto ? { btcPrice: btcPriceOf(exchange) } : {}),
    },
    policy,
    // the margin-currency slice plus its unrealized PnL (§3.1); NaN while unread, which the gate refuses as not loaded
    adjustedBalance: slice ? slice.total + (slice.upnl ?? 0) : NaN,
    positions: (store.positions ?? []).filter((p) => p.symbol === symbol),
    positionsLoaded: store.loaded?.positions === true,
    orders: foldAttachedLegs((store.orders ?? []).filter((o) => o.symbol === symbol)),
    nativeRemaining: cliNativeRemaining,
    referencePrice,
    lotStep: cliNativeLotStep(market, exchange.name),
    plannedStops: {
      ...(long !== undefined ? { long } : {}),
      ...(short !== undefined ? { short } : {}),
    },
    farthestBrackets: {
      ...(fartherLong(long, sentBrackets.long) !== undefined ? { long: fartherLong(long, sentBrackets.long) } : {}),
      ...(fartherShort(short, sentBrackets.short) !== undefined
        ? { short: fartherShort(short, sentBrackets.short) }
        : {}),
    },
    reduceOnlyMarket: reduceOnlyMarket(market),
    attachedStopOnResting: false,
    entryStopRefused: entryStopRefusedOn(exchange.name, market),
    partialStopMinimum: partialStopMinimum(exchange.name),
    extraEntries: runningCliAlgoEntries(exchange, symbol, referencePrice),
  };
};
