import { handleRoundingError } from '@tealstreet/math/src/handleRoundingError';
import { roundToDefaultPrecision } from '@tealstreet/math/src/roundToDefaultPrecision';
import { roundToNearestMultipleDown } from '@tealstreet/math/src/roundToNearestMultiple';
import { Market } from '../types';
import { diagnosticConsole } from './diagnosticRedaction';
import { nativeAmountRules } from './nativeAmountRules';
import { adjust } from './safe-math';

type SizeMarket = Pick<Market, 'contractSize' | 'isInverse'>;

/** `down` for the size of an opening order, which may not exceed what was entered (TEAL-1400). */
export type SizeRounding = 'nearest' | 'down';

const toStep = (size: number, market: Market, rounding: SizeRounding): number =>
  (rounding === 'down' ? roundToNearestMultipleDown : adjust)(size, market.precision.amount);

/**
 * What `size` native units are worth, unrounded. The `convertFromNative…` helpers below round for display, so a
 * limit, a check or a step works from these. A linear unit is a fixed amount of base, an inverse one of quote; `price`
 * turns one into the other and is not read where it isn't needed.
 */
export const nativeToBase = (size: number, market: SizeMarket, price?: number): number => {
  const amount = size * (market.contractSize || 1);
  return market.isInverse ? amount / (price ?? NaN) : amount;
};
export const nativeToQuote = (size: number, market: SizeMarket, price?: number): number => {
  const amount = size * (market.contractSize || 1);
  return market.isInverse ? amount : amount * (price ?? NaN);
};

/** The native units `size` base is worth, unrounded: a number of contracts that may not be whole. */
export const baseToNative = (size: number, market: SizeMarket, price?: number): number =>
  (market.isInverse ? size * (price ?? NaN) : size) / (market.contractSize || 1);

export const convertFromQuoteSizeToNative = (
  quoteSize: number,
  market: Market,
  price: number,
  rounding: SizeRounding = 'nearest',
): number => {
  const contractSize = market.contractSize || 1;
  // inverse are already sized in quote
  if (market.isInverse) {
    return toStep(quoteSize / contractSize, market, rounding);
  }
  const baseSize = quoteSize / price;
  return toStep(baseSize / contractSize, market, rounding);
};

export const convertFromBaseSizeToNative = (
  baseSize: number,
  market: Market,
  price: number,
  exchangeName?: string,
  rounding: SizeRounding = 'nearest',
): number => {
  const rules = nativeAmountRules(market, exchangeName);
  if (rules.basePerContract !== undefined) return baseSize / rules.basePerContract;
  const contractSize = market.contractSize || 1;
  // linear are already sized in base
  if (!market.isInverse) {
    return toStep(baseSize / contractSize, market, rounding);
  }
  const quoteSize = baseSize * price;
  return toStep(quoteSize / contractSize, market, rounding);
};

export const convertFromNativeSizeToQuote = (size: number, market: Market, price: number): number =>
  roundToDefaultPrecision(nativeToQuote(size, market, price));

export const convertFromNativeSizeToBase = (size: number, market: Market, price: number): number =>
  roundToDefaultPrecision(nativeToBase(size, market, price));

export const convertMarginToSizeCurrency = (
  margin: number,
  market: Market,
  price: number,
  btcPrice?: number,
): number => {
  // Quanto (BTC-margined) support code; no current venue lists quanto markets
  if (market.info?.isQuanto) {
    if (!btcPrice) {
      diagnosticConsole.error('btcPrice is required for quanto markets');
      return 0;
    }
    const marginInQuote = handleRoundingError(margin * btcPrice);
    return convertFromQuoteSizeToNative(marginInQuote, market, price);
  }
  // END quanto support code
  if (market.isInverse) {
    return convertFromBaseSizeToNative(margin, market, price);
  } else {
    return convertFromQuoteSizeToNative(margin, market, price);
  }
};

