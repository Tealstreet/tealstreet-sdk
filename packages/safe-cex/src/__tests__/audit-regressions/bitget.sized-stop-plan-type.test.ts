import { describe, expect, it, vi } from 'vitest';

import { ENDPOINTS } from '../../exchanges/bitget/bitget.types';
import { FrameStore } from '../../store/frameStore';
import { MarginType, OrderSide, OrderType, PositionMode, PositionSide } from '../../types';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { BitgetExchange } from '../reference/bitget/bitget.exchange';
import { BitgetInverseExchange } from '../reference/bitget/bitgetinverse.exchange';

const market = {
  reduceOnlyMarket: true,
  id: 'TRXUSDT',
  symbol: 'TRXUSDT',
  base: 'TRX',
  quote: 'USDT',
  active: true,
  precision: { amount: 1, price: 0.00001 },
  limits: { amount: { min: 1, max: 1000000 }, leverage: { min: 1, max: 100 } },
};

const openPosition = {
  id: 'TRXUSDT:long',
  symbol: 'TRXUSDT',
  side: PositionSide.Long,
  entryPrice: 0.34,
  notional: 34,
  leverage: 10,
  unrealizedPnl: 0,
  realizedPnl: 0,
  contracts: 100,
  liquidationPrice: null,
  positionMode: PositionMode.OneWay,
  marginType: MarginType.Cross,
} as any;

const buildExchange = () => {
  const exchange = new BitgetExchange('bitget', { key: 'k', secret: 's', passphrase: 'p' }, new FrameStore());
  applyReferenceFixture(
    exchange.store,
    { markets: [market] as any },
    exchange.store.markets.map((row) => row.symbol),
  );
  // Real batch placement lazily detects the account type. Keep these Classic
  // fixtures off the network while exercising that detection path.
  vi.spyOn(exchange.xhr, 'get').mockResolvedValue({ data: { code: '40084', msg: 'Classic Account mode' } });
  vi.spyOn(exchange as any, 'getOrFetchPositionMode').mockResolvedValue(PositionMode.OneWay);
  return exchange;
};

const sizedStop = {
  symbol: 'TRXUSDT',
  type: OrderType.StopLoss,
  side: OrderSide.Sell,
  amount: 30,
  price: 0.33509,
  reduceOnly: true,
};

