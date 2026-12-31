import type { AxiosInstance } from 'axios';
import type { FrameStore } from '../../../store/frameStore';
import type { Market, Order, PlaceOrderOpts } from '../../../types';
import type { DeriveWireOrder } from './derive.account';
import type { DeriveInstrument } from './derive.types';

import { AbiCoder, getAddress, parseUnits, TypedDataEncoder, Wallet } from 'ethers';

import { OrderSide, OrderStatus, OrderStopTriggerType, OrderTimeInForce, OrderType } from '../../../types';
import { adjust } from '../../../utils/safe-math';
import { applyReferenceFixture } from '../../cutover/referenceFixture';
import { LadderPace } from '../ladderPace';
import { DERIVE_CLOSING_MARK, mapDeriveOrder } from './derive.account';
import { deriveNumber } from './derive.public';

// Matches the Rust venue's trading module. Spec: docs/plans/DERIVE_RUST_PORT.md "Trading".
export const DERIVE_REFERRAL_CODE = 'tealstreet';
const MATCHING = '0xeB8d770ec18DB98Db922E9D83260A585b9F0DeAD';
const TRADE_MODULE = '0xB8D20c2B7a1Ad2EE33Bc50eF10876eD3035b5e7b';
const RESTING_LIFETIME_SEC = 100 * 86_400;
const IMMEDIATE_LIFETIME_SEC = 300;
const TRIGGER_LIFETIME_SEC = 60 * 86_400;
const MAX_LABEL_BYTES = 64;
// Codes after which the venue may have acted: JSON-RPC internal error and the
// order/engine confirmation timeouts, which Derive documents as accepted.
const MAY_HAVE_ACTED = [-32603, 9000, 9001];
const ACTION_TYPES = {
  Action: [
    { name: 'subaccountId', type: 'uint256' },
    { name: 'nonce', type: 'uint256' },
    { name: 'module', type: 'address' },
    { name: 'data', type: 'bytes' },
    { name: 'expiry', type: 'uint256' },
    { name: 'owner', type: 'address' },
    { name: 'signer', type: 'address' },
  ],
};

type Context = {
  store: FrameStore;
  xhr: AxiosInstance;
  wallet: string;
  secret: string;
  testnet: boolean;
  subaccountId: () => number | undefined;
  instrument: (id: string) => DeriveInstrument | undefined;
  bounds: (symbol: string) => [number, number] | undefined;
  snapshot: () => Promise<void>;
};

type OrderParams = {
  instrument_name: string;
  subaccount_id: number;
  direction: 'buy' | 'sell';
  order_type: 'limit' | 'market';
  time_in_force?: 'gtc' | 'post_only' | 'ioc' | 'fok';
  amount: string;
  limit_price: string;
  max_fee: string;
  reduce_only?: true;
  label?: string;
  referral_code: string;
  trigger_type?: 'stoploss' | 'takeprofit';
  trigger_price_type?: 'mark';
  trigger_price?: string;
  order_id_to_cancel?: string;
  expected_filled_amount?: string;
};

/** A plain decimal with at most twelve fractional digits, as Derive signs it. Rounded
 * to twelve digits, then printed shortest, as the Rust venue does: toFixed(12) alone
 * prints binary noise past about 8192 (90000.1 as 90000.100000000006). */
const decimal = (value: number) => {
  const rounded = Number.isFinite(value) ? Number(value.toFixed(12)) : 0;
  if (!(rounded > 0)) throw new Error('Invalid Derive order number');
  const text = String(rounded);
  return text.includes('e') ? rounded.toFixed(12).replace(/0+$/, '') : text;
};
const floorTo = (value: number, step: number) => Number(adjust(Math.floor(value / step + 1e-9) * step, step));
const ceilTo = (value: number, step: number) => Number(adjust(Math.ceil(value / step - 1e-9) * step, step));
const isTrigger = (type: OrderType) => type === OrderType.StopLoss || type === OrderType.TakeProfit;
/** The value snapped to its step, refusing one more than a rounding error off it. */
const checked = (value: number, step: number) => {
  if (!Number.isFinite(value) || value <= 0 || !Number.isFinite(step) || step <= 0)
    throw new Error('Invalid Derive order number');
  const snapped = Number(adjust(value, step));
  if (Math.abs(snapped - value) > step * 1e-7) throw new Error('Derive order number does not match market precision');
  return snapped;
};
/** `2 × max(maker, taker) × max(limit, index) + base_fee / amount`, rounded up to a micro-dollar. */
const maxFee = (instrument: DeriveInstrument, limit: number, index: number, amount: number) => {
  const rate = Math.max(deriveNumber(instrument.maker_fee_rate) ?? 0, deriveNumber(instrument.taker_fee_rate) ?? 0);
  const fee = 2 * rate * Math.max(limit, index) + (deriveNumber(instrument.base_fee) ?? 0) / amount;
  if (!Number.isFinite(fee) || fee < 0) throw new Error('Derive fee rates are missing');
  return decimal(Math.max(ceilTo(fee, 1e-6), 1e-6));
};

