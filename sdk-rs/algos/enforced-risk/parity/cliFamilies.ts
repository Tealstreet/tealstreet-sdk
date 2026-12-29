import type { ExchangeLike } from '../../../../packages/cli-core/src/types';
import type { CliAlgoStartInput } from './cli/gate';
import type { CliEnforcedRiskSettingsRead } from './cli/host';
import type { Market, Order, PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskReservations,
  ReservationLeg,
} from '../../../../packages/script-api-core/src/order/enforcedRiskReservations';
import type { EnforcedRiskPlannedStops } from '../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import type { Family } from './families';
import type { Rng } from './generate';

import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { NO_RESERVATIONS, reserveSend } from '../../../../packages/script-api-core/src/order/enforcedRiskReservations';
import { withEnforcedRiskDefaults } from '../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import { EnforcedRiskRefusalError, gateCliAlgoStart, gateCliOrder, resetCliEnforcedRiskLedgers } from './cli/gate';
import { setCliEnforcedRiskHost } from './cli/host';
import { cliLedgerOf, noteSentBracket, sentBracketsOf, writeCliLedger } from './cli/ledger';
import { genBook, genPolicy } from './generate';

/**
 * The CLI gate as it shipped in TS (`parity/cli/`, cli-core's `gate.ts` before TEAL-751), over a fake CLI exchange
 * built as its `gate.test.ts` built it: a store the Rust engine's frames can produce, the chases and TWAPs its
 * managers run, and the host's settings read. `gateCliAlgoStart` cases start from a fresh ledger; `gateCliOrder`
 * cases from the account's ledger and sent brackets as the case draws them, and print both as the gate left them.
 */

const ACCOUNT = 'main';
const OTHER = 'OTHER';
/** Venues whose fill events count, so a send is never stuck uncountable. */
const COUNTED_VENUES = ['binance', 'bybit', 'okx', 'hyperliquid'];
const VENUES = ['binance', 'bybit', 'bybitinverse', 'okx', 'mexc', 'hyperliquid', 'phemex', 'bitget', 'blofin'];
/** Venues whose engine refuses an entry carrying a stop: every one, a market one, or one past its largest order. */
const STOP_REFUSING_VENUES = ['cryptocom', 'coinbase', 'kraken', 'apexomni'];

interface ChaseSpec {
  readonly id: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly reduceOnly: boolean;
  readonly twapId?: string;
  readonly isStopped: boolean;
  readonly remainingSize: number;
}

interface TwapSpec {
  readonly id: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly reduceOnly: boolean;
  readonly status: 'idle' | 'running' | 'paused' | 'completed';
  readonly ordersSizes: number[];
  readonly inFlight?: { readonly size: number };
}

interface StoreSpec {
  readonly markets: ListedMarket[];
  readonly tickers: { symbol: string; last: number; bid: number; ask: number }[];
  readonly positions: Position[];
  readonly orders: Order[];
  readonly balance?: Record<string, unknown>;
  readonly loaded: {
    readonly positions: boolean;
    readonly positionsComplete: boolean;
    readonly positionsStale: boolean;
  };
  /** The account's reported mode; the algo family leaves it out (its answer shows no leg). */
  readonly options?: { readonly isHedged: boolean };
}

/** A market with the smallest order its venue's engine states, in order units. */
type ListedMarket = Market & { readonly orderMinimum: number };

interface AlgoStartCase {
  readonly exchange: { readonly name: string; readonly store: StoreSpec; readonly freshPositionsRead: boolean };
  readonly chases: ChaseSpec[];
  readonly twaps: TwapSpec[];
  readonly host: { readonly settings: CliEnforcedRiskSettingsRead; readonly account?: string } | null;
  readonly input: CliAlgoStartInput;
  readonly at: number;
}

const sideOf = (rng: Rng) => (rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell);

