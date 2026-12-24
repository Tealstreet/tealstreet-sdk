import type { StoreData } from '@tealstreet/safe-cex/src/types';

import { EventEmitter } from 'node:events';
import { createExchange } from '@tealstreet/safe-cex/src';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createCosignedClient, type CosignedClient } from './cosignedClient';
import { createMockMarket } from './testMarket.fixture';

vi.mock('@tealstreet/safe-cex/src', () => ({ createExchange: vi.fn() }));

const SECRET = 'SECRET-CANARY';

class FakeSocket extends EventTarget {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static all: FakeSocket[] = [];
  readyState = 0;
  bufferedAmount = 0;
  sent: Array<{ t: string; d: any }> = [];
  constructor(readonly url: string) {
    super();
    FakeSocket.all.push(this);
  }
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  open() {
    this.readyState = 1;
    this.dispatchEvent(new Event('open'));
  }
  close(code = 1000) {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.dispatchEvent(Object.assign(new Event('close'), { code, reason: '', wasClean: true }));
  }
  receive(t: string, d: unknown) {
    this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify({ t, d }) }));
  }
  of(t: string) {
    return this.sent.filter((message) => message.t === t).map((message) => message.d);
  }
}

function fakeEngine() {
  const emitter = new EventEmitter();
  return {
    emitter,
    on: emitter.on.bind(emitter),
    off: emitter.off.bind(emitter),
    store: { invalidateOrdersReadProof: vi.fn() },
    isFrameFed: true,
    frameFedReady: Promise.resolve(true),
    ingestSourceFrame: vi.fn(() => true),
    signHttpRequest: vi.fn(async ({ id }: { id: string }) => ({ id, headers: { sign: 'ok' } })),
    signWsAuth: vi.fn(async ({ id }: { id: string }) => ({ id, signature: 'ok' })),
    signJoinProof: vi.fn(async (json: string) => ({
      id: JSON.parse(json).id,
      joinProof: { version: 1, signature: 'ZmFrZQ==' },
    })),
    start: vi.fn(),
    dispose: vi.fn(),
  };
}

const flush = () => vi.advanceTimersByTimeAsync(0);
const latest = () => FakeSocket.all.at(-1)!;
const frameData = btoa(
  String.fromCharCode(...new Uint8Array(consumerFrame({ markets: [createMockMarket()] } as Partial<StoreData>))),
);

let client: CosignedClient;
let engine: ReturnType<typeof fakeEngine>;
const onSignIssue = vi.fn();

const add = (over: object = {}) =>
  client.addAccount({
    accountName: 'Main',
    exchangeName: 'bybit',
    options: { key: 'k', secret: SECRET } as never,
    ...over,
  });
const instanceId = () => latest().of('init')[0].instanceId as string;
const snapshot = (over: object = {}) =>
  latest().receive('msg', { op: 'frame', accountName: 'Main', seq: 1, snapshot: true, data: frameData, ...over });

async function connected() {
  await flush();
  latest().open();
  const account = await add();
  return account;
}

