import type { AxiosInstance } from 'axios';
import type { HistoricalOrder } from '../../../generated/HistoricalOrder';
import type { IncomeRecord } from '../../../generated/IncomeRecord';
import type { FrameStore } from '../../../store/frameStore';
import type { Execution, ExecutionsOptions, IncomeHistoryOptions, Market, OrderHistoryOptions } from '../../../types';
import type { DeriveWireOrder } from './derive.account';
import type { DeriveDecimal } from './derive.types';

import { OrderSide } from '../../../types';
import { mapDeriveOrder } from './derive.account';
import { deriveCall } from './derive.api';
import { deriveNumber } from './derive.public';

// Matches the Rust venue's history module. Pages count from 1 under a window end
// fixed at the first page; the venue repeats its last page past `num_pages`, so
// the walk stops there. Spec: docs/plans/DERIVE_RUST_PORT.md "History".
const PAGE_SIZE = 1000;
const PAGE_CAP = 200;
const DEFAULT_LIMIT = 1000;

type Kind = 'fills' | 'orders' | 'incomeTrades' | 'funding';
type Row = { time: number; id: string; value: object };
// Trade and order pages name their subaccount; funding pages carry it on each event instead.
type Page = { subaccount_id?: number; pagination: { num_pages: number } } & Record<string, unknown>;
type WireTrade = {
  trade_id: string;
  order_id: string;
  instrument_name: string;
  direction: string;
  trade_price: DeriveDecimal;
  trade_amount: DeriveDecimal;
  trade_fee: DeriveDecimal;
  realized_pnl_excl_fees: DeriveDecimal;
  liquidity_role: string;
  timestamp: number;
};
type WireHistoryOrder = DeriveWireOrder & {
  average_price: DeriveDecimal;
  creation_timestamp: number;
  order_fee: DeriveDecimal;
};
type WireFunding = {
  batch_uuid: string;
  batch_status: string;
  instrument_name: string;
  funding: DeriveDecimal;
  subaccount_id: number;
  timestamp: number;
};
/** A funding event's batch lifecycle; only a `Settled` batch has paid or charged the account. */
const BATCH_STATUSES = new Set([
  'Batching',
  'Executing',
  'Da',
  'Proving',
  'Settling',
  'Settled',
  'BatchingError',
  'ExecutingError',
  'DaError',
  'ProvingError',
  'SettlingError',
  'SettledError',
]);

type Context = {
  store: FrameStore;
  xhr: AxiosInstance;
  subaccountId: () => number | undefined;
  disposed: () => boolean;
};

type Read = {
  kind: Kind;
  subaccount: number;
  instrument?: string;
  orderId?: string;
  incomeType?: string;
  from?: number;
  to: number;
  limit: number;
};