const genSettings = (rng: Rng, symbol: string, center: number, kept: boolean): CliEnforcedRiskSettingsRead => {
  if (!kept && rng.chance(0.03)) return { status: 'off' };
  let policy = genPolicy(rng);
  while (policy.kind !== 'enforced') policy = genPolicy(rng);
  const override = kept
    ? 'none'
    : rng.pick(['none', 'none', 'none', 'none', 'none', 'exempt', 'governed', 'governed'] as const);
  let governed = genPolicy(rng);
  while (governed.kind !== 'enforced') governed = genPolicy(rng);
  // the host hands the gate its stored setting as `withEnforcedRiskDefaults` reads it
  const settings = withEnforcedRiskDefaults({
    enabled: kept || !rng.chance(0.03),
    maxLoss: kept
      ? { kind: 'percentOfAdjustedBalance', value: rng.pick([5, 10, 25]) }
      : rng.chance(0.5)
        ? rng.pick([
            { kind: 'amount', value: rng.pick([500, 2_000, 10_000]) },
            { kind: 'percentOfAdjustedBalance', value: rng.pick([2, 5, 10]) },
          ])
        : policy.maxLoss,
    bufferBps: policy.bufferBps,
    accountOverrides: {
      ...(override === 'exempt' ? { [ACCOUNT]: { exempt: true } } : {}),
      ...(override === 'governed' ? { [ACCOUNT]: { maxLoss: governed.maxLoss } } : {}),
      ...(rng.chance(0.2) ? { other: { exempt: true } } : {}),
    },
  });
  const stop = (sign: number) => center * (1 + (sign * rng.range(0.3, 6)) / 100);
  const sides = {
    ...(rng.chance(0.5) ? { long: stop(-1) } : {}),
    ...(rng.chance(0.5) ? { short: stop(1) } : {}),
  };
  const plannedStops: EnforcedRiskPlannedStops = rng.chance(0.6) ? { [ACCOUNT]: { [symbol]: sides } } : {};
  return { status: 'known', settings, plannedStops };
};

