import { expect, it } from 'vitest';

import { computePairingProof } from './pairing';

// The same vector is pinned in NX `apps/web/src/app/api/cli/pairingProof.test.ts`:
// the CLI's answer and the server's check must agree byte for byte.
it('answers a challenge with the HMAC the server verifies', () => {
  expect(computePairingProof('1'.repeat(64), '2'.repeat(64))).toBe('9d3ea79b353766c38c08cdb249a778dc72971d9563c2b3cf54b529020545448c');
});

it('gives a different answer for every challenge and every secret', () => {
  const base = computePairingProof('1'.repeat(64), '2'.repeat(64));
  expect(computePairingProof('1'.repeat(64), '3'.repeat(64))).not.toBe(base);
  expect(computePairingProof('4'.repeat(64), '2'.repeat(64))).not.toBe(base);
});
