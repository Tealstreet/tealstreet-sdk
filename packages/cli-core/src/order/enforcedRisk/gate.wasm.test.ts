import type { ExchangeLike } from '../../types';
import type { Market, Order, OrderFillEvent, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';
import type { CliEnforcedRiskSettingsRead } from './host';
import type { EnforcedRiskCall, EnforcedRiskModeSettings } from './policy';

import { createRequire } from 'node:module';
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { prepareCliOrder, prepareCliOrders } from '../prepareCliOrder';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import {
  admitCliOpeningOrders,
  awaitCliAlgoFillSizes,
  EnforcedRiskRefusalError,
  gateCliAlgoStart,
  installCliEnforcedRiskSettlement,
  noteCliEnforcedRiskFill,
  releaseUnsentCliOrders,
  resetCliEnforcedRiskLedgers,
} from './gate';
import { setCliEnforcedRiskHost } from './host';
import { cliLedgerOf, noteCliPositions, noteCliStore } from './ledger';
import { cliClassifyExposure, setEnforcedRiskPolicy, withEnforcedRiskDefaults } from './policy';
import { classifyExposure } from '@tealstreet/script-api-core/src/order/enforcedRisk';
import { withReservations } from '@tealstreet/script-api-core/src/order/enforcedRiskReservations';
import { attachedStopHeldBy } from '@tealstreet/script-api-core/src/order/enforcedRiskPlannedStopVenues';

/**
 * TEAL-471 / TEAL-751: the CLI gates openings through the enforced-risk crate, in cap mode, exactly as web does.
 * These run the host against the real combined wasm engine (`enforcedRiskCall`), so they pin the host plumbing and
 * the crate's answers together: the setting it reads, the trade it reads, the reservation that prices the next
 * order beside the last one, and the chase/TWAP start rule (Sam, 2026-12-13). `SAFE_CEX_WASM_TESTS=1` runs them.
 */

const { enforcedRiskCall } = createRequire(import.meta.url)('@tealstreet/safe-cex-wasm/node') as {
  enforcedRiskCall: EnforcedRiskCall;
};

const ACCOUNT = 'main';
const MARKET: Market = {
  reduceOnlyMarket: true,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 1_000 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  isInverse: false,
  takerFee: 0.0005,
};

let orderSeq = 0;
const baseOrder = (overrides: Partial<Order>): Order => ({
  id: `o${++orderSeq}`,
  status: OrderStatus.Open,
  symbol: MARKET.symbol,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price: 0,
  amount: 0,
  filled: 0,
  remaining: 0,
  reduceOnly: false,
  lastUpdate: 0,
  ...overrides,
});

/** A protective stop-market. `size` 0 (the default) is a whole-position stop. */
const stopOrder = (side: PositionSide, price: number, size = 0, overrides: Partial<Order> = {}): Order =>
  baseOrder({
    type: OrderType.StopLoss,
    side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
    price,
    amount: size,
    remaining: size,
    reduceOnly: true,
    ...overrides,
  });

const limitEntry = (side: PositionSide, price: number, size: number, overrides: Partial<Order> = {}): Order =>
  baseOrder({
    side: side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell,
    price,
    amount: size,
    remaining: size,
    ...overrides,
  });

const openPosition = (side: PositionSide, nativeSize: number, entryPrice: number): Position => ({
  id: `${MARKET.symbol}:${side}`,
  symbol: MARKET.symbol,
  side,
  entryPrice,
  contracts: nativeSize,
  notional: nativeSize * entryPrice,
  leverage: 10,
  positionMode: PositionMode.OneWay,
  unrealizedPnl: 0,
  realizedPnl: 0,
  liquidationPrice: 0,
  lastUpdate: 0,
  extra: { contractsNative: nativeSize },
});

const exchangeWith = (
  over: { positions?: Position[]; orders?: Order[]; market?: Market; placeOrder?: ExchangeLike['placeOrder'] } = {},
): ExchangeLike =>
  ({
    name: 'binance',
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    store: {
      markets: [over.market ?? MARKET],
      tickers: [{ symbol: MARKET.symbol, last: 60_000, bid: 60_000, ask: 60_000 }],
      positions: over.positions ?? [],
      orders: (over.orders ?? []).map((order) => ({ ...order, symbol: MARKET.symbol })),
      balance: { total: 10_000, free: 10_000, used: 0, upnl: 0 },
      loaded: { orders: true, positions: true },
    },
    placeOrder: over.placeOrder ?? vi.fn(async () => ['venue-1']),
  }) as unknown as ExchangeLike;

let settings: CliEnforcedRiskSettingsRead;
let ENABLED: EnforcedRiskModeSettings;
let DEFAULT_MODE: EnforcedRiskModeSettings;
const report = vi.fn();

const marketBuy = (amount: number, extra: Partial<PlaceOrderOpts> = {}) => ({
  symbol: MARKET.symbol,
  side: OrderSide.Buy,
  type: OrderType.Market,
  amount,
  ...extra,
});

beforeAll(() => {
  setEnforcedRiskPolicy(enforcedRiskCall);
  // the crate's defaults, not a TS copy of them
  DEFAULT_MODE = withEnforcedRiskDefaults(undefined);
  ENABLED = withEnforcedRiskDefaults({ enabled: true });
});

afterAll(() => setEnforcedRiskPolicy(undefined));

beforeEach(() => {
  resetCliEnforcedRiskLedgers();
  report.mockReset();
  settings = { status: 'known', settings: ENABLED, plannedStops: { [ACCOUNT]: { [MARKET.symbol]: { long: 59_000 } } } };
  setCliEnforcedRiskHost({ readSettings: () => settings, accountOf: () => ACCOUNT, report });
});

afterEach(() => {
  setCliEnforcedRiskHost(undefined);
  twapManager.runningTwaps.clear();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/** A TWAP the manager runs on this exchange, `unsent` of it still to send. */
const runTwap = (exchange: ExchangeLike, id: string, unsent: number) =>
  twapManager.runningTwaps.set(id, {
    id,
    exchange,
    options: { activeMarket: { symbol: MARKET.symbol }, side: OrderSide.Buy, reduceOnly: false },
    state: { status: 'running', ordersSizes: [unsent], inFlight: undefined },
  } as never);

/** The size the gate admits, 0 when it refuses. */
const admitted = (run: () => number) => {
  try {
    return run();
  } catch (error) {
    if (error instanceof EnforcedRiskRefusalError) return 0;
    throw error;
  }
};

describe('the CLI reads the setting before it gates', () => {
  it('sends the order unchanged with no host (web worker, exchange-mcp)', () => {
    setCliEnforcedRiskHost(undefined);
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
  });

  it('sends the order unchanged while the synced mode is off, or never read', () => {
    settings = { status: 'known', settings: DEFAULT_MODE, plannedStops: {} };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    settings = { status: 'off' };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    expect(report).not.toHaveBeenCalled();
  });

  it('leaves an exempt account alone', () => {
    settings = {
      status: 'known',
      settings: { ...ENABLED, accountOverrides: { [ACCOUNT]: { exempt: true } } } as EnforcedRiskModeSettings,
      plannedStops: {},
    };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
  });

  it('leaves spot alone', () => {
    const spot = { ...MARKET, isSpot: true };
    expect(prepareCliOrder(exchangeWith({ market: spot }), marketBuy(1)).amount).toBe(1);
  });
});

describe('openings cap through the crate (Sam, 2026-12-11)', () => {
  it('sizes an oversized market buy down to what the crate admits, with the planned stop attached, and says so', () => {
    const sent = prepareCliOrder(exchangeWith(), marketBuy(1));
    expect(sent.amount).toBeGreaterThan(0);
    expect(sent.amount).toBeLessThan(1);
    expect(sent.stopLoss).toBe(59_000);
    expect(report).toHaveBeenCalledWith(
      expect.stringMatching(/^Sized down from 1 to 0\.\d+ to fit the max loss of 100 USDT\.$/),
    );
  });

  it('sends a fitting order as it is, without a warning', () => {
    const sent = prepareCliOrder(exchangeWith(), marketBuy(0.01));
    expect(sent.amount).toBe(0.01);
    expect(report).not.toHaveBeenCalled();
  });

  // OKX, BloFin and MEXC publish the minimum in coins, KuCoin in contracts; the engine states all of them in order units
  it.each([
    { name: 'okx', contractSize: 0.01, published: 0.001, lot: 0.01, minimum: 0.1 },
    { name: 'blofin', contractSize: 0.001, published: 0.0001, lot: 0.1, minimum: 0.1 },
    { name: 'mexc', contractSize: 0.0001, published: 0.0001, lot: 0.0001, minimum: 1 },
    { name: 'kucoin', contractSize: 0.001, published: 1, lot: 1, minimum: 1 },
    { name: 'bitrue', contractSize: 1, published: 0.001, lot: 0.001, minimum: 0.001 },
  ])(
    'holds a sized-down order to the minimum in the units $name takes',
    ({ name, contractSize, published, lot, minimum }) => {
      const market = {
        ...MARKET,
        contractSize,
        precision: { ...MARKET.precision, amount: lot },
        limits: { ...MARKET.limits, amount: { min: published, max: 1_000_000 } },
      };
      const venue = (smallest: number) =>
        Object.assign(exchangeWith({ market }), {
          name,
          sliceMinimum: () => ({ step: lot, minimum: smallest, contracts: true }),
        }) as ExchangeLike;
      const size = 1 / contractSize;
      const { amount } = prepareCliOrder(venue(minimum), marketBuy(size));
      expect(amount).toBeGreaterThanOrEqual(minimum);
      expect(amount).toBeLessThan(size);
      resetCliEnforcedRiskLedgers();
      expect(() => prepareCliOrder(venue(amount * 2), marketBuy(size))).toThrow(/below the market's minimum of/);
    },
  );

  it('refuses with the crate message when the trade has no stop', () => {
    settings = { ...settings, plannedStops: {} } as typeof settings;
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(0.01))).toThrow(EnforcedRiskRefusalError);
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(0.01))).toThrow(/no stop loss/);
  });

  it('refuses a resting opening, saying the CLI (not the venue) attaches no stop to one', () => {
    const resting = () => prepareCliOrder(exchangeWith(), { ...marketBuy(0.01), type: OrderType.Limit, price: 59_500 });
    expect(resting).toThrow(EnforcedRiskRefusalError);
    expect(resting).toThrow(/^Not sent\. The CLI can't attach a stop loss to a resting order yet\./);
    expect(resting).not.toThrow(/This venue/);
  });

  it.each([OrderType.Limit, OrderType.Market])('gates a %s order with a trigger as a resting opening', (type) => {
    const triggered = {
      ...marketBuy(0.01),
      type,
      triggerPrice: 61_000,
      ...(type === OrderType.Limit && { price: 61_100 }),
    };
    expect(() => prepareCliOrder(exchangeWith(), triggered)).toThrow(/can't attach a stop loss to a resting order yet/);
    // reduce-only as typed still passes: it can't open anything
    expect(prepareCliOrder(exchangeWith(), { ...triggered, reduceOnly: true }).reduceOnly).toBe(true);
  });

  it('sends only the close of a flip whose new part fits nothing, and says why in one sentence', () => {
    settings = { ...settings, plannedStops: {} } as typeof settings;
    const exchange = exchangeWith({ positions: [openPosition(PositionSide.Short, 0.01, 60_000)] });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    expect(sent.amount).toBe(0.01);
    expect(sent.reduceOnly).toBe(true);
    expect(report).toHaveBeenCalledWith(
      'Sent only the closing 0.01. The new 0.04 was not sent. The trade has no stop loss.',
    );
  });

  it('refuses an order whose own stop differs from the one it was checked against', () => {
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(0.01, { stopLoss: 58_000 }))).not.toThrow();
    expect(() =>
      prepareCliOrder(
        exchangeWith({
          positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
          orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
        }),
        marketBuy(0.01, { stopLoss: 58_000 }),
      ),
    ).toThrow(/stop loss it was checked against/);
  });

  it('passes a reduce-only order whatever the risk (R3), and reserves nothing', () => {
    const exchange = exchangeWith({
      positions: [openPosition(PositionSide.Long, 5, 60_000)],
      orders: [stopOrder(PositionSide.Long, 50_000, 0, { id: 'stop' })],
    });
    const sent = prepareCliOrder(exchange, { ...marketBuy(1), side: OrderSide.Sell, reduceOnly: true });
    expect(sent.amount).toBe(1);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('refuses any opening on an over-risked trade', () => {
    const exchange = exchangeWith({
      positions: [openPosition(PositionSide.Long, 0.2, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
    });
    expect(() => prepareCliOrder(exchange, marketBuy(0.001))).toThrow(/already risks more than the max loss/);
  });
});

describe('reservations price the next order beside the last', () => {
  it('counts an admitted send the store does not show yet', () => {
    const exchange = exchangeWith();
    const first = prepareCliOrder(exchange, marketBuy(1));
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    // the store still shows nothing: without the reservation the second order would get the whole budget again
    expect(() => prepareCliOrder(exchange, marketBuy(first.amount))).toThrow(EnforcedRiskRefusalError);
  });

  it('releases a send the venue refused, and keeps one whose outcome is unknown', async () => {
    const refused = vi.fn(async () => {
      throw Object.assign(new Error('rejected'), { outcome: 'rejected' });
    });
    const exchange = exchangeWith({ placeOrder: refused });
    installCliEnforcedRiskSettlement(exchange);
    await expect(exchange.placeOrder!(prepareCliOrder(exchange, marketBuy(0.05)))).rejects.toThrow('rejected');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);

    const lost = exchangeWith({
      placeOrder: vi.fn(async () => {
        throw Object.assign(new Error('timeout'), { outcome: 'unknown' });
      }),
    });
    installCliEnforcedRiskSettlement(lost);
    await expect(lost.placeOrder!(prepareCliOrder(lost, marketBuy(0.05)))).rejects.toThrow('timeout');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
  });

  it.each([
    { positionsComplete: true, held: [], left: 0 },
    { positionsComplete: true, held: [openPosition(PositionSide.Long, 0.01, 60_000)], left: 0 },
    // a missing row on an incomplete list is no proof of flat: the order stays counted beside the position
    { positionsComplete: false, held: [], left: 1 },
  ])(
    'counts an order once when its position and fill beat its answer: complete $positionsComplete, $held.length held',
    async ({ positionsComplete, held, left }) => {
      const size = 0.05;
      const orders = held.length > 0 ? [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })] : [];
      const exchange = exchangeWith({ positions: held, orders });
      Object.assign(exchange.store!.loaded!, { positionsComplete });
      const sent = prepareCliOrder(exchange, marketBuy(size));
      const before = held[0]?.contracts ?? 0;
      exchange.store!.positions = [openPosition(PositionSide.Long, before + sent.amount, 60_000)];
      noteCliEnforcedRiskFill(exchange, {
        symbol: MARKET.symbol,
        side: OrderSide.Buy,
        price: 60_000,
        amount: sent.amount,
        orderId: 'venue-1',
      } as OrderFillEvent);
      await exchange.placeOrder!(sent);
      noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
      expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(left);
    },
  );

  it('never takes a position missing from an incomplete list for one that opened when it shows', async () => {
    const exchange = exchangeWith();
    Object.assign(exchange.store!.loaded!, { positionsComplete: false });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await exchange.placeOrder!(sent);
    noteCliEnforcedRiskFill(exchange, {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      price: 60_000,
      amount: sent.amount,
      orderId: 'venue-1',
    } as OrderFillEvent);
    noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
    // the row was there all along and shows now, without our fill: the order is still to land
    exchange.store!.positions = [openPosition(PositionSide.Long, sent.amount, 60_000)];
    Object.assign(exchange.store!.loaded!, { positionsComplete: true });
    noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
  });

  // The engine keeps `positionsComplete` when the private stream drops: only `positionsStale` says the rows are old.
  it.each([
    { name: 'an empty', held: 0 },
    { name: 'an old nonzero', held: 0.02 },
  ])('never takes $name out-of-date list for the position before a send', async ({ held }) => {
    const orders = held > 0 ? [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })] : [];
    const listed = held > 0 ? [openPosition(PositionSide.Long, held, 60_000)] : [];
    const exchange = exchangeWith({ positions: listed, orders });
    Object.assign(exchange.store!.loaded!, { positionsComplete: true, positionsStale: true });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await exchange.placeOrder!(sent);
    noteCliEnforcedRiskFill(exchange, {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      price: 60_000,
      amount: sent.amount,
      orderId: 'venue-1',
    } as OrderFillEvent);
    // the account is listed again, as it was before our fill: the size grew in the gap, not from our order
    exchange.store!.positions = [openPosition(PositionSide.Long, held + sent.amount, 60_000)];
    Object.assign(exchange.store!.loaded!, { positionsStale: false });
    noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
  });

  it('keeps an order counted while the list is out of date, and releases it once listed again', async () => {
    const exchange = exchangeWith();
    Object.assign(exchange.store!.loaded!, { positionsComplete: true });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await exchange.placeOrder!(sent);
    noteCliEnforcedRiskFill(exchange, {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      price: 60_000,
      amount: sent.amount,
      orderId: 'venue-1',
    } as OrderFillEvent);
    exchange.store!.positions = [openPosition(PositionSide.Long, sent.amount, 60_000)];
    Object.assign(exchange.store!.loaded!, { positionsStale: true });
    noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    Object.assign(exchange.store!.loaded!, { positionsStale: false });
    noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  // TEAL-1099: a limit that leaves the list during a stream gap may have filled unheard
  it.each([
    { name: 'long', side: PositionSide.Long },
    { name: 'short', side: PositionSide.Short },
  ])('keeps counting a $name entry that left during a gap, until its own leg is listed', ({ side }) => {
    const row = limitEntry(side, 60_000, 0.05, { id: 'e1' });
    const exchange = exchangeWith({ orders: [row] });
    const { loaded } = exchange.store!;
    Object.assign(loaded!, { positions: true, positionsComplete: true });
    const counted = () => cliLedgerOf(ACCOUNT).sends.map((r) => [r.venueOrderIds, r.nativeSize]);
    noteCliStore(ACCOUNT, exchange);
    exchange.store!.orders = [];
    Object.assign(loaded!, { positionsStale: true });
    noteCliStore(ACCOUNT, exchange);
    expect(counted()).toEqual([[['e1'], 0.05]]);
    // current, but an incomplete list says nothing about a trade it leaves out
    Object.assign(loaded!, { positionsStale: false, positionsComplete: false });
    noteCliStore(ACCOUNT, exchange);
    expect(counted()).toHaveLength(1);
    exchange.store!.positions = [openPosition(side, 0.05, 60_000)];
    noteCliStore(ACCOUNT, exchange);
    expect(counted()).toEqual([]);
  });

  describe('an order sized or refused because of one held through a lost connection', () => {
    const NAMED = 'This counts a BTCUSDT order that disappeared while the connection was down';
    const row = () => limitEntry(PositionSide.Long, 60_000, 0.05, { id: 'e1', stopLoss: 59_000 });
    const listed = (orders: Order[] = [row()]) => {
      const exchange = exchangeWith({ orders });
      Object.assign(exchange.store!.loaded!, { positions: true, orders: true, positionsComplete: true });
      exchange.store!.socketHealth = { privateCloseCountTotal: 0 } as never;
      noteCliStore(ACCOUNT, exchange);
      return exchange;
    };
    /** The private stream closed and the lists were read again, with `orders` on the list. */
    const reconnect = (exchange: ExchangeLike, orders: Order[], complete = true) => {
      const { loaded } = exchange.store!;
      exchange.store!.socketHealth = { privateCloseCountTotal: 1 } as never;
      Object.assign(loaded!, { positionsStale: true });
      noteCliStore(ACCOUNT, exchange);
      exchange.store!.orders = orders;
      noteCliStore(ACCOUNT, exchange);
      Object.assign(loaded!, { positionsStale: false, positionsComplete: complete });
      noteCliStore(ACCOUNT, exchange);
    };
    const sizeOf = (exchange: ExchangeLike) => prepareCliOrder(exchange, marketBuy(10)).amount!;

    it('is not touched by a routine reconnect that changes nothing', () => {
      const before = sizeOf(listed());
      resetCliEnforcedRiskLedgers();
      report.mockReset();
      const exchange = listed();
      reconnect(exchange, exchange.store!.orders!);
      expect(sizeOf(exchange)).toBe(before);
      expect(report).toHaveBeenCalledTimes(1);
      expect(report.mock.calls[0][0]).not.toContain('disappeared');
    });

    it('says so while an incomplete list keeps the hold, and stops once the leg is listed', () => {
      const exchange = listed();
      reconnect(exchange, [], false);
      const held = sizeOf(exchange);
      expect(report).toHaveBeenCalledTimes(1);
      expect(report.mock.calls[0][0]).toContain(NAMED);
      expect(report.mock.calls[0][0]).toContain('or confirms there is none.');

      resetCliEnforcedRiskLedgers();
      report.mockReset();
      const settled = listed();
      reconnect(settled, []);
      expect(sizeOf(settled)).toBeGreaterThan(held);
      expect(report.mock.calls[0][0]).not.toContain('disappeared');
    });

    it('names it in a refusal it causes, and in no other', () => {
      // twice the max loss by itself
      const exchange = listed([{ ...row(), amount: 0.2, remaining: 0.2 }]);
      reconnect(exchange, [], false);
      expect(() => sizeOf(exchange)).toThrow(NAMED);
      // no planned stop: refused with or without it
      settings = { status: 'known', settings: ENABLED, plannedStops: {} };
      expect(() => sizeOf(exchange)).toThrow(EnforcedRiskRefusalError);
      expect(() => sizeOf(exchange)).not.toThrow(NAMED);
    });

    it.each(['positions', 'orders'])('counts a resting order until both lists are read, with the %s first', (first) => {
      const exchange = listed();
      const free = sizeOf(listed([]));
      resetCliEnforcedRiskLedgers();
      noteCliStore(ACCOUNT, exchange);
      const store = exchange.store!;
      const arrive = (loaded: object) => {
        Object.assign(store.loaded!, loaded);
        noteCliStore(ACCOUNT, exchange);
      };
      const counted = () => cliLedgerOf(ACCOUNT).sends.some((r) => r.venueOrderIds.includes('e1'));
      store.orders = [];
      arrive({ orders: false, positions: false, positionsComplete: false });
      const lists = [{ positions: true, positionsComplete: true }, { orders: true }];
      if (first === 'orders') lists.reverse();
      arrive(lists[0]);
      expect(counted()).toBe(true);
      // the size a gate admits while one list is out
      if (first === 'positions') expect(sizeOf(exchange)).toBeLessThan(free);
      arrive(lists[1]);
      expect(counted()).toBe(false);
    });

    it('lets go of a row an earlier gate had counted, with no fresh read to do it', () => {
      const exchange = listed();
      sizeOf(exchange);
      const counted = () => cliLedgerOf(ACCOUNT).sends.some((r) => r.venueOrderIds.includes('e1'));
      expect(counted()).toBe(true);
      reconnect(exchange, [], false);
      expect(counted()).toBe(true);
      Object.assign(exchange.store!.loaded!, { positionsComplete: true });
      noteCliStore(ACCOUNT, exchange);
      expect(counted()).toBe(false);
    });
  });

  it('lets a row that comes back speak for itself', () => {
    const row = limitEntry(PositionSide.Long, 60_000, 0.05, { id: 'e1' });
    const exchange = exchangeWith({ orders: [row] });
    Object.assign(exchange.store!.loaded!, { positions: true, positionsComplete: true });
    noteCliStore(ACCOUNT, exchange);
    Object.assign(exchange.store!.loaded!, { positionsStale: true });
    exchange.store!.orders = [];
    noteCliStore(ACCOUNT, exchange);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    exchange.store!.orders = [row];
    noteCliStore(ACCOUNT, exchange);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('binds the venue id to the send when the venue answers', async () => {
    const exchange = exchangeWith();
    installCliEnforcedRiskSettlement(exchange);
    await exchange.placeOrder!(prepareCliOrder(exchange, marketBuy(0.05)));
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['venue-1']);
  });

  it('settles through the placement the command reads after preparing, with no wrapper installed before', async () => {
    const exchange = exchangeWith();
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await exchange.placeOrder!(sent);
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['venue-1']);
  });

  const timingOut = () =>
    exchangeWith({
      placeOrder: vi.fn(async () => {
        throw Object.assign(new Error('timeout'), { outcome: 'unknown' });
      }),
    });

  it('releases a send with an unknown outcome only on a fresh venue read issued past the receive window', async () => {
    vi.useFakeTimers();
    const exchange = Object.assign(timingOut(), {
      capabilities: { freshPositions: true },
      refreshAccountOrders: vi.fn(async () => {}),
      readPositions: vi.fn(async () => ({ skipped: [], open: [] })),
    });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await expect(exchange.placeOrder!(sent)).rejects.toThrow('timeout');
    await vi.advanceTimersByTimeAsync(5_000);
    // read, but issued inside the window: the request may still land
    expect(exchange.readPositions).toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    // reads back off at 1.5, 3, 6 and 12 s: the one at 12 s is past the 10 s window
    await vi.advanceTimersByTimeAsync(7_500);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it("never releases on the engine's own copy, nor reads where the venue has no fresh positions read", async () => {
    vi.useFakeTimers();
    const exchange = Object.assign(timingOut(), {
      capabilities: { freshPositions: false },
      fetchOrders: vi.fn(async () => []),
      fetchPositions: vi.fn(async () => []),
      refreshAccountOrders: vi.fn(async () => {}),
      readPositions: vi.fn(async () => ({ skipped: [], open: [] })),
    });
    const sent = prepareCliOrder(exchange, marketBuy(0.05));
    await expect(exchange.placeOrder!(sent)).rejects.toThrow('timeout');
    await vi.advanceTimersByTimeAsync(60_000);
    expect(exchange.readPositions).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
  });

  it('refuses openings where neither a fresh read nor a counted fill could ever release them', () => {
    const exchange = Object.assign(exchangeWith(), { name: 'woo' });
    expect(() => prepareCliOrder(exchange, marketBuy(0.01))).toThrow(/^Not sent\. .*can't confirm fills on woo/);
    expect(() =>
      gateCliAlgoStart(exchange, {
        symbol: MARKET.symbol,
        side: OrderSide.Buy,
        nativeSize: 0.01,
        reduceOnly: false,
        kind: 'TWAP',
      }),
    ).toThrow(/^Not started\. .*count this TWAP/);
    expect(prepareCliOrder(exchange, marketBuy(0.01, { reduceOnly: true })).amount).toBe(0.01);
    // with a fresh positions read it is governed as anywhere else
    Object.assign(exchange, { capabilities: { freshPositions: true }, readPositions: vi.fn() });
    expect(prepareCliOrder(exchange, marketBuy(0.01)).amount).toBe(0.01);
  });

  it('releases every admitted rung when a later rung of the batch refuses', () => {
    const exchange = exchangeWith();
    expect(() => prepareCliOrders(exchange, [marketBuy(0.01), marketBuy(0.0001)])).toThrow();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('gives a cancelled resting order’s room to the first opening after it', async () => {
    vi.useFakeTimers();
    const sizeOf = (exchange: ExchangeLike) => {
      const prepared = prepareCliOrder(exchange, marketBuy(10));
      releaseUnsentCliOrders([prepared]);
      return prepared.amount!;
    };
    const free = sizeOf(exchangeWith());
    const resting = limitEntry(PositionSide.Long, 59_500, 0.05, { id: 'e1', stopLoss: 59_000 });
    const exchange = Object.assign(exchangeWith({ orders: [resting] }), {
      capabilities: { freshPositions: true },
      refreshAccountOrders: vi.fn(async () => {}),
      readPositions: vi.fn(async () => ({ skipped: [], open: [] })),
    });
    expect(sizeOf(exchange)).toBeLessThan(free);
    // it rests longer than any read its answer asked for
    await vi.advanceTimersByTimeAsync(60_000);
    exchange.store!.orders = [];
    noteCliStore(ACCOUNT, exchange);
    // one update without it proves nothing by itself
    expect(sizeOf(exchange)).toBeLessThan(free);
    await vi.advanceTimersByTimeAsync(60_000);
    exchange.store!.orders = [resting];
    noteCliStore(ACCOUNT, exchange);
    expect(sizeOf(exchange)).toBeLessThan(free);
    await vi.advanceTimersByTimeAsync(60_000);
    exchange.store!.orders = [];
    noteCliStore(ACCOUNT, exchange);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(sizeOf(exchange)).toBe(free);
  });

  it('reserves a resting opening order placed elsewhere before pricing beside it', () => {
    const exchange = exchangeWith({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [
        stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' }),
        limitEntry(PositionSide.Long, 59_500, 0.01, { id: 'web-entry', stopLoss: 59_000 }),
      ],
    });
    prepareCliOrder(exchange, marketBuy(0.01));
    expect(cliLedgerOf(ACCOUNT).sends.some((r) => r.venueOrderIds.includes('web-entry'))).toBe(true);
  });
});

type Arrival = 'answer' | 'fill' | 'position';
const ARRIVALS: Arrival[][] = [
  ['answer', 'fill', 'position'],
  ['answer', 'position', 'fill'],
  ['fill', 'answer', 'position'],
  ['fill', 'position', 'answer'],
  ['position', 'answer', 'fill'],
  ['position', 'fill', 'answer'],
];

/**
 * TEAL-1266 (web TEAL-1252): a flat hedge-mode account may list no row to read the mode from. The order went on the
 * one-way leg and its fill on the hedge leg once a row showed, so the entry counted beside itself and its position.
 */
describe('the first entry of a flat account counts once, whatever arrives first (TEAL-1266)', () => {
  const SIZE = 0.05;

  const firstEntry = (side: PositionSide, { listed, reported }: { listed: PositionMode; reported?: boolean }) => {
    vi.useFakeTimers();
    settings = {
      status: 'known',
      settings: ENABLED,
      plannedStops: { [ACCOUNT]: { [MARKET.symbol]: { long: 59_000, short: 61_000 } } },
    };
    let answer!: (ids: string[]) => void;
    const answered = new Promise<string[]>((resolve) => (answer = resolve));
    const exchange = exchangeWith({ placeOrder: vi.fn(() => answered) });
    Object.assign(exchange, {
      capabilities: { freshPositions: true },
      refreshAccountOrders: vi.fn(async () => undefined),
      readPositions: vi.fn(async () => ({ open: [], skipped: [] })),
    });
    const store = exchange.store!;
    Object.assign(store.loaded!, { positionsComplete: true });
    if (reported !== undefined) store.options = { isHedged: reported };
    const entry = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;

    const show = (size: number) => {
      store.positions = [{ ...openPosition(side, size, 60_000), positionMode: listed }];
    };
    const hear = (orderId: string) =>
      noteCliEnforcedRiskFill(exchange, {
        symbol: MARKET.symbol,
        side: entry,
        price: 60_000,
        amount: SIZE,
        orderId,
      } as OrderFillEvent);
    /** What the max loss is checked against: the position and everything the ledger holds beside it. */
    const counted = () => {
      noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
      const bare = { orders: [], extraEntries: [] } as never;
      const book = withReservations(bare, cliLedgerOf(ACCOUNT) as never, ACCOUNT, MARKET.symbol);
      const beside = (book.extraEntries ?? []).reduce((sum, e) => sum + e.nativeSize, 0);
      const held = store.positions!.reduce((sum, p) => sum + p.contracts, 0);
      return Number((held + beside).toFixed(9));
    };
    const sent = prepareCliOrder(exchange, { ...marketBuy(SIZE), side: entry });
    expect(sent.amount).toBe(SIZE);
    const placed = exchange.placeOrder!(sent);
    const arrive = async (what: Arrival) => {
      if (what === 'position') show(SIZE);
      else if (what === 'fill') hear('venue-1');
      else {
        answer(['venue-1']);
        await placed;
      }
      return counted();
    };
    return { arrive, counted, hear, show };
  };

  const SIDES = [PositionSide.Long, PositionSide.Short];
  const cases = SIDES.flatMap((side) => ARRIVALS.map((order) => ({ side, order })));

  it.each(cases)('hedge mode: $side $order', async ({ side, order }) => {
    const { arrive } = firstEntry(side, { listed: PositionMode.Hedged, reported: true });
    const counts: number[] = [];
    for (const what of order) counts.push(await arrive(what));
    expect(Math.min(...counts)).toBeGreaterThanOrEqual(SIZE);
    expect(counts.at(-1)).toBe(SIZE);
  });

  it.each(cases)('one-way, where the account reports hedge mode: $side $order', async ({ side, order }) => {
    const { arrive } = firstEntry(side, { listed: PositionMode.OneWay, reported: true });
    const counts: number[] = [];
    for (const what of order) counts.push(await arrive(what));
    expect(Math.min(...counts)).toBeGreaterThanOrEqual(SIZE);
    expect(counts.at(-1)).toBe(SIZE);
  });

  it.each(cases)(
    'hedge mode not reported is never under one count, and right after a read: $side $order',
    async (c) => {
      const { arrive, counted } = firstEntry(c.side, { listed: PositionMode.Hedged });
      const counts: number[] = [];
      for (const what of c.order) counts.push(await arrive(what));
      expect(Math.min(...counts)).toBeGreaterThanOrEqual(SIZE);
      await vi.advanceTimersByTimeAsync(20_000);
      expect(counted()).toBe(SIZE);
    },
  );

  it.each(SIDES)('counts an order from elsewhere beside it: %s', async (side) => {
    const { arrive, counted, hear, show } = firstEntry(side, { listed: PositionMode.Hedged, reported: true });
    for (const what of ['position', 'answer', 'fill'] as const) await arrive(what);
    hear('elsewhere');
    expect(counted()).toBe(2 * SIZE);
    show(2 * SIZE);
    expect(counted()).toBe(2 * SIZE);
  });
});

describe('chase and TWAP start gated as one capped opening (Sam, 2026-12-13)', () => {
  const protectedLong = () =>
    exchangeWith({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
    });

  it.each(['chase', 'TWAP'] as const)('caps an oversized opening %s instead of refusing it', (kind) => {
    const size = gateCliAlgoStart(protectedLong(), {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      nativeSize: 1,
      reduceOnly: false,
      kind,
    });
    expect(size).toBeGreaterThan(0);
    expect(size).toBeLessThan(1);
    expect(report).toHaveBeenCalledWith(expect.stringMatching(new RegExp(`^${kind}: Sized down from 1 to `)));
  });

  it('starts a fitting algo at its size, silently', () => {
    const size = gateCliAlgoStart(protectedLong(), {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      nativeSize: 0.01,
      reduceOnly: false,
      kind: 'TWAP',
    });
    expect(size).toBe(0.01);
    expect(report).not.toHaveBeenCalled();
  });

  it('never gates a reduce-only algo', () => {
    settings = { ...settings, plannedStops: {} } as typeof settings;
    expect(
      gateCliAlgoStart(exchangeWith(), {
        symbol: MARKET.symbol,
        side: OrderSide.Sell,
        nativeSize: 5,
        reduceOnly: true,
        kind: 'chase',
      }),
    ).toBe(5);
  });

  it('refuses a flat algo: a planned stop cannot ride its children, and it says so', () => {
    const start = () =>
      gateCliAlgoStart(exchangeWith(), {
        symbol: MARKET.symbol,
        side: OrderSide.Buy,
        nativeSize: 0.01,
        reduceOnly: false,
        kind: 'chase',
      });
    expect(start).toThrow(EnforcedRiskRefusalError);
    expect(start).toThrow(/^Not started\. A chase can't carry a stop loss/);
  });

  const algo = (kind: 'chase' | 'TWAP', nativeSize: number) =>
    ({ symbol: MARKET.symbol, side: OrderSide.Buy, nativeSize, reduceOnly: false, kind }) as const;
  const holdsAlgoStart = () => cliLedgerOf(ACCOUNT).sends.some((r) => r.sendId.startsWith('cli-algo:'));

  it('counts a running TWAP beside the next opening', () => {
    const exchange = protectedLong();
    expect(admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.01)))).toBe(0.01);
    runTwap(exchange, 'twap-running', 1);
    expect(admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.01)))).toBeLessThan(0.01);
  });

  // TEAL-1099: the orders were read again and one is missing, while the positions still are not
  it.each(['chase', 'TWAP'] as const)(
    'names an order held through a lost connection in a %s it cuts or refuses',
    (kind) => {
      const NAMED = 'This counts a BTCUSDT order that disappeared while the connection was down';
      const start = (missing?: number) => {
        resetCliEnforcedRiskLedgers();
        report.mockReset();
        const exchange = protectedLong();
        const { orders, loaded } = exchange.store!;
        if (missing)
          exchange.store!.orders = [
            ...orders!,
            limitEntry(PositionSide.Long, 60_000, missing, { id: 'e1', stopLoss: 59_000 }),
          ];
        Object.assign(loaded!, { orders: true, positions: true, positionsComplete: true });
        noteCliStore(ACCOUNT, exchange);
        Object.assign(loaded!, { positionsStale: true });
        exchange.store!.orders = orders;
        noteCliStore(ACCOUNT, exchange);
        return gateCliAlgoStart(exchange, algo(kind, 10));
      };
      const free = start();
      expect(report.mock.calls.flat().join()).not.toContain('disappeared');
      expect(start(0.01)).toBeLessThan(free);
      expect(report.mock.calls.flat().join()).toContain(NAMED);
      expect(() => start(1)).toThrow(NAMED);
    },
  );

  it('holds a started TWAP as a reservation until its manager shows it', () => {
    const exchange = protectedLong();
    gateCliAlgoStart(exchange, algo('TWAP', 0.01));
    expect(holdsAlgoStart()).toBe(true);
    admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.001)));
    expect(holdsAlgoStart()).toBe(true);
    // the manager counts it now, so the stand-in goes
    runTwap(exchange, 'twap-started', 0.01);
    admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.001)));
    expect(holdsAlgoStart()).toBe(false);
  });

  it('lets each started TWAP release only its own stand-in', () => {
    const exchange = protectedLong();
    gateCliAlgoStart(exchange, algo('TWAP', 0.005));
    gateCliAlgoStart(exchange, algo('TWAP', 0.005));
    const held = () => cliLedgerOf(ACCOUNT).sends.filter((r) => r.sendId.startsWith('cli-algo:')).length;
    expect(held()).toBe(2);
    runTwap(exchange, 'twap-first', 0.005);
    admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.001)));
    expect(held()).toBe(1);
  });

  it('drops the stand-in of a TWAP that never appeared after 15 seconds', () => {
    const exchange = protectedLong();
    gateCliAlgoStart(exchange, algo('TWAP', 0.01));
    vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 15_001);
    admitted(() => gateCliAlgoStart(exchange, algo('chase', 0.001)));
    expect(holdsAlgoStart()).toBe(false);
  });
});

