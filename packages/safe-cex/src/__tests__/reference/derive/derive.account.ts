import type { AxiosInstance } from 'axios';
import type { FrameStore } from '../../../store/frameStore';
import type { Balance, Market, Order, OrderFillEvent, Position } from '../../../types';
import type { DeriveDecimal } from './derive.types';

import { ethers } from 'ethers';

import {
  MarginType,
  OrderSide,
  OrderStatus,
  OrderTimeInForce,
  OrderType,
  PositionMode,
  PositionSide,
} from '../../../types';
import { applyReferenceFixture } from '../../cutover/referenceFixture';
import { deriveCall } from './derive.api';
import { deriveNumber } from './derive.public';

// Matches the Rust venue: get_trigger_orders, then one get_subaccount read with
// positions, open orders and margin; a snapshot commits orders only if no streamed
// row landed while it was in flight. Spec: docs/plans/DERIVE_RUST_PORT.md "Private account".
export const DERIVE_REFRESH_MS = 10_000;

export type DeriveWireOrder = {
  order_id: string;
  instrument_name: string;
  direction: string;
  order_type: string;
  order_status: string;
  time_in_force: string;
  amount: DeriveDecimal;
  filled_amount: DeriveDecimal;
  limit_price: DeriveDecimal;
  label?: string | null;
  trigger_price?: DeriveDecimal;
  trigger_type?: string | null;
  last_update_timestamp: number;
};
type DeriveWirePosition = {
  instrument_name: string;
  instrument_type: string;
  amount: DeriveDecimal;
  average_price: DeriveDecimal;
  mark_value: DeriveDecimal;
  unrealized_pnl: DeriveDecimal;
  liquidation_price?: DeriveDecimal;
  leverage?: DeriveDecimal;
};
type DeriveSubaccount = {
  subaccount_id: number;
  subaccount_value: DeriveDecimal;
  initial_margin: DeriveDecimal;
  /** The portfolio could not be built: the lists are placeholders, not an empty account. */
  failed_to_fetch?: boolean;
  positions: DeriveWirePosition[];
  open_orders: DeriveWireOrder[];
};
export type DeriveWireTrade = {
  trade_id: string;
  order_id: string;
  instrument_name: string;
  direction: string;
  trade_price: DeriveDecimal;
  trade_amount: DeriveDecimal;
  trade_fee: DeriveDecimal;
  realized_pnl: DeriveDecimal;
};

type Context = {
  store: FrameStore;
  xhr: AxiosInstance;
  wallet: string;
  subaccountId?: number;
  marketById: (id: string) => Market | undefined;
  emitFill: (fill: OrderFillEvent) => void;
  reportError: (error: Error) => void;
  disposed: () => boolean;
};

const num = (value: DeriveDecimal) => deriveNumber(value) ?? 0;
const side = (direction: string) =>
  direction === 'buy' ? OrderSide.Buy : direction === 'sell' ? OrderSide.Sell : undefined;

/** Begins the label of every reduce-only trigger the SDK sends. Derive's order rows never say
 * reduce-only but return the label, so any session can tell that stop closes (TEAL-1145). */
export const DERIVE_CLOSING_MARK = 'tsro:';

export const mapDeriveOrder = (row: DeriveWireOrder, market: Market): Order | undefined => {
  const orderSide = side(row.direction);
  if (!orderSide) return undefined;
  const status =
    row.order_status === 'open' || row.order_status === 'untriggered'
      ? OrderStatus.Open
      : row.order_status === 'filled'
        ? OrderStatus.Closed
        : ['cancelled', 'rejected', 'expired'].includes(row.order_status)
          ? OrderStatus.Canceled
          : undefined;
  if (!status) return undefined;
  const trigger = deriveNumber(row.trigger_price);
  const triggered = trigger !== undefined && trigger > 0 && row.trigger_type ? trigger : undefined;
  const type =
    triggered === undefined
      ? row.order_type === 'market'
        ? OrderType.Market
        : OrderType.Limit
      : row.trigger_type === 'stoploss'
        ? OrderType.StopLoss
        : row.trigger_type === 'takeprofit'
          ? OrderType.TakeProfit
          : OrderType.Conditional;
  const timeInForce = {
    gtc: OrderTimeInForce.GoodTillCancel,
    post_only: OrderTimeInForce.PostOnly,
    ioc: OrderTimeInForce.ImmediateOrCancel,
    fok: OrderTimeInForce.FillOrKill,
  }[row.time_in_force];
  const amount = num(row.amount);
  const filled = num(row.filled_amount);
  // Only triggers are sent marked: on any other order the prefix is someone's own id.
  const closes = Boolean(row.trigger_type) && row.label?.startsWith(DERIVE_CLOSING_MARK) === true;
  const ownId = closes ? row.label!.slice(DERIVE_CLOSING_MARK.length) : row.label;
  return {
    id: row.order_id,
    status,
    symbol: market.symbol,
    type,
    side: orderSide,
    price: triggered ?? num(row.limit_price),
    amount,
    filled,
    remaining: Math.max(amount - filled, 0),
    reduceOnly: closes,
    ...(ownId ? { clientOrderId: ownId } : {}),
    ...(timeInForce ? { timeInForce } : {}),
    lastUpdate: row.last_update_timestamp,
  } as Order;
};

