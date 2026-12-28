// @vitest-environment node
import { describe, expect, it, vi } from 'vitest';

import { joinProofRequestJson, respondToJoinProof } from './joinProofTransport';

const target = { accountName: 'Main', exchangeName: 'backpack', instanceId: 'registration-A' };
const request = {
  id: 'proof-A',
  type: 'join-proof',
  ...target,
  joinProof: {
    version: 1,
    statement: {
      kind: 'tealstreet-admission-v1',
      attempt: 'attempt-A',
      identityDigest: Array(32).fill(1),
      nonce: Array(32).fill(2),
      issuedAtMs: 100,
    },
  },
};
const raw = JSON.stringify(request);
const signed = { id: request.id, joinProof: { version: 1 as const, signature: 'ZmFrZQ==' } };
const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
};

describe('original-owner admission proof transport', () => {
  it('preserves duplicate and unknown inner fields for strict SDK decoding', async () => {
    const duplicate = raw.replace('"type":"join-proof"', '"type":"join-proof","type":"join-proof"');
    const frame = '{"t":"sign-req","d":' + duplicate + '}';
    const received = joinProofRequestJson(frame);
    expect(received).toBe(duplicate);
    const signJoinProof = vi.fn(async () => {
      throw new Error('FAKE_PRIVATE_KEY_IN_ERROR');
    });
    const send = vi.fn();
    await respondToJoinProof(received!, target, { signJoinProof }, () => true, send);
    expect(signJoinProof).toHaveBeenCalledExactlyOnceWith(duplicate);
    expect(send).toHaveBeenCalledExactlyOnceWith({ id: request.id, error: 'Join proof refused' });
  });

  it('uses the exact captured engine and publishes only the closed response', async () => {
    const signJoinProof = vi.fn(async () => ({ ...signed, config: 'FAKE_SECRET' }));
    const send = vi.fn();
    await respondToJoinProof(raw, target, { signJoinProof }, () => true, send);
    expect(signJoinProof).toHaveBeenCalledExactlyOnceWith(raw);
    expect(send).toHaveBeenCalledExactlyOnceWith(signed);
  });

  it.each(['owner', 'ABA', 'registration', 'socket', 'dispose'])(
    'drops retirement before constructor completion (%s)',
    async () => {
      const constructor = deferred<object>();
      const signJoinProof = vi.fn(async () => signed);
      const send = vi.fn();
      let current = true;
      const done = respondToJoinProof(raw, target, constructor.promise, () => current, send);
      current = false;
      constructor.resolve({ signJoinProof });
      await done;
      expect(signJoinProof).not.toHaveBeenCalled();
      expect(send).not.toHaveBeenCalled();
    },
  );

  it.each(['resolve', 'reject'] as const)(
    'drops a retired signing %s including its failure feedback',
    async (settlement) => {
      const signing = deferred<typeof signed>();
      const send = vi.fn();
      const signJoinProof = vi.fn(() => signing.promise);
      let current = true;
      const done = respondToJoinProof(raw, target, { signJoinProof }, () => current, send);
      await Promise.resolve();
      expect(signJoinProof).toHaveBeenCalledOnce();
      current = false;
      if (settlement === 'resolve') signing.resolve(signed);
      else signing.reject(new Error('FAKE_SECRET'));
      await done;
      expect(send).not.toHaveBeenCalled();
    },
  );

  it('allows unchanged owner work through both awaits', async () => {
    const constructor = deferred<object>();
    const signing = deferred<typeof signed>();
    const signJoinProof = vi.fn(() => signing.promise);
    const send = vi.fn();
    const done = respondToJoinProof(raw, target, constructor.promise, () => true, send);
    constructor.resolve({ signJoinProof });
    await Promise.resolve();
    signing.resolve(signed);
    await done;
    expect(send).toHaveBeenCalledExactlyOnceWith(signed);
  });

  it('refuses an old SDK without invoking HTTP or WS-auth signing', async () => {
    const engine = { signHttpRequest: vi.fn(), signWsAuth: vi.fn() };
    const send = vi.fn();
    await respondToJoinProof(raw, target, engine, () => true, send);
    expect(send).toHaveBeenCalledExactlyOnceWith({ id: request.id, error: 'Join proof unavailable' });
    expect(engine.signHttpRequest).not.toHaveBeenCalled();
    expect(engine.signWsAuth).not.toHaveBeenCalled();
  });

  it.each(['accountName', 'exchangeName', 'instanceId', 'type'] as const)(
    'refuses mismatched %s without signing',
    async (field) => {
      const signJoinProof = vi.fn();
      const send = vi.fn();
      await respondToJoinProof(
        JSON.stringify({ ...request, [field]: 'foreign' }),
        target,
        { signJoinProof },
        () => true,
        send,
      );
      expect(signJoinProof).not.toHaveBeenCalled();
      expect(send).not.toHaveBeenCalled();
    },
  );

  it('refuses an incorrectly correlated SDK result without echoing its payload', async () => {
    const send = vi.fn();
    await respondToJoinProof(
      raw,
      target,
      { signJoinProof: async () => ({ ...signed, id: 'other', error: 'FAKE_SECRET' }) },
      () => true,
      send,
    );
    expect(send).toHaveBeenCalledExactlyOnceWith({ id: request.id, error: 'Join proof refused' });
  });

  it.each(['DEVICE_CLOCK', 'SIGNING_KEY_UNREADABLE'])(
    'tells the page why %s refused, and the server nothing new',
    async (causeCode) => {
      const failure = Object.assign(new Error('plain reason'), { causeCode });
      const signJoinProof = vi.fn(async () => Promise.reject(failure));
      const send = vi.fn();
      const onRefused = vi.fn();
      await respondToJoinProof(raw, target, { signJoinProof }, () => true, send, onRefused);
      expect(onRefused).toHaveBeenCalledExactlyOnceWith('plain reason');
      expect(send).toHaveBeenCalledExactlyOnceWith({ id: request.id, error: 'Join proof refused' });
    },
  );

  it('never passes on the text of an unrecognised failure, nor one from a retired registration', async () => {
    const onRefused = vi.fn();
    const failing = (error: Error) => ({ signJoinProof: async () => Promise.reject(error) });
    await respondToJoinProof(raw, target, failing(new Error('FAKE_SECRET')), () => true, vi.fn(), onRefused);
    const clock = Object.assign(new Error('plain reason'), { causeCode: 'DEVICE_CLOCK' });
    let current = true;
    const retired = respondToJoinProof(raw, target, failing(clock), () => current, vi.fn(), onRefused);
    current = false;
    await retired;
    expect(onRefused).not.toHaveBeenCalled();
  });
});
