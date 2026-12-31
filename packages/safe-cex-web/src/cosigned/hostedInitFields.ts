import type { ExchangeOptions } from '@tealstreet/safe-cex/src/types';

// Shared hosted settings: DELEGATED preserves the same account scope as COSIGNED.
// Its projection omits passphrase; plaintext signing material stays in the facade.
// `builderFeeExempt` is deliberately absent: the box reads it from the verified proxy token (TEAL-571).
export const INIT_FIELDS = [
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
  'publicOnly',
  'publishIntervalMs',
  // Connection-local ticker rows (AGT-107); absent keeps the venue's full table.
  'activeTickerSymbols',
  // Hosted uPnL follows the user's price basis; projectHostedInitField drops sibling tuning keys.
  'tuning',
  // Preserve the approved builder wallet/rate instead of falling back to another tier.
  'hyperliquidBuilder',
  // SDK #3579 requires the captured agent signer, independently of read key/vault.
  'hyperliquidSignerAddress',
  // A Hyperliquid vault must never silently become the main wallet; preserve regional hosts too.
  'vault',
  'bybitSiteId',
  'enableSpotMarkets',
  'enableInverseMarkets',
  'enableOptionMarkets',
  // The client reads native sections as revision-2 patches (TEAL-406, SDK #4156): the
  // reader's capability, set by a client that decodes them (mobile); absent stays whole.
  'scxfSectionDeltas',
  // The client stands its Auto SL maintainer down while the resident advertises it writes (TEAL-838), so the box
  // does not count it as a writer. Set by the controller for a DELEGATED registration; absent counts as a writer.
  'autoStopStandsDown',
  // The trader's own rate on Lighter and AsterDEX (TEAL-758); null while unknown, absent for the standard fee.
  'builderFeeBps',
  // Only the HyroTrader demo mark; projectHostedInitField drops every other `extra` key.
  'extra',
] as const satisfies ReadonlyArray<
  | keyof ExchangeOptions
  | 'publicOnly'
  | 'hyperliquidSignerAddress'
  | 'publishIntervalMs'
  | 'activeTickerSymbols'
  | 'scxfSectionDeltas'
  | 'autoStopStandsDown'
  | 'builderFeeBps'
>;

/** Apply the nested allowlist at both the delegated facade and hosted wire boundary. */
export function projectHostedInitField(field: typeof INIT_FIELDS[number], value: unknown): unknown {
  if (field === 'scxfSectionDeltas') return Number.isInteger(value) && (value as number) >= 2 ? value : undefined;
  if (field === 'autoStopStandsDown') return value === true ? true : undefined;
  if (field === 'builderFeeBps') return value === null || Number.isFinite(value) ? value : undefined;
  if (field === 'extra') {
    return typeof value === 'object' && value !== null && 'hyrotraderMode' in value && value.hyrotraderMode === 'demo'
      ? { hyrotraderMode: 'demo' }
      : undefined;
  }
  if (field !== 'tuning') return value;
  if (
    typeof value !== 'object' || value === null ||
    !('calculateUpnlFromRealtimeLastPrice' in value) ||
    typeof value.calculateUpnlFromRealtimeLastPrice !== 'boolean'
  ) return undefined;
  return { calculateUpnlFromRealtimeLastPrice: value.calculateUpnlFromRealtimeLastPrice };
}

/** The private OKX venues the hosted server attributes to a sub-broker code (SDK #3915). */
// SDK #4361's cash aliases keep the same OKX broker attribution.
export const OKX_BROKER_VENUES: ReadonlySet<string> = new Set([
  'okx',
  'okxeu',
  'okxdemo',
  'okxeudemo',
  'okxspot',
  'okxdemospot',
]);
const OKX_BROKER_CODE = /^[A-Za-z0-9]{1,16}$/;

/** The account's validated OKX sub-broker code, carried in `options.extra` up to the wire. */
export function okxBrokerIdExtra(options: Record<string, unknown>): string | undefined {
  const extra = options.extra;
  if (typeof extra !== 'object' || extra === null || !('okxBrokerId' in extra)) return undefined;
  const code = extra.okxBrokerId;
  return typeof code === 'string' && OKX_BROKER_CODE.test(code) ? code : undefined;
}

/** SDK #3915 reads the code from top-level init `okxBrokerId`, on OKX venues only; absent means the main code. */
export function hostedOkxBrokerId(exchangeName: string, options: Record<string, unknown>): string | undefined {
  return OKX_BROKER_VENUES.has(exchangeName) ? okxBrokerIdExtra(options) : undefined;
}
