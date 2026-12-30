import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { FrameStore } from '../../store/frameStore';
import { OrderStopTriggerType } from '../../types';
import { virtualClock } from '../../utils/virtualClock';
import { nativeFixture } from '../cutover/nativeFixture';
import { ApexOmniExchange } from '../reference/apexomni/apexomni.exchange';

vi.mock('zklink-web-sdk-alpha', () => ({}));
vi.mock('../reference/apexomni/zklink/signer/utils', () => ({ initSdk: vi.fn() }));

const NOW = 1_700_000_000_123;
const row = (filled = 6, status = 'OPEN', updatedAt = NOW) => ({
  id: 'parent',
  symbol: 'BTC-USDT',
  side: 'BUY',
  type: 'LIMIT',
  status,
  size: '10',
  price: '60000',
  cumSuccessFillSize: `${filled}`,
  openSlParam: { clientOrderId: 'own-sl', triggerPrice: '50000', triggerPriceType: 'INDEX' },
  openTpParams: { clientOrderId: 'own-tp', triggerPrice: '65000', triggerPriceType: 'MARKET' },
  updatedAt,
});

const fixtureForTest = () => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      {
        markets: [
          {
            reduceOnlyMarket: true,
            id: 'BTC-USDT',
            symbol: 'BTCUSDT',
            base: 'BTC',
            quote: 'USDT',
            active: true,
            precision: { amount: 0.001, price: 0.1 },
            limits: { amount: { min: 0.001, max: 1000 }, leverage: { min: 1, max: 100 } },
          },
        ] as any,
      },
      store.markets.map((row) => row.symbol),
    ),
  );
  const exchange = new ApexOmniExchange(
    'apexomni' as any,
    { key: 'key', secret: 'secret', passphrase: 'passphrase' } as any,
    store,
  );
  const websocket = exchange.privateWebsocket;
  vi.spyOn(websocket, 'throttleFetchOrders').mockImplementation(() => undefined);
  websocket.handleOrderTopic([row()] as any, true);
  // What ApeX holds: separate legs go through `placeOrder`'s second argument, the replacement not.
  const legs: any[] = [];
  const venue = new Map<string, any>();
  const lost = new Set<string>();
  venue.set('own-sl', {
    id: 'own-sl',
    status: 'UNTRIGGERED',
    size: '10',
    triggerPrice: '50000',
    triggerPriceType: 'INDEX',
  });
  venue.set('own-tp', {
    id: 'own-tp',
    status: 'UNTRIGGERED',
    size: '10',
    triggerPrice: '65000',
    triggerPriceType: 'MARKET',
  });
  venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: '10' }]);
  const place = vi.fn(async (_order: any) => ['replacement']);
  vi.spyOn(exchange, 'placeOrder').mockImplementation(async (order: any, entry?: string, sent?: any) => {
    if (!entry) return place(order);
    const id = `leg-${legs.length + 1}`;
    sent(`client-${id}`, order.amount);
    legs.push({ ...order, id, entry, cancelled: post.mock.calls.length > 0 });
    const declined = venue.get(`decline ${order.type}`);
    if (declined) throw new Error(declined);
    const status = venue.get(`status ${id}`) ?? 'UNTRIGGERED';
    const leg = { id, clientOrderId: `client-${id}`, status, size: `${order.amount}` };
    if (!lost.has('never arrives')) venue.set(id, leg).set(`client-${id}`, leg);
    if (lost.size > 0) throw new Error('network');
    return [id];
  });
  const look = vi.fn(async (url: string, config: any): Promise<any> => {
    if (url === '/v3/account') return { data: { data: { positions: venue.get('positions') } } };
    if (url === '/v3/open-orders') return { data: { data: [...venue.values()].filter((leg) => leg.clientOrderId) } };
    return { data: { data: venue.get(config.params.id) ?? { id: '', status: '' } } };
  });
  exchange.xhr = { get: look } as any;
  let finish!: () => void;
  let fail!: (message?: string) => void;
  const removed: string[] = [];
  const post = vi.fn(
    (_url: string, body: any) =>
      new Promise((resolve, reject) => {
        if (venue.has(body.id)) {
          removed.push(body.id);
          venue.get(body.id).status = 'CANCELED';
          resolve({ data: { data: null } });
          return;
        }
        finish = () => resolve({ data: { data: null } });
        fail = (message = 'cancel failed') => reject(new Error(message));
      }),
  );
  exchange.unlimitedXHR = { post } as any;
  const warned = vi.fn();
  exchange.on('warning', warned);
  const start = async (id = 'parent', amount?: number) => {
    const order = store.orders.find((stored) => stored.id === id)!;
    const pending = exchange.updateOrder({
      order,
      update: { price: 59000, ...(amount === undefined ? {} : { amount }) },
    });
    await vi.waitFor(() => expect(post).toHaveBeenCalledTimes(1));
    expect(store.orders).toHaveLength(0);
    return { pending };
  };
  const fill = (createdAt = NOW + 1, size = 1) =>
    websocket.handleFillTopic([
      {
        id: 'execution',
        orderId: 'parent',
        symbol: 'BTC-USDT',
        side: 'BUY',
        size: `${size}`,
        price: '60000',
        fee: '0',
        createdAt,
      },
    ] as any);
  return {
    exchange,
    store,
    websocket,
    place,
    legs,
    look,
    post,
    start,
    fill,
    finish: () => finish(),
    fail: (message?: string) => fail(message),
    venue,
    lost,
    removed,
    warned,
  };
};

