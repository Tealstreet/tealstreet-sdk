import type { ExchangeLike } from '../../types';
import type { Market, Order, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskModeSettings } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import type { CliEnforcedRiskSettingsRead } from './host';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide, OrderStopTriggerType, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { enforceOpeningRisk } from '@tealstreet/script-api-core/src/order/enforcedRisk';
import {
  enforcedRiskBook,
  INVERSE_BTCUSD,
  LINEAR_BTCUSDT,
  limitEntry,
  openPosition,
  stopOrder,
} from '@tealstreet/script-api-core/src/order/enforcedRisk.fixtures';
import { attachedStopHeldBy } from '@tealstreet/script-api-core/src/order/enforcedRiskPlannedStopVenues';
import { DEFAULT_ENFORCED_RISK_MODE } from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';
import { prepareCliOrder, prepareCliOrders } from '../prepareCliOrder';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import {
  admitCliOpeningOrders,
  EnforcedRiskRefusalError,
  gateCliAlgoStart,
  installCliEnforcedRiskSettlement,
  resetCliEnforcedRiskLedgers,
} from './gate';
import { setCliEnforcedRiskHost } from './host';
import { cliLedgerOf } from './ledger';

/**
 * TEAL-471: the CLI gates openings through the shared core, in cap mode, exactly as web does. These pin the
 * CLI host: the setting it reads, the book it builds, the reservation that prices the next order beside the
 * last one, and the chase/TWAP start rule (Sam, 2026-12-13).
 */

const ACCOUNT = 'main';
const MARKET: Market = { ...LINEAR_BTCUSDT, reduceOnlyMarket: true };
const ENABLED: EnforcedRiskModeSettings = { ...DEFAULT_ENFORCED_RISK_MODE, enabled: true };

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
      loaded: { positions: true },
    },
    placeOrder: over.placeOrder ?? vi.fn(async () => ['venue-1']),
  }) as unknown as ExchangeLike;

let settings: CliEnforcedRiskSettingsRead;
const report = vi.fn();

const marketBuy = (amount: number, extra: Partial<PlaceOrderOpts> = {}) => ({
  symbol: MARKET.symbol,
  side: OrderSide.Buy,
  type: OrderType.Market,
  amount,
  ...extra,
});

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
    settings = { status: 'known', settings: DEFAULT_ENFORCED_RISK_MODE, plannedStops: {} };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    settings = { status: 'off' };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    expect(report).not.toHaveBeenCalled();
  });

  it('leaves an exempt account alone', () => {
    settings = {
      ...settings,
      settings: { ...ENABLED, accountOverrides: { [ACCOUNT]: { exempt: true } } },
    } as typeof settings;
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
  });

  it('leaves spot alone', () => {
    const spot = { ...MARKET, isSpot: true };
    expect(prepareCliOrder(exchangeWith({ market: spot }), marketBuy(1)).amount).toBe(1);
  });
});

