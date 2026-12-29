import type { ExchangeLike, PreprocessStore } from '@tealstreet/cli-core';
import type { ExchangeName, Market, OrderSide, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import type { SpikeAction } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { SpikeOrders, SpikeSent } from '@tealstreet/script-api-core/src/order/spikeTriggers/execute';

import {
  checkCliOrderAtSend,
  cliOrderAsSent,
  mayHaveTakenEffect,
} from '@tealstreet/cli-core/src/order/enforcedRisk/gate';
import { accountHealthRefusal, checkBudget, enforceFatfinger } from '@tealstreet/cli-core/src/order/openingGuards';
import { prepareCliOrder, prepareRuleClose } from '@tealstreet/cli-core/src/order/prepareCliOrder';
import { startCliChase } from '@tealstreet/cli-core/src/order/startCliChase';
import { tradfiPreflightMessage } from '@tealstreet/safe-cex/src/instrument-class/describe';
import { classifyMarket } from '@tealstreet/safe-cex/src/instrument-class/resolve';
import { OrderTimeInForce, OrderType } from '@tealstreet/safe-cex/src/types';
import { convertFromNativeSizeToBase, convertFromNativeSizeToQuote } from '@tealstreet/safe-cex/src/utils/sizing';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { recordSpikeEvent, type SpikeAuditDetail } from '../audit-log';
import { describeCause } from '../error-cause';

const notSent = (error: unknown): Error =>
  Object.assign(new Error(describeCause(error), { cause: error }), { outcome: 'notSent' });

export interface SpikeOrdersHost {
  readonly account: string;
  readonly exchange: ExchangeLike;
  readonly limits: PreprocessStore;
  readonly simulating: () => boolean;
  /** The account settings' largest opening order in USD, as the web holds it; 0 when off. */
  readonly fatFingerCeiling: () => number;
  /** Whether Auto SL keeps a stop on this side of the symbol: without it nothing opens. */
  readonly autoStopActive: (symbol: string, side: 'long' | 'short') => boolean;
  /** Whether the symbol's price stopped arriving, by the limit this rule's trigger price is held to. */
  readonly priceStalled: (symbol: string, ruleId: string) => boolean;
  readonly isLocked: (symbol: string, side: 'long' | 'short') => boolean;
  readonly notice: (text: string) => void;
}

/** A spike rule's orders through the path a typed command takes: the same rounding, limits, max loss gate and audit. */
export const createCliSpikeOrders = ({
  account,
  exchange,
  limits,
  simulating,
  fatFingerCeiling,
  autoStopActive,
  priceStalled,
  isLocked,
  notice,
}: SpikeOrdersHost): SpikeOrders => {
  /** Chase ids by the job the executor knows them as. */
  const chases = new Map<string, string>();
  /** The rules' own limits, the only orders cancelled while simulating. */
  const limitIds = new Set<string>();

  const refuseSimulated = () => {
    if (simulating()) throw notSent(new Error('Simulation is on, so nothing is sent'));
  };

  const marketOf = (symbol: string) =>
    exchange.store?.markets?.find((row) => row.symbol === symbol) as Market | undefined;
  const priceOf = (symbol: string, price?: number) => {
    const ticker = exchange.store?.tickers?.find((row) => row.symbol === symbol);
    return price || ticker?.mark || ticker?.last;
  };

  /** A native size for the audit log, in coins as the rule was typed; as sent, and said so, where it can't be converted. */
  const coins = (symbol: string, size: number, price?: number): string => {
    const market = marketOf(symbol);
    const at = priceOf(symbol, price);
    return market && (!market.isInverse || at)
      ? String(convertFromNativeSizeToBase(size, market, at ?? 0))
      : `${size} contracts`;
  };

  /** The web's order path asks this at every send. Asked before Auto SL's wait, and again as the order goes out. */
  const enforceCeiling = ({ symbol, amount, price }: PlaceOrderOpts) => {
    const ceiling = fatFingerCeiling();
    if (!(ceiling > 0)) return;
    const market = marketOf(symbol);
    const at = priceOf(symbol, price);
    if (!market || !at) throw new Error('The price is unknown, so the fat finger limit could not be checked');
    if (convertFromNativeSizeToQuote(amount, market, at) > ceiling)
      throw new Error(`Fat Finger Protection: Max allowed order size is $${ceiling}`);
  };

  const audited = async <T>(summary: string, detailOf: (result: T) => SpikeAuditDetail, run: () => Promise<T>) => {
    try {
      const result = await run();
      recordSpikeEvent(account, summary, detailOf(result));
      return result;
    } catch (error) {
      recordSpikeEvent(account, summary, { ok: false, error: describeCause(error) });
      throw error;
    }
  };

  const send = async (opts: PlaceOrderOpts, ruleId?: string): Promise<SpikeSent> => {
    // a limit is held to its own price; only a market opening has a rule to answer for
    const refuseStalled = () => {
      if (ruleId !== undefined && priceStalled(opts.symbol, ruleId))
        throw new Error("The price is out of date, so the order's value could not be checked");
    };
    refuseSimulated();
    let prepared: PlaceOrderOpts;
    let notional = 0;
    try {
      exchange.syncAccountState?.();
      if (!opts.reduceOnly) {
        refuseStalled();
        enforceFatfinger(limits, opts.symbol, opts.amount);
        enforceCeiling(opts);
        notional = checkBudget(limits, exchange, opts.symbol, opts.amount, opts.price);
      }
      prepared = opts.reduceOnly
        ? prepareRuleClose(exchange, { ...opts, reduceOnly: true }, notice)
        : prepareCliOrder(exchange, opts, notice);
    } catch (error) {
      throw notSent(error);
    }
    if (!opts.reduceOnly)
      checkCliOrderAtSend(prepared, (sent) => {
        refuseSimulated();
        try {
          refuseStalled();
          enforceCeiling(sent);
        } catch (error) {
          throw notSent(error);
        }
      });
    if (!exchange.placeOrder) throw notSent(new Error('This exchange takes no orders here'));
    const ids = (await exchange.placeOrder(prepared)) ?? [];
    if (notional > 0) limits.addBudgetSpent(notional);
    const { amount, stopLoss } = cliOrderAsSent(prepared);
    return { ids, sent: amount, ...(stopLoss === undefined ? {} : { stopLoss }) };
  };

  const place = (opts: PlaceOrderOpts, ruleId?: string): Promise<SpikeSent> =>
    audited(
      [
        opts.side,
        coins(opts.symbol, opts.amount, opts.price),
        opts.symbol,
        opts.type,
        opts.price,
        opts.reduceOnly && 'reduce-only',
      ]
        .filter(Boolean)
        .join(' '),
      ({ ids }) => (ids.length > 0 ? { orderIds: [...ids] } : { ok: false, error: 'sent, not confirmed' }),
      () => send(opts, ruleId),
    );

  const base = (action: SpikeAction) => ({
    symbol: action.symbol,
    side: action.side as OrderSide,
    amount: action.size,
    reduceOnly: action.kind !== 'open',
  });

  return {
    market: (action, ruleId) => place({ ...base(action), type: OrderType.Market }, ruleId),
    limit: async (action, price) => {
      const sent = await place({
        ...base(action),
        type: OrderType.Limit,
        price,
        timeInForce: OrderTimeInForce.GoodTillCancel,
      });
      sent.ids.forEach((id) => limitIds.add(id));
      return sent;
    },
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
        () => ({}),
        async () => {
          // turning simulation on ends the rules, and a limit left behind would still fill
          if (!orders.every(({ id }) => limitIds.has(id))) refuseSimulated();
          if (!exchange.cancelOrders) throw notSent(new Error('This exchange cancels no orders here'));
          await exchange.cancelOrders([...orders]);
        },
      ),
    startChase: (action, job) =>
      audited(
        `chase ${action.side} ${coins(action.symbol, action.size)} ${action.symbol} reduce-only`,
        () => ({}),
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
      // a close is never held up by a warning nobody is there to answer
      if (action.kind !== 'open') return undefined;
      const tradfi = tradfiPreflightMessage(action.symbol, venue, classifyMarket(venue, market));
      if (tradfi) return tradfi;
      if (!autoStopActive(action.symbol, action.side === 'buy' ? 'long' : 'short'))
        return 'Auto SL is not running for this side, so the position would have no stop';
      return accountHealthRefusal(exchange);
    },
    closeRefusal: ({ symbol, positionSide }) => (isLocked(symbol, positionSide) ? 'The position is locked' : undefined),
    describeError: (error) => ({ reason: describeCause(error), mayHaveTakenEffect: mayHaveTakenEffect(error) }),
  };
};