type Fixture = ReturnType<typeof fixtureForTest>;
const edit = (fixture: Fixture) =>
  fixture.exchange.updateOrder({
    order: fixture.store.orders.find((stored) => stored.id === 'parent')!,
    update: { price: 59000 },
  });
/** Time passes, and the stream has sent the order's row again. */
const holdPosition = (fixture: Fixture, later: number) => {
  vi.mocked(virtualClock.getCurrentTimeMs).mockReturnValue(NOW + later);
  fixture.websocket.handleOrderTopic([row(6, 'OPEN', NOW + later)] as any);
};

describe('ApeX Omni partial-fill cancellation and replacement', () => {
  beforeEach(() => vi.spyOn(virtualClock, 'getCurrentTimeMs').mockReturnValue(NOW));
  afterEach(() => vi.restoreAllMocks());

  it.each([{}, { price: NaN }, { price: Infinity }, { price: 0 }, { amount: 0 }])(
    'rejects unchanged or invalid amendments before cancellation: %s',
    async (update) => {
      const fixture = fixtureForTest();
      const order = fixture.store.orders.find((stored) => stored.id === 'parent')!;
      await expect(fixture.exchange.updateOrder({ order, update } as any)).rejects.toThrow();
      expect(fixture.post).not.toHaveBeenCalled();
      expect(fixture.store.orders).toHaveLength(3);
    },
  );

  it.each(['parent', 'parent__take_profit'])(
    'replaces only the unfilled four units and preserves siblings for %s',
    async (id) => {
      const fixture = fixtureForTest();
      const { pending } = await fixture.start(id);
      fixture.finish();
      await expect(pending).resolves.toEqual(['replacement']);
      expect(fixture.place).toHaveBeenCalledWith(
        expect.objectContaining({
          amount: 4,
          price: id === 'parent' ? 59000 : 60000,
          stopLoss: 50000,
          takeProfit: id === 'parent' ? 65000 : 59000,
          slTriggerType: OrderStopTriggerType.IndexPrice,
          tpTriggerType: OrderStopTriggerType.LastPrice,
        }),
      );
      expect(fixture.place.mock.calls[0][0].clientOrderId).toBeUndefined();
    },
  );

  it.each([true, false])('counts cumulative and execution updates once when fill-first is %s', async (fillFirst) => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    if (fillFirst) fixture.fill();
    fixture.websocket.handleOrderTopic([row(7, 'OPEN', NOW + 1)] as any);
    if (!fillFirst) fixture.fill();
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 3 }));
  });

  it('uses an observed cancellation total even though cancellation already removed the order', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.websocket.handleOrderTopic([row(8, 'CANCELED')] as any);
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 2 }));
  });

  it('adds a distinct execution that occurs after a cumulative report', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.websocket.handleOrderTopic([row(7, 'OPEN', NOW + 1)] as any);
    fixture.fill(NOW + 2);
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 2 }));
  });

  it('does not subtract a delayed execution already included in the baseline fill', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.fill(NOW - 1, 6);
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 4 }));
  });

  it('counts a new genuine fill even when older synthetic coverage is still outstanding', async () => {
    const fixture = fixtureForTest();
    fixture.websocket.handleOrderTopic([row(7)] as any);
    const { pending } = await fixture.start();
    fixture.fill(NOW + 1);
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 2 }));
  });

  it.each(['order', 'fill'])('does not replace after a full fill observed through the %s topic', async (topic) => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    if (topic === 'order') fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
    else fixture.fill(NOW + 1, 4);
    fixture.finish();
    await expect(pending).resolves.toEqual([]);
    expect(fixture.place).not.toHaveBeenCalled();
  });

  it('preserves an explicit replacement amount after additional fills', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start('parent', 2.5);
    fixture.websocket.handleOrderTopic([row(7)] as any);
    fixture.finish();
    await pending;
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 2.5 }));
  });

  it('does not replace after cancellation fails', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    const rejected = expect(pending).rejects.toThrow('cancel failed');
    fixture.fail();
    await rejected;
    expect(fixture.place).not.toHaveBeenCalled();
  });

  it.each([
    ['parent', undefined, 50000],
    ['parent', 12, 50000],
    ['parent__stop_loss', undefined, 59000],
  ])('editing an ApeX order keeps the stop for the part that already filled: %s %s', async (id, amount, stop) => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start(id, amount);
    expect(fixture.legs).toEqual([
      expect.objectContaining({ type: 'stop_market', side: 'sell', amount: 6, price: stop, triggerPrice: stop }),
      expect.objectContaining({ type: 'take_profit_market', side: 'sell', amount: 6, price: 65000 }),
    ]);
    expect(fixture.legs.every((leg) => leg.reduceOnly && !leg.cancelled)).toBe(true);
    fixture.finish();
    await expect(pending).resolves.toEqual(['replacement']);
  });

  it.each([
    ['CANCELED', /declined a separate stop for the 6 BTC already filled/],
    ['PENDING', /wasn’t confirmed and may still be open/],
  ])('waits until the separate stop is proven: %s', async (status, text) => {
    vi.useFakeTimers();
    try {
      const fixture = fixtureForTest();
      fixture.look.mockImplementation(async (url, config) => ({
        data: {
          data:
            url === '/v3/account' ? { positions: fixture.venue.get('positions') } : { id: config.params.id, status },
        },
      }));
      const failed = expect(edit(fixture)).rejects.toThrow(text);
      await vi.runAllTimersAsync();
      await failed;
      expect(fixture.post).not.toHaveBeenCalled();
      expect(fixture.place).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    ['found', 1],
    ['never arrives', 2],
  ])('finds out what an earlier edit left before placing again: %s', async (left, stops) => {
    const fixture = fixtureForTest();
    fixture.lost.add(left);
    await expect(edit(fixture)).rejects.toThrow(/wasn’t confirmed and may still be open/);
    if (left === 'never arrives') await expect(edit(fixture)).rejects.toThrow(/may still be open/);
    expect(fixture.legs).toHaveLength(1);
    fixture.lost.clear();
    holdPosition(fixture, 9000);
    const { pending } = await fixture.start();
    fixture.finish();
    await pending;
    expect(fixture.legs.filter((leg) => leg.type === 'stop_market')).toHaveLength(stops);
    expect(fixture.legs.filter((leg) => leg.type === 'take_profit_market')).toHaveLength(1);
  });

  it('removes a separate stop at the old price once the new one is proven', async () => {
    const fixture = fixtureForTest();
    fixture.venue.set('decline take_profit_market', '[10002] refused');
    await expect(edit(fixture)).rejects.toThrow(
      /^Your BTCUSDT order was not changed: ApeX declined a separate take profit /,
    );
    expect(fixture.warned.mock.calls.map(([text]) => text)).toEqual([
      'Your BTCUSDT order was not changed. A separate stop for the 6 BTC already filled was placed and stays.',
    ]);
    fixture.venue.delete('decline take_profit_market');
    const order = fixture.store.orders.find((stored) => stored.id === 'parent__stop_loss')!;
    const pending = fixture.exchange.updateOrder({ order, update: { price: 51000 } });
    await vi.waitFor(() => expect(fixture.post).toHaveBeenCalledTimes(2));
    expect(fixture.removed).toEqual(['leg-1']);
    expect(fixture.legs.map((leg) => leg.price)).toEqual([50000, 65000, 51000, 65000]);
    fixture.finish();
    await pending;
  });

  it.each([false, true])('keeps only the order’s own legs after a whole fill (cancel refused: %s)', async (refused) => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    if (refused) {
      fixture.venue.set('parent', { id: 'parent', status: 'FILLED', size: '10' });
      fixture.fail('[10002] refused');
    } else {
      fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
      fixture.finish();
    }
    await expect(pending).resolves.toEqual([]);
    expect(fixture.removed).toEqual(['leg-1', 'leg-2']);
    expect(fixture.place).not.toHaveBeenCalled();
  });

  it('covers a whole fill with separate legs when the order’s own are not proven', async () => {
    vi.useFakeTimers();
    try {
      const fixture = fixtureForTest();
      fixture.venue.delete('own-sl');
      fixture.venue.delete('own-tp');
      const { pending } = await fixture.start();
      fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
      fixture.finish();
      await vi.runAllTimersAsync();
      await expect(pending).resolves.toEqual([]);
      expect(fixture.removed).toEqual([]);
      expect(fixture.legs.map((leg) => [leg.type, leg.amount])).toEqual([
        ['stop_market', 6],
        ['take_profit_market', 6],
        ['stop_market', 4],
        ['take_profit_market', 4],
      ]);
      expect(fixture.warned.mock.calls.map(([text]) => text)).toEqual([
        expect.stringContaining('A separate stop at 50000 for 10 BTC is still open'),
        expect.stringContaining('A separate take profit at 65000 for 10 BTC is still open'),
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('tells what stays when the cancel is refused and the order still stands', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.venue.set('parent', { id: 'parent', status: 'OPEN', size: '10' });
    const failed = expect(pending).rejects.toThrow('[10002] refused');
    fixture.fail('[10002] refused');
    await failed;
    const stays = (what: string) =>
      `Your BTCUSDT order was not changed. A separate ${what} for the 6 BTC already filled was placed and stays.`;
    expect(fixture.warned.mock.calls).toEqual([[stays('stop')], [stays('take profit')]]);
    fixture.warned.mockClear();
    // It fills later: only a command may cancel, so the user is told, once.
    (fixture.websocket as any).terminalOrderIds.delete('parent');
    fixture.exchange.recentlyCancelledOrders.clear();
    fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
    expect(fixture.warned.mock.calls.map(([text]) => text)).toEqual([
      expect.stringContaining('A separate stop at 50000 for 6 BTC is still open'),
      expect.stringContaining('A separate take profit at 65000 for 6 BTC is still open'),
    ]);
  });

  it('refuses the edit when the filled part is too small for its own stop', async () => {
    const fixture = fixtureForTest();
    fixture.websocket.handleOrderTopic([{ ...row(6), cumSuccessFillSize: '0.0005' }] as any);
    await expect(edit(fixture)).rejects.toThrow('the 0.0005 BTC already filled is too small for its own stop.');
    fixture.websocket.handleOrderTopic([row(6)] as any);
    expect(fixture.legs).toHaveLength(0);
    expect(fixture.post).not.toHaveBeenCalled();
  });

  it.each([[[]], [[{ symbol: 'BTC-USDT', side: 'SHORT', size: '4' }]]])(
    'edits without separate legs once the filled part was closed: %j',
    async (positions) => {
      const fixture = fixtureForTest();
      holdPosition(fixture, 0);
      vi.mocked(virtualClock.getCurrentTimeMs).mockReturnValue(NOW + 6000);
      fixture.venue.set('positions', positions);
      const { pending } = await fixture.start();
      fixture.finish();
      await expect(pending).resolves.toEqual(['replacement']);
      expect(fixture.legs).toHaveLength(0);
    },
  );

  it('never places a separate leg larger than the position, and names its order', async () => {
    const fixture = fixtureForTest();
    vi.mocked(virtualClock.getCurrentTimeMs).mockReturnValue(NOW + 6000);
    fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: '2' }]);
    const { pending } = await fixture.start();
    fixture.finish();
    await pending;
    expect(fixture.legs.map((leg) => [leg.amount, leg.entry])).toEqual([
      [2, 'parent'],
      [2, 'parent'],
    ]);
  });

  it('refuses the edit when the positions cannot be read', async () => {
    const fixture = fixtureForTest();
    fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG' }]);
    await expect(edit(fixture)).rejects.toThrow(
      'Your BTCUSDT order was not changed because your positions couldn’t be read. Try again.',
    );
    expect(fixture.legs).toHaveLength(0);
    expect(fixture.post).not.toHaveBeenCalled();
  });

  it('is no success when the order filled before its stop could move, and names both stops', async () => {
    const fixture = fixtureForTest();
    const order = fixture.store.orders.find((stored) => stored.id === 'parent__stop_loss')!;
    const pending = fixture.exchange.updateOrder({ order, update: { price: 51000 } });
    await vi.waitFor(() => expect(fixture.post).toHaveBeenCalledTimes(1));
    const failed = expect(pending).rejects.toThrow(
      'Your BTCUSDT order filled completely before the change. ApeX’s stop at 50000 is still there, and a separate stop at 51000 for 6 BTC is there too.',
    );
    fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
    fixture.finish();
    await failed;
    // The take profits agree, so only ours goes.
    expect(fixture.removed).toEqual(['leg-2']);
  });

  it('keeps both stops when only the trigger source came too late', async () => {
    const fixture = fixtureForTest();
    fixture.venue.get('own-sl').triggerPriceType = 'MARKET';
    const { pending } = await fixture.start();
    const failed = expect(pending).rejects.toThrow(
      'ApeX’s stop at 50000 is still there, and a separate stop at 50000 for 6 BTC is there too.',
    );
    fixture.websocket.handleOrderTopic([row(10, 'FILLED')] as any);
    fixture.finish();
    await failed;
    expect(fixture.removed).toEqual(['leg-2']);
  });

  it.each([true, false])('gives a later fill its own stop after the moved one fired (at once: %s)', async (atOnce) => {
    const fixture = fixtureForTest();
    if (atOnce) fixture.venue.set('status leg-1', 'FILLED');
    const order = fixture.store.orders.find((stored) => stored.id === 'parent__stop_loss')!;
    const pending = fixture.exchange.updateOrder({ order, update: { price: 51000 } });
    await vi.waitFor(() => expect(fixture.post).toHaveBeenCalledTimes(1));
    fixture.venue.get('leg-1').status = 'FILLED';
    fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: '2' }]);
    fixture.websocket.handleOrderTopic([row(8, 'CANCELED')] as any);
    fixture.finish();
    await expect(pending).resolves.toEqual(['replacement']);
    // The part a fired stop closed needs no take profit; one for 6 that still rests covers the 2 held.
    expect(fixture.legs.map((leg) => [leg.type, leg.amount])).toEqual([
      ['stop_market', 6],
      ...(atOnce ? [] : [['take_profit_market', 6]]),
      ['stop_market', 2],
      ...(atOnce ? [['take_profit_market', 2]] : []),
    ]);
    expect(fixture.warned).not.toHaveBeenCalled();
  });

  it('covers what is held now after an earlier stop fired', async () => {
    const fixture = fixtureForTest();
    fixture.venue.set('decline take_profit_market', '[10002] refused');
    await expect(edit(fixture)).rejects.toThrow(/declined a separate take profit/);
    fixture.venue.delete('decline take_profit_market');
    fixture.warned.mockClear();
    fixture.venue.get('leg-1').status = 'FILLED';
    fixture.websocket.handleOrderTopic([row(9, 'OPEN', NOW + 1)] as any);
    fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: '3' }]);
    const { pending } = await fixture.start();
    fixture.finish();
    await pending;
    expect(fixture.legs.slice(2).map((leg) => [leg.type, leg.amount])).toEqual([
      ['stop_market', 3],
      ['take_profit_market', 3],
    ]);
    expect(fixture.warned).not.toHaveBeenCalled();
  });

  it('says that the positions are still updating after a partial close right after a fill', async () => {
    vi.useFakeTimers();
    try {
      const fixture = fixtureForTest();
      holdPosition(fixture, 0);
      fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: '2' }]);
      const failed = expect(edit(fixture)).rejects.toThrow(
        'Your BTCUSDT order was not changed because your positions are still updating. Try again in a few seconds.',
      );
      await vi.runAllTimersAsync();
      await failed;
      expect(fixture.legs).toHaveLength(0);
      expect(fixture.post).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('sizes everything by the read when a refused cancel finds the order ended', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    // The stream has not told the last 2 yet.
    fixture.venue.set('parent', { id: 'parent', status: 'CANCELED', size: '10', cumSuccessFillSize: '8' });
    fixture.fail('[10002] refused');
    await expect(pending).resolves.toEqual(['replacement']);
    expect(fixture.legs.slice(2).map((leg) => [leg.type, leg.amount])).toEqual([
      ['stop_market', 2],
      ['take_profit_market', 2],
    ]);
    expect(fixture.place).toHaveBeenCalledWith(expect.objectContaining({ amount: 2 }));
  });

  // What cannot be read or placed after the cancel. `whole`: the last 4 filled during it.
  const afterCancel = async (lost: string, whole: boolean, held = whole ? 10 : 8, shown = 0) => {
    vi.useFakeTimers();
    try {
      const fixture = fixtureForTest();
      const { pending } = await fixture.start();
      const read = fixture.look.getMockImplementation()!;
      fixture.look.mockImplementation(async (url, config) => {
        const what = url === '/v3/account' ? 'positions' : config?.params?.id;
        if (lost === 'every read' || lost === what) throw new Error('network');
        return read(url, config);
      });
      if (whole) ['own-sl', 'own-tp'].forEach((own) => fixture.venue.delete(own));
      if (lost === 'placement') fixture.lost.add(lost);
      if (lost === 'declined') fixture.venue.set('decline stop_market', '[10002] refused');
      if (lost === 'replacement') fixture.place.mockRejectedValue(new Error('network'));
      fixture.venue.set('positions', [{ symbol: 'BTC-USDT', side: 'LONG', size: `${held}` }]);
      const { store } = fixture;
      if (shown) {
        vi.spyOn(store, 'positions', 'get').mockReturnValue([
          { symbol: 'BTCUSDT', side: 'long', contracts: shown },
        ] as any);
      }
      fixture.websocket.handleOrderTopic([whole ? row(10, 'FILLED') : row(8, 'CANCELED')] as any);
      if (lost === 'cancel') fixture.fail('network');
      else fixture.finish();
      const outcome = pending.then(
        () => '',
        (error: Error) => error.message,
      );
      await vi.runAllTimersAsync();
      const error = await outcome;
      const texts = [...fixture.warned.mock.calls.map(([text]) => text as string), ...(error ? [error] : [])];
      return { fixture, error, texts, late: fixture.legs.slice(2).map((leg) => [leg.type, leg.amount]) };
    } finally {
      vi.useRealTimers();
    }
  };

  it.each([false, true])(
    'goes on when a stop can’t be read again after the cancel, and it covers nothing (whole: %s)',
    async (whole) => {
      const held = whole ? 7 : 5;
      const { fixture, error, texts, late } = await afterCancel('leg-1', whole, held, held);
      expect(error).toBe('');
      expect(texts).toContain(
        'A separate stop for 6 BTC of your BTCUSDT order was never confirmed and may still be open. Check your open orders.',
      );
      expect(texts.some((text) => text.includes('has no stop'))).toBe(false);
      expect(late[0]).toEqual(['stop_market', held]);
      expect(fixture.place).toHaveBeenCalledTimes(whole ? 0 : 1);
    },
  );

  it.each(
    [false, true].flatMap((whole) =>
      ['nothing', 'every read', 'positions', 'leg-3', 'placement', 'declined', 'cancel', 'replacement'].map(
        (lost) => [lost, whole] as const,
      ),
    ),
  )('leaves no late fill without a stop or a word after the cancel: %s lost, whole %s', async (lost, whole) => {
    const { error, texts, late } = await afterCancel(lost, whole);
    const size = whole ? 4 : 2;
    const unproven = ['every read', 'leg-3', 'placement', 'declined'].includes(lost);
    const covered = !unproven && late.some(([type, amount]) => type === 'stop_market' && amount === size);
    const named = texts.some((text) => text.includes(`${size} BTC`) || text.includes(`${size} filled`));
    expect([covered, named], texts.join(' | ')).toEqual([covered, !covered]);
    expect(error === '', texts.join(' | ')).toBe(lost === 'nothing' || (whole && lost === 'replacement'));
  });

  it('places the rest when a late fill is too small for its own stop', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.websocket.handleOrderTopic([{ ...row(6, 'CANCELED'), cumSuccessFillSize: '6.0005' }] as any);
    fixture.finish();
    await expect(pending).resolves.toEqual(['replacement']);
    expect(fixture.legs).toHaveLength(2);
    expect(fixture.warned).toHaveBeenCalledWith(expect.stringContaining('0.0005 BTC of your BTCUSDT order filled'));
  });

  it('gives a fill during the cancel its own legs before the replacement', async () => {
    const fixture = fixtureForTest();
    const { pending } = await fixture.start();
    fixture.websocket.handleOrderTopic([row(8, 'CANCELED')] as any);
    fixture.finish();
    await pending;
    expect(fixture.legs.slice(2).map((leg) => leg.amount)).toEqual([2, 2]);
  });

  it('keeps a stop that is being cancelled until it is gone, and after an unreadable first frame', () => {
    const fixture = fixtureForTest();
    const leg = {
      ...row(0, 'UNTRIGGERED'),
      id: 'leg',
      type: 'STOP_MARKET',
      triggerPrice: '50000',
      isPositionTpsl: true,
    };
    const held = () => fixture.exchange.positionLegs.has('leg');
    fixture.websocket.handleOrderTopic([leg] as any);
    fixture.websocket.handleOrderTopic([{ ...leg, status: 'CANCELING' }] as any);
    expect(held()).toBe(true);
    fixture.websocket.handleOrderTopic([{ ...row(), type: 'unknown', id: 'other' }] as any, true);
    expect(held()).toBe(true);
    fixture.websocket.handleOrderTopic([row()] as any, true);
    expect(held()).toBe(false);
  });

  it('keeps the stop of a filled order listed', async () => {
    const fixture = fixtureForTest();
    const leg = (isPositionTpsl: boolean, status = 'UNTRIGGERED') =>
      ({
        ...row(0, status),
        id: 'leg',
        side: 'SELL',
        type: 'STOP_MARKET',
        triggerPrice: '50000',
        isPositionTpsl,
      }) as any;
    fixture.exchange.xhr = { get: vi.fn(async () => ({ data: { data: [] } })) } as any;
    const listed = async () => (await fixture.exchange.fetchOrders()).some((order: any) => order.id === 'leg');
    fixture.websocket.handleOrderTopic([leg(false)]);
    await expect(listed()).resolves.toBe(false);
    fixture.websocket.handleOrderTopic([leg(true)]);
    await expect(listed()).resolves.toBe(true);
    fixture.websocket.handleOrderTopic([leg(true, 'CANCELED')]);
    await expect(listed()).resolves.toBe(false);
  });
});
