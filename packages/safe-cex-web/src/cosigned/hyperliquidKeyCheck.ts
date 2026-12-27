/** Asks Hyperliquid whose key an account was given, before anything is signed with it. */
import type { ExchangeOptions } from '@tealstreet/safe-cex/src/types';

import { BASE_URLS } from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.types';

import { hyperliquidSignerAddress } from './hyperliquidSigner';

const TIMEOUT_MS = 6000;

const same = (a: string | undefined, b: string | undefined) => !!a && a.toLowerCase() === b?.toLowerCase();

/** The documented `userRole` answer: what an address is, and the account it acts for. */
async function roleOf(user: string, testnet: boolean, signal: AbortSignal): Promise<{ role: string; owner?: string }> {
  const response = await fetch(`${testnet ? BASE_URLS.TESTNET : BASE_URLS.PRODUCTION}/info`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ type: 'userRole', user }),
    signal,
  });
  if (!response.ok) throw new Error(`Hyperliquid answered ${response.status}`);
  const { role, data } = (await response.json()) as { role?: unknown; data?: { user?: string; master?: string } };
  const owner = role === 'agent' ? data?.user : data?.master;
  const known = ['agent', 'subAccount'].includes(role as string)
    ? !!owner
    : ['user', 'vault', 'missing'].includes(role as string);
  if (!known) throw new Error('Hyperliquid gave an answer this client does not know');
  return { role: role as string, owner };
}

/**
 * Throws when Hyperliquid's answer shows that `secret` is not the key of an API wallet approved for
 * the account its orders act for: `vault` if set, else `applicationId`. Returns why when that could
 * not be found out: the key may then be fine.
 */
export async function checkHyperliquidKey(exchangeName: string, options: ExchangeOptions): Promise<string | undefined> {
  const signer = hyperliquidSignerAddress(exchangeName, { ...options });
  // Not a key at all: the server refuses the account for that.
  if (!signer) return undefined;
  const { applicationId, vault, testnet = false } = options;
  const account = vault || applicationId!;
  const unchecked = (why: string) =>
    `Could not check that the signing key ${signer} is approved for ${account}: ${why}`;
  // One deadline for both lookups.
  const signal = AbortSignal.timeout(TIMEOUT_MS);
  let answer: Awaited<ReturnType<typeof roleOf>>;
  let traded: typeof answer | undefined;
  try {
    answer = await roleOf(signer, testnet, signal);
    if (answer.role === 'agent' && vault) traded = await roleOf(vault, testnet, signal);
  } catch (error) {
    return unchecked(error instanceof Error ? error.message : String(error));
  }
  if (answer.role === 'agent') {
    if (traded?.role === 'vault') return unchecked('Hyperliquid does not say who may trade a vault');
    const approvedFor = `The signing key belongs to ${signer}, an API wallet approved for ${answer.owner}`;
    if (traded && traded.role !== 'subAccount')
      throw new Error(`${approvedFor}, but \`vault\` ${account} is not a sub-account or a vault`);
    // The API wallet of its master trades a sub-account.
    if (same(answer.owner, traded ? traded.owner : account)) return undefined;
    throw new Error(`${approvedFor}, not for ${account}`);
  }
  if (same(signer, account) || same(signer, applicationId))
    throw new Error(
      `The signing key belongs to ${signer}, the account's own wallet. Use the key of an API wallet approved for it`,
    );
  throw new Error(`The signing key belongs to ${signer}, which is not an API wallet approved for ${account}`);
}
