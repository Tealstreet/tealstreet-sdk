import type { ExchangeName, ExchangeOptions } from '../types';

/**
 * The venues whose accounts a Tealstreet user can claim, so the venue's revenue
 * on that account's fills is attributed to them (and to whoever referred them).
 *
 * This lives in the SDK because every client claims: web, mobile (through its
 * sync) and the CLI share one resolver and one claim (TEAL-573). The revenue
 * registry stays in the monorepo; `venue-data` re-exports these under its old
 * names and fails to compile if a revenue venue is missing here.
 */
export type ClaimVenue = 'hyperliquid' | 'lighter';

/**
 * Exchanges that trade on a claimable venue, folded to that venue.
 * `hyperliquidspot` is here because it is the SAME WALLET as the perp account
 * even though spot pays us nothing: an identity is worth recording wherever we
 * see it, and what that identity earns is not this file's question.
 */
const CLAIM_VENUES: Partial<Record<ExchangeName, ClaimVenue>> = {
  hyperliquid: 'hyperliquid',
  hyperliquidspot: 'hyperliquid',
  lighter: 'lighter',
  'lighter-robinhood': 'lighter',
};

export const claimVenueOf = (exchange: ExchangeName): ClaimVenue | undefined =>
  Object.prototype.hasOwnProperty.call(CLAIM_VENUES, exchange) ? CLAIM_VENUES[exchange] : undefined;

const trimmed = (value: string | undefined): string | undefined => {
  const next = value?.trim();
  return next ? next : undefined;
};

type VenueAccountReader = (options: ExchangeOptions, exchange: ExchangeName) => string | undefined;

/**
 * A Lighter account id names its CHAIN as well as its index: mainnet and the
 * Robinhood chain number accounts independently, so `123` alone could be two
 * different traders, and `venue_accounts`' unique key is only (venue, id).
 * `fn_compute_lighter_affiliate_payouts` builds the same prefix from the fill's
 * integrator. Testnet accounts never appear in a revenue feed, so none resolve.
 */
const LIGHTER_ACCOUNT_INDEX = /^(0|[1-9][0-9]{0,15})$/;

// Ingestion stores only safe-integer indexes, so a larger one can never match a fill.
const isLighterAccountIndex = (index: string): boolean =>
  LIGHTER_ACCOUNT_INDEX.test(index) && Number.isSafeInteger(Number(index));

export const lighterVenueAccountId = (
  exchange: ExchangeName,
  options: Pick<ExchangeOptions, 'testnet'>,
  accountIndex: string | undefined,
): string | undefined => {
  const index = trimmed(accountIndex);
  if (options.testnet || !index || !isLighterAccountIndex(index) || claimVenueOf(exchange) !== 'lighter')
    return undefined;
  return `${exchange === 'lighter-robinhood' ? 'robinhood' : 'mainnet'}:${index}`;
};

/**
 * The venue-side id of a live account: the address whose fills we actually hold.
 *
 * Hyperliquid prefers `vault ?? applicationId` because that is the exact `user`
 * every info query is scoped to, so a claim can never disagree with the rows it
 * attributes — if that pair is wrong for an account, the account's stored fills
 * are wrong in the same direction, and attribution inherits the bug rather than
 * inventing a second one.
 *
 * **It falls back to `options.key`, and the first version was wrong to refuse
 * to.** `applicationId` is resolved during `start()` by an info call that can
 * time out or fail, and when it does the account is left with no id at all —
 * so what was written as "not yet" is silently "never", client-side, where
 * nothing can see it. The refusal was argued on the grounds that a key may be
 * an AGENT wallet rather than a trading address; that is true and it does not
 * matter. An address that never appears in the feed simply never matches, which
 * costs exactly nothing, while a missing claim costs the affiliate everything.
 * A wrong-but-inert row is also visible, and an absent one is not.
 *
 * The format check below is what keeps that fallback safe: anything that is not
 * a real address for the venue is still refused.
 *
 * Mapped over `ClaimVenue` for the same reason the revenue registry is:
 * declaring a venue without teaching this file how to name its accounts must
 * fail to compile, not fail at runtime on the one venue nobody tested.
 */
const VENUE_ACCOUNT_READERS: { readonly [K in ClaimVenue]: VenueAccountReader | null } = {
  hyperliquid: (options) => trimmed(options.vault) ?? trimmed(options.applicationId) ?? trimmed(options.key),
  // A numeric Application ID is the account index the engine trades with. An
  // L1-address config names its index only through the engine's identity
  // lookup, which `claimVenueAccounts` asks for.
  lighter: (options, exchange) => lighterVenueAccountId(exchange, options, options.applicationId),
};

/**
 * What a venue-side account id may look like.
 *
 * A format check is cheap and it removes the whole class of junk, typo and
 * probe claims — an id that cannot appear in the feed can never be attributed,
 * so storing it is pure surface. Ownership is the server's question, not this
 * file's.
 *
 * Mapped over `ClaimVenue` for the same reason the readers are: a new venue
 * must decide what its account ids look like, at compile time.
 */
const VENUE_ACCOUNT_FORMATS: { readonly [K in ClaimVenue]: RegExp | null } = {
  // A 20-byte EVM address, lowercased — the exact shape
  // `hyperliquid_builder_fills.trader_address` is stored in.
  hyperliquid: /^0x[0-9a-f]{40}$/,
  // `<chain>:<account index>`, the index also capped at Number.MAX_SAFE_INTEGER
  // below; the same rule is `fn_venue_account_id_valid`'s Lighter arm.
  lighter: /^(mainnet|robinhood):(0|[1-9][0-9]{0,15})$/,
};

/** Whether a venue's accounts may be claimed at all. */
export const isClaimableVenue = (venue: ClaimVenue): boolean => VENUE_ACCOUNT_FORMATS[venue] !== null;

export const isValidVenueAccountId = (venue: ClaimVenue, venueAccountId: string): boolean =>
  (VENUE_ACCOUNT_FORMATS[venue]?.test(venueAccountId) ?? false) &&
  (venue !== 'lighter' || isLighterAccountIndex(venueAccountId.split(':')[1]));

export type VenueAccount = {
  readonly venue: ClaimVenue;
  readonly venueAccountId: string;
};

/**
 * Lowercased, because `hyperliquid_builder_fills.trader_address` is stored
 * lowercased and a mixed-case claim would join to nothing while looking linked.
 */
export const resolveVenueAccount = (exchange: ExchangeName, options: ExchangeOptions): VenueAccount | undefined => {
  const venue = claimVenueOf(exchange);
  if (!venue) return undefined;

  const venueAccountId = VENUE_ACCOUNT_READERS[venue]?.(options, exchange)?.toLowerCase();
  if (!venueAccountId || !isValidVenueAccountId(venue, venueAccountId)) return undefined;

  return { venue, venueAccountId };
};
