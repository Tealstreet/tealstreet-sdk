import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  connectBrowserWallet,
  createAgentWalletWithBrowserWallet,
  WALLET_SILENT,
} from '../../exchanges/hyperliquid/hyperliquid.agent';
import { approveBuilderFeeWithBrowserWallet } from '../../exchanges/hyperliquid/hyperliquid.builderFee';

vi.mock('../../telemetry', () => ({ reportEvent: vi.fn() }));

const ADDRESS = '0x1111111111111111111111111111111111111111';
const SIGNATURE = `0x${'11'.repeat(32)}${'22'.repeat(32)}1b`;
const ANSWERS: Record<string, unknown> = {
  eth_chainId: '0x1',
  eth_accounts: [ADDRESS],
  eth_requestAccounts: [ADDRESS],
  eth_signTypedData_v4: SIGNATURE,
};

/** Runs against the real ethers. `silentAt` is the question that never gets an answer, from its nth time on. */
function wallet(silentAt?: string, from = 1) {
  const asked: string[] = [];
  const request = async ({ method }: { method: string }) => {
    asked.push(method);
    if (method === silentAt && asked.filter((other) => other === method).length >= from) return new Promise(() => {});
    if (!(method in ANSWERS)) throw new Error(`Unexpected wallet request: ${method}`);
    return ANSWERS[method];
  };
  vi.stubGlobal('window', { ethereum: { request } });
  return asked;
}

const sent = vi.fn(async () => ({ json: async () => ({ status: 'ok' }) }));
/** Whether it ended within this time, and how. */
async function after<T>(ms: number, work: Promise<T>): Promise<T | 'still waiting'> {
  let result: T | 'still waiting' = 'still waiting';
  void work.then((value) => (result = value));
  await vi.advanceTimersByTimeAsync(ms);
  return result;
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.spyOn(console, 'log').mockImplementation(() => {});
  sent.mockClear();
  vi.stubGlobal('fetch', sent);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe.each([
  ['the API wallet', () => createAgentWalletWithBrowserWallet(ADDRESS), 'message'],
  ['the builder fee', () => approveBuilderFeeWithBrowserWallet(ADDRESS), 'message'],
  ['a connection', () => connectBrowserWallet(), 'error'],
] as const)('%s', (name, run, field) => {
  it.each([
    ['its chain at the start', 'eth_chainId', 1],
    ['its accounts', 'eth_accounts', 1],
    ...(name === 'a connection' ? [] : ([['its chain before the signature', 'eth_chainId', 3]] as const)),
  ] as const)('ends when the wallet never says %s, and sends nothing', async (_, method, from) => {
    const asked = wallet(method, from);
    expect(await after(10_100, run())).toEqual({ success: false, [field]: WALLET_SILENT });
    expect(asked).not.toContain('eth_signTypedData_v4');
    expect(sent).not.toHaveBeenCalled();
    // Nothing goes on in the background.
    const count = asked.length;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(asked).toHaveLength(count);
  });

  it.each(['eth_requestAccounts', ...(name === 'a connection' ? [] : ['eth_signTypedData_v4'])])(
    'gives the owner all the time for %s',
    async (method) => {
      wallet(method);
      expect(await after(3_600_000, run())).toBe('still waiting');
      expect(sent).not.toHaveBeenCalled();
    },
  );

  it('works with a wallet that answers', async () => {
    wallet();
    expect(await after(10_000, run())).toMatchObject({ success: true });
    expect(sent).toHaveBeenCalledTimes(name === 'a connection' ? 0 : 1);
  });
});
