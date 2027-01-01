import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../auth', () => ({
  getAuthState: vi.fn(() => ({ state: 'signed_in' })),
  getProxyTokenFromConfig: vi.fn(() => 'proxy-token'),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));

import type { SpikeRecordStep } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import { getAuthState } from '../auth';
import { selectStorageOwner } from '../storage-context';
import { claimSpikeFiring, readSpikeFirings } from './claims';

const firing = {
  id: 'firing-1',
  ruleId: 'rule-1',
  armedAt: 1,
  ruleUpdatedAt: 2,
  host: 'cli-1',
  criticalRevision: 3,
} as SpikeRecordStep;

const fetchMock = vi.fn();
const originalFetch = global.fetch;

beforeEach(() => {
  selectStorageOwner('user-1');
  fetchMock.mockReset();
  global.fetch = fetchMock as unknown as typeof fetch;
});
afterEach(() => {
  global.fetch = originalFetch;
});

describe('claimSpikeFiring', () => {
  it.each(['landed', 'claimedElsewhere', 'ruleChanged', 'settingsMoved', 'failed'])(
    'answers %s as the server did',
    async (result) => {
      fetchMock.mockResolvedValueOnce(Response.json({ result }));
      await expect(claimSpikeFiring(firing)).resolves.toBe(result);
      const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit];
      expect(url).toBe('http://localhost:3000/api/cli/spike-triggers/claim');
      expect(init.headers).toMatchObject({ authorization: 'Bearer proxy-token' });
      expect(JSON.parse(String(init.body))).toEqual(firing);
    },
  );

  it.each([400, 401, 404, 429])('is failed when the server refused it with %i', async (status) => {
    fetchMock.mockResolvedValueOnce(new Response(null, { status }));
    await expect(claimSpikeFiring(firing)).resolves.toBe('failed');
  });

  it('answers nothing when the claim may have landed', async () => {
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 503 }));
    await expect(claimSpikeFiring(firing)).resolves.toBeUndefined();
    fetchMock.mockRejectedValueOnce(new Error('timeout'));
    await expect(claimSpikeFiring(firing)).resolves.toBeUndefined();
    fetchMock.mockResolvedValueOnce(Response.json({ result: 'something new' }));
    await expect(claimSpikeFiring(firing)).resolves.toBeUndefined();
  });

  it('gives no answer to a claim whose login changed while it was out', async () => {
    fetchMock.mockImplementationOnce(async () => {
      selectStorageOwner('user-2');
      return Response.json({ result: 'landed' });
    });
    await expect(claimSpikeFiring(firing)).resolves.toBeUndefined();
  });

  it('asks nothing without a valid login', async () => {
    vi.mocked(getAuthState).mockReturnValueOnce({ state: 'expired' } as ReturnType<typeof getAuthState>);
    await expect(claimSpikeFiring(firing)).resolves.toBe('failed');
    expect(fetchMock).not.toHaveBeenCalled();
  });
});

describe('readSpikeFirings', () => {
  it('reads the firings, and learns nothing from an error', async () => {
    const firings = { 'rule-1': [{ id: 'firing-1', armedAt: 1, firedAt: 2, host: 'cli-1' }] };
    fetchMock.mockResolvedValueOnce(Response.json({ firings }));
    await expect(readSpikeFirings()).resolves.toEqual(firings);
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 503 }));
    await expect(readSpikeFirings()).resolves.toBeUndefined();
  });
});
