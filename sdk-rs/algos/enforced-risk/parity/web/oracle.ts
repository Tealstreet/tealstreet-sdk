import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from '../../../../../packages/script-api-core/src/order/enforcedRisk';
import type { BookSpec } from '../book';
import type { Rng } from '../generate';
import type { Answer, Send } from './stubs/world';

import { writeSync } from 'node:fs';
import { join } from 'node:path';

import FakeTimers from '@sinonjs/fake-timers';
import { createStore as createJotaiStore, getDefaultStore } from 'jotai';

import { i18nController } from '@tealstreet/i18n-controller/src/i18nController';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  autoStopPrice,
  enforceOpeningRisk,
  readEnforcedRiskBudget,
} from '../../../../../packages/script-api-core/src/order/enforcedRisk';
import {
  resolveEnforcedRiskAccount,
  withEnforcedRiskDefaults,
} from '../../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import { bookOut, buildBook, buildLegacyAutoStopBook } from '../book';
import { genBook, genCandidate, genEntry, genScene, rngOf } from '../generate';
import { world } from './stubs/world';

/**
 * NX tier of the parity suite (`tests/parity_web.rs`): the web host's real modules answer seeded cases, one JSON line
 * each, through `loader.ts` (`@/`, the shared core of this checkout, and `stubs/` where the web tests `vi.mock`).
 * Nothing is written to disk. Env: `ENFORCED_RISK_PARITY_SEED` (657), `_SCALE`, `_ONLY`, `_SHARD`, and
 * `ENFORCED_RISK_WEB_RUNS=600`, which runs every sampled family in full.
 */

const NX = process.env.ENFORCED_RISK_NX_ROOT ?? '';
const ORDER_DIR = join(NX, 'apps/web/src/order');
const ACCOUNT = 'main';
const SYMBOL = 'SYM';
const T0 = 1_765_800_000_000;
/** Bybit's slot, HyroTrader's, Orderly's (`woofi`, `kodiakfi`), Bitunix's, the demo account's, and the other whole-stop venues. */
const VENUES = [
  'bybit',
  'bybitinverse',
  'hyrotrader',
  'mexc',
  'kraken',
  'hyperliquid',
  'bitrue',
  'woofi',
  'kodiakfi',
  'bitunix',
  'paper',
  'woo',
  'blofin',
  'okx',
];

const scale = Number(process.env.ENFORCED_RISK_PARITY_SCALE ?? '1');
const seed = Number(process.env.ENFORCED_RISK_PARITY_SEED ?? '657');
/** The first this many cases of each sampled family, instead of its default sample. */
const runs = Number(process.env.ENFORCED_RISK_WEB_RUNS || '0');
if (!Number.isInteger(runs) || runs < 0) throw new Error('ENFORCED_RISK_WEB_RUNS must be a positive integer');
const only = process.env.ENFORCED_RISK_PARITY_ONLY?.split(',').filter(Boolean);
/** `k/n`: only the cases whose id is k mod n, so one family can run as several tests under CI's per-test cap. */
const [shard, shards] = (process.env.ENFORCED_RISK_PARITY_SHARD ?? '0/1').split('/').map(Number);

const encode = (value: unknown) =>
  JSON.stringify(value, (_key, v: unknown) => (typeof v === 'number' && !Number.isFinite(v) ? { $f: String(v) } : v));
const decode = (text: string) =>
  JSON.parse(text, (_key, v: unknown) =>
    v !== null && typeof v === 'object' && Object.keys(v).length === 1 && '$f' in v
      ? Number((v as { $f: string }).$f)
      : v,
  );

const hash = (text: string) => {
  let h = 2166136261;
  for (let i = 0; i < text.length; i += 1) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
  return h >>> 0;
};

const write = (line: string) => {
  const bytes = Buffer.from(`${line}\n`);
  let offset = 0;
  while (offset < bytes.length) {
    try {
      offset += writeSync(1, bytes, offset);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'EAGAIN') throw error;
    }
  }
};

// --- the case's drawn world ------------------------------------------------------------------------------------

const tag = (id: string) => `tsasl${id.padEnd(16, 'x')}`;
/** Hyperliquid's tag is hex, and marks a sized stop that may be a resting entry's (TEAL-1076). */
const ownTag = (venue: string, id: string) =>
  venue === 'hyperliquid' ? `0x74736173${Buffer.from(id).toString('hex').padEnd(24, '0')}` : tag(id);
const sideName = (side: PositionSide) => (side === PositionSide.Long ? 'long' : 'short');
const exitSide = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy);
const entrySide = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell);
const lossSign = (side: PositionSide) => (side === PositionSide.Long ? -1 : 1);

/**
 * A generated book's orders as a host holds them: some tagged, some Bybit position-scoped or Full, some an Orderly
 * position stop listed under its entry's group (`g<entry>`, standalone), some stop-limits (TEAL-614), and some
 * standalone stops beside a copy named as Bitunix names one sharing its order with a take profit,
 * `<order>__<position>__sl` (TEAL-939).
 */
const dress = (rng: Rng, orders: readonly Order[]): Order[] =>
  orders.flatMap((order) => {
    const stop = order.type === OrderType.StopLoss || order.type === OrderType.TrailingStopLoss;
    const clientOrderId = rng.chance(0.1)
      ? ownTag('hyperliquid', order.id)
      : rng.chance(0.4)
        ? tag(order.id)
        : rng.chance(0.1)
          ? `ts${'q'.repeat(15)}`
          : undefined;
    const grouped = stop && order.parentId !== undefined && rng.chance(0.2);
    const scope = grouped ? 'standalone' : stop && rng.chance(0.3) ? 'position' : undefined;
    const limited = order.type === OrderType.StopLoss && order.price > 0 && rng.chance(0.2);
    const dressed = {
      ...order,
      ...(clientOrderId ? { clientOrderId } : {}),
      ...(stop && rng.chance(0.1) ? { close: true } : {}),
      ...(grouped ? { parentId: `g${order.parentId}` } : {}),
      ...(scope || limited
        ? {
            extra: {
              ...order.extra,
              ...(scope ? { stopScope: scope } : {}),
              ...(limited ? { conditionalOrderPrice: order.price } : {}),
            },
          }
        : {}),
      ...(rng.chance(0.3) ? { lastUpdate: T0 - rng.int(0, 60_000) } : {}),
    } as Order;
    const shared = stop && order.parentId === undefined && rng.chance(0.2);
    return shared ? [dressed, { ...dressed, id: `${order.id}__${SYMBOL}__sl` } as Order] : [dressed];
  });

/** A stop row as the venues write one: in one unit, in base or coin beside native fields, or with a field missing. */
const resizeRow = (rng: Rng): Order => {
  const left = rng.int(0, 40) / rng.pick([1, 10, 1000]);
  const filled = rng.chance(0.4) ? 0 : rng.int(1, 40) / rng.pick([1, 10, 1000]);
  const unit = rng.pick([1, 1, 0.01, 0.0001, 10]);
  // OKX and the inverse venues keep `amount` native beside other units
  const amountUnit = rng.chance(0.3) ? 1 : unit;
  return {
    id: 'stop',
    status: OrderStatus.Open,
    symbol: SYMBOL,
    type: OrderType.StopLoss,
    side: OrderSide.Sell,
    price: 100,
    amount: (left + filled) * amountUnit,
    filled: rng.chance(0.05) ? Number.NaN : filled * unit,
    remaining: left * unit,
    reduceOnly: true,
    lastUpdate: T0,
    extra: {
      ...(rng.chance(0.7) ? { remainingNative: left } : {}),
      ...(rng.chance(0.6) ? { filledInPlacementUnits: rng.chance(0.05) ? Number.NaN : filled } : {}),
    },
  } as Order;
};

const times = (rng: Rng, ids: readonly string[]) =>
  rng.chance(0.15)
    ? ids.filter(() => rng.chance(0.5))
    : Object.fromEntries(ids.filter(() => rng.chance(0.4)).map((id) => [id, T0 - rng.int(0, 2 * 86_400_000)]));

/**
 * The synced ownership record: ids (a Bitunix stop's order id among them), disowns, entries (an Orderly group among
 * them) and legs (HyroTrader or Orderly Full, Bybit Partial, a sent Orderly entry's markers) on two accounts.
 */
const genRecord = (rng: Rng, orders: readonly Order[]): unknown => {
  if (rng.chance(0.15)) return undefined;
  if (rng.chance(0.04)) return rng.pick(['x', [], { ids: 5 }, null]);
  const ids = [
    ...new Set(
      orders.flatMap((o) => [
        o.id,
        ...(o.id.includes('__') ? [o.id.split('__')[0]] : []),
        ...(o.parentId ? [o.parentId] : []),
      ]),
    ),
  ];
  const triggers = orders.filter((o) => o.price > 0).map((o) => o.price);
  // some legs near the case's clock, where a sent entry's price is still within its wait (TEAL-940)
  const legs = Object.fromEntries(
    [
      ...triggers.filter(() => rng.chance(0.3)).map((price) => `${SYMBOL}|${rng.pick(['long', 'short'])}|${price}`),
      ...triggers
        .filter(() => rng.chance(0.2))
        .map((price) => `${SYMBOL}|${rng.pick(['long', 'short'])}|partial|${price}`),
      ...triggers
        .filter(() => rng.chance(0.2))
        .map((price) => `${SYMBOL}|${rng.pick(['long', 'short'])}|${rng.pick(['sent', 'shown'])}|${price}`),
      ...(rng.chance(0.2) ? [`${SYMBOL}|${rng.pick(['long', 'short'])}|flat`] : []),
    ].map((key) => [key, rng.chance(0.4) ? T0 + rng.int(-60_000, 600_000) : T0 - rng.int(0, 2 * 86_400_000)]),
  );
  const map = () => ({
    ...(rng.chance(0.9) ? { [ACCOUNT]: times(rng, ids) } : {}),
    ...(rng.chance(0.2) ? { other: times(rng, ids) } : {}),
  });
  return {
    ...(rng.chance(0.7) ? { ids: map() } : {}),
    ...(rng.chance(0.35) ? { disowned: map() } : {}),
    ...(rng.chance(0.35) ? { entries: map() } : {}),
    ...(rng.chance(0.3) ? { legs: { [ACCOUNT]: legs } } : {}),
    ...(rng.chance(0.4) ? { adopted: { [ACCOUNT]: rng.chance(0.8), other: true } } : {}),
    ...(rng.chance(0.3) ? { adoptFrom: T0 - rng.int(0, 20 * 60_000) } : {}),
    ...(rng.chance(0.4) ? { fresh: rng.chance(0.8) } : {}),
  };
};

const genMode = (rng: Rng) => ({
  enabled: !rng.chance(0.04),
  autoStopLoss: !rng.chance(0.04),
  maxLoss: rng.chance(0.55)
    ? { kind: 'percentOfAdjustedBalance', value: rng.pick([0.5, 1, 2, 5]) }
    : { kind: 'amount', value: rng.pick([10, 50, 100, 500]) },
  bufferBps: rng.pick([0, 5, 10]),
  ...(rng.chance(0.06) ? { accountOverrides: { [ACCOUNT]: { exempt: true } } } : {}),
});

// --- the web modules, and the store they read -------------------------------------------------------------------

type Web = Record<string, (...args: never[]) => unknown>;

/**
 * The web modules' i18n instance: each `t(key, { defaultValue, ...values })` answers riskText's own fallback text and
 * is recorded, so a message the web produced reads back as the key and params Rust must carry (`decodeMessage`).
 */
const spoken = new Map<string, { key: string; params: Record<string, unknown> }>();
const recorder = {
  t: (key: string, options: Record<string, unknown> = {}) => {
    const { defaultValue, interpolation: _interpolation, ...values } = options;
    // only those the text uses: `spoken` is keyed by the text, so an unused one could be a later call's (TEAL-1074)
    const params = Object.fromEntries(
      Object.entries(values).filter(([name]) => String(defaultValue ?? key).includes(`{{${name}}}`)),
    );
    const text = String(defaultValue ?? key).replace(/{{(\w+)}}/g, (_, name: string) => String(params[name]));
    spoken.set(text, { key, params });
    return text;
  },
};

/** A message the web spoke, as `{ key, params, text }`; a param that is itself one (or ` (one)`) nests. */
const decodeMessage = (text: unknown): unknown => {
  const said = typeof text === 'string' ? spoken.get(text) : undefined;
  if (!said) return null;
  const params = Object.fromEntries(Object.entries(said.params).map(([name, value]) => [name, decodeParam(value)]));
  return { key: said.key, params, text };
};
/** What autoStopWorded put in an outcome: its message, where the web spoke it. */
const wordedOf = (outcome: unknown) => {
  const message = (outcome as { message?: unknown } | undefined)?.message;
  return typeof message === 'string' ? decodeMessage(message) : null;
};
const decodeParam = (value: unknown): unknown => {
  if (typeof value !== 'string') return value;
  const nested = decodeMessage(value);
  if (nested) return nested;
  const reason = / \((.+)\)$/s.exec(value);
  return reason && reason.index === 0 ? { parenthesized: decodeParam(reason[1]) } : value;
};
let state: Web;
let gate: Web;
let opening: Web;
let exclusion: Web;
let record: Web;
let maintainer: Web;
let closedTrade: Web;
let owner: Web;
let marketEntry: Web;
let planned: Web;
/** What the web's order reads find; only the planned-stop family puts an account's store there. */
const accountStores: { current: Record<string, unknown> } = { current: {} };
let settingsAtom: unknown;
let diagnosticLogAtom: unknown;
let createStore: () => { set: (atom: unknown, update: unknown) => void };
const clock = FakeTimers.install({
  now: T0,
  toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'Date'],
});

