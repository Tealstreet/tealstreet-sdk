import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { exchangeMetadata } from '../../exchangeMetadata';
import { FrameStore } from '../../store/frameStore';
import { HyrotraderExchange } from '../reference/bybit/hyrotrader.exchange';

// The account-options mapper never constructs an exchange. Avoid importing
// every venue through its unused factory dependency, and fail if it is called.
vi.mock('../../index', () => ({
  createExchange: () => {
    throw new Error('accountToExchangeOptions must not create an exchange');
  },
}));

const PRODUCTION = 'https://sim-bybit.hyro.trade';
const DEMO = 'https://sim-tealstreet.hyro.site';

const live: HyrotraderExchange[] = [];
const create = (hyrotraderMode?: 'demo' | 'production') => {
  const exchange = new HyrotraderExchange(
    'hyrotrader',
    { key: '', secret: '', ...(hyrotraderMode && { extra: { hyrotraderMode } }) },
    new FrameStore(),
  );
  live.push(exchange);
  return exchange;
};
afterEach(() => {
  live.splice(0).forEach((exchange) => exchange.dispose());
  vi.unstubAllEnvs();
  vi.resetModules();
});

describe('HyroTrader hosts', () => {
  it('fixes the production and demo hosts in code, on both network names', async () => {
    const types = await import('../../exchanges/bybit/bybit.types');
    for (const network of ['livenet', 'testnet'] as const) {
      expect(types.HYROTRADER_PROD_URL[network]).toBe(PRODUCTION);
      expect(types.HYROTRADER_PROD_WS_URL.public.linear[network]).toBe('wss://sim-bybit.hyro.trade/v5/public/linear');
      expect(types.HYROTRADER_PROD_WS_URL.private[network]).toBe('wss://sim-bybit.hyro.trade/v5/private');
      expect(types.HYROTRADER_SIMULATOR_URL[network]).toBe(DEMO);
      expect(types.HYROTRADER_SIMULATOR_WS_URL.public.linear[network]).toBe(
        'wss://sim-tealstreet.hyro.site/v5/public/linear',
      );
      expect(types.HYROTRADER_SIMULATOR_WS_URL.private[network]).toBe('wss://sim-tealstreet.hyro.site/v5/private');
    }
  });

  it('ignores deployment variables, so a key cannot be sent to another host', async () => {
    for (const mode of ['PROD', 'SIMULATOR'])
      for (const part of ['REST', 'PUBLIC_WS', 'PRIVATE_WS'])
        vi.stubEnv(`NEXT_PUBLIC_HYROTRADER_${mode}_${part}_URL`, 'https://elsewhere.test');
    vi.resetModules();
    const types = await import('../../exchanges/bybit/bybit.types');
    expect(types.HYROTRADER_PROD_URL.livenet).toBe(PRODUCTION);
    expect(types.HYROTRADER_SIMULATOR_URL.livenet).toBe(DEMO);
    expect(JSON.stringify(types)).not.toContain('elsewhere.test');
  });

  it('documents both hosts in the venue setup and probes the production one for latency', () => {
    const setup = readFileSync(resolve(__dirname, '../../../../../sdk-rs/venues/bybit/README.md'), 'utf8');
    expect(setup).toContain(`\`${PRODUCTION}\``);
    expect(setup).toContain(`\`${DEMO}\``);
    expect(exchangeMetadata.hyrotrader.latencyDomain).toBe(new URL(PRODUCTION).host);
  });

  it.each([undefined, 'production'] as const)('sends an ordinary account (mode %s) to production only', (mode) => {
    const exchange = create(mode);
    expect(exchange.isDemo).toBe(false);
    expect(exchange.getBybitRestBaseUrl('livenet')).toBe(PRODUCTION);
    expect(exchange.getBybitPublicWsUrl('linear', 'livenet')).toBe('wss://sim-bybit.hyro.trade/v5/public/linear');
    expect(exchange.getBybitPrivateWsUrl('livenet')).toBe('wss://sim-bybit.hyro.trade/v5/private');
  });

  it('sends an explicit demo account to the demo simulator', () => {
    const exchange = create('demo');
    expect(exchange.isDemo).toBe(true);
    expect(exchange.getBybitRestBaseUrl('livenet')).toBe(DEMO);
    expect(exchange.getBybitPublicWsUrl('linear', 'livenet')).toBe('wss://sim-tealstreet.hyro.site/v5/public/linear');
    expect(exchange.getBybitPrivateWsUrl('livenet')).toBe('wss://sim-tealstreet.hyro.site/v5/private');
  });

  it('maps only an account marked as the demo into demo exchange options', async () => {
    const { accountToExchangeOptions } = await import('../../createExchangeFromAccount');
    const account = { exchange: 'hyrotrader', name: 'challenge', apiKey: 'key', apiSecret: 'secret' } as const;
    expect(accountToExchangeOptions({ ...account, hyrotraderDemo: true }).extra?.hyrotraderMode).toBe('demo');
    expect(accountToExchangeOptions({ ...account, hyrotraderDemo: false }).extra?.hyrotraderMode).toBe('production');
    expect(accountToExchangeOptions(account).extra?.hyrotraderMode).toBe('production');
  });

  it('keeps the local REST order-lifecycle fallback engaged for both demo and production', () => {
    // The base gates this fallback on `isDemo`. HyroTrader's private WS is simulator-backed in
    // both modes and its delivery is not yet measured against Bybit mainnet, so both keep it.
    for (const exchange of [create('demo'), create()]) {
      const { shouldUseLocalRestOrderLifecycleFallback: fallback } = exchange as unknown as {
        shouldUseLocalRestOrderLifecycleFallback: () => boolean;
      };
      expect(fallback.call(exchange)).toBe(true);
    }
  });
});
