import type { SpikePriceReceipt } from './host';

import { isReadableSpikeRule } from './rules';

/** The engine's stall rule for a trigger price (`PriceWindow::stalled` in `spike/window.rs`), for prices read outside it. */
export const priceGapMs = (windowMs: number): number => Math.min(10_000, windowMs / 2);

type ReceiptStore = {
  subscribeTickerReceipts: (listener: (rows: readonly SpikePriceReceipt[]) => void) => () => void;
};

/** When each symbol's price last arrived, unchanged ones included. On the wall clock, so a sleep ages them. */
export const trackPriceAge = (store: ReceiptStore, readRules: () => readonly unknown[]) => {
  const seen = new Map<string, number>();
  const stop = store.subscribeTickerReceipts((rows) => {
    for (const { symbol } of rows) seen.set(symbol, Date.now());
  });
  return {
    /** By the window of the rule that fired, whatever others watch the symbol; a rule that is gone has no current price. */
    stalled: (symbol: string, ruleId: string): boolean => {
      const rule = readRules()
        .filter(isReadableSpikeRule)
        .find(({ id }) => id === ruleId);
      const age = Date.now() - (seen.get(symbol) ?? Number.NEGATIVE_INFINITY);
      return !rule || age < 0 || age >= priceGapMs(rule.trigger.windowMs);
    },
    stop,
  };
};