describe('scripts are gated through the host binding', () => {
  it('caps a script opening and settles it by the answer reserve receives', () => {
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)]);
    expect(admission?.orders[0].amount).toBeLessThan(1);
    expect(admission?.orders[0].stopLoss).toBe(59_000);
    // the script's result says it was sized down, not only the terminal
    expect(admission?.sizing).toEqual([
      {
        symbol: MARKET.symbol,
        requestedSize: 1,
        sentSize: admission?.orders[0].amount,
        maxLoss: 100,
        currency: 'USDT',
        reason: expect.stringMatching(/^Sized down from 1 to /),
      },
    ]);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    admission!.reserve()({ ids: ['script-1'] });
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['script-1']);
  });

  it('reports no sizing for a script opening that fits', () => {
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(0.01)]);
    expect(admission?.orders[0].amount).toBe(0.01);
    expect(admission?.sizing).toBeUndefined();
  });

  it('leaves a script alone where nothing is governed', () => {
    settings = { status: 'off' };
    expect(admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])).toBeUndefined();
  });

  it('releases what it admitted when a later order of the call refuses', () => {
    // the first takes the whole max loss, so the second has none left
    expect(() => admitCliOpeningOrders(exchangeWith(), [marketBuy(1), marketBuy(0.01)])).toThrow(
      EnforcedRiskRefusalError,
    );
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });
});

