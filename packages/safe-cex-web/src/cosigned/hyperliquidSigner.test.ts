import { expect, it } from 'vitest';

import { hyperliquidSignerAddress } from './hyperliquidSigner';

// The published address of private key 1.
const secret = `${'0'.repeat(63)}1`;
const signer = '0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf';
const key = `0x${'1'.repeat(40)}`;

it.each(['hyperliquid', 'hyperliquidspot'])('derives the agent address for %s, with or without 0x', (venue) => {
  expect(hyperliquidSignerAddress(venue, { key, secret })).toBe(signer);
  expect(hyperliquidSignerAddress(venue, { key, secret: `0x${secret}` })).toBe(signer);
});

it.each([
  ['another venue', 'bybit', { key, secret }],
  ['public data', 'hyperliquid', { key, secret, publicOnly: true }],
  ['a refused key', 'hyperliquid', { key, secret, publicDataOnly: true }],
  ['no read wallet', 'hyperliquid', { secret }],
  ['a secret that is not hex', 'hyperliquid', { key, secret: 'not-a-key' }],
  ['a key outside the curve', 'hyperliquid', { key, secret: '0'.repeat(64) }],
])('derives nothing for %s', (_, venue, options) => {
  expect(hyperliquidSignerAddress(venue, options)).toBeUndefined();
});
