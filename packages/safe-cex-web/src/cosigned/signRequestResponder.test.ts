import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { forgetSigningAccount, registerSigningExchange } from './signingHost';
import { createSignRequestResponder, type SignResponderAccount } from './signRequestResponder';

const account = (over: Partial<SignResponderAccount> = {}): SignResponderAccount => ({
  portId: 1,
  exchangeName: 'bybit',
  initPayload: { instanceId: 'i1' },
  admissionRevision: 0,
  ...over,
});

function setup(entry: SignResponderAccount | null = account(), isPage = false, owed: string[] = []) {
  const accounts = new Map<string, SignResponderAccount>();
  if (entry) accounts.set('Main', entry);
  const state = { generation: 1, open: true };
  const send = vi.fn();
  const forward = vi.fn();
  const report = vi.fn();
  const responder = createSignRequestResponder({
    accounts,
    isPage,
    removalOwed: (accountName) => owed.includes(accountName),
    generation: () => state.generation,
    isOpen: () => state.open,
    send,
    forward,
    report,
  });
  const ask = (over: Record<string, unknown> = {}) => {
    const request = { id: 'r1', type: 'http', accountName: 'Main', instanceId: 'i1', ...over };
    responder.receive(JSON.stringify({ t: 'sign-req', d: request }), request);
  };
  const reconnect = () => {
    state.generation++;
    responder.connectionChanged();
  };
  return { accounts, state, send, forward, report, responder, ask, reconnect };
}

function engine() {
  const settle: Array<{ resolve(value: unknown): void; reject(error: Error): void }> = [];
  const sign = vi.fn(() => new Promise<unknown>((resolve, reject) => settle.push({ resolve, reject })));
  registerSigningExchange('Main', { signHttpRequest: sign, signWsAuth: sign });
  return { settle, sign };
}

const flush = () => vi.advanceTimersByTimeAsync(0);

beforeEach(() => void vi.useFakeTimers());
afterEach(() => {
  forgetSigningAccount('Main');
  vi.useRealTimers();
});

describe('signing in this host', () => {
  it('answers with the signature and a timing sidecar outside the signed data', async () => {
    const { settle } = engine();
    const t = setup();
    t.ask();
    await flush();
    settle[0].resolve({ id: 'r1', headers: {} });
    await flush();
    expect(t.send).toHaveBeenCalledExactlyOnceWith({
      t: 'sign-res',
      d: { id: 'r1', headers: {} },
      ts: { workerMs: expect.any(Number), portMs: 0, signMs: expect.any(Number) },
    });
  });

  it('refuses a sign that throws, on its own connection only', async () => {
    const { settle } = engine();
    const t = setup();
    t.ask();
    await flush();
    settle[0].reject(new Error('bad key'));
    await flush();
    expect(t.send).toHaveBeenCalledExactlyOnceWith({
      t: 'sign-res',
      d: { id: 'r1', error: 'bad key', reason: 'sign_failed' },
    });
    t.ask({ id: 'r2' });
    await flush();
    t.reconnect();
    settle[1].reject(new Error('bad key'));
    await flush();
    expect(t.send).toHaveBeenCalledOnce();
  });

  it.each([
    ['worker', false],
    ['page', true],
  ])('reports a slow %s sign at 10 s without refusing it, and still sends it before 15 s', async (where, isPage) => {
    const { settle } = engine();
    const t = setup(account(), isPage);
    t.ask();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(t.report).toHaveBeenCalledExactlyOnceWith({
      reason: `${where}_sign_slow`,
      accountName: 'Main',
      exchangeName: 'bybit',
      kind: 'http',
    });
    expect(t.send).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(4_999);
    settle[0].resolve({ id: 'r1' });
    await flush();
    expect(t.send).toHaveBeenCalledOnce();
  });

  it('drops a signature that finishes at the 15 s deadline', async () => {
    const { settle } = engine();
    const t = setup();
    t.ask();
    await vi.advanceTimersByTimeAsync(15_000);
    settle[0].resolve({ id: 'r1' });
    await flush();
    expect(t.send).not.toHaveBeenCalled();
  });

  it('answers only the newest copy of a re-sent request', async () => {
    const { settle } = engine();
    const t = setup();
    t.ask();
    await flush();
    t.reconnect();
    t.ask();
    await flush();
    settle[0].resolve({ id: 'r1', copy: 'old' });
    settle[1].resolve({ id: 'r1', copy: 'new' });
    await flush();
    expect(t.send.mock.calls.map(([message]) => message.d.copy)).toEqual(['new']);
  });

  it.each([
    ['the account re-registered', (t: ReturnType<typeof setup>) => t.accounts.set('Main', account())],
    ['its admission moved on', (t: ReturnType<typeof setup>) => t.accounts.get('Main')!.admissionRevision++],
    ['its registration ended', (t: ReturnType<typeof setup>) => (t.accounts.get('Main')!.stopNoticesRetired = true)],
    ['the socket closed', (t: ReturnType<typeof setup>) => (t.state.open = false)],
  ])('drops a signature once %s', async (_, retire) => {
    const { settle } = engine();
    const t = setup();
    t.ask();
    await flush();
    retire(t);
    settle[0].resolve({ id: 'r1' });
    await flush();
    expect(t.send).not.toHaveBeenCalled();
  });
});

