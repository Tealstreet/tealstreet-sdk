import { describe, expect, it } from 'vitest';

import scalars from '../exchanges/rust/hyperliquid-signer-setup.golden.json';
import { invalidAccountField } from './invalidAccountField';

const exchange = 'hyperliquid';
const vault = '0xdfc24b077bc1425ad1dea75bcb6f8158e10df303';
const checked = '0xdfc24b077bc1425AD1DEA75bCB6f8158E10Df303';
const wrongChecksum = `0x${[...vault.slice(2)].map((c, i) => (i % 2 ? c.toUpperCase() : c)).join('')}`;

describe('invalidAccountField', () => {
  it.each([
    ['none', undefined],
    ['empty', ''],
    ['lower case', vault],
    ['upper case', `0x${vault.slice(2).toUpperCase()}`],
    ['a right checksum', checked],
    ['no 0x', vault.slice(2)],
    ['spaces around it', ` ${vault} `],
  ])('takes a vault with %s', (_, value) => {
    expect(invalidAccountField({ exchange, vault: value })).toBeUndefined();
  });

  it.each([
    ['a wrong checksum', wrongChecksum],
    ['a wrong checksum and no 0x', wrongChecksum.slice(2)],
    ['a character too few', vault.slice(0, -1)],
    ['a character too many', `${vault}0`],
    ['other text', 'my vault'],
  ])('names a vault with %s', (_, value) => {
    expect(invalidAccountField({ exchange, vault: value })).toBe('vault');
    expect(invalidAccountField({ exchange: 'hyperliquidspot', vault: value })).toBe('vault');
  });

  // The vectors the engine's own decoder is held to.
  const names = scalars.map(({ name }, index) => [name, index] as const);
  it.each(names)('judges the private key as the engine does: %s', (_, index) => {
    const { scalar, valid } = scalars[index];
    expect(invalidAccountField({ exchange, apiSecret: scalar })).toBe(valid ? undefined : 'apiSecret');
  });

  it.each([40, 62, 63, 65, 66])('names a private key of %d digits', (length) => {
    expect(invalidAccountField({ exchange, apiSecret: `0x${'1'.repeat(length)}` })).toBe('apiSecret');
  });

  it('leaves other exchanges alone', () => {
    expect(invalidAccountField({ exchange: 'txflow', vault: 'x', apiSecret: 'y' })).toBeUndefined();
  });
});
