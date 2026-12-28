import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeEngine } from './engine';
import type { SpikeHost, SpikeHostDeps, SpikePriceReceipt } from './host';

import { exchangeProvesFills, needsTradeStream } from './accountView';
import { createSpikeHost } from './host';

export const SPIKE_RESTART_MS = 5_000;
export const SPIKE_RESTART_MAX_MS = 60_000;

/** Whether a stored rule names this account, under any label; one it cannot read is told by the label it carries. */
export const hasSpikeRulesFor = (rules: readonly unknown[], account: string, accountKey: string): boolean =>
  rules.some((rule) => {
    const { account: label, accountKey: key } = (rule ?? {}) as { account?: unknown; accountKey?: unknown };
    return key === accountKey || label === account;
  });

type HostSpecificDeps = Omit<SpikeHostDeps, 'engine' | 'provesFills' | 'watch' | 'now' | 'wallNow' | 'onFailed'>;

export interface SpikeRunnerDeps {
  readonly exchange: Exchange;
  /** A fresh engine and what goes with it; called again after a failure, so each run has its own host id. */
  readonly start: () => Promise<{ readonly engine: SpikeEngine; readonly deps: HostSpecificDeps }>;
  readonly subscribeSettings: (listener: () => void) => () => void;
  /** Keeps a symbol's trades streaming, for a venue whose `last` is no trade otherwise. */
  readonly streamTrades: (symbol: string) => () => void;
  /** The first failure of a run that had worked; the restarts after it are silent. */
  readonly reportFailure: (error: unknown) => void;
}

/**
 * Runs one account's spike rules: starts the engine, feeds it the account's store and restarts it when it breaks. What
 * a stopped host left working is reported by the next one (`leftBehind.ts`).
 */
export const runSpikeAccount = ({
  exchange,
  start,
  subscribeSettings,
  streamTrades,
  reportFailure,
}: SpikeRunnerDeps): (() => void) => {
  const { store } = exchange;
  let stopped = false;
  let failures = 0;
  let host: SpikeHost | undefined;
  let detach: (() => void) | undefined;
  let retry: ReturnType<typeof setTimeout> | undefined;

  const fail = (error: unknown) => {
    detach?.();
    detach = undefined;
    host = undefined;
    if (stopped) return;
    if (failures === 0) reportFailure(error);
    retry = setTimeout(() => void run(), Math.min(SPIKE_RESTART_MS * 2 ** failures, SPIKE_RESTART_MAX_MS));
    failures += 1;
  };

  /** Prices and account changes reach the host after the frame that brought them, so its orders never run inside one. */
  const feed = (target: SpikeHost) => {
    let receipts: SpikePriceReceipt[] = [];
    let queued = false;
    let detached = false;
    let closes = store.socketHealth?.publicCloseCountTotal;
    const deliver = () => {
      queued = false;
      if (detached) return;
      const prices = receipts;
      receipts = [];
      const health = store.socketHealth;
      // the count starts over when the engine is replaced, which interrupts the prices as well
      if (health?.publicCloseCountTotal !== closes) {
        closes = health?.publicCloseCountTotal;
        target.onPricesInterrupted();
      }
      if (prices.length > 0) target.onPrices(prices);
      target.onAccountFrame(health);
    };
    const queue = () => {
      if (queued) return;
      queued = true;
      queueMicrotask(deliver);
    };
    const stops = [
      store.subscribeTickerReceipts((rows) => {
        receipts.push(...rows);
        queue();
      }),
      store.subscribe(queue),
      subscribeSettings(() => target.onSettingsChanged()),
    ];
    return () => {
      detached = true;
      stops.forEach((stop) => stop());
    };
  };

  const tradeStreams = new Map<string, () => void>();
  const watch = (symbols: readonly string[]) => {
    exchange.setTickerReceipts?.(symbols);
    if (!needsTradeStream(exchange.name)) return;
    for (const [symbol, stop] of tradeStreams)
      if (!symbols.includes(symbol)) {
        tradeStreams.delete(symbol);
        stop();
      }
    for (const symbol of symbols) if (!tradeStreams.has(symbol)) tradeStreams.set(symbol, streamTrades(symbol));
  };

  const run = async () => {
    try {
      const { engine, deps } = await start();
      if (stopped) {
        deps.election.release();
        return engine.free();
      }
      const startedAt = performance.now();
      host = createSpikeHost({
        ...deps,
        engine,
        provesFills: () => exchangeProvesFills(exchange),
        watch,
        now: () => performance.now(),
        wallNow: () => Date.now(),
        onFailed: (error) => {
          // one that ran for a while and then broke is a new failure, told again
          if (performance.now() - startedAt > SPIKE_RESTART_MAX_MS) failures = 0;
          fail(error);
        },
      });
      detach = feed(host);
    } catch (error) {
      fail(error);
    }
  };

  void run();

  return () => {
    if (stopped) return;
    stopped = true;
    clearTimeout(retry);
    detach?.();
    host?.dispose();
  };
};
