import type { Order, PlaceOrderOpts } from '../../../types';
import type { ApexOmniExchange } from './apexomni.exchange';

import { sleep } from '@tealstreet/sleep/src/sleep';
import {
  OrderSide,
  OrderStatus,
  OrderStopTriggerType,
  OrderTimeInForce,
  OrderType,
  PositionSide,
} from '../../../types';
import { adjust, subtract } from '../../../utils/safe-math';
import { virtualClock } from '../../../utils/virtualClock';
import { ENDPOINTS } from './apexomni.types';

type Kind = OrderType.StopLoss | OrderType.TakeProfit;
/** Placed before the cancel, for a fill during it, or for a whole fill without ApeX's own leg. */
type Phase = 'before' | 'late' | 'whole';
type Leg = {
  entry: string;
  symbol: string;
  kind: Kind;
  trigger: number;
  reference: OrderStopTriggerType | undefined;
  amount: number;
  phase: Phase;
  client: string;
  id?: string;
  /** `maybe` was sent and never proven to rest or to be gone; `fired` closed its part. */
  known: 'fired' | 'maybe' | 'resting';
  sentAt: number;
};
type Seen = {
  state: 'absent' | 'ended' | 'fired' | 'resting';
  id: string;
  size: number;
  filled: number;
  trigger: number;
  source: string;
  reason: string;
};
/** What one edit knows about what filled. */
type Edit = {
  /** What of the last positions read is still held, and what had filled then. */
  left?: [held: number, filled: number];
  /** What the edit's own error already names as uncovered, or as unconfirmed. */
  named: Partial<Record<Kind, number>>;
  /** The kinds ApeX's own leg was seen for, so it covers the whole order. */
  proven: Kind[];
  judged: boolean;
};
/** Why the positions could not be used. */
type NoPositions = 'are still updating' | 'couldn’t be read';

const KEPT = 64;
const LOOKS = 30;
const LOOK_MS = 100;
const OWN_MS = 3000;
const ARRIVAL_MS = 5000;
const POSITION_LAG_MS = 5000;
const what = (kind: Kind) => (kind === OrderType.StopLoss ? 'stop' : 'take profit');

/** The trigger source ApeX is sent, and answers with, for a leg. */
const sourceOf = (kind: Kind, reference: OrderStopTriggerType | undefined) =>
  kind === OrderType.StopLoss
    ? reference === OrderStopTriggerType.LastPrice
      ? 'MARKET'
      : 'INDEX'
    : reference === OrderStopTriggerType.IndexPrice
      ? 'INDEX'
      : 'MARKET';

/** Only the codes the Rust engine lists prove a refusal. */
export const provenRefusal = (error: unknown): string | undefined => {
  const message = error instanceof Error ? error.message : '';
  return /^\[(401|10002|20016)\] /.test(message) ? message : undefined;
};

/**
 * Editing an order keeps the stop for the part that already filled. The same steps as the Rust
 * engine's `trading/separate.rs`; its README section "Editing a partly filled order" has the rules.
 */
export class SeparateLegs {
  private kept: Leg[] = [];
  private editing = new Map<string, Edit>();

  constructor(private readonly exchange: ApexOmniExchange) {}

  /** Shown to the user, like the Rust engine's `order.partially_filled`. */
  private warn = (text: string) => this.exchange.emitter.emit('warning', text);
  private base = (symbol: string) => this.exchange.store.marketsBySymbol[symbol]!.base;
  private part = (leg: Leg) => `${leg.amount} ${this.base(leg.symbol)}`;
  private resting = (entry: string) => this.kept.filter((leg) => leg.entry === entry && leg.known === 'resting');
  /** What of the entry its fired legs closed again. A stop and a take profit cover the same part. */
  private closed = (entry: string) => {
    const fired = (kind: Kind) =>
      this.kept
        .filter((leg) => leg.entry === entry && leg.known === 'fired' && leg.kind === kind)
        .reduce((sum, leg) => sum + leg.amount, 0);
    return Math.max(fired(OrderType.StopLoss), fired(OrderType.TakeProfit));
  };
  private forget = (leg: Leg) => {
    this.kept = this.kept.filter((other) => other !== leg);
  };

