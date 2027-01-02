import { afterEach, expect, it, vi } from 'vitest';

import { mainWalletMismatch } from './mainWalletMismatch';

const MAIN = '0x2222222222222222222222222222222222222222';
const OTHER = '0x3333333333333333333333333333333333333333';
const API_WALLET = '0xAbCdEf0000000000000000000000000000000000';
const SECRET = `0x${'01'.repeat(32)}`;
const SIGNER = '0x1a642f0e3c3af545e7acbd38b07251b3990914f1';
const account = { exchange: 'hyperliquid', applicationId: MAIN, apiKey: API_WALLET };
const agentOf = (user: string) => ({ role: 'agent', data: { user } });
const SHARED = { authorizedUsers: [OTHER], threshold: 2 };

const answers = (role: unknown, shared: unknown = null, status = 200) => {
  const fetched = vi.fn(async (_: string, init: RequestInit) => {
    const { type } = JSON.parse(init.body as string);
    return new Response(JSON.stringify(type === 'userRole' ? role : shared), { status });
  });
  vi.stubGlobal('fetch', fetched);
  return () => fetched.mock.calls.map(([, init]) => JSON.parse(init.body as string));
};

afterEach(() => vi.unstubAllGlobals());

it('is certain only where the signer belongs to another wallet', async () => {
  const asked = answers(agentOf(OTHER));
  expect(await mainWalletMismatch(account)).toBe(true);
  expect(asked()).toEqual([
    { type: 'userRole', user: API_WALLET.toLowerCase() },
    { type: 'userToMultiSigSigners', user: MAIN },
  ]);
  answers({ role: 'user' });
  expect(await mainWalletMismatch({ ...account, exchange: 'hyperliquidspot' })).toBe(true);
});

it.each([
  ['its own API wallet', agentOf(MAIN), null],
  ['a multi-signature main wallet', agentOf(OTHER), SHARED],
  ['an unknown API wallet', { role: 'missing' }, null],
  ['a vault', { role: 'vault' }, null],
  ['a sub-account', { role: 'subAccount', data: { master: OTHER } }, null],
  ['an agent without its user', { role: 'agent' }, null],
  ['an unreadable answer', null, null],
])('says nothing about %s', async (_, role, shared) => {
  answers(role, shared);
  expect(await mainWalletMismatch(account)).toBe(false);
});

it('says nothing without an answer', async () => {
  answers(agentOf(OTHER), null, 429);
  expect(await mainWalletMismatch(account)).toBe(false);
  vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('Failed to fetch')));
  expect(await mainWalletMismatch(account)).toBe(false);
});

it('asks about the address the private key signs for, and never sends the key', async () => {
  const asked = answers(agentOf(OTHER));
  expect(await mainWalletMismatch({ ...account, apiSecret: SECRET })).toBe(true);
  expect(asked()[0]).toEqual({ type: 'userRole', user: SIGNER });
  expect(JSON.stringify(asked())).not.toContain('0101');
});

it.each([
  ['a vault or sub-account address', { vault: OTHER }],
  ['a main wallet that signs for itself', { apiKey: MAIN }],
  ['an address still being typed', { applicationId: '0x22' }],
  ['a private key in the wrong field', { apiKey: SECRET }],
  ['another exchange', { exchange: 'asterdex' }],
])('does not ask about %s', async (_, change) => {
  const asked = answers(agentOf(OTHER));
  expect(await mainWalletMismatch({ ...account, ...change })).toBe(false);
  expect(asked()).toEqual([]);
});
