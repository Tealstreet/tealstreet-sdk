import { Command } from 'commander';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const upsert = vi.hoisted(() => vi.fn());
vi.mock('./cross-trade-store', async (original) => ({
  ...(await original<typeof import('./cross-trade-store')>()),
  upsertCrossTradeConfig: upsert,
}));

import { registerCrossTradeCommand } from './commands/cross-trade';
import { parseLevels } from './record/types';

/** TEAL-1156: `parseFloat('1,5')` is 1, so a copier ran at a weight nobody typed. */
describe('cross-trade add --weight', () => {
  beforeEach(() => {
    upsert.mockClear();
    vi.spyOn(console, 'log').mockImplementation(() => {});
  });
  afterEach(() => {
    vi.restoreAllMocks();
    process.exitCode = undefined;
  });

  const add = async (weight: string) => {
    const program = new Command();
    registerCrossTradeCommand(program);
    const args = ['cross-trade', 'add', '--master', 'a', '--copier', 'b', '--weight', weight];
    await program.parseAsync(args, { from: 'user' });
  };

  it.each([
    ['1.5', 1.5],
    ['2', 2],
    ['1,234.5', 1234.5],
  ])('saves %s as %d', async (typed, weight) => {
    await add(typed);
    expect(upsert.mock.calls[0][0].copiers[0].weight).toBe(weight);
  });

  it.each(['1,5', '87,500', '0.5abc'])('refuses %s and saves nothing', async (typed) => {
    await add(typed);
    expect(upsert).not.toHaveBeenCalled();
    expect(process.exitCode).toBe(1);
  });
});

describe('record --levels', () => {
  it('reads a whole number of levels or refuses', () => {
    expect(parseLevels('25')).toBe(25);
    for (const typed of ['2,5', '25x', '2.5', '0', ''])
      expect(() => parseLevels(typed), typed).toThrow('Invalid levels');
  });
});
