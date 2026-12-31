import type { ExchangeName } from '../types';

/** The venue of Tealstreet's built-in demo account. */
export const DEMO_VENUE: ExchangeName = 'paper';

export const isDemoVenue = (exchange: string | null | undefined): boolean => exchange === DEMO_VENUE;

/**
 * Accounts to leave out when a figure is summed across `accounts`: demo money never adds to real
 * money. Empty when every account is a demo, so a demo on its own still shows its own figure.
 */
export const demoNamesOutsideTotal = (
  accounts: readonly { readonly name: string; readonly exchange?: string | null }[],
): ReadonlySet<string> => {
  const demo = accounts.filter(({ exchange }) => isDemoVenue(exchange));
  return new Set(demo.length === accounts.length ? [] : demo.map(({ name }) => name));
};
