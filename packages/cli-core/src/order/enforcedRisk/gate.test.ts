import type { ExchangeLike } from '../../types';
import type { Market, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { CliEnforcedRiskHost, CliEnforcedRiskSettingsRead } from './host';
import type { CliAdmitInput } from './host';
import type { CliAdmitOutcome, CliAlgoStartOutcome, EnforcedRiskReservation, EnforcedRiskReservations } from './policy';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { prepareCliOrder } from '../prepareCliOrder';
import {
  admitCliOpeningOrders,
  EnforcedRiskRefusalError,
  gateCliAlgoStart,
  noteCliEnforcedRiskFill,
  resetCliEnforcedRiskLedgers,
} from './gate';
import { setCliEnforcedRiskHost } from './host';
import { cliLedgerOf } from './ledger';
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
      return ok({ hedged: false, legs: { net: 0, long: 0, short: 0 } });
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

  it('releases every admitted script order when a later one refuses', () => {
    let n = 0;
    admit = (input) =>
      ++n === 1 ? admitting(0.5)(input) : { kind: 'refused', message: 'Not sent. Over the max loss.' };
    expect(() => admitCliOpeningOrders(exchangeWith(), [marketBuy(1), marketBuy(1)])).toThrow('Over the max loss');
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

  it('admits a script opening in beforeSend, and refuses one the maintainer would resize', async () => {
    autoStopHost(async ({ input }) => admitting(1)(input as never));
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])!;
    expect(admission.orders[0].amount).toBe(1);
    await admission.beforeSend!();
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(1);
    admission.reserve()({ ids: ['script-1'] });
    expect(cliLedgerOf(ACCOUNT).sends[0]?.venueOrderIds).toEqual(['script-1']);

    resetCliEnforcedRiskLedgers();
    autoStopHost(async ({ input }) => admitting(0.3)(input as never));
    const resized = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])!;
    await expect(resized.beforeSend!()).rejects.toThrow(/sent only at the size and stop it is admitted with/);
    expect(cliLedgerOf(ACCOUNT).sends).toHaveLength(0);
  });

  it('holds nothing when the call was settled before its Auto SL admission finished', async () => {
    let finish: () => void = () => {};
    const admitted = new Promise<void>((resolve) => (finish = resolve));
    autoStopHost(async ({ input }) => {
      await admitted;
      return admitting(1)(input as never);
    });
    const admission = admitCliOpeningOrders(exchangeWith(), [marketBuy(1)])!;
    const before = admission.beforeSend!();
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
