import { afterEach, describe, expect, it, vi } from 'vitest';

import { builderFeeRateFromTenthsBps, checkBuilderFeeApproved } from '../exchanges/hyperliquid/hyperliquid.builderFee';

const mockFetch = (impl: () => Promise<Partial<Response>> | never) => {
  vi.stubGlobal('fetch', vi.fn(impl) as unknown as typeof fetch);
};

describe('checkBuilderFeeApproved', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('reports approval when the builder fee is set', async () => {
    mockFetch(async () => ({ ok: true, status: 200, text: async () => '10' }));

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result).toEqual({ approved: true, maxFeeRate: '0.01%', maxFeeRateTenthsBps: 10 });
    expect(result.error).toBeUndefined();
  });

  it('rejects positive builder fees below the Tealstreet order fee', async () => {
    mockFetch(async () => ({ ok: true, status: 200, text: async () => '5' }));

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result).toEqual({ approved: false, maxFeeRate: '0.005%', maxFeeRateTenthsBps: 5 });
    expect(result.error).toBeUndefined();
  });

  it('reports a genuine denial with no error', async () => {
    mockFetch(async () => ({ ok: true, status: 200, text: async () => '0' }));

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result.approved).toBe(false);
    expect(result.error).toBeUndefined();
  });

  it('distinguishes a non-2xx response from a denial', async () => {
    mockFetch(async () => ({ ok: false, status: 503, text: async () => 'Service Unavailable' }));

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result.approved).toBe(false);
    expect(result.error).toContain('503');
  });

  it('distinguishes an unparseable body from a denial', async () => {
    // A CDN error page still arrives with a 200 in some edge configurations.
    mockFetch(async () => ({ ok: true, status: 200, text: async () => '<html>nope</html>' }));

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result.approved).toBe(false);
    expect(result.error).toBe('Unexpected response from Hyperliquid');
  });

  it('distinguishes a network failure from a denial', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    mockFetch(() => {
      throw new Error('Failed to fetch');
    });

    const result = await checkBuilderFeeApproved('0xabc');

    expect(result.approved).toBe(false);
    expect(result.error).toBe('Failed to fetch');
  });
});

describe('builderFeeRateFromTenthsBps', () => {
  it('prints every tenth of a basis point exactly', () => {
    expect([0, 1, 7, 10, 30, 50].map(builderFeeRateFromTenthsBps)).toEqual([
      '0%',
      '0.001%',
      '0.007%',
      '0.01%',
      '0.03%',
      '0.05%',
    ]);
    for (let tenths = 0; tenths <= 100; tenths += 1) {
      expect(builderFeeRateFromTenthsBps(tenths)).toBe(`${Number((tenths / 1000).toFixed(3))}%`);
    }
  });
});
