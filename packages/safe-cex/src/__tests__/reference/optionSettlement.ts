import type { Market, OptionSettlement } from '../../types';

/** As Rust `OptionSettlement::at`: absent while live or without a known expiry; settled once priced. */
export const optionSettlement = (market: Market | undefined, now: number): OptionSettlement | undefined => {
  const terms = market?.option;
  if (!terms || !Number.isFinite(terms.expiry) || now < terms.expiry) return undefined;
  const price = terms.settlementPrice;
  return price !== null && Number.isFinite(price) && price >= 0
    ? { status: 'settled', price }
    : { status: 'pending', price: null };
};
