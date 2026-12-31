import type { CommandContext } from '../../commands/Command';
import type { ExchangeLike } from '../../types';
import type { Market, Order, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { CliEnforcedRiskHost, CliEnforcedRiskSettingsRead } from './host';
import type { CliAdmitInput } from './host';
import type { CliAdmitOutcome, CliAlgoStartOutcome, EnforcedRiskReservation, EnforcedRiskReservations } from './policy';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide, OrderStopTriggerType, OrderType } from '@tealstreet/safe-cex/src/types';
import { StopCommand } from '../../commands/trading/StopCommand';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';
import { prepareCliOrder } from '../prepareCliOrder';
import { cliTradeSpec } from './book';
import {
  admitCliOpeningOrders,
  checkCliOrderAtSend,
  asAutoStopSend,
  editTraderStop,
  EnforcedRiskRefusalError,
  gateCliAlgoStart,
  installCliEnforcedRiskSettlement,
  noteCliEnforcedRiskFill,
  resetCliEnforcedRiskLedgers,
} from './gate';
import { setCliEnforcedRiskHost } from './host';
import { cliLedgerOf, noteCliPositions } from './ledger';
import { cliClassifyExposure, decodeWire, encodeWire, EnforcedRiskPolicyError, setEnforcedRiskPolicy } from './policy';

/**
 * The host plumbing around the crate (TEAL-751), against a fake `enforcedRiskCall`: what the host sends, how it
 * applies each answer, and that it fails closed. The crate's own answers are pinned by `gate.wasm.test.ts`.
 */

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
};

const exchangeWith = (placeOrder: ExchangeLike['placeOrder'] = vi.fn(async () => ['venue-1'])): ExchangeLike =>
  ({
    name: 'binance',
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    store: {
      markets: [MARKET],
      tickers: [{ symbol: MARKET.symbol, last: 60_000, bid: 59_999, ask: 60_001 }],
      positions: [],
      orders: [],
      loaded: { positions: true },
    },
    sliceMinimum: () => ({ step: 0.001, minimum: 0.001, contracts: false }),
    placeOrder,
  }) as unknown as ExchangeLike;

const marketBuy = (amount: number, extra: Partial<PlaceOrderOpts> = {}) => ({
  symbol: MARKET.symbol,
  side: OrderSide.Buy,
  type: OrderType.Market,
  amount,
  ...extra,
});

const held = (sendId: string): EnforcedRiskReservation => ({
  sendId,
  symbol: MARKET.symbol,
  side: OrderSide.Buy,
  venueOrderIds: [],
  clientIds: [],
});

type Inputs = Record<string, unknown>;
let admit: (input: Inputs) => CliAdmitOutcome;
let algoStart: (input: Inputs) => CliAlgoStartOutcome;
let calls: { op: string; input: Inputs }[];
let governed: string | undefined;

/** A crate stand-in: scripted admissions, and a ledger that applies the steps the host asks for. */
const fakeCall = (op: string, text: string): string => {
  const input = decodeWire<Inputs>(text);
  calls.push({ op, input });
  const ok = (value: unknown) => encodeWire({ ok: value });
  switch (op) {
    case 'cliAdmitOrder':
      return ok(admit(input));
    case 'cliAlgoStart':
      return ok(algoStart(input));
    case 'cliGovernedAccount':
      return ok(governed ? { kind: 'governed', account: governed } : { kind: 'ungoverned' });
    case 'legPositions':
      return ok({ legs: { net: 0, long: 0, short: 0 } });
    case 'isHedgedTrade':
      return ok(input.accountHedged);
    case 'isWorkingOpeningRow':
      return ok(false);
    case 'classifyExposure':
      return ok({ reducingSize: 1, openingSize: 1, openingSide: 'short', unknown: false });
    case 'reservationOp': {
      const { state: held, op: step } = input as { state: EnforcedRiskReservations | null; op: Inputs };
      const state = held ?? { sends: [], journals: [] };
      if (step.op === 'releaseNotSent')
        return ok({ state: { ...state, sends: state.sends.filter((r) => r.sendId !== step.id) } });
      if (step.op === 'acknowledgeSend') {
        const ack = step.ack as { venueOrderIds?: string[]; readAfter: number };
        return ok({
          state: {
            ...state,
            sends: state.sends.map((r) =>
              r.sendId === step.id
                ? { ...r, venueOrderIds: ack.venueOrderIds ?? r.venueOrderIds, readAfter: ack.readAfter }
                : r,
            ),
          },
        });
      }
      return ok({ state });
    }
    default:
      return encodeWire({ error: `unknown op ${op}` });
  }
};

/** Admit at `amount`, reserving the send under the id the host minted. */
const admitting =
  (amount: number, extra: Partial<Extract<CliAdmitOutcome, { kind: 'admitted' }>> = {}) =>
  (input: Inputs): CliAdmitOutcome => ({
    kind: 'admitted',
    amount,
    ledger: { sends: [held(input.sendId as string)], journals: [] },
    reserved: true,
    sentBrackets: {},
    ...extra,
  });

let settings: CliEnforcedRiskSettingsRead;
const report = vi.fn();
let host: CliEnforcedRiskHost;

beforeEach(() => {
  resetCliEnforcedRiskLedgers();
  report.mockReset();
  calls = [];
  governed = undefined;
  admit = () => ({ kind: 'ungoverned' });
  algoStart = () => ({ kind: 'ungoverned' });
  settings = { status: 'known', settings: { enabled: true }, plannedStops: {} };
  host = { readSettings: () => settings, accountOf: () => ACCOUNT, report };
  setCliEnforcedRiskHost(host);
  setEnforcedRiskPolicy(fakeCall);
});

afterEach(() => {
  setCliEnforcedRiskHost(undefined);
  setEnforcedRiskPolicy(undefined);
  vi.restoreAllMocks();
});

const algo = (reduceOnly = false) =>
  ({ symbol: MARKET.symbol, side: OrderSide.Buy, nativeSize: 2, reduceOnly, kind: 'TWAP' }) as const;

describe('the CLI splits a script close with the crate (review of #4355)', () => {
  it("asks the crate's classifyExposure, with the position and market as its book", () => {
    const candidate = { side: OrderSide.Sell, legs: [{ price: 100, nativeSize: 2, marketFilled: true }] };
    const positions = [{ symbol: MARKET.symbol, side: 'long', contracts: 1 }] as never;
    expect(cliClassifyExposure(candidate, positions, MARKET, { reduceOnlyMarket: true })).toEqual({
      reducingSize: 1,
      openingSize: 1,
      openingSide: 'short',
      unknown: false,
    });
    expect(calls.at(-1)).toEqual({
      op: 'classifyExposure',
      input: { candidate, book: { positions, ctx: { market: MARKET } }, options: { reduceOnlyMarket: true } },
    });
  });
});

describe('a pushed settings revision no read has caught up with (review of #4355)', () => {
  it('refuses an opening NotSent until the read lands, and lets a close through', () => {
    admit = admitting(1);
    settings = { status: 'updating', settings: { enabled: true }, plannedStops: {} };
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow('settings are updating');
    expect(calls.some((c) => c.op === 'cliAdmitOrder')).toBe(false);
    expect(prepareCliOrder(exchangeWith(), marketBuy(1, { reduceOnly: true })).amount).toBe(1);
    settings = { status: 'known', settings: { enabled: true }, plannedStops: {} };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
  });
});

describe('Auto SL waits for the settings itself (review of #4355)', () => {
  const updating = (cause?: string): CliEnforcedRiskSettingsRead => ({
    status: 'updating',
    settings: { enabled: true },
    plannedStops: {},
    ...(cause ? { cause } : {}),
  });

  it('defers an opening whose settings are updating to the Auto SL host, and refuses its algo at start', async () => {
    settings = updating();
    const tightenThenAdmit = vi.fn(async ({ inputOf, apply }) => {
      // the read landed while the host waited
      settings = { status: 'known', settings: { enabled: true }, plannedStops: {} };
      return apply(admitting(1)(inputOf()));
    });
    host = { ...host, autoStop: { active: () => true, tightenThenAdmit } as never };
    setCliEnforcedRiskHost(host);
    const exchange = exchangeWith();
    const placeOrder = vi.mocked(exchange.placeOrder!);
    expect(() => gateCliAlgoStart(exchange, algo())).toThrow('settings are updating');
    const prepared = prepareCliOrder(exchange, marketBuy(1));
    expect(tightenThenAdmit).not.toHaveBeenCalled();
    await exchange.placeOrder!(prepared);
    expect(tightenThenAdmit).toHaveBeenCalledTimes(1);
    expect(placeOrder).toHaveBeenCalledTimes(1);
  });

  it('gives the cause the host knows', () => {
    settings = updating('your enforced risk settings have not been read yet (the server answered 503)');
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow('the server answered 503');
  });
});