describe("a script's close is split by the crate (review of #4355)", () => {
  const long = (contracts: number): Position =>
    ({
      symbol: MARKET.symbol,
      side: PositionSide.Long,
      contracts,
      entryPrice: 100,
      notional: 100 * contracts,
      leverage: 10,
      unrealizedPnl: 0,
      liquidationPrice: null,
    }) as unknown as Position;
  const sell = (amount: number, marketFilled = true) => ({
    side: OrderSide.Sell,
    legs: [{ price: 100, nativeSize: amount, marketFilled }],
  });

  it('closes what the position holds and opens only the excess, as the TypeScript policy did', () => {
    setEnforcedRiskPolicy(enforcedRiskCall);
    for (const [candidate, positions, options] of [
      [sell(2), [long(1)], { reduceOnlyMarket: true }],
      [sell(2), [long(1)], { reduceOnlyMarket: false }],
      [sell(2, false), [long(1)], { reduceOnlyMarket: true }],
      [sell(0.5), [long(1)], { reduceOnlyMarket: true, pendingCloses: 0.25 }],
      [sell(1), [], { reduceOnlyMarket: true }],
    ] as const) {
      const crate = cliClassifyExposure(candidate, positions as Position[], MARKET, options);
      expect(crate).toEqual(classifyExposure(candidate, positions as Position[], MARKET, options));
    }
    expect(cliClassifyExposure(sell(2), [long(1)], MARKET, { reduceOnlyMarket: true })).toMatchObject({
      reducingSize: 1,
      openingSize: 1,
    });
  });
});

