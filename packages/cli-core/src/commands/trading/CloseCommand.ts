import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { nativeCloseSize, prepareCliOrder } from '../../order/prepareCliOrder';
import {
  OrderSide,
  OrderType,
  type PlaceOrderOpts,
  type Position,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import { assertCloseLikeOrderAmount } from '@tealstreet/script-api-core/src/order/orderPricing';
import { closeSelectorOf, isSizeToken } from '../../order/orderTokens';
import { provePositions } from '../../order/positionProof';

type Exchange = NonNullable<CommandContext['exchange']>;

const UNCONFIRMED = "but the position list couldn't be confirmed, so";
const legOf = ({ symbol, side }: Pick<Position, 'symbol' | 'side'>): string => `${symbol}:${side}`;

/**
 * Close command - closes positions, optionally partial.
 *
 * Forms:
 *   close                                — fully close focused symbol
 *   close <SYMBOL[,SYMBOL]>              — fully close named symbols
 *   close long | short [SYMBOL]          — fully close one hedge side
 *   close longs                          — close ALL long positions (global)
 *   close shorts                         — close ALL short positions (global)
 *   close allpos | close all             — close every open position
 *   close longs <size>                   — partial-close every long
 *   close shorts <size> / close allpos <size> — same for shorts / all
 *   close <size> [SYMBOL]                — partial close. Size may be
 *     `$100` / `100$` / `50%` / `50%bal` / `50%pos`. Bare numbers
 *     throw per Phase 0 decision 1.
 *
 * Partial closes are reduce-only market orders sized through
 * `parseSizeAndConvertIfUsd` with the position-scope default. If
 * there are two positions on a hedge symbol and no `long`/`short`
 * disambiguator, partial close errors rather than guessing.
 */
export class CloseCommand extends TradingBaseCommand {
  readonly name = 'close';
  readonly description = 'Close a position fully or partially';
  readonly category = CommandCategory.Trading;
  readonly aliases = ['c'];
  readonly examples = [
    'close',
    'close short',
    'close short WIFUSDT',
    'close short WIFUSDT,ETHUSDT',
    'close long',
    'close long BTCUSDT',
    'close longs',
    'close shorts',
    'close allpos',
    'close all',
    'close longs 50%',
    'close BTCUSDT',
    'close 50%',
    'close $100',
    'close 100$ ETHUSDT',
  ];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (this.simulationGate(ctx)) return this.success();
    const exchange = ctx.exchange;
    if (!exchange) {
      return this.error('Not connected to exchange');
    }
    if (!exchange.placeOrder) {
      return this.error('Exchange does not support placing orders');
    }

    const args = this.getRawArgs(ctx);
    const assignment = this.refuseOrderAssignments(ctx);
    if (assignment) return assignment;
    const selector = closeSelectorOf(args[1]);
    const onlyLongs = selector?.kind === 'side' && selector.side === 'long';
    const onlyShorts = selector?.kind === 'side' && selector.side === 'short';
    if ((onlyLongs || onlyShorts) && args.length === 3 && closeSelectorOf(args[2])?.kind === 'side') {
      if (this.validateSymbols(exchange, [args[2]]).length > 0) this.refuseAmbiguousOrderToken(args[2]);
      return this.error('Cannot have both long and short closing requests');
    }
    const global = selector?.kind === 'global';
    const size = this.findSizeToken(args);
    const consumed = size ? [args.indexOf(size)] : [];
    if (global || onlyLongs || onlyShorts) consumed.push(1);
    const possibleSymbols: string[] = [];
    if (!global) {
      for (let i = 1; i <= 3 && i < args.length; i++) {
        if (consumed.includes(i)) continue;
        const symbols = this.validateSymbols(exchange, args[i].split(','));
        if (symbols.length > 0) {
          consumed.push(i);
          possibleSymbols.push(...symbols);
        }
      }
    }
    const invalid = this.refuseUnknownArgs(ctx, consumed);
    if (invalid) return invalid;

    // Global "close every position" / side-filtered variants. These run
    // before the per-symbol path below so a `longs` / `shorts` / `allpos`
    // / `all` head doesn't fall into the symbol-resolution code that
    // assumes a single focused symbol.
    if (global) {
      return this.executeGlobalClose(ctx, exchange, args, args[1].toLowerCase());
    }

    // Detect a partial-close size token. It can appear as args[1] or
    // (after long/short) args[2]. Bare numbers are deliberately not
    // detected here — they fall through to the symbol-validate path
    // and end up in "no position" land if not a symbol.
    const sizeArg = this.findSizeToken(args);

    this.assertUniqueSymbols(possibleSymbols);

    if (possibleSymbols.length === 0) {
      possibleSymbols.push(ctx.symbol);
    }

    const side = onlyLongs ? PositionSide.Long : onlyShorts ? PositionSide.Short : undefined;
    const held = side ? `${side} position` : 'position';
    const openOn = (symbol: string) => this.openPositions(exchange, side).filter((p) => p.symbol === symbol);
    const sent = new Set<string>();
    const sentOn = (symbol: string) =>
      [PositionSide.Long, PositionSide.Short].filter((leg) => sent.has(legOf({ symbol, side: leg }))).length;

    // Symbols whose listed rows may not be the whole answer: none, or one leg where the account can hold two.
    const hedged = (p: Position) => exchange.store?.options?.isHedged || p.positionMode === PositionMode.Hedged;
    const unsure = possibleSymbols.filter((symbol) => {
      const rows = openOn(symbol);
      return rows.length === 0 || (!side && rows.some(hedged) && new Set(rows.map((p) => p.side)).size === 1);
    });

    const closeListed = async (symbols: readonly string[]): Promise<CommandResult | undefined> => {
      // Filtered before the first send: one leg can be two rows, such as cross and isolated.
      for (const position of symbols.flatMap(openOn).filter((p) => !sent.has(legOf(p)))) {
        let order: PlaceOrderOpts;
        try {
          order = this.closeOrder(exchange, position, sizeArg);
        } catch (e) {
          if (sizeArg) return this.error((e as Error).message);
          throw e;
        }
        await exchange.placeOrder!(prepareCliOrder(exchange, order));
        sent.add(legOf(position));
      }
      return undefined;
    };

    const prove = provePositions(exchange);
    // A second leg makes a partial close ambiguous, so that one looks first. A full close sends what it sees at once.
    let leftOut = sizeArg && unsure.length > 0 ? await prove() : undefined;
    const ambiguous = sizeArg && possibleSymbols.find((symbol) => openOn(symbol).length > 1);
    if (ambiguous) {
      return this.error(
        `Multiple positions on ${ambiguous} — use 'close long <size>' or 'close short <size>' to disambiguate`,
      );
    }
    const refused = await closeListed(possibleSymbols);
    if (refused) return refused;
    if (!sizeArg && unsure.length > 0) {
      leftOut = await prove();
      await closeListed(unsure);
    }

    const proven = (symbol: string) => leftOut !== undefined && !leftOut.includes(symbol);
    const flat = unsure.filter((symbol) => sentOn(symbol) === 0 && proven(symbol));
    const unlisted = unsure.filter((symbol) => sentOn(symbol) === 0 && !proven(symbol));
    const oneLeg = unsure.filter((symbol) => sentOn(symbol) === 1 && !side && !proven(symbol));
    const notes: string[] = [];
    if (flat.length > 0) notes.push(`No ${held} open on ${flat.join(', ')}`);
    if (unlisted.length > 0)
      notes.push(`No ${held} is listed on ${unlisted.join(', ')}, ${UNCONFIRMED} one may still be open`);
    if (oneLeg.length > 0)
      notes.push(`Only one side is listed on ${oneLeg.join(', ')}, ${UNCONFIRMED} the other may still be open`);

    if (sent.size > 0) this.printSuccess(ctx, sizeArg ? 'Partial close placed' : 'Positions closed');
    else notes.push('Nothing was closed');
    if (unlisted.length + oneLeg.length > 0) return this.mayBeOpen(notes.join('. '));
    if (sent.size === 0) return this.error(`${notes.join('. ')}.`);
    if (flat.length > 0) this.printWarning(ctx, notes.join('. '));
    return this.success();
  }

  private mayBeOpen(says: string): CommandResult {
    const message = `${says}. Check your positions.`;
    return { ...this.error(message), errorDetails: { message, outcome: 'unknown' } };
  }

  private openPositions(exchange: Exchange, side?: PositionSide): Position[] {
    return (exchange.store?.positions ?? []).filter((p) => p.contracts !== 0 && (!side || p.side === side));
  }

  /** The reduce-only market order that closes `position`, or `sizeArg` of it. */
  private closeOrder(exchange: Exchange, position: Position, sizeArg: string | null): PlaceOrderOpts {
    const { symbol, side } = position;
    // Cap at the position size — `close 200%` should not flip the position. Both
    // must be NATIVE for the comparison to mean anything; `contracts` is base.
    const full = nativeCloseSize(exchange, position);
    return {
      symbol,
      side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
      type: OrderType.Market,
      amount: sizeArg
        ? this.capCloseAmount(
            exchange,
            symbol,
            this.parseSizeAndConvertIfUsd(exchange, symbol, sizeArg, true, side, 'position'),
            full,
          )
        : full,
      reduceOnly: true,
    };
  }

  /** Returns the first arg that looks like a USD size or percent. */
  private findSizeToken(args: string[]): string | null {
    for (let i = 1; i < args.length; i++) {
      const a = args[i];
      if (!a) continue;
      if (isSizeToken(a)) return a;
    }
    return null;
  }

  private capCloseAmount(exchange: Exchange, symbol: string, requested: number, full: number): number {
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) throw new Error(`Market data not found for symbol ${symbol}`);
    // A position cap must not hide an invalid explicit native quantity.
    assertCloseLikeOrderAmount(requested, { type: OrderType.Market, reduceOnly: true }, market, exchange.name);
    return Math.min(Math.abs(requested), full);
  }

  private async executeGlobalClose(
    ctx: CommandContext,
    exchange: Exchange,
    args: string[],
    head: 'longs' | 'shorts' | 'allpos' | 'all' | string,
  ): Promise<CommandResult> {
    const placeOrder = exchange.placeOrder;
    // execute() already gated on placeOrder being defined, but the
    // type narrowing doesn't carry across the helper boundary.
    if (!placeOrder) {
      return this.error('Exchange does not support placing orders');
    }
    const sizeArg = this.findSizeToken(args);
    const side = head === 'longs' ? PositionSide.Long : head === 'shorts' ? PositionSide.Short : undefined;
    const label = side ?? 'open';
    const held = side ? `${side} position` : 'position';

    // Drop whitelisted symbols before counting / firing. Whitelist is
    // a soft safety net for "I never want this auto-touched" — most
    // useful for long-term holds that share an exchange with active
    // trading positions.
    const whitelisted = (symbol: string) => ctx.preprocessStore?.isWhitelisted(symbol) ?? false;
    const attempted = new Set<string>();
    const skipped = new Set<string>();

    const closeListed = async (): Promise<void> => {
      const rows = this.openPositions(exchange, side).filter((p) => !attempted.has(legOf(p)));
      const kept = new Set(rows.map((p) => p.symbol).filter((symbol) => whitelisted(symbol) && !skipped.has(symbol)));
      kept.forEach((symbol) => skipped.add(symbol));
      const targets = rows.filter((p) => !whitelisted(p.symbol));
      if (kept.size > 0 && targets.length + attempted.size > 0)
        this.printWarning(ctx, `Skipping whitelisted: ${[...kept].sort().join(', ')}`);
      if (targets.length === 0) return;

      let placed = 0;
      for (const position of targets) {
        attempted.add(legOf(position));
        // Per-position: a global close walks every open position, and one symbol
        // whose market has not loaded must not abort the rest of the sweep. Sizing
        // is inside the try too, because `nativeCloseSize` refuses a missing market.
        try {
          await placeOrder(prepareCliOrder(exchange, this.closeOrder(exchange, position, sizeArg)));
          placed++;
        } catch (e) {
          this.printError(ctx, `${position.symbol}: ${(e as Error).message}`);
        }
      }
      this.printSuccess(
        ctx,
        sizeArg ? `Partial close placed on ${placed} ${label} position(s)` : `Closing ${placed} ${label} position(s)`,
      );
    };

    const prove = provePositions(exchange);
    await closeListed();
    // The listed ones never wait for this read. It may show positions the store didn't have yet.
    const leftOut = await prove();
    await closeListed();

    const skippedNote = skipped.size > 0 ? ` (skipped whitelisted: ${[...skipped].sort().join(', ')})` : '';
    if (!leftOut || leftOut.some((symbol) => !whitelisted(symbol))) {
      return this.mayBeOpen(
        attempted.size > 0
          ? `This covers only the listed positions. The position list couldn't be confirmed, so another ${held} may still be open`
          : `No ${label} positions are listed, ${UNCONFIRMED} one may still be open. Nothing was closed${skippedNote}`,
      );
    }
    if (attempted.size === 0) this.printInfo(ctx, `(no ${side ? head : label} positions to close)${skippedNote}`);
    return this.success();
  }
}