describe('an opening whose market has not loaded (TEAL-1250)', () => {
  const unloaded = (): ExchangeLike => {
    const exchange = exchangeWith();
    exchange.store!.markets = [];
    return exchange;
  };

  it('refuses with the cause, where it would have passed as ungoverned', () => {
    const cause = 'the market for BTCUSDT has not loaded; try again in a moment';
    expect(() => admitCliOpeningOrders(unloaded(), [marketBuy(1)])).toThrow(
      `Not sent. Enforced risk mode could not check this order: ${cause}.`,
    );
    expect(() => gateCliAlgoStart(unloaded(), algo())).toThrow(
      `Not started. Enforced risk mode could not check this TWAP: ${cause}.`,
    );
  });

  it('lets a close through, and an opening with the mode off', () => {
    expect(admitCliOpeningOrders(unloaded(), [marketBuy(1, { reduceOnly: true })])).toBeUndefined();
    expect(gateCliAlgoStart(unloaded(), algo(true))).toBe(2);
    settings = { status: 'known', settings: { enabled: false }, plannedStops: {} };
    expect(admitCliOpeningOrders(unloaded(), [marketBuy(1)])).toBeUndefined();
    expect(gateCliAlgoStart(unloaded(), algo())).toBe(2);
  });
});

describe('the wire', () => {
  it('carries non-finite numbers as $f both ways, as the parity oracle does', () => {
    const text = encodeWire({ a: NaN, b: Infinity, c: -Infinity, d: 1, e: undefined });
    expect(text).toBe('{"a":{"$f":"NaN"},"b":{"$f":"Infinity"},"c":{"$f":"-Infinity"},"d":1}');
    const back = decodeWire<{ a: number; b: number; c: number; d: number }>(text);
    expect(back.a).toBeNaN();
    expect(back).toMatchObject({ b: Infinity, c: -Infinity, d: 1 });
  });
});

describe('it fails closed without the crate', () => {
  beforeEach(() => setEnforcedRiskPolicy(undefined));

  it('refuses a governed opening NotSent, and starts no opening algo', () => {
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow(EnforcedRiskRefusalError);
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow(
      'Not sent. Enforced risk mode could not check this order: the enforced risk engine is not loaded.',
    );
    expect(() => gateCliAlgoStart(exchangeWith(), algo())).toThrow(/^Not started\. .*could not check this TWAP/);
  });

  it('never blocks a close on reading the stored settings, which needs the engine; an opening refuses NotSent', () => {
    // the real host parses the stored mode through the crate (`withEnforcedRiskDefaults`)
    host = {
      ...host,
      readSettings: () => {
        throw new EnforcedRiskPolicyError('the enforced risk engine is not loaded');
      },
    };
    setCliEnforcedRiskHost(host);
    expect(prepareCliOrder(exchangeWith(), marketBuy(1, { reduceOnly: true })).amount).toBe(1);
    expect(gateCliAlgoStart(exchangeWith(), algo(true))).toBe(2);
    expect(() => noteCliEnforcedRiskFill(exchangeWith(), { symbol: MARKET.symbol } as never)).not.toThrow();
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow(
      'Not sent. Enforced risk mode could not check this order: the enforced risk engine is not loaded.',
    );
  });

  it('never blocks a close, and passes everything while the mode is off or there is no host', () => {
    expect(prepareCliOrder(exchangeWith(), marketBuy(1, { reduceOnly: true })).amount).toBe(1);
    expect(gateCliAlgoStart(exchangeWith(), algo(true))).toBe(2);
    settings = { status: 'known', settings: { enabled: false }, plannedStops: {} };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    settings = { status: 'off' };
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
    setCliEnforcedRiskHost(undefined);
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(1);
  });

  it('refuses an opening the crate cannot decode, and still passes a close', () => {
    setEnforcedRiskPolicy(() => encodeWire({ error: 'invalid input' }));
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow(
      'Not sent. Enforced risk mode could not check this order: invalid input.',
    );
    expect(prepareCliOrder(exchangeWith(), marketBuy(1, { close: true })).amount).toBe(1);
  });
});

describe('the host sends the store as data and applies the answer', () => {
  it('reads the trade, the account and the ledger into the admission input', () => {
    admit = admitting(0.5);
    prepareCliOrder(exchangeWith(), marketBuy(1, { stopLoss: 59_000 }));
    const input = calls.find((c) => c.op === 'cliAdmitOrder')!.input as Record<string, never>;
    expect(input).toMatchObject({
      settings,
      account: ACCOUNT,
      freshPositionsRead: false,
      ledger: null,
      sentBrackets: {},
      order: { symbol: MARKET.symbol, side: OrderSide.Buy, type: OrderType.Market, amount: 1, stopLoss: 59_000 },
      chases: [],
      twaps: [],
    });
    expect(input.sendId).toMatch(/^cli-send:\d+$/);
    expect(input.trade).toMatchObject({
      exchangeName: 'binance',
      minimumAmount: 0.001,
      maximumAmount: 1_000,
      reduceOnlyMarket: true,
      positionsLoaded: true,
      referencePrice: 60_000,
      bid: 59_999,
      ask: 60_001,
      lotStep: 0.001,
    });
    // no balance loaded: NaN crosses the wire and comes back NaN
    expect((input.trade as { adjustedBalance: number }).adjustedBalance).toBeNaN();
  });

  it("hands the crate the engine's smallest order, never the published amount, which OKX states in coins", () => {
    const exchange = Object.assign(exchangeWith(), {
      sliceMinimum: (_symbol: string, order?: { market?: boolean; reduceOnly?: boolean }) =>
        order?.reduceOnly ? { step: 0.01, minimum: order.market ? 0.02 : 0.01, contracts: true } : undefined,
    });
    exchange.store!.markets = [{ ...MARKET, limits: { ...MARKET.limits, amount: { min: 10, max: 1_000 } } }];
    prepareCliOrder(exchange, marketBuy(0.06));
    const input = calls.find((c) => c.op === 'cliAdmitOrder')!.input as Record<string, never>;
    expect(input.trade).toMatchObject({ minimumAmount: 0.01 });
  });

  // TEAL-1136, web's rule (TEAL-1132): the account's total is other currencies' money
  describe('the balance a trade is priced from', () => {
    const row = (total: number) => ({ total, free: total, used: 0, upnl: 0 });
    const INVERSE: Market = { ...MARKET, quote: 'USD', isInverse: true };
    const COIN_QUOTED: Market = { ...MARKET, base: 'ETH', quote: 'BTC' };
    const dollarsOnly = { ...row(10_000), currencies: { USDT: row(10_000) } };
    const adjusted = (market: Market, balance: unknown) => {
      const exchange = exchangeWith();
      Object.assign(exchange.store!, { markets: [market], balance });
      return cliTradeSpec(exchange, market).adjustedBalance;
    };

    it.each([
      ['margined in its base coin', INVERSE],
      ['quoted in a coin', COIN_QUOTED],
    ])('is unread where the venue lists currencies but not the coin of a market %s', (_name, market) => {
      expect(adjusted(market, dollarsOnly)).toBeNaN();
    });

    it.each([10_000, NaN])('is the coin’s own row once it arrives, with an account total of %d', (total) => {
      const balance = { ...row(total), currencies: { USDT: row(10_000), BTC: row(0.5) } };
      expect(adjusted(INVERSE, balance)).toBe(0.5);
    });

    it.each([
      ['no currency is listed at all', INVERSE, row(10_000)],
      ['the list is empty', INVERSE, { ...row(10_000), currencies: {} }],
      ['the missing currency is USDT', MARKET, { ...row(10_000), currencies: { USDC: row(10_000) } }],
      ['the missing currency is USDC', { ...MARKET, quote: 'USDC' }, dollarsOnly],
    ])('is the account total where %s', (_name, market, balance) => {
      expect(adjusted(market, balance)).toBe(10_000);
    });

    it('is a real 0 for Binance COIN-M’s missing coin', () => {
      expect(adjusted(INVERSE, { ...dollarsOnly, info: { coinMargined: true } })).toBe(0);
    });
  });

  it('sends the size and stop the crate admitted, holds its ledger and prints its sizing line', () => {
    admit = admitting(0.25, {
      stopLoss: 59_000,
      sentBrackets: { long: 59_000 },
      sizing: {
        symbol: MARKET.symbol,
        requestedSize: 1,
        sentSize: 0.25,
        maxLoss: 100,
        currency: 'USDT',
        reason: 'Sized down from 1 to 0.25.',
      },
    });
    const sent = prepareCliOrder(exchangeWith(), marketBuy(1));
    expect(sent).toMatchObject({ amount: 0.25, stopLoss: 59_000 });
    expect(report).toHaveBeenCalledWith('Sized down from 1 to 0.25.');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    // the next gate passes this process's bracket record back
    prepareCliOrder(exchangeWith(), marketBuy(1));
    const second = calls.filter((c) => c.op === 'cliAdmitOrder')[1].input;
    expect(second.sentBrackets).toEqual({ long: 59_000 });
    expect((second.ledger as EnforcedRiskReservations).sends).toHaveLength(1);
  });

  it("refuses with the crate's message and sends nothing", () => {
    admit = () => ({ kind: 'refused', message: 'Not sent. The trade has no stop loss.' });
    expect(() => prepareCliOrder(exchangeWith(), marketBuy(1))).toThrow('Not sent. The trade has no stop loss.');
    expect(report).not.toHaveBeenCalled();
  });
});

