import type { StoreData } from '@tealstreet/safe-cex/src/types';

import { EventEmitter } from 'node:events';
import { createExchange } from '@tealstreet/safe-cex/src';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { TokenRefusedError } from './accessTokens';
import { createCosignedClient, type CosignedClient } from './cosignedClient';
import { checkHyperliquidKey } from './hyperliquidKeyCheck';
import { createMockMarket } from './testMarket.fixture';

vi.mock('@tealstreet/safe-cex/src', () => ({ createExchange: vi.fn() }));
vi.mock('./hyperliquidKeyCheck', () => ({ checkHyperliquidKey: vi.fn() }));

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
    store: { invalidateOrdersReadProof: vi.fn(), loaded: {} } as Record<string, unknown>,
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
    setAccountDataSource: vi.fn<(source: () => number | undefined) => void>(),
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
const onRemovedAlgos = vi.fn();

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

/** The retry delay is random, and a dial left unopened for 10 s is given up: wait for the socket, not a fixed time. */
async function nextDial() {
  const dialed = FakeSocket.all.length;
  for (let waited = 0; FakeSocket.all.length === dialed && waited < 15_000; waited += 100)
    await vi.advanceTimersByTimeAsync(100);
  expect(FakeSocket.all.length).toBe(dialed + 1);
}
async function redial() {
  await nextDial();
  latest().open();
}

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
  onRemovedAlgos.mockClear();
  engine = fakeEngine();
  vi.mocked(createExchange)
    .mockReset()
    .mockResolvedValue(engine as never);
  vi.mocked(checkHyperliquidKey).mockReset().mockResolvedValue(undefined);
  client = createCosignedClient({
    url: 'wss://host/account',
    getToken: async () => 'token',
    onSignIssue,
    onRemovedAlgos,
  });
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
    expect(createExchange).toHaveBeenCalledExactlyOnceWith('bybit', {
      key: 'k',
      secret: SECRET,
      workerMirror: true,
      transport: expect.objectContaining({ restAdapter: expect.any(Function) }),
    });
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

  it('builds and sends nothing for a key Hyperliquid refuses, and lets the account be added again', async () => {
    await flush();
    latest().open();
    vi.mocked(checkHyperliquidKey).mockRejectedValueOnce(new Error('not approved'));
    await expect(add()).rejects.toThrow('not approved');
    expect(createExchange).not.toHaveBeenCalled();
    expect(latest().sent).toEqual([]);
    vi.mocked(checkHyperliquidKey).mockResolvedValueOnce('could not check');
    expect((await add()).keyUnchecked).toBe('could not check');
    expect((await flush(), latest().of('init'))).toHaveLength(1);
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

  it("passes on the numbers of a server-run order's partial fill beside the text", async () => {
    const account = await connected();
    const onWarning = vi.fn();
    account.exchange.on('warning', onWarning);
    const partialFill = { orderId: '1', symbol: 'BTC-PERP', side: 'sell', amount: 2, filled: 1 };
    for (const data of [['Only 1 of 2 was filled.', partialFill], ['Another warning.']])
      latest().receive('msg', { op: 'warning', accountName: 'Main', instanceId: instanceId(), data });
    expect(onWarning.mock.calls).toEqual([['Only 1 of 2 was filled.', partialFill], ['Another warning.']]);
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

describe('removing an account while an algo runs', () => {
  const chase = { symbol: 'BTCUSDT', side: 'buy' };
  const ask = (id: string, over: object = {}) =>
    latest().receive('sign-req', { id, type: 'http', accountName: 'Main', instanceId: removed, ...over });
  const stopped = (data: object, over: object = {}) =>
    latest().receive('msg', { op: 'account:stopped', accountName: 'Main', instanceId: removed, data, ...over });
  const signed = () =>
    latest()
      .of('sign-res')
      .map(({ id }) => id);
  let removed: string;

  async function remove(store: object = { activeChasers: [chase] }) {
    const account = await connected();
    Object.assign(engine.store, store);
    removed = instanceId();
    account.dispose();
  }

  it('signs only the marked cancels, then wipes the signer when the server is done', async () => {
    await remove();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main', signStop: true }]);
    expect(engine.dispose).not.toHaveBeenCalled();

    ask('order');
    ask('other-registration', { stopCancel: true, instanceId: 'other' });
    ask('proof', { stopCancel: true, type: 'join-proof' });
    ask('unknown-kind', { stopCancel: true, type: 'future-kind' });
    await flush();
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(engine.signJoinProof).not.toHaveBeenCalled();

    ask('cancel', { stopCancel: true });
    await flush();
    expect(engine.signHttpRequest).toHaveBeenCalledExactlyOnceWith({
      id: 'cancel',
      type: 'http',
      accountName: 'Main',
      instanceId: removed,
    });
    expect(signed().at(-1)).toBe('cancel');

    const open = [{ symbol: 'BTCUSDT', side: 'buy', orderId: 'o1' }];
    stopped({ outcome: 'stopped', open });
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith({
      accountName: 'Main',
      exchangeName: 'bybit',
      outcome: 'stopped',
      open,
    });
    ask('late', { stopCancel: true });
    await vi.advanceTimersByTimeAsync(20_000);
    expect(engine.signHttpRequest).toHaveBeenCalledOnce();
    expect(onRemovedAlgos).toHaveBeenCalledOnce();
  });

  it('wipes at once when another tab or device keeps the algos running', async () => {
    await remove();
    stopped({ outcome: 'held', open: [] });
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ outcome: 'held', open: [] }));
  });

  it.each([
    ['nothing runs', {}],
    ['a TWAP is only paused', { activeTWAPs: [{ ...chase, status: 'paused' }] }],
  ])('wipes at once and asks for nothing when %s', async (_, store) => {
    await remove(store);
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main' }]);
    expect(engine.dispose).toHaveBeenCalledOnce();
    ask('cancel', { stopCancel: true });
    await flush();
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(onRemovedAlgos).not.toHaveBeenCalled();
  });

  it('wipes after 10 s, and names what it saw running when no answer comes from an older server', async () => {
    await remove({
      activeChasers: [chase, chase],
      activeTWAPs: [{ symbol: 'ETHUSDT', side: 'sell', status: 'running' }],
    });
    await vi.advanceTimersByTimeAsync(9_999);
    expect(engine.dispose).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(engine.dispose).toHaveBeenCalledOnce();
    ask('cancel', { stopCancel: true });
    await flush();
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(onRemovedAlgos).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith({
      accountName: 'Main',
      exchangeName: 'bybit',
      outcome: 'unknown',
      open: [chase, { symbol: 'ETHUSDT', side: 'sell' }],
    });
  });

  it('ends unconfirmed when the connection drops, and the repeated removal opens no new window', async () => {
    const account = await connected();
    latest().receive('session', { resumeId: 'r1', resumeProof: 'p1' });
    engine.store.activeChasers = [chase];
    account.dispose();
    latest().close(1006);
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ outcome: 'unknown', open: [chase] }),
    );
    await redial();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main' }]);
  });

  it('warns at once for an account removed while disconnected', async () => {
    const account = await connected();
    engine.store.activeChasers = [chase];
    latest().close(1006);
    account.dispose();
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ outcome: 'unknown', open: [chase] }),
    );
  });

  it.each([
    ['chaser:start', chase],
    ['twap:start', { activeMarket: { symbol: 'BTCUSDT' }, side: 'buy', size: 1 }],
    ['twap:resume', 't1'],
  ])('keeps the signer for a %s the server does not list yet', async (op, data) => {
    const account = await connected();
    snapshot();
    engine.store.activeTWAPs = [{ ...chase, id: 't1', status: 'paused' }];
    engine.emitter.emit(op, data);
    account.dispose();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main', signStop: true }]);
    expect(engine.dispose).not.toHaveBeenCalled();
    latest().close(1006);
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ outcome: 'unknown', open: [chase] }),
    );
  });

  it('forgets a start that was never sent', async () => {
    const account = await connected();
    engine.emitter.on('error', () => undefined);
    engine.emitter.emit('chaser:start', chase);
    account.dispose();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main' }]);
    expect(onRemovedAlgos).not.toHaveBeenCalled();
  });

  it.each([
    ['keeps', 'no account frame has arrived since', 9_999, true],
    ['forgets', 'a later account frame does not list it', 10_000, false],
  ])('%s a start when %s', async (_, __, frameAt, kept) => {
    const account = await connected();
    snapshot();
    engine.emitter.emit('chaser:start', chase);
    await vi.advanceTimersByTimeAsync(frameAt);
    snapshot({ seq: 2 });
    await vi.advanceTimersByTimeAsync(5_000);
    account.dispose();
    expect(latest().of('dispose')).toEqual([{ accountName: 'Main', ...(kept ? { signStop: true } : {}) }]);
  });

  it.each([
    ['the server is done', () => stopped({ outcome: 'stopped', open: [] }), 'stopped'],
    ['the socket is lost', () => latest().close(1006), 'unknown'],
  ])('still reports and closes when the engine fails to shut down as %s', async (_, finish, outcome) => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    await connected();
    engine.store.activeChasers = [chase];
    engine.dispose.mockImplementationOnce(() => {
      throw new Error('engine bug');
    });
    removed = instanceId();
    const socket = latest();
    client.close();
    finish();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ outcome }));
    expect(socket.readyState).toBe(FakeSocket.CLOSED);
    expect(logged).toHaveBeenCalledOnce();
    ask('cancel', { stopCancel: true });
    await vi.advanceTimersByTimeAsync(20_000);
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(1);
  });

  it('still reports and closes when the engine fails to shut down while offline', async () => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    await connected();
    engine.store.activeChasers = [chase];
    latest().close(1006);
    engine.dispose.mockImplementationOnce(() => {
      throw new Error('engine bug');
    });
    client.close();
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ outcome: 'unknown', open: [chase] }),
    );
    expect(logged).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(FakeSocket.all.filter(({ readyState }) => readyState !== FakeSocket.CLOSED)).toEqual([]);
  });

  it('finishes the removal and the close when the host handler throws', async () => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    onRemovedAlgos.mockImplementationOnce(() => {
      throw new Error('host bug');
    });
    await connected();
    engine.store.activeChasers = [chase];
    removed = instanceId();
    client.close();
    stopped({ outcome: 'stopped', open: [] });
    expect(engine.dispose).toHaveBeenCalledOnce();
    expect(latest().readyState).toBe(FakeSocket.CLOSED);
    expect(logged).toHaveBeenCalledOnce();
  });

  it('never lets the stop touch the same account added again', async () => {
    await remove();
    const old = engine;
    engine = fakeEngine();
    vi.mocked(createExchange).mockResolvedValue(engine as never);
    await add();
    const again = latest().of('init')[1].instanceId as string;
    ask('cancel', { stopCancel: true });
    ask('order', { instanceId: again });
    await flush();
    expect(old.signHttpRequest).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ id: 'cancel' }));
    expect(engine.signHttpRequest).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ id: 'order' }));
    stopped({ outcome: 'stopped', open: [] });
    expect(old.dispose).toHaveBeenCalledOnce();
    expect(engine.dispose).not.toHaveBeenCalled();
    ask('order2', { instanceId: again });
    await flush();
    expect(engine.signHttpRequest).toHaveBeenCalledTimes(2);
  });

  it('keeps the socket of a closed client only until the algos have stopped', async () => {
    await connected();
    engine.store.activeChasers = [chase];
    removed = instanceId();
    client.close();
    expect(latest().readyState).toBe(FakeSocket.OPEN);
    ask('cancel', { stopCancel: true });
    await flush();
    expect(signed()).toEqual(['cancel']);
    stopped({ outcome: 'stopped', open: [] });
    expect(latest().readyState).toBe(FakeSocket.CLOSED);
    await expect(add()).rejects.toThrow('closed');
  });
});

