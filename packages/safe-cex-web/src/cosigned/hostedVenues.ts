import rules from '@tealstreet/safe-cex/src/exchanges/rust/construction-rules.json';

/** Signing support shipped ahead of a passing live hosted test; these stay LOCAL until one passes. */
// SDK #4361 has no funded hosted proof for either OKX cash alias, so their keys stay local too.
const AWAITING_LIVE_TEST: ReadonlySet<string> = new Set(['paradex', 'derive', 'okxspot', 'okxdemospot']);

const venues = rules.venues as Record<string, { remoteSigning?: { enabled?: boolean } }>;

/**
 * Whether a venue cannot sign COSIGNED. The init frame carries the account's API key and
 * passphrase before signing could refuse, so ask this before sending anything.
 */
export const refusesCosignedInit = (exchangeName: string): boolean =>
  AWAITING_LIVE_TEST.has(exchangeName) || !venues[exchangeName]?.remoteSigning?.enabled;