  private declined = (leg: Leg, reason: string) => {
    const [part, name] = [this.part(leg), what(leg.kind)];
    return {
      before: `Your ${leg.symbol} order was not changed: ApeX declined a separate ${name} for the ${part} already filled (${reason})`,
      late: `Your ${leg.symbol} order was cancelled and not replaced: ${part} filled in the meantime and has no ${name}, because ApeX declined it (${reason}). Place a ${name} for ${part}.`,
      whole: `Your ${leg.symbol} order has filled: ${part} of it has no ${name}, because ApeX declined it (${reason}). Place a ${name} for ${part}.`,
    }[leg.phase];
  };

  private unconfirmed = (leg: Leg) => {
    const [part, name] = [this.part(leg), what(leg.kind)];
    return {
      before: `Your ${leg.symbol} order was not changed. A separate ${name} for the ${part} already filled wasn’t confirmed and may still be open. Check your open orders.`,
      late: `Your ${leg.symbol} order was cancelled and not replaced: ${part} filled in the meantime and its ${name} wasn’t confirmed. It may still be open. Check your open orders.`,
      whole: `Your ${leg.symbol} order has filled. A separate ${name} for ${part} wasn’t confirmed and may still be open. Check your open orders.`,
    }[leg.phase];
  };

  private left = (leg: Leg) =>
    `Your ${leg.symbol} order has filled. A separate ${what(leg.kind)} at ${leg.trigger} for ${this.part(leg)} is still open. You can cancel it if you don’t need it.`;

  private removal = (leg: Leg, whole: boolean) =>
    `Your ${leg.symbol} order ${whole ? 'has filled' : 'was not changed'}. Removing the separate ${what(leg.kind)} at ${leg.trigger} for ${this.part(leg)} wasn’t confirmed, so it may still be open. Check your open orders.`;

  private neverConfirmed = (leg: Leg) =>
    `A separate ${what(leg.kind)} for ${this.part(leg)} of your ${leg.symbol} order was never confirmed and may still be open. Check your open orders.`;

  private tooSmall = (symbol: string, part: number) =>
    `${part} ${this.base(symbol)} of your ${symbol} order filled while it was being edited. That is too small for its own stop, so it has no stop.`;

  /** The entry's resting legs of one kind, as one. */
  private sumOf = (entry: string, kind: Kind): Leg | undefined =>
    this.resting(entry)
      .filter((leg) => leg.kind === kind)
      .reduce<Leg | undefined>(
        (sum, leg) => (sum ? { ...sum, amount: subtract(sum.amount, -leg.amount) } : { ...leg }),
        undefined,
      );

  /** Tells what an edit that changed nothing leaves, stop first: one sentence for each kind. */
  tellStays = (entry: string) => {
    for (const kind of [OrderType.StopLoss, OrderType.TakeProfit] as const) {
      const leg = this.sumOf(entry, kind);
      if (leg) {
        this.warn(
          `Your ${leg.symbol} order was not changed. A separate ${what(kind)} for the ${this.part(leg)} already filled was placed and stays.`,
        );
      }
    }
  };

  /** A full list drops a leg whose state is known first, and warns when only others are left. */
  private record = (leg: Leg) => {
    if (this.kept.length >= KEPT) {
      const gone =
        this.kept.find((other) => other.known === 'fired') ??
        this.kept.find((other) => other.known === 'resting') ??
        this.kept[0]!;
      this.forget(gone);
      if (gone.known === 'maybe') {
        this.warn(this.neverConfirmed(gone));
      }
    }
    this.kept = [...this.kept, leg];
  };

  private failed = (leg: Leg, reason?: string) => {
    if (reason !== undefined) this.forget(leg);
    if (leg.phase === 'before') this.tellStays(leg.entry);
    return new Error(reason === undefined ? this.unconfirmed(leg) : this.declined(leg, reason));
  };

  private legsOf = (order: PlaceOrderOpts) =>
    (
      [
        [OrderType.StopLoss, order.stopLoss, order.slTriggerType],
        [OrderType.TakeProfit, order.takeProfit, order.tpTriggerType],
      ] as Array<[Kind, number | undefined, OrderStopTriggerType | undefined]>
    ).flatMap(([kind, price, reference]) =>
      price
        ? [
            {
              kind,
              trigger: adjust(price, this.exchange.store.marketsBySymbol[order.symbol]!.precision.price),
              reference,
            },
          ]
        : [],
    );

