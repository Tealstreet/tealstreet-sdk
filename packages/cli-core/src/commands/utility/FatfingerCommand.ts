import { commaNumberHint } from '../../order/orderNumber';
import { BaseCommand } from '../BaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { resolveSharedListSymbol, readsAsOtherMarket } from '../../utils/resolveMarketSymbol';

/**
 * `fatfinger`                 — list all fatfinger limits
 * `fatfinger <contracts>`     — set max contracts on the focused symbol
 * `fatfinger <contracts> <s>` — set max contracts on a specific symbol
 *
 * `unfatfinger <symbol>`      — remove a single limit
 * `unfatfinger all`           — clear every limit
 *
 * The limit is checked in `TradingBaseCommand.enforceFatfinger`, called
 * by every sized order command (buy / sell / scale / swarm / twap /
 * chase, and a stop that buys on Spot) before placing each individual order. Per-individual matching
 * means `buy 1, repeat 11` is allowed even if the running total would
 * exceed the limit — same as ichibot.
 */
export class FatfingerCommand extends BaseCommand {
  readonly name = 'fatfinger';
  readonly description = 'Set or list per-symbol max-order-size guards';
  readonly category = CommandCategory.Utility;
  readonly aliases: string[] = [];
  readonly examples = [
    'fatfinger',
    'fatfinger 10',
    'fatfinger 0.5 BTCUSDT',
    'fatfinger 1000 ETHUSDT',
  ];
  readonly requiresConnection = false;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (!ctx.preprocessStore) {
      return this.error('fatfinger: preprocess store unavailable');
    }
    const a1 = this.getArg(ctx, 1);

    // No args → list every set limit.
    if (!a1) {
      const all = ctx.preprocessStore.getFatfingers();
      const entries = Object.entries(all).sort(([a], [b]) => a.localeCompare(b));
      if (entries.length === 0) {
        this.printInfo(ctx, '(no fatfinger limits set)');
        return this.success();
      }
      this.print(ctx, entries.map(([sym, n]) => `  ${sym}: ${n}`));
      return this.success();
    }

    const contracts = this.parseOrderNumber(a1);
    if (!Number.isFinite(contracts) || contracts <= 0) {
      this.printError(ctx, `Invalid contract size '${a1}': ${commaNumberHint(a1) ?? 'must be a positive number'}`);
      return this.error('Invalid size');
    }
    const symbolArg = this.getArg(ctx, 2);
    // Orders are checked by their market symbol, so `fatfinger 0.5 btc` must store BTCUSDT.
    const shared = symbolArg ? resolveSharedListSymbol(ctx.exchange, symbolArg) : { symbol: ctx.symbol.toUpperCase() };
    const symbol = shared.symbol;
    if (shared.readsAs) {
      return this.error(readsAsOtherMarket(symbol, ctx.exchange?.name, shared.readsAs, `fatfinger ${a1} ${shared.readsAs}`));
    }
    if (!symbol) {
      this.printError(ctx, 'No symbol — pass one explicitly or focus a symbol first');
      return this.error('No symbol');
    }
    ctx.preprocessStore.setFatfinger(symbol, contracts);
    this.printSuccess(ctx, `Fatfinger ${symbol}: ${contracts}`);
    return this.success();
  }
}

export class UnfatfingerCommand extends BaseCommand {
  readonly name = 'unfatfinger';
  readonly description = 'Remove a fatfinger limit (or `unfatfinger all`)';
  readonly category = CommandCategory.Utility;
  readonly aliases: string[] = [];
  readonly examples = ['unfatfinger BTCUSDT', 'unfatfinger all'];
  readonly requiresConnection = false;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (!ctx.preprocessStore) {
      return this.error('unfatfinger: preprocess store unavailable');
    }
    const target = this.getArg(ctx, 1);
    if (!target) {
      this.printError(ctx, 'Usage: unfatfinger <symbol>  or  unfatfinger all');
      return this.error('Missing target');
    }

    if (target.toLowerCase() === 'all') {
      const before = Object.keys(ctx.preprocessStore.getFatfingers()).length;
      ctx.preprocessStore.clearFatfingers();
      this.printSuccess(ctx, `Cleared ${before} fatfinger limit${before === 1 ? '' : 's'}`);
      return this.success();
    }

    // Limits are shared by every account, so an entry named exactly is removed before the one the
    // focused account resolves the text to; an older CLI also stored entries as typed.
    const { symbol } = resolveSharedListSymbol(ctx.exchange, target);
    const store = ctx.preprocessStore;
    const removed = [target.toUpperCase(), symbol].find((s) => store.unsetFatfinger(s));
    if (!removed) {
      this.printWarning(ctx, `${symbol} has no fatfinger limit`);
      return this.success();
    }
    this.printSuccess(ctx, `Removed fatfinger on ${removed}`);
    return this.success();
  }
}
