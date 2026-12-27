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

  describe('with a `vault`, the account its orders act for', () => {
    // `applicationId` never decides: not when it is the approver, the sub-account itself, or absent.
    const applicationIds: [string | undefined][] = [[WALLET], [SUB], [undefined]];
    const vaultIs = (answer: unknown) => {
      signerIs(agentOf(WALLET));
      roles[SUB] = answer;
    };
    const asked = () => request.mock.calls.map(([, init]) => JSON.parse(String(init.body)).user);

    it.each(applicationIds)("accepts a sub-account of the key's approver (applicationId %s)", async (applicationId) => {
      vaultIs({ role: 'subAccount', data: { master: WALLET.toLowerCase() } });
      await expect(check({ vault: SUB, applicationId })).resolves.toBeUndefined();
      expect(asked()).toEqual([SIGNER, SUB]);
    });

    it.each(applicationIds)("refuses another wallet's sub-account (applicationId %s)", async (applicationId) => {
      vaultIs({ role: 'subAccount', data: { master: OTHER } });
      await expect(check({ vault: SUB, applicationId })).rejects.toThrow(
        `${SIGNER}, an API wallet approved for ${WALLET}, not for ${SUB}`,
      );
    });

    it.each([
      ['another API wallet of the same owner', agentOf(WALLET)],
      ['an ordinary wallet', { role: 'user' }],
      ['an unknown address', { role: 'missing' }],
    ])('refuses %s', async (_, answer) => {
      vaultIs(answer);
      for (const [applicationId] of applicationIds)
        await expect(check({ vault: SUB, applicationId })).rejects.toThrow(
          `${SIGNER}, an API wallet approved for ${WALLET}, but \`vault\` ${SUB} is not a sub-account or a vault`,
        );
    });

    it.each(applicationIds)('says it could not check a real vault (applicationId %s)', async (applicationId) => {
      vaultIs({ role: 'vault' });
      await expect(check({ vault: SUB, applicationId })).resolves.toMatch(
        new RegExp(`^Could not check .* approved for ${SUB}: `),
      );
    });

    it('says it could not check when only the second lookup fails', async () => {
      signerIs(agentOf(WALLET));
      const answered = request.getMockImplementation()!;
      for (const failure of [
        () => Promise.reject(new TypeError('Failed to fetch')),
        async () => new Response('null', { status: 429 }),
        async () => Response.json({ role: 'subAccount' }),
      ]) {
        request.mockReset().mockImplementationOnce(answered).mockImplementationOnce(failure);
        await expect(check({ vault: SUB })).resolves.toContain(
          `Could not check that the signing key ${SIGNER} is approved for ${SUB}: `,
        );
        expect(request).toHaveBeenCalledTimes(2);
      }
    });

    it("still refuses the account's own wallet key", async () => {
      signerIs({ role: 'user' });
      await expect(check({ vault: SUB, applicationId: SIGNER })).rejects.toThrow("the account's own wallet");
    });
  });

  it('refuses a sub-account given without `vault`: its orders would go to the master', async () => {
    signerIs(agentOf(WALLET));
    await expect(check({ applicationId: SUB })).rejects.toThrow(`approved for ${WALLET}, not for ${SUB}`);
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

  it('gives up 6 s after it began, however many lookups that takes', async () => {
    const deadline = new AbortController();
    const timeout = vi.spyOn(AbortSignal, 'timeout').mockImplementation(() => deadline.signal);
    signerIs(agentOf(WALLET));
    const answered = request.getMockImplementation()!;
    request
      .mockReset()
      .mockImplementationOnce(answered)
      .mockImplementationOnce(async (_, { signal }) => {
        deadline.abort(new Error('timed out'));
        signal!.throwIfAborted();
        return Response.json(null);
      });
    await expect(check({ vault: SUB })).resolves.toContain('timed out');
    expect(request).toHaveBeenCalledTimes(2);
    expect(timeout.mock.calls).toEqual([[6000]]);
    timeout.mockRestore();
  });

  it('asks nothing for another exchange, or for a secret that is no key', async () => {
    await expect(check({}, 'bybit')).resolves.toBeUndefined();
    await expect(check({ secret: 'x' })).resolves.toBeUndefined();
    expect(request).not.toHaveBeenCalled();
  });
});