/** One case's settings, on a fresh store for the calls that take one and on the default store for those that do not. */
const settle = (mode: unknown, owned: unknown, now: number, frozen: unknown = {}) => {
  (maintainer.forgetAutoStopState as () => void)();
  spoken.clear();
  world.opening = () => [];
  (state.setAutoStopOwnedReader as (reader: undefined) => void)(undefined);
  (state.setAutoStopOwnedWriter as (writer: undefined) => void)(undefined);
  clock.reset();
  clock.setSystemTime(now);
  const trade = {
    enforcedRiskMode: mode,
    enforcedRiskAutoStopOwned: owned,
    enforcedRiskAutoStopFrozen: frozen,
    enforcedRiskAutoStopExcluded: {},
  };
  const update = (settings: { trade?: object }) => ({ ...settings, trade: { ...settings.trade, ...trade } });
  // telemetry only records, and re-redacts the whole ring on every record: carried across cases it dominates the run
  getDefaultStore().set(diagnosticLogAtom as never, [] as never);
  getDefaultStore().set(settingsAtom as never, update as never);
  const store = createStore();
  store.set(settingsAtom, update);
  return store;
};

// --- families --------------------------------------------------------------------------------------------------

interface Family {
  readonly cases: number;
  /** A slow family's default run: its first cases, and later ones that showed a difference or catch a broken rule (TEAL-1213). */
  readonly sample?: { readonly first: number; readonly keep: readonly number[] };
  /** The drawn input and the web modules' answer to it; `input` is what Rust reads. */
  readonly run: (
    rng: Rng,
    index: number,
  ) => Promise<{ input: unknown; output: unknown }> | { input: unknown; output: unknown };
}

/** A case drawn and then read back from its own encoding, so the oracle answers exactly what Rust reads. */
const drawn = <T>(value: T): T => decode(encode(value)) as T;

const ownershipCase = (rng: Rng) => {
  const book = genBook(rng);
  const orders = dress(rng, book.orders);
  return drawn({
    mode: genMode(rng),
    record: genRecord(rng, orders),
    exchangeName: rng.pick(VENUES),
    now: T0 + rng.int(0, 600_000),
    noteLegs: rng.chance(0.4),
    book: { ...book, orders },
  });
};

/** `decideEnforcedRiskOpening` on a drawn case, its message read back as the key and params Rust carries. */
const decidedOf = (input: {
  readonly book: unknown;
  readonly candidate: unknown;
  readonly gateMode: unknown;
  readonly autoStopLoss: boolean;
  readonly withExchange: boolean;
  readonly exchangeName: string;
}): Record<string, unknown> => {
  const decided = (opening.decideEnforcedRiskOpening as (...a: unknown[]) => Record<string, unknown>)(
    buildLegacyAutoStopBook(input.book as BookSpec),
    input.candidate,
    input.gateMode,
    input.autoStopLoss,
    { account: ACCOUNT, exchangeName: input.withExchange ? input.exchangeName : undefined },
  );
  // the book it decided on is the sender's to reuse; the crate does not return it, and `outcome` rests on it
  const { decisionBook: _decisionBook, ...result } = decided;
  return decided.kind === 'refuse'
    ? { ...result, message: decodeMessage(decided.message) ?? decided.message }
    : { ...result, worded: wordedOf(decided.outcome) };
};

/**
 * A trade at its max loss with auto stop loss's own resting entry (TEAL-1004), on the venues where the stop
 * attached to it cannot follow, and Bybit where it does: that stop a row attached to the entry, only on the entry's row, a row that is not reduce-only, or a
 * row of its own that only the reservation ties to the entry. Beside some, a stop or an entry of the trader's, or
 * a market add listed before it fills.
 */
const attachedCase = (rng: Rng) => {
  const scene = genScene(rng);
  const exchangeName = rng.pick(['hyperliquid', 'bitrue', 'lighter', 'mexc', 'bitunix', 'blofin', 'kucoin', 'bybit']);
  const market = { ...scene.market, isSpot: undefined, isInverse: false, info: undefined, takerFee: 0.0005 } as Market;
  const side = rng.pick([PositionSide.Long, PositionSide.Short]);
  const tick = market.precision.price;
  const lot = market.precision.amount;
  const away = (pct: number) =>
    Math.max(tick, Math.round((scene.center * (1 + (lossSign(side) * pct) / 100)) / tick) * tick);
  const held = rng.int(5, 40) * lot;
  const resting = rng.int(5, 40) * lot;
  const distance = rng.range(2, 6);
  const [stopAt, entryAt] = [away(distance), away(rng.range(0.3, 1.5))];
  const contractSize = market.contractSize ?? 1;
  const loss = (held * Math.abs(scene.center - stopAt) + resting * Math.abs(entryAt - stopAt)) * contractSize;
  const row = (id: string, own: boolean, fields: Partial<Order>): Order =>
    ({
      id,
      status: OrderStatus.Open,
      symbol: SYMBOL,
      type: OrderType.StopLoss,
      side: exitSide(side),
      price: stopAt,
      amount: resting,
      filled: 0,
      remaining: fields.amount ?? resting,
      reduceOnly: true,
      lastUpdate: 0,
      ...(own ? { clientOrderId: ownTag(exchangeName, id) } : {}),
      ...fields,
    }) as Order;
  const entry = (id: string, own: boolean, fields: Partial<Order>) =>
    row(id, own, { type: OrderType.Limit, side: entrySide(side), price: entryAt, reduceOnly: false, ...fields });
  /** The stop of the entry `parent` on a row that names no parent, as KuCoin and Hyperliquid list it (TEAL-1076). */
  const unparented = (parent: string, id: string, fields: Partial<Order>) =>
    exchangeName === 'kucoin'
      ? row(`${parent}__stop_loss`, false, { clientOrderId: ownTag(exchangeName, parent), ...fields })
      : row(id, true, fields);
  const shape = rng.pick(['row', 'entryOnly', 'openLeg', 'separate', 'none']);
  const nearer = rng.chance(0.15) ? away(distance * 0.6) : stopAt;
  const shown = shape === 'row' || shape === 'entryOnly' || shape === 'openLeg';
  const partly = rng.chance(0.1);
  const listsMarketAdd = rng.chance(0.2);
  const orders = [
    row('whole', true, { amount: rng.chance(0.5) ? 0 : held }),
    ...(shape === 'none'
      ? []
      : [
          entry('e1', true, {
            ...(shown ? { stopLoss: nearer } : {}),
            ...(rng.chance(0.15) ? { status: OrderStatus.Canceling } : {}),
            ...(partly ? { filled: lot, remaining: resting - lot } : {}),
          }),
        ]),
    ...(shape === 'row' ? [row('c1', false, { parentId: 'e1', price: nearer })] : []),
    ...(shape === 'openLeg' ? [row('c1', false, { parentId: 'e1', price: nearer, reduceOnly: false })] : []),
    ...(shape === 'separate' ? [unparented('e1', 'c1', { price: nearer })] : []),
    ...(listsMarketAdd
      ? [
          entry('m1', true, { type: OrderType.Market, price: scene.center, amount: lot, stopLoss: nearer }),
          shape === 'separate'
            ? unparented('m1', 'm1c', { price: nearer, amount: lot })
            : row('m1c', false, { parentId: 'm1', price: nearer, amount: lot }),
        ]
      : []),
    ...(rng.chance(0.15) ? [row('theirStop', false, { price: away(distance * 2), amount: held })] : []),
    ...(rng.chance(0.15) ? [entry('theirs', false, { stopLoss: away(distance * 2), amount: lot })] : []),
  ];
  const maxLoss = { kind: 'amount', value: loss * rng.range(1.01, 1.3) };
  const size = rng.int(1, 20) * lot;
  return drawn({
    mode: { enabled: true, autoStopLoss: true, maxLoss, bufferBps: 5 },
    record: undefined,
    exchangeName,
    withExchange: true,
    now: T0,
    side: sideName(side),
    book: {
      ctx: { market, balanceInQuote: true, btcPrice: 60_000 },
      policy: { kind: 'enforced', maxLoss, bufferBps: 5 },
      adjustedBalance: 10_000,
      positions: [
        {
          id: `${SYMBOL}:${side}`,
          symbol: SYMBOL,
          side,
          entryPrice: scene.center,
          contracts: held * contractSize,
          notional: held * contractSize * scene.center,
          leverage: 10,
          positionMode: PositionMode.OneWay,
          unrealizedPnl: 0,
          realizedPnl: 0,
          liquidationPrice: null,
          lastUpdate: 0,
          extra: { contractsNative: held },
        } as unknown as Position,
      ],
      positionsLoaded: true,
      orders,
      referencePrice: scene.center,
      lotStep: lot,
      farthestBrackets: {},
      reduceOnlyMarket: rng.chance(0.5),
      attachedStopOnResting: rng.chance(0.5),
      hooks: {
        nativeRemaining: {},
        ...(shape === 'none' ? {} : { bracketStopOf: { e1: nearer }, knownStopsOf: { e1: [nearer] } }),
      },
    },
    candidate: {
      side: entrySide(side),
      legs: [{ price: scene.center, nativeSize: size, marketFilled: true }],
    },
    gateMode: rng.pick(['cap', 'cap', 'refuse']),
    autoStopLoss: true,
  });
};

/** The page has one store: calls here read the case's or the default one, so the drawn legs are noted in both. */
const noteLegsOf = (input: ReturnType<typeof ownershipCase>, store: unknown) => {
  if (!input.noteLegs) return;
  const note = state.noteOwnAttachedLegs as (...a: unknown[]) => void;
  for (const into of [store, getDefaultStore()]) note(ACCOUNT, input.exchangeName, input.book.orders, input.now, into);
};