export class DeriveTrading {
  private lastNonce = 0n;
  private queue: Promise<unknown> = Promise.resolve();

  constructor(private readonly cx: Context) {}

  /** One process-wide sequence per signer: floor(ms) × 10^6, else the last plus one. */
  private nonce() {
    const floor = BigInt(Math.floor(Date.now())) * 1_000_000n;
    this.lastNonce = floor > this.lastNonce ? floor : this.lastNonce + 1n;
    return this.lastNonce;
  }

  private serial<T>(work: () => Promise<T>): Promise<T> {
    const next = this.queue.then(work, work);
    this.queue = next.catch(() => {});
    return next;
  }

  private build(market: Market, opts: PlaceOrderOpts, labels: Set<string>) {
    const subaccount = this.cx.subaccountId();
    if (subaccount === undefined) throw new Error('Derive trading requires a loaded private subaccount');
    if (!market.active) throw new Error('Derive market is not active');
    const trigger = opts.type === OrderType.StopLoss || opts.type === OrderType.TakeProfit;
    if (
      opts.stopLoss !== undefined ||
      opts.takeProfit !== undefined ||
      ![OrderType.Limit, OrderType.Market, OrderType.StopLoss, OrderType.TakeProfit].includes(opts.type) ||
      (!trigger &&
        (opts.triggerPrice !== undefined ||
          opts.triggerType !== undefined ||
          opts.tpTriggerType !== undefined ||
          opts.slTriggerType !== undefined))
    )
      throw new Error('Derive conditional limit and attached protective orders are not supported yet');
    const watch =
      opts.type === OrderType.StopLoss
        ? (opts.slTriggerType ?? opts.triggerType)
        : (opts.tpTriggerType ?? opts.triggerType);
    if (trigger && watch !== undefined && watch !== OrderStopTriggerType.MarkPrice)
      throw new Error('Derive triggers watch the mark price');
    const instrument = this.cx.instrument(market.id);
    if (!instrument) throw new Error('Derive market signing data is missing');
    let orderType: OrderParams['order_type'];
    let tif: OrderParams['time_in_force'];
    let limit: number;
    let triggerPrice: string | undefined;
    if (trigger) {
      if (opts.timeInForce !== undefined && opts.timeInForce !== OrderTimeInForce.ImmediateOrCancel)
        throw new Error('Derive trigger orders execute as market orders');
      const requested = opts.triggerPrice ?? opts.price;
      if (requested === undefined) throw new Error('Derive trigger orders require a trigger price');
      const at = checked(requested, market.precision.price);
      const mark = this.cx.store.tickers.find((t) => t.symbol === market.symbol)?.mark ?? 0;
      const band = this.cx.bounds(market.symbol);
      if (!band || !(band[0] > 0) || !(band[1] > 0) || !(mark > 0))
        throw new Error("Derive trigger orders need the market's live price band");
      limit =
        opts.side === OrderSide.Buy
          ? floorTo((at * band[1]) / mark, market.precision.price)
          : ceilTo((at * band[0]) / mark, market.precision.price);
      triggerPrice = decimal(at);
      orderType = 'market';
    } else if (opts.type === OrderType.Market) {
      if (opts.price !== undefined) throw new Error('Derive market orders take no limit price');
      if (opts.timeInForce !== undefined && opts.timeInForce !== OrderTimeInForce.ImmediateOrCancel)
        throw new Error('Derive market orders execute immediately');
      const band = this.cx.bounds(market.symbol);
      if (!band || !(band[0] > 0) || !(band[1] > 0))
        throw new Error("Derive market orders need the market's live price band");
      limit =
        opts.side === OrderSide.Buy
          ? floorTo(band[1], market.precision.price)
          : ceilTo(band[0], market.precision.price);
      orderType = 'market';
    } else {
      tif =
        opts.timeInForce === OrderTimeInForce.PostOnly
          ? 'post_only'
          : opts.timeInForce === OrderTimeInForce.ImmediateOrCancel
            ? 'ioc'
            : opts.timeInForce === OrderTimeInForce.FillOrKill
              ? 'fok'
              : 'gtc';
      if (opts.price === undefined) throw new Error('Derive limit orders require a price');
      limit = checked(opts.price, market.precision.price);
      orderType = 'limit';
    }
    const immediate = orderType === 'market' || tif === 'ioc' || tif === 'fok';
    const reduceOnly = opts.reduceOnly === true || opts.close === true;
    if (reduceOnly && !immediate) throw new Error('Derive accepts reduce-only only on market, IOC and FOK orders');
    const amount = checked(opts.amount, market.precision.amount);
    if (amount < market.limits.amount.min || (market.limits.amount.max > 0 && amount > market.limits.amount.max))
      throw new Error("Derive order size is outside the market's limits");
    const ownId = opts.clientOrderId;
    const marks = trigger && reduceOnly;
    if (ownId !== undefined) {
      const { length: bytes } = new TextEncoder().encode(ownId);
      if (!ownId || bytes > MAX_LABEL_BYTES) throw new Error('Derive clientOrderId must be 1 to 64 bytes');
      if (ownId.startsWith(DERIVE_CLOSING_MARK))
        throw new Error(
          `Derive clientOrderId can’t start with ${DERIVE_CLOSING_MARK}: it marks a stop that only closes`,
        );
      if (marks && DERIVE_CLOSING_MARK.length + bytes > MAX_LABEL_BYTES)
        throw new Error(
          `Derive clientOrderId on a reduce-only stop or target can be at most ${MAX_LABEL_BYTES - DERIVE_CLOSING_MARK.length} bytes`,
        );
      if (labels.has(ownId) || this.cx.store.orders.some((o) => o.clientOrderId === ownId))
        throw new Error(`Derive clientOrderId ${ownId} is already in use`);
      labels.add(ownId);
    }
    const label = marks ? `${DERIVE_CLOSING_MARK}${ownId ?? ''}` : ownId;
    const index = this.cx.store.tickers.find((t) => t.symbol === market.symbol)?.index ?? 0;
    const params: OrderParams = {
      instrument_name: market.id,
      subaccount_id: subaccount,
      direction: opts.side === OrderSide.Buy ? 'buy' : 'sell',
      order_type: orderType,
      ...(tif ? { time_in_force: tif } : {}),
      amount: decimal(amount),
      limit_price: decimal(limit),
      max_fee: maxFee(instrument, limit, index, amount),
      ...(reduceOnly ? { reduce_only: true as const } : {}),
      ...(label !== undefined ? { label } : {}),
      referral_code: DERIVE_REFERRAL_CODE,
      ...(trigger
        ? {
            trigger_type: opts.type === OrderType.StopLoss ? ('stoploss' as const) : ('takeprofit' as const),
            trigger_price_type: 'mark' as const,
            trigger_price: triggerPrice,
          }
        : {}),
    };
    return {
      params,
      instrument,
      lifetime: trigger ? TRIGGER_LIFETIME_SEC : immediate ? IMMEDIATE_LIFETIME_SEC : RESTING_LIFETIME_SEC,
    };
  }

