import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { Execution, Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type { SpikeAction, SpikeActionResult, SpikeCancelStep, SpikeSendStep } from './engine';
import type { SpikeText } from './text';

import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { closeOrdersLeftBy } from '../attachedLegs';
import { nativeAmountRules } from '../nativeAmountRules';
import { sideOpen } from '../positionSideOpen';
import { nativePositionSize } from '../positionSizing';
import { createFilledPartStop, stopStartsOnlyWhenWhole } from './filledPartStop';
import { awaitCancelSettled, readOrderFills } from './settle';
import { englishText } from './text';

/** Waits between looks at a market order's fills, inside the 30 s the engine gives an answer. */
const MARKET_FILL_LOOKS_MS = [250, 500, 1_000, 2_000, 3_000, 5_000, 6_000, 6_000] as const;
/** Two reads this far apart that agree are the order's final fill. */
const FILL_RECHECK_MS = 1_000;
const RESTING_LOOK_MS = 1_000;
/** A flat position must show within this for its leftover stops to go; past it they stay. */
const FLAT_WAIT_MS = 10_000;
/** What a sent step left behind after its answer: a full close's stops, still open with the side not proven flat. */
export type SpikeSendEnd = 'stopsLeft' | void;

export type SpikeAnswer = (id: number, result: SpikeActionResult) => void;

/** What the venue answered; `sent` is the size that went after the host's own gates, in native units. */
export type SpikeSent = { readonly ids: readonly string[]; readonly sent: number; readonly stopLoss?: number };

export type SpikeCloseAction = SpikeAction & { readonly kind: 'close' };

/** The host's own order path: every method goes through the gates an order the trader sends goes through. */
export interface SpikeOrders {
  readonly market: (action: SpikeAction, ruleId: string) => Promise<SpikeSent>;
  /** Good-till-cancel. `stopLoss` is the price it carried, its own or the max loss gate's. */
  readonly limit: (action: SpikeAction, price: number) => Promise<SpikeSent>;
  /** A sized reduce-only stop loss. */
  readonly stop: (symbol: string, side: OrderSide, price: number, amount: number) => Promise<readonly string[]>;
  readonly cancel: (orders: readonly Order[]) => Promise<unknown>;
  /**
   * Starts a reduce-only chase that ends with `chaser:complete` naming `job`. Answers `claimed` when `events` will say
   * whether it runs, `started` when it already does.
   */
  readonly startChase: (
    action: SpikeAction,
    job: string,
    events: { readonly onConfirmed: () => void; readonly onUnconfirmed: () => void },
  ) => Promise<'started' | 'claimed'>;
  /** False when the chase cannot be told apart, so it was not stopped. */
  readonly stopChase: (job: string) => boolean;
  /** The chase is over, unknown or left behind: whatever still watches its start can stop. Called once per chase. */
  readonly releaseChase?: (job: string) => void;
  /** Runs a stop's placing and its confirmation as one write, for a host that must not end between them. */
  readonly trackWrites?: <T>(run: () => Promise<T>) => Promise<T>;
  /** Why this market or account takes no order now. */
  readonly refusal: (action: SpikeAction, market: Market) => string | undefined;
  /** A position lock made since the firing was planned. */
  readonly closeRefusal: (action: SpikeCloseAction, position: Position) => string | undefined;
  readonly describeError: (error: unknown) => { readonly reason: string; readonly mayHaveTakenEffect: boolean };
}

export interface SpikeExecutorDeps {
  readonly text: SpikeText;
  readonly newJob: () => string;
  readonly readOrderFills: (engine: Exchange, order: Pick<Order, 'id' | 'symbol'>) => Promise<Execution[] | undefined>;
  readonly awaitCancelSettled: typeof awaitCancelSettled;
  readonly sleep: (ms: number) => Promise<void>;
}

const defaultDeps: SpikeExecutorDeps = {
  text: englishText,
  newJob: () => `SPK-${crypto.randomUUID()}`,
  readOrderFills,
  awaitCancelSettled,
  sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
};

const isEnded = (order: Order | undefined) =>
  order?.status === OrderStatus.Closed || order?.status === OrderStatus.Canceled;

/** Fill quantities are in base units; the engine counts the venue's own. */
const nativeFilled = (fills: readonly Execution[], market: Market): number => {
  const contractSize = market.contractSize || 1;
  return fills.reduce((sum, { qty, price }) => sum + (market.isInverse ? qty * price : qty) / contractSize, 0);
};

type RestingLimit = SpikeSent & { readonly action: SpikeAction };

/**
 * Runs the engine's orders on one account through the host's own order path, so the max loss gate, Auto SL and the
 * order audit apply unchanged. It answers only what the venue proved: a fill comes from the order's own fills.
 */
export const createSpikeExecutor = (
  exchange: Exchange,
  orders: SpikeOrders,
  answer: SpikeAnswer,
  overrides: Partial<SpikeExecutorDeps> = {},
) => {
  const deps = { ...defaultDeps, ...overrides };
  const { text } = deps;
  let disposed = false;
  const current = { isCurrent: () => !disposed && !exchange.isDisposed };
  /** Limits being watched, by the engine's order id; a cancel takes its order over from the watch. */
  const resting = new Map<number, RestingLimit>();
  /** Chases by the completion id they were started with. */
  const chases = new Map<string, () => void>();

  const failure = (error: unknown): SpikeActionResult => {
    const { reason, mayHaveTakenEffect } = orders.describeError(error);
    return { kind: mayHaveTakenEffect ? 'unknown' : 'refused', reason };
  };
  const say: SpikeAnswer = (id, result) => {
    if (!disposed) answer(id, result);
  };
  const marketOf = (symbol: string) => exchange.store.marketsBySymbol?.[symbol];
  const rowOf = (id: string) => exchange.store.orders.find((order) => order.id === id);

  /** The orders' proven fill in native units, `sent` itself when within half a lot of it. */
  const readFilled = async (symbol: string, ids: readonly string[], sent: number): Promise<number | undefined> => {
    const market = marketOf(symbol);
    if (!market) return undefined;
    let filled = 0;
    for (const id of ids) {
      const fills = await deps.readOrderFills(exchange, { id, symbol });
      if (!fills) return undefined;
      filled += nativeFilled(fills, market);
    }
    return Math.abs(filled - sent) <= nativeAmountRules(market, exchange.name).step / 2 ? sent : filled;
  };

  /** An ended order's fill: whole at once, or a part two reads agree on. */
  const readFinalFilled = async (symbol: string, ids: readonly string[], sent: number) => {
    const first = await readFilled(symbol, ids, sent);
    if (first === undefined || first === sent) return first;
    await deps.sleep(FILL_RECHECK_MS);
    const second = await readFilled(symbol, ids, sent);
    return second === first || second === sent ? second : undefined;
  };

  const proveMarketFill = async (symbol: string, ids: readonly string[], sent: number): Promise<number | undefined> => {
    let previous: number | undefined;
    for (const [look, wait] of MARKET_FILL_LOOKS_MS.entries()) {
      await deps.sleep(wait);
      if (disposed) return undefined;
      const filled = await readFilled(symbol, ids, sent);
      if (filled === sent) return sent;
      const agrees = filled !== undefined && filled === previous && wait >= FILL_RECHECK_MS;
      // nothing filled is only final once the venue shows every order ended; a late first fill reads the same
      if (agrees && (filled > 0 ? look >= 3 : ids.every((id) => isEnded(rowOf(id))))) return filled;
      previous = filled;
    }
    return undefined;
  };

  /** A rule's full close removes the side's stops only once a current list proves it flat; a missing row is no proof. */
  const clearStopsOnceFlat = async (action: SpikeCloseAction, leftover: readonly Order[]): Promise<SpikeSendEnd> => {
    const stillOpen = () => leftover.filter((order) => rowOf(order.id)?.status === OrderStatus.Open);
    for (let waited = 0; ; waited += RESTING_LOOK_MS) {
      if (!current.isCurrent()) return;
      if (sideOpen(exchange, action.symbol, action.positionSide) === false) {
        const open = stillOpen();
        if (open.length > 0) await orders.cancel(open).catch(() => undefined);
        return;
      }
      if (waited >= FLAT_WAIT_MS) return stillOpen().length > 0 ? 'stopsLeft' : undefined;
      await deps.sleep(RESTING_LOOK_MS);
    }
  };

  /** Undefined for an order that may go; a close needs its position, unlocked, at the moment it is sent. */
  const closeRefusal = (action: SpikeAction): SpikeActionResult | undefined => {
    if (action.kind !== 'close') return undefined;
    const position = legOf(action);
    const reason = position
      ? orders.closeRefusal(action, position)
      : text('trade.spike-reason-no-position', 'There is no open position to close');
    return reason === undefined ? undefined : { kind: 'refused', reason };
  };

  const legOf = (action: SpikeCloseAction) =>
    exchange.store.positions?.find((row) => row.symbol === action.symbol && row.side === action.positionSide);

  const sendMarket = async (id: number, action: SpikeAction, ruleId: string): Promise<SpikeSendEnd> => {
    const { symbol, size, side } = action;
    const leg = action.kind === 'close' ? legOf(action) : undefined;
    const market = marketOf(symbol);
    const whole = leg && market ? nativePositionSize(leg, market) : null;
    const leftover = whole != null && size >= whole ? closeOrdersLeftBy(exchange.store.orders, symbol, side) : [];
    const refused = closeRefusal(action);
    if (refused) return say(id, refused);
    const { ids, sent } = await orders.market(action, ruleId);
    if (ids.length === 0) return say(id, { kind: 'unknown' });
    const filled = await proveMarketFill(symbol, ids, sent);
    say(id, { kind: 'placed', orderIds: ids, sent, ...(filled === undefined ? {} : { filled }) });
    if (action.kind === 'close' && leftover.length > 0 && filled === sent) return clearStopsOnceFlat(action, leftover);
  };

  /** Reports a limit that ends by itself; the engine asks for the cancel when its time is up. */
  const watchResting = async (id: number) => {
    for (;;) {
      await deps.sleep(RESTING_LOOK_MS);
      const watched = resting.get(id);
      if (disposed || !watched) return;
      const rows = watched.ids.map(rowOf);
      if (rows.some((row) => row && !isEnded(row))) continue;
      const filled = await readFinalFilled(watched.action.symbol, watched.ids, watched.sent);
      if (resting.get(id) !== watched) return;
      // a missing row is not an ended order: only its whole fill, or a row the venue ended, is
      if (filled === watched.sent || (filled !== undefined && rows.every(isEnded))) {
        resting.delete(id);
        return say(id, { kind: 'ended', filled });
      }
    }
  };

  const sendLimit = async (id: number, action: SpikeAction, price: number) => {
    const refused = closeRefusal(action);
    if (refused) return say(id, refused);
    const sent = await orders.limit(action, price);
    if (sent.ids.length === 0) return say(id, { kind: 'unknown' });
    resting.set(id, { ...sent, action });
    say(id, { kind: 'placed', orderIds: sent.ids, sent: sent.sent });
    await watchResting(id);
  };

  const sendChase = async (id: number, action: SpikeAction) => {
    if (action.kind === 'open')
      return say(id, {
        kind: 'refused',
        reason: text('trade.spike-reason-opening-chase', 'A chase cannot open a position from a rule'),
      });
    const refused = closeRefusal(action);
    if (refused) return say(id, refused);
    const job = deps.newJob();
    let started = false;
    let settled = false;
    const start = () => {
      if (started || settled) return;
      started = true;
      say(id, { kind: 'chaseStarted', job, sent: action.size });
    };
    const onComplete = (event?: { clientId?: string; filled?: number; stopReason?: string }) => {
      if (event?.clientId !== job) return;
      start();
      end();
      const reason = event.stopReason ? orders.describeError(new Error(event.stopReason)).reason : '';
      say(id, { kind: 'ended', filled: event.filled ?? 0, ...(reason ? { reason } : {}) });
    };
    const end = () => {
      exchange.emitter.off('chaser:complete', onComplete);
      if (chases.delete(job)) orders.releaseChase?.(job);
    };
    chases.set(job, end);
    exchange.emitter.on('chaser:complete', onComplete);
    const onUnconfirmed = () => {
      if (started) return;
      settled = true;
      end();
      say(id, { kind: 'unknown' });
    };
    try {
      if ((await orders.startChase(action, job, { onConfirmed: start, onUnconfirmed })) === 'started') start();
    } catch (error) {
      end();
      throw error;
    }
  };

  const cancelResting = async (id: number, orderIds: readonly string[], limit?: RestingLimit) => {
    if (!limit) return say(id, { kind: 'unknown' });
    const { action, sent, stopLoss } = limit;
    const { symbol } = action;
    const separate =
      action.kind === 'open' && stopLoss && stopStartsOnlyWhenWhole(exchange.name)
        ? createFilledPartStop(
            { exchange, symbol, side: action.side as OrderSide, size: sent, stopLoss },
            { orders, text, sleep: deps.sleep, readFilled: () => readFilled(symbol, limit.ids, sent) },
          )
        : undefined;
    const mustStay = await separate?.coverBeforeCancel();
    if (mustStay)
      return say(
        id,
        mustStay.filled === undefined
          ? { kind: 'unknown', reason: mustStay.reason }
          : { kind: 'kept', filled: mustStay.filled, reason: mustStay.reason },
      );
    const rows = orderIds.map(
      (orderId) => rowOf(orderId) ?? ({ id: orderId, symbol, side: action.side, type: OrderType.Limit } as Order),
    );
    const open = rows.filter((order) => !isEnded(order));
    let refusal: unknown;
    if (open.length > 0) await orders.cancel(open).catch((error: unknown) => (refusal = error));
    for (const order of open) {
      const settled = await deps.awaitCancelSettled(current, exchange, order);
      if (settled.kind === 'stillOpen' || settled.kind === 'accountChanged') return say(id, { kind: 'unknown' });
    }
    const filled = await readFinalFilled(symbol, orderIds, sent);
    // a refused cancel of an order no row shows ended proves nothing, unless it had filled whole
    const proven = refusal === undefined || filled === sent || orderIds.every((orderId) => isEnded(rowOf(orderId)));
    if (filled === undefined || !proven) return say(id, { kind: 'unknown' });
    if (!separate) return say(id, { kind: 'ended', filled });
    if (filled === sent) {
      say(id, { kind: 'ended', filled });
      return separate.dropOnceWhole();
    }
    // filled in the moment the cancel took: its own stop is gone by now
    const late = await separate.cover(filled).then(
      () => undefined,
      () => filled - separate.covered(),
    );
    say(id, { kind: 'ended', filled, ...(late === undefined ? {} : { unprotected: late }) });
  };

  // its own `chaser:complete` answers with what filled
  const stopChase = async (id: number, job: string) => {
    if (chases.has(job) && !orders.stopChase(job)) say(id, { kind: 'unknown' });
  };

  return {
    send: ({ id, ruleId, action }: SpikeSendStep): Promise<SpikeSendEnd> => {
      const market = marketOf(action.symbol);
      const blocked = market && orders.refusal(action, market);
      if (!market || blocked) {
        say(id, {
          kind: 'refused',
          reason: blocked ?? text('trade.spike-reason-no-market', 'The market is not loaded'),
        });
        return Promise.resolve();
      }
      const { execution } = action;
      const run: Promise<SpikeSendEnd> =
        execution.style === 'market'
          ? sendMarket(id, action, ruleId)
          : execution.style === 'chase'
            ? sendChase(id, action)
            : sendLimit(id, action, execution.price);
      return run.catch((error: unknown) => say(id, failure(error)));
    },
    cancel: ({ id, target }: SpikeCancelStep): Promise<void> => {
      if (target.kind === 'chase') return stopChase(id, target.job);
      const watched = resting.get(id);
      resting.delete(id);
      return cancelResting(id, target.orderIds, watched).catch(() => say(id, { kind: 'unknown' }));
    },
    dispose: () => {
      disposed = true;
      for (const end of [...chases.values()]) end();
      resting.clear();
    },
  };
};

export type SpikeExecutor = ReturnType<typeof createSpikeExecutor>;