  /** One read until `done` accepts it. A failed read is retried once; `undefined` when unproven. */
  private look = async (
    url: string,
    id: string,
    done: Array<Seen['state']>,
    limit = Infinity,
  ): Promise<Seen | undefined> => {
    let retried = false;
    const since = Date.now();
    for (let looks = 0; looks <= LOOKS; looks++) {
      if (Date.now() - since >= limit) return undefined;
      if (looks > 0) await sleep(LOOK_MS);
      try {
        const { data } = await this.exchange.xhr.get(url, { params: { id } });
        const row = data?.data;
        if (typeof row?.id !== 'string') throw new Error('unreadable');
        const state: Seen['state'] | undefined =
          row.id === ''
            ? 'absent'
            : ['UNTRIGGERED', 'OPEN'].includes(row.status)
              ? 'resting'
              : row.status === 'FILLED'
                ? 'fired'
                : ['CANCELED', 'EXPIRED'].includes(row.status)
                  ? 'ended'
                  : undefined;
        const reason = row.cancelReason && row.cancelReason !== 'UNKNOWN_ORDER_CANCEL_REASON' ? row.cancelReason : '';
        if (state && done.includes(state)) {
          return {
            state,
            id: row.id,
            size: Number(row.size),
            filled: Number(row.cumSuccessFillSize) || 0,
            trigger: Number(row.triggerPrice),
            source: String(row.triggerPriceType ?? ''),
            reason: reason || 'no reason given',
          };
        }
      } catch {
        if (retried) return undefined;
        retried = true;
      }
    }
    return undefined;
  };

  /** What an earlier edit left: it counts, is gone, or stops this edit. */
  private findOut = async (leg: Leg) => {
    const seen = await (leg.id
      ? this.look(ENDPOINTS.CREATE_ORDER, leg.id, ['resting', 'fired', 'ended', 'absent'])
      : this.look(ENDPOINTS.ORDER_BY_CLIENT_ID, leg.client, ['resting', 'fired', 'ended', 'absent']));
    if (!seen) throw this.failed(leg);
    if (seen.state === 'ended') return this.forget(leg);
    if (seen.state !== 'absent') {
      leg.id = seen.id;
      leg.known = seen.state;
      return undefined;
    }
    if (virtualClock.getCurrentTimeMs() - leg.sentAt < ARRIVAL_MS) throw this.failed(leg);
    // The whole list, every row read: a leg it does not name was never placed.
    for (let tries = 0; tries < 2; tries++) {
      try {
        const { data } = await this.exchange.xhr.get(ENDPOINTS.OPEN_ORDERS);
        if (!Array.isArray(data?.data) || data.data.some((row: any) => !row?.id)) throw new Error('unreadable');
        const row = data.data.find((row: any) => [row.clientOrderId, row.clientId].includes(leg.client));
        if (!row) return this.forget(leg);
        leg.id = String(row.id);
        leg.known = 'resting';
        return undefined;
      } catch {
        await sleep(LOOK_MS);
      }
    }
    throw this.failed(leg);
  };

  /** A leg that may have fired since it was last read; one that can't be read covers nothing. */
  private lookAgain = async (leg: Leg) => {
    const seen = await this.look(ENDPOINTS.CREATE_ORDER, leg.id!, ['resting', 'fired', 'ended']);
    if (seen?.state === 'ended') return this.forget(leg);
    leg.known = seen ? (seen.state as 'fired' | 'resting') : 'maybe';
    if (!seen) this.warn(this.neverConfirmed(leg));
    return undefined;
  };