beforeEach(async () => {
  vi.useFakeTimers();
  vi.stubGlobal('WebSocket', FakeSocket);
  vi.spyOn(console, 'info').mockImplementation(() => undefined);
  FakeSocket.all = [];
  onSignIssue.mockClear();
  engine = fakeEngine();
  vi.mocked(createExchange)
    .mockReset()
    .mockResolvedValue(engine as never);
  client = createCosignedClient({ url: 'wss://host/account', getToken: async () => 'token', onSignIssue });
});
afterEach(() => {
  client.close();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe('attaching an account', () => {
  it('builds an engine the server feeds, and sends the key but never the secret', async () => {
    const account = await connected();
    expect(createExchange).toHaveBeenCalledExactlyOnceWith('bybit', { key: 'k', secret: SECRET, workerMirror: true });
    expect(engine.start).not.toHaveBeenCalled();
    expect(new URL(latest().url).search).toBe('?proxyToken=token&resumable=1');
    expect(latest().of('init')).toMatchObject([{ accountName: 'Main', exchangeName: 'bybit', key: 'k' }]);

    const ready = vi.fn();
    void account.ready.then(ready);
    await flush();
    expect(ready).not.toHaveBeenCalled();
    snapshot();
    await flush();
    expect(ready).toHaveBeenCalledOnce();
    expect(engine.ingestSourceFrame).toHaveBeenCalledExactlyOnceWith(expect.any(ArrayBuffer), true);
    account.dispose();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main' }]);
    expect(JSON.stringify(latest().sent)).not.toContain(SECRET);
  });

  it('sends the Hyperliquid agent address it derives, never one it is given, and never the secret', async () => {
    await flush();
    latest().open();
    const secret = `${'0'.repeat(63)}1`;
    const applicationId = `0x${'2'.repeat(40)}`;
    const options = { key: `0x${'1'.repeat(40)}`, secret, applicationId, hyperliquidSignerAddress: 'stale' };
    await add({ exchangeName: 'hyperliquid', options });
    expect(latest().of('init')).toMatchObject([
      { key: options.key, applicationId, hyperliquidSignerAddress: '0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf' },
    ]);
    expect(JSON.stringify(latest().sent)).not.toContain(secret);
  });

  it.each([
    ['a venue that cannot sign COSIGNED', { exchangeName: 'paradex' }],
    ['a Hyperliquid account with no trading wallet', { exchangeName: 'hyperliquid' }],
    ['a DELEGATED account', { options: { key: 'k', secret: SECRET, signingMode: 'delegated' } }],
    ['an account without its secret', { options: { key: 'k' } }],
  ])('refuses %s before building or sending anything', async (_, over) => {
    await flush();
    latest().open();
    await expect(add(over)).rejects.toThrow();
    expect(createExchange).not.toHaveBeenCalled();
    expect(latest().sent).toEqual([]);
  });

  it('never asks the server to run an account this page cannot sign for', async () => {
    engine.frameFedReady = Promise.resolve(false);
    await expect(connected()).rejects.toThrow('could not start its signer');
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(latest().of('init')).toEqual([]);
  });

  it('rejects `ready` when the server refuses the account', async () => {
    const account = await connected();
    const onError = vi.fn();
    account.exchange.on('error', onError);
    latest().receive('msg', {
      op: 'error',
      accountName: 'Main',
      instanceId: instanceId(),
      data: ['API key refused', { initRefused: true }],
    });
    await expect(account.ready).rejects.toThrow('API key refused');
    expect(onError).toHaveBeenCalledExactlyOnceWith('API key refused', { initRefused: true });
  });

  describe('when this page could not answer the join', () => {
    const generic = 'Could not verify your key; account not attached';
    const clock = "Your computer's clock is about 3 minutes behind, so this account could not connect.";
    const refuseJoin = async (error: Error) => {
      engine.on('error', () => undefined);
      engine.signJoinProof.mockRejectedValue(error);
      latest().receive('sign-req', {
        id: 'r1',
        type: 'join-proof',
        accountName: 'Main',
        exchangeName: 'bybit',
        instanceId: instanceId(),
        joinProof: { version: 1, statement: {} },
      });
      await flush();
      expect(latest().of('sign-res')).toEqual([{ id: 'r1', error: 'Join proof refused' }]);
    };
    const serverRefuses = (options: object) =>
      latest().receive('msg', {
        op: 'error',
        accountName: 'Main',
        instanceId: instanceId(),
        data: [generic, { initRefused: true, ...options }],
      });

    it.each(['DEVICE_CLOCK', 'SIGNING_KEY_UNREADABLE'])('shows its own reason for %s', async (causeCode) => {
      const account = await connected();
      const onError = vi.fn();
      account.exchange.on('error', onError);
      await refuseJoin(Object.assign(new Error(clock), { causeCode }));
      serverRefuses({ kind: 'unverified' });
      await expect(account.ready).rejects.toThrow(clock);
      expect(onError).toHaveBeenCalledExactlyOnceWith(clock, { initRefused: true, kind: 'unverified' });
    });

    it('keeps the server text for any other failure, whose text is never shown', async () => {
      const account = await connected();
      await refuseJoin(new Error(SECRET));
      serverRefuses({ kind: 'unverified' });
      await expect(account.ready).rejects.toThrow(generic);
    });

    it('keeps the server text for a refusal that is not about the key', async () => {
      const account = await connected();
      await refuseJoin(Object.assign(new Error(clock), { causeCode: 'DEVICE_CLOCK' }));
      serverRefuses({ kind: 'admission' });
      await expect(account.ready).rejects.toThrow(generic);
    });

    it('forgets the reason once the account is asked for again', async () => {
      const account = await connected();
      await refuseJoin(Object.assign(new Error(clock), { causeCode: 'DEVICE_CLOCK' }));
      latest().close();
      await vi.advanceTimersByTimeAsync(20_000);
      latest().open();
      serverRefuses({ kind: 'unverified' });
      await expect(account.ready).rejects.toThrow(generic);
    });
  });

  it('allows one client per page, and a new one after close', () => {
    const options = { url: 'wss://host/account', getToken: () => 'token' };
    expect(() => createCosignedClient(options)).toThrow('already has a COSIGNED client');
    client.close();
    client = createCosignedClient(options);
  });
});

describe('answering the server', () => {
  const ask = (type: string, over: object = {}) =>
    latest().receive('sign-req', { id: 'r1', type, accountName: 'Main', instanceId: instanceId(), ...over });

  it('signs http and ws-auth requests with the same engine that sends manual orders', async () => {
    await connected();
    ask('http');
    ask('ws-auth', { id: 'r2' });
    await flush();
    expect(latest().of('sign-res')).toEqual([
      { id: 'r1', headers: { sign: 'ok' } },
      { id: 'r2', signature: 'ok' },
    ]);
    expect(createExchange).toHaveBeenCalledOnce();
  });

  it('proves ownership of the key for an admission', async () => {
    await connected();
    ask('join-proof', { exchangeName: 'bybit', joinProof: { version: 1, statement: {} } });
    await flush();
    expect(latest().of('sign-res')).toEqual([{ id: 'r1', joinProof: { version: 1, signature: 'ZmFrZQ==' } }]);
  });

  it('refuses a kind of request it does not know, and says so to the page', async () => {
    await connected();
    ask('future-kind');
    await flush();
    expect(latest().of('sign-res')).toMatchObject([{ id: 'r1', reason: 'unsupported_type' }]);
    expect(onSignIssue).toHaveBeenCalledExactlyOnceWith({
      reason: 'unsupported_type',
      accountName: 'Main',
      exchangeName: 'bybit',
      kind: 'future-kind',
    });
  });

  it('refuses a request that names no account at once, and says so to the page once', async () => {
    await connected();
    await add({ accountName: 'Other' });
    ask('http', { accountName: undefined, instanceId: undefined });
    await flush();
    expect(latest().of('sign-res')).toMatchObject([{ id: 'r1', reason: 'no_account' }]);
    expect(onSignIssue).toHaveBeenCalledExactlyOnceWith({ reason: 'no_account', kind: 'http' });
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
  });

  it('ignores frames for an earlier registration', async () => {
    await connected();
    latest().receive('msg', {
      op: 'frame',
      accountName: 'Main',
      instanceId: 'old',
      seq: 1,
      snapshot: true,
      data: frameData,
    });
    expect(engine.ingestSourceFrame).not.toHaveBeenCalled();
  });
});

describe('reconnecting', () => {
  const session = (n: number) => latest().receive('session', { resumeId: `r${n}`, resumeProof: `p${n}` });
  const redial = async () => {
    await vi.advanceTimersByTimeAsync(11_000);
    expect(FakeSocket.all.length).toBeGreaterThan(1);
    latest().open();
  };

  it('resumes its parked session: proof first, then the same registration', async () => {
    await connected();
    session(1);
    const first = instanceId();
    latest().close(1006);
    await redial();
    expect(new URL(latest().url).searchParams.get('resume')).toBe('r1');
    expect(latest().sent.map(({ t }) => t)).toEqual(['resume', 'init']);
    expect(latest().of('resume')).toEqual([{ resumeProof: 'p1' }]);
    expect(instanceId()).toBe(first);
    expect(createExchange).toHaveBeenCalledOnce();
  });

  describe('an account removed while disconnected', () => {
    const wire = () => latest().sent.map(({ t, d }) => (d.accountName ? `${t}:${d.accountName}` : t));

    it('is stopped on the server first thing after the reconnect, even when it was the last one', async () => {
      const account = await connected();
      session(1);
      latest().close(1006);
      account.dispose();
      await redial();
      expect(wire()).toEqual(['resume', 'dispose:Main']);
    });

    it('goes alone when others stay', async () => {
      const account = await connected();
      await add({ accountName: 'Other' });
      session(1);
      latest().close(1006);
      account.dispose();
      await redial();
      expect(wire()).toEqual(['resume', 'dispose:Main', 'init:Other']);
    });

    it('is stopped before its re-added registration starts, and only once', async () => {
      const account = await connected();
      session(1);
      const removed = instanceId();
      latest().close(1006);
      account.dispose();
      const again = await add();
      await redial();
      expect(wire()).toEqual(['resume', 'dispose:Main', 'init:Main']);
      expect(instanceId()).not.toBe(removed);

      // Its first snapshot shows the server has moved on: a later blip must not stop it.
      session(2);
      snapshot({ instanceId: instanceId() });
      await again.ready;
      latest().close(1006);
      await redial();
      expect(wire()).toEqual(['resume', 'init:Main']);
    });

    it('stays removed until a ping sent after it is answered', async () => {
      const account = await connected();
      session(1);
      await vi.advanceTimersByTimeAsync(5_000);
      account.dispose();
      latest().receive('pong', { accounts: ['Main'] });
      latest().close(1006);
      await redial();
      expect(wire()).toEqual(['resume', 'dispose:Main']);
      session(2);
      await vi.advanceTimersByTimeAsync(5_000);
      latest().receive('pong', { accounts: [] });
      latest().close(1006);
      await redial();
      expect(wire()).toEqual(['resume']);
    });

    it('is not asked for again when its session was released', async () => {
      const account = await connected();
      session(1);
      latest().close(4100);
      account.dispose();
      await redial();
      expect(wire()).toEqual([]);
    });

    it('never passes what is left of it to its re-added registration', async () => {
      const account = await connected();
      session(1);
      latest().close(1006);
      account.dispose();
      const again = await add();
      const onError = vi.fn();
      again.exchange.on('error', onError);
      await redial();
      const refused = ['Account is not admitted on this connection', { sessionRefused: true, reason: 'not-admitted' }];
      // The resumed session answers for the old registration until it reads the dispose.
      snapshot();
      latest().receive('msg', { op: 'error', accountName: 'Main', data: refused });
      expect(engine.ingestSourceFrame).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
      snapshot({ instanceId: instanceId() });
      latest().receive('msg', { op: 'error', accountName: 'Main', data: ['later'] });
      expect(engine.ingestSourceFrame).toHaveBeenCalledOnce();
      expect(onError).toHaveBeenCalledExactlyOnceWith('later');
    });
  });

  it('answers only stamped sign requests while a removal is owed', async () => {
    const account = await connected();
    session(1);
    latest().close(1006);
    account.dispose();
    await add();
    await redial();
    const ask = (id: string, over: object = {}) =>
      latest().receive('sign-req', { id, type: 'http', accountName: 'Main', ...over });
    ask('old');
    await flush();
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(latest().of('sign-res')).toMatchObject([{ id: 'old', reason: 'no_account' }]);
    ask('new', { instanceId: instanceId() });
    await flush();
    expect(latest().of('sign-res')).toMatchObject([{ id: 'old' }, { id: 'new', headers: { sign: 'ok' } }]);
  });

  it('starts a new session after a draining close', async () => {
    await connected();
    session(1);
    latest().close(4100);
    await redial();
    expect(new URL(latest().url).searchParams.has('resume')).toBe(false);
    expect(latest().sent.map(({ t }) => t)).toEqual(['init']);
  });

  it('never answers on a new connection what was asked on the old one', async () => {
    let finish!: (value: unknown) => void;
    engine.signHttpRequest.mockImplementation(() => new Promise((resolve) => (finish = resolve as never)));
    await connected();
    latest().receive('sign-req', { id: 'r1', type: 'http', accountName: 'Main', instanceId: instanceId() });
    await flush();
    latest().close(1006);
    await redial();
    finish({ id: 'r1' });
    await flush();
    expect(latest().of('sign-res')).toEqual([]);
  });

  it('settles a server command as not sent while detached, and never sends it later', async () => {
    const account = await connected();
    snapshot();
    const done = vi.fn();
    account.exchange.on('callMethod:done', done);
    account.exchange.emitter.emit('callMethod', { requestId: 'q1' });
    expect(latest().of('msg')).toMatchObject([{ op: 'callMethod', data: { requestId: 'q1' }, accountName: 'Main' }]);

    latest().close(1006);
    account.exchange.emitter.emit('callMethod', { requestId: 'q2' });
    await flush();
    expect(done).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        requestId: 'q2',
        success: false,
        result: expect.objectContaining({ outcome: 'notSent' }),
      }),
    );
    await redial();
    snapshot();
    expect(latest().of('msg')).toEqual([]);
  });

  it('re-sends an init the server lost, and redials a silent socket', async () => {
    await connected();
    await vi.advanceTimersByTimeAsync(20_000);
    latest().receive('pong', { accounts: [] });
    expect(latest().of('init')).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(11_000);
    latest().receive('pong', { accounts: [] });
    expect(latest().of('init')).toHaveLength(2);
    expect(latest().of('ping').at(-1)).toEqual({ accounts: ['Main'] });
    const quiet = latest();
    await vi.advanceTimersByTimeAsync(45_000);
    expect(latest()).not.toBe(quiet);
  });

  it('keeps a socket whose only traffic is echoes', async () => {
    await connected();
    const busy = latest();
    for (let elapsed = 0; elapsed < 60_000; elapsed += 5_000) {
      await vi.advanceTimersByTimeAsync(5_000);
      busy.receive('echo', { id: elapsed });
    }
    expect(latest()).toBe(busy);
    expect(busy.of('echo-res')).toHaveLength(12);
  });
});