/**
 * TEAL-1004: the web sends an add first and lets auto stop loss move the stops after it, so it must refuse where an
 * entry's attached stop cannot follow. The CLI moves no stop: it judges an add with every stop where it rests, so the
 * same add is refused on every venue, before anything is sent.
 */
describe("an add that needs a resting entry's attached stop moved", () => {
  // 0.1 long from 60,000 and 0.05 resting at 59,500, both stopped at 59,166.7: $100 of max loss, all of it used
  const tag = 'tsasl0123456789abcdef';
  const AT = 59_166.7;
  const book = () => ({
    positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
    orders: [
      stopOrder(PositionSide.Long, AT, 0, { id: 'auto', clientOrderId: tag, close: true }),
      limitEntry(PositionSide.Long, 59_500, 0.05, { id: 'entry', clientOrderId: tag, stopLoss: AT }),
    ],
  });
  const VENUES = ['hyperliquid', 'bitrue', 'lighter', 'mexc', 'bitunix', 'blofin', 'kucoin', 'bybit'];

  it('covers every held venue, and one that is not', () => {
    expect(VENUES.filter((venue) => attachedStopHeldBy(venue) === undefined)).toEqual(['bybit']);
  });

  it.each(VENUES)('is refused on %s with nothing sent, whatever the auto stop loss switch says', (name) => {
    for (const autoStopLoss of [true, false]) {
      settings = {
        status: 'known',
        settings: { ...ENABLED, autoStopLoss } as EnforcedRiskModeSettings,
        plannedStops: {},
      };
      const placeOrder = vi.fn(async () => ['venue-1']);
      const exchange = Object.assign(exchangeWith({ ...book(), placeOrder }), {
        name,
        capabilities: { freshPositions: true },
        readPositions: vi.fn(async () => []),
      }) as unknown as ExchangeLike;
      const orders = [marketBuy(0.05)];
      expect(() => prepareCliOrders(exchange, orders)).toThrow(EnforcedRiskRefusalError);
      expect(() => admitCliOpeningOrders(exchange, orders)).toThrow(/max loss/);
      expect(() =>
        gateCliAlgoStart(exchange, {
          symbol: MARKET.symbol,
          side: OrderSide.Buy,
          nativeSize: 0.05,
          reduceOnly: false,
          kind: 'chase',
        }),
      ).toThrow(/max loss/);
      expect(placeOrder).not.toHaveBeenCalled();
      resetCliEnforcedRiskLedgers();
    }
  });

  it('sends the same add once the entry is gone and there is room for it', () => {
    settings = { status: 'known', settings: ENABLED, plannedStops: {} };
    const { positions, orders } = book();
    const near = { ...orders[0], price: 59_500 };
    const exchange = exchangeWith({ positions, orders: [near] });
    expect(prepareCliOrder(exchange, marketBuy(0.05)).amount).toBe(0.05);
  });
});