  /**
   * The positions, asked for by this edit: what of `filled` the order's side holds. A list may lag
   * a fill the stream has just told, and a leg that fired explains a smaller position.
   */
  private held = async (
    entry: string,
    order: PlaceOrderOpts,
    filled: number,
    phase: Phase,
  ): Promise<number | NoPositions> => {
    const market = this.exchange.store.marketsBySymbol[order.symbol]!;
    const side = order.side === OrderSide.Buy ? 'LONG' : 'SHORT';
    let [retried, rechecked] = [false, false];
    for (let looks = 0; looks <= LOOKS; looks++) {
      if (looks > 0) await sleep(LOOK_MS);
      let held: number;
      try {
        const { data } = await this.exchange.xhr.get(ENDPOINTS.ACCOUNT);
        const rows = data?.data?.positions;
        const sized = (row: any) => row?.symbol && ['LONG', 'SHORT'].includes(row.side) && Number(row.size) >= 0;
        if (!Array.isArray(rows) || !rows.every(sized)) throw new Error('unreadable');
        held = rows
          .filter((row: any) => row.symbol === market.id && row.side === side)
          .reduce((sum: number, row: any) => sum + Number(row.size), 0);
      } catch {
        if (retried) return 'couldn’t be read';
        retried = true;
        continue;
      }
      if (held >= subtract(filled, this.closed(entry))) return held;
      const resting = this.resting(entry);
      if (!rechecked && resting.length > 0) {
        rechecked = true;
        for (const leg of resting) await (phase === 'before' ? this.findOut(leg) : this.lookAgain(leg));
        looks = -1;
        continue;
      }
      const age = virtualClock.getCurrentTimeMs() - (this.exchange.streamedAt.get(entry) ?? -Infinity);
      if (age >= POSITION_LAG_MS) return held;
    }
    return 'are still updating';
  };

  /** After the cancel the stream's position is the next best. */
  private heldOrShown = async (
    entry: string,
    order: PlaceOrderOpts,
    filled: number,
    phase: Phase,
  ): Promise<number | NoPositions> => {
    const held = await this.held(entry, order, filled, phase);
    if (typeof held === 'number') return held;
    const opens = order.side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
    const shown = this.exchange.store.positions
      .filter((row) => row.symbol === order.symbol && row.side === opens)
      .reduce((sum, row) => sum + row.contracts, 0);
    return shown > 0 ? shown : held;
  };

  /**
   * The safety net at the end of every edit whose cancel was sent, however it ends: a filled part
   * that is still held must have the resting stop and the take profit the order asks for.
   * Stops the trader placed count too, and what else the trader holds without one is not told.
   */
  tellUncovered = (entry: string, order: PlaceOrderOpts, filled: number) => {
    const edit = this.editing.get(entry)!;
    if (edit.judged || filled <= 0) return;
    edit.judged = true;
    for (const { kind } of this.legsOf(order)) {
      if (!edit.proven.includes(kind)) this.tellUncoveredBy(kind, edit, entry, order, filled);
    }
  };

  private tellUncoveredBy = (kind: Kind, edit: Edit, entry: string, order: PlaceOrderOpts, filled: number) => {
    const { store } = this.exchange;
    const market = store.marketsBySymbol[order.symbol]!;
    // What filled after the last positions read is held too, as far as is known.
    const held = edit.left ? edit.left[0] + subtract(filled, edit.left[1]) : filled;
    const ids = this.kept.map((leg) => leg.id);
    const others = store.orders
      .filter(
        (other) =>
          other.symbol === order.symbol &&
          other.type === kind &&
          other.side !== order.side &&
          other.reduceOnly &&
          !other.id.includes('__') &&
          other.status === OrderStatus.Open &&
          !ids.includes(other.id),
      )
      .reduce((sum, other) => sum + other.remaining, 0);
    const open = Math.min(subtract(held, others), subtract(filled, this.closed(entry)));
    const part = adjust(subtract(open, this.sumOf(entry, kind)?.amount ?? 0), market.precision.amount);
    // A part under the minimum is told where it is found.
    if (part <= (edit.named[kind] ?? 0) || part < market.limits.amount.min) return;
    const [size, name] = [`${part} ${market.base}`, what(kind)];
    this.warn(`${size} of your ${order.symbol} order has filled and has no ${name}. Place a ${name} for ${size}.`);
  };