const FAMILIES: Record<string, Family> = {
  'web.ownedRecord': {
    cases: 600,
    run: (rng) => {
      const orders = genBook(rng).orders;
      const input = drawn({ a: genRecord(rng, orders), b: genRecord(rng, orders) });
      return {
        input,
        output: {
          merged: (record.mergeAutoStopOwned as (a: unknown, b: unknown) => unknown)(input.a, input.b) ?? null,
          read: (record.readAutoStopOwned as (a: unknown) => unknown)(input.a),
        },
      };
    },
  },
  'web.ownership': {
    cases: 800,
    run: (rng) => {
      const input = ownershipCase(rng);
      const store = settle(input.mode, input.record, input.now);
      const orders = input.book.orders;
      noteLegsOf(input, store);
      const s = state as Record<string, (...a: unknown[]) => unknown>;
      const side = (side: 'long' | 'short') => ({
        whole: (s.wholeStopOf(ACCOUNT, orders, SYMBOL, side) as Order | undefined)?.id ?? null,
        traderSlot:
          (s.traderFullSlotStop(ACCOUNT, orders, SYMBOL, side, input.exchangeName) as Order | undefined)?.id ?? null,
        besideTakeProfit:
          (
            s.ownStopBesideNewTakeProfit(ACCOUNT, input.exchangeName, orders, SYMBOL, side, { amount: 0 }, store) as
              Order | undefined
          )?.id ?? null,
      });
      return {
        input,
        output: {
          rows: orders.map((order) => ({
            owns: s.ownsAutoStop(order, orders, ACCOUNT, store),
            lossLong: s.isLossStopFor(order, SYMBOL, 'long'),
            lossShort: s.isLossStopFor(order, SYMBOL, 'short'),
            trigger: s.stopTriggerOf(order) ?? null,
            full: s.isFullStop(order),
            fullSlot: s.isFullSlotStop(order, input.exchangeName),
          })),
          long: side('long'),
          short: side('short'),
        },
      };
    },
  },
  'web.autoStopOptionsOf': {
    cases: 800,
    run: (rng) => {
      const input = drawn({ ...ownershipCase(rng), side: rng.pick(['long', 'short']) });
      const store = settle(input.mode, input.record, input.now);
      noteLegsOf(input, store);
      const { orders, positions } = input.book;
      const options = (state.autoStopOptionsOf as (...a: unknown[]) => Record<string, never>)(
        ACCOUNT,
        orders,
        positions,
        SYMBOL,
        input.side,
        store,
      );
      const ownsStop = options.ownsStop as (order: Order) => boolean;
      const ownsEntryBracket = options.ownsEntryBracket as (entry: unknown) => boolean;
      return {
        input,
        output: {
          stopOrderId: options.stopOrderId,
          liquidationPrice: options.liquidationPrice,
          ownsStop: orders.map((order) => ownsStop(order)),
          ownsEntryBracket: [...orders, ...(input.book.extraEntries ?? [])].map((entry) => ownsEntryBracket(entry)),
        },
      };
    },
  },
  'web.coreBookOf': {
    cases: 800,
    run: (rng) => {
      const input = drawn({
        ...ownershipCase(rng),
        side: rng.pick(['long', 'short']),
        withExchange: rng.chance(0.6),
      });
      noteLegsOf(input, settle(input.mode, input.record, input.now));
      const book = buildBook(input.book as BookSpec);
      const out = (state.coreBookOf as (...a: unknown[]) => never)(
        book,
        ACCOUNT,
        SYMBOL,
        input.side,
        input.withExchange ? input.exchangeName : undefined,
      );
      return { input, output: bookOut(out) };
    },
  },
  'web.decideOpening': {
    cases: 1500,
    run: (rng) => {
      const base = ownershipCase(rng);
      const input = drawn({
        ...base,
        candidate: genCandidate(rng, base.book as BookSpec),
        gateMode: rng.pick(['cap', 'refuse']),
        autoStopLoss: rng.chance(0.85),
        withExchange: rng.chance(0.8),
      });
      noteLegsOf(input, settle(input.mode, input.record, input.now));
      return { input, output: decidedOf(input) };
    },
  },
  'web.attachedStop': {
    cases: 600,
    run: (rng) => {
      const input = attachedCase(rng);
      settle(input.mode, input.record, input.now);
      return { input, output: decidedOf(input) };
    },
  },
  'web.autoStopWorded': {
    cases: 1000,
    run: (rng) => {
      const book = genBook(rng);
      const input = drawn({ book, candidate: genCandidate(rng, book), gateMode: rng.pick(['cap', 'refuse']) });
      const built = buildBook(input.book);
      const outcome = enforceOpeningRisk(built, input.candidate as never, input.gateMode as never);
      spoken.clear();
      const worded = (opening.autoStopWorded as (o: unknown, market: unknown) => unknown)(outcome, built.ctx.market);
      return { input, output: { outcome: worded, worded: wordedOf(worded) } };
    },
  },
  // the web's own copy of the venue lists, until it imports script-api-core's (`leaf.venues` holds that one)
  'web.attachedStopVenues': {
    cases: 400,
    run: (rng) => {
      const input = {
        venue: rng.pick([...Object.keys(exchangeMetadata), 'notavenue']),
        conditional: rng.chance(0.3),
        symbol: rng.pick(['BTC-PERP-INTX', 'BTC_USDC-PERPETUAL', 'BTC-CDE', 'BTC-USD', 'BTCUSDT']),
      };
      return {
        input,
        output: {
          attaches: (gate.attachesStopOnResting as (...a: unknown[]) => boolean)(input.venue, input.conditional),
          heldBy: (state.attachedStopHeldBy as (...a: unknown[]) => unknown)(input.venue) ?? null,
          cannotAmend: (state.cannotAmendStops as (...a: unknown[]) => boolean)(input.venue),
          // the web asks it of a Coinbase market only, by either name
          drbPerp: (marketEntry.isCoinbaseDrbPerp as (...a: unknown[]) => boolean)({ id: input.symbol, symbol: '' }),
        },
      };
    },
  },
  'web.pastMaxLossAlone': {
    cases: 800,
    run: (rng) => {
      const input = drawn({ book: genBook(rng), side: rng.pick([PositionSide.Long, PositionSide.Short]) });
      return {
        input,
        output: (exclusion.pastMaxLossAlone as (...a: unknown[]) => boolean)(buildBook(input.book), input.side),
      };
    },
  },
  'web.placementAmountOf': {
    cases: 800,
    run: (rng) => {
      const input = drawn({ order: resizeRow(rng), size: rng.pick([0, 1, 2, 7.5, 20, 0.1 + 0.2, -1, Number.NaN]) });
      return { input, output: world.placementAmountOf(input.order as Order, input.size) ?? null };
    },
  },
  // TEAL-1611: the lots of a sized stop, in the unit orders are sent in, wherever a contract is not one coin
  'web.stopLots': {
    cases: 1200,
    run: async (rng) => {
      const { stopLotsOf } = (await import(join(ORDER_DIR, 'stopLots.ts'))) as { stopLotsOf: (market: unknown, exchangeName: string) => Record<'step' | 'min' | 'max', number> };
      const contractSize = rng.pick([undefined, 0, 0.0001, 0.001, 0.01, 1, 10, 100, 1_000]);
      const unit = rng.pick([1, contractSize || 1]);
      const input = drawn({
        exchangeName: rng.pick(LOT_VENUES),
        contractSize,
        step: rng.pick([0.001, 0.01, 0.1, 1, 5]) * unit,
        min: rng.pick([0, 0.01, 1, 2, 7]) * unit,
        max: rng.pick([0, 15, 1_234.5, 100_000]) * unit,
      });
      const { exchangeName, step, min, max } = input;
      const market = { symbol: SYMBOL, contractSize: input.contractSize, precision: { amount: step }, limits: { amount: { min, max } } };
      const lots = stopLotsOf(market, exchangeName);
      return { input, output: { step: lots.step, min: lots.min, max: lots.max } };
    },
  },
  'web.maintainer': {
    cases: 600,
    sample: { first: 300, keep: [309, 313, 333, 341, 357, 374, 410, 519, 578] },
    run: (rng) => maintainerCase(rng, MAINTAINER_VENUES),
  },
  // the same maintainer, drawn around an entry that rests, fills in parts or goes, beside the side's own stop (TEAL-1076)
  'web.restingEntryStop': { cases: 160, run: (rng) => maintainerCase(rng, ENTRY_STOP_VENUES, ENTRY_KINDS) },
  // an own entry that rests while the balance moves, its size and price change, and the lists go incomplete or stale:
  // its stop follows the entry and never the balance (TEAL-633, TEAL-1011)
  'web.restingMaxLoss': { cases: 160, run: (rng) => maintainerCase(rng, RESTING_VENUES, RESTING_KINDS) },
  // its venue refuses half the cancels, so the retry and the taking back of a new stop are reached too
  'web.coinbase': { cases: 400, run: (rng) => maintainerCase(rng, ['coinbase'], COINBASE_KINDS) },
  // the account moves under the side: its balance, an opening sent and not yet listed, a position list that is not whole
  'web.maintainerBooks': { cases: 200, run: (rng) => maintainerCase(rng, MAINTAINER_VENUES, BOOK_KINDS) },
  // BloFin's one whole-position slot, which the trader's order fills whether or not the list shows it (TEAL-995)
  'web.blofinSlot': {
    cases: 200,
    sample: { first: 100, keep: [113, 160] },
    run: (rng) => maintainerCase(rng, ['blofin'], SLOT_KINDS),
  },
  // Coinbase's first stop beside one resting entry's
  'web.coinbaseEntryStop': { cases: 60, run: (rng) => maintainerCase(rng, ['coinbase'], COINBASE_ENTRY_KINDS) },
  'web.closedTrade': {
    cases: 400,
    sample: { first: 140, keep: [147, 150, 171, 244, 296, 328, 367] },
    run: (rng) => closedTradeCase(rng),
  },
  // the same trade margined in a coin, its saved max loss in dollars, in the coin or in no currency (TEAL-1135)
  'web.savedMaxLoss': { cases: 300, sample: { first: 140, keep: [] }, run: (rng) => closedTradeCase(rng, true) },
  // a replacement that shows late, in parts, too small, or goes again, beside a cancel often refused (TEAL-1087)
  'web.lateReplacement': {
    cases: 400,
    sample: { first: 140, keep: [147, 194, 235, 330, 362, 378] },
    run: (rng) => maintainerCase(rng, ['hyperliquid', 'bitrue'], LATE_KINDS),
  },
  // several own sized stops and buys on their way, gathered into one whole stop (TEAL-1205)
  'web.gatheredStops': {
    cases: 400,
    sample: { first: 140, keep: [] },
    run: (rng) => maintainerCase(rng, ['hyperliquid'], GATHER_KINDS),
  },
  // the nine rounds NX pins, then drawn ones
  'web.repeatedAdds': {
    cases: 80,
    sample: { first: 40, keep: [] },
    run: (rng, index) => repeatedAddsCase(rng, index),
  },
  // 400 cases of 50 commands: until the web gate runs on the crate and its TypeScript goes (TEAL-657)
  'web.plannedStops': { cases: 400, run: (rng) => plannedStopsCase(rng) },
};

// --- planned stops: commands in any order, on the page state the web holds -------------------------------------

const PLANNED_COMMANDS = 50;
/** Repeats weigh a kind: most draws hold or latch a side, then look at it. */
const PLANNED_KINDS = [
  ...Array.from({ length: 14 }, () => 'frame' as const),
  ...Array.from({ length: 6 }, () => 'reconcile' as const),
  ...Array.from({ length: 10 }, () => 'hold' as const),
  ...Array.from({ length: 4 }, () => 'latch' as const),
  'confirmed',
  'clear',
  'lose',
  'lose',
  'forget',
  'exempt',
] as const;
const PLANNED_ACCOUNTS = [ACCOUNT, 'other'];
const PLANNED_SYMBOLS = [SYMBOL, 'OTHER'];
const SENDS = ['s1', 's2', 's3'];

const PLANNED_SIDES = [PositionSide.Long, PositionSide.Short];

/** Rows for one side: none, open, zero, one zero beside an open one, or one with no readable size. */
const plannedPositions = (rng: Rng, symbol: string, side: PositionSide) => {
  const row = (contracts: number) => ({
    symbol,
    side,
    contracts,
    notional: contracts * 100,
    entryPrice: 100,
    leverage: 1,
  });
  return rng.pick([[], [], [row(0)], [row(5)], [row(5)], [row(0), row(5)], [{ ...row(0), contracts: Number.NaN }]]);
};

/** A loss stop, a take profit or an entry, in any state, some of the stops a resting entry's own. */
const plannedOrders = (rng: Rng, symbol: string, side: PositionSide) => {
  const row = (id: string, fields: object) => ({
    id: `${id}-${symbol}-${side}`,
    symbol,
    status: rng.pick([OrderStatus.Open, OrderStatus.Open, OrderStatus.Open, ...Object.values(OrderStatus)]),
    amount: 5,
    filled: 0,
    remaining: 5,
    lastUpdate: T0,
    ...fields,
  });
  const entry = row('entry', {
    type: OrderType.Limit,
    side: entrySide(side),
    price: side === PositionSide.Long ? 95 : 105,
    reduceOnly: false,
    ...(rng.chance(0.5) ? { clientOrderId: tag('entry') } : {}),
  });
  const size = rng.pick([0, 5, 5, 2]);
  const stop = row('stop', {
    type: rng.pick([OrderType.StopLoss, OrderType.StopLoss, OrderType.TrailingStopLoss, OrderType.TakeProfit]),
    side: exitSide(side),
    price: side === PositionSide.Long ? 90 : 110,
    amount: size,
    remaining: size,
    reduceOnly: true,
    ...(size === 0 && rng.chance(0.5) ? { close: true } : {}),
    ...rng.pick([{}, {}, {}, { parentId: entry.id }, { id: `${entry.id}__stop` }, { clientOrderId: tag('stop') }]),
  });
  return [...(rng.chance(0.3) ? [entry] : []), ...(rng.chance(0.5) ? [stop] : [])];
};

const plannedMarket = (symbol: string) => ({
  id: symbol,
  symbol,
  base: 'BASE',
  quote: 'USDT',
  active: true,
  precision: { amount: 1, price: 1 },
  limits: { amount: { min: 1, max: 1e7 }, leverage: { min: 1, max: 100 } },
  contractSize: 1,
  takerFee: 0.0005,
});

/** The store a frame or a placement reads: rows, and how far each list can be trusted (TEAL-1099). */
const plannedStore = (rng: Rng) => {
  const each = <T>(rows: (rng: Rng, symbol: string, side: PositionSide) => T[]) =>
    PLANNED_SYMBOLS.flatMap((symbol) => PLANNED_SIDES.flatMap((side) => rows(rng, symbol, side)));
  const current = rng.chance(0.5);
  return {
    loaded: current
      ? { positions: true, positionsComplete: true, orders: true }
      : {
          positions: rng.pick([true, true, true, true, false, undefined]),
          positionsComplete: rng.chance(0.7),
          positionsStale: rng.chance(0.4),
          orders: rng.pick([true, true, true, true, false, undefined]),
          ordersStale: rng.chance(0.4),
        },
    positions: each(plannedPositions),
    orders: each(plannedOrders),
    // a frame skips a symbol with no market, a spot market and an option
    markets: PLANNED_SYMBOLS.filter(() => !rng.chance(0.05)).map((symbol) => ({
      ...plannedMarket(symbol),
      ...(rng.chance(0.1) ? rng.pick([{ isSpot: true }, { option: {} }]) : {}),
    })),
    /** With no price the budget cannot be read. */
    priced: rng.chance(0.6),
  };
};

const plannedCommand = (rng: Rng) => ({
  kind: rng.pick(PLANNED_KINDS),
  // most on one account and symbol, so that a side sees many commands
  account: rng.chance(0.85) ? ACCOUNT : 'other',
  symbol: rng.chance(0.85) ? SYMBOL : 'OTHER',
  side: rng.pick(['long', 'short'] as const),
  price: rng.chance(0.05) ? rng.pick([Number.NaN, Number.POSITIVE_INFINITY, 0, -1]) : rng.int(1, 5_000) / 10,
  // hold
  venue: rng.pick(VENUES),
  store: plannedStore(rng),
  /** This page's sends on the side; the last two open nothing now. */
  opening: rng.chance(0.25)
    ? [
        rng.pick([
          { sendId: 'opening', closeOnly: false },
          { sendId: 'closing', closeOnly: true },
          { sendId: 'resting:entry', closeOnly: false },
        ]),
      ]
    : [],
  /** The symbol's fill journals: a blind one and one with a fill may hide a position. */
  journals: rng.chance(0.25)
    ? [
        rng.pick([
          { baseline: null, fills: [] },
          { baseline: 0, fills: [{ amount: 1 }] },
          { baseline: 0, fills: [] },
        ]),
      ]
    : [],
  onStopSide: !rng.chance(0.15),
  // latch
  sendId: rng.pick(SENDS),
  autoStopLatch: rng.chance(0.3),
  // frame: what the ledger still holds
  sends: [...SENDS, 'resting:entry']
    .filter(() => rng.chance(0.2))
    .map((sendId) => ({
      sendId,
      closeOnly: rng.chance(0.2),
      symbol: rng.pick(PLANNED_SYMBOLS),
      side: rng.pick([OrderSide.Buy, OrderSide.Sell]),
    })),
  // reconcile
  observation: {
    open: rng.pick([true, true, false, undefined]),
    fullyStopped: rng.chance(0.2),
    covered: rng.chance(0.35),
    coverKnown: rng.chance(0.7),
    reducingStopRests: rng.chance(0.5),
    lossStopShown: rng.chance(0.3),
    sending: rng.chance(0.25),
    autoStop: rng.chance(0.25),
    heldSends: SENDS.filter(() => rng.chance(0.3)),
  },
});
type PlannedCommand = ReturnType<typeof plannedCommand> & {
  /** Each shown side's stops as the shared core reads them, which the crate's own core families cover. */
  stopStates?: { symbol: string; side: string; stopState: string | null }[];
};

const plannedEngine = ({ venue, store }: PlannedCommand) => {
  const { priced, markets, ...lists } = store;
  return {
    name: venue,
    store: {
      ...lists,
      balance: { total: 10_000, free: 10_000, used: 0, upnl: 0 },
      marketsBySymbol: Object.fromEntries(markets.map((market) => [market.symbol, market])),
      tickersBySymbol: priced
        ? Object.fromEntries(PLANNED_SYMBOLS.map((symbol) => [symbol, { symbol, last: 100 }]))
        : {},
      tickersById: {},
    },
  };
};