// TEAL-1136, web's rule (TEAL-1132): the account's total is other currencies' money
describe('a percentage max loss waits for the balance of the coin the market is margined in', () => {
  const NOT_LOADED = 'Not sent. The account’s data is not loaded yet.';
  const row = (total: number) => ({ total, free: total, used: 0, upnl: 0 });
  // 1 contract = 1 USD, margined in BTC
  const INVERSE: Market = {
    ...MARKET,
    quote: 'USD',
    isInverse: true,
    precision: { amount: 1, price: 0.5 },
    limits: { amount: { min: 1, max: 10_000_000 }, leverage: { min: 1, max: 100 } },
  };
  const inverseLong = (contracts: number): Position => ({
    ...openPosition(PositionSide.Long, contracts, 60_000),
    contracts: contracts / 60_000,
    notional: contracts,
  });
  const COIN_QUOTED: Market = { ...MARKET, base: 'ETH', quote: 'BTC' };
  const dollarsOnly = { ...row(10_000), currencies: { USDT: row(10_000) } };

  const withBalance = (market: Market, balance: unknown, over: Parameters<typeof exchangeWith>[0] = {}) => {
    const exchange = exchangeWith({ ...over, market });
    (exchange.store as { balance: unknown }).balance = balance;
    return exchange;
  };
  const refusalOf = (run: () => unknown): unknown => {
    try {
      run();
    } catch (error) {
      return error;
    }
    return undefined;
  };
  const useMaxLoss = (maxLoss: EnforcedRiskModeSettings['maxLoss']) => {
    settings = { ...settings, settings: { ...ENABLED, maxLoss } } as typeof settings;
  };

  it.each([
    ['margined in its base coin', INVERSE],
    ['quoted in a coin', COIN_QUOTED],
  ])('refuses an opening on a market %s as not sent, and reserves nothing', (_name, market) => {
    const exchange = withBalance(market, dollarsOnly);
    const error = refusalOf(() => prepareCliOrder(exchange, marketBuy(1)));
    expect(error).toBeInstanceOf(EnforcedRiskRefusalError);
    expect(error).toMatchObject({ message: NOT_LOADED, outcome: 'notSent' });
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
    expect(report).not.toHaveBeenCalled();
  });

  it('refuses a script opening the same way', () => {
    const exchange = withBalance(INVERSE, dollarsOnly);
    const order = marketBuy(1) as PlaceOrderOpts;
    expect(refusalOf(() => admitCliOpeningOrders(exchange, [order]))).toMatchObject({
      message: NOT_LOADED,
      outcome: 'notSent',
    });
  });

  it.each(['chase', 'TWAP'] as const)('refuses an opening %s, and starts one that only closes', (kind) => {
    const start = (side: OrderSide) =>
      gateCliAlgoStart(
        withBalance(INVERSE, dollarsOnly, {
          positions: [inverseLong(100)],
          orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
        }),
        { symbol: MARKET.symbol, side, nativeSize: 50, reduceOnly: false, kind },
      );
    expect(refusalOf(() => start(OrderSide.Buy))).toMatchObject({ message: NOT_LOADED, outcome: 'notSent' });
    expect(start(OrderSide.Sell)).toBe(50);
  });

  it('sends an order that only closes, and refuses a flip whole', () => {
    const sell = (amount: number) =>
      prepareCliOrder(withBalance(INVERSE, dollarsOnly, { positions: [inverseLong(100)] }), {
        ...marketBuy(amount),
        side: OrderSide.Sell,
      });
    expect(sell(50)).toMatchObject({ amount: 50 });
    expect(refusalOf(() => sell(200))).toMatchObject({ message: NOT_LOADED, outcome: 'notSent' });
    expect(report).not.toHaveBeenCalled();
  });

  it('sizes from the coin’s own row once it arrives, whatever the account total reads', () => {
    const size = (total: number) =>
      prepareCliOrder(
        withBalance(INVERSE, { ...row(total), currencies: { USDT: row(10_000), BTC: row(0.5) } }),
        marketBuy(1_000_000),
      ).amount;
    const sized = size(10_000);
    expect(sized).toBeGreaterThan(0);
    expect(sized).toBeLessThan(1_000_000);
    resetCliEnforcedRiskLedgers();
    expect(size(NaN)).toBe(sized);
  });

  it.each([
    ['no currency is listed at all', INVERSE, row(10_000)],
    ['the list is empty', INVERSE, { ...row(10_000), currencies: {} }],
    ['the missing currency is USDT', MARKET, { ...row(10_000), currencies: { USDC: row(10_000) } }],
    ['the missing currency is USDC', { ...MARKET, quote: 'USDC' }, dollarsOnly],
  ])('keeps the account total where %s', (_name, market, balance) => {
    expect(prepareCliOrder(withBalance(market, balance), marketBuy(1_000_000)).amount).toBeGreaterThan(0);
  });

  it('reads Binance COIN-M’s missing coin as a real 0, not as unread', () => {
    const exchange = withBalance(INVERSE, { ...dollarsOnly, info: { coinMargined: true } });
    const error = refusalOf(() => prepareCliOrder(exchange, marketBuy(1)));
    expect(error).toBeInstanceOf(EnforcedRiskRefusalError);
    expect((error as Error).message).not.toBe(NOT_LOADED);
  });

  it('refuses a balance that is no number as not loaded too', () => {
    expect(refusalOf(() => prepareCliOrder(withBalance(MARKET, row(NaN)), marketBuy(1)))).toMatchObject({
      message: NOT_LOADED,
    });
  });

  it('never waits under a fixed max loss', () => {
    useMaxLoss({ kind: 'amount', value: 100 });
    expect(prepareCliOrder(withBalance(INVERSE, dollarsOnly), marketBuy(1_000_000)).amount).toBeGreaterThan(0);
  });
});