const genStore = (rng: Rng, kept: boolean) => {
  let spec = genBook(rng);
  // a kept trade holds a position its stops cover, on a tick fine enough for a stop to rest off the market
  const unkept = () =>
    spec.positions.length === 0 || spec.ctx.market.precision.price * 100 > (spec.referencePrice ?? 100);
  for (let tries = 0; kept && unkept() && tries < 20; tries += 1) spec = genBook(rng);
  const { info: _quanto, ...listed } = spec.ctx.market;
  const lot = listed.precision.amount;
  const center = spec.referencePrice ?? 100;
  // the Rust engine lists no quanto market, so a quanto scene is listed without its `info`
  const market = {
    ...listed,
    limits: {
      ...listed.limits,
      amount: { ...listed.limits.amount, max: rng.pick([1e7, lot * 10, lot * 40]) },
    },
    // what the venue publishes, beside what its engine says an order must be (in contracts on OKX, BloFin and MEXC)
    orderMinimum: rng.pick([lot, lot, lot * 5, lot * 40, 0]),
    ...(rng.chance(0.03) ? { option: { strike: center } } : {}),
  } as ListedMarket;
  const orders = spec.orders.map((order) => {
    const conditional = order.type !== OrderType.Limit && order.type !== OrderType.Market;
    const extra = {
      ...(rng.chance(0.15) ? { remainingNative: rng.chance(0.3) ? 0 : order.remaining + lot } : {}),
      ...(conditional && rng.chance(0.3) ? { conditionalOrderPrice: order.price * rng.range(0.98, 1.02) } : {}),
      ...(rng.chance(0.15) ? { stopScope: rng.pick(['position', 'standalone']) } : {}),
    };
    return {
      ...order,
      ...(rng.chance(0.15) ? { clientOrderId: `c-${order.id}` } : {}),
      ...(Object.keys(extra).length > 0 ? { extra } : {}),
    } as Order;
  });
  // a well-kept trade: each position carries a whole stop, so an algo beside it can fit
  const tick = market.precision.price;
  if (kept || rng.chance(0.3))
    for (const position of spec.positions) {
      const sign = position.side === PositionSide.Long ? -1 : 1;
      const from = sign < 0 ? Math.min(position.entryPrice, center) : Math.max(position.entryPrice, center);
      orders.push({
        id: `keep-${position.side}`,
        status: OrderStatus.Open,
        symbol: market.symbol,
        type: OrderType.StopLoss,
        side: position.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
        // beyond the entry and the market both, so it rests rather than firing at once
        price: Math.round((from * (1 + (sign * rng.range(0.3, 3)) / 100)) / tick) * tick,
        amount: 0,
        filled: 0,
        remaining: 0,
        reduceOnly: true,
        lastUpdate: 0,
      } as Order);
    }
  const positions = spec.positions.map((position) =>
    rng.chance(0.04) ? ({ ...position, notional: null } as unknown as Position) : position,
  );
  // another trade's rows, which the book must leave out
  if (positions.length > 0 && rng.chance(0.2))
    positions.unshift({ ...positions[0], id: `${OTHER}:long`, symbol: OTHER } as Position);
  if (rng.chance(0.2) && orders.length > 0) orders.push({ ...orders[0], id: 'other-row', symbol: OTHER });
  const touch = (sign: number) => (rng.chance(0.05) ? 0 : center * (1 + (sign * rng.range(0, 0.2)) / 100));
  const tickers =
    !kept && spec.referencePrice === undefined && rng.chance(0.5)
      ? []
      : [{ symbol: market.symbol, last: spec.referencePrice ?? (kept ? center : 0), bid: touch(-1), ask: touch(1) }];
  const margin = market.isInverse ? market.base : market.quote;
  // a kept account is sized to its position, in the margin currency, so its max loss can fit an add
  const held = spec.positions.reduce((sum, p) => sum + (market.isInverse ? p.contracts : (p.notional ?? 0)), 0);
  const total = kept
    ? held * rng.pick([2, 5, 20])
    : Number.isFinite(spec.adjustedBalance)
      ? spec.adjustedBalance
      : rng.pick([0, 1_000]);
  const slice = { total: total * rng.range(0.5, 1.5), free: total, used: 0, upnl: rng.pick([0, 0, -total / 20, NaN]) };
  const balance =
    !kept && rng.chance(0.03)
      ? undefined
      : {
          total,
          free: total,
          used: 0,
          upnl: rng.pick([0, 0, total / 50]),
          // without its coin's own row an inverse balance reads as the USD aggregate (`cliBalanceInQuote`)
          ...(kept && market.isInverse ? { currencies: { [margin]: { total, free: total, used: 0, upnl: 0 } } } : {}),
          ...(!kept && rng.chance(0.3) ? { currencies: { [rng.chance(0.8) ? margin : 'USDT']: slice } } : {}),
          ...(rng.chance(0.15)
            ? { info: rng.pick([{ accountType: 'UNIFIED' }, { accountType: 'contract' }, { coinMargined: true }]) }
            : {}),
        };
  const store: StoreSpec = {
    markets: [market],
    tickers,
    positions,
    orders,
    ...(balance ? { balance } : {}),
    loaded: {
      positions: kept || !rng.chance(0.05),
      positionsComplete: rng.chance(0.8),
      positionsStale: rng.chance(0.15),
    },
  };
  return { store, market, center, lot };
};

const genChases = (rng: Rng, symbol: string, lot: number): ChaseSpec[] =>
  Array.from({ length: rng.chance(0.3) ? rng.int(1, 2) : 0 }, (_, i) => ({
    id: `chase${i}`,
    symbol: rng.chance(0.85) ? symbol : OTHER,
    side: sideOf(rng),
    reduceOnly: rng.chance(0.15),
    ...(rng.chance(0.15) ? { twapId: 'twap-parent' } : {}),
    isStopped: rng.chance(0.1),
    remainingSize: rng.chance(0.1) ? 0 : rng.int(1, 30) * lot,
  }));