/** The real gate's reconcile on one account's frame. */
const framePlanned = (command: PlannedCommand) => {
  const { account } = command;
  const engine = plannedEngine(command);
  accountStores.current = { [account]: engine.store };
  world.ledger = { sends: command.sends.map((send) => ({ ...send })), journals: [] };
  try {
    const policy = (gate.enforcedRiskPolicyFor as unknown as (a: string) => unknown)(account);
    command.stopStates = PLANNED_SYMBOLS.flatMap((symbol) => {
      const market = engine.store.marketsBySymbol[symbol];
      if (!market || market.isSpot || market.option) return [];
      const book = (gate.buildEnforcedRiskBook as unknown as (input: unknown) => EnforcedRiskBook)({
        accountName: account,
        symbol,
        market,
        exchange: engine,
        policy,
      });
      return PLANNED_SIDES.map((side) => ({
        symbol,
        side: sideName(side),
        stopState: readEnforcedRiskBudget({ ...book, plannedStops: {} }, side)?.stopState ?? null,
      }));
    });
    (gate.reconcileEnforcedRiskPlannedStops as unknown as (a: string, e: unknown) => void)(account, engine);
  } finally {
    world.ledger = { sends: [], journals: [] };
    accountStores.current = {};
  }
};

const setTrade = (fields: object) =>
  getDefaultStore().set(
    settingsAtom as never,
    ((settings: { trade?: object }) => ({ ...settings, trade: { ...settings.trade, ...fields } })) as never,
  );

interface PlannedMode {
  readonly enabled: true;
  /** Auto stop loss places the stop on the venues it supports, so no held stop is handed back there. */
  readonly autoStopLoss: boolean;
}

/** The real gate's `holdStopAsPlanned`. */
const holdPlanned = (command: PlannedCommand): string => {
  const { account, symbol, side, price } = command;
  const engine = plannedEngine(command);
  const entry = side === 'long' ? OrderSide.Buy : OrderSide.Sell;
  world.ledger = {
    sends: command.opening.map((send) => ({ ...send, symbol, side: entry })),
    journals: command.journals.map((journal) => ({ ...journal, symbol })),
  };
  try {
    const held = (gate.holdStopAsPlanned as unknown as (input: unknown) => boolean)({
      accountName: account,
      symbol,
      market: { isSpot: false },
      binding: { assertCurrent: () => undefined, getEngine: () => engine },
      side: side === 'long' ? OrderSide.Sell : OrderSide.Buy,
      price,
      onStopSide: command.onStopSide,
    });
    return held ? 'hold' : 'send';
  } catch (error) {
    if (error instanceof RangeError && !(price > 0 && Number.isFinite(price))) return 'refusePrice';
    if ((error as { outcome?: unknown }).outcome !== 'notSent') throw error;
    return 'refuseWrongSide';
  } finally {
    world.ledger = { sends: [], journals: [] };
  }
};

const applyPlanned = (command: PlannedCommand, mode: PlannedMode): string | null => {
  const { kind, account, symbol, side, price, observation } = command;
  const call = (name: string, ...args: unknown[]) =>
    (planned[name] as unknown as (...a: unknown[]) => unknown)(account, symbol, side, ...args);
  if (kind === 'hold') return holdPlanned(command);
  if (kind === 'frame') framePlanned(command);
  else if (kind === 'confirmed') call('noteBracketConfirmed');
  // another tab or device, or restored settings, removed them
  else if (kind === 'lose') setTrade({ enforcedRiskPlannedStops: {} });
  else if (kind === 'forget') (planned.forgetPlannedStopWarnings as unknown as (a: string) => void)(account);
  else if (kind === 'exempt') {
    setTrade({ enforcedRiskMode: { ...mode, accountOverrides: { [account]: { exempt: true } } } });
    setTrade({ enforcedRiskMode: mode });
  } else if (kind === 'clear') call('clearPlannedStop');
  else if (kind === 'latch') call('latchUnconfirmedStop', command.sendId, price, undefined, command.autoStopLatch);
  else {
    const { heldSends, ...seen } = observation;
    const holdsSend = (ids: ReadonlySet<string>) => heldSends.some((id) => ids.has(id));
    call('reconcilePlannedStop', { ...seen, holdsSend });
  }
  return null;
};

/** What the trader has after each command: the planned stops, the closed sides and the warnings on screen. */
const plannedStopsCase = (rng: Rng) => {
  const input: { mode: PlannedMode; commands: PlannedCommand[] } = drawn({
    mode: { enabled: true, autoStopLoss: rng.chance(0.3) },
    commands: Array.from({ length: PLANNED_COMMANDS }, () => plannedCommand(rng)),
  });
  settle(input.mode, undefined, T0);
  setTrade({ enforcedRiskPlannedStops: {} });
  (planned.forgetPlannedStopState as unknown as () => void)();
  world.toasts.clear();
  const sides = PLANNED_ACCOUNTS.flatMap((account) =>
    PLANNED_SYMBOLS.flatMap((symbol) => (['long', 'short'] as const).map((side) => ({ account, symbol, side }))),
  );
  const steps = input.commands.map((command) => {
    world.warnings = [];
    const result = applyPlanned(command, input.mode);
    const heldWarnings = world.warnings.map(
      ({ message }) => (decodeMessage(message) as { params?: { held?: unknown } } | null)?.params?.held,
    );
    return {
      result,
      warned: heldWarnings.filter((held): held is number => typeof held === 'number').sort((a, b) => a - b),
      sides: sides.map(({ account, symbol, side }) => {
        const shown = (kind: string) => world.toasts.has(`enforced-risk-${kind}:${account}\0${symbol}\0${side}`);
        const stops = (planned.readPlannedStops as unknown as (a: string, s: string) => Record<string, number>)(
          account,
          symbol,
        );
        const latched = (planned.latchedSides as unknown as (a: string) => { symbol: string; side: string }[])(account);
        return {
          planned: stops[side] ?? null,
          latched: latched.some((latch) => latch.symbol === symbol && latch.side === side),
          heldWarning: shown('held-stop-open'),
          latchWarning: shown('unconfirmed-stop'),
        };
      }),
    };
  });
  return { input, output: steps };
};

// --- the maintainer: seeded events on a clock ----------------------------------------------------------------

/** One or more of each way an exchange counts its step, minimum and maximum (`OrderMinimum` in the engine). */
const LOT_VENUES = [
  'blofin',
  'okx',
  'okxdemo',
  'okxeu',
  'okxeudemo',
  'okxspot',
  'mexc',
  'kucoin',
  'coinbase',
  'bitget',
  'bitgetusdc',
  'bitgetinverse',
  'bybit',
  'bybitinverse',
  'binance',
  'binanceinverse',
  'bitrue',
  'bitunix',
  'woo',
  'hyperliquid',
];

const MAINTAINER_VENUES = [
  'bybit',
  'hyrotrader',
  'mexc',
  'kraken',
  'hyperliquid',
  'kucoin',
  'bitrue',
  'bitunix',
  'woofi',
  'paper',
  // the engine places a whole stop again, as a pair, when a whole take profit joins it (TEAL-939)
  'woo',
  'woo',
  'blofin',
  'blofin',
  'okx',
];
const PAIRED_VENUES = ['woo', 'blofin'];
const STEPS = [300, 1_000, 2_500, 5_000, 9_000, 12_500, 14_000, 15_500, 16_000, 31_000];

/** Venue refusals of a stop's distance: one naming no bound, one naming its band. */
const DISTANCE_REFUSALS = [
  'Order price is not within the price limit',
  'Order price cannot be more than 50% away from the reference price',
];

/** Where a pass leaves a resting entry's stop alone, and two where it moves one. */
const ENTRY_STOP_VENUES = ['hyperliquid', 'kucoin', 'bitrue', 'bybit', 'blofin'];
const KINDS = [
  'frame',
  'frame',
  'move',
  'move',
  'replace',
  'trader',
  'entry',
  'marketEntry',
  'dropEntries',
  'resize',
  'flat',
  'reopen',
  'putBack',
  'takeProfit',
  'takeProfit',
  'dropTakeProfit',
];
const ENTRY_KINDS = ['frame', 'entry', 'entryStatus', 'partFill', 'fill', 'cancelEntry', 'move', 'resize'];
const RESTING_VENUES = ['bybit', 'blofin', 'okx', 'woo', 'mexc', 'kucoin', 'woofi'];
const RESTING_KINDS = [
  'frame',
  'balance',
  'balance',
  'balance',
  'resizeUp',
  'resizeUp',
  'resizeDown',
  'resizeDown',
  'moveEntry',
  'entry',
  'cancelResting',
  'incomplete',
  'missing',
  'missing',
  'send',
  'fill',
  'flat',
];
/** Coinbase, where every move and resize is a new stop and a cancel, and a closed side's stops are cleared (TEAL-1103). */
const COINBASE_KINDS = [
  'frame',
  'move',
  'replace',
  'entry',
  'entryStatus',
  'dropEntries',
  'grow',
  'resize',
  'flat',
  'reopen',
];
const COINBASE_ENTRY_KINDS = ['frame', 'entryStatus'];
const BOOK_KINDS = [...KINDS, 'balance', 'balance', 'balance', 'send', 'send', 'incomplete', 'incomplete'];
const LATE_KINDS = [
  'frame',
  'land',
  'land',
  'land',
  'land',
  'cancelled',
  'cancelled',
  'drop',
  'move',
  'grow',
  'resize',
  'flat',
  'reopen',
];
const GATHER_KINDS = [
  'frame',
  'land',
  'land',
  'land',
  'land',
  'cancelled',
  'cancelled',
  'send',
  'send',
  'entry',
  'entryStatus',
  'fill',
  'move',
  'trader',
  'grow',
  'resize',
  'balance',
  'flat',
  'reopen',
];
const SLOT_KINDS = [
  'frame',
  'occupy',
  'occupy',
  'show',
  'show',
  'show',
  'hide',
  'hide',
  'relist',
  'relist',
  'free',
  'flat',
  'reopen',
  'resize',
  'reopenUnseen',
  'reopenUnseen',
];

/** A take profit sent from Tealstreet: the orders it found and the ids its answer named. */
interface SentTakeProfit {
  before: Order[];
  amount: number;
  close: boolean;
  answered?: string[];
}

