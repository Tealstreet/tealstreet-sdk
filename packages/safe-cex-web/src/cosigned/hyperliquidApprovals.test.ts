import type { PrepareHyperliquidApprovals, PreparedHyperliquidApprovals } from './hyperliquidApprovals';

import {
  DEFAULT_BUILDER_FEE_RATE,
  TEALSTREET_BUILDER_ADDRESS_MAINNET,
} from '@tealstreet/safe-cex/src/exchanges/hyperliquid/hyperliquid.builderFee';
import { computeAddress, verifyTypedData, Wallet } from 'ethers';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { prepareHyperliquidApprovals, readHyperliquidApprovals } from './hyperliquidApprovals';

const DAY = 86_400_000;
const NOW = Date.UTC(2027, 0, 1);
const wallet = new Wallet(`0x${'11'.repeat(32)}`);
const stranger = new Wallet(`0x${'22'.repeat(32)}`);
const ACCOUNT = wallet.address;
const validUntil = NOW + 30 * DAY;
const FIELDS = {
  approveAgent: ['ApproveAgent', ['agentAddress', 'address'], ['agentName', 'string']],
  approveBuilderFee: ['ApproveBuilderFee', ['maxFeeRate', 'string'], ['builder', 'address']],
} as const;

type Body = { type: string; user: string } & Record<string, any>;
/** A Hyperliquid that knows one account. It reads who signed from the action alone, as the real one does. */
const venue = {
  role: 'user',
  signers: null as unknown,
  fee: 0,
  agents: [] as { name: string; address: string; validUntil: number }[],
  sent: [] as Body[],
  /** What happens to the next approvals: taken, taken without an answer, or lost on the way. */
  fate: [] as ('answer lost' | 'lost')[],
  /** Runs after each approval that was taken, as something on another device. */
  onTaken: () => {},
  /** Its clock, if that is not the device's. */
  time: undefined as number | undefined,
  /** How many API wallets this account may have. */
  limit: 3,
  /** The words of the next refusal. */
  refusal: undefined as string | undefined,
  isDown: false,
};

const tooMany = (limit: number) => `Too many extra agents for cumulative volume traded. Current limit is ${limit}`;

function take(action: Body, signature: { r: string; s: string; v: number }) {
  const { type, signatureChainId, ...message } = action;
  const [name, ...fields] = FIELDS[type as keyof typeof FIELDS];
  const all = [['hyperliquidChain', 'string'], ...fields, ['nonce', 'uint64']] as const;
  const types = { [`HyperliquidTransaction:${name}`]: all.map(([field, kind]) => ({ name: field, type: kind })) };
  const domain = {
    name: 'HyperliquidSignTransaction',
    version: '1',
    chainId: Number(signatureChainId),
    verifyingContract: `0x${'0'.repeat(40)}`,
  };
  const signer = verifyTypedData(domain, types, message, signature as never);
  if (signer !== ACCOUNT || venue.role === 'missing')
    return { status: 'err', response: `Must deposit before performing actions. User: ${signer.toLowerCase()}` };
  if (venue.refusal) return { status: 'err', response: venue.refusal };
  if (venue.sent.filter(({ nonce }) => nonce === action.nonce).length > 1)
    return { status: 'err', response: 'Invalid nonce: duplicate nonce' };
  if (type === 'approveBuilderFee') venue.fee = Number.parseFloat(action.maxFeeRate) * 1000;
  else {
    const [, agent, until] = /^(.*) valid_until (\d+)$/.exec(action.agentName)!;
    const others = venue.agents.filter(({ name: other }) => other !== agent);
    if (others.length >= venue.limit) return { status: 'err', response: tooMany(venue.limit) };
    venue.agents = others;
    venue.agents.push({ name: agent!, address: action.agentAddress, validUntil: Number(until) });
  }
  venue.onTaken();
  return { status: 'ok', response: { type: 'default' } };
}

function answer(question: Body) {
  switch (question.type) {
    case 'userRole': {
      if (question.user === ACCOUNT.toLowerCase()) return { role: venue.role };
      const isAgent = venue.agents.some(({ address }) => address === question.user);
      return isAgent ? { role: 'agent', data: { user: ACCOUNT.toLowerCase() } } : { role: 'missing' };
    }
    case 'maxBuilderFee':
      return venue.fee;
    case 'extraAgents':
      return venue.agents;
    case 'exchangeStatus':
      return { time: venue.time ?? Date.now(), specialStatuses: null };
    case 'userToMultiSigSigners':
      return venue.signers;
    default:
      throw new Error(`Unexpected question ${question.type}`);
  }
}

