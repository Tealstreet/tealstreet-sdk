import { describe, expect, it } from 'vitest';
import { CommandCategory, type CommandContext, type CommandResult } from '../commands/Command';
import { TradingBaseCommand } from '../commands/trading/TradingBaseCommand';
import { buySellSymbolSlots, parseOrderSize, usdSizeAmount } from './orderTokens';

class UsdParser extends TradingBaseCommand {
  readonly name = 'usd-parser';
  readonly description = '';
  readonly category = CommandCategory.Trading;
  readonly aliases: string[] = [];
  readonly examples: string[] = [];
  async execute(_ctx: CommandContext): Promise<CommandResult> {
    return this.success();
  }
  usd(size: string): number {
    return this.parseUsdAmount(size);
  }
}

// A digit run too long for a double reads as Infinity, which no order may be sized with.
describe('USD sizes too large for a double', () => {
  const huge = `$${'9'.repeat(400)}`;

  it('refuse in the shared size parser', () => {
    expect(usdSizeAmount(huge)).toBe(Infinity);
    expect(parseOrderSize(huge, { allowPercent: true, defaultPercentScope: 'balance' })).toMatchObject({
      ok: false,
      reason: 'invalidSize',
    });
  });

  it('refuse in parseUsdAmount, which stop and twap call directly', () => {
    const parser = new UsdParser();
    expect(() => parser.usd(huge)).toThrow(`Invalid USD size: ${huge}`);
    expect(parser.usd('$250')).toBe(250);
    expect(parser.usd('250$')).toBe(250);
  });
});

// The pure size entry point: the form is typed, nothing is converted, and no UI text comes back.
describe('parseOrderSize', () => {
  const entry = { allowPercent: true, defaultPercentScope: 'balance' } as const;

  it.each([
    ['$100', { kind: 'usd', usd: 100 }],
    ['100$', { kind: 'usd', usd: 100 }],
    ['50%', { kind: 'percent', percent: 50, scope: 'balance', defaultScope: 'balance' }],
    ['50%bal', { kind: 'percent', percent: 50, scope: 'balance', defaultScope: 'balance' }],
    ['50%pos', { kind: 'percent', percent: 50, scope: 'position', defaultScope: 'balance' }],
  ])('%s', (token, size) => {
    expect(parseOrderSize(token, entry)).toEqual({ ok: true, size });
  });

  it.each([
    ['0.01', 'plainSize'],
    ['100', 'plainSize'],
    ['abc', 'invalidSize'],
    ['', 'invalidSize'],
    ['0%', 'invalidPercentage'],
  ])('refuses %s as %s', (token, reason) => {
    expect(parseOrderSize(token, entry)).toEqual({ ok: false, reason });
  });

  it('refuses a percent where the command takes none', () => {
    expect(parseOrderSize('50%', { allowPercent: false, defaultPercentScope: 'position' })).toEqual({
      ok: false,
      reason: 'invalidSize',
    });
  });
});

// Where a size-first buy/sell may name its market: any slot after the size that is not a
// modifier or the price after `at`, `stop` or `tp`, nearest the end first.
describe('buySellSymbolSlots', () => {
  it.each([
    ['buy $100 BTCUSDT', [2]],
    ['buy $100 BTCUSDT at 5 po', [2]],
    ['buy $100 at 5 po BTCUSDT', [5]],
    ['buy $100 BTCUSDT at 5 po stop 4 tp 6 X', [10, 2]],
    ['buy $100 reduce stop 4', []],
    ['buy $100', []],
  ])('%s -> %j', (line, slots) => {
    expect(buySellSymbolSlots(line.split(' '))).toEqual(slots);
  });
});
