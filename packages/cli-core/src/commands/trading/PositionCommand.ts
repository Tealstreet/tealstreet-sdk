import { BaseCommand } from '../BaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { PositionSide } from '@tealstreet/safe-cex/src/types';
import { formatPriceCompact } from '@tealstreet/utils/src/formatting';
import { formatBaseSize } from '../../utils/formatBaseSize';
import { marketRefusal, resolveMarketSymbol } from '../../utils/resolveMarketSymbol';
import {
  calculatePositionAccountLeverage,
  calculateTotalNotional,
} from '@tealstreet/safe-cex/src/utils/leverage';
import { calculatePositionPnlPercent } from '@tealstreet/safe-cex/src/utils/positionPnlPercent';
import { displayPriceStep } from '../../utils/marketPrecision';

/**
 * Position command - shows current position for a symbol.
 *
 * Supports an optional `show` subcommand keyword for ichibot parity
 * (`position show` / `position show BTCUSDT`). It's a no-op modifier
 * — the focused-symbol-card format is the same with or without it.
 */
export class PositionCommand extends BaseCommand {
  readonly name = 'position';
  readonly description = 'Show position for current symbol';
  readonly category = CommandCategory.Trading;
  readonly aliases = ['p', 'pos'];
  readonly examples = ['position', 'p', 'pos btc', 'position show', 'position show BTCUSDT'];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    const positions = ctx.exchange?.store?.positions ?? [];
    const tickers = ctx.exchange?.store?.tickers ?? [];
    const markets = ctx.exchange?.store?.markets ?? [];
    const balance = ctx.exchange?.store?.balance;

    // `position show [SYM]` — ichibot-parity no-op modifier. Strip
    // the `show` token so the symbol-detection below sees the same
    // args shape as `position [SYM]`.
    const first = this.getArg(ctx, 1);
    const symbolArgIndex = first?.toLowerCase() === 'show' ? 2 : 1;

    // Get target symbol - use arg if provided, otherwise current symbol
    let targetSymbol = ctx.symbol;
    const symbolArg = this.getArg(ctx, symbolArgIndex);
    if (symbolArg && ctx.exchange) {
      // A bare base prefers a held market, so `pos btc` finds the BTC position whichever BTC market it is on.
      const held = new Set(positions.filter((p) => p.contracts !== 0).map((p) => p.symbol));
      const named = resolveMarketSymbol(ctx.exchange, symbolArg, (m) => held.has(m.symbol));
      const refusal = named === undefined ? marketRefusal(ctx.exchange, symbolArg) : undefined;
      if (refusal) return this.error(refusal);
      targetSymbol = named ?? symbolArg.toUpperCase();
    }

    // Find position for symbol
    const position = positions.find((p) => p.symbol === targetSymbol && p.contracts !== 0);

    if (!position) {
      this.printInfo(ctx, `No open position for ${targetSymbol}`);
      return this.success();
    }

    const ticker = tickers.find((t) => t.symbol === targetSymbol);
    const market = markets.find((m) => m.symbol === targetSymbol);
    const markPrice = ticker?.mark ?? ticker?.last ?? 0;
    const pricePrecision = displayPriceStep(market, position.entryPrice, markPrice);

    const sideStr = position.side === PositionSide.Long ? 'LONG' : 'SHORT';
    const pnlSign = position.unrealizedPnl >= 0 ? '+' : '';
    const notional = calculateTotalNotional([position]);
    const pnlPercent = calculatePositionPnlPercent(notional, position.unrealizedPnl);

    // Account leverage for this position
    const accountLev = calculatePositionAccountLeverage(notional, balance?.total ?? 0);

    const lines: string[] = [];
    lines.push('');
    lines.push('─'.repeat(40));
    lines.push(`${targetSymbol}  ${sideStr}`);
    lines.push('─'.repeat(40));
    lines.push(`Size:   ${formatBaseSize(position.contracts, market)} (${notional === null ? '—' : formatPriceCompact(notional)})`);
    lines.push(`Entry:  ${formatPriceCompact(position.entryPrice, pricePrecision)} → ${formatPriceCompact(markPrice, pricePrecision)}`);
    lines.push(`uPnL:   ${pnlSign}${formatPriceCompact(position.unrealizedPnl)} (${pnlPercent === null ? '—' : `${pnlSign}${pnlPercent.toFixed(2)}%`})`);
    lines.push(`Liq:    ${position.liquidationPrice !== null && position.liquidationPrice > 0 ? formatPriceCompact(position.liquidationPrice, pricePrecision) : 'N/A'}`);
    lines.push(`Lev:    ${accountLev === null ? '—' : `${accountLev.toFixed(2)}x`} / ${position.leverage}x`);
    lines.push('─'.repeat(40));

    this.print(ctx, lines);
    return this.success();
  }
}