describe('openings cap through the shared core (Sam, 2026-12-11)', () => {
  it('sizes an oversized market buy down to what the core admits, with the planned stop attached, and says so', () => {
    const sent = prepareCliOrder(exchangeWith(), marketBuy(1, { slTriggerType: OrderStopTriggerType.LastPrice }));
    // the core's own answer for the same book: one policy, not a CLI copy of it
    const core = enforceOpeningRisk(
      enforcedRiskBook({ market: MARKET, plannedStops: { long: 59_000 }, attachedStopOnResting: false }),
      { side: OrderSide.Buy, legs: [{ price: 60_000, nativeSize: 1, marketFilled: true }] },
      'cap',
    );
    expect(core.send).toBe(true);
    expect(sent.amount).toBe(core.send ? core.nativeSize : NaN);
    expect(sent.amount).toBeGreaterThan(0);
    expect(sent.amount).toBeLessThan(1);
    expect(sent.stopLoss).toBe(59_000);
    expect(sent.slTriggerType).toBe(OrderStopTriggerType.MarkPrice);
    expect(report).toHaveBeenCalledWith(
      expect.stringMatching(/^Sized down from 1 to 0\.\d+ to fit the max loss of 100 USDT\.$/),
    );
  });

  it.each([
    ['uta', OrderStopTriggerType.MarkPrice],
    ['classic', OrderStopTriggerType.LastPrice],
    [undefined, OrderStopTriggerType.LastPrice],
  ] as const)('selects the supported Bitget %s entry stop trigger', (bitgetAccountMode, expected) => {
    const exchange = {
      ...exchangeWith(),
      name: 'bitget',
      bitgetAccountMode,
      readPositions: vi.fn(),
      capabilities: { freshPositions: true },
    };
    const sent = prepareCliOrder(exchange, marketBuy(0.01, { slTriggerType: OrderStopTriggerType.LastPrice }));
    expect(sent.stopLoss).toBe(59_000);
    expect(sent.slTriggerType).toBe(expected);
  });

  it.each([
    [undefined, undefined],
    [OrderStopTriggerType.LastPrice, OrderStopTriggerType.LastPrice],
  ])("leaves a governed KuCoin bracket on the caller's TP/SL sources (%s, %s)", (slTriggerType, tpTriggerType) => {
    const exchange = { ...exchangeWith(), name: 'kucoin' };
    const sent = prepareCliOrder(exchange, marketBuy(0.01, { takeProfit: 62_000, slTriggerType, tpTriggerType }));
    expect(sent).toMatchObject({ stopLoss: 59_000, takeProfit: 62_000 });
    expect(sent.slTriggerType).toBe(slTriggerType);
    expect(sent.tpTriggerType).toBe(tpTriggerType);
  });

  it('uses Mark for a governed KuCoin stop without a TP', () => {
    const exchange = { ...exchangeWith(), name: 'kucoin' };
    const sent = prepareCliOrder(exchange, marketBuy(0.01, { slTriggerType: OrderStopTriggerType.LastPrice }));
    expect(sent.slTriggerType).toBe(OrderStopTriggerType.MarkPrice);
  });

  it('drops a stray TP source from a governed KuCoin stop without a TP', () => {
    // KuCoin sends one shared source, the TP's when one is set, so a stray TP source would override Mark.
    const exchange = { ...exchangeWith(), name: 'kucoin' };
    const sent = prepareCliOrder(exchange, marketBuy(0.01, { tpTriggerType: OrderStopTriggerType.LastPrice }));
    expect(sent.slTriggerType).toBe(OrderStopTriggerType.MarkPrice);
    expect(sent.tpTriggerType).toBeUndefined();
  });

  it.each([['bitget', { slTriggerType: OrderStopTriggerType.IndexPrice }, /cannot trigger from Index price/]] as const)(
    'refuses conflicting %s trigger preferences before sending or reserving',
    (name, extra, message) => {
      const exchange = {
        ...exchangeWith(),
        name,
        ...(name === 'bitget'
          ? { bitgetAccountMode: 'uta' as const, readPositions: vi.fn(), capabilities: { freshPositions: true } }
          : {}),
      };
      const order = marketBuy(0.01, extra);

      expect(() => exchange.placeOrder(prepareCliOrder(exchange, order))).toThrow(message);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
      expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
      expect(prepareCliOrder(exchange, marketBuy(0.01)).slTriggerType).toBe(OrderStopTriggerType.MarkPrice);
    },
  );

  it.each([
    ['bitget', 'uta'],
    ['bitget', 'classic'],
    ['bitgetusdc', 'uta'],
    ['bitgetusdc', 'classic'],
    ['bitgetinverse', undefined],
  ] as const)('refuses an Index stop on %s (%s) instead of sending it as Mark', (name, bitgetAccountMode) => {
    const exchange = {
      ...exchangeWith(),
      name,
      bitgetAccountMode,
      readPositions: vi.fn(),
      capabilities: { freshPositions: true },
    };
    const order = marketBuy(0.01, { slTriggerType: OrderStopTriggerType.IndexPrice });

    expect(() => exchange.placeOrder(prepareCliOrder(exchange, order))).toThrow(/cannot trigger from Index price/);
    expect(exchange.placeOrder).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('keeps the attached sources of a KuCoin buy that only reduces a short', () => {
    const exchange = {
      ...exchangeWith({ positions: [openPosition(PositionSide.Short, 0.05, 60_000)] }),
      name: 'kucoin',
    };
    const sent = prepareCliOrder(
      exchange,
      marketBuy(0.01, {
        stopLoss: 59_000,
        slTriggerType: OrderStopTriggerType.LastPrice,
        takeProfit: 62_000,
        tpTriggerType: OrderStopTriggerType.LastPrice,
      }),
    );

    expect(sent).toMatchObject({
      reduceOnly: true,
      slTriggerType: OrderStopTriggerType.LastPrice,
      tpTriggerType: OrderStopTriggerType.LastPrice,
    });
  });

  it.each([undefined, 62_000])(
    'keeps the caller stop source of a Binance buy that only reduces a short (TP %s)',
    (takeProfit) => {
      const exchange = exchangeWith({ positions: [openPosition(PositionSide.Short, 0.05, 60_000)] });
      const sent = prepareCliOrder(
        exchange,
        marketBuy(0.01, { stopLoss: 59_000, slTriggerType: OrderStopTriggerType.LastPrice, takeProfit }),
      );

      expect(sent).toMatchObject({ reduceOnly: true, slTriggerType: OrderStopTriggerType.LastPrice });
    },
  );

  it('overrides an explicit Last stop for a governed opening and preserves it outside enforced risk', () => {
    const order = marketBuy(0.01, { stopLoss: 59_000, slTriggerType: OrderStopTriggerType.LastPrice });
    expect(prepareCliOrder(exchangeWith(), order).slTriggerType).toBe(OrderStopTriggerType.MarkPrice);

    setCliEnforcedRiskHost(undefined);
    expect(prepareCliOrder(exchangeWith(), order).slTriggerType).toBe(OrderStopTriggerType.LastPrice);
  });

  it('sends a fitting order as it is, without a warning', () => {
    const sent = prepareCliOrder(exchangeWith(), marketBuy(0.01));
    expect(sent.amount).toBe(0.01);
    expect(report).not.toHaveBeenCalled();
  });

  it('refuses with the core message when the trade has no stop', () => {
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
  const INVERSE: Market = { ...INVERSE_BTCUSD, id: MARKET.id, symbol: MARKET.symbol, reduceOnlyMarket: true };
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
          positions: [openPosition(PositionSide.Long, 100, 60_000, INVERSE)],
          orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' })],
        }),
        { symbol: MARKET.symbol, side, nativeSize: 50, reduceOnly: false, kind },
      );
    expect(refusalOf(() => start(OrderSide.Buy))).toMatchObject({ message: NOT_LOADED, outcome: 'notSent' });
    expect(start(OrderSide.Sell)).toBe(50);
  });

  it('sends an order that only closes, and refuses a flip whole', () => {
    const sell = (amount: number) =>
      prepareCliOrder(
        withBalance(INVERSE, dollarsOnly, { positions: [openPosition(PositionSide.Long, 100, 60_000, INVERSE)] }),
        { ...marketBuy(amount), side: OrderSide.Sell },
      );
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
