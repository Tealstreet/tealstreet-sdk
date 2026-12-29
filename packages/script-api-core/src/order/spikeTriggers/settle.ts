import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { Execution, Order } from '@tealstreet/safe-cex/src/types';

import { OrderStatus } from '@tealstreet/safe-cex/src/types';

/** The venue gets this long to show the cancel before we stop waiting. */
export const CANCEL_CONFIRM_WINDOW_MS = 10_000;
/** Watched at least this long past the ack, so a venue's own terminal update can replace the ack's row. */
export const CANCEL_SETTLE_MS = 3_000;
/** When the source is asked to re-read the symbol's orders, measured from the ack. */
const REFRESH_ASKS_MS = [0, 3_000] as const;
/** One fill read; past it the fill is unproven. */
export const FILL_READ_DEADLINE_MS = 10_000;
const LOOK_EVERY_MS = 250;
/** One snapshot without the order can race a fill; two distinct ones are the chaser's own rule. */
const ABSENT_SNAPSHOTS_TO_CONFIRM = 2;
/** A full page may be missing some fills. */
const FILLS_PAGE = 1_000;

export type SettleClock = { readonly now: () => number; readonly sleep: (ms: number) => Promise<void> };
const systemClock: SettleClock = {
  now: () => Date.now(),
  sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
};
/** A host with a per-exchange floor on history reads passes its queue. */
export type PacedRead = <T>(exchangeName: string, run: () => Promise<T>) => Promise<T>;
const unpaced: PacedRead = (_exchangeName, run) => run();

/** Rust engines can re-read a symbol's orders; others answer nothing. */
type RefreshableEngine = { refreshAccountOrders?: (symbols?: string[]) => Promise<void> };

export type CancelSettlement =
  { kind: 'cancelled'; latest: Order } | { kind: 'closed' } | { kind: 'stillOpen' } | { kind: 'accountChanged' };

/**
 * Watch the store until the cancel has settled there - a Canceled row, or the
 * row confirmed gone - and at least `CANCEL_SETTLE_MS` has passed, keeping
 * the LATEST row. A Closed row at any point means it filled.
 */
export const awaitCancelSettled = async (
  binding: { readonly isCurrent: () => boolean },
  engine: Exchange,
  original: Order,
  deps: SettleClock = systemClock,
): Promise<CancelSettlement> => {
  const started = deps.now();
  let latest = original;
  let lastOrders: readonly Order[] | undefined;
  let absentSnapshots = 0;
  let asked = 0;
  for (;;) {
    if (!binding.isCurrent()) return { kind: 'accountChanged' };
    const orders = engine.store.orders;
    const row = orders.find((candidate) => candidate.id === original.id);
    if (row) {
      latest = row;
      absentSnapshots = 0;
      if (row.status === OrderStatus.Closed) return { kind: 'closed' };
    } else if (orders !== lastOrders) {
      absentSnapshots += 1;
    }
    lastOrders = orders;
    const elapsed = deps.now() - started;
    if (asked < REFRESH_ASKS_MS.length && elapsed >= REFRESH_ASKS_MS[asked]) {
      asked += 1;
      void (engine as RefreshableEngine).refreshAccountOrders?.([original.symbol]).catch(() => undefined);
    }
    const settled = row ? row.status === OrderStatus.Canceled : absentSnapshots >= ABSENT_SNAPSHOTS_TO_CONFIRM;
    if (settled && elapsed >= CANCEL_SETTLE_MS) return { kind: 'cancelled', latest };
    if (elapsed >= CANCEL_CONFIRM_WINDOW_MS) {
      return row && row.status !== OrderStatus.Canceled ? { kind: 'stillOpen' } : { kind: 'cancelled', latest };
    }
    await deps.sleep(LOOK_EVERY_MS);
  }
};

/** A read of the open orders that has not landed by then proves nothing. */
const ORDERS_READ_WAIT_MS = 10_000;

/** Rust engines can say when a read asked for now is what the store holds; the others cannot be asked. */
type OrdersReadEngine = {
  requestOrdersRead?: (symbols: string[]) => Promise<string>;
  store: { hasOrdersReadCover?: (symbol: string, token: string) => boolean };
};

/** Has the venue list the symbol's open orders again: true once `store.orders` holds the answer to this very read. */
export const readOrdersAgain = async (
  exchange: Exchange,
  symbol: string,
  { sleep, isCurrent }: Pick<SettleClock, 'sleep'> & { readonly isCurrent: () => boolean },
): Promise<boolean> => {
  const engine = exchange as unknown as OrdersReadEngine;
  if (!engine.requestOrdersRead || !engine.store.hasOrdersReadCover) return false;
  let token: string | undefined;
  let failed = false;
  void engine.requestOrdersRead([symbol]).then(
    (answered) => (token = answered),
    () => (failed = true),
  );
  for (let waited = 0; waited <= ORDERS_READ_WAIT_MS && !failed && isCurrent(); waited += LOOK_EVERY_MS) {
    if (token !== undefined && engine.store.hasOrdersReadCover(symbol, token)) return true;
    await sleep(LOOK_EVERY_MS);
  }
  return false;
};

/**
 * The order's fills as the venue reports them, or undefined when the venue
 * cannot say: no fill history, a failed read, or a full page that may be
 * missing fills. Never a guess.
 */
export const readOrderFills = async (
  engine: Exchange,
  order: Pick<Order, 'id' | 'symbol'>,
  { runPaced, sleep }: { readonly runPaced?: PacedRead; readonly sleep?: SettleClock['sleep'] } = {},
): Promise<Execution[] | undefined> => {
  if (!engine.capabilities?.fillHistory) return undefined;
  try {
    // a read that never answers proves nothing
    const fills = await Promise.race([
      (runPaced ?? unpaced)(engine.name, () =>
        engine.fetchHistoricalFills({ symbol: order.symbol, orderId: order.id, limit: FILLS_PAGE }),
      ),
      (sleep ?? systemClock.sleep)(FILL_READ_DEADLINE_MS).then(() => undefined),
    ]);
    if (fills === undefined || fills.length >= FILLS_PAGE) return undefined;
    return fills.filter((fill) => fill.orderId === order.id);
  } catch {
    return undefined;
  }
};
