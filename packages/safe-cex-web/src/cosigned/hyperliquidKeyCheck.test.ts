import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { checkHyperliquidKey } from './hyperliquidKeyCheck';

const secret = `${'0'.repeat(63)}1`;
const SIGNER = '0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf';
const WALLET = `0x${'Aa'.repeat(20)}`;
const OTHER = `0x${'2'.repeat(40)}`;
const SUB = `0x${'3'.repeat(40)}`;
const agentOf = (user: string) => ({ role: 'agent', data: { user } });

const request = vi.fn<(url: string, init: RequestInit) => Promise<Response>>();
/** Hyperliquid's answer for each address asked about, by its lower-case form. */
let roles: Record<string, unknown>;
const check = (options: object = {}, exchangeName = 'hyperliquid') =>
  checkHyperliquidKey(exchangeName, { key: SIGNER, secret, applicationId: WALLET, ...options } as never);

beforeEach(() => {
  roles = {};
  request.mockReset().mockImplementation(async (_, init) => {
    const { type, user } = JSON.parse(String(init.body));
    expect(type).toBe('userRole');
    return Response.json(roles[user.toLowerCase()]);
  });
  vi.stubGlobal('fetch', request);
});
afterEach(() => vi.unstubAllGlobals());
const signerIs = (answer: unknown) => (roles[SIGNER.toLowerCase()] = answer);

describe('checkHyperliquidKey', () => {
  it('accepts an API wallet approved for the account, however the addresses are written', async () => {
    signerIs(agentOf(WALLET.toLowerCase()));
    await expect(check()).resolves.toBeUndefined();
    expect(request.mock.calls.map(([url]) => url)).toEqual(['https://api.hyperliquid.xyz/info']);
    expect(JSON.stringify(request.mock.calls)).not.toContain(secret);
    await check({ testnet: true });
    expect(request.mock.lastCall?.[0]).toBe('https://api.hyperliquid-testnet.xyz/info');
  });

  it.each([
    ['an unknown address', { role: 'missing' }, `${SIGNER}, which is not an API wallet approved for ${WALLET}`],
    ['another wallet', { role: 'user' }, `${SIGNER}, which is not an API wallet approved for ${WALLET}`],
    [
      "another account's API wallet",
      agentOf(OTHER),
      `${SIGNER}, an API wallet approved for ${OTHER}, not for ${WALLET}`,
    ],
  ])('refuses the key of %s, and names its address', async (_, answer, message) => {
    signerIs(answer);
    await expect(check()).rejects.toThrow(message);
  });

  it("refuses the account's own wallet key", async () => {
    signerIs({ role: 'user' });
    await expect(check({ applicationId: SIGNER.toLowerCase() })).rejects.toThrow("the account's own wallet");
  });

  it('lets the API wallet of its master trade a sub-account', async () => {
    signerIs(agentOf(WALLET));
    await expect(check({ vault: SUB })).resolves.toBeUndefined();
    expect(request).toHaveBeenCalledOnce();
    roles[SUB] = { role: 'subAccount', data: { master: WALLET } };
    await expect(check({ vault: SUB, applicationId: SUB })).resolves.toBeUndefined();
    await expect(check({ vault: SUB, applicationId: undefined })).resolves.toBeUndefined();
    roles[SUB] = { role: 'subAccount', data: { master: OTHER } };
    await expect(check({ vault: SUB, applicationId: undefined })).rejects.toThrow(
      `approved for ${WALLET}, not for ${SUB}`,
    );
    // Without `vault` its orders would go to the master's account.
    await expect(check({ applicationId: SUB })).rejects.toThrow(`not for ${SUB}`);
    roles[SUB] = { role: 'vault' };
    await expect(check({ vault: SUB, applicationId: undefined })).resolves.toMatch(/^Could not check/);
  });

  it.each([
    ['no connection', () => Promise.reject(new TypeError('Failed to fetch'))],
    ['a rate limit', async () => new Response('null', { status: 429 })],
    ['a page instead of an answer', async () => new Response('<html>')],
    ['an empty answer', async () => Response.json(null)],
    ['a role it does not know', async () => Response.json({ role: 'new' })],
    ['an API wallet with no owner', async () => Response.json({ role: 'agent' })],
  ])('says it could not check, and refuses nothing, on %s', async (_, answer) => {
    request.mockImplementation(answer);
    const message = await check();
    expect(message).toContain(`Could not check that the signing key ${SIGNER} is approved for ${WALLET}: `);
  });

  it('gives up after 6 s', async () => {
    const timeout = vi.spyOn(AbortSignal, 'timeout').mockReturnValue(AbortSignal.abort(new Error('timed out')));
    request.mockImplementation(async (_, { signal }) => (signal!.throwIfAborted(), Response.json(null)));
    await expect(check()).resolves.toContain('timed out');
    expect(timeout).toHaveBeenCalledWith(6000);
    timeout.mockRestore();
  });

  it('asks nothing for another exchange, or for a secret that is no key', async () => {
    await expect(check({}, 'bybit')).resolves.toBeUndefined();
    await expect(check({ secret: 'x' })).resolves.toBeUndefined();
    expect(request).not.toHaveBeenCalled();
  });
});
