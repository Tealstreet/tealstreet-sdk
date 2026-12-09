import type { Market } from '@tealstreet/safe-cex/src/types';

import {
  calculatePnlInMarginCurrency,
  convertFromMarginToQuote,
  convertMarginRiskToNativeSize,
  convertSizeToMarginCurrency,
  getMarginCurrency,
} from '@tealstreet/safe-cex/src/utils/sizing';

/**
 * The account facts risk math needs, resolved by the host: whether the balance is held in
 * quote (`isBalanceInQuote`) and, on quanto markets, the BTC price. The account lookup stays
 * in web's `riskSizing.ts`, which wraps these; the arithmetic is here so mobile and every
 * host share it.
 */
export interface RiskCurrencyContext {
  readonly market: Market;
  readonly balanceInQuote: boolean;
  readonly btcPrice?: number;
}

const btcPriceOf = ({ market, btcPrice }: RiskCurrencyContext) => (market.info?.isQuanto ? btcPrice : undefined);

/** Losses are measured in the currency the balance is held in: quote, else the margin coin. */
export const riskCurrencyOf = (ctx: RiskCurrencyContext): string =>
  ctx.balanceInQuote ? ctx.market.quote : getMarginCurrency(ctx.market, ctx.market.quote);

/** Whether the risk currency is the quote currency (linear, quote-held inverse) or a coin. */
export const isRiskCurrencyQuote = (ctx: RiskCurrencyContext): boolean =>
  ctx.balanceInQuote || (!ctx.market.isInverse && !ctx.market.info?.isQuanto);

/** A quote amount expressed in the risk currency, valued at `price` (the stop, for a max loss). */
export const quoteToRiskCurrency = (ctx: RiskCurrencyContext, amount: number, price: number): number => {
  if (isRiskCurrencyQuote(ctx)) return amount;
  const quoteToMargin = ctx.market.info?.isQuanto ? btcPriceOf(ctx) : price;
  return quoteToMargin ? amount / quoteToMargin : 0;
};

export const pnlInRiskCurrency = (
  ctx: RiskCurrencyContext,
  nativeSize: number,
  entryPrice: number,
  exitPrice: number,
  isLong: boolean,
): number => {
  const btcPrice = btcPriceOf(ctx);
  const pnl = calculatePnlInMarginCurrency(nativeSize, entryPrice, exitPrice, isLong, ctx.market, btcPrice);
  return ctx.balanceInQuote ? convertFromMarginToQuote(pnl, ctx.market, exitPrice, btcPrice) : pnl;
};

/** Value of a native size at `price` in the risk currency: the ROI denominator, and the fee base. */
export const positionValueInRiskCurrency = (ctx: RiskCurrencyContext, nativeSize: number, price: number): number => {
  const btcPrice = btcPriceOf(ctx);
  const value = convertSizeToMarginCurrency(nativeSize, ctx.market, price, btcPrice);
  return ctx.balanceInQuote ? convertFromMarginToQuote(value, ctx.market, price, btcPrice) : value;
};

/**
 * Native size whose loss from entry to stop is `risk`. `risk` is in the risk currency, or in
 * quote with `riskInQuote` (a fixed amount on a coin-margined inverse market, valued at the stop).
 */
export const riskToNativeSize = (
  ctx: RiskCurrencyContext,
  risk: number,
  entryPrice: number,
  stopPrice: number,
  options: { riskInQuote?: boolean } = {},
): number => {
  // no loss distance has no size; dividing by it would size Infinity
  if (![entryPrice, stopPrice].every((p) => Number.isFinite(p) && p > 0) || entryPrice === stopPrice) return 0;
  const btcPrice = btcPriceOf(ctx);
  // a quote-held balance still loses margin currency: value the quote risk at the stop
  const quoteToMargin = ctx.market.info?.isQuanto ? btcPrice : ctx.market.isInverse ? stopPrice : 1;
  const inQuote = ctx.balanceInQuote || options.riskInQuote === true;
  const riskInMargin = inQuote && quoteToMargin ? risk / quoteToMargin : risk;
  return convertMarginRiskToNativeSize(riskInMargin, entryPrice, stopPrice, ctx.market, btcPrice);
};
