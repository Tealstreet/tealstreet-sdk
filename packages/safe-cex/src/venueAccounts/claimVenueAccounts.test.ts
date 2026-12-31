import { describe, expect, it, vi } from 'vitest';

import type { VenueClaimEngine, VenueClaimerOptions, VenueClaimResponse, VenueClaimTarget } from './claimVenueAccounts';
import { createVenueAccountClaimer } from './claimVenueAccounts';

const ADDRESS = `0x${'ab'.repeat(20)}`;
const L1 = `0x${'cd'.repeat(20)}`;
const ME = 'auth0|me';

const engine = (options: Record<string, unknown>, userId?: string): VenueClaimEngine & { getAccount: ReturnType<typeof vi.fn> } => ({
  options: { testnet: false, ...options },
  getAccount: vi.fn().mockResolvedValue(userId === undefined ? undefined : { userId }),
});

const target = (exchange: VenueClaimTarget['exchange'], name: string, current: () => VenueClaimEngine | undefined): VenueClaimTarget => ({
  exchange,
  name,
  engine: current,
});

const setup = (answer: () => Promise<VenueClaimResponse> = async () => ({ status: 200 })) => {
  const post = vi.fn<VenueClaimerOptions['post']>(answer);
  const report = vi.fn();
  const claimer = createVenueAccountClaimer({ post, report });
  const context = { userSub: ME, isCurrent: () => true };
  return { post, report, claimer, context };
};

