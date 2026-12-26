// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { RemoteSignerRequest } from '@tealstreet/safe-cex/src/types';
import { signHostedWsAuth } from '@tealstreet/safe-cex/src/exchanges/rust/legacySigning';

import {
  forgetSigningAccount,
  noteSignRequestReceived,
  registerSigningAccount,
  registerSigningExchange,
  signRequest,
  takeSignRequestReceivedAt,
  warmSigningExchange,
} from './signingHost';

const createExchange = vi.fn();

vi.mock('@tealstreet/safe-cex/src', () => ({
  createExchange: (...args: unknown[]) => createExchange(...args),
}));

const creds = { key: 'k', secret: 's' };
const signHttpRequest = vi.fn(async () => ({ id: 'r1', headers: {} }));

let account = 0;
const nextAccount = () => `acct-${++account}`;

afterEach(() => vi.unstubAllEnvs());

beforeEach(() => {
  createExchange.mockReset();
  createExchange.mockImplementation(() => ({ signHttpRequest }));
  signHttpRequest.mockClear();
});

describe('credentials', () => {
  it('cannot sign for an unregistered account', () => {
    expect(warmSigningExchange(nextAccount())).toBe(false);
  });

  it('builds the exchange once and caches it', () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    expect(warmSigningExchange(name)).toBe(true);
    expect(warmSigningExchange(name)).toBe(true);
    expect(createExchange).toHaveBeenCalledTimes(1);
    expect(createExchange).toHaveBeenCalledWith('bybit', creds);
  });

  it('drops the cached exchange on re-register, so a rotated key cannot keep signing', () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    warmSigningExchange(name);
    registerSigningAccount(name, 'bybit', { key: 'k', secret: 's2' });
    warmSigningExchange(name);
    expect(createExchange).toHaveBeenCalledTimes(2);
    expect(createExchange).toHaveBeenLastCalledWith('bybit', { key: 'k', secret: 's2' });
  });

  it('clears credentials when the account loses its key or secret', () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    registerSigningAccount(name, 'bybit', { key: 'k' });
    expect(warmSigningExchange(name)).toBe(false);
  });

  it('forgets the exchange and the secret', () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    warmSigningExchange(name);
    forgetSigningAccount(name);
    expect(warmSigningExchange(name)).toBe(false);
  });

  it('does not memoize a rejected exchange', async () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    createExchange.mockReturnValueOnce(Promise.reject(new Error('chunk load failed')));

    expect(warmSigningExchange(name)).toBe(true);
    await expect(signRequest(name, { id: 'a' })).rejects.toThrow('chunk load failed');

    // A cached rejection would poison the account until a full reload.
    await expect(signRequest(name, { id: 'b' })).resolves.toMatchObject({ response: { id: 'r1' } });
    expect(createExchange).toHaveBeenCalledTimes(2);
  });
});