const genTwaps = (rng: Rng, symbol: string, lot: number): TwapSpec[] =>
  Array.from({ length: rng.chance(0.3) ? rng.int(1, 2) : 0 }, (_, i) => ({
    id: `twap${i}`,
    symbol: rng.chance(0.85) ? symbol : OTHER,
    side: sideOf(rng),
    reduceOnly: rng.chance(0.15),
    status: rng.pick(['running', 'running', 'paused', 'idle', 'completed'] as const),
    ordersSizes: Array.from({ length: rng.int(0, 4) }, () => rng.int(1, 10) * lot),
    ...(rng.chance(0.3) ? { inFlight: { size: rng.int(1, 5) * lot } } : {}),
  }));

const fakeExchange = (c: Pick<AlgoStartCase, 'exchange' | 'chases' | 'twaps'>) => {
  resetCliEnforcedRiskLedgers();
  twapManager.runningTwaps.clear();
  chaserOrderManagerInstance.instances.length = 0;
  const exchange = {
    name: c.exchange.name,
    store: c.exchange.store,
    placeOrder: async () => [],
    sliceMinimum: (symbol: string) => ({
      minimum: c.exchange.store.markets.find((market) => market.symbol === symbol)?.orderMinimum ?? 0,
    }),
    ...(c.exchange.freshPositionsRead
      ? { readPositions: async () => undefined, capabilities: { freshPositions: true } }
      : {}),
  } as unknown as ExchangeLike;
  for (const chase of c.chases)
    chaserOrderManagerInstance.instances.push({
      id: chase.id,
      exchange,
      options: {
        symbol: chase.symbol,
        side: chase.side,
        reduceOnly: chase.reduceOnly,
        ...(chase.twapId !== undefined ? { twapId: chase.twapId } : {}),
      },
      isStopped: chase.isStopped,
      remainingSize: chase.remainingSize,
    } as never);
  for (const twap of c.twaps)
    twapManager.runningTwaps.set(twap.id, {
      id: twap.id,
      exchange,
      options: { activeMarket: { symbol: twap.symbol }, side: twap.side, reduceOnly: twap.reduceOnly },
      state: { status: twap.status, ordersSizes: twap.ordersSizes, inFlight: twap.inFlight },
    } as never);
  return exchange;
};

const runAlgoStart = (c: AlgoStartCase) => {
  const exchange = fakeExchange(c);
  const reports: string[] = [];
  const { host } = c;
  setCliEnforcedRiskHost(
    host
      ? { readSettings: () => host.settings, accountOf: () => host.account, report: (m) => reports.push(m) }
      : undefined,
  );
  const now = Date.now;
  Date.now = () => c.at;
  try {
    return { size: gateCliAlgoStart(exchange, c.input), reports };
  } catch (error) {
    if (error instanceof EnforcedRiskRefusalError) return { refused: error.message };
    throw error;
  } finally {
    Date.now = now;
    setCliEnforcedRiskHost(undefined);
    resetCliEnforcedRiskLedgers();
    twapManager.runningTwaps.clear();
    chaserOrderManagerInstance.instances.length = 0;
  }
};

interface OrderCase extends Omit<AlgoStartCase, 'input'> {
  readonly ledger: EnforcedRiskReservations | null;
  readonly sentBrackets: { readonly long?: number; readonly short?: number };
  readonly order: PlaceOrderOpts;
  readonly sendId: string;
}

