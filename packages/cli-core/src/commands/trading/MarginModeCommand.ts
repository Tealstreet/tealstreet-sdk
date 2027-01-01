import { getExchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { MarginType, type ExchangeName } from '@tealstreet/safe-cex/src/types';
import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { marketRefusal } from '../../utils/resolveMarketSymbol';

const MODES: Record<string, MarginType> = { cross: MarginType.Cross, isolated: MarginType.Isolated };

// Engines whose SetMarginType changes the whole account (bybit `apply_margin_mode`,
// blofin `account_margin_type`). Metadata `marginTypeIsGlobal` also covers Lighter,
// whose switch is per-market, so it cannot answer this.
const ACCOUNT_WIDE_MARGIN_VENUES = new Set(['bybit', 'bybitdemo', 'bybitinverse', 'blofin']);

// An unknown venue id has no metadata; the venue itself is then the authority.
const metadataFor = (name: string) => {
  try {
    return getExchangeMetadata(name as ExchangeName);
  } catch {
    return undefined;
  }
};

/**
 * `marginmode [SYMBOL]`                  — show the symbol's margin mode.
 * `marginmode cross|isolated [SYMBOL]`   — switch it.
 *
 * Switching calls the same `changeMarginType(isolated, symbol)` the web's
 * margin selector does. Metadata `marginTypes` refuses a mode the venue does
 * not offer up front; every other refusal (an open position or order, an
 * account-wide margin model) comes from the venue and is surfaced verbatim.
 */
export class MarginModeCommand extends TradingBaseCommand {
  readonly name = 'marginmode';
  readonly description = 'Show or switch margin mode (cross/isolated) for a symbol';
  readonly category = CommandCategory.Trading;
  readonly aliases = ['mmode'];
  readonly examples = ['marginmode', 'marginmode ETHUSDT', 'marginmode isolated', 'mmode cross ETHUSDT'];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    const exchange = ctx.exchange;
    if (!exchange) return this.error('Not connected to exchange');

    const args = this.getRawArgs(ctx);
    const mode = args[1] ? MODES[args[1].toLowerCase()] : undefined;
    const symbolIndex = mode ? 2 : 1;
    const symbolArg = args[symbolIndex];
    const symbol = symbolArg ? this.validateSymbols(exchange, [symbolArg])[0] : ctx.symbol;
    if (symbolArg && !symbol) {
      return this.error(
        mode
          ? `${marketRefusal(exchange, symbolArg) ?? `Unknown symbol '${symbolArg}'.`} Nothing was changed.`
          : `marginmode: '${symbolArg}' is not cross, isolated or a loaded symbol.`,
      );
    }
    const invalid = this.refuseUnknownArgs(ctx, symbolArg ? [1, symbolIndex] : [1]);
    if (invalid) return invalid;
    if (!symbol) return this.error('No symbol selected. Use marginmode [cross|isolated] SYMBOL.');

    if (!mode) return this.printMarginMode(ctx, exchange, symbol);

    // Engines settle a spot switch locally without a request (Hyperliquid merged spot).
    if (exchange.store?.markets?.find((market) => market.symbol === symbol)?.isSpot) {
      return this.error(`${symbol} is a spot market, which has no margin mode. Nothing was changed.`);
    }
    const metadata = metadataFor(exchange.name);
    if (metadata && !metadata.marginTypes.includes(mode)) {
      return this.error(
        `${metadata.prettyName} does not support ${mode} margin (supported: ${metadata.marginTypes.join(', ')}). Nothing was changed.`,
      );
    }
    // A single-mode venue's engine settles the switch locally with no request (WOO
    // cross), which would report success over a position still held in the other mode.
    if (metadata?.marginTypes.length === 1) {
      const current = this.knownMarginType(exchange, symbol);
      if (current && current !== mode) {
        return this.error(
          `${symbol} is on ${current} margin, and ${metadata.prettyName} cannot switch it through the API. Nothing was changed.`,
        );
      }
      this.printInfo(
        ctx,
        `${symbol}: ${metadata.prettyName} supports only ${mode} margin, so there is nothing to switch.`,
      );
      return this.success();
    }
    if (!exchange.changeMarginType) {
      return this.error(`${exchange.name} does not support switching margin mode. Nothing was changed.`);
    }
    if (this.simulationGate(ctx)) return this.success();

    try {
      await exchange.changeMarginType(mode === MarginType.Isolated, symbol);
    } catch (e) {
      return this.failure(e, `Failed to switch ${symbol} to ${mode} margin: ${(e as Error).message}`);
    }
    const venue = metadata?.prettyName ?? exchange.name;
    const scope = ACCOUNT_WIDE_MARGIN_VENUES.has(exchange.name) ? ` (${venue} applies it account-wide)` : '';
    this.printSuccess(ctx, `${symbol} margin mode set to ${mode}${scope}`);
    // BloFin accepts the switch but leaves symbols with open positions on their old mode.
    const store = exchange.store;
    const busy = (store?.positions ?? []).some((p) => p.contracts !== 0) || (store?.orders ?? []).length > 0;
    if (exchange.name === 'blofin' && busy) {
      this.printWarning(
        ctx,
        'Open positions or orders: symbols with an open position may keep their previous margin mode until it is closed. Check with marginmode SYMBOL.',
      );
    }
    return this.success();
  }

  private async printMarginMode(
    ctx: CommandContext,
    exchange: NonNullable<CommandContext['exchange']>,
    symbol: string,
  ): Promise<CommandResult> {
    let marginType = this.knownMarginType(exchange, symbol);
    if (!marginType && exchange.fetchLeverageForSymbol) {
      try {
        marginType = (await exchange.fetchLeverageForSymbol(symbol))?.marginType;
        // Leverage can be known before the mode is; selecting the coin reads the account's own.
        if (!marginType && exchange.updateSymbolMetadata) {
          await exchange.updateSymbolMetadata(symbol);
          marginType = this.knownMarginType(exchange, symbol);
        }
      } catch (e) {
        return this.error(`Failed to read ${symbol} margin mode: ${(e as Error).message}`);
      }
    }
    if (!marginType) {
      this.printInfo(ctx, `${symbol}: margin mode unknown — the venue did not report one.`);
      return this.success();
    }
    this.printInfo(ctx, `${symbol}: ${marginType}`);
    return this.success();
  }

  private knownMarginType(exchange: NonNullable<CommandContext['exchange']>, symbol: string): MarginType | undefined {
    const position = (exchange.store?.positions ?? []).find((p) => p.symbol === symbol && p.contracts !== 0);
    return position?.marginType ?? exchange.store?.fetchedLeverage?.[symbol]?.marginType;
  }
}
