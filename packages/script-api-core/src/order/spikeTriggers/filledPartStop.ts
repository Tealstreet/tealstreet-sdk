import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { Order } from '@tealstreet/safe-cex/src/types';
import type { SpikeOrders } from './execute';
import type { SpikeText } from './text';

import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { nativeAmountRules } from '../nativeAmountRules';

/** Hyperliquid places an entry's attached stop once the entry fills whole, and drops it when a part-filled one is cancelled. */
const STOP_STARTS_WHEN_WHOLE = new Set<string>(['hyperliquid']);
/** How long a fill may take to show as a position, and a stop answered without an id to show as an order. */
const SHOW_WAIT_MS = 5_000;
const LOOK_EVERY_MS = 250;
const COVER_WITHIN_MS = 12_000;

export const stopStartsOnlyWhenWhole = (exchangeName: string | undefined): boolean =>
  STOP_STARTS_WHEN_WHOLE.has(exchangeName ?? '');

/** An opening limit order as it was sent; sizes are in the venue's native unit. */
export type StoppedEntry = {
  readonly exchange: Exchange;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly size: number;
  readonly stopLoss: number;
};

export type FilledPartStopDeps = {
  readonly orders: Pick<SpikeOrders, 'stop' | 'cancel' | 'describeError' | 'trackWrites'>;
  readonly text: SpikeText;
  /** What the entry's own fills prove, its `size` when whole; undefined when they cannot be read. */
  readonly readFilled: () => Promise<number | undefined>;
  readonly sleep: (ms: number) => Promise<void>;
};

const isEnded = (order: Order) => order.status === OrderStatus.Closed || order.status === OrderStatus.Canceled;

/**
 * Separate reduce-only stops, at the entry's own stop price, for the part of it that filled: where the attached stop
 * does not cover that part (`stopStartsOnlyWhenWhole`). One per entry; it remembers what it covered.
 */
export const createFilledPartStop = (
  { exchange, symbol, side, size: whole, stopLoss }: StoppedEntry,
  deps: FilledPartStopDeps,
) => {
  const ids: string[] = [];
  let covered = 0;
  const market = () => exchange.store.marketsBySymbol?.[symbol];

  const showsWithin = async (shown: () => boolean): Promise<boolean> => {
    for (let waited = 0; ; waited += LOOK_EVERY_MS) {
      if (shown()) return true;
      if (waited >= SHOW_WAIT_MS || exchange.isDisposed) return false;
      await deps.sleep(LOOK_EVERY_MS);
    }
  };

  const openStops = () =>
    exchange.store.orders.filter(
      (row) =>
        row.symbol === symbol &&
        row.side !== side &&
        row.type === OrderType.StopLoss &&
        !isEnded(row) &&
        Math.abs((row.price ?? 0) - stopLoss) <= (market()?.precision.price ?? 0),
    );

  /** Adds a stop for what `filled` holds beyond the ones placed; resolves only once the venue has it, else throws. */
  const cover = async (filled: number): Promise<void> => {
    const listed = market();
    if (!listed) throw new Error(deps.text('trade.spike-reason-no-market', 'The market is not loaded'));
    const size = filled - covered;
    if (size <= nativeAmountRules(listed, exchange.name).step / 2) return;
    const held = side === OrderSide.Buy ? 'long' : 'short';
    const isHeld = () =>
      (exchange.store.positions ?? []).some((row) => row.symbol === symbol && row.side === held && row.contracts > 0);
    if (!(await showsWithin(isHeld)))
      throw new Error(
        deps.text('trade.filled-part-stop-no-position', 'The filled part does not show as a position yet'),
      );
    const before = new Set(openStops().map((row) => row.id));
    const closing = side === OrderSide.Buy ? OrderSide.Sell : OrderSide.Buy;
    const answered = await deps.orders.stop(symbol, closing, stopLoss, size);
    const placed = () => openStops().filter((row) => !before.has(row.id));
    if (answered.length === 0 && !(await showsWithin(() => placed().length > 0)))
      throw new Error(deps.text('trade.filled-part-stop-unconfirmed', 'The exchange did not confirm the stop'));
    ids.push(...(answered.length > 0 ? answered : placed().map((row) => row.id)));
    covered = filled;
  };

  const tracked =
    <Args extends unknown[], T>(run: (...args: Args) => Promise<T>) =>
    (...args: Args): Promise<T> =>
      deps.orders.trackWrites ? deps.orders.trackWrites(() => run(...args)) : run(...args);

  return {
    cover: tracked(cover),
    covered: () => covered,
    /**
     * Covers all that filled, reading again until nothing more did. An answer means the entry must not be cancelled:
     * what filled (undefined when unread) and why its stop is missing.
     */
    coverBeforeCancel: tracked(async (): Promise<{ readonly filled?: number; readonly reason: string } | undefined> => {
      const startedAt = Date.now();
      for (;;) {
        const filled = await deps.readFilled();
        if (filled === undefined)
          return { reason: deps.text('trade.filled-part-stop-unread', 'What filled could not be read') };
        // its own stop is live once it is whole
        if (filled === whole) return undefined;
        const before = covered;
        try {
          await cover(filled);
        } catch (error) {
          return { filled, reason: deps.orders.describeError(error).reason };
        }
        if (covered === before) return undefined;
        if (Date.now() - startedAt > COVER_WITHIN_MS)
          return {
            filled,
            reason: deps.text(
              'trade.filled-part-stop-still-filling',
              'The order kept filling while its stop was being placed',
            ),
          };
      }
    }),
    /** The entry filled whole: the separate stops go once its own stop shows. */
    dropOnceWhole: tracked(async (): Promise<void> => {
      if (ids.length === 0) return;
      const contractSize = market()?.contractSize || 1;
      const ownStop = () => openStops().some((row) => !ids.includes(row.id) && row.amount * contractSize >= whole);
      if (!(await showsWithin(ownStop))) return;
      const rows = openStops().filter((row) => ids.includes(row.id));
      if (rows.length > 0) await deps.orders.cancel(rows).catch(() => undefined);
    }),
  };
};