beforeEach(() => {
  vi.useFakeTimers({ now: NOW });
  Object.assign(venue, {
    role: 'user',
    signers: null,
    fee: 0,
    agents: [],
    sent: [],
    fate: [],
    isDown: false,
    limit: 3,
    onTaken: () => {},
  });
  venue.refusal = undefined;
  venue.time = undefined;
  vi.stubGlobal('fetch', async (url: string, { body }: { body: string }) => {
    if (venue.isDown) throw new TypeError('Failed to fetch');
    const content = JSON.parse(body);
    if (url === 'https://api.hyperliquid.xyz/info') return Response.json(answer(content));
    expect(url).toBe('https://api.hyperliquid.xyz/exchange');
    expect(content.nonce).toBe(content.action.nonce);
    venue.sent.push(content.action);
    const fate = venue.fate.shift();
    if (fate === 'lost') throw new TypeError('Failed to fetch');
    const result = take(content.action, content.signature);
    if (fate === 'answer lost') throw new TypeError('Failed to fetch');
    return Response.json(result);
  });
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const prepare = (options: Partial<PrepareHyperliquidApprovals> = {}) =>
  prepareHyperliquidApprovals({ account: ACCOUNT, chainId: 1, apiWallet: { name: 'app', validUntil }, ...options });

/** What a wallet makes of the JSON that an app hands it (`eth_signTypedData_v4`). */
async function sign(prepared: PreparedHyperliquidApprovals, by = wallet) {
  const signatures: { fee?: string; apiWallet?: string } = {};
  for (const { kind, typedData } of prepared.requests) {
    const { domain, types, message, primaryType } = JSON.parse(JSON.stringify(typedData));
    const { EIP712Domain, ...signed } = types;
    expect(EIP712Domain.map(({ name }: { name: string }) => name)).toEqual(Object.keys(domain));
    expect(Object.keys(signed)).toEqual([primaryType]);
    signatures[kind] = await by.signTypedData(domain, signed, message);
  }
  return signatures;
}
/** Lets the waits between questions pass. */
async function settled<T>(promise: Promise<T>): Promise<T> {
  promise.catch(() => {});
  await vi.advanceTimersByTimeAsync(30_000);
  return promise;
}

describe('prepareHyperliquidApprovals', () => {
  it('has the fee and an API wallet approved, and returns what addAccount needs', async () => {
    const prepared = await prepare();
    expect(prepared.requests.map(({ kind }) => kind)).toEqual(['fee', 'apiWallet']);
    expect(venue.sent).toEqual([]);
    const { options, validUntil: until } = await settled(prepared.submit(await sign(prepared)));
    expect(computeAddress(options!.secret).toLowerCase()).toBe(options!.key);
    expect([options!.applicationId, until]).toEqual([ACCOUNT.toLowerCase(), validUntil]);
    expect([venue.fee, venue.agents]).toEqual([10, [{ name: 'app', address: options!.key, validUntil }]]);
    expect(JSON.stringify([venue.sent, prepared.requests])).not.toContain(options!.secret.slice(2));
    const [fee, agent] = venue.sent;
    expect(fee!.nonce).not.toBe(agent!.nonce);
  });

  // Hyperliquid reads the chain from `signatureChainId`, so a wallet may stay on whichever it is.
  it.each([1, 42161, 8453, 123456])('takes signatures for chain %i', async (chainId) => {
    const prepared = await prepare({ chainId });
    await settled(prepared.submit(await sign(prepared)));
    expect(venue.sent.map(({ signatureChainId }) => Number(signatureChainId))).toEqual([chainId, chainId]);
  });

  it('asks for the fee that the orders carry', async () => {
    const { requests } = await prepare({ apiWallet: undefined });
    expect(requests.map(({ typedData }) => typedData.message)).toEqual([
      {
        hyperliquidChain: 'Mainnet',
        maxFeeRate: DEFAULT_BUILDER_FEE_RATE,
        builder: TEALSTREET_BUILDER_ADDRESS_MAINNET.toLowerCase(),
        nonce: NOW,
      },
    ]);
  });

  it('skips what is approved already', async () => {
    venue.fee = 10;
    expect((await prepare()).requests.map(({ kind }) => kind)).toEqual(['apiWallet']);
    const nothing = await prepare({ apiWallet: undefined });
    expect(nothing.requests).toEqual([]);
    await expect(nothing.submit({})).resolves.toEqual({});
    // An approval of less than the fee is none.
    venue.fee = 5;
    expect((await prepare()).requests).toHaveLength(2);
  });

  it.each([
    ['noDeposit', { role: 'missing' }],
    ['multisig', { signers: { authorizedUsers: [], threshold: 2 } }],
    ['notAWallet', { role: 'subAccount' }],
    ['notAWallet', { role: 'vault' }],
    ['notAWallet', { role: 'agent' }],
    ['unreachable', { isDown: true }],
  ])('asks for no signature: %s, %o', async (code, state) => {
    Object.assign(venue, state);
    await expect(prepare()).rejects.toMatchObject({ code });
  });

  it.each([
    ['an empty name', { name: '', validUntil }],
    ['a name that is too long', { name: 'seventeen letters', validUntil }],
    ['a name with an end of its own', { name: 'a valid_until 1', validUntil }],
    ['a time that has passed', { name: 'app', validUntil: NOW }],
    ['more than 180 days', { name: 'app', validUntil: NOW + 181 * DAY }],
  ])('refuses %s', async (_, apiWallet) => {
    await expect(prepare({ apiWallet })).rejects.toThrow(TypeError);
  });

  describe('with API wallets that exist', () => {
    const other = (name: string, until = NOW + DAY) => ({ name, address: stranger.address, validUntil: until });
    const named = (apiWallet: object) => prepare({ apiWallet: { name: 'app', validUntil, ...apiWallet } });

    it('replaces one of the same name only when told to', async () => {
      venue.agents = [other('app')];
      await expect(prepare()).rejects.toMatchObject({ code: 'nameTaken', apiWallets: [other('app')] });
      const prepared = await named({ replaces: other('app') });
      const { options } = await settled(prepared.submit(await sign(prepared)));
      expect(venue.agents).toEqual([{ name: 'app', address: options!.key, validUntil }]);
    });

    it.each([3, 5])('asks to replace one only once Hyperliquid refuses a new one: it allows %i', async (limit) => {
      venue.limit = limit;
      venue.agents = Array.from({ length: limit - 1 }, (_, i) => other(`device ${i}`));
      const fits = await prepare();
      await settled(fits.submit(await sign(fits)));
      expect(venue.agents).toHaveLength(limit);

      venue.sent = [];
      const full = [...venue.agents];
      const prepared = await named({ name: 'one more' });
      const signatures = await sign(prepared);
      const error = {
        code: 'noFreeApiWallet',
        apiWallets: full,
        message: expect.stringMatching(/needs a second signature: the first one is used up and is not sent again\.$/),
      };
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
      expect([venue.sent.length, venue.agents]).toEqual([1, full]);

      const again = await named({ name: 'one more', replaces: full[1] });
      expect(again.requests.map(({ kind }) => kind)).toEqual(['apiWallet']);
      const { options } = await settled(again.submit(await sign(again)));
      expect(venue.agents).toHaveLength(limit);
      expect(venue.agents.at(-1)).toEqual({ name: full[1]!.name, address: options!.key, validUntil });
      expect(new Set(venue.sent.map(({ nonce }) => nonce)).size).toBe(2);
    });

    it('asks again when the chosen one is gone and there is still no room', async () => {
      venue.agents = ['one', 'two', 'three'].map((name) => other(name));
      const prepared = await named({ replaces: other('gone') });
      await expect(settled(prepared.submit(await sign(prepared)))).rejects.toMatchObject({
        code: 'noFreeApiWallet',
        apiWallets: venue.agents,
      });
    });

    it.each([
      ['Too many requests', 'refused'],
      ['User has too many extra agents pending', 'refused'],
      ['too many extra agents. The limit is twelve', 'noFreeApiWallet'],
    ])('reads the refusal "%s" as %s', async (words, code) => {
      venue.fee = 10;
      venue.agents = [other('one')];
      const prepared = await prepare();
      venue.refusal = words;
      await expect(settled(prepared.submit(await sign(prepared)))).rejects.toMatchObject({ code });
    });

    it('calls a lost answer unclear even if all are in use, and ends the signature once it was refused', async () => {
      venue.fee = 10;
      venue.agents = ['one', 'two', 'three'].map((name) => other(name));
      const prepared = await prepare();
      const signatures = await sign(prepared);
      venue.fate = ['answer lost'];
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({ code: 'unclear' });
      // Hyperliquid has seen it, and does not show it.
      const error = { code: 'refused', message: expect.stringContaining('duplicate nonce') };
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
      expect(venue.sent).toHaveLength(2);
    });

    it('reads the refusal of a second try whose first one never arrived', async () => {
      venue.fee = 10;
      venue.agents = ['one', 'two', 'three'].map((name) => other(name));
      const prepared = await prepare();
      const signatures = await sign(prepared);
      venue.fate = ['lost'];
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({ code: 'unclear' });
      venue.sent = [];
      await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({ code: 'noFreeApiWallet' });
    });

    it('counts one that has ended for as long as it is listed, and offers it first', async () => {
      venue.fee = 10;
      venue.agents = [other('one'), other('two'), other('old', NOW - 1)];
      const offered = [
        { ...other('old', NOW - 1), hasEnded: true },
        { ...other('one'), hasEnded: false },
        { ...other('two'), hasEnded: false },
      ];
      expect((await readHyperliquidApprovals(ACCOUNT)).apiWallets).toEqual(offered);
      const prepared = await prepare();
      const refused = settled(prepared.submit(await sign(prepared)));
      await expect(refused).rejects.toMatchObject({ code: 'noFreeApiWallet', apiWallets: offered });
      expect(venue.agents).toHaveLength(3);

      const again = await named({ replaces: offered[0] });
      const { options } = await settled(again.submit(await sign(again)));
      expect(venue.agents.map(({ name }) => name)).toEqual(['one', 'two', 'old']);
      expect(venue.agents[2]!.address).toBe(options!.key);
    });

    it('does not count one that has ended and is gone from the list', async () => {
      venue.fee = 10;
      venue.agents = [other('one'), other('two'), other('old', NOW - 1)];
      const prepared = await named({ replaces: other('old', NOW - 1) });
      const signatures = await sign(prepared);
      venue.agents.pop();
      await settled(prepared.submit(signatures));
      expect(venue.agents.map(({ name }) => name)).toEqual(['one', 'two', 'old']);
      // Chosen, but gone before the messages are made: the new one keeps its own name.
      venue.agents = [other('one')];
      const { requests } = await named({ replaces: other('two') });
      expect(requests[0]!.typedData.message.agentName).toBe(`app valid_until ${validUntil}`);
    });

    it('does not replace one of the same name without being told, even if it has ended', async () => {
      venue.agents = [other('app', NOW - 1)];
      await expect(prepare()).rejects.toMatchObject({
        code: 'nameTaken',
        message: expect.stringContaining('has ended'),
        apiWallets: [{ name: 'app', hasEnded: true }],
      });
    });

    it("goes by Hyperliquid's time, not the device's", async () => {
      venue.time = NOW - 2 * DAY;
      venue.agents = [other('one', NOW - DAY)];
      expect((await readHyperliquidApprovals(ACCOUNT)).apiWallets).toMatchObject([{ name: 'one', hasEnded: false }]);
    });

    it('never offers one without a name', async () => {
      venue.agents = [other(''), other('one')];
      expect((await readHyperliquidApprovals(ACCOUNT)).apiWallets.map(({ name }) => name)).toEqual(['one']);
    });

    describe('and another device that connects meanwhile', () => {
      const elsewhere = (name: string) => ({ name, address: `0x${'3'.repeat(40)}`, validUntil: NOW + DAY });
      const isTaken = (approved: string) => ({
        code: 'nameTaken',
        apiWallets: [elsewhere('app')],
        message: `This account has another API wallet called "app". A new one with that name makes its key stop working.${approved}`,
      });

      it('replaces nothing that took the name after the messages were made', async () => {
        const prepared = await prepare();
        const signatures = await sign(prepared);
        venue.onTaken = () => (venue.agents = [elsewhere('app')]);
        const error = isTaken(' The fee is approved already, but no API wallet.');
        await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
        expect(venue.sent.map(({ type }) => type)).toEqual(['approveBuilderFee']);
        // Nor with a second try. New messages need the visitor's word, and only one signature.
        await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(error);
        venue.onTaken = () => {};
        const again = await named({ replaces: elsewhere('app') });
        expect(again.requests.map(({ kind }) => kind)).toEqual(['apiWallet']);
        const { options } = await settled(again.submit(await sign(again)));
        expect(venue.agents).toEqual([{ name: 'app', address: options!.key, validUntil }]);
      });

      it.each(['before the messages are made', 'before they are sent'])(
        'replaces only the one that the visitor saw, not another of that name: %s',
        async (when) => {
          venue.fee = 10;
          venue.agents = [other('app')];
          const take = () => (venue.agents = [elsewhere('app')]);
          if (when === 'before the messages are made') {
            take();
            await expect(named({ replaces: other('app') })).rejects.toMatchObject(isTaken(''));
          } else {
            const prepared = await named({ replaces: other('app') });
            const signatures = await sign(prepared);
            take();
            await expect(settled(prepared.submit(signatures))).rejects.toMatchObject(isTaken(''));
          }
          expect(venue.sent).toEqual([]);
          expect(venue.agents).toEqual([elsewhere('app')]);
        },
      );

      it('stops when the last free place is gone', async () => {
        venue.agents = [other('one'), other('two')];
        const prepared = await prepare();
        const signatures = await sign(prepared);
        venue.agents.push(elsewhere('three'));
        await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({
          code: 'noFreeApiWallet',
          message: expect.stringContaining('The fee is approved already, but no API wallet.'),
        });
        expect(venue.sent.map(({ type }) => type)).toEqual(['approveBuilderFee', 'approveAgent']);
        expect(venue.agents).toHaveLength(3);
      });

      it('goes on with the same signatures if it could not read the names', async () => {
        const prepared = await prepare();
        const signatures = await sign(prepared);
        venue.onTaken = () => {
          let asked = 0;
          const real = fetch;
          vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
            if (String(init.body).includes('extraAgents') && ++asked === 1) throw new TypeError('Failed to fetch');
            return real(url, init);
          });
          venue.onTaken = () => {};
        };
        await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({ code: 'unclear' });
        expect(venue.sent).toHaveLength(1);
        await settled(prepared.submit(signatures));
        expect(venue.sent.map(({ type }) => type)).toEqual(['approveBuilderFee', 'approveAgent']);
      });
    });
  });
});