describe('an entry the engine refuses with a stop is refused by the gate (TEAL-1038)', () => {
  const on = (name: string, over: Parameters<typeof exchangeWith>[0] = {}) =>
    ({
      ...exchangeWith(over),
      name,
      readPositions: vi.fn(),
      capabilities: { freshPositions: true },
    }) as unknown as ExchangeLike;
  const limit = marketBuy(0.01, { type: OrderType.Limit, price: 59_500 });
  const NO_MARKET_STOP =
    "Not sent. This venue can't place a stop loss with a market order, and enforced risk mode needs one to open this position.";

  it.each(['cryptocom', 'derive', 'txflow', 'kraken', 'coinbase'])(
    '%s: a market entry from flat, with nothing reserved',
    (name) => {
      expect(() => prepareCliOrder(on(name), marketBuy(0.01))).toThrow(NO_MARKET_STOP);
      expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
    },
  );

  it('ApeX: only past its largest order', () => {
    const market = { ...MARKET, limits: { ...MARKET.limits, amount: { min: 0.001, max: 0.02 } } };
    expect(prepareCliOrder(on('apexomni', { market }), marketBuy(0.02)).stopLoss).toBe(59_000);
    resetCliEnforcedRiskLedgers();
    expect(() => prepareCliOrder(on('apexomni', { market }), marketBuy(0.03))).toThrow(
      /market order larger than 0\.02,/,
    );
  });

  it('Kraken: a market add beside a stopped position carries no stop, so it goes', () => {
    const exchange = on('kraken', {
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000)],
    });
    expect(prepareCliOrder(exchange, marketBuy(0.01)).stopLoss).toBeUndefined();
  });

  it.each(['cryptocom', 'derive', 'txflow'])("%s: a resting limit gives the venue's reason", (name) => {
    expect(() => prepareCliOrder(on(name), limit)).toThrow(
      "Not sent. This venue can't attach a stop loss to a resting order of this type.",
    );
  });

  it('Kraken: a resting limit says the CLI is what cannot attach it, and offers no market order', () => {
    let message = '';
    try {
      prepareCliOrder(on('kraken'), limit);
    } catch (error) {
      message = (error as Error).message;
    }
    expect(message).toBe("Not sent. The CLI can't attach a stop loss to a resting order yet.");
  });
});

