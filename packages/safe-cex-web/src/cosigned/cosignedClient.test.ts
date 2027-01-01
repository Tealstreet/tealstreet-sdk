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
    // The first was sent and lost its answer; the second never left the page.
    expect(done.mock.calls.map(([reply]) => reply)).toMatchObject([
      { requestId: 'q1', success: false, result: { code: 'CONNECTION_LOST' } },
      { requestId: 'q2', success: false, result: { outcome: 'notSent' } },
    ]);
    await redial();
    snapshot();
    expect(latest().of('msg')).toEqual([]);
  });

  describe('a call the server never answers', () => {
    const failed = vi.fn();
    const call = async (method: string, op = 'callMethod') => {
      const { exchange } = await connected();
      snapshot();
      failed.mockClear();
      exchange.on(`${op}:done`, failed);
      exchange.emitter.emit(op, { requestId: 'q1', method, args: [] });
      expect(latest().of('msg')).toHaveLength(1);
    };
    const failure = () => failed.mock.calls[0]?.[0];

    it('fails once its connection goes silent, and never reads as an order that was not found', async () => {
      const onConnection = vi.fn();
      client.close();
      FakeSocket.all = [];
      client = createCosignedClient({ url: 'wss://host/account', getToken: async () => 'token', onConnection });
      await call('findOrderByClientOrderId');
      await vi.advanceTimersByTimeAsync(20_000);
      expect(failed).not.toHaveBeenCalled();
      expect(onConnection.mock.calls).toEqual([[true]]);
      await vi.advanceTimersByTimeAsync(10_000);
      expect(onConnection.mock.calls[1]).toEqual([false]);
      expect(failed).toHaveBeenCalledOnce();
      expect(failure()).toMatchObject({ requestId: 'q1', success: false, result: { code: 'CONNECTION_LOST' } });
      expect(failure().result.message).toContain('does not mean that the order was not found');
      expect(failure().result).not.toHaveProperty('outcome');
      await redial();
      snapshot();
      expect(latest().of('msg')).toEqual([]);
      expect(failed).toHaveBeenCalledOnce();
    });

    it.each([
      ['a read', 'fetchHistoricalOrders', undefined],
      ['one that changes something', 'cancelOrders', 'unknown'],
      ['one whose answer follows the account', 'stopAccountAlgos', 'unknown'],
    ])('fails when the connection drops: %s', async (_, method, outcome) => {
      await call(method);
      latest().close(1006);
      expect(failure()).toMatchObject({ success: false, result: { command: method, code: 'CONNECTION_LOST' } });
      expect(failure().result.outcome).toBe(outcome);
      await redial();
      expect(latest().of('msg')).toEqual([]);
    });

    it('fails a position refresh in its own form', async () => {
      await call('', 'updatePositions');
      latest().close(1006);
      expect(failure()).toEqual({ requestId: 'q1', success: false, reason: expect.stringContaining('got no answer') });
    });

    it.each([
      ['findOrderByClientOrderId', 1],
      // Reading a long history may take that long.
      ['fetchHistoricalFills', 0],
    ])('on a connection that works, %s has failed %i times after 35 s', async (method, times) => {
      await call(method);
      for (let gone = 0; gone < 35_000; gone += 5_000) {
        expect(failed).toHaveBeenCalledTimes(gone <= 25_000 ? 0 : times);
        await vi.advanceTimersByTimeAsync(5_000);
        latest().receive('echo', { id: gone });
      }
      expect(failed).toHaveBeenCalledTimes(times);
      if (times) expect(failure().result.code).toBe('COMMAND_TIMEOUT');
    });

    it('still gives a lookup the answer that arrives just after its limit', async () => {
      await connected();
      // The limit then falls between two of the client's own checks.
      await vi.advanceTimersByTimeAsync(2_000);
      snapshot();
      const { emitter } = engine;
      failed.mockClear();
      emitter.on('callMethod:done', failed);
      emitter.emit('callMethod', { requestId: 'q1', method: 'findOrderByClientOrderId', args: [] });
      await vi.advanceTimersByTimeAsync(20_000);
      latest().receive('echo', { id: 1 });
      await vi.advanceTimersByTimeAsync(10_500);
      expect(failed).not.toHaveBeenCalled();
      const { instanceId } = latest().of('init')[0];
      const data = { requestId: 'q1', success: true, result: { found: false } };
      latest().receive('msg', { op: 'callMethod:done', accountName: 'Main', instanceId, data });
      expect(failed).toHaveBeenCalledExactlyOnceWith(data);
    });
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

describe('an access token about to run out', () => {
  const LIFE_MS = 400_000;
  const LEAD_MS = 120_000;
  const LOADED = { tickers: true, orders: true, ordersStale: false, positions: true, positionsComplete: true };
  const onConnection = vi.fn();
  const onCurrent = vi.fn();
  const getToken = vi.fn<() => Promise<string>>();
  const jwt = (lifeMs: number) => `h.${btoa(JSON.stringify({ exp: (Date.now() + lifeMs) / 1000 }))}.s`;
  const tokenOf = (socket: FakeSocket) => new URL(socket.url).searchParams.get('proxyToken');
  const kinds = (socket: FakeSocket) => socket.sent.map(({ t }) => t);
  const chase = () => engine.emitter.emit('chaser:start', { symbol: 'BTC-PERP', side: 'buy' });
  const frame = (socket: FakeSocket, over: object = {}) =>
    socket.receive('msg', { op: 'frame', accountName: 'Main', seq: 1, snapshot: true, data: frameData, ...over });
  const pong = (socket: FakeSocket) => socket.receive('pong', { accounts: ['Main'] });
  /** Time in which `socket` is heard and answers every ping, as a live server's does. */
  async function pass(ms: number, socket: FakeSocket) {
    for (let gone = 0; gone < ms; gone += 1_000) {
      const pings = socket.of('ping').length;
      await vi.advanceTimersByTimeAsync(1_000);
      if (socket.readyState !== FakeSocket.OPEN) continue;
      socket.receive('echo', { id: gone });
      for (let n = pings; n < socket.of('ping').length; n++) pong(socket);
    }
  }
  let old: FakeSocket;
  let current: Awaited<ReturnType<typeof add>>;

  beforeEach(async () => {
    client.close();
    FakeSocket.all = [];
    onConnection.mockClear();
    onCurrent.mockClear();
    getToken.mockReset().mockResolvedValue(jwt(LIFE_MS));
    client = createCosignedClient({ url: 'wss://host/account', getToken, onConnection, onSignIssue, onRemovedAlgos });
    await flush();
    old = latest();
    old.open();
    current = await add({ onCurrent });
    old.receive('session', { resumeId: 'r1', resumeProof: 'p1' });
    engine.store.loaded = LOADED;
    frame(old);
    expect(current.current).toBe(true);
    await pass(LIFE_MS - LEAD_MS - 5_000, old);
    expect(getToken).toHaveBeenCalledOnce();
  });
  /** Until the new connection is open, and the old one still in use. */
  async function dialed() {
    getToken.mockResolvedValue(jwt(LIFE_MS * 2));
    await pass(10_000, old);
    expect(FakeSocket.all).toHaveLength(2);
    latest().open();
    return latest();
  }
  /** Until the server has been asked to move the accounts. */
  async function asked() {
    const fresh = await dialed();
    await pass(3_000, old);
    expect(kinds(fresh)).toEqual(['resume', 'init']);
    return fresh;
  }
  const unbroken = () => {
    expect(onConnection.mock.calls).toEqual([[true]]);
    expect(onCurrent.mock.calls).toEqual([[true]]);
  };

  it('moves to a new connection without a drop, and closes the old one only once the new one serves', async () => {
    const fresh = await dialed();
    expect(tokenOf(fresh)).not.toBe(tokenOf(old));
    expect(new URL(fresh.url).searchParams.get('resume')).toBe('r1');
    // A refused token would close it now, so the old one stays in use.
    expect(fresh.sent).toEqual([]);
    frame(old, { seq: 2, snapshot: false });
    await pass(3_000, old);
    expect(fresh.of('resume')).toEqual([{ resumeProof: 'p1' }]);
    expect(fresh.of('init')[0].instanceId).toBe(old.of('init')[0].instanceId);

    engine.ingestSourceFrame.mockClear();
    frame(old, { seq: 3, snapshot: false });
    expect(engine.ingestSourceFrame).toHaveBeenCalledOnce();
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    expect(old.readyState).toBe(FakeSocket.OPEN);
    frame(fresh);
    expect(old.readyState).toBe(FakeSocket.CLOSED);
    frame(fresh, { seq: 2, snapshot: false });
    expect(engine.ingestSourceFrame).toHaveBeenCalledTimes(3);
    unbroken();

    // The new token is in use: nothing is asked again until it runs out, and a later drop resumes its session.
    const asks = getToken.mock.calls.length;
    await pass(LIFE_MS - LEAD_MS, fresh);
    expect(getToken).toHaveBeenCalledTimes(asks);
    expect(FakeSocket.all).toHaveLength(2);
    fresh.close(1006);
    await nextDial();
    expect(new URL(latest().url).searchParams.get('resume')).toBe('r2');
  });

  it('stays connected when the server ends the old connection first', async () => {
    const fresh = await asked();
    old.close(1006);
    await pass(2_000, fresh);
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    frame(fresh);
    await pass(30_000, fresh);
    expect(FakeSocket.all).toHaveLength(2);
    unbroken();
  });

  it.each([
    ['fails', () => Promise.reject(new Error('HTTP 503'))],
    ['returns the same token', () => Promise.resolve(tokenOf(old)!)],
    ['returns one that ends sooner', () => Promise.resolve(jwt(20_000))],
    ['returns one with no expiry to read', () => Promise.resolve('opaque')],
    ['never answers', () => new Promise<string>(() => {})],
  ])('keeps the connection, and asks again with growing pauses, when getToken %s', async (_, answer) => {
    const askedAt: number[] = [];
    getToken.mockClear().mockImplementation(() => {
      askedAt.push(Date.now());
      return answer();
    });
    await pass(LEAD_MS, old);
    expect(FakeSocket.all).toHaveLength(1);
    expect(askedAt.length).toBeGreaterThan(3);
    expect(askedAt.length).toBeLessThan(10);
    const pauses = askedAt.slice(1).map((at, n) => at - askedAt[n]);
    expect(pauses[0]).toBeGreaterThanOrEqual(5_000);
    expect(pauses[1]).toBeGreaterThan(pauses[0]);
    expect(pauses.at(-1)).toBeGreaterThanOrEqual(20_000);
    unbroken();

    // Run out: the server closes the connection, and the client reconnects as it always has.
    await pass(20_000, old);
    const asks = askedAt.length;
    await pass(10_000, old);
    expect(askedAt).toHaveLength(asks);
    getToken.mockResolvedValue(jwt(LIFE_MS));
    old.close(1008);
    await redial();
    expect(onConnection.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('never dials early for a token whose expiry it cannot read', async () => {
    client.close();
    FakeSocket.all = [];
    getToken.mockReset().mockResolvedValue('opaque');
    client = createCosignedClient({ url: 'wss://host/account', getToken });
    await flush();
    latest().open();
    latest().receive('session', { resumeId: 'r1', resumeProof: 'p1' });
    await pass(LIFE_MS, latest());
    expect(getToken).toHaveBeenCalledOnce();
    expect(FakeSocket.all).toHaveLength(1);
  });

  it.each([
    ['refuses the new token', 1008],
    ['is full', 1006],
  ])('keeps the connection when the server %s, and never sends a refused token again', async (_, code) => {
    const fresh = await dialed();
    fresh.close(code);
    await pass(60_000, old);
    expect(FakeSocket.all.length > 2).toBe(code === 1006);
    if (code === 1006) return;
    getToken.mockResolvedValue(jwt(LIFE_MS * 3));
    await pass(21_000, old);
    expect(FakeSocket.all).toHaveLength(3);
    unbroken();
  });

  it('answers each signing request where it was asked, and only there', async () => {
    const fresh = await asked();
    const ask = (socket: FakeSocket) =>
      socket.receive('sign-req', { id: 's1', type: 'http', accountName: 'Main', instanceId: instanceId() });
    ask(old);
    await flush();
    expect(old.of('sign-res')).toMatchObject([{ id: 's1' }]);
    expect(fresh.of('sign-res')).toEqual([]);
    // The server asks again for what it had not read when the accounts moved.
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    ask(fresh);
    frame(fresh);
    await flush();
    expect(old.of('sign-res')).toHaveLength(1);
    expect(fresh.of('sign-res')).toMatchObject([{ id: 's1' }]);
  });

  it('holds a command given during the change, and sends it once', async () => {
    const onError = vi.fn();
    current.exchange.on('error', onError);
    const fresh = await asked();
    chase();
    await flush();
    expect([...old.of('msg'), ...fresh.of('msg')]).toEqual([]);
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    expect(fresh.of('msg')).toEqual([]);
    frame(fresh);
    expect(fresh.of('msg')).toMatchObject([{ op: 'chaser:start', accountName: 'Main' }]);
    expect(old.of('msg')).toEqual([]);
    expect(onError).not.toHaveBeenCalled();
  });

  it('changes only once the server has read every command and answered every call', async () => {
    const fresh = await dialed();
    engine.emitter.emit('callMethod', { requestId: 'q1' });
    await pass(8_000, old);
    expect(fresh.sent).toEqual([]);
    const pings = old.of('ping').length;
    old.receive('msg', {
      op: 'callMethod:done',
      accountName: 'Main',
      instanceId: instanceIdOf(old),
      data: { requestId: 'q1', success: true },
    });
    // The answer lets it go on; the ping shows whether anything sent before it is still unread.
    expect(old.of('ping')).toHaveLength(pings + 1);
    chase();
    expect(old.of('msg').map(({ op }) => op)).toEqual(['callMethod']);
    expect(fresh.sent).toEqual([]);
    pong(old);
    expect(kinds(fresh)).toEqual(['resume', 'init']);
  });

  it('fails a call that the old connection took with it, and not one it still answers', async () => {
    const done = vi.fn();
    current.exchange.on('callMethod:done', done);
    engine.emitter.emit('callMethod', { requestId: 'slow', method: 'fetchHistoricalFills' });
    const fresh = await dialed();
    await pass(8_000, old);
    expect(kinds(fresh)[0]).toBe('resume');
    expect(done).not.toHaveBeenCalled();
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    frame(fresh);
    expect(done).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ requestId: 'slow', result: expect.objectContaining({ code: 'CONNECTION_LOST' }) }),
    );
    engine.emitter.emit('callMethod', { requestId: 'next', method: 'fetchHistoricalFills' });
    expect(done).toHaveBeenCalledOnce();
    unbroken();
  });

  it.each(['nuke', 'nukePositions', 'nukeOrders', 'stopAccountAlgos'])(
    'gives %s the answer that comes on the new connection, once, and never sends it again',
    async (method) => {
      const done = vi.fn();
      current.exchange.on('callMethod:done', done);
      for (const requestId of ['one', 'two']) engine.emitter.emit('callMethod', { requestId, method, args: [] });
      const fresh = await dialed();
      await pass(8_000, old);
      fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
      frame(fresh);
      expect(old.readyState).toBe(FakeSocket.CLOSED);
      expect(done).not.toHaveBeenCalled();
      const { instanceId } = old.of('init')[0];
      const data = { requestId: 'one', success: true, result: { stoppedChasers: 1, stoppedTwaps: 0 } };
      fresh.receive('msg', { op: 'callMethod:done', accountName: 'Main', instanceId, data });
      expect(done).toHaveBeenCalledExactlyOnceWith(data);
      expect(fresh.of('msg').filter(({ op }: any) => op === 'callMethod')).toEqual([]);
      unbroken();
      // The new connection owes the other answer now, so its own end still fails that one.
      fresh.close(1006);
      expect(done).toHaveBeenCalledTimes(2);
      expect(done.mock.calls[1][0]).toMatchObject({
        requestId: 'two',
        result: { code: 'CONNECTION_LOST', outcome: 'unknown' },
      });
    },
  );

  it('sends a held command on the old connection when that one stays', async () => {
    await dialed();
    // Its answers are late: no pong.
    await vi.advanceTimersByTimeAsync(2_500);
    chase();
    expect(old.of('msg')).toEqual([]);
    await vi.advanceTimersByTimeAsync(3_000);
    expect(old.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
    expect(latest().readyState).toBe(FakeSocket.CLOSED);
    unbroken();
  });

  it('says so, and refuses what it held, when the new connection never serves', async () => {
    const onError = vi.fn();
    current.exchange.on('error', onError);
    const fresh = await asked();
    chase();
    await vi.advanceTimersByTimeAsync(13_000);
    expect(onError).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(onError).toHaveBeenCalledExactlyOnceWith(
      expect.stringContaining('nothing was sent'),
      expect.objectContaining({ outcome: 'notSent' }),
    );
    expect(onConnection.mock.calls).toEqual([[true], [false]]);
    expect(current.current).toBe(false);
    expect([old.readyState, fresh.readyState]).toEqual([FakeSocket.CLOSED, FakeSocket.CLOSED]);
    await redial();
    expect(new URL(latest().url).searchParams.get('resume')).toBe('r1');
    expect(latest().of('msg')).toEqual([]);
  });

  it('calls an account stale while the new connection still reads it', async () => {
    const fresh = await asked();
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    await vi.advanceTimersByTimeAsync(3_000);
    expect(current.current).toBe(true);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(current.current).toBe(false);
    chase();
    frame(fresh);
    expect(current.current).toBe(true);
    expect(fresh.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
    expect(old.readyState).toBe(FakeSocket.CLOSED);
    expect(onConnection.mock.calls).toEqual([[true]]);
  });

  it('waits for a server that needs 12 s to end the old connection, and loses nothing', async () => {
    const onError = vi.fn();
    current.exchange.on('error', onError);
    const fresh = await asked();
    chase();
    await vi.advanceTimersByTimeAsync(12_500);
    expect(onCurrent.mock.calls).toEqual([[true], [false]]);
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    await vi.advanceTimersByTimeAsync(4_000);
    frame(fresh);
    expect(fresh.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
    expect(onError).not.toHaveBeenCalled();
    expect(onConnection.mock.calls).toEqual([[true]]);
    expect(onCurrent.mock.calls).toEqual([[true], [false], [true]]);
    expect(FakeSocket.all).toHaveLength(2);
  });

  it('keeps an account current for as long as the old connection still feeds it', async () => {
    await asked();
    for (let seq = 2; seq < 10; seq++) {
      await vi.advanceTimersByTimeAsync(1_000);
      frame(old, { seq, snapshot: false });
    }
    expect(onCurrent.mock.calls).toEqual([[true]]);
  });

  describe('in a hidden page, whose timers come up to a minute late', () => {
    const hide = () => {
      const { setTimeout: onTime } = globalThis;
      vi.stubGlobal('setTimeout', (run: () => void, ms = 0) => onTime(run, ms + 60_000));
    };

    it('an account without data on the new connection is not current', async () => {
      const fresh = await dialed();
      hide();
      await pass(3_000, old);
      expect(kinds(fresh)).toEqual(['resume', 'init']);
      fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
      await vi.advanceTimersByTimeAsync(5_000);
      expect(current.current).toBe(false);
      expect(onCurrent.mock.calls).toEqual([[true]]);
      fresh.receive('echo', { id: 1 });
      expect(onCurrent.mock.calls).toEqual([[true], [false]]);
    });

    it('a command does not wait longer than the limit for the old connection', async () => {
      const fresh = await dialed();
      hide();
      await vi.advanceTimersByTimeAsync(2_500);
      old.receive('echo', { id: 1 });
      chase();
      expect(old.of('msg')).toEqual([]);
      await vi.advanceTimersByTimeAsync(3_000);
      old.receive('echo', { id: 2 });
      expect(old.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
      expect(fresh.readyState).toBe(FakeSocket.CLOSED);
      unbroken();
    });
  });

  it('stays on the old connection when the new one closes early', async () => {
    const fresh = await asked();
    chase();
    fresh.close(1008);
    expect(old.readyState).toBe(FakeSocket.OPEN);
    expect(old.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
    frame(old, { seq: 2, snapshot: false });
    await pass(60_000, old);
    expect(FakeSocket.all).toHaveLength(2);
    unbroken();
    // Another token is used as usual.
    getToken.mockResolvedValue(jwt(LIFE_MS * 3));
    await pass(30_000, old);
    expect(FakeSocket.all).toHaveLength(3);
  });

  it.each([1006, 1008, 4100])('dials again when both connections close early, the old one with %s', async (code) => {
    const fresh = await asked();
    old.close(code);
    fresh.close(1008);
    expect(onConnection.mock.calls.map(([up]) => up)).toEqual([true, false]);
    expect(current.current).toBe(false);
    getToken.mockResolvedValue(jwt(LIFE_MS * 3));
    await redial();
    frame(latest());
    expect(onConnection.mock.calls.map(([up]) => up)).toEqual([true, false, true]);
    expect(current.current).toBe(true);
  });

  it('waits longer after each new connection that closes early', async () => {
    const dialedAt: number[] = [];
    getToken.mockImplementation(async () => jwt(LIFE_MS * 2 + dialedAt.length * 1_000));
    for (let gone = 0; gone < 80_000; gone += 1_000) {
      await pass(1_000, old);
      const fresh = latest();
      if (fresh === old) continue;
      if (fresh.readyState === FakeSocket.CONNECTING) {
        dialedAt.push(gone);
        fresh.open();
      } else if (fresh.of('resume').length > 0) fresh.close(1008);
    }
    const pauses = dialedAt.slice(1).map((at, n) => at - dialedAt[n]);
    expect(pauses.length).toBeGreaterThanOrEqual(3);
    expect(pauses[1]).toBeGreaterThan(pauses[0]);
    expect(pauses[2]).toBeGreaterThan(pauses[1]);
    unbroken();
  });

  it('gives a new connection up on time when the timer runs a moment before the clock', async () => {
    const fresh = await dialed();
    await vi.advanceTimersByTimeAsync(2_000);
    chase();
    expect(old.of('msg')).toEqual([]);
    const now = performance.now.bind(performance);
    vi.spyOn(performance, 'now').mockImplementation(() => now() - 0.5);
    await vi.advanceTimersByTimeAsync(3_010);
    expect(old.of('msg')).toMatchObject([{ op: 'chaser:start' }]);
    expect(fresh.readyState).toBe(FakeSocket.CLOSED);
  });

  it('stays on the old connection when the new one starts a session of its own', async () => {
    const fresh = await dialed();
    fresh.receive('session', { resumeId: 'r9' });
    await pass(3_000, old);
    expect(fresh.readyState).toBe(FakeSocket.CLOSED);
    expect(fresh.sent).toEqual([]);
    unbroken();
  });

  it('asks getToken seldom when nothing new is to be expected', async () => {
    getToken.mockClear().mockRejectedValue(new TokenRefusedError('Signed out'));
    await pass(LEAD_MS - 5_000, old);
    expect(getToken.mock.calls.length).toBeLessThanOrEqual(2);
    unbroken();
  });

  it('tries less and less often while the new connection does not open', async () => {
    getToken.mockResolvedValue(jwt(LIFE_MS * 2));
    for (let gone = 0; gone < 115_000; gone += 1_000) {
      await pass(1_000, old);
      if (latest() !== old) latest().close(1006);
    }
    expect(FakeSocket.all.length).toBeGreaterThan(3);
    expect(FakeSocket.all.length).toBeLessThanOrEqual(6);
    unbroken();
  });

  it('changes in time when a newer token comes only after failed tries', async () => {
    getToken.mockClear().mockRejectedValue(new Error('HTTP 503'));
    await pass(50_000, old);
    expect(getToken.mock.calls.length).toBeGreaterThan(2);
    expect(FakeSocket.all).toHaveLength(1);
    getToken.mockResolvedValue(jwt(LIFE_MS));
    for (let waited = 0; latest() === old && waited < 25_000; waited += 1_000) await pass(1_000, old);
    const fresh = latest();
    fresh.open();
    await pass(3_000, old);
    fresh.receive('session', { resumeId: 'r2', resumeProof: 'p2' });
    frame(fresh);
    expect(old.readyState).toBe(FakeSocket.CLOSED);
    unbroken();
  });

  it('opens nothing for a token that arrives after the connection was lost', async () => {
    let arrive!: (token: string) => void;
    getToken.mockImplementation(() => new Promise((resolve) => (arrive = resolve)));
    await pass(8_000, old);
    old.close(1006);
    arrive(jwt(LIFE_MS * 2));
    await flush();
    expect(FakeSocket.all).toHaveLength(1);
    getToken.mockResolvedValue(jwt(LIFE_MS * 2));
    await redial();
    expect(latest().of('resume')).toEqual([{ resumeProof: 'p1' }]);
    expect(onConnection.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('stays connected through 25 hours of changes, one after another', async () => {
    const HOUR_MS = 3_600_000;
    getToken.mockClear().mockImplementation(async () => jwt(HOUR_MS));
    let serving = old;
    let changes = 0;
    let seq = 1;
    const end = Date.now() + 25 * HOUR_MS;
    while (Date.now() < end) {
      const isChanging = latest() !== serving;
      serving.sent = serving.sent.filter(({ t }) => t !== 'ping');
      await vi.advanceTimersByTimeAsync(isChanging ? 500 : 5_000);
      frame(serving, { seq: ++seq, snapshot: false });
      const dialed = latest();
      if (dialed.readyState === FakeSocket.CONNECTING) dialed.open();
      serving.of('ping').forEach(() => pong(serving));
      if (dialed === serving || dialed.of('resume').length === 0) continue;
      expect(dialed.of('resume')).toEqual([{ resumeProof: `p${++changes}` }]);
      dialed.receive('session', { resumeId: `r${changes + 1}`, resumeProof: `p${changes + 1}` });
      seq = 1;
      frame(dialed);
      serving = dialed;
      expect(FakeSocket.all.filter(({ readyState }) => readyState !== FakeSocket.CLOSED)).toEqual([serving]);
    }
    expect(changes).toBeGreaterThanOrEqual(25);
    expect(changes).toBeLessThanOrEqual(27);
    expect(getToken).toHaveBeenCalledTimes(changes);
    unbroken();
    serving.close(1006);
    await redial();
    expect(new URL(latest().url).searchParams.get('resume')).toBe(`r${changes + 1}`);
    expect(latest().of('resume')).toEqual([{ resumeProof: `p${changes + 1}` }]);
  }, 30_000);

  it('waits for a removed account to finish signing', async () => {
    engine.store.activeChasers = [{ symbol: 'BTC-PERP', side: 'buy' }];
    const fresh = await dialed();
    const removed = instanceIdOf(old);
    current.dispose();
    expect(old.of('dispose')).toEqual([{ accountName: 'Main', signStop: true }]);
    await pass(5_000, old);
    expect(fresh.sent).toEqual([]);
    old.receive('msg', { op: 'account:stopped', instanceId: removed, data: { outcome: 'stopped', open: [] } });
    expect(onRemovedAlgos).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ outcome: 'stopped' }));
    pong(old);
    expect(kinds(fresh)[0]).toBe('resume');
  });

  it.each([
    ['before the change', dialed],
    ['during the change', asked],
  ])('starts over when the page slept past the expiry, %s', async (_, until) => {
    const fresh = await until();
    vi.setSystemTime(Date.now() + LIFE_MS);
    getToken.mockResolvedValue(jwt(LIFE_MS));
    fresh.receive('session', { resumeId: 'late', resumeProof: 'late' });
    await flush();
    expect([old.readyState, fresh.readyState]).toEqual([FakeSocket.CLOSED, FakeSocket.CLOSED]);
    expect(FakeSocket.all).toHaveLength(3);
    expect(current.current).toBe(false);
    latest().open();
    expect(latest().of('resume')).toEqual([{ resumeProof: 'p1' }]);
    frame(latest());
    expect(current.current).toBe(true);
    await pass(60_000, latest());
    expect(FakeSocket.all).toHaveLength(3);
    expect(onConnection.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('drops the new connection when the old one is lost before the change', async () => {
    const fresh = await dialed();
    old.close(1006);
    expect(fresh.readyState).toBe(FakeSocket.CLOSED);
    await redial();
    expect(latest().of('resume')).toEqual([{ resumeProof: 'p1' }]);
    expect(onConnection.mock.calls).toEqual([[true], [false], [true]]);
  });

  it('leaves nothing open when the client is closed during the change', async () => {
    const fresh = await asked();
    client.close();
    expect([old.readyState, fresh.readyState]).toEqual([FakeSocket.CLOSED, FakeSocket.CLOSED]);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeSocket.all).toHaveLength(2);
  });

  const instanceIdOf = (socket: FakeSocket) => socket.of('init')[0].instanceId as string;
});
