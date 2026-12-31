import { describe, expect, it } from 'vitest';

import { MemoryPreprocessStore, preprocessCommand } from '@tealstreet/cli-core';
import { parseSpikeClauses } from './grammar';

const parse = (text: string) => parseSpikeClauses(text.split(' '));

describe('parseSpikeClauses', () => {
  it('reads a whole rule', () => {
    expect(
      parse(
        'symbol BTC move 1.5% in 30s down every 10m name dip account main do close 50% long chase then open buy 0.01 limit 20s',
      ),
    ).toEqual({
      symbol: 'BTC',
      threshold: { kind: 'percent', value: 1.5 },
      windowMs: 30_000,
      direction: 'down',
      repeat: { mode: 'repeat', cooldownMs: 600_000 },
      name: 'dip',
      account: 'main',
      actions: [
        { kind: 'close', percent: 50, side: 'long', execution: { style: 'chase' } },
        { kind: 'open', side: 'buy', size: 0.01, execution: { style: 'limit', restMs: 20_000 } },
      ],
    });
  });

  it('reads an absolute move, and market by default', () => {
    expect(parse('move 300 in 1m once do reduce sell 2')).toEqual({
      threshold: { kind: 'absolute', value: 300 },
      windowMs: 60_000,
      repeat: { mode: 'once' },
      actions: [{ kind: 'reduceOnly', side: 'sell', size: 2, execution: { style: 'market' } }],
    });
  });

  it.each([
    ['move', 'Type a price move'],
    ['move 87,500', 'unclear'],
    ['move 1.5%% in 30s', 'is not a price move'],
    ['in 30', 'use 30s or 5m'],
    ['in 1x', 'use 30s or 5m'],
    ['up down', 'typed twice'],
    ['move 1 move 2', 'typed twice'],
    ['sideways', 'was not understood'],
    ['do', 'Type an action'],
    ['do close 50', 'as a percentage'],
    ['do open buy $100', 'not in dollars'],
    ['do open long 1', 'Type buy or sell'],
    ['do open buy 1 iceberg', 'is not an order style'],
    ['do close 50% market now', 'was not understood'],
    ['do close 50% then', 'Type an action'],
  ])('refuses "%s"', (text, message) => {
    expect(() => parse(text)).toThrow(message);
  });

  it('reaches the command as one step, exactly as typed', () => {
    const typed = 'spike add BTC move 1.5% in 30s up every 5m do close 50% then open buy 0.01';
    const { steps } = preprocessCommand(typed, {
      exchange: null,
      symbol: 'BTCUSDT',
      store: new MemoryPreprocessStore(),
    });
    expect(steps.map((step) => step.command)).toEqual([typed]);
  });
});