/** Sends this process already holds on the trade, written by the real ledger. */
const genLedger = (rng: Rng, symbol: string, center: number, lot: number, hedged: boolean) => {
  let ledger = NO_RESERVATIONS;
  for (let i = 0; i < rng.int(0, 2); i += 1) {
    const side = sideOf(rng);
    const sign = side === OrderSide.Buy ? -1 : 1;
    const leg: ReservationLeg = !hedged ? 'net' : side === OrderSide.Buy ? 'long' : 'short';
    try {
      ledger = reserveSend(ledger, {
        sendId: `prior-${i}`,
        clientIds: [],
        account: ACCOUNT,
        symbol,
        side,
        leg,
        price: center * (1 + (-sign * rng.range(0, 0.5)) / 100),
        nativeSize: rng.int(1, 20) * lot,
        marketFilled: rng.chance(0.6),
        ...(rng.chance(0.5)
          ? { bracketStop: rng.chance(0.3) ? null : center * (1 + (sign * rng.range(0.5, 4)) / 100) }
          : {}),
      });
    } catch {
      // a send the ledger refuses (a hedge closer) is not held
    }
  }
  return ledger;
};

const genOrder = (rng: Rng, symbol: string, side: OrderSide, center: number, lot: number, kept: boolean) => {
  const sign = side === OrderSide.Buy ? -1 : 1;
  // the CLI attaches no stop to a resting opening, so a kept trade mostly adds at market
  const type =
    kept && rng.chance(0.7)
      ? OrderType.Market
      : rng.pick([OrderType.Market, OrderType.Market, OrderType.Limit, OrderType.Limit, OrderType.Conditional]);
  const rest = center * (1 + (sign * rng.range(0, 1.5)) / 100);
  const trigger = center * (1 - (sign * rng.range(0.2, 2)) / 100);
  const stop = center * (1 + (sign * rng.range(0.3, 6)) / 100);
  return {
    symbol,
    side,
    type,
    amount: rng.int(1, kept && rng.chance(0.5) ? 2_000 : 80) * lot,
    ...(type === OrderType.Limit || rng.chance(0.2) ? { price: rest } : {}),
    ...(type === OrderType.Conditional || (type === OrderType.Limit && rng.chance(0.15))
      ? { triggerPrice: trigger }
      : {}),
    ...(rng.chance(0.4) ? { stopLoss: rng.pick([stop, stop, stop, 0, center * (1 - (sign * 2) / 100)]) } : {}),
    ...(!kept && rng.chance(0.05) ? { reduceOnly: true } : {}),
    ...(!kept && rng.chance(0.03) ? { close: true } : {}),
  } as PlaceOrderOpts;
};

/** The gate mints `cli-send:<n>` from a module counter; the case names the id instead. */
const withSendId = (value: unknown, minted: string | undefined, sendId: string): unknown => {
  if (value === minted && minted !== undefined) return sendId;
  if (Array.isArray(value)) return value.map((item) => withSendId(item, minted, sendId));
  if (typeof value !== 'object' || value === null) return value;
  // walked, not passed through JSON, which turns a NaN price into null
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, withSendId(item, minted, sendId)]));
};

const runOrder = (c: OrderCase) => {
  const exchange = fakeExchange(c);
  const reports: string[] = [];
  const { host, order } = c;
  if (c.ledger) writeCliLedger(ACCOUNT, c.ledger);
  if (c.sentBrackets.long !== undefined) noteSentBracket(ACCOUNT, order.symbol, OrderSide.Buy, c.sentBrackets.long);
  if (c.sentBrackets.short !== undefined) noteSentBracket(ACCOUNT, order.symbol, OrderSide.Sell, c.sentBrackets.short);
  setCliEnforcedRiskHost(
    host
      ? { readSettings: () => host.settings, accountOf: () => host.account, report: (m) => reports.push(m) }
      : undefined,
  );
  const market = c.exchange.store.markets[0];
  const now = Date.now;
  Date.now = () => c.at;
  const held = () => {
    const ledger = cliLedgerOf(ACCOUNT);
    const minted = ledger.sends.find((r) => /^cli-send:\d+$/.test(r.sendId))?.sendId;
    return {
      ledger: withSendId(ledger, minted, c.sendId),
      sentBrackets: sentBracketsOf(ACCOUNT, order.symbol),
    };
  };
  try {
    const sent = gateCliOrder(exchange, market, order);
    if (sent === order) return { kind: 'ungoverned' };
    return { kind: 'admitted', sent, reports, ...held() };
  } catch (error) {
    if (error instanceof EnforcedRiskRefusalError) return { kind: 'refused', message: error.message, ...held() };
    throw error;
  } finally {
    Date.now = now;
    setCliEnforcedRiskHost(undefined);
    resetCliEnforcedRiskLedgers();
    twapManager.runningTwaps.clear();
    chaserOrderManagerInstance.instances.length = 0;
  }
};