/** Seeded events of `kinds` on one of `venues`; the resting-entry family always starts with an entry. */
const maintainerCase = async (rng: Rng, venues: readonly string[], kinds: readonly string[] = KINDS) => {
  const scene = genScene(rng);
  const step = scene.market.precision.amount;
  const side = rng.pick([PositionSide.Long, PositionSide.Short]);
  const venue = rng.pick(venues);
  // Coinbase's perps enforce reduce-only and are told by their symbol
  const perp = venue === 'coinbase' && rng.chance(0.25);
  const market = {
    ...scene.market,
    isSpot: undefined,
    takerFee: 0.0005,
    // an order size most positions here outgrow: WOO's own sized stops are then several parts of one (TEAL-961)
    ...(rng.chance(0.6) ? { limits: { ...scene.market.limits, amount: { min: step * 2, max: step * 15 } } } : {}),
    ...(perp ? { symbol: `${SYMBOL}_USDC-PERPETUAL` } : {}),
  } as Market;
  const oneSlot = kinds === SLOT_KINDS;
  const resting = kinds === RESTING_KINDS;
  /** Bybit's API, the demo account's included: its slot rows carry `stopScope: 'position'`. */
  const bybitRows = venue.startsWith('bybit') || venue === 'paper';
  const mode = {
    ...genMode(rng),
    enabled: true,
    autoStopLoss: true,
    accountOverrides: undefined,
    // an amount of money follows no balance
    ...(resting ? { maxLoss: { kind: 'percentOfAdjustedBalance', value: rng.pick([0.5, 1, 2]) } } : {}),
  };
  const policy = resolveEnforcedRiskAccount(withEnforcedRiskDefaults(mode), ACCOUNT);
  const tick = market.precision.price;
  const lot = market.precision.amount;
  const snap = (price: number) => Math.max(tick, Math.round(price / tick) * tick);
  const at = (from: number, pct: number) => snap(from * (1 + (lossSign(side) * pct) / 100));
  const contractSize = market.contractSize ?? 1;
  const position = (size: number): Position =>
    ({
      id: `${SYMBOL}:${side}`,
      symbol: SYMBOL,
      side,
      entryPrice: scene.center,
      contracts: market.isInverse ? (size * contractSize) / scene.center : size * contractSize,
      notional: market.isInverse ? size * contractSize : size * contractSize * scene.center,
      leverage: 10,
      positionMode: PositionMode.OneWay,
      unrealizedPnl: 0,
      realizedPnl: 0,
      liquidationPrice: null,
      lastUpdate: 0,
      extra: { contractsNative: size },
    }) as unknown as Position;
  const spec = {
    ctx: { market, balanceInQuote: !market.isInverse && !market.info?.isQuanto, btcPrice: 60_000 },
    policy,
    adjustedBalance: rng.pick([1_000, 10_000, 50_000]) * (market.isInverse ? 1 / scene.center : 1),
    positionsLoaded: true,
    referencePrice: scene.center,
    lotStep: lot,
    farthestBrackets: {},
    reduceOnlyMarket: rng.chance(0.5),
    attachedStopOnResting: rng.chance(0.5),
    hooks: { nativeRemaining: {} },
  };
  let seq = 0;
  const stopOrder = (price: number, own: boolean, amount = 0, fields: Partial<Order> = {}): Order => {
    const id = `s${++seq}`;
    return {
      id,
      status: OrderStatus.Open,
      symbol: SYMBOL,
      type: OrderType.StopLoss,
      side: exitSide(side),
      price,
      amount,
      filled: 0,
      remaining: amount,
      reduceOnly: true,
      lastUpdate: 0,
      ...(own ? { clientOrderId: ownTag(venue, id) } : {}),
      ...(bybitRows && rng.chance(0.5) ? { extra: { stopScope: 'position' } } : {}),
      // a whole Bitunix stop sharing its order with a take profit (TEAL-939)
      ...(venue === 'bitunix' && amount === 0 && rng.chance(0.4) ? { id: `${id}__${SYMBOL}__sl` } : {}),
      ...fields,
    } as Order;
  };
  const entryStatus = () =>
    rng.pick([OrderStatus.Open, OrderStatus.Open, OrderStatus.Canceling, OrderStatus.Updating, OrderStatus.Creating]);
  /** The stop of the resting entry `id`, as the venue's engine lists it. */
  const entryStop = (id: string, ownEntry: boolean, price: number, amount: number): Order => {
    const child = `${id}__stop_loss`;
    switch (venue) {
      // Orderly lists it under the group the entry's send answered with (TEAL-936)
      case 'woofi':
        return stopOrder(price, false, amount, {
          id: child,
          parentId: `g${id}`,
          reduceOnly: false,
          extra: { stopScope: 'standalone' },
        });
      // these two name no parent (TEAL-1076): KuCoin's carries the entry's client id, Hyperliquid's a tag of its own
      case 'kucoin':
        return stopOrder(price, false, amount, {
          id: child,
          ...(ownEntry ? { clientOrderId: ownTag(venue, id) } : {}),
        });
      case 'hyperliquid':
        return stopOrder(price, ownEntry, amount);
      default:
        return stopOrder(price, false, amount, { id: child, parentId: id, reduceOnly: false });
    }
  };
  const size = () => rng.int(1, 40) * lot;
  /** When the account list now shown was asked for, and the trader's order that fills BloFin's slot at the venue. */
  let ordersReadAt: number | undefined;
  let filler: Order | undefined;
  let adjustedBalance = spec.adjustedBalance;
  let extraEntries: ReturnType<typeof genEntry>[] = [];
  const engine = {
    name: venue,
    store: {
      ...(oneSlot ? { ordersReadCover: (symbol: string) => (symbol === '' ? ordersReadAt : undefined) } : {}),
      orders: [] as Order[],
      positions: resting ? [] : [position(size())],
      marketsBySymbol: { [SYMBOL]: market },
      loaded: { positions: true, positionsComplete: true, orders: true, ordersStale: false },
    },
  };
  // `readEnforcedRiskBookForEngine`'s field: NX #12045 renamed `book` to `bookAsRead`
  const book = () =>
    ({
      market,
      bookAsRead: buildBook({
        ...spec,
        adjustedBalance,
        ...(extraEntries.length > 0 ? { extraEntries } : {}),
        positions: engine.store.positions,
        orders: engine.store.orders,
      } as never),
    }) as const;
  const priced = () => {
    const result = autoStopPrice(book().bookAsRead, side);
    return result.kind === 'price' ? result.price : scene.center * (1 + lossSign(side) * 0.02);
  };
  const owned = rng.chance(0.4) ? { fresh: true } : rng.chance(0.5) ? undefined : { ids: {}, fresh: true };
  settle(mode, owned, T0);
  const sized = ['kraken', 'bitrue', 'hyperliquid', 'coinbase'].includes(venue);
  const gathers = kinds === GATHER_KINDS;
  const late = kinds === LATE_KINDS || gathers;
  const echo = !late && (resting || rng.chance(0.7));
  /** The sends no list shows yet, each as the rows the venue's engine made of it, and the stops whose cancel it took. */
  let unlisted: Order[][] = [];
  let taken: string[] = [];
  const answers: Answer[] = [];
  world.engine = engine;
  world.book = book;
  world.opening = () => extraEntries.filter((o) => !o.closeOnly).map((o) => ({ symbol: SYMBOL, side: o.side }));
  world.current = true;
  world.sends = [];
  world.warnings = [];
  world.infos = [];
  // the engine proves one orders read just after a refused cancel, where the web may take a new stop back: the reads a
  // first stop (TEAL-841), an unseen one and an unanswered move ask for have no Rust twin
  const reader = engine as typeof engine & { requestOrdersRead?: () => Promise<string> };
  const proves = venue === 'coinbase' && rng.chance(0.7);
  const withdrawRead = () => {
    reader.requestOrdersRead = undefined;
  };
  const offerRead = () => {
    Object.assign(engine.store, { hasOrdersReadCover: () => true });
    reader.requestOrdersRead = async () => {
      withdrawRead();
      return 'read';
    };
    setTimeout(withdrawRead, 1);
  };
  /** Bybit refuses to move a part-filled entry's stop until the entry changes (TEAL-1086). */
  const ofPartFilledEntry = (id: string) => {
    const orders = engine.store.orders;
    const entry = orders.find((o) => o.id === orders.find((stop) => stop.id === id)?.parentId);
    return venue === 'bybit' && entry !== undefined && entry.filled > 0;
  };
  world.answer = (kind: Send['kind']) => {
    if (oneSlot && filler && kind === 'place' && world.sends[world.sends.length - 1].amount === 0) {
      const refused = { error: 'the slot is taken', outcome: 'rejected', venueCode: '102114' };
      answers.push(refused);
      return refused;
    }
    const roll = kind === 'cancel' && (venue === 'coinbase' || late) ? rng.next() / 6 : rng.next();
    if (late && kind === 'place' && roll >= 0.08) {
      const rows = engineRows();
      if (rng.chance(0.85)) unlisted.push(rows);
      const answer: Answer =
        roll < 0.12
          ? { error: 'place timed out', outcome: 'unknown' }
          : { ids: rng.chance(0.7) ? rows.map((o) => (venue === 'hyperliquid' ? String(o.clientOrderId) : o.id)) : [] };
      answers.push(answer);
      return answer;
    }
    if (late && kind === 'cancel' && roll >= 0.08) taken.push(...world.sends[world.sends.length - 1].ids);
    if (proves && kind === 'cancel' && roll < 0.12) offerRead();
    const answer: Answer =
      kind === 'amend' && ofPartFilledEntry(world.sends[world.sends.length - 1].ids[0])
        ? { error: 'you cannot modify StopLossX as this order in PartiallyFilled status', outcome: 'rejected' }
        : roll < 0.08
          ? { error: `${kind} refused`, outcome: 'notSent' }
          : roll < 0.12
            ? { error: `${kind} timed out`, outcome: 'unknown' }
            : roll < 0.18 && kind !== 'cancel'
              ? // a refusal of the stop's distance, generic or naming its band: both hosts re-price (TEAL-643, TEAL-971)
                { error: rng.pick(DISTANCE_REFUSALS), outcome: 'notSent' }
              : { ids: kind === 'place' ? (rng.chance(0.7) ? [`p${++seq}`] : []) : [] };
    answers.push(answer);
    if (echo && !('error' in answer)) echoed(kind, answer);
    return answer;
  };
  /** The last placement as the engine rests it: over the max lot Bitrue's makes several, rounded or short at times. */
  const engineRows = (): Order[] => {
    const { price = 0, amount = 0 } = world.sends[world.sends.length - 1];
    const most = market.limits?.amount?.max ?? Infinity;
    const lots = venue === 'bitrue' && amount > most ? Math.ceil(amount / most) : 1;
    const each = Math.floor(amount / lots / lot + 1e-9) * lot;
    const sizes = Array.from({ length: lots }, (_, i) => (i === 0 ? amount - each * (lots - 1) : each));
    if (amount > 0 && rng.chance(0.15)) sizes[0] = Math.max(lot, sizes[0] - lot);
    const tagged = rng.chance(venue === 'bitrue' ? 0.5 : 0.9);
    return sizes.map((rests) => stopOrder(price, tagged || venue === 'hyperliquid', rests));
  };
  const echoed = (kind: Send['kind'], answer: Answer) => {
    const sent = world.sends[world.sends.length - 1];
    const orders = engine.store.orders;
    if (kind === 'amend')
      engine.store.orders = orders.map((o) =>
        o.id === sent.ids[0]
          ? ({
              ...o,
              ...(sent.price !== undefined ? { price: sent.price } : {}),
              ...(sent.amount !== undefined ? { amount: sent.amount, remaining: sent.amount } : {}),
            } as Order)
          : o,
      );
    if (kind === 'cancel') engine.store.orders = orders.filter((o) => !sent.ids.includes(o.id));
    if (kind === 'place' && 'ids' in answer && answer.ids?.length)
      engine.store.orders = [
        ...orders,
        {
          ...stopOrder(sent.price ?? 0, true, sent.amount ?? 0),
          id: (state.stopRowId as (...a: unknown[]) => string)(venue, answer.ids[0]),
          clientOrderId: ownTag(venue, answer.ids[0]),
        },
      ];
  };

  // the side's first stops, around the price the core gives it now
  const price0 = priced();
  const first =
    kinds === COINBASE_ENTRY_KINDS || oneSlot || resting ? 0 : gathers ? rng.int(1, 4) : rng.int(0, 3);
  for (let i = 0; i < first; i += 1) {
    const own = rng.chance(gathers ? 0.85 : 0.7);
    engine.store.orders.push(
      stopOrder(
        at(price0, rng.pick([-0.4, -0.1, 0, 0, 0.1, 0.5, 2])),
        own,
        (sized || rng.chance(0.3)) && rng.chance(0.7) ? size() : 0,
      ),
    );
  }
  const events: {
    at: number;
    orders: Order[];
    positions: Position[];
    kind: string;
    leg?: { trigger: number; restless: boolean };
    entries?: string[];
    takeProfit?: SentTakeProfit;
    ordersReadAt?: number;
    balance?: number;
    pending?: typeof extraEntries;
    incomplete?: boolean;
    stale?: boolean;
  }[] = [];
  let leg: { trigger: number; restless: boolean } | undefined;
  let entries: string[] | undefined;
  let takeProfit: SentTakeProfit | undefined;
  const besideTakeProfit: (string | null)[] = [];
  /** A Bitunix stop whose take profit alone was cancelled: the engine places it again under a new order. */
  let putBack: Order | undefined;
  /** The rows an out-of-date order list left out. */
  let unseen: Order[] | undefined;
  /** The resting entry and its stop, at the entry's new size and price. */
  const changeResting = (size: number, price = 0) => {
    const entry = engine.store.orders.find((o) => o.type === OrderType.Limit);
    if (!entry) return;
    const amount = Math.max(lot, Math.round((entry.amount * size) / lot) * lot);
    engine.store.orders = engine.store.orders.map((o) =>
      o === entry
        ? { ...o, amount, remaining: amount, price: at(o.price, price) }
        : o.id === `${entry.id}__stop_loss`
          ? { ...o, amount, remaining: amount }
          : o,
    );
  };
  /** The positions an incomplete list left out. */
  let missing: Position[] | undefined;
  const mutate = (kind: string) => {
    const store = engine.store;
    if (putBack && rng.chance(0.8)) {
      const { clientOrderId: _clientOrderId, ...stop } = putBack;
      store.orders = [...store.orders, { ...stop, id: `s${++seq}` } as Order];
    }
    putBack = undefined;
    if (unseen) {
      // the list is read again: what it missed still rests, or went meanwhile
      if (rng.chance(0.7)) store.orders = unseen;
      store.loaded = { ...store.loaded, ordersStale: false };
      unseen = undefined;
    }
    const stops = store.orders.filter((o) => o.type === OrderType.StopLoss && o.parentId === undefined);
    const any = () => rng.pick(stops);
    switch (kind) {
      case 'move':
        if (stops.length > 0) {
          const target = any();
          const moved = at(target.price, rng.pick([-1.5, -0.5, -0.05, 0.05, 0.5, 1.5]));
          store.orders = store.orders.map((o) => (o === target ? ({ ...o, price: moved } as Order) : o));
        }
        break;
      case 'land': {
        if (unlisted.length === 0) break;
        const rows = rng.pick(unlisted);
        // the parts of one send may not all show at once
        const now = rng.chance(0.8) ? rows : rows.slice(0, rng.int(1, rows.length));
        unlisted = unlisted.map((left) => (left === rows ? left.filter((o) => !now.includes(o)) : left));
        unlisted = unlisted.filter((left) => left.length > 0);
        store.orders = [...store.orders, ...now];
        break;
      }
      case 'cancelled':
        store.orders = store.orders.filter((o) => !taken.includes(o.id));
        taken = [];
        break;
      case 'drop':
        if (stops.length > 0) {
          const gone = any();
          store.orders = store.orders.filter((o) => o !== gone);
        }
        break;
      case 'replace':
        if (stops.length > 0) {
          const target = any();
          store.orders = [
            ...store.orders.filter((o) => o !== target),
            stopOrder(at(target.price, rng.pick([-0.5, -0.1, 0.3])), rng.chance(0.8), target.amount),
          ];
        }
        break;
      case 'trader':
        store.orders = [...store.orders, stopOrder(at(priced(), rng.pick([-0.3, 0.3, 1])), false)];
        break;
      case 'entry': {
        const id = `e${++seq}`;
        const legPrice = at(priced(), rng.pick([-0.6, -0.2, 0.4]));
        const ownEntry = resting || rng.chance(0.6);
        // Bybit clones an entry's attached leg at the entry's amount; a leg of another size is no leg there
        const amount = size();
        store.orders = [
          ...store.orders,
          {
            id,
            // a cancel, an amend or a send still unanswered: the entry may fill, and then needs its stop (TEAL-1076)
            status: entryStatus(),
            symbol: SYMBOL,
            type: OrderType.Limit,
            side: entrySide(side),
            price: at(scene.center, -0.5),
            amount,
            filled: 0,
            remaining: amount,
            reduceOnly: false,
            lastUpdate: 0,
            stopLoss: legPrice,
            ...(ownEntry ? { clientOrderId: ownTag(venue, id) } : {}),
          } as Order,
          entryStop(id, ownEntry, legPrice, amount),
        ];
        if (venue === 'woofi' && ownEntry) {
          entries = [`g${id}`];
          (state.rememberOwnAutoStopEntries as (...a: unknown[]) => void)(entries, ACCOUNT, getDefaultStore());
        }
        break;
      }
      case 'putBack': {
        const shared = stops.filter((o) => /__.+__sl$/.test(o.id));
        if (shared.length > 0) {
          putBack = rng.pick(shared);
          store.orders = store.orders.filter((o) => o !== putBack);
        }
        break;
      }
      case 'marketEntry': {
        // TEAL-692: an own market entry filled at once; its stop is left as an untagged Partial of its own size,
        // whose leg the gate recorded before the send (`rememberOwnAutoStopLeg`, stubbed with the gate)
        const trigger = at(priced(), rng.pick([-0.6, -0.2, -0.05, 0.4]));
        const amount = size();
        const restless = rng.chance(0.85);
        if (rng.chance(0.85)) {
          leg = { trigger, restless };
          (state.rememberOwnAutoStopLeg as (...a: unknown[]) => void)(
            ACCOUNT,
            venue,
            SYMBOL,
            sideName(side),
            trigger,
            getDefaultStore(),
            restless,
          );
        }
        const current = (store.positions[0]?.extra as { contractsNative?: number } | undefined)?.contractsNative ?? 0;
        store.positions = [position(current + amount)];
        store.orders = [
          ...store.orders,
          stopOrder(trigger, false, amount, bybitRows ? { extra: { stopScope: 'position' } } : {}),
        ];
        break;
      }
      case 'entryStatus':
        store.orders = store.orders.map((o) => (o.type === OrderType.Limit ? { ...o, status: entryStatus() } : o));
        break;
      case 'partFill':
      case 'fill':
      case 'cancelEntry': {
        const resting = store.orders.filter((o) => o.type === OrderType.Limit);
        if (resting.length === 0) break;
        const entry = rng.pick(resting);
        const filled = kind === 'partFill' ? Math.floor(entry.remaining / lot / 2) * lot : entry.remaining;
        if (kind !== 'cancelEntry') {
          const current = (store.positions[0]?.extra as { contractsNative?: number } | undefined)?.contractsNative ?? 0;
          store.positions = [position(current + filled)];
        }
        // the entry's stop outlives it here: a filled one's is the position's, a cancelled one's is left behind
        store.orders =
          kind === 'partFill'
            ? store.orders.map((o) =>
                o === entry ? { ...o, filled: o.filled + filled, remaining: o.remaining - filled } : o,
              )
            : store.orders
                .filter((o) => o !== entry)
                .map((o) => (o.parentId === entry.id ? { ...o, parentId: undefined, reduceOnly: true } : o));
        break;
      }
      case 'takeProfit': {
        // the trader's take profit sent from Tealstreet: on WOO and BloFin a whole one has the engine cancel the side's
        // whole stop and place both as a pair, untagged, under the ids it answers (TEAL-939)
        const before = store.orders;
        const whole = rng.chance(0.85);
        const amount = whole && rng.chance(0.8) ? 0 : size();
        const close = whole && amount > 0;
        const own = (state.ownStopBesideNewTakeProfit as (...a: unknown[]) => Order | undefined)(
          ACCOUNT,
          venue,
          before,
          SYMBOL,
          sideName(side),
          { amount, close },
        );
        const target = { ...stopOrder(at(scene.center, -3), false, amount), type: OrderType.TakeProfit };
        const slot = stops.filter((o) => o.amount === 0);
        const paired = PAIRED_VENUES.includes(venue) && whole && slot.length === 1 ? slot[0] : undefined;
        const pair = `s${++seq}`;
        const { clientOrderId: _clientOrderId, ...stop } = paired ?? target;
        store.orders = [
          ...before.filter((o) => o !== paired && o.type !== OrderType.TakeProfit),
          venue === 'blofin' ? { ...target, id: `${target.id}__take_profit` } : target,
          ...(paired
            ? [
                {
                  ...stop,
                  id: venue === 'blofin' ? `${target.id}__stop_loss` : pair,
                  // the trader took the slot at another price meanwhile
                  ...(rng.chance(0.15) ? { price: at(paired.price, rng.pick([-0.4, 0.4])) } : {}),
                } as Order,
              ]
            : []),
        ];
        const answered = rng.chance(0.85) ? (venue === 'blofin' ? [target.id] : [target.id, pair]) : undefined;
        if (own && answered) (state.noteOwnStopPlacedAgain as (...a: unknown[]) => void)(ACCOUNT, venue, own, answered);
        besideTakeProfit.push(own?.id ?? null);
        takeProfit = { before, amount, close, ...(answered ? { answered } : {}) };
        break;
      }
      case 'dropTakeProfit':
        store.orders = store.orders.filter((o) => o.type !== OrderType.TakeProfit);
        break;
      case 'occupy': {
        // the trader's whole stop or take profit rests at the venue; the list may show it later, or never
        if (filler || store.orders.some((o) => o.amount === 0 && o.status === OrderStatus.Open)) break;
        const isTakeProfit = rng.chance(0.5);
        const id = `t${++seq}__${isTakeProfit ? 'take_profit' : 'stop_loss'}`;
        const price = isTakeProfit ? at(scene.center, -5) : at(priced(), rng.pick([-0.3, 0.3, 1]));
        filler = stopOrder(price, false, 0, { id, ...(isTakeProfit ? { type: OrderType.TakeProfit } : {}) });
        break;
      }
      case 'show':
        if (filler && !store.orders.includes(filler)) store.orders = [...store.orders, filler];
        break;
      case 'hide':
        store.orders = store.orders.filter((o) => o !== filler);
        break;
      case 'free': {
        if (!filler) break;
        const gone = filler;
        filler = undefined;
        store.orders = store.orders.filter((o) => o !== gone);
        if (gone.type === OrderType.StopLoss && rng.chance(0.4))
          store.orders = [...store.orders, { ...gone, status: OrderStatus.Canceled, lastUpdate: Date.now() }];
        break;
      }
      case 'reopenUnseen': {
        // closed and reopened between two frames, never seen flat (TEAL-1063)
        const entryPrice = rng.chance(0.8) ? at(scene.center, rng.pick([-0.3, -0.1, 0.1, 0.3])) : scene.center;
        store.positions = store.positions.length > 0 ? [{ ...position(size()), entryPrice } as Position] : [];
        break;
      }
      case 'relist':
        ordersReadAt = Date.now();
        break;
      case 'balance':
        adjustedBalance = spec.adjustedBalance * rng.pick([0.2, 0.5, 0.9, 1, 1.1, 2]);
        break;
      case 'send':
        if (gathers && rng.chance(0.8))
          extraEntries = [...extraEntries.slice(rng.int(0, 2)), { ...genEntry(rng, scene), side: entrySide(side) }];
        else extraEntries = extraEntries.length > 0 && rng.chance(0.6) ? [] : [genEntry(rng, scene)];
        break;
      case 'incomplete':
        store.loaded = { ...store.loaded, positionsComplete: !store.loaded.positionsComplete };
        // a list that is not whole can miss the side's position, which is no proof that the side is flat
        if (store.loaded.positionsComplete) store.positions = missing ?? store.positions;
        missing = store.loaded.positionsComplete || rng.chance(0.3) ? undefined : store.positions;
        if (missing) store.positions = [];
        break;
      case 'resizeUp':
        changeResting(rng.pick([1.5, 2, 4]));
        break;
      case 'resizeDown':
        changeResting(rng.pick([0.25, 0.5, 0.75]));
        break;
      case 'moveEntry':
        changeResting(1, rng.pick([-1, -0.3, 0.2]));
        break;
      case 'cancelResting': {
        const entry = store.orders.find((o) => o.type === OrderType.Limit);
        store.orders = store.orders.filter((o) => o !== entry && o.id !== `${entry?.id}__stop_loss`);
        break;
      }
      case 'missing':
        // no row is left to write to: the web's passes wait on such a list, and this crate leaves that wait to its host
        unseen = store.orders;
        store.orders = [];
        store.positions = [];
        store.loaded = { ...store.loaded, ordersStale: true };
        break;
      case 'dropEntries':
        store.orders = store.orders.filter((o) => o.type !== OrderType.Limit && o.parentId === undefined);
        break;
      case 'grow': {
        const held = (store.positions[0]?.extra as { contractsNative?: number } | undefined)?.contractsNative ?? 0;
        store.positions = [position(held + size())];
        break;
      }
      case 'resize':
        store.positions = [position(size())];
        break;
      case 'flat':
        store.positions = rng.chance(0.5) ? [] : [{ ...position(0), contracts: 0, notional: 0 } as Position];
        if (oneSlot || rng.chance(0.6)) store.orders = [];
        filler = undefined;
        break;
      case 'closed':
        store.positions = [];
        break;
      case 'reopen':
        store.positions = [position(size())];
        break;
      default:
        break;
    }
  };
  const firstKind = oneSlot
    ? 'occupy'
    : kinds === KINDS || kinds === BOOK_KINDS || kinds === COINBASE_KINDS || late
      ? 'frame'
      : 'entry';
  // a list that keeps dropping and showing the trader's order, which rests all along
  const flickers = oneSlot && rng.chance(0.5);
  const drawKind = () => {
    if (!flickers || rng.chance(0.1)) return rng.pick(kinds);
    return filler && engine.store.orders.includes(filler) ? 'hide' : 'show';
  };
  const steps = oneSlot || late || resting ? rng.int(10, 24) : rng.int(4, 10);
  for (let i = 0; i < steps; i += 1) {
    // Coinbase starts closed at times: a leftover stop on a side never seen open is named, not cancelled
    const closed = i === 0 && kinds === COINBASE_KINDS && rng.chance(0.15);
    const kind = i > 0 ? drawKind() : closed ? 'closed' : firstKind;
    leg = undefined;
    entries = undefined;
    takeProfit = undefined;
    mutate(kind);
    events.push({
      at: Date.now() - T0,
      orders: engine.store.orders,
      positions: engine.store.positions,
      kind,
      ...(leg ? { leg } : {}),
      ...(entries ? { entries } : {}),
      ...(takeProfit ? { takeProfit } : {}),
      ...(ordersReadAt === undefined ? {} : { ordersReadAt }),
      ...(resting ? { stale: engine.store.loaded.ordersStale } : {}),
      ...(kinds === BOOK_KINDS || resting || gathers
        ? {
            balance: adjustedBalance,
            pending: extraEntries,
            incomplete: !engine.store.loaded.positionsComplete,
          }
        : {}),
    });
    (maintainer.scheduleAutoStopMaintenance as (account: string) => void)(ACCOUNT);
    await clock.tickAsync(rng.pick(STEPS));
  }
  await clock.tickAsync(40_000);
  const ownerNow = String(
    (owner.captureAccountOwner as (o: object) => { owner: unknown })({ allowAnonymous: true }).owner,
  );
  return {
    input: drawn({
      mode,
      owned,
      venue,
      side,
      echo,
      proves,
      spec: { ...spec, positions: [], orders: [] },
      market,
      owner: ownerNow,
      lifetime: String((owner.getAccountOwnerLifetime as () => unknown)()),
      events,
      end: Date.now() - T0,
      answers,
    }),
    output: drawn({
      sends: world.sends.map((s) => ({ ...s, at: s.at - T0 })),
      warnings: world.warnings.map((w) => ({ at: w.at - T0, message: decodeMessage(w.message) ?? w.message })),
      besideTakeProfit,
    }),
  };
};

