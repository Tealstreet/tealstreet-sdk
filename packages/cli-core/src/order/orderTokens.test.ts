import { describe, expect, it } from 'vitest';
import { CommandCategory, type CommandContext, type CommandResult } from '../commands/Command';
import { TradingBaseCommand } from '../commands/trading/TradingBaseCommand';
import { parseOrderSize, usdSizeAmount } from './orderTokens';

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
