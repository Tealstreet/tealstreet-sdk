import { describe, expect, it } from 'vitest';

import { inheritClientOrderIdPrefix } from '../../exchanges/clientOrderId';

describe('bracket child identity namespaces', () => {
  it.each(['0x74736173' + '1'.repeat(24), 'tsasl1234567890123456', 'a'.repeat(31)])(
    'cannot repeat the parent or sibling even when minted randomness repeats: %s',
    (value) => {
      for (const last of '0123456789abcdef!') {
        const parent = value.slice(0, -1) + last;
        // Feed both children the exact parent instead of random bytes: uniqueness must be structural.
        const prefixLength = parent.startsWith('0x') ? 10 : 8;
        const sl = inheritClientOrderIdPrefix(parent, parent, prefixLength, false);
        const tp = inheritClientOrderIdPrefix(parent, parent, prefixLength, true);
        expect(new Set([parent, sl, tp]).size).toBe(3);
        expect(sl).toHaveLength(parent.length);
        expect(tp).toHaveLength(parent.length);
        expect(sl.slice(0, prefixLength)).toBe(parent.slice(0, prefixLength));
        expect(tp.slice(0, prefixLength)).toBe(parent.slice(0, prefixLength));
      }
    },
  );

  it('matches the Rust golden hex and ASCII vectors without changing native constraints', () => {
    const hex = inheritClientOrderIdPrefix(
      '0x74736173111111111111111111111111',
      '0x22222222333333334444444455555555',
      10,
      false,
    );
    expect(hex).toBe('0x74736173333333334444444455555550');
    expect(hex).toMatch(/^0x[0-9a-f]{32}$/);
    const ascii = inheritClientOrderIdPrefix('tsasl1234567890123456', 'abcdefghijklmnopqrstu', 8, false);
    expect(ascii).toBe('tsasl123ijklmnopqrst0');
    expect(ascii).toMatch(/^[A-Za-z0-9]{1,31}$/);
  });

  it('uses the venue width even when a Bitrue caller ID looks hexadecimal', () => {
    expect(inheritClientOrderIdPrefix('0x1234567890Parent', 'abcdefghijklmnopqrstu', 8, false)).toBe(
      '0x123456ijklmnopqrst0',
    );
  });

  it('leaves absent and non-ASCII namespaces on the existing generation path', () => {
    expect(inheritClientOrderIdPrefix(undefined, 'minted', 8, false)).toBe('minted');
    expect(inheritClientOrderIdPrefix('名前', 'minted', 8, true)).toBe('minted');
  });
});