// --- repeated buys on Hyperliquid, each with its own stop (TEAL-1205) ---------------------------------------------

/** Taps, in ms, on a venue whose lists lag, and which of its cancels and stops fail. */
interface Round {
  readonly name: string;
  readonly taps: readonly number[];
  readonly ordersLag: number;
  readonly positionsLag: number;
  readonly failCancel?: number;
  readonly failStop?: { readonly nth: number; readonly outcome: 'rejected' | 'unknown' };
}
const ROUND_1 = [0, 10_500, 12_500, 14_300, 16_100];
const ROUND_2 = [0, 9_350, 10_900, 12_400];
const LAGS = { ordersLag: 300, positionsLag: 500 };
/** The nine rounds NX's `autoStopRepeatedAdds.replay.test.ts` pins; two are taps of live rounds of 2026-12-23. */
const ROUNDS: readonly Round[] = [
  { name: 'round 1', taps: ROUND_1, ...LAGS },
  { name: 'round 2', taps: ROUND_2, ...LAGS },
  { name: 'four buys a second apart', taps: [0, 1_000, 2_000, 3_000], ...LAGS },
  { name: 'round 1, orders late', taps: ROUND_1, ordersLag: 1_500, positionsLag: 300 },
  { name: 'round 2, orders late', taps: ROUND_2, ordersLag: 1_500, positionsLag: 300 },
  { name: 'round 1, position late', taps: ROUND_1, ordersLag: 300, positionsLag: 1_500 },
  { name: 'round 2, position late', taps: ROUND_2, ordersLag: 300, positionsLag: 1_500 },
  { name: 'round 1, a cancel not sent', taps: ROUND_1, ...LAGS, failCancel: 2 },
  { name: 'round 2, a cancel not sent', taps: ROUND_2, ...LAGS, failCancel: 2 },
];
const drawRound = (rng: Rng): Round => {
  let at = 0;
  const lag = () => rng.pick([131, 317, 509, 1_523, 4_019]);
  return {
    name: 'drawn',
    taps: Array.from({ length: rng.int(2, 6) }, (_, i) =>
      i === 0 ? 0 : (at += rng.pick([310, 1_030, 2_170, 6_010, 16_070])),
    ),
    ordersLag: lag(),
    positionsLag: lag(),
    ...(rng.chance(0.3) ? { failCancel: rng.int(1, 3) } : {}),
    ...(rng.chance(0.3)
      ? { failStop: { nth: rng.int(1, 3), outcome: rng.pick(['rejected', 'unknown'] as const) } }
      : {}),
  };
};

/** A write takes effect after 0.5 s and is answered after 0.7 s; a stop is answered with no id. */
const EFFECT_MS = 500;
const ANSWER_MS = 700;
const FILL_EVENT_MS = 107;
/** Added to the lags, as odd as the fill event: frames and timers meet in one ms seldom, and need no order between them. */
const ODD_MS = { buy: 3, stop: 5, cancel: 9, positions: 11 };

/**
 * One round against a venue simulated as the web's replay does. The gate is not here, so each buy brings the stop the
 * core prices for it. Throws where the web itself leaves the side bare, or cancels before a current list shows the whole stop.
 */