describe('an opening waits until the size of the last fill is confirmed', () => {
  const INVERSE: Market = {
    ...MARKET,
    quote: 'USD',
    contractSize: 100,
    isInverse: true,
    precision: { amount: 1, price: 0.1 },
  };
  let held: number;
  let readPositions: ReturnType<typeof vi.fn>;
  /** What the exchange answers a positions read with, in contracts of 100 USD, and how long that takes. */
  let answer: { contracts: number; ms: number } | undefined;

  const inverseExchange = (name = 'okx', tickers = [{ symbol: MARKET.symbol, last: 60_000, mark: 60_000 }]) => {
    const stop = stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' });
    const exchange = exchangeWith({ market: INVERSE, orders: [stop] });
    held = 0;
    readPositions = vi.fn(async () => {
      if (!answer) return new Promise(() => undefined);
      await new Promise((resolve) => setTimeout(resolve, answer!.ms));
      held = answer.contracts;
      return { open: [], skipped: [] };
    });
    const store = { ...exchange.store!, tickers };
    Object.assign(store.loaded!, { positionsComplete: true });
    Object.defineProperty(store, 'positions', {
      get: () =>
        held === 0
          ? []
          : [{ ...openPosition(PositionSide.Long, held, 60_000), contracts: held / 600, notional: held * 100 }],
    });
    return Object.assign(exchange, {
      name,
      store,
      capabilities: { freshPositions: name === 'okx' || name === 'blofin' },
      refreshAccountOrders: vi.fn(async () => undefined),
      readPositions,
    }) as unknown as ExchangeLike;
  };
  /** 10 contracts bought elsewhere, with no price stated. */
  const unpricedFill = (exchange: ExchangeLike) =>
    noteCliEnforcedRiskFill(exchange, {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      price: 0,
      amount: 1_000 / 60_000,
      orderId: 'elsewhere',
    } as OrderFillEvent);
  const buy = (extra: Partial<PlaceOrderOpts> = {}) => marketBuy(5, extra);
  const send = (exchange: ExchangeLike, order: PlaceOrderOpts) => {
    const prepared = prepareCliOrder(exchange, order);
    return exchange.placeOrder!(prepared);
  };

  beforeEach(() => {
    vi.useFakeTimers();
    answer = { contracts: 10, ms: 100 };
  });

  it('waits for the read and is checked with what it shows', async () => {
    const place = vi.fn(async () => ['venue-1']);
    const exchange = inverseExchange();
    exchange.placeOrder = place;
    unpricedFill(exchange);
    const sent = send(exchange, buy());
    await vi.advanceTimersByTimeAsync(90);
    expect(place).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(60);
    await sent;
    expect(readPositions).toHaveBeenCalledTimes(1);
    expect(place).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 5 }));
  });

  it('is sized down by what the read shows', async () => {
    answer = { contracts: 52, ms: 100 };
    const place = vi.fn(async (_order: PlaceOrderOpts) => ['venue-1']);
    const exchange = inverseExchange();
    exchange.placeOrder = place;
    unpricedFill(exchange);
    const sent = send(exchange, buy());
    await vi.advanceTimersByTimeAsync(150);
    await sent;
    expect(place).toHaveBeenCalledTimes(1);
    expect(place.mock.calls[0][0].amount).toBeGreaterThan(0);
    expect(place.mock.calls[0][0].amount).toBeLessThan(5);
  });

  it('counts the stand-in size after 2 seconds without an answer, and never refuses an order that fits', async () => {
    answer = undefined;
    const place = vi.fn(async () => ['venue-1']);
    const exchange = inverseExchange();
    exchange.placeOrder = place;
    unpricedFill(exchange);
    const sent = send(exchange, buy());
    await vi.advanceTimersByTimeAsync(1_900);
    expect(place).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(100);
    await sent;
    expect(place).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 5 }));
  });

  it('refuses with the reason where nothing says how much filled', async () => {
    answer = undefined;
    const exchange = inverseExchange('okx', []);
    unpricedFill(exchange);
    exchange.store!.tickers = [{ symbol: MARKET.symbol, last: 60_000, mark: 60_000 }] as never;
    const sent = expect(send(exchange, buy())).rejects.toThrow(
      'Not sent. The size of your last BTCUSDT fill is not confirmed yet. Try again in a moment.',
    );
    await vi.advanceTimersByTimeAsync(2_000);
    await sent;
    answer = { contracts: 10, ms: 100 };
    const algo = {
      symbol: MARKET.symbol,
      side: OrderSide.Buy,
      nativeSize: 5,
      reduceOnly: false,
      kind: 'chase',
    } as const;
    expect(() => gateCliAlgoStart(exchange, algo)).toThrow('Not started. The size of your last BTCUSDT fill');
  });

  it('never makes a close, a stop or another symbol wait', async () => {
    answer = undefined;
    const place = vi.fn(async () => ['venue-1']);
    const exchange = inverseExchange('okx', []);
    exchange.placeOrder = place;
    unpricedFill(exchange);
    const stop = { type: OrderType.StopLoss, side: OrderSide.Sell, price: 59_000, reduceOnly: true };
    await send(exchange, buy({ side: OrderSide.Sell, reduceOnly: true }));
    await send(exchange, buy(stop));
    expect(place).toHaveBeenCalledTimes(2);
    await awaitCliAlgoFillSizes(exchange, { symbol: MARKET.symbol, reduceOnly: true, kind: 'chase' });
    await awaitCliAlgoFillSizes(exchange, { symbol: 'ETHUSD', reduceOnly: false, kind: 'chase' });
  });

  it('waits once for a whole batch', async () => {
    answer = undefined;
    const placeOrders = vi.fn(async (orders: PlaceOrderOpts[]) => orders.map((_, i) => `v${i}`));
    const exchange = Object.assign(inverseExchange(), { placeOrders });
    unpricedFill(exchange);
    const sent = exchange.placeOrders!(prepareCliOrders(exchange, [buy(), buy(), buy()]));
    await vi.advanceTimersByTimeAsync(2_000);
    await sent;
    expect(placeOrders).toHaveBeenCalledTimes(1);
  });

  it('starts a chase or a TWAP once the size is confirmed', async () => {
    const exchange = inverseExchange();
    unpricedFill(exchange);
    let ready = false;
    const waited = awaitCliAlgoFillSizes(exchange, { symbol: MARKET.symbol, reduceOnly: false, kind: 'TWAP' }).then(
      () => (ready = true),
    );
    await vi.advanceTimersByTimeAsync(90);
    expect(ready).toBe(false);
    await vi.advanceTimersByTimeAsync(60);
    await waited;
  });

  describe.each([0, -5_000, 5_000])('by the read an engine dates, its clock %i ms ahead', (ahead) => {
    let readAt: number | undefined;
    const dated = (name: string, hedged = false) => {
      const exchange = Object.assign(inverseExchange(name), {
        engineTime: () => Date.now() + ahead,
        getHealth: () => ({ positionsRequestedAt: readAt === undefined ? undefined : readAt + ahead }),
      });
      const row = (side: PositionSide, size: number) => ({
        ...openPosition(side, size, 60_000),
        contracts: size / 600,
        notional: size * 100,
        ...(hedged ? { positionMode: PositionMode.Hedged } : {}),
      });
      const show = (long: number, short = 0) =>
        Object.defineProperty(exchange.store!, 'positions', {
          configurable: true,
          value: [
            ...(long > 0 ? [row(PositionSide.Long, long)] : []),
            ...(short > 0 ? [row(PositionSide.Short, short)] : []),
          ],
        });
      return { exchange, show };
    };
    const fillOf = (exchange: ExchangeLike, side: OrderSide, contracts: number) =>
      noteCliEnforcedRiskFill(exchange, {
        symbol: MARKET.symbol,
        side,
        price: 0,
        amount: (contracts * 100) / 60_000,
        orderId: `elsewhere-${side}`,
      } as OrderFillEvent);

    beforeEach(() => {
      readAt = undefined;
    });

    it.each(
      // MEXC takes no inverse order from the CLI: its fills are tested on the ledger
      ['kucoin'].flatMap((name) =>
        [
          {
            held: 4,
            fills: [
              [OrderSide.Buy, 2],
              [OrderSide.Sell, 1],
            ],
            left: 5,
          },
          { held: 4, fills: [[OrderSide.Buy, 2]], left: 3 },
          {
            held: 4,
            fills: [
              [OrderSide.Buy, 2],
              [OrderSide.Sell, 2],
            ],
            left: 4,
          },
          { held: 4, fills: [[OrderSide.Sell, 1]], left: 3 },
        ].flatMap((fills) => [true, false].map((priced) => ({ name, priced, ...fills }))),
      ) as { name: string; priced: boolean; held: number; fills: [OrderSide, number][]; left: number }[],
    )(
      'settles every fill before it on $name: $held to $left, priced $priced',
      async ({ name, priced, held, fills, left }) => {
        const place = vi.fn(async () => ['venue-1']);
        const { exchange, show } = dated(name);
        exchange.placeOrder = place;
        show(held);
        const { tickers } = exchange.store!;
        if (!priced) exchange.store!.tickers = [];
        for (const [side, contracts] of fills) fillOf(exchange, side, contracts);
        exchange.store!.tickers = tickers;
        const heard = Date.now();
        const sent = send(exchange, buy({ amount: 1 }));
        await vi.advanceTimersByTimeAsync(300);
        show(left);
        readAt = heard - 1; // asked for before the fills
        await vi.advanceTimersByTimeAsync(300);
        expect(place).not.toHaveBeenCalled();
        readAt = heard + 100;
        await vi.advanceTimersByTimeAsync(25);
        await sent;
        expect(place).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 1 }));
        // and nothing is left to wait for, or to count beside the position
        const next = prepareCliOrder(exchange, buy({ amount: 1 }));
        expect(next.amount).toBe(1);
        expect(cliLedgerOf(ACCOUNT).journals.flatMap((journal) => journal.fills)).toEqual([]);
      },
    );

    it.each([
      { side: OrderSide.Sell, hedged: false },
      { side: OrderSide.Sell, hedged: true },
      { side: OrderSide.Buy, hedged: true },
    ])('confirms a $side opening beside its own side, hedge mode $hedged', async ({ side, hedged }) => {
      const place = vi.fn(async () => ['venue-1']);
      const { exchange, show } = dated('kucoin', hedged);
      exchange.placeOrder = place;
      const short = side === OrderSide.Sell;
      const held = (size: number) => (short ? show(0, size) : show(size));
      exchange.store!.orders = [stopOrder(short ? PositionSide.Short : PositionSide.Long, short ? 61_000 : 59_000)];
      held(4);
      fillOf(exchange, side, 2);
      const sent = send(exchange, buy({ side, amount: 1 }));
      await vi.advanceTimersByTimeAsync(100);
      expect(place).not.toHaveBeenCalled();
      held(6);
      readAt = Date.now();
      await vi.advanceTimersByTimeAsync(25);
      await sent;
      expect(place).toHaveBeenCalledTimes(1);
    });
  });

  it('says why when the wait ran out and the order is cut or refused', async () => {
    answer = undefined;
    const note = 'The size of your last BTCUSDT fill is not confirmed yet. Try again in a moment.';
    const exchange = inverseExchange();
    unpricedFill(exchange);
    const cut = send(exchange, buy({ amount: 500 }));
    await vi.advanceTimersByTimeAsync(2_000);
    await cut;
    expect(report).toHaveBeenCalledWith(expect.stringMatching(new RegExp(`^Sized down from 500 .*${note}$`)));
    held = 100;
    const refused = expect(send(exchange, buy())).rejects.toThrow(
      new RegExp(`^Not sent\\. The trade already .*${note}$`),
    );
    await vi.advanceTimersByTimeAsync(2_000);
    await refused;
  });

  it.each([OrderType.StopLoss, OrderType.TakeProfit])(
    'never makes a %s wait that is not marked reduce-only',
    async (type) => {
      answer = undefined;
      const exchange = inverseExchange('okx', []);
      unpricedFill(exchange);
      const price = type === OrderType.StopLoss ? 59_000 : 61_000;
      let settled = false;
      void Promise.resolve()
        .then(() => send(exchange, buy({ type, side: OrderSide.Sell, price })))
        .finally(() => (settled = true))
        .catch((error: Error) => expect(error.message).not.toContain('not confirmed yet'));
      await vi.advanceTimersByTimeAsync(0);
      expect(settled).toBe(true);
    },
  );
});
