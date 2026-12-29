import { hostedOkxBrokerId, INIT_FIELDS, projectHostedInitField } from './hostedInitFields';
import { UNAUTHENTICATED_PUBLIC_BYBIT_ACCOUNT, UNAUTHENTICATED_PUBLIC_DISALLOWED_FIELDS } from './publicBybitAccount';

/**
 * Build the init payload from exchange options.
 * Only includes non-secret fields from the allowlist.
 */
export function buildHostedInitPayload(
  acctName: string,
  exchName: string,
  options: Record<string, unknown>,
  { verbose = false }: { verbose?: boolean } = {},
): Record<string, unknown> {
  // The server knows a key-less bybit account by the shared public name, and
  // will only accept it on a token-less socket if the payload carries NONE of
  // the disallowed fields — presence alone disqualifies, so a resolved
  // `tealstreetProxy` or even `key: ''` is enough to be refused, and a
  // signed-out session then gets no data at all rather than an error it can act
  // on. Stripping here rather than at the caller keeps the name and the fields
  // that name implies in one place.
  // Detected, never renamed. The caller decides whether an account carries the
  // shared public identity, because the client keys its facade and its delta
  // baseline by the same name — a rename here that the client did not make would
  // put a name on the wire nothing matches, and every frame would be parsed and
  // then dropped.
  const isPublicBybit = acctName === UNAUTHENTICATED_PUBLIC_BYBIT_ACCOUNT;
  const payload: Record<string, unknown> = {
    accountName: acctName,
    exchangeName: exchName,
  };

  for (const field of INIT_FIELDS) {
    if (isPublicBybit && (UNAUTHENTICATED_PUBLIC_DISALLOWED_FIELDS as readonly string[]).includes(field)) {
      continue;
    }
    const value = projectHostedInitField(field, options[field]);
    if (value !== undefined) {
      payload[field] = value;
    }
  }

  // SDK #3579 signer metadata is only for private Hyperliquid registrations, never public/other venues.
  if (
    (exchName !== 'hyperliquid' && exchName !== 'hyperliquidspot') ||
    options.publicOnly === true ||
    options.publicDataOnly === true ||
    !payload.key
  )
    delete payload.hyperliquidSignerAddress;

  // Paradex's `key` is the private key, which stays in the browser. The server
  // gets the public account address, the identity the device checks when signing.
  if (exchName === 'paradex') {
    delete payload.key;
    if (options.paradexAddress) payload.key = options.paradexAddress;
  }

  // An account running on public data after its key was refused keeps the key in
  // its options; the server must not go on trying it.
  if (options.publicDataOnly === true) {
    delete payload.key;
    delete payload.passphrase;
  }

  // Accounts with no API key are public-only — tell the server so it uses
  // the shared public exchange instead of creating a private one
  if (!payload.key) {
    payload.publicOnly = true;
  }

  // A shared public account places nothing, and the server refuses one that names a rate.
  if (payload.publicOnly === true) delete payload.builderFeeBps;

  // Part of the server's account fingerprint, so only private OKX accounts carry it (SDK #3915).
  const okxBrokerId = hostedOkxBrokerId(exchName, options);
  if (okxBrokerId && payload.publicOnly !== true) payload.okxBrokerId = okxBrokerId;

  // This page dedupes roll notices by noticeId, so the box sends one to every private join
  // rather than once per user (TEAL-206). Connection-local; older boxes ignore it.
  if (payload.publicOnly !== true) payload.serverNoticesPerDevice = true;

  // Stamped so new accounts inherit the session-wide diagnostics state.
  if (verbose) payload.verbose = true;

  return payload;
}
