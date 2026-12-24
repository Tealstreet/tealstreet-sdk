import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { combineCloseFailures, confirmClosed, noneOpen, sentClose, type SentClose } from '../../order/confirmClosed';
import { nativeCloseSize, prepareCliOrder } from '../../order/prepareCliOrder';
import { OrderSide, OrderType, PlaceOrderOpts, PositionSide, type Position } from '@tealstreet/safe-cex/src/types';
import { assertCloseLikeOrderAmount } from '@tealstreet/script-api-core/src/order/orderPricing';
import { serializeCommandError, type SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import { closeSelectorOf, isSizeToken } from '../../order/orderTokens';

const MAY_BE_OPEN = "but the position list isn't complete, so one may still be open";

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

    const positions = exchange.store?.positions ?? [];
    const complete = exchange.store?.loaded?.positionsComplete === true;
    const side = onlyLongs ? PositionSide.Long : onlyShorts ? PositionSide.Short : undefined;
    const kind = side ? `${side} position` : 'position';
    const unmatched: string[] = [];
    const targets: Position[] = [];
    for (const symbol of possibleSymbols) {
      const symbolPositions = positions.filter(
        (position) =>
          position.symbol === symbol &&
          position.contracts !== 0 &&
          (!onlyShorts && !onlyLongs
            ? true
            : onlyShorts
              ? position.side === PositionSide.Short
              : onlyLongs
                ? position.side === PositionSide.Long
                : false),
      );

      if (symbolPositions.length === 0) unmatched.push(symbol);
      if (sizeArg && symbolPositions.length > 1) {
        return this.error(
          `Multiple positions on ${symbol} — use 'close long <size>' or 'close short <size>' to disambiguate`,
        );
      }
      targets.push(...symbolPositions);
    }

    let placed = 0;
    let refused: SerializedCommandError | undefined;
    const fullCloses: SentClose[] = [];
    for (const position of targets) {
      const { symbol } = position;
      let sending = false;
      try {
        let amount: number;
        let full: number;
        if (sizeArg) {
          try {
            amount = this.parseSizeAndConvertIfUsd(exchange, symbol, sizeArg, true, position.side, 'position');
          } catch (e) {
            if (placed > 0) throw e;
            return this.error((e as Error).message);
          }
          // Cap at the position size — `close 200%` should not flip the
          // position. Both sides must be NATIVE for the comparison to mean
          // anything; `position.contracts` is base.
          full = nativeCloseSize(exchange, position);
          amount = this.capCloseAmount(exchange, symbol, amount, full);
        } else {
          full = nativeCloseSize(exchange, position);
          amount = full;
        }

        const order: PlaceOrderOpts = {
          symbol,
          side: position.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
          type: OrderType.Market,
          amount,
          reduceOnly: true,
        };

        const prepared = prepareCliOrder(exchange, order, this.cutNotice(ctx));
        sending = true;
        const orderIds = await exchange.placeOrder(prepared);
        placed++;
        if (amount >= full) fullCloses.push(sentClose(position, orderIds));
      } catch (e) {
        // Thrown alone, a later leg's refusal would hide the closes already accepted.
        if (placed === 0) throw e;
        this.printError(ctx, `${symbol}: ${(e as Error).message}`);
        const error = serializeCommandError(e);
        refused = { ...error, outcome: sending ? (error.outcome ?? 'unknown') : 'notSent' };
        break;
      }
    }
    const stillOpen = await confirmClosed(exchange, fullCloses);
    const failure = combineCloseFailures(refused ? [refused] : [], stillOpen, placed);
    const mayBeOpen =
      unmatched.length > 0
        ? `No ${kind} is listed on ${unmatched.join(', ')}, ${MAY_BE_OPEN}.`
        : `Another position on ${possibleSymbols.join(', ')} may still be open: the position list isn't complete.`;
    if (failure) return this.failed(failure, complete || (sizeArg && unmatched.length === 0) ? '' : mayBeOpen);

    // A partial close names one position, so only a symbol with none, or a full close's other leg, can be missing.
    const proven =
      complete ||
      (sizeArg && unmatched.length === 0) ||
      (await noneOpen(
        exchange,
        (symbol, open) =>
          (sizeArg ? unmatched : possibleSymbols).includes(symbol) &&
          (!side || !open || open === side) &&
          !targets.some((target) => target.symbol === symbol && target.side === open),
      ));
    const none = `No open ${kind} on ${unmatched.join(', ')}`;
    if (targets.length === 0) {
      if (!proven) return this.error(`${mayBeOpen} Nothing was closed. Check your positions.`);
      this.printInfo(ctx, none);
      return this.success();
    }

    this.printSuccess(ctx, sizeArg && fullCloses.length < placed ? 'Partial close placed' : 'Positions closed');
    if (!proven) return this.failed(undefined, mayBeOpen);
    if (unmatched.length > 0) this.printWarning(ctx, none);
    return this.success();
  }

  /** `mayBeOpen` names what an incomplete list may have left out: the listed closes alone don't settle the command. */
  private failed(failure: SerializedCommandError | undefined, mayBeOpen: string): CommandResult {
    const unsent = failure?.outcome === 'notSent';
    const message = [failure?.message, mayBeOpen && !unsent ? `${mayBeOpen} Check your positions.` : '']
      .filter(Boolean)
      .join(' ');
    const outcome = mayBeOpen && !unsent ? 'unknown' : failure?.outcome;
    return { ...this.error(message), errorDetails: { ...failure, message, outcome } };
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

  private capCloseAmount(
    exchange: NonNullable<CommandContext['exchange']>,
    symbol: string,
    requested: number,
    full: number,
  ): number {
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) throw new Error(`Market data not found for symbol ${symbol}`);
    // A position cap must not hide an invalid explicit native quantity.
    assertCloseLikeOrderAmount(requested, { type: OrderType.Market, reduceOnly: true }, market, exchange.name);
    return Math.min(Math.abs(requested), full);
  }

  private async executeGlobalClose(
    ctx: CommandContext,
    exchange: NonNullable<CommandContext['exchange']>,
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
    const complete = exchange.store?.loaded?.positionsComplete === true;
    const allOpen = (exchange.store?.positions ?? []).filter((p) => p.contracts !== 0);

    let targets = allOpen;
    if (head === 'longs') {
      targets = allOpen.filter((p) => p.side === PositionSide.Long);
    } else if (head === 'shorts') {
      targets = allOpen.filter((p) => p.side === PositionSide.Short);
    }
    // 'allpos' / 'all' → every open position, no filter.

    // Drop whitelisted symbols before counting / firing. Whitelist is
    // a soft safety net for "I never want this auto-touched" — most
    // useful for long-term holds that share an exchange with active
    // trading positions.
    const store = ctx.preprocessStore;
    const skipped: string[] = [];
    if (store) {
      const before = targets;
      targets = before.filter((p) => {
        if (store.isWhitelisted(p.symbol)) {
          skipped.push(p.symbol);
          return false;
        }
        return true;
      });
    }

    const label = head === 'longs' ? 'long' : head === 'shorts' ? 'short' : 'open';
    const nothingElseOpen = async () =>
      complete ||
      (await noneOpen(
        exchange,
        (symbol, side) =>
          (label === 'open' || !side || side === label) &&
          !store?.isWhitelisted(symbol) &&
          !targets.some((target) => target.symbol === symbol && target.side === side),
      ));

    if (targets.length === 0) {
      const skippedNote =
        skipped.length > 0 ? ` (skipped whitelisted: ${[...new Set(skipped)].sort().join(', ')})` : '';
      if (!(await nothingElseOpen())) {
        return this.error(
          `No ${label} positions are listed, ${MAY_BE_OPEN}. Nothing was closed. Check your positions.${skippedNote}`,
        );
      }
      this.printInfo(ctx, `No open ${label === 'open' ? '' : `${label} `}positions${skippedNote}`);
      return this.success();
    }
    if (skipped.length > 0) {
      this.printWarning(ctx, `Skipping whitelisted: ${[...new Set(skipped)].sort().join(', ')}`);
    }

    let placed = 0;
    const fullCloses: SentClose[] = [];
    const failures: SerializedCommandError[] = [];
    for (const position of targets) {
      // Per-position: a global close walks every open position, and one symbol
      // whose market has not loaded must not abort the rest of the sweep.
      //
      // SIZING is inside the try, not just the placement. `nativeCloseSize`
      // refuses a missing market, and it used to sit outside this block — so
      // one unloaded symbol would have thrown past the catch and killed the
      // sweep, which is the regression this comment was written about.
      let sending = false;
      try {
        const full = nativeCloseSize(exchange, position);
        const amount = sizeArg
          ? this.capCloseAmount(
              exchange,
              position.symbol,
              this.parseSizeAndConvertIfUsd(exchange, position.symbol, sizeArg, true, position.side, 'position'),
              full,
            )
          : full;

        const order: PlaceOrderOpts = {
          symbol: position.symbol,
          side: position.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
          type: OrderType.Market,
          amount,
          reduceOnly: true,
        };

        const prepared = prepareCliOrder(exchange, order, this.cutNotice(ctx));
        sending = true;
        const orderIds = await placeOrder(prepared);
        placed++;
        if (amount >= full) fullCloses.push(sentClose(position, orderIds));
      } catch (e) {
        this.printError(ctx, `${position.symbol}: ${(e as Error).message}`);
        const error = serializeCommandError(e);
        failures.push({ ...error, outcome: sending ? (error.outcome ?? 'unknown') : 'notSent' });
      }
    }

    const failure = combineCloseFailures(failures, await confirmClosed(exchange, fullCloses), placed);
    const others = `Other ${label === 'open' ? '' : `${label} `}positions may still be open: the position list isn't complete.`;
    if (failure) return this.failed(failure, complete ? '' : others);

    this.printSuccess(
      ctx,
      fullCloses.length === placed
        ? `Closed ${placed} ${label} position(s)`
        : `Partial close placed on ${placed} ${label} position(s)`,
    );
    if (!(await nothingElseOpen())) return this.failed(undefined, others);
    return this.success();
  }
}
