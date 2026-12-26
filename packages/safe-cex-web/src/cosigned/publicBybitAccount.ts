/**
 * The signed-out public-Bybit pseudo-account.
 *
 * `__pub_bybit` is not an account anybody owns. It is the ONE identity the
 * exchange-server accepts on a socket carrying no proxy token, which is what a
 * signed-out visitor has: no session, so `/api/proxykey` can mint nothing. The
 * server's contract (`services/exchange-server/CLAUDE.md`) is deliberately
 * narrow — exactly one init payload, named this, `bybit`, `publicOnly: true`,
 * and carrying no credential, routing, testnet or diagnostic field.
 *
 * Shared because the name has to be identical in three places at once: the wire,
 * the client's facade key, and the client's delta baseline. When they drifted on
 * mobile — the host registered `__pub_bybit`, the client kept the UI's name —
 * every frame for the signed-out path was parsed and then dropped, which is the
 * first thing a new user sees.
 */

import type { ExchangeOptions } from '@tealstreet/safe-cex/src/types';

export const UNAUTHENTICATED_PUBLIC_BYBIT_ACCOUNT = '__pub_bybit';

/**
 * Fields the server refuses on a token-less socket. Presence alone is
 * disqualifying — it does not matter that the value is empty — so an account
 * carrying `key: ''` or a resolved `tealstreetProxy` is rejected and the
 * signed-out session gets no data at all. Every entry but the hosted-wire
 * `verbose` is a generated `ExchangeOptions` key, so a renamed field fails to
 * compile rather than silently leaving the denylist.
 */
export const UNAUTHENTICATED_PUBLIC_DISALLOWED_FIELDS = [
  'key',
  'passphrase',
  'testnet',
  'applicationId',
  'apiKeyIndex',
  'paradexAddress',
  'subkeyAddress',
  'subaccount',
  'orderlyExchangeId',
  'grvtTradingAccountId',
  'tealstreetProxy',
  'tealstreetTunnel',
  'tealstreetWsRoute',
  'proxyRegion',
  'verbose',
  'hyperliquidBuilder',
  'vault',
  'bybitSiteId',
  'enableSpotMarkets',
  'enableInverseMarkets',
  'enableOptionMarkets',
] as const satisfies ReadonlyArray<keyof ExchangeOptions | 'verbose'>;

export function isKeylessBybit(exchangeName: unknown, options: Record<string, unknown> | undefined): boolean {
  return exchangeName === 'bybit' && !options?.key;
}

/** The name the SERVER knows this account by. */
export function serverAccountNameFor(
  accountName: string,
  exchangeName: unknown,
  options: Record<string, unknown> | undefined,
): string {
  return isKeylessBybit(exchangeName, options) ? UNAUTHENTICATED_PUBLIC_BYBIT_ACCOUNT : accountName;
}

/**
 * Rewrite an outbound `init` so it names the account the way the server will.
 *
 * Applied at the single point where the client both records the facade's account
 * and sends the message, so the two cannot disagree.
 */
export function withServerAccountName(message: unknown): unknown {
  const payload = message as { op?: string; data?: Record<string, unknown> } | null;
  if (!payload || payload.op !== 'init') return message;

  const data = payload.data;
  const accountName = data?.accountName;
  if (typeof accountName !== 'string') return message;

  const serverName = serverAccountNameFor(accountName, data?.exchangeName, data?.options as Record<string, unknown>);
  if (serverName === accountName) return message;

  return { ...payload, data: { ...data, accountName: serverName } };
}
