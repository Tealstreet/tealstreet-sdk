import { expect, it, vi } from 'vitest';

import { hostedOkxBrokerId } from './hostedInitFields';
import { refusesCosignedInit } from './hostedVenues';

// Every venue here has remote signing on, so only the live-test hold can refuse one.
vi.mock('@tealstreet/safe-cex/src/exchanges/rust/construction-rules.json', () => {
  const names = ['bybit', 'paradex', 'derive', 'okxspot', 'okxdemospot'];
  return { default: { venues: Object.fromEntries(names.map((name) => [name, { remoteSigning: { enabled: true } }])) } };
});

it.each(['paradex', 'derive', 'okxspot', 'okxdemospot'])(
  'refuses %s until a live hosted test passes, even with remote signing on',
  (name) => {
    expect(refusesCosignedInit(name)).toBe(true);
  },
);

it('runs a venue with remote signing and refuses one without it', () => {
  expect(refusesCosignedInit('bybit')).toBe(false);
  expect(refusesCosignedInit('not-a-venue')).toBe(true);
});

it('attributes the OKX cash aliases like every other OKX venue', () => {
  const options = { extra: { okxBrokerId: 'abc123' } };
  expect(hostedOkxBrokerId('okx', options)).toBe('abc123');
  expect(hostedOkxBrokerId('okxspot', options)).toBe('abc123');
  expect(hostedOkxBrokerId('okxdemospot', options)).toBe('abc123');
  expect(hostedOkxBrokerId('bybit', options)).toBeUndefined();
});
