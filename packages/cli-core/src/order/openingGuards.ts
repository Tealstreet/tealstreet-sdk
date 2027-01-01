import type { PreprocessStore } from '../preprocess/types';
import type { ExchangeLike } from '../types';

/** The trader's own limits on an order that opens or grows a position, for a command and for a rule that fires alone. */

export const accountHealthRefusal = (exchange: ExchangeLike | null | undefined): string | undefined => {
  const h = exchange?.store?.socketHealth;
  if (h && h.privateInitialized && !h.privateHealthy) {
    return 'Account connection is degraded (private data stream is stale) — refusing to open or increase exposure. Wait for reconnect (run `health`); close / cancel / reduce-only orders stay allowed.';
  }
  return undefined;
};

export const enforceFatfinger = (store: PreprocessStore | undefined, symbol: string, contracts: number): void => {
  const limit = store?.getFatfinger(symbol);
  if (limit === undefined || !Number.isFinite(limit) || limit <= 0) return;
  if (Math.abs(contracts) > limit) {
    throw new Error(
      `fatfinger: ${symbol} order size ${Math.abs(contracts)} exceeds limit ${limit}. ` +
        `Use \`fatfinger ${limit * 2} ${symbol}\` to raise it or \`unfatfinger ${symbol}\` to remove.`,
    );
  }
};

export const sizeToNotional = (exchange: ExchangeLike, symbol: string, amount: number, orderPrice?: number): number => {
  const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
  if (market?.isInverse) {
    const contractSize = market.contractSize && market.contractSize > 0 ? market.contractSize : 1;
    return Math.abs(amount) * contractSize;
  }
  const price = orderPrice ?? exchange.store?.tickers?.find((t) => t.symbol === symbol)?.last;
  if (!price) return 0;
  // The inverse of `baseToNativeContracts`: a linear contract (OKX, BloFin) is `contractSize` base.
  const contractSize = market?.contractSize && market.contractSize > 0 ? market.contractSize : 1;
  return Math.abs(amount) * contractSize * price;
};

/** Throws past the cap; answers the notional to charge once the order is placed. */
export const checkBudget = (
  store: PreprocessStore | undefined,
  exchange: ExchangeLike,
  symbol: string,
  amount: number,
  orderPrice?: number,
  pendingNotional = 0,
): number => {
  const cap = store?.getBudget();
  if (!store || !cap || cap <= 0) return 0;
  const notional = sizeToNotional(exchange, symbol, amount, orderPrice);
  if (notional <= 0) return 0; // can't price → don't gate (fail open)
  const spent = store.getBudgetSpent() + pendingNotional;
  if (spent + notional > cap) {
    throw new Error(
      `budget: $${spent.toFixed(2)} spent + $${notional.toFixed(2)} this order exceeds the $${cap.toFixed(2)} cap. ` +
        `Use \`budget reset\` to clear, \`budget <usd>\` to raise it, or \`budget off\` to disable.`,
    );
  }
  return notional;
};