const repeatedAddsCase = async (rng: Rng, index: number) => {
  const round = ROUNDS[index] ?? drawRound(rng);
  const pinned = index < ROUNDS.length;
  const side = pinned ? PositionSide.Long : rng.pick([PositionSide.Long, PositionSide.Short]);
  const [entryPrice, maxLoss, add] = [60_000, 100, 0.05];
  const market = {
    ...genScene(rng).market,
    precision: { amount: 0.00001, price: 1 },
    limits: { amount: { min: 0.00001, max: 1e7 }, leverage: { min: 1, max: 100 } },
    contractSize: 1,
    isInverse: false,
    isSpot: undefined,
    info: undefined,
    takerFee: 0,
  } as unknown as Market;
  const mode = { enabled: true, autoStopLoss: true, maxLoss: { kind: 'amount', value: maxLoss }, bufferBps: 0 };
  const spec = {
    ctx: { market, balanceInQuote: true, btcPrice: entryPrice },
    policy: resolveEnforcedRiskAccount(withEnforcedRiskDefaults(mode as never), ACCOUNT),
    adjustedBalance: 10_000,
    positionsLoaded: true,
    referencePrice: entryPrice,
    lotStep: market.precision.amount,
    farthestBrackets: {},
    reduceOnlyMarket: true,
    attachedStopOnResting: true,
    hooks: { nativeRemaining: {} },
  };
  const owned = { fresh: true };
  settle(mode, owned, T0);

  let seq = 0;
  /** The venue's side of it, and the buys no positions list counts yet. */
  let size = 0;
  let stops: Order[] = [];
  let pending: (ReturnType<typeof genEntry> & { readonly tap: number })[] = [];
  const landed = new Set<number>();
  const position = (contracts: number): Position =>
    ({
      id: `${SYMBOL}:${side}`,
      symbol: SYMBOL,
      side,
      entryPrice,
      contracts,
      notional: contracts * entryPrice,
      leverage: 10,
      positionMode: PositionMode.OneWay,
      unrealizedPnl: 0,
      realizedPnl: 0,
      liquidationPrice: null,
      lastUpdate: 0,
      extra: { contractsNative: contracts },
    }) as unknown as Position;
  const stopRow = (price: number, amount: number): Order => {
    const id = `s${++seq}`;
    return {
      id,
      clientOrderId: ownTag('hyperliquid', id),
      status: OrderStatus.Open,
      symbol: SYMBOL,
      type: OrderType.StopLoss,
      side: exitSide(side),
      price,
      amount,
      filled: 0,
      remaining: amount,
      reduceOnly: true,
      lastUpdate: 0,
    } as Order;
  };
  const engine = {
    name: 'hyperliquid',
    store: {
      orders: [] as Order[],
      positions: [] as Position[],
      marketsBySymbol: { [SYMBOL]: market },
      loaded: { positions: true, positionsComplete: true, orders: true },
    },
  };
  const entries = () => pending.map(({ tap: _tap, ...entry }) => entry);
  const book = () =>
    ({
      market,
      bookAsRead: buildBook({
        ...spec,
        ...(pending.length > 0 ? { extraEntries: entries() } : {}),
        positions: engine.store.positions,
        orders: engine.store.orders,
      } as never),
    }) as const;
  const events: object[] = [];
  const publish = (kind: string) => {
    if (kind === 'orders') engine.store.orders = [...stops];
    if (kind === 'positions') {
      engine.store.positions = size > 0 ? [position(size)] : [];
      pending = pending.filter(({ tap }) => !landed.has(tap));
    }
    const { orders, positions } = engine.store;
    events.push({ at: Date.now() - T0, kind, orders, positions, pending: entries() });
    (maintainer.scheduleAutoStopMaintenance as (account: string) => void)(ACCOUNT);
  };

  const broken: string[] = [];
  const whole = (o: Order) => o.amount === 0;
  const uncovered = () => (stops.some(whole) ? 0 : size - stops.reduce((sum, o) => sum + o.amount, 0));
  const effect = (run: () => void, odd: number) =>
    setTimeout(() => {
      run();
      if (uncovered() > 1e-9) broken.push(`bare at ${Date.now() - T0}`);
      setTimeout(() => publish('orders'), round.ordersLag + odd);
    }, EFFECT_MS);
  const answers: Answer[] = [];
  const sent = { place: 0, cancel: 0, amend: 0 };
  world.answer = (kind) => {
    const { ids, price = 0, amount = 0 } = world.sends[world.sends.length - 1];
    const nth = ++sent[kind];
    let answer: Answer = { ids: [], delay: ANSWER_MS };
    if (kind === 'cancel') {
      const left = (rows: readonly Order[]) => rows.some((o) => whole(o) && !ids.includes(o.id));
      if (!left(stops) || !left(engine.store.orders)) broken.push(`unsafe cancel at ${Date.now() - T0}`);
      if (nth === round.failCancel) answer = { error: 'the order was not sent', outcome: 'notSent', delay: 5_000 };
      else effect(() => (stops = stops.filter((o) => !ids.includes(o.id))), ODD_MS.cancel);
    } else if (kind === 'place') {
      if (nth === round.failStop?.nth)
        answer = { error: 'Order has invalid price.', outcome: round.failStop.outcome, delay: EFFECT_MS };
      // a stop the size of the position is listed as a whole-position one
      else effect(() => stops.push(stopRow(price, Math.abs(amount - size) < 1e-9 ? 0 : amount)), ODD_MS.stop);
    } else broken.push('Hyperliquid stops are never amended');
    answers.push(answer);
    return answer;
  };
  const opening = () => pending.map((o) => ({ symbol: SYMBOL, side: o.side }));
  Object.assign(world, { engine, book, opening, current: true, sends: [], warnings: [], infos: [] });

  for (const [tap, at] of round.taps.entries())
    setTimeout(() => {
      const entry = { side: entrySide(side), price: entryPrice, nativeSize: add, marketFilled: true, tap };
      pending = [...pending, entry];
      const result = autoStopPrice(book().bookAsRead, side);
      if (result.kind !== 'price') throw new Error(`no stop for buy ${tap}: ${JSON.stringify(result)}`);
      const stop = result.price;
      pending = pending.map((o) => (o.tap === tap ? { ...o, stop } : o));
      publish('tap');
      effect(() => {
        size = Number((size + add).toFixed(8));
        stops.push(stopRow(stop, add));
        landed.add(tap);
        setTimeout(() => {
          pending = pending.map((o) => (o.tap === tap ? { ...o, filled: true as const } : o));
          publish('fill');
        }, FILL_EVENT_MS);
        setTimeout(() => publish('positions'), round.positionsLag + ODD_MS.positions);
      }, ODD_MS.buy);
    }, at);
  await clock.tickAsync(round.taps[round.taps.length - 1] + 90_000);

  const rests = stops.map((o) => `${o.amount} at ${o.price}`).join(', ');
  const loss = stops.length === 1 && whole(stops[0]) ? size * Math.abs(entryPrice - stops[0].price) : NaN;
  if (!(loss <= maxLoss && loss > maxLoss * 0.99)) broken.push(`ended on ${rests}`);
  if (broken.length > 0) throw new Error(`${round.name}, ${JSON.stringify(round)}: ${broken.join('; ')}`);
  return {
    input: drawn({
      round,
      mode,
      owned,
      venue: 'hyperliquid',
      side,
      echo: false,
      proves: false,
      spec: { ...spec, positions: [], orders: [] },
      market,
      owner: String((owner.captureAccountOwner as (o: object) => { owner: unknown })({ allowAnonymous: true }).owner),
      lifetime: String((owner.getAccountOwnerLifetime as () => unknown)()),
      events,
      end: Date.now() - T0,
      answers,
    }),
    output: drawn({
      sends: world.sends.map((s) => ({ ...s, at: s.at - T0 })),
      warnings: world.warnings.map((w) => ({ at: w.at - T0, message: decodeMessage(w.message) ?? w.message })),
      besideTakeProfit: [],
    }),
  };
};

// --- a closed trade's frozen max loss (TEAL-1071) ---------------------------------------------------------------

const CLOSED_TRADE_KINDS = [
  'frame',
  'table',
  'table',
  'open',
  'close',
  'close',
  'zeroRow',
  'unreadableRow',
  'entry',
  'besideEntry',
  'dropOrders',
  'balance',
  'balance',
  'privateSocket',
  'complete',
  'complete',
  'positionsLoaded',
  'rebuild',
];
/**
 * Only where the follower runs alone. A web pass polls through an out-of-date order list, a wait this crate leaves to
 * its host, and on an unread balance `noteAutoStopTrade` still drops an open record there, which the crate never does.
 */
const FOLLOWER_ONLY_KINDS = ['balanceLoaded', 'balanceLoaded', 'ordersStale', 'ordersStale'];
/**
 * The rules scripted, from a record of twice the max loss set now. The next trade is placed before anything proved the
 * last one closed: its stop stays, through an unread list and a new engine too. And the first complete list this page
 * asked for ends the record at once, where one it did not ask for says nothing until another lands 2 s on. And a next
 * trade with no stop gets its first one at the smaller max loss, also when a stop of its own is cancelled. An add's own
 * stop beside it is neither its first stop nor one it is held to, where the venue names no entry for it either (TEAL-1076).
 * While the balance is unread, a percentage's first stop goes at the record's max loss alone.
 */
const SCRIPTS = {
  nextTrade: [
    'frame',
    'openNear',
    'frame',
    'positionsLoaded',
    'positionsLoaded',
    'rebuild',
    'positionsLoaded',
    'table',
    'frame',
  ],
  firstList: ['frame', 'positionsLoaded', 'frame', 'frame', 'table', 'openNear', 'frame'],
  firstStop: ['frame', 'openBare', 'frame', 'table', 'openNear', 'openBare', 'frame'],
  entryStop: ['frame', 'besideEntry', 'frame', 'table', 'besideEntry', 'frame', 'frame'],
  unreadBalance: ['frame', 'balanceLoaded', 'openBare', 'frame', 'table', 'balanceLoaded', 'frame'],
};
/** These list a resting entry's stop with no `parentId`. */
const UNNAMED_STOP_VENUES = ['kucoin', 'hyperliquid'];
/**
 * A coin's balance goes missing, comes back or is dollars again, the price moves until no stop fits, and the side's own
 * stop goes: the next is no farther than the last price written (TEAL-1162).
 */
const SAVED_MAX_LOSS_KINDS = [
  'frame',
  'balance',
  'balance',
  'coinRow',
  'coinRow',
  'price',
  'price',
  'price',
  'openNear',
  'openBare',
  'openBare',
  'addEntry',
];
const CLOSED_TRADE_STEPS = [300, 1_000, 1_900, 2_100, 5_000, 15_500, 31_000, 61_000, 310_000];

/**
 * The follower on every frame and the maintainer's passes together, from a record another session synced or a trade
 * seen open here: on lists never proven complete, across balance moves, and with `readPositions` answering late, flat,
 * open, unlisted or not at all. Compared: each write, each question to the exchange, and the frozen record throughout.
 */