describe('reconnecting', () => {
  const session = (n: number) => latest().receive('session', { resumeId: `r${n}`, resumeProof: `p${n}` });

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

    it('is stopped, and its re-added registration started, by the dial after one that timed out', async () => {
      const account = await connected();
      session(1);
      latest().close(1006);
      account.dispose();
      await add();
      await nextDial();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(latest().readyState).toBe(FakeSocket.CLOSED);
      await redial();
      expect(wire()).toEqual(['resume', 'dispose:Main', 'init:Main']);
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

describe('whether the account data is current', () => {
  const COMPLETE = { orders: true, positions: true, positionsComplete: true };
  const onCurrent = vi.fn();
  /** A frame, after which the store says this of itself. */
  const frame = (loaded: object, over: object = {}) => {
    engine.ingestSourceFrame.mockImplementationOnce(() => {
      engine.store.loaded = loaded;
      return true;
    });
    snapshot(over);
  };
  async function current() {
    await flush();
    latest().open();
    const account = await add({ onCurrent });
    frame(COMPLETE);
    expect(account.current).toBe(true);
    return account;
  }
  beforeEach(() => {
    onCurrent.mockReset();
  });

  it('turns stale at the drop, before the page hears of it, and stays so until the new snapshot', async () => {
    const account = await current();
    latest().close(1006);
    expect(account.current).toBe(false);
    await redial();
    await vi.advanceTimersByTimeAsync(5000);
    // The store still says its old rows are complete.
    expect(engine.store.loaded).toBe(COMPLETE);
    expect(account.current).toBe(false);
    frame(COMPLETE);
    expect(account.current).toBe(true);
    expect(onCurrent.mock.calls).toEqual([[true], [false], [true]]);
  });

  it.each([
    ['orders', { ...COMPLETE, orders: false }],
    ['positions', { orders: true, positions: false }],
    ['a complete list of positions', { orders: true, positions: true }],
    ['orders newer than a gap', { ...COMPLETE, ordersStale: true }],
  ])('waits for %s', async (_, loaded) => {
    const account = await current();
    latest().close(1006);
    await redial();
    frame(loaded);
    expect(account.current).toBe(false);
    frame(COMPLETE, { seq: 2, snapshot: false });
    expect(account.current).toBe(true);
  });

  it('turns stale when a frame is missed or refused, until the next snapshot', async () => {
    const account = await current();
    frame(COMPLETE, { seq: 3, snapshot: false });
    expect(account.current).toBe(false);
    engine.ingestSourceFrame.mockReset().mockReturnValue(true);
    frame(COMPLETE);
    expect(account.current).toBe(true);
    engine.ingestSourceFrame.mockReturnValueOnce(false);
    snapshot({ seq: 2, snapshot: false });
    expect(account.current).toBe(false);
    frame(COMPLETE, { seq: 3, snapshot: false });
    expect(account.current).toBe(false);
  });

  it('can be acted on at once, and survives a handler that throws', async () => {
    const problem = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    onCurrent.mockImplementation((now) => {
      if (now) engine.emitter.emit('callMethod', { requestId: 'q1' });
      else throw new Error('host');
    });
    const account = await current();
    expect(latest().of('msg')).toMatchObject([{ op: 'callMethod' }]);
    latest().close(1006);
    expect(problem).toHaveBeenCalledOnce();
    account.dispose();
    expect(account.current).toBe(false);
    // It was already false.
    expect(onCurrent).toHaveBeenCalledTimes(2);
  });

  it.each([
    ['dispose()', (account: { dispose(): void }) => account.dispose()],
    ['close()', () => client.close()],
  ])('says once that a removed account is no longer current, on %s', async (_, remove) => {
    const account = await current();
    const seen: boolean[] = [];
    onCurrent.mockImplementation(() => seen.push(account.current));
    remove(account);
    expect(seen).toEqual([false]);
    expect(onCurrent.mock.calls).toEqual([[true], [false]]);
    account.dispose();
    snapshot();
    latest().close(1006);
    expect(account.current).toBe(false);
    expect(onCurrent).toHaveBeenCalledTimes(2);
  });

  it('finishes the removal when the handler throws', async () => {
    const problem = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const account = await current();
    onCurrent.mockImplementation(() => {
      throw new Error('host');
    });
    account.dispose();
    expect(problem).toHaveBeenCalledOnce();
    expect(engine.dispose).toHaveBeenCalledOnce();
    await expect(add()).resolves.toBeDefined();
  });

  it('never calls a removed account current, even one removed while its frame is applied', async () => {
    await flush();
    latest().open();
    const account = await add({ onCurrent });
    engine.ingestSourceFrame.mockImplementationOnce(() => {
      engine.store.loaded = COMPLETE;
      account.dispose();
      return true;
    });
    snapshot();
    expect(account.current).toBe(false);
    expect(onCurrent).not.toHaveBeenCalled();
  });
});

describe('a page that did not run for a while', () => {
  const FRESH = { tickers: true, orders: true, positions: true };
  const fresh = (loaded: object = FRESH, over: object = {}) => {
    engine.ingestSourceFrame.mockImplementationOnce(() => {
      engine.store.loaded = loaded;
      return true;
    });
    snapshot(over);
  };
  /** What the exchange is told of its data: undefined while it is too old to price or size an order. */
  const data = () => engine.setAccountDataSource.mock.calls[0][0]();
  /** The wall clock moves on while no timer runs, as in a phone's sleep. */
  const sleep = (ms: number) => vi.setSystemTime(Date.now() + ms);
  const chase = () => engine.emitter.emit('chaser:start', { symbol: 'BTC-PERP' });
  async function running() {
    const account = await connected();
    fresh();
    return account;
  }

  it('replaces the silent connection at once, and trusts nothing old until the new snapshot', async () => {
    await running();
    const before = data();
    expect(before).toBeDefined();
    const old = latest();
    sleep(60_000);
    // An order can be the first thing to run, ahead of every timer.
    expect(data()).toBeUndefined();
    await flush();
    expect(old.readyState).toBe(FakeSocket.CLOSED);
    expect(latest()).not.toBe(old);
    latest().open();
    await flush();
    expect(data()).toBeUndefined();
    // A server that had let the account go sends what it has first, and the rest as it reads it.
    fresh({ ...FRESH, positions: false });
    expect(data()).toBeUndefined();
    fresh(FRESH, { seq: 2, snapshot: false });
    expect(data()).toBeDefined();
    // An order sized before the gap must not go out on the new data.
    expect(data()).not.toBe(before);
  });

  it('notices on its own timer, and refuses a chase as not sent', async () => {
    const account = await running();
    const onError = vi.fn();
    account.exchange.on('error', onError);
    const old = latest();
    sleep(60_000);
    chase();
    await flush();
    expect(old.of('msg')).toEqual([]);
    expect(onError).toHaveBeenCalledExactlyOnceWith(
      expect.stringContaining('nothing was sent'),
      expect.objectContaining({ outcome: 'notSent' }),
    );
    latest().open();
    fresh();
    const second = latest();
    sleep(60_000);
    await vi.advanceTimersByTimeAsync(5_001);
    expect(latest()).not.toBe(second);
  });

  it('counts a socket the browser closed without saying so yet as lost', async () => {
    const onCurrent = vi.fn();
    await flush();
    latest().open();
    const account = await add({ onCurrent });
    fresh({ ...FRESH, positionsComplete: true });
    expect(account.current).toBe(true);
    latest().readyState = FakeSocket.CLOSED;
    sleep(60_000);
    await vi.advanceTimersByTimeAsync(5_001);
    expect(account.current).toBe(false);
    expect(onCurrent.mock.calls).toEqual([[true], [false]]);
    latest().open();
    expect(latest().of('init')).toHaveLength(1);
  });

  it('drops what the old connection still delivers after the wake', async () => {
    await running();
    const old = latest();
    engine.ingestSourceFrame.mockClear();
    sleep(60_000);
    old.receive('msg', { op: 'frame', accountName: 'Main', seq: 2, snapshot: false, data: frameData });
    expect(engine.ingestSourceFrame).not.toHaveBeenCalled();
    expect(old.readyState).toBe(FakeSocket.CLOSED);
  });

  it('reacts to the page becoming visible, and stops listening once closed', async () => {
    const page = Object.assign(new EventTarget(), { visibilityState: 'visible' });
    vi.stubGlobal('document', page);
    client.close();
    client = createCosignedClient({ url: 'wss://host/account', getToken: async () => 'token' });
    await running();
    const old = latest();
    page.dispatchEvent(new Event('visibilitychange'));
    expect(old.readyState).toBe(FakeSocket.OPEN);
    sleep(60_000);
    page.dispatchEvent(new Event('visibilitychange'));
    expect(old.readyState).toBe(FakeSocket.CLOSED);
    client.close();
    await flush();
    const dialed = FakeSocket.all.length;
    sleep(60_000);
    page.dispatchEvent(new Event('visibilitychange'));
    await vi.advanceTimersByTimeAsync(20_000);
    expect(FakeSocket.all).toHaveLength(dialed);
  });

  it('replaces the order connection of a Flowstack session too', async () => {
    client.close();
    FakeSocket.all = [];
    const claims = { iss: 'https://api.flowstack.build', exp: Date.now() / 1000 + 7200 };
    const token = `h.${btoa(JSON.stringify(claims))}.s`;
    client = createCosignedClient({ url: 'wss://host/account', getToken: async () => token });
    await flush();
    latest().open();
    await vi.advanceTimersByTimeAsync(100);
    const asleep = [...FakeSocket.all];
    expect(asleep).toHaveLength(2);
    asleep[1].open();
    sleep(60_000);
    // A message, so that no other timer has run yet.
    asleep[0].receive('echo', { id: 1 });
    expect(asleep.map(({ readyState }) => readyState)).toEqual([FakeSocket.CLOSED, FakeSocket.CLOSED]);
  });

  it('does nothing after a pause under 10 s', async () => {
    await running();
    const socket = latest();
    const before = data();
    sleep(9_000);
    expect(data()).toBe(before);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(latest()).toBe(socket);
    expect(socket.readyState).toBe(FakeSocket.OPEN);
  });

  it('is not fooled by late timers while the server is heard', async () => {
    await running();
    const socket = latest();
    // A browser may run a hidden page's timers once a minute, and still deliver its messages.
    for (let n = 0; n < 10; n++) {
      sleep(6_000);
      socket.receive('echo', { id: n });
    }
    await vi.advanceTimersByTimeAsync(5_000);
    expect(latest()).toBe(socket);
  });

  it('does no harm when the clock is set', async () => {
    await running();
    const socket = latest();
    sleep(-3_600_000);
    expect(data()).toBeDefined();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(latest()).toBe(socket);
    // The clock no longer hides the silence either.
    await vi.advanceTimersByTimeAsync(30_001);
    expect(latest()).not.toBe(socket);
    latest().open();
    fresh();
    const dialed = FakeSocket.all.length;
    sleep(3_600_000);
    await vi.advanceTimersByTimeAsync(5_001);
    expect(FakeSocket.all).toHaveLength(dialed + 1);
    latest().open();
    fresh();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(FakeSocket.all).toHaveLength(dialed + 1);
    expect(data()).toBeDefined();
  });

  it('dials again without a false alarm when it slept while connecting', async () => {
    client.close();
    const onConnection = vi.fn();
    client = createCosignedClient({ url: 'wss://host/account', getToken: async () => 'token', onConnection });
    await flush();
    const dialing = latest();
    sleep(60_000);
    await vi.advanceTimersByTimeAsync(5_001);
    expect(latest()).not.toBe(dialing);
    expect(onConnection).not.toHaveBeenCalled();
    latest().open();
    expect(onConnection.mock.calls).toEqual([[true]]);
  });
});

describe('a connection that cannot open', () => {
  const onConnection = vi.fn();
  const getToken = vi.fn<() => Promise<string>>();
  const jwt = (exp: number, n = 0) => `h.${btoa(JSON.stringify({ exp, n }))}.s`;
  const expired = (n = 0) => jwt(Date.now() / 1000 - 60, n);
  const problems = () => onConnection.mock.calls.map(([up, problem]) => (up ? 'connected' : problem?.reason));

  beforeEach(() => {
    client.close();
    FakeSocket.all = [];
    onConnection.mockClear();
    getToken.mockReset().mockResolvedValue('token');
    client = createCosignedClient({ url: 'wss://host/account', getToken, onConnection });
  });

  it('keeps asking for a token while getToken fails, and says why once', async () => {
    getToken.mockRejectedValue(new Error('HTTP 503'));
    const account = await add();
    const settled = vi.fn();
    account.ready.then(settled, settled);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(getToken.mock.calls.length).toBeGreaterThan(3);
    expect(onConnection).toHaveBeenCalledExactlyOnceWith(false, {
      reason: 'unavailable',
      message: 'Could not get an access token: HTTP 503',
    });
    expect(settled).not.toHaveBeenCalled();
    expect(FakeSocket.all).toEqual([]);

    getToken.mockResolvedValue('token');
    await redial();
    snapshot();
    await account.ready;
    expect(problems()).toEqual(['unavailable', 'connected']);
  });

  it('treats a missing token as a failure, never as a public connection', async () => {
    getToken.mockResolvedValue('');
    await vi.advanceTimersByTimeAsync(10_000);
    expect(FakeSocket.all).toEqual([]);
    expect(problems()).toEqual(['unavailable']);
  });

  it('keeps retrying a server it cannot reach, with the same token', async () => {
    const account = await add();
    const settled = vi.fn();
    account.ready.then(settled, settled);
    await flush();
    latest().close(1006);
    await nextDial();
    latest().close(1006);
    await nextDial();
    expect(problems()).toEqual(['unavailable']);
    expect(settled).not.toHaveBeenCalled();
  });

  it.each([
    [
      'closes the new connection for its token',
      'token',
      () => {
        latest().open();
        latest().close(1008);
      },
    ],
    ['turns down a token past its own expiry', expired(), () => latest().close(1006)],
  ])('rejects `ready` when the server %s, and never sends that token again', async (_, token, refuse) => {
    getToken.mockResolvedValue(token);
    const account = await add();
    await flush();
    refuse();
    await expect(account.ready).rejects.toBeInstanceOf(TokenRefusedError);
    expect(problems().at(-1)).toBe('tokenRefused');
    const calls = onConnection.mock.calls.length;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeSocket.all).toHaveLength(1);
    expect(onConnection).toHaveBeenCalledTimes(calls);
    await expect((await add({ accountName: 'Late' })).ready).rejects.toBeInstanceOf(TokenRefusedError);

    // Another token brings both accounts up on the same client.
    getToken.mockResolvedValue('renewed');
    await redial();
    expect(new URL(latest().url).searchParams.get('proxyToken')).toBe('renewed');
    expect(latest().of('init')).toHaveLength(2);
    expect(problems().at(-1)).toBe('connected');
  });

  it('rejects `ready` when every new token is refused too', async () => {
    let n = 0;
    getToken.mockImplementation(async () => expired(++n));
    const account = await add();
    await flush();
    latest().close(1006);
    await expect(account.ready).rejects.toThrow('refused the access token');
    await nextDial();
    latest().close(1006);
    expect(problems()).toEqual(['tokenRefused']);
  });

  it('lets getToken say that no token will come', async () => {
    getToken.mockRejectedValue(new TokenRefusedError('Signed out'));
    const account = await add();
    await flush();
    await expect(account.ready).rejects.toThrow('Signed out');
    expect(onConnection).toHaveBeenCalledExactlyOnceWith(false, { reason: 'tokenRefused', message: 'Signed out' });
  });

  it('keeps a ready account through a drop, a refused token and the reconnect', async () => {
    const account = await add();
    await redialNow();
    snapshot();
    await account.ready;
    const first = instanceId();
    // The token ran out on a working connection: not an error until no other one comes.
    latest().close(1008);
    expect(problems()).toEqual(['connected', undefined]);
    await vi.advanceTimersByTimeAsync(15_000);
    expect(problems()).toEqual(['connected', undefined, 'tokenRefused']);
    expect(FakeSocket.all).toHaveLength(1);
    await expect(account.ready).resolves.toBeUndefined();
    expect(engine.dispose).not.toHaveBeenCalled();

    getToken.mockResolvedValue('renewed');
    await redial();
    expect(instanceId()).toBe(first);
    expect(createExchange).toHaveBeenCalledOnce();
  });

  async function redialNow() {
    await flush();
    latest().open();
  }
});
