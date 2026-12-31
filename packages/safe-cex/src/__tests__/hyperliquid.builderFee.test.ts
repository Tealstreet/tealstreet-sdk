import { ethers } from 'ethers';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { approvalTypedData } from '../exchanges/hyperliquid/hyperliquid.approvals';
import {
  APPROVE_BUILDER_FEE_TYPES,
  builderFeeRateFromTenthsBps,
  checkBuilderFeeApproved,
  HYPERLIQUID_BUILDER_DOMAIN,
  HYPERLIQUID_BUILDER_DOMAIN_TESTNET,
} from '../exchanges/hyperliquid/hyperliquid.builderFee';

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

// The web app's multisig page puts its own fields after the first one, and several people sign the result.
describe('the message of the builder fee approval', () => {
  const APPROVAL = 'HyperliquidTransaction:ApproveBuilderFee';

  it('keeps its fields and their order', () => {
    const [chainField, ...approvalFields] = APPROVE_BUILDER_FEE_TYPES[APPROVAL];
    expect(chainField).toEqual({ name: 'hyperliquidChain', type: 'string' });
    expect(approvalFields).toEqual([
      { name: 'maxFeeRate', type: 'string' },
      { name: 'builder', type: 'address' },
      { name: 'nonce', type: 'uint64' },
    ]);
    expect(ethers.TypedDataEncoder.from(APPROVE_BUILDER_FEE_TYPES).encodeType(APPROVAL)).toBe(
      'HyperliquidTransaction:ApproveBuilderFee(string hyperliquidChain,string maxFeeRate,address builder,uint64 nonce)',
    );
  });

  it.each([
    [false, HYPERLIQUID_BUILDER_DOMAIN, 42161],
    [true, HYPERLIQUID_BUILDER_DOMAIN_TESTNET, 421614],
  ])('keeps its domain on Arbitrum unless told otherwise (testnet %s)', (testnet, domain, chainId) => {
    expect(JSON.stringify(domain)).toBe(
      JSON.stringify({
        name: 'HyperliquidSignTransaction',
        version: '1',
        chainId,
        verifyingContract: '0x0000000000000000000000000000000000000000',
      }),
    );
    const approval = { type: 'approveBuilderFee', maxFeeRate: '0.01%', builder: `0x${'2'.repeat(40)}` } as const;
    const data = approvalTypedData(approval, { nonce: 1, testnet });
    expect([data.domain, data.types, data.primaryType]).toEqual([domain, APPROVE_BUILDER_FEE_TYPES, APPROVAL]);
    // Another chain for one approval must not change the shared domain.
    expect(approvalTypedData(approval, { nonce: 1, testnet, chainId: 8453 }).domain.chainId).toBe(8453);
    expect(domain.chainId).toBe(chainId);
  });
});