describe('createVenueAccountClaimer', () => {
  it("claims a Lighter account's index with the user's session precondition", async () => {
    const { post, claimer, context } = setup();
    const lighter = engine({ applicationId: '774210' });

    await claimer.claim([target('lighter', 'main', () => lighter)], context);

    expect(post).toHaveBeenCalledWith(
      { venue: 'lighter', venueAccountId: 'mainnet:774210', exchange: 'lighter', account: 'main' },
      ME,
    );
  });

  it('names the Robinhood chain, which numbers accounts independently of mainnet', async () => {
    const { post, claimer, context } = setup();
    const robinhood = engine({ applicationId: '57073' });

    await claimer.claim([target('lighter-robinhood', 'rh', () => robinhood)], context);

    expect(post.mock.calls[0]?.[0].venueAccountId).toBe('robinhood:57073');
  });

  it('resolves an L1-address account through the engine identity read, once per engine', async () => {
    const { post, claimer, context } = setup();
    const lighter = engine({ applicationId: L1 }, '123');

    await claimer.claim([target('lighter', 'l1', () => lighter)], context);
    await claimer.claim([target('lighter', 'l1', () => lighter)], context);

    expect(lighter.getAccount).toHaveBeenCalledTimes(1);
    expect(post).toHaveBeenCalledTimes(1);
    expect(post.mock.calls[0]?.[0].venueAccountId).toBe('mainnet:123');
  });

  it('skips an account whose engine changed during the identity read', async () => {
    const { post, claimer, context } = setup();
    const before = engine({ applicationId: L1 }, '123');
    let current: VenueClaimEngine | undefined = before;
    before.getAccount.mockImplementation(async () => {
      current = engine({ applicationId: L1 }, '999');
      return { userId: '123' };
    });

    await claimer.claim([target('lighter', 'l1', () => current)], context);

    expect(post).not.toHaveBeenCalled();
  });

  it('stops sending once the session that started the pass is gone', async () => {
    const { post, claimer } = setup();
    const lighter = engine({ applicationId: L1 }, '123');
    let current = true;
    lighter.getAccount.mockImplementation(async () => {
      current = false;
      return { userId: '123' };
    });

    await claimer.claim([target('lighter', 'l1', () => lighter)], { userSub: ME, isCurrent: () => current });

    expect(post).not.toHaveBeenCalled();
  });

  it('claims Hyperliquid wallets the same way, preferring the vault', async () => {
    const { post, claimer, context } = setup();
    const vault = `0x${'11'.repeat(20)}`;
    const hyperliquid = engine({ applicationId: ADDRESS, vault: vault.toUpperCase() });

    await claimer.claim([target('hyperliquid', 'hl', () => hyperliquid)], context);

    expect(post.mock.calls[0]?.[0]).toEqual({ venue: 'hyperliquid', venueAccountId: vault, exchange: 'hyperliquid', account: 'hl' });
  });

  it('claims once per user and account, however many passes run', async () => {
    const { post, claimer, context } = setup();
    const lighter = engine({ applicationId: '774210' });
    const targets = [target('lighter', 'main', () => lighter)];

    await claimer.claim(targets, context);
    await claimer.claim(targets, context);
    await claimer.claim(targets, { userSub: 'auth0|other', isCurrent: () => true });

    expect(post).toHaveBeenCalledTimes(2);
    expect(post.mock.calls[1]?.[1]).toBe('auth0|other');
  });

  it('joins a claim already in flight instead of sending it twice', async () => {
    let answer!: (response: VenueClaimResponse) => void;
    const { post, claimer, context } = setup(() => new Promise((resolve) => (answer = resolve)));
    const lighter = engine({ applicationId: '774210' });
    const targets = [target('lighter', 'main', () => lighter)];

    const first = claimer.claim(targets, context);
    const second = claimer.claim(targets, context);
    await Promise.resolve();
    answer({ status: 200 });
    await Promise.all([first, second]);

    expect(post).toHaveBeenCalledTimes(1);
  });

  it.each([401, 409, 503])('forgets a %i claim so the next pass retries, with one report per streak', async (status) => {
    const { post, report, claimer, context } = setup(async () => ({ status, code: status === 503 ? 'PGRST202' : undefined }));
    const lighter = engine({ applicationId: '774210' });
    const targets = [target('lighter', 'main', () => lighter)];

    await claimer.claim(targets, context);
    await claimer.claim(targets, context);

    expect(post).toHaveBeenCalledTimes(2);
    expect(report).toHaveBeenCalledTimes(1);
    expect(report).toHaveBeenCalledWith({
      kind: 'failed',
      exchange: 'lighter',
      account: 'main',
      status,
      ...(status === 503 ? { code: 'PGRST202' } : {}),
    });
  });

  it('forgets a network failure without throwing', async () => {
    const { post, report, claimer, context } = setup(async () => {
      throw new TypeError('fetch failed');
    });
    const lighter = engine({ applicationId: '774210' });

    await expect(claimer.claim([target('lighter', 'main', () => lighter)], context)).resolves.toBeUndefined();
    await claimer.claim([target('lighter', 'main', () => lighter)], context);

    expect(post).toHaveBeenCalledTimes(2);
    expect(report).toHaveBeenCalledWith({ kind: 'failed', exchange: 'lighter', account: 'main', status: 'network' });
  });

  it('does not repeat a malformed claim, which repeating cannot fix', async () => {
    const { post, claimer, context } = setup(async () => ({ status: 400 }));
    const lighter = engine({ applicationId: '774210' });

    await claimer.claim([target('lighter', 'main', () => lighter)], context);
    await claimer.claim([target('lighter', 'main', () => lighter)], context);

    expect(post).toHaveBeenCalledTimes(1);
  });

  it('reports a claimable account with no address once, and never puts an id in a report', async () => {
    const { post, report, claimer, context } = setup();
    const lighter = engine({ applicationId: L1 });

    await claimer.claim([target('lighter', 'l1', () => lighter)], context);
    await claimer.claim([target('lighter', 'l1', () => lighter)], context);

    expect(post).not.toHaveBeenCalled();
    expect(report).toHaveBeenCalledTimes(1);
    expect(report).toHaveBeenCalledWith({ kind: 'unresolved', exchange: 'lighter', account: 'l1' });
  });

  it('claims nothing for a testnet account, an unclaimable venue or an account with no engine', async () => {
    const { post, report, claimer, context } = setup();

    await claimer.claim(
      [
        target('lighter', 'test', () => engine({ applicationId: '5', testnet: true })),
        target('bybit', 'bybit', () => engine({ applicationId: '5' })),
        target('lighter', 'idle', () => undefined),
      ],
      context,
    );

    expect(post).not.toHaveBeenCalled();
    expect(report).not.toHaveBeenCalled();
  });
});