export const convertSizeToMarginCurrency = (size: number, market: Market, price: number, btcPrice?: number): number => {
  // Quanto (BTC-margined) support code; no current venue lists quanto markets
  if (market.info?.isQuanto) {
    if (!btcPrice) {
      diagnosticConsole.error('btcPrice is required for quanto markets');
      return 0;
    }
    const sizeInUsd = convertFromNativeSizeToQuote(size, market, price);
    return handleRoundingError(sizeInUsd / btcPrice);
  }
  // END quanto support code
  if (market.isInverse) {
    return convertFromNativeSizeToBase(size, market, price);
  } else {
    return convertFromNativeSizeToQuote(size, market, price);
  }
};

export const convertFromMarginToQuote = (margin: number, market: Market, price?: number, btcPrice?: number): number => {
  // Quanto (BTC-margined) support code; no current venue lists quanto markets
  if (market.info?.isQuanto) {
    if (!btcPrice) {
      diagnosticConsole.error('btcPrice is required for quanto markets');
      return 0;
    }
    const marginInQuote = handleRoundingError(margin * btcPrice);
    return marginInQuote;
  }
  // END quanto support code
  if (market.isInverse) {
    if (!price) {
      diagnosticConsole.error('price is required for inverse markets');
      return 0;
    }
    return handleRoundingError(margin * price);
  } else {
    // linear already margined in quote
    return margin;
  }
};

export const getSizeCurrency = (market?: Market): string => {
  const contractSize = market?.contractSize || 1;
  const units = contractSize !== 1 ? 'Contracts' : market?.isInverse ? market?.quote : market?.base;
  return units || '';
};

export const getMarginCurrency = (market?: Market, fallback = ''): string => {
  // Quanto (BTC-margined) support code; no current venue lists quanto markets
  if (market?.info?.isQuanto) {
    return 'BTC';
  }
  // END quanto support code
  if (market?.isSpot) {
    return '';
  }
  const units = market?.isInverse ? market?.base : market?.quote;
  return units || fallback;
};

export const getContractType = (market?: Market): 'Inverse' | 'Quanto' | 'Linear' => {
  return market?.isInverse ? 'Inverse' : market?.info?.isQuanto ? 'Quanto' : 'Linear';
};

// PnL, in margin currency, of `size` (native units) opened at entryPrice and closed at exitPrice.
// Computed directly: differencing two rounded position values loses small inverse PnL entirely.
export const calculatePnlInMarginCurrency = (
  size: number,
  entryPrice: number,
  exitPrice: number,
  isLong: boolean,
  market: Market,
  btcPrice?: number,
): number => {
  const units = size * (market.contractSize || 1);
  let longPnl: number;
  // Quanto (BTC-margined) support code; no current venue lists quanto markets
  if (market.info?.isQuanto) {
    if (!btcPrice) {
      diagnosticConsole.error('btcPrice is required for quanto markets');
      return 0;
    }
    longPnl = (units * (exitPrice - entryPrice)) / btcPrice;
  } else if (market.isInverse) {
    longPnl = units * (1 / entryPrice - 1 / exitPrice);
  } else {
    longPnl = units * (exitPrice - entryPrice);
  }
  return handleRoundingError(isLong ? longPnl : -longPnl);
};

// Native size whose loss between entryPrice and stopPrice is at most `risk` margin currency.
// Floored to the lot step: rounding to nearest could size past the risk.
export const convertMarginRiskToNativeSize = (
  risk: number,
  entryPrice: number,
  stopPrice: number,
  market: Market,
  btcPrice?: number,
): number => {
  const contractSize = market.contractSize || 1;
  let rawNative: number;
  if (market.isInverse) {
    const lossPerQuoteUnit = Math.abs(1 / entryPrice - 1 / stopPrice);
    rawNative = risk / lossPerQuoteUnit / contractSize;
  } else {
    const riskInQuote = convertFromMarginToQuote(risk, market, entryPrice, btcPrice);
    rawNative = riskInQuote / Math.abs(entryPrice - stopPrice) / contractSize;
  }
  return roundToNearestMultipleDown(rawNative, market.precision.amount);
};