  private place = async (
    entry: string,
    order: PlaceOrderOpts,
    filled: number,
    held: number,
    phase: Phase,
    only?: Kind,
  ) => {
    const market = this.exchange.store.marketsBySymbol[order.symbol]!;
    const edit = this.editing.get(entry)!;
    let left = held;
    edit.left = [left, filled];
    for (const { kind, trigger, reference } of this.legsOf(order)) {
      if (only && kind !== only) continue;
      const resting = this.resting(entry)
        .filter((leg) => leg.kind === kind && leg.trigger === trigger && leg.reference === reference)
        .reduce((sum, leg) => sum + leg.amount, 0);
      // Everything that filled, was not closed again and has no leg that surely rests. Never more
      // than the position holds: the trader may have closed some of the part.
      const missing = subtract(subtract(filled, this.closed(entry)), resting);
      const amount = adjust(Math.min(missing, subtract(held, resting)), market.precision.amount);
      if (amount <= 0) continue;
      const sent: Leg[] = [];
      try {
        const ids = await this.exchange.placeOrder(
          {
            symbol: order.symbol,
            type: kind,
            side: order.side === OrderSide.Buy ? OrderSide.Sell : OrderSide.Buy,
            amount,
            price: trigger,
            triggerPrice: trigger,
            reduceOnly: true,
            timeInForce: OrderTimeInForce.ImmediateOrCancel,
            slTriggerType: order.slTriggerType,
            tpTriggerType: order.tpTriggerType,
          },
          // Recorded before it is sent: an answer may be lost.
          entry,
          (client, size) => {
            const sentAt = virtualClock.getCurrentTimeMs();
            const leg: Leg = {
              entry,
              symbol: order.symbol,
              kind,
              trigger,
              reference,
              amount: size,
              phase,
              client,
              known: 'maybe',
              sentAt,
            };
            sent.push(leg);
            this.record(leg);
          },
        );
        ids.forEach((id: string, index: number) => {
          if (sent[index]) sent[index]!.id = id;
        });
      } catch (error) {
        const last = sent.at(-1);
        if (!last) {
          if (phase !== 'late') throw error;
          edit.named = { [OrderType.StopLoss]: amount, [OrderType.TakeProfit]: amount };
          const reason = error instanceof Error ? error.message : String(error);
          throw new Error(
            `Your ${order.symbol} order was cancelled and not replaced: ${amount} filled in the meantime and has no stop or take profit (${reason})`,
          );
        }
        edit.named[kind] = last.amount;
        throw this.failed(last, provenRefusal(error));
      }
      for (const leg of sent) {
        const seen = await this.look(ENDPOINTS.CREATE_ORDER, leg.id!, ['resting', 'fired', 'ended']);
        edit.named[kind] = leg.amount;
        if (!seen) throw this.failed(leg);
        if (seen.state === 'ended') throw this.failed(leg, seen.reason);
        leg.known = seen.state === 'fired' ? 'fired' : 'resting';
        edit.named[kind] = 0;
        if (leg.known === 'fired') {
          left = Math.max(0, subtract(left, leg.amount));
          edit.left = [left, filled];
        }
      }
    }
  };

  /** Cancels a leg that became superfluous. False when it may still rest. */
  private remove = async (leg: Leg) => {
    try {
      await this.exchange.unlimitedXHR.post(
        ENDPOINTS.CANCEL_ORDER,
        { id: leg.id },
        { headers: { 'Content-Type': 'application/x-www-form-urlencoded; charset=UTF-8' } },
      );
    } catch {
      // The read below decides.
    }
    const seen = await this.look(ENDPOINTS.CREATE_ORDER, leg.id!, ['ended', 'fired']);
    if (seen) this.forget(leg);
    return Boolean(seen);
  };

  /** Before the cancel: every filled part has its legs, proven, and only those. */
  beforeCancel = async (entry: Order, order: PlaceOrderOpts) => {
    this.editing.set(entry.id, { named: {}, proven: [], judged: false });
    if (entry.filled <= 0 || (!order.stopLoss && !order.takeProfit)) return;
    const { store } = this.exchange;
    const market = store.marketsBySymbol[entry.symbol]!;
    const part = `${entry.filled} ${market.base}`;
    if (entry.filled < market.limits.amount.min) {
      throw new Error(
        `Your ${entry.symbol} order was not changed: the ${part} already filled is too small for its own stop.`,
      );
    }
    for (const leg of this.kept.filter((other) => other.entry === entry.id)) await this.findOut(leg);
    const held = await this.held(entry.id, order, entry.filled, 'before');
    if (typeof held !== 'number') {
      const again = held === 'are still updating' ? ' in a few seconds' : '';
      throw new Error(`Your ${entry.symbol} order was not changed because your positions ${held}. Try again${again}.`);
    }
    await this.place(entry.id, order, entry.filled, held, 'before');
    const now = this.legsOf(order);
    const old = this.resting(entry.id).filter((leg) => {
      const price = now.find(({ kind }) => kind === leg.kind);
      return price && (price.trigger !== leg.trigger || price.reference !== leg.reference);
    });
    for (const leg of old) if (!(await this.remove(leg))) throw new Error(this.removal(leg, false));
  };

