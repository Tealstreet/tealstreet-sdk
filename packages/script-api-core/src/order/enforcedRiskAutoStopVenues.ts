import type { AutoStopPriceBand } from './enforcedRisk';
import type { EnforcedRiskMessageInfo } from './enforcedRiskMessages';
import type { ExchangeName } from '@tealstreet/safe-cex/src/types';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';

/**
 * Which stop primitive auto stop loss (TEAL-517) keeps on each venue, read from the venue metadata it already has.
 *
 * `whole`: an amount-0 stop (`supportsInfinityStops`), which closes whatever the position holds when it fires.
 * `sized`: a reduce-only stop sized to the position, resized as the position changes. Either is moved by an amend
 * where the venue declares the stop amendable, otherwise the new stop is placed before the old one is cancelled. An
 * entry's fill between those steps is covered by the stop the entry carries itself, at the same price.
 *
 * Unsupported: a venue where neither move is possible without a moment with no stop.
 */
export type AutoStopVenueSupport =
  | { readonly supported: true; readonly stop: 'whole' | 'sized' }
  | {
      readonly supported: false;
      readonly why: string;
      readonly reason?: 'unknownVenue' | 'noGaplessReplace' | 'locksPositionSize';
    };

const NO_GAPLESS_REPLACE: Readonly<Partial<Record<ExchangeName, string>>> = {
  // one closePosition stop per side, which the venue makes us cancel before placing its replacement, and a
  // stop-market order cannot be amended
  binance: 'it allows one whole-position stop per side and cannot move it in place',
  binanceinverse: 'it allows one whole-position stop per side and cannot move it in place',
  binancepm: 'it allows one whole-position stop per side and cannot move it in place',
  // a Binance clone: closePosition stops, and an amend is a cancel then a new order (review of #4207)
  asterdex: 'it allows one whole-position stop per side and cannot move it in place',
};

export const autoStopVenueSupport = (exchangeName: string): AutoStopVenueSupport => {
  const metadata = (exchangeMetadata as Partial<Record<string, (typeof exchangeMetadata)[ExchangeName]>>)[exchangeName];
  if (!metadata) return { supported: false, why: 'it is not a known venue', reason: 'unknownVenue' };
  const refused = NO_GAPLESS_REPLACE[exchangeName as ExchangeName];
  if (refused) return { supported: false, why: refused, reason: 'noGaplessReplace' };
  if (metadata.supportsInfinityStops) return { supported: true, stop: 'whole' };
  // a second sized stop beside the first cannot be placed where resting closes hold the position's size
  if (metadata.reduceOrdersLockPositionSize) {
    return {
      supported: false,
      reason: 'locksPositionSize',
      why: 'its stops hold the position size, so a replacement cannot rest beside the old one',
    };
  }
  return { supported: true, stop: 'sized' };
};

/**
 * Venues whose stop amend is a cancel and then a new order (no modify endpoint), so an amend leaves a moment with no
 * stop. Auto stop loss moves a stop there by placing the new one first and cancelling the old one after: both are
 * reduce-only, so two at once cannot open anything. Where the venue refuses the second stop, the host keeps the old
 * stop and warns: the amend's cancel-then-place is never a fallback.
 */
const PLACE_BEFORE_CANCEL: Readonly<Partial<Record<ExchangeName, string>>> = {
  bitrue: 'no modify endpoint: an amend cancels the stop, then places its replacement',
};

/** Auto stop loss moves this venue's stops by placing the new one before cancelling the old one, not by an amend. */
export const autoStopPlacesBeforeCancel = (exchangeName: string): boolean =>
  PLACE_BEFORE_CANCEL[exchangeName as ExchangeName] !== undefined;

/** The message a client shows where auto stop loss cannot run. */
export const autoStopUnavailableMessage = (venueLabel: string, support: AutoStopVenueSupport): string | undefined =>
  support.supported ? undefined : `Auto stop loss isn't available on ${venueLabel} yet: ${support.why}.`;

/** Additive translation metadata; custom support records without a reason keep their English fallback. */
export const autoStopUnavailableMessageInfo = (
  venueLabel: string,
  support: AutoStopVenueSupport,
): EnforcedRiskMessageInfo | undefined =>
  support.supported || support.reason === undefined
    ? undefined
    : { kind: 'autoStopUnavailable', params: { venueLabel, reason: support.reason } };

/**
 * A venue's own limit on a loss stop's trigger (TEAL-643): a long's stop at or above `longFloor` of the price it checks
 * against, a short's at or below `shortCeiling` of it, and any stop at or below `maxPrice` outright. `source` is how the
 * limit is known; a venue measured to have none says so, so the next reader does not go looking. A venue or side with
 * no limit here is bounded only by what a refusal teaches (`autoStopBandAfterRejection`).
 */
interface StopBandRule {
  readonly longFloor?: number;
  readonly shortCeiling?: number;
  readonly maxPrice?: number;
  readonly source: string;
}

// measured live on the team accounts, 2026-12-15, BTC USDT perps, whole-position stops (TEAL-643)
const MEASURED_NO_BAND = 'measured 2026-12-15: a long stop at 0.1 and a short stop at over 20,000x mark both accepted';

