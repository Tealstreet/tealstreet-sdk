/**
 * Spot holds no short, so a buy there has nothing to reduce: it is an ordinary buy, and never sent as reduce-only
 * (TEAL-1255). The web host's `nothingToReduce.ts` follows this same rule.
 */
export const isSpotBuy = (market: { readonly isSpot?: boolean } | undefined, side: string): boolean =>
  market?.isSpot === true && side === 'buy';