  private async sign(params: OrderParams, instrument: DeriveInstrument, lifetime: number) {
    const wallet = new Wallet(this.cx.secret);
    const nonce = this.nonce();
    const expiry = Math.floor(Math.floor(Date.now()) / 1000) + lifetime;
    const data = AbiCoder.defaultAbiCoder().encode(
      ['address', 'uint256', 'int256', 'int256', 'uint256', 'uint256', 'bool'],
      [
        instrument.base_asset_address,
        BigInt(instrument.base_asset_sub_id),
        parseUnits(params.limit_price, 18),
        parseUnits(params.amount, 18),
        parseUnits(params.max_fee, 18),
        params.subaccount_id,
        params.direction === 'buy',
      ],
    );
    const digest = TypedDataEncoder.hash(
      { name: 'Matching', version: '1.0', chainId: this.cx.testnet ? 11_155_111 : 1, verifyingContract: MATCHING },
      ACTION_TYPES,
      {
        subaccountId: params.subaccount_id,
        nonce,
        module: TRADE_MODULE,
        data,
        expiry,
        owner: getAddress(this.cx.wallet),
        signer: wallet.address,
      },
    );
    return {
      ...params,
      nonce: nonce.toString(),
      signature_expiry_sec: expiry,
      signer: wallet.address,
      signature: wallet.signingKey.sign(digest).serialized,
    };
  }