describe('submit', () => {
  it('sends nothing unless this account signed all of it', async () => {
    const prepared = await prepare();
    const signatures = await sign(prepared);
    const others = await sign(prepared, stranger);
    const cases = [
      [{ fee: signatures.fee }, 'signatureMissing'],
      [{ apiWallet: signatures.apiWallet }, 'signatureMissing'],
      [{ ...signatures, apiWallet: others.apiWallet }, 'wrongSigner'],
      [{ ...signatures, apiWallet: signatures.fee }, 'wrongSigner'],
      [{ ...signatures, apiWallet: `0x${'ab'.repeat(300)}` }, 'unreadableSignature'],
    ] as const;
    for (const [given, code] of cases) await expect(prepared.submit(given)).rejects.toMatchObject({ code });
    expect(venue.sent).toEqual([]);
  });

  it("passes Hyperliquid's words on, and never sends refused signatures again", async () => {
    const prepared = await prepare();
    const signatures = await sign(prepared);
    venue.refusal = 'Too many agents.';
    await expect(prepared.submit(signatures)).rejects.toMatchObject({
      code: 'refused',
      message: 'Hyperliquid refused: Too many agents.',
    });
    venue.refusal = undefined;
    venue.sent = [];
    // The test network counts a refused nonce as used.
    await expect(prepared.submit(signatures)).rejects.toMatchObject({ code: 'refused' });
    expect(venue.sent).toEqual([]);
    const again = await prepare();
    await settled(again.submit(await sign(again)));
    expect(venue.sent).toHaveLength(2);
  });

  it('says so when the money left in between', async () => {
    const prepared = await prepare();
    venue.role = 'missing';
    await expect(prepared.submit(await sign(prepared))).rejects.toMatchObject({ code: 'noDeposit' });
  });

  it('finds an approval whose answer got lost', async () => {
    const prepared = await prepare();
    venue.fate = ['answer lost', 'answer lost'];
    await expect(settled(prepared.submit(await sign(prepared)))).resolves.toMatchObject({ validUntil });
    expect(venue.sent).toHaveLength(2);
  });

  it('asks what is approved before it sends one again', async () => {
    const prepared = await prepare();
    const signatures = await sign(prepared);
    venue.fate = ['lost'];
    await expect(settled(prepared.submit(signatures))).rejects.toMatchObject({ code: 'unclear' });
    // It arrives late, after the page gave up.
    venue.fee = 10;
    venue.sent = [];
    await settled(prepared.submit(signatures));
    expect(venue.sent.map(({ type }) => type)).toEqual(['approveAgent']);
  });
});