const mapPosition = (row: DeriveWirePosition, market: Market): Position | undefined => {
  const amount = num(row.amount);
  if (row.instrument_type !== 'perp' || amount === 0) return undefined;
  const leverage = deriveNumber(row.leverage);
  return {
    id: market.symbol,
    symbol: market.symbol,
    side: amount > 0 ? PositionSide.Long : PositionSide.Short,
    entryPrice: num(row.average_price),
    notional: Math.abs(num(row.mark_value)),
    leverage: leverage !== undefined && leverage > 0 ? leverage : 1,
    marginType: MarginType.Cross,
    positionMode: PositionMode.OneWay,
    unrealizedPnl: num(row.unrealized_pnl),
    contracts: Math.abs(amount),
    liquidationPrice: Math.max(num(row.liquidation_price), 0),
  } as Position;
};

export const signLogin = async (secret: string) => {
  const timestamp = String(Date.now());
  return { timestamp, signature: await new ethers.Wallet(secret).signMessage(timestamp) };
};

export class DeriveAccount {
  subaccountId?: number;
  private ordersRevision = 0;
  private inflight = false;
  private due = false;
  /** Positions may have changed since the subaccount read in flight was asked for. */
  private positionsMoved = false;
  private loaded = false;
  private timer?: ReturnType<typeof setTimeout>;
  private readonly seen = new Set<string>();

  constructor(private readonly cx: Context) {}

  start = async () => {
    let id = this.cx.subaccountId;
    if (id === undefined) {
      const result = await deriveCall<{ subaccount_ids: number[] }>(this.cx.xhr, 'private/get_subaccounts', {
        wallet: this.cx.wallet,
      });
      if (result.subaccount_ids.length === 0)
        throw new Error('Derive wallet has no subaccount; deposit on Derive first');
      const ids =
        result.subaccount_ids.length > 1
          ? await this.tradableSubaccounts(result.subaccount_ids)
          : result.subaccount_ids;
      if (ids.length > 1)
        throw new Error(
          `Derive wallet has several subaccounts (${ids.join(', ')}); enter one in the account's Subaccount field`,
        );
      id = ids[0];
    }
    this.subaccountId = id;
    void this.snapshot();
    this.schedule();
  };

  /** Without the fallback subaccount (risk universe 0) every wallet has, which cannot trade. */
  private tradableSubaccounts = async (ids: number[]): Promise<number[]> => {
    const rows = await deriveCall<{ subaccount_id: number; risk_universe_id: number; failed_to_fetch?: boolean }[]>(
      this.cx.xhr,
      'private/get_all_portfolios',
      { wallet: this.cx.wallet },
    ).catch(() => []);
    return ids.filter(
      (id) => !rows.some((row) => row.subaccount_id === id && row.risk_universe_id === 0 && !row.failed_to_fetch),
    );
  };

  private schedule() {
    this.timer = setTimeout(() => {
      if (this.cx.disposed()) return;
      this.schedule();
      void this.snapshot();
    }, DERIVE_REFRESH_MS);
  }

