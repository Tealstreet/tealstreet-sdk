import { sleep } from '@tealstreet/sleep/src/sleep';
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

export function phemexChaseQuantity(instance: ChaserOrderInstance): number {
  const { exchange, remainingSize, options } = instance;
  const market = exchange.store.marketsBySymbol[options.symbol];
  const step = market?.precision.amount;
  if (!step || !Number.isFinite(step) || step <= 0 || !Number.isFinite(remainingSize) || remainingSize <= 0) return 0;
  const nearest = adjust(remainingSize, step);
  const tolerance = Math.min(step * 1e-8, options.size * Number.EPSILON * 4);
  const amount = nearest > remainingSize + tolerance ? adjust(nearest - step, step) : nearest;
  // A single lot avoids the venue's split-order rounding.
  return amount >= market.limits.amount.min && amount <= market.limits.amount.max ? amount : 0;
}

export class PhemexChaseSettlement {
  placement?: Promise<string[]>;
  clientOrderId?: string;
  placementUnknown = false;
  cancelUnconfirmed = false;
  stoppedExternally = false;
  cleanup?: Promise<void>;
  private cancellations = new Map<string, Promise<boolean>>();

  cancel(instance: ChaserOrderInstance, orderId: string): Promise<boolean> {
    const existing = this.cancellations.get(orderId);
    if (existing) return existing;
    const settlement = this.cancelAndReadFills(instance, orderId);
    this.cancellations.set(orderId, settlement);
    return settlement;
  }

  private async cancelAndReadFills(instance: ChaserOrderInstance, orderId: string): Promise<boolean> {
    const { exchange } = instance;
    const { symbol } = instance.options;
    const clientOrderId = this.clientOrderId;
    const stored = () => exchange.store.orders.find((order) => order.id === orderId && order.symbol === symbol);
    const record = (order: Order | undefined) => {
      const filled = phemexTerminalFill(order);
      if (filled === undefined) return false;
      if ((stored()?.filled ?? 0) > filled) return false;
      instance.setFilledAmount(orderId, filled);
      return true;
    };

    if (exchange.isDisposed) return false;
    const order = stored();
    if (record(order)) return true;
    if (order?.status !== OrderStatus.Canceled && order?.status !== OrderStatus.Closed) {
      try {
        await exchange.cancelOrders([order ?? ({ id: orderId, symbol } as Order)]);
      } catch (error) {
        if (!isUnknownOutcome(error)) throw error;
      }
    }

    for (const delay of CANCEL_SETTLEMENT_DELAYS_MS) {
      if (delay) await sleep(delay);
      if (exchange.isDisposed) return false;
      exchange.syncAccountState?.();
      if (record(stored())) return true;
      if (!clientOrderId) continue;
      try {
        const result = await exchange.findOrderByClientOrderId(symbol, clientOrderId);
        if (exchange.isDisposed) return false;
        if (result.found && result.order.id === orderId && result.order.symbol === symbol && record(result.order)) {
          return true;
        }
      } catch {
        // A failed read leaves settlement unknown. Recheck the store and history.
      }
    }
    return false;
  }
}