  /** After the cancel: what filled in the meantime gets legs of its own. */
  late = async (entry: Order, order: PlaceOrderOpts, part: number, filled: number) => {
    if (!order.stopLoss && !order.takeProfit) return;
    const market = this.exchange.store.marketsBySymbol[entry.symbol]!;
    if (part < market.limits.amount.min) {
      this.warn(this.tooSmall(entry.symbol, part));
      return;
    }
    const held = await this.heldOrShown(entry.id, order, filled, 'late');
    if (typeof held !== 'number') {
      this.editing.get(entry.id)!.named = { [OrderType.StopLoss]: part, [OrderType.TakeProfit]: part };
      throw new Error(
        `Your ${entry.symbol} order was cancelled and not replaced: ${part} filled in the meantime and has no stop or take profit (your positions ${held})`,
      );
    }
    await this.place(entry.id, order, filled, held, 'late');
  };

  /**
   * The order filled whole. That alone does not prove that ApeX made its own legs: a proven one
   * takes the place of ours, and without it `rest`, what filled during the edit, gets one of ours.
   */
  settle = async (entry: Order, order: PlaceOrderOpts, own: Partial<Record<Kind, string>>, rest: number) => {
    const market = this.exchange.store.marketsBySymbol[entry.symbol]!;
    const tooLate: string[] = [];
    for (const { kind, trigger, reference } of this.legsOf(order)) {
      const seen = own[kind]
        ? await this.look(ENDPOINTS.ORDER_BY_CLIENT_ID, own[kind]!, ['resting', 'fired'], OWN_MS)
        : undefined;
      if (seen?.size === entry.amount) {
        this.editing.get(entry.id)!.proven.push(kind);
        if (seen.trigger === trigger && seen.source === sourceOf(kind, reference)) {
          for (const leg of this.resting(entry.id).filter((other) => other.kind === kind)) await this.remove(leg);
          continue;
        }
        // ApeX's own leg has the price or source from before the edit: both stay.
        const ours = this.sumOf(entry.id, kind);
        const too = ours
          ? `, and a separate ${what(kind)} at ${ours.trigger} for ${this.part(ours)} is there too.`
          : '.';
        tooLate.push(
          `Your ${entry.symbol} order filled completely before the change. ApeX’s ${what(kind)} at ${seen.trigger} is still there${too}`,
        );
        this.kept = this.kept.filter((leg) => leg.entry !== entry.id || leg.kind !== kind);
      } else if (rest > 0 && rest < market.limits.amount.min) {
        throw new Error(this.tooSmall(entry.symbol, rest));
      } else if (rest > 0) {
        const held = await this.heldOrShown(entry.id, order, entry.amount, 'whole');
        if (typeof held !== 'number') {
          throw new Error(
            `Your ${entry.symbol} order has filled, but its stop and take profit weren’t confirmed. Check your open orders.`,
          );
        }
        await this.place(entry.id, order, entry.amount, held, 'whole', kind);
      }
    }
    this.tellUncovered(entry.id, order, entry.amount);
    this.tellLeft(entry.id);
    if (tooLate[0]) {
      tooLate.slice(1).forEach(this.warn);
      throw new Error(tooLate[0]);
    }
  };

  /** An order whose cancel ApeX refused; `undefined` when it can't be read. */
  lookAt = (id: string) => this.look(ENDPOINTS.CREATE_ORDER, id, ['resting', 'fired', 'ended']);

  done = (id: string) => this.editing.delete(id);

  /** An order that fills whole outside an edit: only a command may cancel, so the user is told. */
  filled = (id: string) => {
    if (!this.editing.has(id)) this.tellLeft(id);
  };

  /** One sentence for each kind and price that still rests. */
  private tellLeft = (entry: string) => {
    const left: Leg[] = [];
    for (const leg of this.resting(entry)) {
      const same = left.find((other) => other.kind === leg.kind && other.trigger === leg.trigger);
      if (same) same.amount = subtract(same.amount, -leg.amount);
      else left.push({ ...leg });
    }
    left.forEach((leg) => this.warn(this.left(leg)));
    this.kept = this.kept.filter((leg) => leg.entry !== entry);
  };
}
