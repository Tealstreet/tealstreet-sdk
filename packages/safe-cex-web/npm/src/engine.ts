/** Stands in for safe-cex's all-venue wasm loader: only a venue the app imported can load. */
import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';

import { betaVenueFamily } from '@tealstreet/safe-cex-wasm/beta-venues';
import { familyLoader } from '../../../../sdk-rs/hosts/wasm/js/family-loader.mjs';

/** One venue's engine, imported from this package's subpath for it. */
export interface CosignedVenue {
  readonly family: string;
  /** Imports the venue's wasm-bindgen module; its wasm is fetched when the first account is added. */
  load(): Promise<unknown>;
}

const venues = new Map<string, CosignedVenue>();

export function useVenues(added: readonly CosignedVenue[]): void {
  for (const venue of added) venues.set(venue.family, venue);
}

/** The venue's wasm family; throws when the app did not pass that venue in. */
export function requireVenue(exchangeName: string): string {
  const family = betaVenueFamily(exchangeName);
  if (venues.has(family)) return family;
  const message = `Pass the ${family} venue to createCosignedClient to use ${exchangeName}`;
  throw new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent' });
}

export const loadEngine = familyLoader((family: string) => venues.get(family)!.load(), requireVenue);
