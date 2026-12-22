import { expect, it } from 'vitest';

import { hostedOkxBrokerId, OKX_BROKER_VENUES } from './hostedInitFields';
import { refusesCosignedInit } from './hostedVenues';

it.each(['paradex', 'derive', 'okxspot', 'okxdemospot'])('refuses %s until a live hosted test passes', (name) => {
  expect(refusesCosignedInit(name)).toBe(true);
});

it('runs a venue whose signing is proven and refuses an unknown one', () => {
  expect(refusesCosignedInit('bybit')).toBe(false);
  expect(refusesCosignedInit('not-a-venue')).toBe(true);
});

it('attributes the OKX cash aliases like every other OKX venue', () => {
  expect(OKX_BROKER_VENUES.has('okxspot') && OKX_BROKER_VENUES.has('okxdemospot')).toBe(true);
  expect(hostedOkxBrokerId('bybit', { extra: { okxBrokerId: 'abc123' } })).toBeUndefined();
});
