import type { ExchangeLike } from '../../types';
import type { Balance, Market, Order } from '@tealstreet/safe-cex/src/types';
import type { CliRunningChase, CliRunningTwap, CliTradeSpec } from './policy';

import { reduceOnlyMarket } from '@tealstreet/safe-cex/src/exchanges/base';
import { getBalanceSlice } from '@tealstreet/safe-cex/src/utils/getBalanceSlice';
import { nativeAmountRules } from '@tealstreet/safe-cex/src/utils/nativeAmountRules';
import { getMarginCurrency } from '@tealstreet/safe-cex/src/utils/sizing';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { TwapStatus } from '@tealstreet/safe-cex/src/webworker/twap/TwapStatus';
import { positionsComplete } from '../positionProof';

/**
 * What the CLI exchange's own store shows for one trade (TEAL-751): the crate builds its book from this. Only
 * store reading lives here; folding attached legs, planned stops and everything the book decides are the crate's.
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
export const nativeRemainingOf = (orders: readonly Order[]): Record<string, number> =>
  Object.fromEntries(orders.map((o) => [o.id, o.extra?.remainingNative ?? o.remaining]));

/**
 * The smallest order the venue takes, in the units orders are sized in, or 0 while its engine states none. Only the
 * engine knows it: OKX, BloFin and MEXC publish `limits.amount.min` in coins but count orders in contracts. The engine
 * still holds each order to its own type's minimum, so the smaller one is enough here.
 */
export const cliSmallestOrder = (exchange: ExchangeLike, symbol: string): number => {
  const of = (market: boolean) => exchange.sliceMinimum?.(symbol, { market, reduceOnly: true })?.minimum ?? 0;
  return Math.min(of(true), of(false));
};

export const cliTradeSpec = (exchange: ExchangeLike, market: Market): CliTradeSpec => {
  const store = exchange.store ?? {};
  const { symbol } = market;
  const slice = lacksMarginRow(store.balance, market) ? null : getBalanceSlice(store.balance, market);
  const ticker = store.tickers?.find((t) => t.symbol === symbol);
  const orders = (store.orders ?? []).filter((o) => o.symbol === symbol);
  const lotStep = cliNativeLotStep(market, exchange.name);
  const { max } = market.limits?.amount ?? {};
  return {
    exchangeName: exchange.name,
    market,
    maximumAmount: positive(max) ? max : 0,
    reduceOnlyMarket: reduceOnlyMarket(market),
    balanceInQuote: cliBalanceInQuote(exchange.name, market, store.balance),
    // the margin-currency slice plus its unrealized PnL (§3.1); NaN while unread, which the gate refuses as not loaded
    adjustedBalance: slice ? slice.total + (slice.upnl ?? 0) : NaN,
    positions: (store.positions ?? []).filter((p) => p.symbol === symbol),
    positionsLoaded: store.loaded?.positions === true,
    positionsComplete: positionsComplete(exchange),
    positionsStale: store.loaded?.positionsStale === true,
    accountHedged: store.options?.isHedged === true,
    orders,
    nativeRemaining: nativeRemainingOf(orders),
    ...(positive(ticker?.last) ? { referencePrice: ticker.last, last: ticker.last } : {}),
    ...(lotStep !== undefined ? { lotStep } : {}),
    ...(ticker?.bid !== undefined ? { bid: ticker.bid } : {}),
    ...(ticker?.ask !== undefined ? { ask: ticker.ask } : {}),
  };
};

/** This exchange's running chases on the symbol, as its chaser manager holds them. */
export const runningCliChases = (exchange: ExchangeLike, symbol: string): CliRunningChase[] =>
  chaserOrderManagerInstance.instances
    .filter((chase) => (chase.exchange as unknown) === exchange)
    .flatMap((chase) => {
      const options = chase.options as { symbol: string; side: Order['side']; reduceOnly?: boolean; twapId?: string };
      if (options.symbol !== symbol) return [];
      return [
        {
          id: chase.id,
          symbol: options.symbol,
          side: options.side,
          reduceOnly: options.reduceOnly === true,
          ...(options.twapId !== undefined ? { twapId: options.twapId } : {}),
          isStopped: chase.isStopped,
          remainingSize: chase.remainingSize,
        },
      ];
    });

/** This exchange's running TWAPs on the symbol, as its TWAP manager holds them. */
export const runningCliTwaps = (exchange: ExchangeLike, symbol: string): CliRunningTwap[] =>
  [...twapManager.runningTwaps.values()]
    .filter((twap) => (twap.exchange as unknown) === exchange && twap.options.activeMarket.symbol === symbol)
    .map(({ id, options, state }) => ({
      id,
      symbol,
      side: options.side,
      reduceOnly: options.reduceOnly === true,
      completed: state.status === TwapStatus.Completed,
      ordersSizes: [...state.ordersSizes],
      ...(state.inFlight?.size !== undefined ? { inFlight: state.inFlight.size } : {}),
    }));
