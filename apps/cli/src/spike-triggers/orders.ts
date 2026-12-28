import type { ExchangeLike, PreprocessStore } from '@tealstreet/cli-core';
import type { ExchangeName, OrderSide, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { SpikeAction } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { SpikeOrders, SpikeSent } from '@tealstreet/script-api-core/src/order/spikeTriggers/execute';

import { cliOrderAsSent, mayHaveTakenEffect } from '@tealstreet/cli-core/src/order/enforcedRisk/gate';
import { accountHealthRefusal, checkBudget, enforceFatfinger } from '@tealstreet/cli-core/src/order/openingGuards';
import { prepareCliOrder } from '@tealstreet/cli-core/src/order/prepareCliOrder';
import { startCliChase } from '@tealstreet/cli-core/src/order/startCliChase';
import { tradfiPreflightMessage } from '@tealstreet/safe-cex/src/instrument-class/describe';
import { classifyMarket } from '@tealstreet/safe-cex/src/instrument-class/resolve';
import { OrderTimeInForce, OrderType } from '@tealstreet/safe-cex/src/types';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { recordSpikeEvent } from '../audit-log';
import { describeCause } from '../error-cause';

const notSent = (error: unknown): Error =>
  Object.assign(new Error(describeCause(error), { cause: error }), { outcome: 'notSent' });

export interface SpikeOrdersHost {
  readonly account: string;
  readonly exchange: ExchangeLike;
  readonly limits: PreprocessStore;
  readonly simulating: () => boolean;
  /** Whether Auto SL keeps a stop on this side of the symbol: without it nothing opens. */
  readonly autoStopActive: (symbol: string, side: 'long' | 'short') => boolean;
  readonly isLocked: (symbol: string, side: 'long' | 'short') => boolean;
  readonly notice: (text: string) => void;
}

/** A spike rule's orders through the path a typed command takes: the same rounding, limits, max loss gate and audit. */
export const createCliSpikeOrders = ({
  account,
  exchange,
  limits,
  simulating,
  autoStopActive,
  isLocked,
  notice,
}: SpikeOrdersHost): SpikeOrders => {
  /** Chase ids by the job the executor knows them as. */
  const chases = new Map<string, string>();

  const refuseSimulated = () => {
    if (simulating()) throw notSent(new Error('Simulation is on, so nothing is sent'));
  };

  const audited = async <T>(summary: string, idsOf: (result: T) => readonly string[], run: () => Promise<T>) => {
    try {
      const result = await run();
      recordSpikeEvent(account, summary, { orderIds: [...idsOf(result)] });
      return result;
    } catch (error) {
      recordSpikeEvent(account, summary, { ok: false, error: describeCause(error) });
      throw error;
    }
  };

  const send = async (opts: PlaceOrderOpts): Promise<SpikeSent> => {
    refuseSimulated();
    let prepared: PlaceOrderOpts;
    let notional = 0;
    try {
      exchange.syncAccountState?.();
      if (!opts.reduceOnly) {
        enforceFatfinger(limits, opts.symbol, opts.amount);
        notional = checkBudget(limits, exchange, opts.symbol, opts.amount, opts.price);
      }
      prepared = prepareCliOrder(exchange, opts, notice);
    } catch (error) {
      throw notSent(error);
    }
    if (!exchange.placeOrder) throw notSent(new Error('This exchange takes no orders here'));
    const ids = (await exchange.placeOrder(prepared)) ?? [];
    if (notional > 0) limits.addBudgetSpent(notional);
    const { amount, stopLoss } = cliOrderAsSent(prepared);
    return { ids, sent: amount, ...(stopLoss === undefined ? {} : { stopLoss }) };
  };

  const place = (opts: PlaceOrderOpts): Promise<SpikeSent> =>
    audited(
      [opts.side, opts.amount, opts.symbol, opts.type, opts.price, opts.reduceOnly && 'reduce-only']
        .filter(Boolean)
        .join(' '),
      ({ ids }) => ids,
      () => send(opts),
    );

  const base = (action: SpikeAction) => ({
    symbol: action.symbol,
    side: action.side as OrderSide,
    amount: action.size,
    reduceOnly: action.kind !== 'open',
  });

  return {
    market: (action) => place({ ...base(action), type: OrderType.Market }),
    limit: (action, price) =>
      place({ ...base(action), type: OrderType.Limit, price, timeInForce: OrderTimeInForce.GoodTillCancel }),
    stop: async (symbol, side, price, amount) => {
      const { ids } = await place({
        symbol,
        side,
        type: OrderType.StopLoss,
        reduceOnly: true,
        price,
        triggerPrice: price,
        amount,
      });
      return ids;
    },
    cancel: (orders) =>
      audited(
        `cancel ${orders.map(({ id }) => id).join(',')}`,
        () => [],
        async () => {
          refuseSimulated();
          if (!exchange.cancelOrders) throw notSent(new Error('This exchange cancels no orders here'));
          await exchange.cancelOrders([...orders]);
        },
      ),
    startChase: (action, job) =>
      audited(
        `chase ${action.side} ${action.size} ${action.symbol} reduce-only`,
        () => [],
        async () => {
          refuseSimulated();
          try {
            exchange.syncAccountState?.();
            const { symbol, side, amount: nativeSize } = base(action);
            chases.set(job, startCliChase(exchange, { symbol, side, nativeSize, reduceOnly: true, clientId: job }));
          } catch (error) {
            throw notSent(error);
          }
          return 'started' as const;
        },
      ),
    // also while simulating: a chase left running would go on sending orders
    stopChase: (job) => {
      const id = chases.get(job);
      if (id === undefined) return false;
      chaserOrderManagerInstance.remove(id);
      return true;
    },
    refusal: (action, market) => {
      const venue = exchange.name as ExchangeName;
      const tradfi = tradfiPreflightMessage(action.symbol, venue, classifyMarket(venue, market));
      if (tradfi || action.kind !== 'open') return tradfi ?? undefined;
      if (!autoStopActive(action.symbol, action.side === 'buy' ? 'long' : 'short'))
        return 'Auto SL is not running for this side, so the position would have no stop';
      return accountHealthRefusal(exchange);
    },
    closeRefusal: ({ symbol, positionSide }) => (isLocked(symbol, positionSide) ? 'The position is locked' : undefined),
    describeError: (error) => ({ reason: describeCause(error), mayHaveTakenEffect: mayHaveTakenEffect(error) }),
  };
};
