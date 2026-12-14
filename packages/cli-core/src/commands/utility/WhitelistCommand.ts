import { BaseCommand } from '../BaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { resolveSymbolIfListed } from '../../utils/resolveMarketSymbol';

/**
 * `whitelist`            — list whitelisted symbols
 * `whitelist <symbol>`   — add a symbol, resolved through safe-cex on the
 *                          focused exchange once its markets are loaded
 *
 * `unwhitelist <symbol>` — remove a symbol
 * `unwhitelist all`      — clear the whitelist
 *
 * Whitelisted symbols are skipped by global commands that walk every
 * position — `close longs`, `close shorts`, `close allpos`, `close all`.
 * Persisted via `PreprocessStore` (file-backed in CLI, atom-backed in web).
 */
export class WhitelistCommand extends BaseCommand {
  readonly name = 'whitelist';
  readonly description = 'Whitelist a symbol from global "all positions" commands';
  readonly category = CommandCategory.Utility;
  readonly aliases: string[] = [];
  readonly examples = [
    'whitelist',
    'whitelist BTCUSDT',
    'whitelist ethusdt',
  ];
  readonly requiresConnection = false;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (!ctx.preprocessStore) {
      return this.error('whitelist: preprocess store unavailable');
    }
    const target = this.getArg(ctx, 1);

    if (!target) {
      const list = ctx.preprocessStore.getWhitelist();
      if (list.length === 0) {
        this.printInfo(ctx, '(whitelist is empty)');
        return this.success();
      }
      this.print(ctx, list.map((s) => `  ${s}`));
      return this.success();
    }

    // The checks compare the resolved market symbol, so `whitelist btc` must store BTCUSDT.
    const symbol = resolveSymbolIfListed(ctx.exchange, target);
    if (!symbol) return this.error(`Unknown symbol "${target.toUpperCase()}" on ${ctx.exchange?.name}.`);
    if (ctx.preprocessStore.isWhitelisted(symbol)) {
      this.printInfo(ctx, `${symbol} is already whitelisted`);
      return this.success();
    }
    ctx.preprocessStore.addToWhitelist(symbol);
    this.printSuccess(ctx, `Whitelisted ${symbol}`);
    return this.success();
  }
}

export class UnwhitelistCommand extends BaseCommand {
  readonly name = 'unwhitelist';
  readonly description = 'Remove a symbol from the whitelist (or `unwhitelist all`)';
  readonly category = CommandCategory.Utility;
  readonly aliases: string[] = [];
  readonly examples = [
    'unwhitelist BTCUSDT',
    'unwhitelist all',
  ];
  readonly requiresConnection = false;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (!ctx.preprocessStore) {
      return this.error('unwhitelist: preprocess store unavailable');
    }
    const target = this.getArg(ctx, 1);
    if (!target) {
      this.printError(ctx, 'Usage: unwhitelist <symbol>  or  unwhitelist all');
      return this.error('Missing target');
    }

    if (target.toLowerCase() === 'all') {
      const before = ctx.preprocessStore.getWhitelist().length;
      ctx.preprocessStore.clearWhitelist();
      this.printSuccess(ctx, `Cleared whitelist (${before} symbol${before === 1 ? '' : 's'})`);
      return this.success();
    }

    // The list is shared by every account, so an entry named exactly is removed before the one the
    // focused account resolves the text to; an older CLI also stored entries as typed.
    const symbol = resolveSymbolIfListed(ctx.exchange, target) ?? target.toUpperCase();
    const store = ctx.preprocessStore;
    const removed = [target.toUpperCase(), symbol].find((s) => store.removeFromWhitelist(s));
    if (!removed) {
      this.printWarning(ctx, `${symbol} was not whitelisted`);
      return this.success();
    }
    this.printSuccess(ctx, `Removed ${removed} from whitelist`);
    return this.success();
  }
}