describe("only Auto SL's own stop picks its trigger source (TEAL-755, TEAL-1163)", () => {
  const { LastPrice, MarkPrice } = OrderStopTriggerType;
  const stopped = () => admitting(0.01, { stopLoss: 59_000 });
  const autoStopped = () => admitting(0.01, { stopLoss: 59_000, autoStopLeg: { trigger: 59_000, restless: true } });
  const venue = (name: string, extra: Record<string, unknown> = {}) =>
    ({ ...exchangeWith(), name, ...extra }) as unknown as ExchangeLike;

  it.each(['binance', 'bybit', 'okx', 'kucoin'])("keeps the source of the trader's own stop on %s", (name) => {
    admit = stopped();
    for (const slTriggerType of [LastPrice, MarkPrice]) {
      const sent = prepareCliOrder(venue(name), marketBuy(0.01, { stopLoss: 59_000, slTriggerType }));
      expect(sent).toMatchObject({ stopLoss: 59_000, slTriggerType });
    }
    // none named: the venue's default, as outside enforced risk
    expect(prepareCliOrder(venue(name), marketBuy(0.01, { stopLoss: 59_000 }))).not.toHaveProperty('slTriggerType');
  });

  it.each([['binance'], ['bybit'], ['okx'], ['kucoin'], ['bitget', 'uta'], ['bitget', 'classic']])(
    'keeps the source on a planned stop the crate attaches on %s %s',
    (name, bitgetAccountMode) => {
      admit = stopped();
      const sent = prepareCliOrder(venue(name, { bitgetAccountMode }), marketBuy(0.01, { slTriggerType: LastPrice }));
      expect(sent).toMatchObject({ stopLoss: 59_000, slTriggerType: LastPrice });
    },
  );

  it.each([
    ['bybit', undefined, MarkPrice],
    ['okx', undefined, MarkPrice],
    ['bitget', 'uta', MarkPrice],
    // no source of ours where the venue lists none for an entry: the order's own stays
    ['bitget', 'classic', LastPrice],
    ['bitget', undefined, LastPrice],
    ['hyperliquid', undefined, LastPrice],
    ['apexomni', undefined, OrderStopTriggerType.IndexPrice],
    // a mark stop there cannot be moved without an open book (the crate's `MARK_UNMAINTAINABLE`)
    ['kucoin', undefined, LastPrice],
  ] as const)("picks the source of Auto SL's own stop on %s (%s): %s", (name, bitgetAccountMode, expected) => {
    admit = autoStopped();
    const slTriggerType = name === 'kucoin' ? MarkPrice : LastPrice;
    const sent = prepareCliOrder(venue(name, { bitgetAccountMode }), marketBuy(0.01, { slTriggerType }));
    expect(sent).toMatchObject({ stopLoss: 59_000, slTriggerType: expected });
  });

  it.each([
    ['BTC_USDC-PERPETUAL', MarkPrice],
    // US futures refuse a named source: the order's own stays
    ['BIT-26DEC25-CDE', LastPrice],
  ])("picks the source of Auto SL's own stop on Coinbase by symbol (%s): %s", (symbol, expected) => {
    admit = autoStopped();
    const exchange = venue('coinbase');
    exchange.store.markets = [{ ...MARKET, id: symbol, symbol }];
    const sent = prepareCliOrder(exchange, marketBuy(0.01, { symbol, slTriggerType: LastPrice }));
    expect(sent).toMatchObject({ stopLoss: 59_000, slTriggerType: expected });
  });

  it.each([
    ['bitget', 'uta'],
    ['bitget', 'classic'],
    ['bitgetusdc', 'uta'],
    ['bitgetusdc', 'classic'],
    ['bitgetinverse', undefined],
  ] as const)('refuses an Index stop on %s (%s) instead of sending it as Mark, and releases its send', (name, mode) => {
    admit = stopped();
    const exchange = venue(name, { bitgetAccountMode: mode });
    const order = marketBuy(0.01, { slTriggerType: OrderStopTriggerType.IndexPrice });
    expect(() => exchange.placeOrder!(prepareCliOrder(exchange, order))).toThrow(/cannot trigger from Index price/);
    expect(exchange.placeOrder).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it.each([
    [undefined, undefined],
    [LastPrice, LastPrice],
    [MarkPrice, MarkPrice],
  ])("leaves a trader's KuCoin bracket on their TP/SL sources (%s, %s)", (slTriggerType, tpTriggerType) => {
    admit = stopped();
    const sent = prepareCliOrder(
      venue('kucoin'),
      marketBuy(0.01, { takeProfit: 62_000, slTriggerType, tpTriggerType }),
    );
    expect(sent).toMatchObject({ stopLoss: 59_000, takeProfit: 62_000 });
    expect(sent.slTriggerType).toBe(slTriggerType);
    expect(sent.tpTriggerType).toBe(tpTriggerType);
  });

  it.each([
    [undefined, LastPrice],
    [LastPrice, LastPrice],
    [MarkPrice, MarkPrice],
  ])("puts Auto SL's stop on KuCoin on the take profit's source (%s): %s", (tpTriggerType, expected) => {
    // KuCoin sends one source for both attached legs and refuses two different ones
    admit = autoStopped();
    const order = marketBuy(0.01, {
      takeProfit: 62_000,
      tpTriggerType,
      slTriggerType: OrderStopTriggerType.IndexPrice,
    });
    expect(prepareCliOrder(venue('kucoin'), order)).toMatchObject({ tpTriggerType: expected, slTriggerType: expected });
  });

  it.each([
    ["the trader's", stopped, MarkPrice],
    ["Auto SL's", autoStopped, LastPrice],
  ] as const)(
    'drops a stray KuCoin TP source beside %s stop with no TP, which it would override',
    (_, answer, expected) => {
      admit = answer();
      const order = marketBuy(0.01, { slTriggerType: MarkPrice, tpTriggerType: OrderStopTriggerType.IndexPrice });
      const sent = prepareCliOrder(venue('kucoin'), order);
      expect(sent.slTriggerType).toBe(expected);
      expect(sent.tpTriggerType).toBeUndefined();
    },
  );

  it.each(['binance', 'kucoin'])("keeps the caller's sources on a %s buy the crate sends reduce-only", (name) => {
    admit = admitting(0.01, { reduceOnly: true });
    const sent = prepareCliOrder(
      venue(name),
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
});

describe('settlement releases a reservation only on evidence', () => {
  it('releases a send the venue refused', async () => {
    admit = admitting(0.5);
    const exchange = exchangeWith(
      vi.fn(async () => {
        throw Object.assign(new Error('rejected'), { outcome: 'rejected' });
      }),
    );
    // the placement is read after preparing: the first reservation installs the wrapper
    const refused = prepareCliOrder(exchange, marketBuy(1));
    await expect(exchange.placeOrder!(refused)).rejects.toThrow('rejected');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
    expect(calls.some((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'releaseNotSent')).toBe(
      true,
    );
  });

  it('keeps a send whose outcome is unknown, and binds the venue id to an answered one', async () => {
    admit = admitting(0.5);
    const lost = exchangeWith(
      vi.fn(async () => {
        throw Object.assign(new Error('timeout'), { outcome: 'unknown' });
      }),
    );
    const timedOut = prepareCliOrder(lost, marketBuy(1));
    await expect(lost.placeOrder!(timedOut)).rejects.toThrow('timeout');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);

    resetCliEnforcedRiskLedgers();
    const exchange = exchangeWith();
    const sent = prepareCliOrder(exchange, marketBuy(1));
    await exchange.placeOrder!(sent);
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['venue-1']);
  });

  // review of #4355 at f8d62d42: an entry placed beside a failed stop leg binds its fills to the send
  it('binds the entry a failed bracket placed to its reservation, and keeps it in flight', async () => {
    admit = admitting(0.5);
    const elements = [
      { role: 'entry', status: 'placed', orderIds: ['entry-1'] },
      { role: 'stopLoss', status: 'rejected' },
    ];
    const exchange = exchangeWith(
      vi.fn(async () => {
        throw Object.assign(new Error('stop leg failed'), { outcome: 'unknown', elements });
      }),
    );
    const sent = prepareCliOrder(exchange, marketBuy(1));
    await expect(exchange.placeOrder!(sent)).rejects.toThrow('stop leg failed');
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['entry-1']);
  });

  // review of #4355 at 19d7d6a2, eac8974b and 3d0e823c: a failed batch's journal names entries of every order in it
  it('binds each order of a failed batch only to the entry carrying its own client id', async () => {
    admit = admitting(0.5, { stopLoss: 59_000 });
    const failingWith = (elements: unknown[]) =>
      vi.fn(async () => {
        throw Object.assign(new Error('stop leg failed'), { outcome: 'unknown', elements });
      });
    const answeredBy = async (elements: unknown[], ids: (string | undefined)[] = ['a', 'b']) => {
      calls = [];
      const exchange = { ...exchangeWith(), placeOrders: failingWith(elements) } as ExchangeLike;
      const rungs = ids.map((clientOrderId) =>
        prepareCliOrder(exchange, marketBuy(1, clientOrderId ? { clientOrderId } : {})),
      );
      await expect(exchange.placeOrders!(rungs)).rejects.toThrow('stop leg failed');
      return calls
        .filter((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'acknowledgeSend')
        .map((c) => (c.input.op as { ack: { venueOrderIds?: string[] } }).ack.venueOrderIds);
    };
    const released = () =>
      calls
        .filter((c) => c.op === 'reservationOp')
        .map((c) => (c.input.op as { op: string }).op)
        .includes('releaseNotSent');
    // each order's own entry, by its client id
    expect(
      await answeredBy([
        { role: 'entry', clientOrderId: 'a', status: 'placed', orderIds: ['entry-a'] },
        { role: 'stopLoss', status: 'placed', orderIds: ['stop-a'] },
        { role: 'entry', clientOrderId: 'b', status: 'placed', orderIds: ['entry-b'] },
        { role: 'stopLoss', status: 'rejected' },
      ]),
    ).toEqual([['entry-a'], ['entry-b']]);
    // a venue that planned the batch out of input order: the live entry stays with its own order
    expect(
      await answeredBy([
        { role: 'entry', clientOrderId: 'b', status: 'placed', orderIds: ['entry-b'] },
        { role: 'entry', clientOrderId: 'a', status: 'rejected' },
      ]),
    ).toEqual([['entry-b']]);
    expect(released()).toBe(true);
    // the same journal without client ids proves nothing: nothing is bound and nothing released
    expect(
      await answeredBy([
        { role: 'entry', status: 'placed', orderIds: ['entry-b'] },
        { role: 'entry', status: 'rejected' },
      ]),
    ).toEqual([undefined, undefined]);
    expect(released()).toBe(false);
    // a batch whose every entry surely never went releases every order without ids: nothing of it was placed
    await answeredBy(
      [
        { role: 'entry', clientOrderId: 'x', status: 'rejected' },
        { role: 'stopLoss', status: 'notSent' },
        { role: 'entry', clientOrderId: 'y', status: 'notSent' },
      ],
      [undefined, undefined],
    );
    expect(
      calls.filter((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'releaseNotSent'),
    ).toHaveLength(2);
    // orders sent without client ids bind none either, however the counts line up
    expect(
      await answeredBy(
        [
          { role: 'entry', clientOrderId: 'x', status: 'placed', orderIds: ['entry-a'] },
          { role: 'entry', clientOrderId: 'y', status: 'notSent' },
        ],
        [undefined, undefined],
      ),
    ).toEqual([undefined, undefined]);
    expect(released()).toBe(false);

    // and a script's native batch settles the same way
    calls = [];
    const admission = admitCliOpeningOrders(exchangeWith(), [
      marketBuy(1, { clientOrderId: 'a' }),
      marketBuy(1, { clientOrderId: 'b' }),
    ])!;
    admission.reserve()({
      error: Object.assign(new Error('stop leg failed'), {
        outcome: 'unknown',
        elements: [
          { role: 'entry', clientOrderId: 'a', status: 'placed', orderIds: ['entry-a'] },
          { role: 'stopLoss', status: 'unknown' },
          { role: 'entry', clientOrderId: 'b', status: 'notSent' },
        ],
      }),
    });
    const steps = calls
      // each case above has its own exchange, so moving to this one is a gap in the list
      .filter(
        (c) => c.op === 'reservationOp' && !['absorbFills', 'positionsGap'].includes((c.input.op as { op: string }).op),
      )
      .map((c) => {
        const step = c.input.op as { op: string; ack?: { venueOrderIds?: string[] } };
        return step.op === 'acknowledgeSend' ? [step.op, step.ack?.venueOrderIds] : [step.op];
      });
    expect(steps).toEqual([['acknowledgeSend', ['entry-a']], ['releaseNotSent']]);
  });

  it('releases every admitted script order when a later one refuses', () => {
    let n = 0;
    admit = (input) =>
      ++n === 1 ? admitting(0.5)(input) : { kind: 'refused', message: 'Not sent. Over the max loss.' };
    expect(() => admitCliOpeningOrders(exchangeWith(), [marketBuy(1), marketBuy(1)])).toThrow('Over the max loss');
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  // The crate leaves Spot ungoverned today; the command must still give back whatever a gate admitted (TEAL-1255).
  it.each(['fatfinger', 'budget'])('releases a spot stop buy the %s limit refused', async (limit) => {
    admit = admitting(0.5);
    const exchange = exchangeWith();
    exchange.store!.markets = [{ ...MARKET, isSpot: true }];
    const placeOrder = exchange.placeOrder;
    const preprocessStore = new MemoryPreprocessStore();
    if (limit === 'fatfinger') preprocessStore.setFatfinger(MARKET.symbol, 0.001);
    else preprocessStore.setBudget(10);
    const args = ['stop', 'buy', '$30000', 'at', '61000'];
    const run = new StopCommand().execute({
      raw: args.join(' '),
      args: { _: args },
      symbol: MARKET.symbol,
      accountName: ACCOUNT,
      exchange,
      preprocessStore,
      adapter: { printSuccess: vi.fn(), printError: vi.fn(), printWarning: vi.fn(), print: vi.fn() },
    } as unknown as CommandContext);
    await expect(run).rejects.toThrow(limit);
    expect(calls.some((c) => c.op === 'cliAdmitOrder')).toBe(true);
    expect(placeOrder).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('journals a fill under the account the crate says governs its trade', () => {
    const fill = { symbol: MARKET.symbol, side: OrderSide.Buy, amount: 0.1, price: 60_000, orderId: 'venue-1' };
    noteCliEnforcedRiskFill(exchangeWith(), fill as never);
    expect(calls.some((c) => c.op === 'reservationOp')).toBe(false);
    governed = ACCOUNT;
    noteCliEnforcedRiskFill(exchangeWith(), fill as never);
    const recorded = calls.find((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'recordFill');
    expect(recorded?.input.op).toMatchObject({ event: { account: ACCOUNT, leg: 'net', nativeSize: 0.1 } });
  });

  it("asks the crate for the trade's mode with the ledger and the account's report, for the order and its fill", () => {
    governed = ACCOUNT;
    admit = admitting(0.1);
    const exchange = exchangeWith();
    exchange.store!.options = { isHedged: true };
    prepareCliOrder(exchange, marketBuy(0.1));
    expect(calls.find((c) => c.op === 'cliAdmitOrder')?.input.trade).toMatchObject({ accountHedged: true });
    const fill = { symbol: MARKET.symbol, side: OrderSide.Buy, amount: 0.1, price: 60_000, orderId: 'venue-1' };
    noteCliEnforcedRiskFill(exchange, fill as never);
    expect(calls.find((c) => c.op === 'isHedgedTrade')?.input).toMatchObject({
      symbol: MARKET.symbol,
      accountHedged: true,
      ledger: { sends: [{ symbol: MARKET.symbol }] },
    });
    const recorded = calls.find((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'recordFill');
    expect(recorded?.input.op).toMatchObject({ event: { leg: 'long' } });
  });

  it('hands the crate no position from an out-of-date list, for the order, its fill or its release', () => {
    governed = ACCOUNT;
    admit = admitting(0.1);
    const exchange = exchangeWith();
    const handed = (stale: boolean) => {
      calls.length = 0;
      Object.assign(exchange.store!.loaded!, { positions: true, positionsComplete: true, positionsStale: stale });
      prepareCliOrder(exchange, marketBuy(0.1));
      const fill = { symbol: MARKET.symbol, side: OrderSide.Buy, amount: 0.1, price: 60_000, orderId: 'venue-1' };
      noteCliEnforcedRiskFill(exchange, fill as never);
      noteCliPositions(ACCOUNT, exchange, MARKET.symbol);
      const step = (op: string) =>
        calls.find((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === op)?.input.op;
      expect(calls.find((c) => c.op === 'cliAdmitOrder')?.input.trade).toMatchObject({ positionsStale: stale });
      return [step('recordFill'), step('absorbFills')];
    };
    expect(handed(true)).toMatchObject([
      { positionBefore: null },
      { positions: { long: null, short: null, net: null } },
    ]);
    expect(handed(false)).toMatchObject([{ positionBefore: 0 }, { positions: { long: 0, short: 0, net: 0 } }]);
  });
});

describe('an Auto SL opening is admitted at its send, after the tighten', () => {
  /** The maintainer's answer for an input; the fake applies it as the driver does, in the same step. */
  const autoStopHost = (decideAtSend: (request: { input: CliAdmitInput }) => Promise<CliAdmitOutcome>) => {
    const tightenThenAdmit = vi.fn(
      async <R>({ inputOf, apply }: { inputOf: () => CliAdmitInput; apply: (outcome: CliAdmitOutcome) => R }) =>
        apply(await decideAtSend({ input: inputOf() })),
    );
    const autoStop = { active: vi.fn(() => true), tightenThenAdmit };
    host = { ...host, autoStop };
    setCliEnforcedRiskHost(host);
    return autoStop;
  };

  it('defers the decision, then sends what the maintainer admitted and holds its reservation', async () => {
    const steps: string[] = [];
    let seen: CliAdmitInput | undefined;
    autoStopHost(async ({ input }) => {
      seen = input;
      steps.push('tighten+admit');
      return admitting(0.4, {
        sizing: {
          symbol: MARKET.symbol,
          requestedSize: 1,
          sentSize: 0.4,
          maxLoss: 100,
          currency: 'USDT',
          reason: 'Sized down from 1 to 0.4.',
        },
      })(input as never);
    });
    const placeOrder = vi.fn(async (order: PlaceOrderOpts) => {
      steps.push(`send ${order.amount}`);
      return ['venue-1'];
    });
    const exchange = exchangeWith(placeOrder as never);
    const prepared = prepareCliOrder(exchange, marketBuy(1));
    // nothing decided yet: the order waits for its send
    expect(calls.some((c) => c.op === 'cliAdmitOrder')).toBe(false);
    expect(host.autoStop!.active).toHaveBeenCalledWith(exchange, ACCOUNT, MARKET.symbol, 'long');
    await exchange.placeOrder!(prepared);
    expect(steps).toEqual(['tighten+admit', 'send 0.4']);
    expect(report).toHaveBeenCalledWith('Sized down from 1 to 0.4.');
    // the input the admission read: after the tighten, before its own reservation
    const input = seen!;
    expect(input).toMatchObject({ account: ACCOUNT, order: { amount: 1 }, ledger: null });
    expect(input.sendId).toMatch(/^cli-send:\d+$/);
    expect(cliLedgerOf(ACCOUNT).sends[0]).toMatchObject({ sendId: input.sendId, venueOrderIds: ['venue-1'] });
  });

  it('releases the reservation of a later leg when an earlier Auto SL leg of the batch refuses', async () => {
    const autoStop = autoStopHost(async () => ({ kind: 'refused', message: 'Not sent. Auto SL could not tighten.' }));
    // the first leg defers to the maintainer; the second is admitted and reserved when prepared
    autoStop.active.mockReturnValueOnce(true).mockReturnValue(false);
    admit = admitting(0.5);
    const placeOrders = vi.fn(async () => ['venue-1', 'venue-2']);
    const exchange = { ...exchangeWith(), placeOrders } as unknown as ExchangeLike;
    const first = prepareCliOrder(exchange, marketBuy(1));
    const second = prepareCliOrder(exchange, marketBuy(1));
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    await expect(exchange.placeOrders!([first, second])).rejects.toThrow(EnforcedRiskRefusalError);
    expect(placeOrders).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('refuses NotSent and sends nothing when the maintainer refuses or fails', async () => {
    autoStopHost(async () => ({ kind: 'refused', message: 'Not sent. Auto SL could not tighten the stop.' }));
    const placeOrder = vi.fn(async () => ['venue-1']);
    const exchange = exchangeWith(placeOrder);
    const refused = prepareCliOrder(exchange, marketBuy(1));
    await expect(exchange.placeOrder!(refused)).rejects.toThrow(EnforcedRiskRefusalError);

    autoStopHost(async () => {
      throw new Error('the stop amend was rejected');
    });
    const failed = prepareCliOrder(exchange, marketBuy(1));
    await expect(exchange.placeOrder!(failed)).rejects.toThrow(
      'Not sent. Auto SL could not admit this order: the stop amend was rejected',
    );
    expect(placeOrder).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('asks the caller’s last check of the admitted order, and gives the reservation back when it refuses', async () => {
    autoStopHost(async ({ input }) => admitting(0.4)(input as never));
    const placeOrder = vi.fn(async () => ['venue-1']);
    const exchange = exchangeWith(placeOrder);
    const late = prepareCliOrder(exchange, marketBuy(1));
    const refusal = Object.assign(new Error('over the ceiling'), { outcome: 'notSent' });
    checkCliOrderAtSend(late, (sent) => {
      expect(sent.amount).toBe(0.4);
      expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
      throw refusal;
    });
    await expect(exchange.placeOrder!(late)).rejects.toBe(refusal);
    expect(placeOrder).not.toHaveBeenCalled();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);

    const fine = prepareCliOrder(exchange, marketBuy(1));
    checkCliOrderAtSend(fine, () => undefined);
    await expect(exchange.placeOrder!(fine)).resolves.toEqual(['venue-1']);
  });

  it('admits synchronously where Auto SL is not active for the side, and never defers a close', () => {
    const autoStop = autoStopHost(async () => ({ kind: 'ungoverned' }));
    autoStop.active.mockReturnValue(false);
    admit = admitting(0.5);
    expect(prepareCliOrder(exchangeWith(), marketBuy(1)).amount).toBe(0.5);
    autoStop.active.mockReturnValue(true);
    // a close goes to the crate at once (which passes it, R3), never to the maintainer
    admit = () => ({ kind: 'ungoverned' });
    expect(prepareCliOrder(exchangeWith(), marketBuy(1, { reduceOnly: true })).amount).toBe(1);
    expect(autoStop.tightenThenAdmit).not.toHaveBeenCalled();
  });

  it('admits each script opening leg in beforeSend as an opening, and answers the terms it admitted', async () => {
    let seen: CliAdmitInput | undefined;
    autoStopHost(async ({ input }) => {
      seen = input;
      return admitting(0.3, { stopLoss: 59_000 })(input as never);
    });
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(2)])!;
    expect(admission.orders[0].amount).toBe(2);
    // the adapter sent the order's close first: the leg it hands over is the opening part alone
    const leg = { index: 0, order: { ...marketBuy(2), amount: 1 } };
    const [admitted] = (await admission.beforeSend!([leg])) ?? [];
    expect(seen?.order).toMatchObject({ amount: 1, opening: true });
    // the crate's size and its stop are what the adapter sends: a flat buy's own bracket is never a refusal
    expect(admitted?.order).toMatchObject({ amount: 0.3, stopLoss: 59_000 });
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    admission.reserve()({ ids: ['script-1'] });
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['script-1']);
  });

  // review of f5f80306 (Claude F1): a close in the same call may already have flattened the side the add grows
  it('admits every script leg as an opening, a plain add beside a close included', async () => {
    const seen: CliAdmitInput[] = [];
    autoStopHost(async ({ input }) => {
      seen.push(input);
      return admitting(1)(input as never);
    });
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])!;
    await admission.beforeSend!([{ index: 0, order: marketBuy(1) }]);
    expect(seen[0].order).toMatchObject({ opening: true });
  });

  it('holds nothing when the call was settled before its Auto SL admission finished', async () => {
    let finish: () => void = () => {};
    const admitted = new Promise<void>((resolve) => (finish = resolve));
    autoStopHost(async ({ input }) => {
      await admitted;
      return admitting(1)(input as never);
    });
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])!;
    const before = admission.beforeSend!([{ index: 0, order: marketBuy(1) }]);
    // the dispatch timed out and settled the call as not sent
    admission.reserve()({ error: Object.assign(new Error('timed out'), { outcome: 'notSent' }) });
    finish();
    await expect(before).rejects.toThrow(EnforcedRiskRefusalError);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });
});

describe('an algo start applies the crate answer', () => {
  it('starts the admitted size, prints its line and holds a TWAP stand-in until its manager shows it', () => {
    algoStart = (input) => ({
      kind: 'start',
      nativeSize: 1.5,
      report: 'TWAP: Sized down from 2 to 1.5.',
      ledger: { sends: [held(input.sendId as string)], journals: [] },
      reserved: true,
    });
    expect(gateCliAlgoStart(exchangeWith(), algo())).toBe(1.5);
    expect(report).toHaveBeenCalledWith('TWAP: Sized down from 2 to 1.5.');
    const [stand] = cliLedgerOf(ACCOUNT).sends;
    expect(stand.sendId).toMatch(/^cli-algo:\d+$/);
    const input = calls.find((c) => c.op === 'cliAlgoStart')!.input;
    expect(input.input).toEqual(algo());
  });

  it("refuses with the crate's message", () => {
    algoStart = () => ({ kind: 'refused', message: "Not started. A TWAP can't carry a stop loss." });
    expect(() => gateCliAlgoStart(exchangeWith(), algo())).toThrow("Not started. A TWAP can't carry a stop loss.");
  });
});

describe('review of #4355: Auto SL ownership, the trader Full stop and algo starts', () => {
  /** The REPL's Auto SL host: the crate's admission at the send, plus the ownership hooks under test. */
  const autoStopWith = (extra: Partial<NonNullable<CliEnforcedRiskHost['autoStop']>> = {}) => {
    const autoStop = {
      active: vi.fn(() => true),
      tightenThenAdmit: vi.fn(
        async <R>({ inputOf, apply }: { inputOf: () => CliAdmitInput; apply: (outcome: CliAdmitOutcome) => R }) =>
          apply(admit(inputOf() as never)),
      ),
      ...extra,
    };
    host = { ...host, autoStop };
    setCliEnforcedRiskHost(host);
    return autoStop;
  };
  // the placement is read after preparing: the first pending send installs the wrapper
  const prepared = (exchange: ExchangeLike, order: Parameters<typeof prepareCliOrder>[1]) => {
    const sent = prepareCliOrder(exchange, order);
    return (exchange.placeOrder as (order: PlaceOrderOpts) => Promise<string[]>)(sent);
  };
  const failing = (fields: Record<string, unknown>) =>
    vi.fn(async () => {
      throw Object.assign(new Error('send failed'), fields);
    });

  // S7/A2: web's settle records the entry and the stop leg it carried, so a fresh holder knows that stop is Auto SL's
  it('records an answered Auto SL entry and its stop leg with the maintainer, from a partial receipt too', async () => {
    const noteOwnEntry = vi.fn();
    autoStopWith({ noteOwnEntry });
    admit = admitting(1, { stopLoss: 59_000, autoStopLeg: { trigger: 59_000, restless: true } });
    const leg = { symbol: MARKET.symbol, side: 'long', trigger: 59_000, restless: true };

    const answered = exchangeWith();
    await prepared(answered, marketBuy(1));
    expect(noteOwnEntry).toHaveBeenLastCalledWith(answered, ACCOUNT, {
      ...leg,
      entryIds: ['venue-1'],
      mayBePlaced: true,
    });

    const journal = [
      { role: 'entry', status: 'placed', orderIds: ['entry-2'] },
      { role: 'stopLoss', status: 'unknown' },
    ];
    const partial = exchangeWith(failing({ outcome: 'unknown', elements: journal }));
    await expect(prepared(partial, marketBuy(1))).rejects.toThrow('send failed');
    expect(noteOwnEntry).toHaveBeenLastCalledWith(partial, ACCOUNT, {
      ...leg,
      entryIds: ['entry-2'],
      mayBePlaced: true,
    });

    const rejected = exchangeWith(failing({ outcome: 'rejected' }));
    await expect(prepared(rejected, marketBuy(1))).rejects.toThrow('send failed');
    expect(noteOwnEntry).toHaveBeenLastCalledWith(rejected, ACCOUNT, { ...leg, entryIds: [], mayBePlaced: false });

    // an order carrying the trader's own stop has no Auto SL leg: nothing is recorded as Auto SL's
    noteOwnEntry.mockClear();
    admit = admitting(1, { stopLoss: 58_000 });
    const theirs = exchangeWith();
    await prepared(theirs, marketBuy(1, { stopLoss: 58_000 }));
    expect(noteOwnEntry).not.toHaveBeenCalled();
  });

  // review of 71a50e05 (Codex 4): a ladder's entries are Auto SL's too, where the batch names one id per order
  it('records each entry of a batch that answered one id per order, and none where it did not', async () => {
    const noteOwnEntry = vi.fn();
    autoStopWith({ noteOwnEntry, active: vi.fn(() => false) });
    admit = admitting(1, { stopLoss: 59_000, autoStopLeg: { trigger: 59_000, restless: false } });
    const ladder = (placeOrders: ExchangeLike['placeOrders']) => {
      const exchange = { ...exchangeWith(), placeOrders } as ExchangeLike;
      const rungs = [59_500, 59_400].map((price) =>
        prepareCliOrder(exchange, { ...marketBuy(1), type: OrderType.Limit, price }),
      );
      return exchange.placeOrders!(rungs);
    };
    await ladder(vi.fn(async () => ['rung-1', 'rung-2']));
    expect(noteOwnEntry.mock.calls.map((call) => call[2].entryIds)).toEqual([['rung-1'], ['rung-2']]);
    // review of e9903d56 (Codex 3): each rung's reservation is answered with its own id, for its fills to release
    const answered = calls
      .filter((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op === 'acknowledgeSend')
      .map((c) => (c.input.op as { ack: { venueOrderIds?: string[] } }).ack.venueOrderIds);
    expect(answered).toEqual([['rung-1'], ['rung-2']]);
    noteOwnEntry.mockClear();
    await ladder(vi.fn(async () => ['rung-1', 'rung-1-stop', 'rung-2']));
    expect(noteOwnEntry.mock.calls.map((call) => call[2].entryIds)).toEqual([[], []]);
  });

  // review of e9903d56 (Codex 2): a caller's position scope would make Auto SL's stop the position's Full stop on fill
  it("sends Auto SL's bracket scoped to its own entry, whatever scope the caller asked", () => {
    autoStopWith({ active: vi.fn(() => false) });
    admit = admitting(1, { stopLoss: 59_000, autoStopLeg: { trigger: 59_000, restless: false } });
    const entry = { ...marketBuy(1), type: OrderType.Limit, price: 59_950, attachedStopScope: 'position' as const };
    expect(prepareCliOrder(exchangeWith(), entry)).toMatchObject({ stopLoss: 59_000, attachedStopScope: 'order' });
    // the trader's own stop keeps the scope they asked
    admit = admitting(1, { stopLoss: 58_000 });
    expect(prepareCliOrder(exchangeWith(), { ...entry, stopLoss: 58_000 })).toMatchObject({
      attachedStopScope: 'position',
    });
  });

  // review of a3c5ad6d (Codex 3): a mixed script batch settles each opening on its own receipt
  it("settles each admitted opening of a script batch on its own part's receipt", () => {
    const noteOwnEntry = vi.fn();
    autoStopWith({ noteOwnEntry, active: vi.fn(() => false) });
    const opening = admitting(1, { stopLoss: 59_000, autoStopLeg: { trigger: 59_000, restless: false } });
    // as the crate: a reduce-only order is not governed (R3)
    admit = (input) => ((input.order as { reduceOnly?: boolean }).reduceOnly ? { kind: 'ungoverned' } : opening(input));
    const entry = { ...marketBuy(1), type: OrderType.Limit, price: 59_500 };
    const close = marketBuy(1, { side: OrderSide.Sell, reduceOnly: true });
    const admission = admitCliOpeningOrders(exchangeWith(), [close, entry, entry, entry])!;
    admission.reserve()({
      error: Object.assign(new Error('Batch parts dispatched'), { outcome: 'unknown' }),
      results: [
        { index: 0, parts: [{ kind: 'closing', amount: 1, outcome: 'accepted', orderIds: ['close-1'] }] },
        { index: 1, parts: [{ kind: 'opening', amount: 1, outcome: 'accepted', orderIds: ['entry-1'] }] },
        { index: 2, parts: [{ kind: 'opening', amount: 1, outcome: 'notSent', orderIds: [] }] },
        // review of e9903d56 (Claude F1): its entry placed, its stop leg refused
        { index: 3, parts: [{ kind: 'opening', amount: 1, outcome: 'rejected', orderIds: ['entry-3'] }] },
      ],
    });
    expect(noteOwnEntry.mock.calls.map((call) => [call[2].entryIds, call[2].mayBePlaced])).toEqual([
      [['entry-1'], true],
      [[], false],
      [['entry-3'], true],
    ]);
    // the placed one is answered with its id, the refused one released
    const steps = calls
      .filter((c) => c.op === 'reservationOp' && (c.input.op as { op: string }).op !== 'absorbFills')
      .map((c) => {
        const step = c.input.op as { op: string; ack?: { venueOrderIds?: string[] } };
        return step.op === 'acknowledgeSend' ? ['acknowledgeSend', step.ack?.venueOrderIds] : [step.op];
      });
    // the partly placed one is bound to its entry and waits for its venue read
    expect(steps).toEqual([['acknowledgeSend', ['entry-1']], ['releaseNotSent'], ['acknowledgeSend', ['entry-3']]]);
  });

  // S8/A3: web createStopLossOrder's hand-off of the side's one Full slot
  describe("the trader's size-less stop", () => {
    const bybit = (placeOrder: ExchangeLike['placeOrder']) =>
      ({
        ...exchangeWith(placeOrder),
        name: 'bybit',
        store: {
          ...exchangeWith().store,
          positions: [{ symbol: MARKET.symbol, side: 'long', contracts: 1, notional: 60_000, entryPrice: 60_000 }],
        },
      }) as unknown as ExchangeLike;
    const fullStop = {
      symbol: MARKET.symbol,
      side: OrderSide.Sell,
      type: OrderType.StopLoss,
      amount: 0,
      reduceOnly: true,
      price: 59_000,
      triggerPrice: 59_000,
    };

    it('takes the slot from Auto SL just before it is sent', async () => {
      const steps: string[] = [];
      const takeFullSlot = vi.fn(() => {
        steps.push('take');
        return { taken: ['auto-1'] };
      });
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      const exchange = bybit(
        vi.fn(async () => {
          steps.push('send');
          return ['stop-1'];
        }),
      );
      const prepared = prepareCliOrder(exchange, fullStop);
      expect(takeFullSlot).not.toHaveBeenCalled();
      await exchange.placeOrder!(prepared);
      expect(steps).toEqual(['take', 'send']);
      expect(takeFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, MARKET.symbol, 'long');
      expect(restoreFullSlot).not.toHaveBeenCalled();
    });

    it('hands the slot back only when the send was refused for sure', async () => {
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot: vi.fn(() => ({ taken: ['auto-1'] })), restoreFullSlot });
      const rejected = bybit(failing({ outcome: 'rejected' }));
      await expect(prepared(rejected, fullStop)).rejects.toThrow('send failed');
      expect(restoreFullSlot).toHaveBeenCalledWith(rejected, ACCOUNT, ['auto-1']);
      restoreFullSlot.mockClear();
      const unknown = bybit(failing({ outcome: 'unknown' }));
      await expect(prepared(unknown, fullStop)).rejects.toThrow('send failed');
      expect(restoreFullSlot).not.toHaveBeenCalled();
    });

    it("refuses while an own entry's bracket would replace it, and leaves a sized stop alone", async () => {
      const placeOrder = vi.fn(async () => ['stop-1']);
      const takeFullSlot = vi.fn(() => ({
        refused: 'Not sent. A resting order on this side carries auto stop loss’s stop.',
      }));
      autoStopWith({ takeFullSlot });
      const exchange = bybit(placeOrder);
      await expect(prepared(exchange, fullStop)).rejects.toThrow(EnforcedRiskRefusalError);
      expect(placeOrder).not.toHaveBeenCalled();
      takeFullSlot.mockClear();
      await prepared(exchange, { ...fullStop, amount: 0.5 });
      expect(takeFullSlot).not.toHaveBeenCalled();
    });

    // review of 71a50e05 (Codex 1): breakeven prepares, then cancels the stop it replaces, then sends
    it('refuses while preparing, before the stop it replaces is cancelled', () => {
      const takeFullSlot = vi.fn(() => ({ taken: [] }));
      const fullSlotRefusal = vi.fn(() => 'Not sent. A resting order on this side carries auto stop loss’s stop.');
      autoStopWith({ takeFullSlot, fullSlotRefusal });
      const exchange = bybit(vi.fn(async () => ['stop-1']));
      expect(() => prepareCliOrder(exchange, fullStop)).toThrow(EnforcedRiskRefusalError);
      expect(fullSlotRefusal).toHaveBeenCalledWith(exchange, ACCOUNT, MARKET.symbol, 'long');
      expect(takeFullSlot).not.toHaveBeenCalled();
    });

    // review of 71a50e05 (Codex 2): breakeven sends the same order again after a fenced refusal
    it('hands the slot over again when the same order is resent after a definitive refusal', async () => {
      const takeFullSlot = vi.fn(() => ({ taken: ['auto-1'] }));
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      let sends = 0;
      const exchange = bybit(
        vi.fn(async () => {
          if (++sends === 1) throw Object.assign(new Error('ORDER_FENCED'), { outcome: 'notSent' });
          return ['stop-1'];
        }),
      );
      const sent = prepareCliOrder(exchange, fullStop);
      await expect(exchange.placeOrder!(sent)).rejects.toThrow('ORDER_FENCED');
      expect(restoreFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, ['auto-1']);
      await expect(exchange.placeOrder!(sent)).resolves.toEqual(['stop-1']);
      expect(takeFullSlot).toHaveBeenCalledTimes(2);
      expect(restoreFullSlot).toHaveBeenCalledTimes(1);
    });

    // review of 71a50e05 (Claude 2): a size-less stop sent in a batch hands the slot over as a single one does
    it('hands the slot over for a stop sent in a batch, and back when the batch is refused for sure', async () => {
      const takeFullSlot = vi.fn(() => ({ taken: ['auto-1'] }));
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      let sends = 0;
      const placeOrders = vi.fn(async () => {
        if (++sends === 1) throw Object.assign(new Error('rejected'), { outcome: 'rejected' });
        return ['stop-1'];
      });
      const exchange = { ...bybit(vi.fn()), placeOrders } as ExchangeLike;
      const sent = prepareCliOrder(exchange, fullStop);
      await expect(exchange.placeOrders!([sent])).rejects.toThrow('rejected');
      expect(restoreFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, ['auto-1']);
      await expect(exchange.placeOrders!([sent])).resolves.toEqual(['stop-1']);
      expect(takeFullSlot).toHaveBeenCalledTimes(2);
      expect(restoreFullSlot).toHaveBeenCalledTimes(1);
    });

    // review of 71a50e05 (Codex 3) and 3e082e92 (Codex 1, 2): a script sends a fresh object through the wrapper
    it("hands the slot over for any size-less stop the wrapper sends, a script's included, and refuses it there", async () => {
      const takeFullSlot = vi.fn(() => ({ taken: ['auto-1'] }));
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      const placeOrder = vi.fn(async () => ['stop-1']);
      const exchange = bybit(placeOrder);
      installCliEnforcedRiskSettlement(exchange);
      expect(admitCliOpeningOrders(exchange, [fullStop])).toBeUndefined();
      await exchange.placeOrder!({ ...fullStop });
      expect(takeFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, MARKET.symbol, 'long');
      takeFullSlot.mockReturnValue({ refused: 'Not sent. A resting order carries auto stop loss’s stop.' } as never);
      await expect(exchange.placeOrder!({ ...fullStop })).rejects.toThrow(EnforcedRiskRefusalError);
      expect(placeOrder).toHaveBeenCalledTimes(1);
    });

    // review of a3c5ad6d (Codex 1): the Rust exchange's placeOrder sends through its own placeOrders
    it('hands the slot over once for a placement that goes through placeOrders, and back when it is refused', async () => {
      const takeFullSlot = vi.fn(() => ({ taken: ['auto-1'] }));
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      const exchange = bybit(vi.fn());
      exchange.placeOrders = vi.fn(async () => {
        throw Object.assign(new Error('rejected'), { outcome: 'rejected' });
      });
      exchange.placeOrder = function (this: ExchangeLike, order: PlaceOrderOpts) {
        return this.placeOrders!([order]);
      };
      installCliEnforcedRiskSettlement(exchange);
      await expect(exchange.placeOrder!({ ...fullStop })).rejects.toThrow('rejected');
      expect(takeFullSlot).toHaveBeenCalledTimes(1);
      expect(restoreFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, ['auto-1']);
    });

    // TEAL-1171: breakeven edits the stop that covers the position, which may be Auto SL's own
    describe('an edit of the stop Auto SL may own', () => {
      const own = { ...fullStop, id: 'auto-1' } as unknown as Order;

      it('takes that stop first, and the id a replacing edit answers', async () => {
        const steps: string[] = [];
        const takeFullSlot = vi.fn((...args: unknown[]) => {
          steps.push(`take ${args[4]}`);
          return { taken: ['auto-1'] };
        });
        const restoreFullSlot = vi.fn();
        autoStopWith({ takeFullSlot, restoreFullSlot });
        const exchange = bybit(vi.fn());
        const edit = vi.fn(async () => {
          steps.push('edit');
          return ['stop-2'];
        });
        await expect(editTraderStop(exchange, own, edit)).resolves.toEqual(['stop-2']);
        expect(steps).toEqual(['take auto-1', 'edit', 'take stop-2']);
        expect(takeFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, MARKET.symbol, 'long', ['auto-1']);
        expect(restoreFullSlot).not.toHaveBeenCalled();
      });

      it.each([
        ['rejected', 1],
        ['notSent', 1],
        ['unknown', 0],
      ])('a %s edit hands it back %i times', async (outcome, times) => {
        const restoreFullSlot = vi.fn();
        autoStopWith({ takeFullSlot: vi.fn(() => ({ taken: ['auto-1'] })), restoreFullSlot });
        const edit = async () => {
          throw Object.assign(new Error('no'), { outcome });
        };
        await expect(editTraderStop(bybit(vi.fn()), own, edit)).rejects.toThrow('no');
        expect(restoreFullSlot).toHaveBeenCalledTimes(times);
      });

      it('is not sent when the slot may not be taken, and simply goes without Auto SL', async () => {
        const edit = vi.fn(async () => ['auto-1']);
        autoStopWith({ takeFullSlot: vi.fn(() => ({ refused: 'Not sent. Busy.' })) } as never);
        await expect(editTraderStop(bybit(vi.fn()), own, edit)).rejects.toThrow(EnforcedRiskRefusalError);
        expect(edit).not.toHaveBeenCalled();
        setCliEnforcedRiskHost(undefined);
        await expect(editTraderStop(bybit(vi.fn()), own, edit)).resolves.toEqual(['auto-1']);
      });
    });

    it('hands the slot back once every overlapping stop on the side was refused, with every id they took', async () => {
      const takeFullSlot = vi
        .fn()
        .mockReturnValueOnce({ taken: ['auto-1'] })
        .mockReturnValueOnce({ taken: [] });
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      const rejects: ((error: unknown) => void)[] = [];
      const exchange = bybit(vi.fn(() => new Promise((_resolve, reject) => rejects.push(reject))));
      installCliEnforcedRiskSettlement(exchange);
      const first = exchange.placeOrder!({ ...fullStop });
      const second = exchange.placeOrder!({ ...fullStop, price: 59_500, triggerPrice: 59_500 });
      const rejected = Object.assign(new Error('rejected'), { outcome: 'rejected' });
      rejects[0](rejected);
      await expect(first).rejects.toThrow('rejected');
      expect(restoreFullSlot).not.toHaveBeenCalled();
      rejects[1](rejected);
      await expect(second).rejects.toThrow('rejected');
      expect(restoreFullSlot).toHaveBeenCalledWith(exchange, ACCOUNT, ['auto-1']);
    });

    // review of a3c5ad6d (Claude 1): Auto SL's own whole-position stop is never the trader's
    it("sends Auto SL's own size-less stop without the trader's hand-off", async () => {
      const takeFullSlot = vi.fn(() => ({ refused: 'Not sent. A resting order carries auto stop loss’s stop.' }));
      autoStopWith({ takeFullSlot } as never);
      const placeOrder = vi.fn(async () => ['auto-stop-1']);
      const exchange = bybit(placeOrder);
      installCliEnforcedRiskSettlement(exchange);
      await expect(exchange.placeOrder!(asAutoStopSend({ ...fullStop }))).resolves.toEqual(['auto-stop-1']);
      expect(takeFullSlot).not.toHaveBeenCalled();
    });

    // review of 3e082e92 (Codex 5): an older refused stop never takes back a slot a later stop took
    it('hands the slot back on a refusal only if no later stop on the side took it since', async () => {
      const takeFullSlot = vi
        .fn()
        .mockReturnValueOnce({ taken: ['auto-1'] })
        .mockReturnValueOnce({ taken: [] });
      const restoreFullSlot = vi.fn();
      autoStopWith({ takeFullSlot, restoreFullSlot });
      let refuseFirst!: (error: unknown) => void;
      const placeOrder = vi
        .fn()
        .mockImplementationOnce(() => new Promise((_resolve, reject) => (refuseFirst = reject)))
        .mockResolvedValueOnce(['stop-2']);
      const exchange = bybit(placeOrder);
      installCliEnforcedRiskSettlement(exchange);
      const first = exchange.placeOrder!({ ...fullStop });
      await expect(exchange.placeOrder!({ ...fullStop, price: 59_500, triggerPrice: 59_500 })).resolves.toEqual([
        'stop-2',
      ]);
      refuseFirst(Object.assign(new Error('rejected'), { outcome: 'rejected' }));
      await expect(first).rejects.toThrow('rejected');
      expect(restoreFullSlot).not.toHaveBeenCalled();
    });
  });

  // A9: an algo start on a side Auto SL runs is priced by the maintainer (frozen side, takeover barrier)
  it('starts an opening algo on an Auto SL side through the maintainer, and refuses without one', () => {
    const algoStartAt = vi.fn((_exchange: ExchangeLike, _account: string, input: Inputs) => ({
      kind: 'start' as const,
      nativeSize: 0.5,
      ledger: { sends: [held(input.sendId as string)], journals: [] },
      reserved: false,
    }));
    autoStopWith({ algoStart: algoStartAt as never });
    algoStart = () => ({ kind: 'ungoverned' });
    const exchange = exchangeWith();
    expect(gateCliAlgoStart(exchange, algo())).toBe(0.5);
    expect(algoStartAt).toHaveBeenCalledWith(exchange, ACCOUNT, expect.objectContaining({ input: algo() }));
    expect(calls.some((c) => c.op === 'cliAlgoStart')).toBe(false);

    autoStopWith();
    expect(() => gateCliAlgoStart(exchangeWith(), algo())).toThrow(/^Not started\. .*auto stop loss cannot price it/);
    // a reduce-only algo never waits on it
    expect(gateCliAlgoStart(exchangeWith(), algo(true))).toBe(2);
  });
});

describe('a failed ledger step (TEAL-1099)', () => {
  it('after the order went out is told, and the order still answers its ids', async () => {
    admit = admitting(0.5);
    const exchange = exchangeWith();
    const sent = prepareCliOrder(exchange, marketBuy(1));
    setEnforcedRiskPolicy(() => {
      throw new Error('engine gone');
    });
    await expect(exchange.placeOrder!(sent)).resolves.toEqual(['venue-1']);
    expect(report).toHaveBeenCalledWith("Enforced risk mode could not record an order's answer: engine gone");
  });

  it('never blocks a reduce-only order, whatever failed', () => {
    const exchange = exchangeWith();
    Object.defineProperty(exchange.store!, 'socketHealth', {
      get: () => {
        throw new TypeError('no store');
      },
    });
    expect(() => prepareCliOrder(exchange, marketBuy(1))).toThrow('no store');
    expect(() => prepareCliOrder(exchange, marketBuy(1, { reduceOnly: true }))).not.toThrow();
  });
});
