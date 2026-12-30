import { describe, expect, it } from 'vitest';

import { buildHostedInitPayload } from './hostedInitPayload';
import { refusesCosignedInit } from './hostedVenues';

const SECRET = 'SECRET-CANARY';

describe('buildHostedInitPayload', () => {
  it('sends the key and never the secret', () => {
    const payload = buildHostedInitPayload('Main', 'bybit', { key: 'k', secret: SECRET, privateKey: SECRET });
    expect(payload).toMatchObject({ accountName: 'Main', exchangeName: 'bybit', key: 'k' });
    expect(payload).not.toHaveProperty('publicOnly');
    expect(JSON.stringify(payload)).not.toContain(SECRET);
  });

  it('sends a Paradex address in place of its key, which is the private key', () => {
    const payload = buildHostedInitPayload('P', 'paradex', { key: SECRET, secret: SECRET, paradexAddress: '0xabc' });
    expect(payload.key).toBe('0xabc');
    expect(JSON.stringify(payload)).not.toContain(SECRET);
  });

  it("keeps the saved account's own id in the page", () => {
    const payload = buildHostedInitPayload('Main', 'bybit', { key: 'k', accountId: 'acct-1' });
    expect(payload).toEqual(buildHostedInitPayload('Main', 'bybit', { key: 'k' }));
    expect(payload).not.toHaveProperty('accountId');
  });

  it('marks an account without a key as public', () => {
    expect(buildHostedInitPayload('Main', 'bybit', {}).publicOnly).toBe(true);
    expect(
      buildHostedInitPayload('Main', 'bybit', { key: 'k', passphrase: 'p', publicDataOnly: true }),
    ).not.toHaveProperty('passphrase');
  });

  it("sends a private account's own builder rate, and null while it is unknown", () => {
    const sent = (builderFeeBps: unknown, key = 'k') =>
      buildHostedInitPayload('L', 'lighter', { key, builderFeeBps }).builderFeeBps;
    expect(sent(1)).toBe(1);
    expect(sent(0)).toBe(0);
    expect(sent(null)).toBeNull();
    for (const unnamed of [undefined, '1', Number.NaN]) expect(sent(unnamed)).toBeUndefined();
    expect(sent(1, '')).toBeUndefined();
  });

  it('marks only a HyroTrader demo account, and sends nothing else from extra', () => {
    const extra = { hyrotraderMode: 'demo', endpoints: 'https://client.invalid', token: SECRET };
    expect(buildHostedInitPayload('Demo', 'hyrotrader', { key: 'k', extra }).extra).toEqual({ hyrotraderMode: 'demo' });
    for (const other of [undefined, null, 'demo', {}, { hyrotraderMode: 'production' }, { okxBrokerId: 'abc123' }])
      expect(buildHostedInitPayload('Main', 'hyrotrader', { key: 'k', extra: other })).not.toHaveProperty('extra');
  });

  it('asks for diagnostics only when told to', () => {
    expect(buildHostedInitPayload('Main', 'bybit', { key: 'k' })).not.toHaveProperty('verbose');
    expect(buildHostedInitPayload('Main', 'bybit', { key: 'k' }, { verbose: true }).verbose).toBe(true);
  });
});

it('admits only venues whose signing is proven on the hosted server', () => {
  expect(refusesCosignedInit('bybit')).toBe(false);
  for (const venue of ['paradex', 'derive', 'polymarket', 'not-a-venue']) expect(refusesCosignedInit(venue)).toBe(true);
});