  /** The JSON-RPC result, or an error naming whether the venue refused it. */
  private async call<T>(method: string, body: object): Promise<T> {
    let response;
    try {
      response = await this.cx.xhr.post(`/${method}`, body, { validateStatus: () => true });
    } catch (error) {
      throw new Error(`Derive didn’t confirm this change: ${String(error)}`);
    }
    const reply = response.data as { result?: T; error?: { code: number; message: string; data?: unknown } };
    if (reply?.error && response.status < 500 && !MAY_HAVE_ACTED.includes(reply.error.code)) {
      const detail = typeof reply.error.data === 'string' && reply.error.data ? `: ${reply.error.data}` : '';
      throw new Error(`Derive refused the request (${reply.error.code}): ${reply.error.message}${detail}`);
    }
    if (response.status !== 200 || reply?.error || reply?.result === undefined)
      throw new Error(
        `Derive didn’t confirm this change (HTTP ${response.status}). Check your open orders before trying again.`,
      );
    return reply.result;
  }

  private applyOrder(row: DeriveWireOrder) {
    const market = this.cx.store.markets.find((m) => m.id === row.instrument_name);
    const order = market && mapDeriveOrder(row, market);
    if (!order) return;
    const orders: Order[] = this.cx.store.orders.filter((o) => o.id !== order.id);
    if (order.status === OrderStatus.Open) orders.push(order);
    applyReferenceFixture(
      this.cx.store,
      { orders },
      this.cx.store.markets.map((m) => m.symbol),
    );
  }

  private removeOrder(id: string) {
    applyReferenceFixture(
      this.cx.store,
      { orders: this.cx.store.orders.filter((o) => o.id !== id) },
      this.cx.store.markets.map((m) => m.symbol),
    );
  }

  private async write<T>(work: () => Promise<T>): Promise<T> {
    try {
      return await work();
    } finally {
      void this.cx.snapshot();
    }
  }

  /** 5 orders in any 5 s, as the Rust venue's `order_limit`. */
  private ladderPace = LadderPace.per(5, 5_000);

  placeOrders = (orders: PlaceOrderOpts[]) =>
    this.serial(async () => {
      const labels = new Set<string>();
      const built = orders.map((opts) => {
        const market = this.cx.store.marketsBySymbol[opts.symbol];
        if (!market) throw new Error('Unknown Derive market');
        return this.build(market, opts, labels);
      });
      if (!built.length) throw new Error('Derive order batch is empty');
      const ids: string[] = [];
      for (const { params, instrument, lifetime } of built) {
        await this.ladderPace.turn(built.length);
        const body = await this.sign(params, instrument, lifetime);
        const placed = await this.write(() => this.call<{ order: DeriveWireOrder }>('private/order', body));
        if (!placed?.order?.order_id) throw new Error('Derive order reply has no order id');
        this.applyOrder(placed.order);
        ids.push(placed.order.order_id);
      }
      return ids;
    });