const malformed = () => new Error('Malformed Derive history page (HTTP 200)');
// Wire amounts are required and decimal: null, blank, whitespace, hex or a non-number
// fails the page as natively, where `Number` would read some of them as a value.
const DECIMAL = /^\s*[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?\s*$/;
const num = (value: DeriveDecimal) => {
  if (typeof value !== 'number' && !(typeof value === 'string' && DECIMAL.test(value))) throw malformed();
  const n = deriveNumber(value);
  if (n === undefined) throw malformed();
  return n;
};
const count = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;

export class DeriveHistory {
  constructor(private readonly cx: Context) {}

  fetchHistoricalFills = (opts: ExecutionsOptions) =>
    this.read('fills', opts.symbol, opts.from, opts.to, opts.limit, { orderId: opts.orderId }) as Promise<Execution[]>;

  // `get_order_history` has no order id or status filter; production refuses both.
  fetchHistoricalOrders = async (opts: OrderHistoryOptions = {}) => {
    if (opts.orderId !== undefined || opts.status !== undefined)
      throw new Error('Derive order history does not support orderId or status filters');
    return (await this.read('orders', opts.symbol, opts.from, opts.to, opts.limit)) as HistoricalOrder[];
  };

  fetchIncomeHistory = (opts: IncomeHistoryOptions = {}) =>
    this.read('incomeTrades', opts.symbol, opts.startTime, opts.endTime, opts.limit, {
      incomeType: opts.incomeType,
    }) as Promise<IncomeRecord[]>;

  private market = (id: string): Market | undefined => this.cx.store.markets.find((m) => m.id === id);

  private async read(
    kind: Kind,
    symbol: string | undefined,
    from: number | undefined,
    to: number | undefined,
    limit: number | undefined,
    extra: { orderId?: string; incomeType?: string } = {},
  ): Promise<object[]> {
    const subaccount = this.cx.subaccountId();
    if (subaccount === undefined) throw new Error('Derive account is not loaded');
    let instrument: string | undefined;
    if (symbol !== undefined) {
      instrument = this.cx.store.marketsBySymbol[symbol]?.id;
      if (!instrument) throw new Error('Unknown Derive market');
    }
    const end = to ?? Date.now();
    if (
      [from, end].some((n) => n !== undefined && (!Number.isFinite(n) || n < 0 || n > Number.MAX_SAFE_INTEGER)) ||
      (from !== undefined && from > end) ||
      limit === 0
    )
      throw new Error('Invalid Derive history range or limit');
    const request: Read = {
      kind,
      subaccount,
      instrument,
      orderId: extra.orderId,
      incomeType: extra.incomeType,
      from: from === undefined ? undefined : Math.floor(from),
      to: Math.floor(end),
      // A window with no limit walks to its start; no default may stop it.
      limit: limit ?? (from !== undefined ? Infinity : DEFAULT_LIMIT),
    };
    const include = (type: string) => request.incomeType === undefined || request.incomeType === type;
    const rows: Row[] = [];
    if (kind === 'incomeTrades' && !['REALIZED_PNL', 'COMMISSION', 'REBATE'].some(include)) {
      if (!include('FUNDING_FEE')) return [];
      request.kind = 'funding';
    }
    await this.walk(request, rows, include);
    if (request.kind === 'incomeTrades' && include('FUNDING_FEE')) {
      request.kind = 'funding';
      await this.walk(request, rows, include);
    }
    rows.sort((a, b) => b.time - a.time || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
    return rows.slice(0, request.limit).map((row) => row.value);
  }

  private async walk(r: Read, rows: Row[], include: (type: string) => boolean) {
    const seen = new Set<string>();
    // Each stage's limit counts only its own rows, not those an earlier stage kept.
    const stageStart = rows.length;
    const funding = r.kind === 'funding';
    const method = r.kind === 'orders' ? 'get_order_history' : funding ? 'get_funding_history' : 'get_trade_history';
    const field = r.kind === 'orders' ? 'orders' : funding ? 'events' : 'trades';
    for (let page = 1; ; page += 1) {
      const body: Record<string, unknown> = { subaccount_id: r.subaccount };
      if (r.kind !== 'orders' && r.instrument !== undefined) body.instrument_name = r.instrument;
      if (r.kind === 'fills' && r.orderId !== undefined) body.order_id = r.orderId;
      if (funding) {
        if (r.from !== undefined) body.start_timestamp = r.from;
        body.end_timestamp = r.to;
      } else {
        if (r.from !== undefined) body.from_timestamp = r.from;
        body.to_timestamp = r.to;
      }
      body.page = page;
      body.page_size = PAGE_SIZE;
      const result = await deriveCall<Page>(this.cx.xhr, `private/${method}`, body);
      if (this.cx.disposed()) throw new Error('Derive history read stopped: exchange disposed');
      const list = result?.[field];
      const owner = result?.subaccount_id === r.subaccount || (funding && result?.subaccount_id === undefined);
      if (!Array.isArray(list) || !owner || !count(result.pagination?.num_pages)) throw malformed();
      let fresh = 0;
      const within = (time: number) => (r.from === undefined || time >= r.from) && time <= r.to;
      for (const item of list) {
        const [identity, staged] = this.map(r, item, within, include);
        if (seen.has(identity)) continue;
        seen.add(identity);
        fresh += 1;
        rows.push(...staged);
      }
      const more = page < result.pagination.num_pages;
      const wantMore = rows.length - stageStart < r.limit;
      if (!more || !wantMore) return;
      // Only a page that repeats every row it holds has stopped moving; an empty one has not.
      if ((list.length > 0 && fresh === 0) || page >= PAGE_CAP)
        throw new Error('INCOMPLETE: Derive history stalled or reached its page cap');
    }
  }

  /** The native row's identity and what it stages; throws on a row it cannot read. */
  private map(
    r: Read,
    item: unknown,
    within: (time: number) => boolean,
    include: (type: string) => boolean,
  ): [string, Row[]] {
    if (r.kind === 'orders') {
      const row = item as WireHistoryOrder;
      // The whole row decodes before the instrument is looked at, as natively.
      const average = num(row.average_price);
      const fees = num(row.order_fee);
      if (!count(row.creation_timestamp)) throw malformed();
      const market = this.market(row.instrument_name);
      const order = market && mapDeriveOrder(row, market);
      if (market && !order) throw malformed();
      const wanted =
        within(row.creation_timestamp) && (r.instrument === undefined || r.instrument === row.instrument_name);
      if (!order || !wanted) return [row.order_id, []];
      return [
        row.order_id,
        [
          {
            time: row.creation_timestamp,
            id: order.id,
            value: {
              id: order.id,
              symbol: order.symbol,
              side: order.side,
              type: order.type,
              status: order.status,
              price: order.price,
              ...(average > 0 ? { averagePrice: average } : {}),
              amount: order.amount,
              filled: order.filled,
              createdTime: row.creation_timestamp,
              updatedTime: order.lastUpdate,
              fees,
              feeAsset: 'USDC',
            },
          },
        ],
      ];
    }
    if (r.kind === 'funding') {
      const row = item as WireFunding;
      if (row.subaccount_id !== r.subaccount || !BATCH_STATUSES.has(row.batch_status) || !count(row.timestamp))
        throw malformed();
      const tranId = `${row.batch_uuid}:${row.instrument_name}:${row.timestamp}`;
      const market = this.market(row.instrument_name);
      const funding = num(row.funding);
      if (!market || row.batch_status !== 'Settled' || !within(row.timestamp) || funding === 0) return [tranId, []];
      return [
        tranId,
        [
          {
            time: row.timestamp,
            id: tranId,
            value: {
              symbol: market.symbol,
              incomeType: 'FUNDING_FEE',
              income: funding,
              asset: 'USDC',
              timestamp: row.timestamp,
              tranId,
              category: 'funding',
            },
          },
        ],
      ];
    }
    const t = item as WireTrade;
    const side = t.direction === 'buy' ? OrderSide.Buy : t.direction === 'sell' ? OrderSide.Sell : undefined;
    if (!side || typeof t.trade_id !== 'string' || !count(t.timestamp)) throw malformed();
    const [price, qty, fee, pnl] = [t.trade_price, t.trade_amount, t.trade_fee, t.realized_pnl_excl_fees].map(num);
    const market = this.market(t.instrument_name);
    // A trade on an instrument this venue does not list (options, spot) is not a perp fill.
    if (!market || !within(t.timestamp)) return [t.trade_id, []];
    if (r.kind === 'fills')
      return [
        t.trade_id,
        [
          {
            time: t.timestamp,
            id: t.trade_id,
            value: {
              id: t.trade_id,
              timestamp: Math.floor(t.timestamp / 1000),
              symbol: market.symbol,
              orderId: t.order_id,
              price,
              qty,
              side,
              commission: fee,
              commissionAsset: 'USDC',
              realizedPnl: pnl,
              maker: t.liquidity_role === 'maker',
            },
          },
        ],
      ];
    const entries: [string, number, string, string][] = [
      ['REALIZED_PNL', pnl, 'realized_pnl', 'pnl'],
      [fee < 0 ? 'REBATE' : 'COMMISSION', -fee, fee < 0 ? 'rebate' : 'commission', 'fee'],
    ];
    return [
      t.trade_id,
      entries
        .filter(([type, value]) => value !== 0 && include(type))
        .map(([type, value, category, suffix]) => {
          const tranId = `${t.trade_id}:${suffix}`;
          return {
            time: t.timestamp,
            id: tranId,
            value: {
              symbol: market.symbol,
              incomeType: type,
              income: value,
              asset: 'USDC',
              timestamp: t.timestamp,
              tranId,
              tradeId: t.trade_id,
              category,
            },
          };
        }),
    ];
  }
}