describe('signRequest', () => {
  it.each(['txflow-address', 'txflow-agent'])('forwards %s byte-for-byte to the device SDK', async (outputFormat) => {
    vi.stubEnv('NODE_ENV', 'development');
    vi.stubEnv('NEXT_PUBLIC_VERCEL_ENV', 'development');
    vi.stubEnv('NEXT_PUBLIC_TXFLOW_TESTNET', 'true');
    const name = nextAccount();
    const options = {
      key: 'synthetic-agent-address',
      secret: 'synthetic-device-scalar',
      applicationId: 'synthetic-owner',
      testnet: true,
    };
    const request = {
      id: `synthetic-${outputFormat}`,
      type: 'ws-auth',
      accountName: name,
      exchangeName: 'txflow',
      wsAuth: {
        outputFormat,
        toSign: '{"owner":"synthetic-owner","action":{"orders":[{"p":"50000.0","s":"0.010"}]},"nonce":1700000000000}',
      },
    };
    const response = { id: request.id, wsAuthSignature: 'synthetic-signature' };
    const signWsAuth = vi.fn().mockResolvedValue(response);
    createExchange.mockReturnValueOnce({ signHttpRequest, signWsAuth });
    registerSigningAccount(name, 'txflow', options);
    try {
      expect((await signRequest(name, request)).response).toBe(response);
      expect(createExchange).toHaveBeenCalledExactlyOnceWith('txflow', options);
      expect(signWsAuth).toHaveBeenCalledExactlyOnceWith(request);
      expect(signWsAuth.mock.calls[0]?.[0]).toBe(request);
      expect(signHttpRequest).not.toHaveBeenCalled();
    } finally {
      forgetSigningAccount(name);
    }
  });

  it('retires the previous credentials before a host refuses the registration', () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    const admit = vi.fn(() => { throw new Error('refused by the host'); });
    expect(() => registerSigningAccount(name, 'txflow', creds, admit)).toThrow('refused by the host');
    expect(admit).toHaveBeenCalledExactlyOnceWith('txflow', creds);
    expect(warmSigningExchange(name)).toBe(false);
    expect(createExchange).not.toHaveBeenCalled();
  });

  it('signs with an engine the caller already runs instead of building a second one', async () => {
    const name = nextAccount();
    const engine = { signHttpRequest: vi.fn().mockResolvedValue({ id: 'r' }), signWsAuth: vi.fn() };
    registerSigningExchange(name, engine);
    expect(warmSigningExchange(name)).toBe(true);
    expect((await signRequest(name, { id: 'r', type: 'http' })).response).toEqual({ id: 'r' });
    expect(createExchange).not.toHaveBeenCalled();
    forgetSigningAccount(name);
    expect(warmSigningExchange(name)).toBe(false);
  });

  it.each([false, true])('keeps GRVT orders on the browser wallet codec (testnet=%s)', async (testnet) => {
    const name = nextAccount();
    const options = { ...creds, testnet, grvtTradingAccountId: '222' };
    const toSign = JSON.stringify({ subaccount: '222', testnet, nonce: 42 });
    const request: RemoteSignerRequest = {
      id: `grvt-${testnet}`, accountName: name, exchangeName: 'grvt', type: 'ws-auth',
      wsAuth: { outputFormat: 'grvt-order', toSign },
    };
    const signature = `0x${'12'.repeat(85)}`;
    const hostedWalletSigning = vi.fn(() => signature);
    const hostedSigning = vi.fn(async () => { throw new Error('GRVT must use the device wallet codec'); });
    const signWsAuth = vi.fn((value: RemoteSignerRequest) => signHostedWsAuth({ hostedWalletSigning, hostedSigning }, value));
    createExchange.mockReturnValueOnce({ signHttpRequest, signWsAuth });
    registerSigningAccount(name, 'grvt', options);
    try {
      expect((await signRequest(name, request)).response).toEqual({ id: request.id, wsAuthSignature: signature });
      expect(createExchange).toHaveBeenCalledExactlyOnceWith('grvt', options);
      expect(signWsAuth).toHaveBeenCalledExactlyOnceWith(request);
      expect(hostedWalletSigning).toHaveBeenCalledExactlyOnceWith({ toSign, outputFormat: 'grvt-order' });
      expect(hostedSigning).not.toHaveBeenCalled();
      expect(signHttpRequest).not.toHaveBeenCalled();
    } finally { forgetSigningAccount(name); }
  });

  it.each(['primary', 'secondary'])('forwards kraken-sha512 and the %s descriptor unchanged to the device SDK', async (slot) => {
    const name = nextAccount();
    const request = {
      id: `kraken-${slot}`,
      accountName: name,
      exchangeName: 'kraken',
      type: 'ws-auth',
      wsAuth: {
        outputFormat: 'kraken-sha512',
        toSign: JSON.stringify({ slot, payload: 'symbol=PF_XBTUSD&note=%C3%A9+%2B/api/v3/sendorder' }),
      },
    };
    const response = {
      id: request.id,
      wsAuthSignature: JSON.stringify({ credential: 'fixture-public-key', signature: 'fixture-signature' }),
    };
    const signWsAuth = vi.fn().mockResolvedValue(response);
    createExchange.mockReturnValueOnce({ signHttpRequest, signWsAuth });
    registerSigningAccount(name, 'kraken', creds);

    const result = await signRequest(name, request);

    expect(createExchange).toHaveBeenCalledWith('kraken', creds);
    expect(signWsAuth).toHaveBeenCalledExactlyOnceWith(request);
    expect(signWsAuth.mock.calls[0][0]).toBe(request);
    expect(result.response).toBe(response);
    expect(signHttpRequest).not.toHaveBeenCalled();
    forgetSigningAccount(name);
  });

  it('preserves an older device SDK format refusal without retrying HTTP signing', async () => {
    const name = nextAccount();
    const request = {
      id: 'kraken-unsupported',
      type: 'ws-auth',
      wsAuth: { outputFormat: 'kraken-sha512', toSign: '{"slot":"primary","payload":"challenge"}' },
    };
    const response = { id: request.id, error: 'Unsupported WS auth output format' };
    const signWsAuth = vi.fn().mockResolvedValue(response);
    createExchange.mockReturnValueOnce({ signHttpRequest, signWsAuth });
    registerSigningAccount(name, 'kraken', creds);

    expect((await signRequest(name, request)).response).toBe(response);
    expect(signWsAuth).toHaveBeenCalledExactlyOnceWith(request);
    expect(signHttpRequest).not.toHaveBeenCalled();
    forgetSigningAccount(name);
  });

  it('rejects when no credentials are registered', async () => {
    const name = nextAccount();
    await expect(signRequest(name, { id: 'x' })).rejects.toThrow(`No signing credentials for ${name}`);
  });

  it('reports timing and drops the arrival stamp', async () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    noteSignRequestReceived('sig-1');

    const { response, timing } = await signRequest(name, { id: 'sig-1' });

    expect(response).toEqual({ id: 'r1', headers: {} });
    expect(timing.portMs).toBe(0);
    expect(timing.workerMs).toBeTypeOf('number');
    expect(timing.signMs).toBeTypeOf('number');
    expect(signHttpRequest).toHaveBeenCalledWith({ id: 'sig-1' });
    expect(takeSignRequestReceivedAt('sig-1')).toBeUndefined();
  });

  it('omits timing when the request was never stamped', async () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    const { timing } = await signRequest(name, { id: 'unstamped' });
    expect(timing.workerMs).toBeUndefined();
  });

  it('drops the arrival stamp even when signing throws', async () => {
    const name = nextAccount();
    registerSigningAccount(name, 'bybit', creds);
    signHttpRequest.mockRejectedValueOnce(new Error('nope'));
    noteSignRequestReceived('sig-2');

    await expect(signRequest(name, { id: 'sig-2' })).rejects.toThrow('nope');
    expect(takeSignRequestReceivedAt('sig-2')).toBeUndefined();
  });
});

describe('arrival stamps', () => {
  it('ignores a missing id on both ends', () => {
    noteSignRequestReceived(undefined);
    expect(takeSignRequestReceivedAt(undefined)).toBeUndefined();
  });

  it('evicts the oldest stamp past the cap so an unanswered request cannot leak', () => {
    for (let i = 0; i < 500; i++) noteSignRequestReceived(`cap-${i}`);
    expect(takeSignRequestReceivedAt('cap-0')).toBeTypeOf('number');

    // Refill the slot that read just freed, then overflow by one.
    noteSignRequestReceived('cap-0');
    noteSignRequestReceived('cap-overflow');

    expect(takeSignRequestReceivedAt('cap-1')).toBeUndefined();
    expect(takeSignRequestReceivedAt('cap-overflow')).toBeTypeOf('number');
  });
});