describe('audit regression: Bitget sized stop plan type', () => {
  it('keeps a sized stop sized when the position is only reachable over REST', async () => {
    // The hosted-mode mirror executes order writes without ever start()ing, so
    // store.positions is empty. This used to downgrade the stop to pos_loss and
    // drop `size` entirely, so the UI rendered it as "Full Position".
    const exchange = buildExchange();
    const fetchOpenPositions = vi.fn().mockResolvedValue([openPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
    expect(fetchOpenPositions).toHaveBeenCalledTimes(1);
  });

  it('caches the REST snapshot across stops instead of refetching per order', async () => {
    const exchange = buildExchange();
    const fetchOpenPositions = vi.fn().mockResolvedValue([openPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    await Promise.all([
      exchange.formatAlgoOrder(sizedStop as any),
      exchange.formatAlgoOrder({ ...sizedStop, type: OrderType.TakeProfit, price: 0.4 } as any),
    ]);

    expect(fetchOpenPositions).toHaveBeenCalledTimes(1);
  });

  it('still fetches when the store holds only other symbols', async () => {
    // The worker streams positions into the mirror, so a store carrying an
    // unrelated symbol looks loaded while the one being stopped is absent.
    const exchange = buildExchange();
    applyReferenceFixture(
      exchange.store,
      {
        positions: [{ ...openPosition, id: 'BTCUSDT:long', symbol: 'BTCUSDT' }] as any,
      },
      exchange.store.markets.map((row) => row.symbol),
    );
    const fetchOpenPositions = vi.fn().mockResolvedValue([openPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(fetchOpenPositions).toHaveBeenCalledTimes(1);
    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it('sizes a stop protecting a short when the store only holds a stale long', async () => {
    // Observed live: 4 buy-side stops went out as pos_loss while sell-side ones
    // on the same symbol were correctly sized. A symbol-only store check looked
    // satisfied by the leftover long row, so the short that would justify the
    // sized stop was never fetched.
    const exchange = buildExchange();
    applyReferenceFixture(
      exchange.store,
      { positions: [{ ...openPosition, contracts: 0 }] as any },
      exchange.store.markets.map((row) => row.symbol),
    );
    const shortPosition = {
      ...openPosition,
      id: 'TRXUSDT:short',
      side: PositionSide.Short,
      contracts: 100,
    };
    const fetchOpenPositions = vi.fn().mockResolvedValue([shortPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    // Buy-side stop => protects a SHORT position.
    const payload = await exchange.formatAlgoOrder({ ...sizedStop, side: OrderSide.Buy } as any);

    expect(fetchOpenPositions).toHaveBeenCalledTimes(1);
    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it('skips the fetch when the store already answers for that exact side', async () => {
    const exchange = buildExchange();
    applyReferenceFixture(
      exchange.store,
      { positions: [openPosition] as any },
      exchange.store.markets.map((row) => row.symbol),
    );
    const fetchOpenPositions = vi.fn().mockResolvedValue([]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(fetchOpenPositions).not.toHaveBeenCalled();
    expect(payload.planType).toBe('loss_plan');
  });

  it('keeps a whole-position stop sized when the request overshoots by less than a lot', async () => {
    // A "close everything" stop derived from a percentage lands at 30.34 on a
    // 30-contract position. The size actually POSTed is adjust(30.34, 1) = 30,
    // which fits — but comparing the RAW amount against contracts failed and
    // downgraded it to pos_loss. Observed live as 4 such stops in one run.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 30 }]);

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 30.341646 } as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it('clamps to the position instead of downgrading when the sent size exceeds it', async () => {
    // Bitget rejects an oversized loss_plan, but silently converting a stop the
    // user deliberately sized into a whole-position one is the worse failure.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 30 }]);

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 45 } as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it('clamps a one-lot overshoot rather than dropping the size', async () => {
    // The live failure: price drift between opening the position and sizing the
    // stop asked for 31 against a 30-contract long, and the whole stop became a
    // full-position one (e2e run 31353474704).
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 30 }]);

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 31 } as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it('floors the clamp to the lot so it cannot round back above the position', async () => {
    // `adjust` rounds to NEAREST, and position contracts come straight off the
    // venue unaligned — adjust(30.6, 1) would be 31, i.e. above the position.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 30.6 }]);

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 45 } as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('30');
  });

  it.each([
    [0.01, 0.29, 0.2934, '0.29'],
    [0.05, 1.15, 1.31, '1.15'],
    [0.1, 0.3, 0.44, '0.3'],
    [0.001, 99.999, 120, '99.999'],
  ])(
    'clamps exactly on a %p lot without dropping a whole lot to float error',
    async (step, contracts, requested, expected) => {
      // Math.floor(value / step) inherits IEEE division error — 0.29 / 0.01 is
      // 28.999999999999996, which floors to 0.28 and leaves a lot of the
      // position unstopped. Real bitget lots are fractional (ETH 0.01, XRP 0.1).
      const exchange = buildExchange();
      applyReferenceFixture(
        exchange.store,
        { markets: [{ ...market, precision: { amount: step, price: 0.00001 } }] as any },
        exchange.store.markets.map((row) => row.symbol),
      );
      exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts }]);

      const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: requested } as any);

      expect(payload.planType).toBe('loss_plan');
      expect(payload.size).toBe(expected);
    },
  );

  it('falls back to a full-position stop when the position is smaller than one lot', async () => {
    // Clamping dust to 0 would POST size "0", which is not a sized stop at all.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 0.4 }]);

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 30 } as any);

    expect(payload.planType).toBe('pos_loss');
    expect(payload.size).toBeUndefined();
  });

  it('does not cache an empty snapshot taken while flat', async () => {
    // placeOrders formats algo payloads before the entry order is placed, so a
    // bracket always takes one snapshot while flat. Caching it would downgrade
    // every sized stop for the rest of the TTL.
    const exchange = buildExchange();
    const fetchOpenPositions = vi.fn().mockResolvedValueOnce([]).mockResolvedValue([openPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    const flat = await exchange.formatAlgoOrder(sizedStop as any);
    expect(flat.planType).toBe('pos_loss');

    const filled = await exchange.formatAlgoOrder(sizedStop as any);
    expect(filled.planType).toBe('loss_plan');
    expect(filled.size).toBe('30');
    expect(fetchOpenPositions).toHaveBeenCalledTimes(2);
  });

  it('treats amount 0 as the full-position sentinel without any fetch', async () => {
    // amount === 0 is isFullStop's sentinel; sizing it from the position would
    // regress the "Full Position" display for every position-level TP/SL.
    const exchange = buildExchange();
    const fetchOpenPositions = vi.fn().mockResolvedValue([openPosition]);
    exchange.fetchOpenPositions = fetchOpenPositions;

    const payload = await exchange.formatAlgoOrder({ ...sizedStop, amount: 0 } as any);

    expect(payload.planType).toBe('pos_loss');
    expect(payload.size).toBeUndefined();
    expect(fetchOpenPositions).not.toHaveBeenCalled();
  });

  it('clamps down to a much smaller position rather than covering the whole of it', async () => {
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, contracts: 10 }]);

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('10');
  });

  it('still falls back to a full-position stop when the protected side is flat', async () => {
    // The only remaining reason to downgrade: there is genuinely nothing to size
    // against. A stale opposite-side row must not count.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([{ ...openPosition, side: PositionSide.Short }]);

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(payload.planType).toBe('pos_loss');
    expect(payload.size).toBeUndefined();
  });

  it('reports the downgrade when the snapshot fetch fails', async () => {
    // Degrading is deliberate (a throw would block the entry order in a
    // bracket), but it must not be silent — the stop covers the whole position
    // instead of the requested size.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockRejectedValue(new Error('network'));
    const emitAndLogError = vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => undefined as any);

    const payload = await exchange.formatAlgoOrder(sizedStop as any);

    expect(payload.planType).toBe('pos_loss');
    expect(emitAndLogError).toHaveBeenCalledWith(expect.stringContaining('full-position stop'));
  });

  it('resolves algo payloads before placing them in a batch', async () => {
    // placeOrders passed unresolved Promises into placeAlgoOrders, which read
    // planType off the Promise (undefined -> always the non-trailing endpoint)
    // and POSTed the Promise as the request body.
    const exchange = buildExchange();
    exchange.fetchOpenPositions = vi.fn().mockResolvedValue([openPosition]);
    const placeAlgoOrders = vi.fn().mockResolvedValue([]);
    exchange.placeAlgoOrders = placeAlgoOrders;
    exchange.placeOrderBatch = vi.fn().mockResolvedValue([]);

    await exchange.placeOrders([sizedStop] as any);

    expect(exchange.xhr.get).toHaveBeenCalledExactlyOnceWith(ENDPOINTS.ACCOUNT_SETTINGS_V3);
    const [payloads] = placeAlgoOrders.mock.calls[0];
    expect(payloads[0]).not.toBeInstanceOf(Promise);
    expect(payloads[0].planType).toBe('loss_plan');
    expect(payloads[0].size).toBe('30');
  });
});

describe('audit regression: Bitget cancel plan type after a partial close', () => {
  it('still computes loss_plan for a sized stop whose position has shrunk', async () => {
    // getCancelPlanType is synchronous and reads store.positions, so by cancel
    // time the position is often smaller than the size the stop was placed at.
    // Requiring contracts >= amount computed pos_loss for an order that was
    // placed as loss_plan, and bitget rejected the cancel.
    const exchange = buildExchange();
    applyReferenceFixture(
      exchange.store,
      { positions: [{ ...openPosition, contracts: 10 }] as any },
      exchange.store.markets.map((row) => row.symbol),
    );

    const [planType] = (exchange as any).selectPlanTypeAndAmount(
      { ...sizedStop, amount: 30 },
      exchange.store.positions,
    );

    expect(planType).toBe('loss_plan');
  });
});

describe.each(['classic', 'uta'] as const)('Bitget %s stop placed together with orders on the same side', (account) => {
  const isUta = account === 'uta';
  const entry = { symbol: 'TRXUSDT', type: OrderType.Market, side: OrderSide.Buy, amount: 20 };
  const sell = { ...entry, side: OrderSide.Sell, amount: 40 };
  const reduce = { ...sell, reduceOnly: true };
  const target = (amount: number) => ({ ...reduce, amount, type: OrderType.Limit, price: 0.4 });
  const stop = { ...sizedStop, amount: 120 };
  const refusal = { data: { code: '25225', msg: 'Insufficient available quantity in position' } };
  const balance = { data: { code: '43012', msg: 'Insufficient balance' } };
  const unproven = { data: { code: '40725', msg: 'timeout' } };
  const warned = (covered: number, missing: number) =>
    `Your TRXUSDT stop loss covers ${covered} TRX. The other ${missing} TRX has no stop loss. Check your position and add one if you need it.`;

  type Options = {
    position?: any;
    mode?: PositionMode;
    stopReplies?: any[];
    entryReply?: any;
    restingReply?: any;
  };
  /** Sends `orders`; `sent` lists every request in order: a stop's size, or "orders" with their sizes. */
  const place = async (orders: any[], contracts: number, options: Options = {}) => {
    const { position = {}, mode = PositionMode.OneWay, stopReplies = [], entryReply, restingReply } = options;
    const exchange = buildExchange();
    vi.spyOn(exchange as any, 'ensureAccountTypeDetected').mockResolvedValue(undefined);
    vi.spyOn(exchange as any, 'usesUtaRouting', 'get').mockReturnValue(isUta);
    vi.spyOn(exchange as any, 'getOrFetchPositionMode').mockResolvedValue(mode);
    vi.spyOn(exchange as any, 'getOrFetchMarginType').mockResolvedValue('crossed');
    vi.spyOn(exchange as any, 'schedulePrivateStreamWriteCheck').mockImplementation(() => undefined);
    vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => undefined as any);
    exchange.fetchOpenPositions = vi
      .fn()
      .mockResolvedValue(contracts > 0 ? [{ ...openPosition, contracts, ...position }] : []);
    const warnings: string[] = [];
    exchange.on('warning', (message: any) => warnings.push(message));
    const stops: any[] = [];
    const sent: string[] = [];
    vi.spyOn((exchange as any).unlimitedXHR, 'post').mockImplementation(async (url: any, body: any) => {
      if (url !== ENDPOINTS.UTA_PLACE_STRATEGY_ORDER && url !== ENDPOINTS.PLACE_ALGO_ORDER) {
        const rows = body.orderList ?? [body];
        sent.push(`orders ${rows.map((row: any) => row.size ?? row.qty).join(',')}`);
        if (entryReply && sent.length === 1) return entryReply;
        if (restingReply && stops.length > 0) return restingReply;
        const successList = rows.map((_: any, index: number) => ({ orderId: `order-${sent.length}-${index}` }));
        return { data: { code: '00000', data: { orderId: successList[0].orderId, successList, failureList: [] } } };
      }
      stops.push({ ...body });
      sent.push(isUta ? body.qty : body.size);
      const reply = stopReplies.shift() ?? { data: { code: '00000', data: { orderId: `stop-${stops.length}` } } };
      if (reply instanceof Error) throw reply;
      return reply;
    });
    const result = await exchange.placeOrders(orders).then(
      (ids: string[]) => ({ ids, error: undefined }),
      (error: Error) => ({ ids: undefined, error }),
    );
    return { ...result, warnings, stops, sent, sizes: stops.map((body) => (isUta ? body.qty : body.size)) };
  };
  const short = { side: PositionSide.Short, id: 'TRXUSDT:short' };
  const hedged = PositionMode.Hedged;

  it.each<[string, any[], number, string, Options?]>([
    ['covers the position plus the entry', [entry, stop], 100, '120'],
    ['never goes above that sum', [entry, { ...stop, amount: 500 }], 100, '120'],
    ['keeps a smaller size as asked', [entry, { ...stop, amount: 30 }], 100, '30'],
    ['adds up every entry', [entry, entry, { ...stop, amount: 500 }], 100, '140'],
    ['takes off what a reduce-only market order closes', [reduce, stop], 100, '60'],
    ['takes off a plain sell in one-way mode', [sell, stop], 100, '60'],
    ['covers what is left after a one-way flip', [{ ...entry, amount: 140 }, stop], 100, '40', { position: short }],
    ['ignores a sell that opens a short in hedge mode', [sell, stop], 100, '100', { mode: hedged }],
    ['covers an entry from flat', [entry, { ...stop, amount: 20 }], 0, '20'],
    ['keeps the position size on its own', [stop], 100, '100'],
  ])('%s', async (_name, orders, contracts, expected, options) => {
    const run = await place(orders, contracts, options);

    expect(run.error).toBeUndefined();
    expect(run.sizes).toEqual([expected]);
    expect(run.warnings).toEqual([]);
  });

  it.each([
    ['just under the position', [33, 33, 33]],
    ['exactly the position', [33, 33, 34]],
  ])('sends the full stop before resting targets that sum to %s', async (_name, sizes) => {
    const run = await place([...sizes.map(target), { ...stop, amount: 100 }], 100);

    expect(run.error).toBeUndefined();
    expect(run.sent).toEqual(['100', ...(isUta ? sizes.map((size) => `orders ${size}`) : [`orders ${sizes}`])]);
    expect(run.warnings).toEqual([]);
  });

  it.each([
    ['refused', refusal, 'Insufficient available quantity'],
    ['not confirmed', unproven, 'timeout'],
    ['lost', new Error('connection reset'), 'connection reset'],
  ])('still sends the resting targets once when the stop is %s, and reports it', async (_name, reply, message) => {
    const run = await place([target(40), { ...stop, amount: 100 }], 100, { stopReplies: [reply] });

    expect(run.sent).toEqual(['100', 'orders 40']);
    expect(run.error?.message).toContain(message);
  });

  it('reports a refused stop first, then a refused resting target', async () => {
    const run = await place([target(40), { ...stop, amount: 100 }], 100, {
      stopReplies: [refusal],
      restingReply: { data: { code: '43012', msg: 'Insufficient balance' } },
    });

    expect(run.sent).toEqual(['100', 'orders 40']);
    // A bare Classic batch refusal is not an error in this reference, so only the stop is reported.
    expect(run.error?.message).toBe(
      isUta
        ? 'TRXUSDT stop loss at 0.33509 not placed: Insufficient available quantity in position; TRXUSDT sell limit order at 0.4 not placed: Insufficient balance'
        : 'Insufficient available quantity in position',
    );
  });

  it('still sends the take profit behind a refused stop', async () => {
    const profit = { ...stop, type: OrderType.TakeProfit, amount: 100, price: 0.4 };
    const run = await place([{ ...stop, amount: 100 }, profit], 100, { stopReplies: [refusal] });

    expect(run.sent).toEqual(['100', '100']);
    expect(run.error?.message).toContain('Insufficient available quantity');
  });

  it.each([
    ['the size', refusal],
    ['the balance', balance],
  ])('places the position’s own size once, as a new order, when %s is refused', async (_name, reply) => {
    const run = await place([entry, stop], 100, { stopReplies: [reply] });

    expect(run.error).toBeUndefined();
    expect(run.sizes).toEqual(['120', '100']);
    expect(run.stops[1].clientOid).not.toBe(run.stops[0].clientOid);
    expect(run.ids).toContain('stop-2');
    expect(run.warnings).toEqual([warned(100, 20)]);
  });

  it.each([
    [
      'refused',
      refusal,
      'Your TRXUSDT stop loss was not placed, so 120 TRX has no stop loss. Check your position and add one.',
    ],
    [
      'unanswered',
      unproven,
      'We couldn’t confirm your TRXUSDT stop loss, so 120 TRX may have no stop loss. Check your open orders and position.',
    ],
  ])('says nothing covers the position when the smaller stop is %s', async (_name, reply, message) => {
    const run = await place([entry, stop], 100, { stopReplies: [refusal, reply] });

    expect(run.error).toBeDefined();
    expect(run.sizes).toEqual(['120', '100']);
    expect(run.warnings).toEqual([message]);
  });

  it.each([
    ['no answer', new Error('timeout')],
    ['a code that proves nothing', unproven],
  ])('sends nothing again after %s', async (_name, reply) => {
    const run = await place([entry, stop], 100, { stopReplies: [reply] });

    expect(run.error?.message).toBe('timeout');
    expect(run.sizes).toEqual(['120']);
    expect(run.warnings).toEqual([]);
  });

  it.runIf(!isUta)('leaves a refused entry out of the stop and the warning', async () => {
    const run = await place([entry, stop], 100, { entryReply: { data: { code: '40017', msg: 'refused' } } });

    expect(run.sizes).toEqual(['100']);
    expect(run.warnings).toEqual([]);
  });
});

describe('Bitget inverse stop placed together with an entry', () => {
  it('adds the entry to the position in USD contracts', async () => {
    const exchange = new BitgetInverseExchange(
      'bitgetinverse',
      { key: 'k', secret: 's', passphrase: 'p' },
      new FrameStore(),
    );
    const inverseMarket = { ...market, id: 'BTCUSD', symbol: 'BTCUSD', base: 'BTC', quote: 'USD', isInverse: true };
    applyReferenceFixture(
      exchange.store,
      { markets: [inverseMarket] as any },
      exchange.store.markets.map((row) => row.symbol),
    );
    vi.spyOn(exchange as any, 'getOrFetchPositionMode').mockResolvedValue(PositionMode.OneWay);
    exchange.fetchOpenPositions = vi
      .fn()
      .mockResolvedValue([{ ...openPosition, symbol: 'BTCUSD', contracts: 0.002, notional: 100 }]);
    const stop = { ...sizedStop, symbol: 'BTCUSD', amount: 500, price: 40000 };
    const entry = { symbol: 'BTCUSD', type: OrderType.Limit, side: OrderSide.Buy, amount: 20, price: 45000 };

    const payload = await exchange.formatAlgoOrder(stop as any, [entry] as any);

    expect(payload.planType).toBe('loss_plan');
    expect(payload.size).toBe('120');
  });
});
