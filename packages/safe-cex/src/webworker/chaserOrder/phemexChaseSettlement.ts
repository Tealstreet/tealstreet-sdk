import { sleep } from '@tealstreet/sleep/src/sleep';

import { isPhemexTradingCapacityRefusal } from '../../commandOutcome';
import { Order, OrderStatus, OrderType } from '../../types';
import { adjust } from '../../utils/safe-math';
import { isUnknownOutcome } from '../../utils/unknownSendOutcome';
import { ChaserOrderInstance } from './ChaserOrderInstance';

const CANCEL_SETTLEMENT_DELAYS_MS = [0, 250, 1_000, 3_000];

export function phemexTerminalFill(order: Order | undefined): number | undefined {
  if (order?.type !== OrderType.Limit || ![OrderStatus.Closed, OrderStatus.Canceled].includes(order.status)) return;
  const filled = order.extra?.filledInPlacementUnits;
  if (filled === undefined || !Number.isFinite(filled) || filled < 0 || filled < order.filled || filled > order.amount) return;
  if (order.status === OrderStatus.Closed && filled !== order.amount) return;
  return filled;
}

/** The remaining size rounded down to the step, or 0 when it is below the exchange minimum. */
export function phemexChaseQuantity(instance: ChaserOrderInstance): number {
  const { exchange, remainingSize, options } = instance;
  const market = exchange.store.marketsBySymbol[options.symbol];
  const step = market?.precision.amount;
  if (!step || !Number.isFinite(step) || step <= 0 || !Number.isFinite(remainingSize) || remainingSize <= 0) return 0;
  const nearest = adjust(remainingSize, step);
  const tolerance = Math.min(step * 1e-8, options.size * Number.EPSILON * 4);
  const amount = nearest > remainingSize + tolerance ? adjust(nearest - step, step) : nearest;
  // Above the per-order maximum the exchange adapter splits it, as for every other chase.
  return amount >= market.limits.amount.min ? amount : 0;
}

type CancelOrders = (orders: Order[]) => Promise<void>;

/** One chase's proof of what its Phemex orders filled, shared by repricing, STOP and TWAP deadlines. */
export class PhemexChaseSettlement {
  clientOrderId?: string;
  placementUnknown = false;
  placementRefused = false;
  cancelUnconfirmed = false;
  stoppedExternally = false;
  /** Orders the user was already told may still be open. */
  readonly reportedOpen = new Set<string>();
  private readonly cancellations = new Map<string, Promise<boolean>>();

  pendingCancel(orderId: string): Promise<boolean> | undefined {
    return this.cancellations.get(orderId);
  }

  async pendingCancels(): Promise<void> {
    await Promise.allSettled(this.cancellations.values());
  }

  /**
   * Cancels what is not already being cancelled in one request. Resolves true once every order's
   * final fills are counted, and rejects when a cancel failed. A capacity refusal or a cancel whose
   * outcome is unknown is never resent.
   */
  async cancel(instance: ChaserOrderInstance, orderIds: string[], cancelOrders: CancelOrders): Promise<boolean> {
    const { exchange } = instance;
    const { symbol } = instance.options;
    if (exchange.isDisposed) return false;
    const unsent = orderIds.filter((id) => !this.cancellations.has(id));
    const open = unsent.filter((id) => !this.recordFinalFill(instance, id, this.stored(instance, id)));
    let start!: (request: Promise<void>) => void;
    const request = new Promise<void>((resolve) => {
      start = resolve;
    });
    // Registered before the send, whose own events can ask for the same cancel.
    for (const id of unsent) {
      const settlement = open.includes(id) ? this.awaitFinalFill(instance, id, request) : Promise.resolve(true);
      this.cancellations.set(
        id,
        settlement.catch((error) => {
          if (!isPhemexTradingCapacityRefusal(error) && !isUnknownOutcome(error)) this.cancellations.delete(id);
          throw error;
        }),
      );
    }
    const settlements = orderIds.map((id) => this.cancellations.get(id)!);
    start(
      open.length
        ? cancelOrders(open.map((id) => this.stored(instance, id) ?? ({ id, symbol } as Order)))
        : Promise.resolve(),
    );
    return (await Promise.all(settlements)).every(Boolean);
  }

  private stored(instance: ChaserOrderInstance, orderId: string) {
    const { exchange, options } = instance;
    return exchange.store.orders.find((order) => order.id === orderId && order.symbol === options.symbol);
  }

  private recordFinalFill(instance: ChaserOrderInstance, orderId: string, order: Order | undefined): boolean {
    const filled = phemexTerminalFill(order);
    if (filled === undefined || (this.stored(instance, orderId)?.filled ?? 0) > filled) return false;
    instance.setFilledAmount(orderId, filled);
    return true;
  }

  private async awaitFinalFill(
    instance: ChaserOrderInstance,
    orderId: string,
    request: Promise<void>,
  ): Promise<boolean> {
    const { exchange } = instance;
    const { symbol } = instance.options;
    // Split orders each carry their own ID, seen only on their stored rows.
    let clientOrderId = this.stored(instance, orderId)?.clientOrderId ?? this.clientOrderId;
    let unanswered: unknown;
    try {
      await request;
    } catch (error) {
      if (this.recordFinalFill(instance, orderId, this.stored(instance, orderId))) return true;
      if (!isUnknownOutcome(error)) throw error;
      unanswered = error;
    }

    for (const delay of CANCEL_SETTLEMENT_DELAYS_MS) {
      if (delay) await sleep(delay);
      if (exchange.isDisposed) return false;
      exchange.syncAccountState?.();
      if (this.recordFinalFill(instance, orderId, this.stored(instance, orderId))) return true;
      // Nothing is sized after a STOP or disconnect, so neither waits for the fills.
      if (this.stoppedExternally) break;
      clientOrderId ??= this.stored(instance, orderId)?.clientOrderId;
      if (!clientOrderId) continue;
      try {
        const result = await exchange.findOrderByClientOrderId(symbol, clientOrderId);
        if (exchange.isDisposed) return false;
        // An unfilled ended row proves nothing about a lost send, but this order's ID is known.
        const order = result.found ? result.order : result.ended;
        if (order?.id === orderId && order.symbol === symbol && this.recordFinalFill(instance, orderId, order)) {
          return true;
        }
      } catch {
        // A failed read leaves settlement unknown. Recheck the store and history.
      }
    }
    if (unanswered) throw unanswered;
    return false;
  }
}