export const CLI_FAMILIES: Record<string, Family> = {
  gateCliAlgoStart: {
    cases: 2500,
    input: (rng): AlgoStartCase => {
      // a kept case is the common real one: governed, loaded, an algo adding to a stopped position
      const kept = rng.chance(0.4);
      const name = rng.pick(kept ? COUNTED_VENUES : VENUES);
      const { store, market, center, lot } = genStore(rng, kept);
      const held = store.positions.find((p) => p.symbol === market.symbol);
      const adds = held && (kept || rng.chance(0.6));
      return {
        exchange: { name, store, freshPositionsRead: rng.chance(0.5) },
        chases: genChases(rng, market.symbol, lot),
        twaps: genTwaps(rng, market.symbol, lot),
        host:
          !kept && rng.chance(0.03)
            ? null
            : {
                settings: genSettings(rng, market.symbol, center, kept),
                ...(kept || rng.chance(0.98) ? { account: ACCOUNT } : {}),
              },
        input: {
          symbol: kept || rng.chance(0.96) ? market.symbol : 'UNLISTED',
          side: adds ? (held.side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell) : sideOf(rng),
          nativeSize: rng.int(1, kept && rng.chance(0.5) ? 2_000 : 80) * lot,
          reduceOnly: !kept && rng.chance(0.05),
          kind: rng.pick(['chase', 'TWAP'] as const),
        },
        at: 1_765_000_000_000 + rng.int(0, 1_000_000),
      };
    },
    run: (c: AlgoStartCase) => runAlgoStart(c),
  },
  gateCliOrder: {
    cases: 2500,
    input: (rng): OrderCase => {
      const kept = rng.chance(0.4);
      const name = rng.pick(rng.chance(0.2) ? STOP_REFUSING_VENUES : kept ? COUNTED_VENUES : VENUES);
      const { store, market, center, lot } = genStore(rng, kept);
      const held = store.positions.find((p) => p.symbol === market.symbol);
      const adds = held && (kept || rng.chance(0.6));
      const side = adds ? (held.side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell) : sideOf(rng);
      const rows = store.positions.filter((p) => p.symbol === market.symbol);
      // sent while flat, an order may be held on the leg of the reported mode, whatever the row shows since (TEAL-1266)
      const hedged = rows.length > 0 && rng.chance(0.85) ? rows[0].positionMode === 'hedged' : rng.chance(0.5);
      const options = { isHedged: rng.chance(0.5) };
      const bracket = (sign: number) => center * (1 + (sign * rng.range(0.3, 6)) / 100);
      return {
        exchange: { name, store: { ...store, options }, freshPositionsRead: rng.chance(0.5) },
        chases: genChases(rng, market.symbol, lot),
        twaps: genTwaps(rng, market.symbol, lot),
        host:
          !kept && rng.chance(0.03)
            ? null
            : {
                settings: genSettings(rng, market.symbol, center, kept),
                ...(kept || rng.chance(0.98) ? { account: ACCOUNT } : {}),
              },
        ledger: rng.chance(0.3) ? null : genLedger(rng, market.symbol, center, lot, hedged),
        sentBrackets: {
          ...(rng.chance(0.2) ? { long: bracket(-1) } : {}),
          ...(rng.chance(0.2) ? { short: bracket(1) } : {}),
        },
        order: genOrder(rng, market.symbol, side, center, lot, kept),
        sendId: 'send-under-test',
        at: 1_765_000_000_000 + rng.int(0, 1_000_000),
      };
    },
    run: (c: OrderCase) => runOrder(c),
  },
};