  snapshot = async (): Promise<void> => {
    if (this.subaccountId === undefined) return;
    if (this.inflight) {
      this.due = true;
      return;
    }
    this.inflight = true;
    this.due = false;
    const revision = this.ordersRevision;
    try {
      // Untriggered stops are not in open_orders, and a trigger only ever moves to the book:
      // reading its list first means one that fires in between is never missed.
      const triggers = await this.triggerOrders();
      if (this.cx.disposed()) return;
      this.positionsMoved = false;
      const row = await deriveCall<DeriveSubaccount>(this.cx.xhr, 'private/get_subaccount', {
        subaccount_id: this.subaccountId,
      });
      if (this.cx.disposed() || row.subaccount_id !== this.subaccountId) return;
      if (row.failed_to_fetch) throw new Error('Derive account read failed');
      const complete =
        !this.positionsMoved &&
        row.positions.every((p) =>
          num(p.amount) === 0
            ? num(p.mark_value) === 0
            : p.instrument_type === 'perp' && this.cx.marketById(p.instrument_name) !== undefined,
        );
      const positions = row.positions.flatMap((p) => {
        const market = this.cx.marketById(p.instrument_name);
        const position = market && mapPosition(p, market);
        return position ? [position] : [];
      });
      const total = num(row.subaccount_value);
      const free = Math.max(num(row.initial_margin), 0);
      const balance: Balance = {
        total,
        free,
        used: Math.max(total - free, 0),
        upnl: positions.reduce((sum, p) => sum + p.unrealizedPnl, 0),
      };
      applyReferenceFixture(
        this.cx.store,
        { positions, balance, loaded: { positions: true, positionsComplete: complete, balance: true } },
        this.cx.store.markets.map((m) => m.symbol),
      );
      if (!triggers) return;
      if (revision === this.ordersRevision) {
        const orders = [
          ...row.open_orders,
          ...triggers.filter((t) => !row.open_orders.some((o) => o.order_id === t.order_id)),
        ].flatMap((o) => {
          const market = this.cx.marketById(o.instrument_name);
          const order = market && mapDeriveOrder(o, market);
          return order && order.status === OrderStatus.Open ? [order] : [];
        });
        applyReferenceFixture(
          this.cx.store,
          { orders, loaded: { orders: true } },
          this.cx.store.markets.map((m) => m.symbol),
        );
      } else {
        this.due = true;
      }
      this.loaded = true;
    } catch (error) {
      this.withdrawPositionProof();
      this.cx.reportError(error instanceof Error ? error : new Error('Derive account read failed'));
    } finally {
      this.inflight = false;
      if (this.due && !this.cx.disposed()) void this.snapshot();
    }
  };

  private withdrawPositionProof() {
    if (!this.cx.disposed()) applyReferenceFixture(this.cx.store, { loaded: { positionsComplete: false } });
  }

  /** A trade or balance frame: the stored positions, and a read already in flight, may be older. */
  onPositionsChanged = () => {
    this.positionsMoved = true;
    this.withdrawPositionProof();
    void this.snapshot();
  };

  /** Undefined when the read failed: positions and balance still refresh, orders do not. */
  private triggerOrders = async (): Promise<DeriveWireOrder[] | undefined> => {
    try {
      const triggers = await deriveCall<{ subaccount_id: number; orders: DeriveWireOrder[] }>(
        this.cx.xhr,
        'private/get_trigger_orders',
        { subaccount_id: this.subaccountId },
      );
      return triggers.subaccount_id === this.subaccountId ? triggers.orders : undefined;
    } catch (error) {
      this.cx.reportError(error instanceof Error ? error : new Error('Derive trigger order read failed'));
      return undefined;
    }
  };

  get isLoaded() {
    return this.loaded;
  }

  onOrders = (rows: DeriveWireOrder[]) => {
    let orders = [...this.cx.store.orders];
    for (const row of rows) {
      const market = this.cx.marketById(row.instrument_name);
      const order = market && mapDeriveOrder(row, market);
      if (!order) continue;
      this.ordersRevision += 1;
      orders = orders.filter((o) => o.id !== order.id);
      if (order.status === OrderStatus.Open) orders.push(order);
    }
    applyReferenceFixture(
      this.cx.store,
      { orders },
      this.cx.store.markets.map((m) => m.symbol),
    );
  };

  onTrades = (rows: DeriveWireTrade[]) => {
    for (const row of rows) {
      const market = this.cx.marketById(row.instrument_name);
      const fillSide = side(row.direction);
      if (!market || !fillSide || this.seen.has(row.trade_id)) continue;
      this.seen.add(row.trade_id);
      this.cx.emitFill({
        id: row.trade_id,
        orderId: row.order_id,
        symbol: market.symbol,
        side: fillSide,
        price: num(row.trade_price),
        amount: num(row.trade_amount),
        realizedPnl: num(row.realized_pnl),
        fee: num(row.trade_fee),
      });
    }
    this.onPositionsChanged();
  };

  dispose() {
    if (this.timer) clearTimeout(this.timer);
  }
}
