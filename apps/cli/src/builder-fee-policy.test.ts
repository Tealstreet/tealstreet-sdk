import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./auth', () => ({
  getAuthState: vi.fn(),
  getProxyTokenFromConfig: vi.fn(),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));
vi.mock('./logger', () => ({ logger: { info() {}, warn() {}, error() {}, debug() {} } }));

import { getAuthState, getProxyTokenFromConfig } from './auth';
import { __resetBuilderFeePolicyForTest, readBuilderFeeExempt } from './builder-fee-policy';

/** TEAL-571: the CLI's own engines omit the builder fee only on the server's confirmed answer for this login. */

const fetchMock = vi.fn();
const originalFetch = global.fetch;
const answer = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });

beforeEach(() => {
  fetchMock.mockReset();
  __resetBuilderFeePolicyForTest();
  global.fetch = fetchMock as unknown as typeof fetch;
  vi.mocked(getAuthState).mockReturnValue({ state: 'signed_in', userId: 'user-1' });
  vi.mocked(getProxyTokenFromConfig).mockReturnValue('proxy-token');
});

afterEach(() => {
  global.fetch = originalFetch;
});

describe('builder fee policy', () => {
  it("reads the server's answer with the CLI login token", async () => {
    fetchMock.mockResolvedValue(answer({ exempt: true, revision: '3' }));
    await expect(readBuilderFeeExempt()).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      'http://localhost:3000/api/cli/builder-fee-policy',
      expect.objectContaining({ headers: expect.objectContaining({ authorization: 'Bearer proxy-token' }) }),
    );
  });

  it('keeps the fee for a confirmed non-exempt user', async () => {
    fetchMock.mockResolvedValue(answer({ exempt: false, revision: '0' }));
    await expect(readBuilderFeeExempt()).resolves.toBe(false);
  });

  it.each([
    ['a 503', () => answer({ unauthoritative: true }, 503)],
    ['a server without the route', () => answer({}, 404)],
    ['a malformed body', () => answer({ exempt: 'yes' })],
    ['a network error', () => Promise.reject(new Error('offline'))],
  ])('keeps the fee on %s and does not remember it', async (_label, reply) => {
    fetchMock.mockImplementationOnce(reply);
    await expect(readBuilderFeeExempt()).resolves.toBe(false);
    fetchMock.mockResolvedValueOnce(answer({ exempt: true, revision: '1' }));
    await expect(readBuilderFeeExempt()).resolves.toBe(true);
  });

  it.each([['not_logged_in'], ['expired']] as const)('keeps the fee without asking when %s', async (state) => {
    vi.mocked(getAuthState).mockReturnValue({ state });
    await expect(readBuilderFeeExempt()).resolves.toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('keeps the fee when the login cannot be read, instead of failing the engine', async () => {
    vi.mocked(getAuthState).mockImplementation(() => {
      throw new Error('config unreadable');
    });
    await expect(readBuilderFeeExempt()).resolves.toBe(false);
  });

  it('shares one read across engines built together and reuses a fresh answer', async () => {
    fetchMock.mockResolvedValue(answer({ exempt: true, revision: '2' }));
    await expect(Promise.all([readBuilderFeeExempt(), readBuilderFeeExempt()])).resolves.toEqual([true, true]);
    await expect(readBuilderFeeExempt()).resolves.toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('asks again once the answer is older than 30 s, so a removal reaches the next engine', async () => {
    vi.useFakeTimers();
    try {
      fetchMock.mockResolvedValueOnce(answer({ exempt: true, revision: '2' }));
      await expect(readBuilderFeeExempt()).resolves.toBe(true);
      vi.advanceTimersByTime(30_001);
      fetchMock.mockResolvedValueOnce(answer({ exempt: false, revision: '3' }));
      await expect(readBuilderFeeExempt()).resolves.toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });
});
