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
