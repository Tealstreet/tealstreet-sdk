import type { SpikeRule } from './types';

/** The ticket's own example: BTC moves 300 in a minute, close half, reduce, then open. */
export const spikeRule = (over: Partial<SpikeRule> = {}): SpikeRule => ({
  id: 'r1',
  account: 'Main',
  accountKey: 'asl:key',
  symbol: 'BTCUSDT',
  armed: false,
  trigger: { windowMs: 60_000, threshold: { kind: 'absolute', value: 300 }, direction: 'either' },
  repeat: { mode: 'once' },
  actions: [
    { kind: 'close', percent: 50, side: 'any', execution: { style: 'market' } },
    { kind: 'reduceOnly', side: 'sell', size: 0.5, execution: { style: 'market' } },
    { kind: 'open', side: 'buy', size: 0.5, execution: { style: 'market' } },
  ],
  updatedAt: 1_000,
  ...over,
});