const STOP_PRICE_BANDS: Readonly<Partial<Record<ExchangeName, StopBandRule>>> = {
  bybit: {
    longFloor: 0.1,
    source: 'refusal `StopLoss(0):1000 < 10_pcnt of base:451101000` (Sentry TEALSTREET-NEXT-F9H, 2026-12-14)',
  },
  blofin: {
    maxPrice: 100_000_000,
    source:
      'measured 2026-12-15: 0.1 accepted for a long; 100,000,000.1 refused `102063 Price can not be higher than 100,000,000 USDT`',
  },
  okx: { source: MEASURED_NO_BAND },
  bitget: { source: MEASURED_NO_BAND },
  bitunix: { source: MEASURED_NO_BAND },
};

/** The stop band a venue declares, at `reference`; undefined where it declares none. */
export const autoStopPriceBand = (exchangeName: string, reference: number): AutoStopPriceBand | undefined => {
  const rule = STOP_PRICE_BANDS[exchangeName as ExchangeName];
  if (!rule || !(reference > 0)) return undefined;
  const ceiling = Math.min(
    rule.shortCeiling !== undefined ? reference * rule.shortCeiling : Infinity,
    rule.maxPrice ?? Infinity,
  );
  return tighterAutoStopBand(
    rule.longFloor !== undefined ? { floor: reference * rule.longFloor } : undefined,
    ceiling < Infinity ? { ceiling } : undefined,
  );
};

/** The tighter of two bands, side by side: the higher floor, the lower ceiling. */
export const tighterAutoStopBand = (
  a: AutoStopPriceBand | undefined,
  b: AutoStopPriceBand | undefined,
): AutoStopPriceBand | undefined => {
  const floor = Math.max(a?.floor ?? 0, b?.floor ?? 0);
  const ceiling = Math.min(a?.ceiling ?? Infinity, b?.ceiling ?? Infinity);
  if (!(floor > 0) && ceiling === Infinity) return undefined;
  return { ...(floor > 0 ? { floor } : {}), ...(ceiling < Infinity ? { ceiling } : {}) };
};

// Bybit names the band in its own fixed-point units: `StopLoss(0):<price> < <pct>_pcnt of base:<base>`.
const BYBIT_BAND_REFUSAL = /(?:StopLoss|TakeProfit)\(\d+\):(\d+)\s*([<>])\s*(\d+)_pcnt of base:(\d+)/i;
// any other refusal of a trigger price for being too far, too low or too high, or out of a range or limit
const BAND_REFUSAL =
  /(?:price|trigger)[^.]{0,80}(?:out of|outside|exceed|too (?:low|high)|lower than|higher than|less than|greater than|range|limit|band)/i;

/**
 * How far from the market a band learned from an unparsed refusal may still sit, as a fraction of the reference. Such a
 * refusal may not be about the band at all, so it may tighten a stop only while it is this far out, never toward the
 * market itself.
 */
const UNPARSED_BAND_LIMIT = 0.5;

/**
 * The band to price with once the venue refused a stop at `rejectedPrice` (TEAL-643), or undefined when the refusal
 * names no band, so the host backs off as for any refusal. The answer is strictly inside `rejectedPrice`, so a retry
 * never sends that price again: Bybit's refusal names its band exactly; any other band refusal halves the stop's
 * distance from the market, while the stop is more than `UNPARSED_BAND_LIMIT` away. Merged with `band`, the tighter.
 */
export const autoStopBandAfterRejection = (args: {
  readonly isLong: boolean;
  readonly rejectedPrice: number;
  readonly reference: number;
  readonly message: string;
  readonly band?: AutoStopPriceBand;
}): AutoStopPriceBand | undefined => {
  const { isLong, rejectedPrice, reference, message, band } = args;
  if (!(rejectedPrice > 0) || !(reference > 0)) return undefined;
  const inside = (bound: number) => (isLong ? bound > rejectedPrice : bound < rejectedPrice);
  const learned = (bound: number): AutoStopPriceBand | undefined =>
    inside(bound) ? tighterAutoStopBand(band, isLong ? { floor: bound } : { ceiling: bound }) : undefined;
  const bybit = BYBIT_BAND_REFUSAL.exec(message);
  if (bybit) {
    const [, sentUnits, , pct, baseUnits] = bybit;
    const units = Number(sentUnits);
    // the fixed-point scale is read off the price we sent, so it holds for any symbol's decimals
    const bound = units > 0 ? (rejectedPrice / units) * Number(baseUnits) * (Number(pct) / 100) : undefined;
    if (bound !== undefined && Number.isFinite(bound)) return learned(bound);
  }
  if (!BAND_REFUSAL.test(message) && !bybit) return undefined;
  const limit = isLong ? reference * (1 - UNPARSED_BAND_LIMIT) : reference * (1 + UNPARSED_BAND_LIMIT);
  const halfway = (rejectedPrice + reference) / 2;
  return learned(isLong ? Math.min(halfway, limit) : Math.max(halfway, limit));
};