describe('routing', () => {
  it('refuses a request for an account it does not hold', () => {
    const t = setup(null);
    t.ask({ instanceId: undefined });
    expect(t.send.mock.calls[0][0].d).toMatchObject({ id: 'r1', reason: 'no_account' });
  });

  it('never signs for an account that is not registered, even with its signer still here', async () => {
    const { sign } = engine();
    const t = setup(null);
    t.ask({ instanceId: undefined });
    await flush();
    expect(sign).not.toHaveBeenCalled();
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'no_account' }]);
  });

  it.each([
    ['another instance', account(), { instanceId: 'i2' }],
    ['a DELEGATED account', account({ delegated: {} }), {}],
    ['an ended registration', account({ stopNoticesRetired: true }), {}],
  ])('stays silent for %s', async (_, entry, over) => {
    const { sign } = engine();
    const t = setup(entry);
    t.ask(over);
    await flush();
    expect(sign).not.toHaveBeenCalled();
    expect(t.send).not.toHaveBeenCalled();
    expect(t.forward).not.toHaveBeenCalled();
  });

  it('forwards what it cannot sign, and takes one reply from the current owner', () => {
    const t = setup();
    t.ask();
    const [portId, payload] = t.forward.mock.calls[0];
    expect([portId, payload.op]).toEqual([1, 'signing_request']);
    const reply = { instanceId: 'i1', data: { id: 'r1', headers: {} }, signRoute: payload.signRoute };
    t.responder.acceptReply(2, reply);
    t.responder.acceptReply(1, { ...reply, instanceId: 'i2' });
    expect(t.send).not.toHaveBeenCalled();
    t.responder.acceptReply(1, reply);
    t.responder.acceptReply(1, reply);
    expect(t.send).toHaveBeenCalledOnce();
  });

  it('drops a forwarded reply from a replaced connection or past the deadline', async () => {
    const t = setup();
    t.ask();
    const first = t.forward.mock.calls[0][1].signRoute;
    t.reconnect();
    t.responder.acceptReply(1, { instanceId: 'i1', data: { id: 'r1' }, signRoute: first });
    t.ask();
    const second = t.forward.mock.calls[1][1].signRoute;
    await vi.advanceTimersByTimeAsync(15_000);
    t.responder.acceptReply(1, { instanceId: 'i1', data: { id: 'r1' }, signRoute: second });
    expect(t.send).not.toHaveBeenCalled();
  });

  it('lets another recipient sign a broadcast that one refused', () => {
    const t = setup();
    t.accounts.set('Other', account({ portId: 2, initPayload: { instanceId: 'i2' } }));
    t.ask({ accountName: undefined, instanceId: undefined });
    expect(t.forward).toHaveBeenCalledTimes(2);
    const { signRoute } = t.forward.mock.calls[0][1];
    t.responder.acceptReply(1, { instanceId: 'i1', data: { id: 'r1', error: 'no' }, signRoute });
    expect(t.send).not.toHaveBeenCalled();
    t.responder.acceptReply(2, { instanceId: 'i2', data: { id: 'r1' }, signRoute });
    expect(t.send).toHaveBeenCalledOnce();
  });
});

