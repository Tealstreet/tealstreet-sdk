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
  { readonly supported: true; readonly stop: 'whole' | 'sized' } | { readonly supported: false; readonly why: string };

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
  if (!metadata) return { supported: false, why: 'it is not a known venue' };
  const refused = NO_GAPLESS_REPLACE[exchangeName as ExchangeName];
  if (refused) return { supported: false, why: refused };
  if (metadata.supportsInfinityStops) return { supported: true, stop: 'whole' };
  // a second sized stop beside the first cannot be placed where resting closes hold the position's size
  if (metadata.reduceOrdersLockPositionSize) {
    return {
      supported: false,
      why: 'its stops hold the position size, so a replacement cannot rest beside the old one',
    };
  }
  return { supported: true, stop: 'sized' };
};

/** The message a client shows where auto stop loss cannot run. */
export const autoStopUnavailableMessage = (venueLabel: string, support: AutoStopVenueSupport): string | undefined =>
  support.supported ? undefined : `Auto stop loss isn't available on ${venueLabel} yet: ${support.why}.`;