const closedTradeCase = async (rng: Rng, saved = false) => {
  const scene = genScene(rng);
  const coinMargined = { base: 'BTC', quote: 'USD', isInverse: true, info: undefined };
  const market = { ...scene.market, isSpot: undefined, takerFee: 0.0005, ...(saved ? coinMargined : {}) } as Market;
  const side = rng.pick([PositionSide.Long, PositionSide.Short]);
  const script = !saved && rng.chance(0.5)
    ? rng.pick(['nextTrade', 'firstList', 'firstStop', 'entryStop', 'entryStop', 'unreadBalance'] as const)
    : undefined;
  const venue = rng.pick(
    script === 'entryStop' ? UNNAMED_STOP_VENUES : ['bybit', 'mexc', 'kraken', 'kucoin', 'hyperliquid'],
  );
  const mode = { ...genMode(rng), enabled: true, autoStopLoss: true, accountOverrides: undefined };
  const tick = market.precision.price;
  const at = (pct: number) =>
    Math.max(tick, Math.round((scene.center * (1 + (lossSign(side) * pct) / 100)) / tick) * tick);
  const contractSize = market.contractSize ?? 1;
  const base = rng.pick([1_000, 10_000, 50_000]) * (market.isInverse ? 1 / scene.center : 1);
  const spec = {
    ctx: { market, balanceInQuote: !market.isInverse && !market.info?.isQuanto, btcPrice: 60_000 },
    policy: resolveEnforcedRiskAccount(withEnforcedRiskDefaults(mode), ACCOUNT),
    adjustedBalance: base,
    positionsLoaded: true,
    referencePrice: scene.center,
    lotStep: market.precision.amount,
    farthestBrackets: {},
    reduceOnlyMarket: false,
    attachedStopOnResting: true,
    hooks: { nativeRemaining: {} },
  };
  const size = () => rng.int(1, 40) * market.precision.amount;
  const row = (size: number, fields: object = {}) =>
    ({
      id: `${SYMBOL}:${side}`,
      symbol: SYMBOL,
      side,
      entryPrice: scene.center,
      contracts: market.isInverse ? (size * contractSize) / scene.center : size * contractSize,
      notional: market.isInverse ? size * contractSize : size * contractSize * scene.center,
      leverage: 10,
      positionMode: PositionMode.OneWay,
      unrealizedPnl: 0,
      realizedPnl: 0,
      liquidationPrice: null,
      lastUpdate: 0,
      extra: { contractsNative: size },
      ...fields,
    }) as unknown as Position;
  let seq = 0;
  const order = (fields: Partial<Order>): Order => {
    const id = `o${++seq}`;
    return {
      id,
      status: OrderStatus.Open,
      symbol: SYMBOL,
      type: OrderType.StopLoss,
      side: exitSide(side),
      price: at(2),
      amount: 0,
      filled: 0,
      remaining: 0,
      reduceOnly: true,
      lastUpdate: 0,
      clientOrderId: ownTag(venue, id),
      ...fields,
    } as Order;
  };
  const maxLoss = mode.maxLoss as { kind: string; value: number };
  const now = maxLoss.kind === 'amount' ? maxLoss.value : (base * maxLoss.value) / 100;
  const synced = saved || script !== undefined || rng.chance(0.75);
  const passes = saved || script !== undefined || rng.chance(0.6);
  const kinds = saved
    ? SAVED_MAX_LOSS_KINDS
    : passes
      ? CLOSED_TRADE_KINDS
      : [...CLOSED_TRADE_KINDS, ...FOLLOWER_ONLY_KINDS];
  const frozen = synced
    ? {
        [ACCOUNT]: {
          [SYMBOL]: {
            [sideName(side)]: {
              value: now * (script && script !== 'firstStop' ? 2 : rng.pick([0.5, 1, 2])),
              from: mode.maxLoss,
            },
          },
        },
      }
    : {};
  if (saved) {
    const coins = rng.pick([1e-9, base / 1_000, base / 100, base / 20]);
    const record = (frozen as any)[ACCOUNT][SYMBOL][sideName(side)];
    record.value = rng.chance(0.5) ? coins : coins * scene.center;
    const currency = rng.pick([undefined, undefined, undefined, 'BTC', 'USD', 'USDT']);
    if (currency) record.currency = currency;
  }
  settle(mode, undefined, T0, frozen);
  const loaded = {
    positions: script === 'firstList' ? false : saved || script !== undefined || rng.chance(0.8),
    positionsComplete: script === 'firstList' || (script === undefined && rng.chance(0.4)),
    orders: true,
    ordersStale: false,
    balance: true,
  };
  let balance = base;
  /** The coin's own balance row, no row for it beside another's, or no currency listed: the total in dollars. */
  let coin = saved ? rng.pick(['row', 'missing', 'total']) : undefined;
  let reference = scene.center;
  const adjusted = () => (coin === 'missing' ? NaN : coin === 'total' ? balance * scene.center : balance);
  const ctx = () => (coin === undefined ? spec.ctx : { ...spec.ctx, balanceInQuote: coin !== 'row' });
  const answers: { ids?: string[] }[] = [];
  let table = 0;
  let live = true;
  const asks: number[] = [];
  const reads: { answer: string; delay: number }[] = [];
  const canRead = rng.chance(0.8);
  let engine = {
    name: venue,
    store: { orders: [] as Order[], positions: [] as Position[], marketsBySymbol: { [SYMBOL]: market } },
    callMethodInWorker: (method: string) => {
      const read = {
        answer: canRead && method === 'readPositions' ? rng.pick(['flat', 'open', 'unlisted', 'failed']) : 'failed',
        // never on the same tick as a step
        delay: rng.pick([1, 707, 4_007, 20_007]),
      };
      asks.push(Date.now() - T0);
      reads.push(read);
      const open = read.answer === 'open' ? [{ symbol: SYMBOL, side: sideName(side), contracts: 1 }] : [];
      return new Promise((resolve, reject) => {
        setTimeout(() => {
          if (read.answer === 'failed') reject(new Error('no such read'));
          else resolve({ skipped: read.answer === 'unlisted' ? [SYMBOL] : [], open });
        }, read.delay);
      });
    },
  };
  const slice = (total: number) => ({ total, free: total, used: 0, upnl: 0 });
  const listed = () => {
    const total = balance * scene.center;
    const currencies =
      coin === 'row' ? { BTC: slice(balance) } : coin === 'missing' ? { USDT: slice(total) } : undefined;
    return { ...slice(total), ...(currencies ? { currencies } : {}) };
  };
  const publish = () =>
    Object.assign(engine.store, {
      loaded: { ...loaded },
      // the web takes a loaded flag with no balance as not read (NX #12353)
      balance: saved ? listed() : slice(balance),
      observationIds: { orders: 0, positions: table },
      socketHealth: { privateInitialized: true, privateHealthy: live },
    });
  world.engine = engine;
  world.book = () => ({
    market,
    // as the live reader: the wait for a balance asks whether a max loss is frozen
    bookAsRead: (state.withFrozenMaxLoss as (book: unknown, account: string, symbol: string) => unknown)(
      buildBook({
        ...spec,
        ctx: ctx(),
        referencePrice: reference,
        adjustedBalance: adjusted(),
        positionsLoaded: loaded.positions,
        positions: engine.store.positions,
        orders: engine.store.orders,
      } as never),
      ACCOUNT,
      SYMBOL,
    ),
  });
  world.current = true;
  world.sends = [];
  world.warnings = [];
  world.infos = [];
  world.answer = (kind: Send['kind']) => {
    const sent = world.sends[world.sends.length - 1];
    const { store } = engine;
    if (kind === 'amend')
      store.orders = store.orders.map((o) =>
        o.id === sent.ids[0] ? ({ ...o, ...(sent.price !== undefined ? { price: sent.price } : {}) } as Order) : o,
      );
    if (kind === 'cancel') store.orders = store.orders.filter((o) => !sent.ids.includes(o.id));
    if (!saved) return { ids: [] };
    // the stop shows at once, so a side with one is never without
    const ids = kind === 'place' ? [`p${++seq}`] : [];
    answers.push({ ids });
    for (const id of ids)
      store.orders = [
        ...store.orders,
        order({
          id: (state.stopRowId as (...a: unknown[]) => string)(venue, id),
          price: sent.price,
          amount: sent.amount,
          remaining: sent.amount,
          clientOrderId: ownTag(venue, id),
        }),
      ];
    return { ids };
  };
  // the records held now are ones every list of this engine is newer than
  let askedAt = -1;
  const askFor = () => {
    (closedTrade.noteListAskedFor as (account: string, engine: unknown) => void)(ACCOUNT, engine);
    askedAt = Date.now() - T0 + 0.5;
  };
  const setRows = (positions: Position[]) => {
    engine.store.positions = positions;
    table += 1;
  };
  /** An own entry and its stop, as the venue lists it: Hyperliquid's id names nothing. */
  const restingEntry = (): Order[] => {
    const amount = size();
    const fields = { type: OrderType.Limit, side: entrySide(side), price: at(0.5), reduceOnly: false };
    const entry = order({ ...fields, amount, remaining: amount });
    const stop = { price: at(rng.pick([0.3, 1, 3, 6])), amount, remaining: amount };
    const id = `${entry.id}__stop_loss`;
    if (!UNNAMED_STOP_VENUES.includes(venue))
      return [entry, order({ id, parentId: entry.id, clientOrderId: undefined, reduceOnly: false, ...stop })];
    return [entry, order({ ...(venue === 'kucoin' ? { id } : {}), clientOrderId: entry.clientOrderId, ...stop })];
  };
  const mutate = (kind: string) => {
    switch (kind) {
      case 'table':
        table += 1;
        break;
      case 'openNear':
        setRows([row(size())]);
        engine.store.orders = [order({ price: at(0.5) })];
        break;
      case 'openBare':
        setRows([row(size())]);
        engine.store.orders = [];
        break;
      case 'open':
        setRows([row(size())]);
        if (rng.chance(0.7)) engine.store.orders = [order({ price: at(rng.pick([0.5, 2, 5])) })];
        break;
      case 'close':
        setRows([]);
        if (rng.chance(0.6)) engine.store.orders = [];
        break;
      case 'zeroRow':
        setRows([row(0, { contracts: 0, notional: 0 })]);
        break;
      case 'unreadableRow':
        setRows([row(0, { contracts: 0, notional: 5 })]);
        break;
      case 'entry':
        engine.store.orders = restingEntry();
        break;
      case 'besideEntry':
        setRows([row(size())]);
        engine.store.orders = [
          ...restingEntry(),
          ...(rng.chance(0.5) ? [order({ price: at(rng.pick([0.5, 2])) })] : []),
        ];
        break;
      case 'dropOrders':
        engine.store.orders = [];
        break;
      case 'balance':
        balance = base * rng.pick(saved ? [1e-6, 0.01, 0.5, 1, 2] : [0.5, 1, 2]);
        break;
      case 'coinRow':
        coin = rng.pick(['row', 'missing', 'total']);
        break;
      case 'price':
        reference = Math.max(tick, Math.round((scene.center * (1 + rng.range(-0.03, 0.03))) / tick) * tick);
        break;
      case 'addEntry':
        engine.store.orders = [...engine.store.orders, ...restingEntry()];
        break;
      case 'complete':
        loaded.positionsComplete = !loaded.positionsComplete;
        break;
      case 'positionsLoaded':
        loaded.positions = !loaded.positions;
        break;
      case 'balanceLoaded':
        loaded.balance = !loaded.balance;
        break;
      case 'ordersStale':
        loaded.ordersStale = !loaded.ordersStale;
        break;
      case 'privateSocket':
        live = !live;
        break;
      case 'rebuild':
        engine = { ...engine, store: { ...engine.store } };
        world.engine = engine;
        loaded.positions = false;
        askFor();
        break;
      default:
        break;
    }
  };
  const schedule = () => {
    if (passes) (maintainer.scheduleAutoStopMaintenance as (account: string) => void)(ACCOUNT);
  };
  // the maintainer's own `followClosed`, which only a frame reaches: that hook also elects a tab
  const follow = () => {
    const followed = closedTrade.followClosedTrades as (a: string, e: unknown, onAnswer: () => void) => boolean;
    if (followed(ACCOUNT, engine, follow)) schedule();
  };
  const held: { at: number; frozen: unknown }[] = [];
  const note = () => {
    const settings = getDefaultStore().get(settingsAtom as never) as { trade: { enforcedRiskAutoStopFrozen: unknown } };
    held.push({ at: Date.now() - T0, frozen: settings.trade.enforcedRiskAutoStopFrozen });
  };
  const events: object[] = [];
  let previous = '';
  if (synced && rng.chance(0.6)) askFor();
  const steps = script ? SCRIPTS[script].length : rng.int(4, 12);
  for (let i = 0; i < steps; i += 1) {
    const first = saved ? 'open' : synced ? rng.pick(['frame', 'entry']) : 'open';
    // the follower sees a trade that opened before it can close, and a new engine reads its list
    const next = previous === 'open' ? 'frame' : previous === 'rebuild' ? 'positionsLoaded' : rng.pick(kinds);
    const kind = script ? SCRIPTS[script][i] : i === 0 ? first : next;
    previous = kind;
    mutate(kind);
    publish();
    const { orders, positions } = engine.store;
    events.push({ at: Date.now() - T0, kind, orders, positions, store: { loaded: { ...loaded }, balance: adjusted(), askedAt, table, live, ...(saved ? { ctx: ctx(), reference } : {}) } });
    follow();
    schedule();
    await clock.tickAsync(rng.pick(CLOSED_TRADE_STEPS));
    note();
  }
  return {
    input: drawn({
      mode,
      frozen,
      passes,
      venue,
      side,
      echo: true,
      spec: { ...spec, positions: [], orders: [] },
      market,
      owner: String((owner.captureAccountOwner as (o: object) => { owner: unknown })({ allowAnonymous: true }).owner),
      lifetime: String((owner.getAccountOwnerLifetime as () => unknown)()),
      events,
      reads,
      notes: held.map((note) => note.at),
      end: Date.now() - T0,
      answers,
    }),
    output: drawn({ sends: world.sends.map((s) => ({ ...s, at: s.at - T0 })), asks, held }),
  };
};

// --- main ------------------------------------------------------------------------------------------------------

const main = async () => {
  Object.defineProperty(globalThis.navigator, 'locks', { value: undefined, configurable: true });
  (i18nController as unknown as { getInstance: () => unknown }).getInstance = () => recorder;
  const load = (name: string) => import(join(ORDER_DIR, `${name}.ts`)) as Promise<Web>;
  [state, gate, opening, exclusion, record, maintainer, closedTrade, owner, marketEntry, planned] = await Promise.all(
    [
      'enforcedRiskAutoStopState',
      'enforcedRiskGate',
      'enforcedRiskOpening',
      'enforcedRiskAutoStopExclusion',
      'autoStopOwnedRecord',
      'enforcedRiskAutoStop',
      'autoStopClosedTrade',
      'ownerBinding',
      'marketEntryStopSupport',
      'enforcedRiskPlannedStops',
    ].map(load),
  );
  settingsAtom = ((await import(join(NX, 'apps/web/src/atoms/settings.atoms.ts'))) as { appSettingsAtom: unknown })
    .appSettingsAtom;
  diagnosticLogAtom = ((await import(join(NX, 'apps/web/src/atoms/dev.atoms.ts'))) as { diagnosticLogAtom: unknown })
    .diagnosticLogAtom;
  const { exchangeAccountController } = (await import(
    join(NX, 'apps/web/src/controllers/exchangeController/exchangeAccountController.ts')
  )) as { exchangeAccountController: { getStore: (account: string) => unknown } };
  exchangeAccountController.getStore = (account) => accountStores.current[account];
  world.placementAmountOf = gate.placementAmountOf as unknown as typeof world.placementAmountOf;
  createStore = createJotaiStore as unknown as typeof createStore;
  for (const [family, { cases, sample, run }] of Object.entries(FAMILIES)) {
    if (only && !only.includes(family)) continue;
    const count = Math.max(1, Math.round(cases * scale));
    const first = sample ? Math.max(1, runs || Math.round(sample.first * scale)) : count;
    for (let i = shard; i < count; i += shards) {
      if (i >= first && !sample?.keep.includes(i)) continue;
      const rng = rngOf(hash(`${seed}:${family}:${i}`));
      let line: string;
      try {
        const { input, output } = await run(rng, i);
        line = `{"family":${JSON.stringify(family)},"id":${i},"input":${encode(input)},"output":${encode(output ?? null)}}`;
      } catch (error) {
        line = `{"family":${JSON.stringify(family)},"id":${i},"input":null,"output":{"$error":${JSON.stringify(String(error))}}}`;
      }
      write(line);
    }
  }
  process.exit(0);
};

void main().catch((error: unknown) => {
  process.stderr.write(`${String((error as Error).stack ?? error)}\n`);
  process.exit(1);
});