  /** A resting limit order moved by `private/replace`, for the size still open. */
  updateOrder = ({ order, update }: { order: Order; update: { price?: number; amount?: number } }) =>
    this.serial(async () => {
      const subaccount = this.cx.subaccountId();
      if (subaccount === undefined) throw new Error('Derive trading requires a loaded private subaccount');
      const current = this.cx.store.orders.find((o) => o.id === order.id);
      if (!current || current.status !== OrderStatus.Open || current.type !== OrderType.Limit)
        throw new Error('Derive amends only open limit orders');
      const market = this.cx.store.marketsBySymbol[current.symbol];
      if (!market) throw new Error('Unknown Derive market');
      const instrument = this.cx.instrument(market.id);
      if (!instrument) throw new Error('Derive market signing data is missing');
      if (!market.active) throw new Error('Derive market is not active');
      // Held to placement's rules: an off-step size is refused, not rounded.
      const price = checked(update.price ?? current.price, market.precision.price);
      const total = checked(update.amount ?? current.amount, market.precision.amount);
      if (market.limits.amount.max > 0 && total > market.limits.amount.max)
        throw new Error("Derive order size is outside the market's limits");
      const open = Number(adjust(total - current.filled, market.precision.amount));
      if (!(open > 0) || open < market.limits.amount.min)
        throw new Error("Derive amend leaves less than the market's minimum open");
      const index = this.cx.store.tickers.find((t) => t.symbol === market.symbol)?.index ?? 0;
      const params: OrderParams = {
        instrument_name: market.id,
        subaccount_id: subaccount,
        direction: current.side === OrderSide.Buy ? 'buy' : 'sell',
        order_type: 'limit',
        time_in_force: current.timeInForce === OrderTimeInForce.PostOnly ? 'post_only' : 'gtc',
        amount: decimal(open),
        limit_price: decimal(price),
        max_fee: maxFee(instrument, price, index, open),
        ...(current.clientOrderId ? { label: current.clientOrderId } : {}),
        referral_code: DERIVE_REFERRAL_CODE,
        order_id_to_cancel: current.id,
        expected_filled_amount: current.filled > 0 ? decimal(current.filled) : '0',
      };
      const body = await this.sign(params, instrument, RESTING_LIFETIME_SEC);
      const replaced = await this.write(() =>
        this.call<{ order?: DeriveWireOrder | null; create_order_error?: { code: number; message: string } | null }>(
          'private/replace',
          body,
        ),
      );
      if (replaced?.order?.order_id) {
        this.removeOrder(current.id);
        this.applyOrder(replaced.order);
        return [replaced.order.order_id];
      }
      if (replaced?.create_order_error) {
        this.removeOrder(current.id);
        throw new Error(
          `Derive cancelled order ${current.id} but refused its replacement (${replaced.create_order_error.code}): ${replaced.create_order_error.message}`,
        );
      }
      // Neither field: the outcome is unknown, so the old row stays until a snapshot.
      throw new Error('Derive replace reply has no new order');
    });

  cancelOrders = (orders: Order[]) =>
    this.serial(async () => {
      if (!orders.length) throw new Error('Derive cancel batch is empty');
      for (const order of orders) {
        const market = this.cx.store.marketsBySymbol[order.symbol];
        if (!market) throw new Error('Unknown Derive market');
        const stored = this.cx.store.orders.find((o) => o.id === order.id);
        if (stored && isTrigger(stored.type))
          await this.write(() =>
            this.call('private/cancel_trigger_order', { order_id: order.id, subaccount_id: this.cx.subaccountId() }),
          );
        else
          await this.write(() =>
            this.call('private/cancel', {
              order_id: order.id,
              subaccount_id: this.cx.subaccountId(),
              instrument_name: market.id,
            }),
          );
        this.removeOrder(order.id);
      }
    });

  cancelSymbolOrders = (symbol: string) =>
    this.serial(async () => {
      const market = this.cx.store.marketsBySymbol[symbol];
      if (!market) throw new Error('Unknown Derive market');
      // cancel_by_instrument leaves untriggered stops; one left behind can still fire.
      const stops = this.cx.store.orders.filter((o) => o.symbol === symbol && isTrigger(o.type));
      await this.write(() =>
        this.call('private/cancel_by_instrument', {
          subaccount_id: this.cx.subaccountId(),
          instrument_name: market.id,
        }),
      );
      for (const stop of stops) {
        await this.write(() =>
          this.call('private/cancel_trigger_order', { order_id: stop.id, subaccount_id: this.cx.subaccountId() }),
        );
        this.removeOrder(stop.id);
      }
    });
}