describe('while the removal of an account of the same name is owed', () => {
  it.each([
    ['a page', true],
    ['a worker host', false],
  ])('refuses a request without an instance on %s, and still signs one stamped with its own', async (_, isPage) => {
    const { sign, settle } = engine();
    const t = setup(account(), isPage, ['Main']);
    t.ask({ instanceId: undefined });
    await flush();
    expect(sign).not.toHaveBeenCalled();
    expect(t.forward).not.toHaveBeenCalled();
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'no_account' }]);
    t.ask({ id: 'r2' });
    await flush();
    settle[0].resolve({ id: 'r2', headers: {} });
    await flush();
    expect(t.send.mock.lastCall![0].d).toEqual({ id: 'r2', headers: {} });
  });

  it('refuses it for a re-added DELEGATED account and for one this host only forwards for', () => {
    for (const entry of [account({ delegated: {} }), account({ pageSigns: true })]) {
      const t = setup(entry, false, ['Main']);
      t.ask({ instanceId: undefined });
      expect(t.forward).not.toHaveBeenCalled();
      expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'no_account' }]);
    }
  });

  it('leaves a stamped request alone when the refused one shares its id', async () => {
    const { settle } = engine();
    const t = setup(account(), true, ['Main']);
    t.ask();
    await flush();
    t.ask({ instanceId: undefined });
    settle[0].resolve({ id: 'r1', headers: {} });
    await flush();
    expect(t.send.mock.lastCall![0].d).toEqual({ id: 'r1', headers: {} });
  });

  it('is left out of a request that names no account', () => {
    const t = setup(account(), false, ['Main']);
    t.accounts.set('Other', account({ portId: 2, initPayload: { instanceId: 'i2' } }));
    t.ask({ accountName: undefined, instanceId: undefined });
    expect(t.forward.mock.calls.map(([portId]) => portId)).toEqual([2]);
  });
});

describe('on a page that signs for every account it holds', () => {
  it.each([
    ['without an instance', undefined],
    ['stamped with one', 'i1'],
  ])('refuses a request that names no account at once, %s', (_, instanceId) => {
    const { sign } = engine();
    const t = setup(account(), true);
    t.accounts.set('Other', account({ portId: 2, initPayload: { instanceId: 'i2' } }));
    t.ask({ accountName: undefined, instanceId });
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'no_account' }]);
    expect(t.report).toHaveBeenCalledExactlyOnceWith({ reason: 'no_account', kind: 'http' });
    expect(t.forward).not.toHaveBeenCalled();
    expect(sign).not.toHaveBeenCalled();
  });

  it('leaves a named request alone when an unnamed copy shares its id', async () => {
    const { settle } = engine();
    const t = setup(account(), true);
    t.ask();
    await flush();
    t.ask({ accountName: undefined, instanceId: 'stale' });
    settle[0].resolve({ id: 'r1', headers: {} });
    await flush();
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([
      { id: 'r1', reason: 'no_account' },
      { id: 'r1', headers: {} },
    ]);
  });

  it.each(['http', 'ws-auth'])('says the signer is gone when a registered account has none for %s', (type) => {
    const t = setup(account(), true);
    t.ask({ type });
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'engine_disposed' }]);
  });

  it('refuses a kind it does not know at once', () => {
    engine();
    const t = setup(account(), true);
    t.ask({ type: 'future-kind' });
    expect(t.send.mock.calls.map(([message]) => message.d)).toMatchObject([{ id: 'r1', reason: 'unsupported_type' }]);
    expect(t.forward).not.toHaveBeenCalled();
  });
});

describe('admission proofs', () => {
  const proof = {
    type: 'join-proof',
    exchangeName: 'bybit',
    joinProof: { version: 1, statement: {} },
  };

  it('goes only to the owner route, and is answered once', () => {
    const { sign } = engine();
    const t = setup(account({ joinProofOnPage: true }));
    t.ask(proof);
    t.ask(proof);
    expect(t.forward).toHaveBeenCalledOnce();
    const { joinProofToken } = t.forward.mock.calls[0][1];
    const signed = { id: 'r1', joinProof: { version: 1, signature: 'ZmFrZQ==' } };
    t.responder.acceptReply(1, { instanceId: 'i1', data: signed });
    t.responder.acceptJoinProof(2, joinProofToken, 'i1', signed);
    expect(t.send).not.toHaveBeenCalled();
    t.responder.acceptJoinProof(1, joinProofToken, 'i1', signed);
    t.responder.acceptJoinProof(1, joinProofToken, 'i1', signed);
    expect(t.send).toHaveBeenCalledExactlyOnceWith({ t: 'sign-res', d: signed });
    expect(sign).not.toHaveBeenCalled();
  });

  it('refuses when no owner route can prove it, and forgets it on reconnect', () => {
    const bare = setup();
    bare.ask(proof);
    expect(bare.send).toHaveBeenCalledExactlyOnceWith({
      t: 'sign-res',
      d: { id: 'r1', error: 'Join proof unavailable' },
    });

    const t = setup(account({ joinProofOnPage: true }));
    t.ask(proof);
    t.reconnect();
    t.responder.acceptJoinProof(1, t.forward.mock.calls[0][1].joinProofToken, 'i1', { id: 'r1' });
    expect(t.send).not.toHaveBeenCalled();
  });
});
