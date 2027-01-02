import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { combineCloseFailures, confirmClosed, sentClose, type SentClose } from '../../order/confirmClosed';
import { notSent } from '../../order/orderOutcome';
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
import { serializeCommandError, type SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import { closeSelectorOf, isSizeToken, parseOrderSize } from '../../order/orderTokens';
import { closeNeedsRead, positionsStale, provePositions, readPositionsNow } from '../../order/positionProof';
import { otherStillOpenText } from '../../order/secondPositionText';
import { secondPositionOf, type SecondPosition } from '@tealstreet/safe-cex/src/store/secondPosition';
import type { PositionList } from '../../types';

type Exchange = NonNullable<CommandContext['exchange']>;

const UNCONFIRMED = "but the position list couldn't be confirmed, so";
/** What one command's closes came to. A leg is attempted once, however it ends. */
interface Closes {
  readonly attempted: Set<string>;
  readonly full: SentClose[];
  readonly refused: SerializedCommandError[];
  /** Orders the exchange accepted, also those of partial closes. */
  readonly orderIds: string[];
  /** The positions behind fully closed ones, which these closes did not touch. */
  others: SecondPosition[];
  placed: number;
}

const newCloses = (): Closes => ({ attempted: new Set(), full: [], refused: [], orderIds: [], others: [], placed: 0 });

/** A size other than the whole position (`100%` or more), which needs no size of its own. */
const isPart = (sizeArg: string | null): boolean => {
  if (!sizeArg) return false;
  const parsed = parseOrderSize(sizeArg, { allowPercent: true, defaultPercentScope: 'position' });
  return !(
    parsed.ok &&
    parsed.size.kind === 'percent' &&
    parsed.size.scope === 'position' &&
    parsed.size.percent >= 100
  );
};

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
    const closes = newCloses();
    const attemptedOn = (symbol: string) =>
      [PositionSide.Long, PositionSide.Short].filter((leg) => closes.attempted.has(legOf({ symbol, side: leg })))
        .length;

    // Symbols whose listed rows may not be the whole answer: none, one leg where the account can hold two, or any from
    // an out-of-date list, where even the side can have changed.
    const stale = positionsStale(exchange);
    const hedged = (p: Position) => exchange.store?.options?.isHedged || p.positionMode === PositionMode.Hedged;
    const unsure = possibleSymbols.filter((symbol) => {
      const rows = openOn(symbol);
      return stale || rows.length === 0 || (!side && rows.some(hedged) && new Set(rows.map((p) => p.side)).size === 1);
    });

    const closeListed = async (symbols: readonly string[]): Promise<void> => {
      // Filtered before the first send: one leg can be two rows, such as cross and isolated.
      for (const position of symbols.flatMap(openOn).filter((p) => !closes.attempted.has(legOf(p)))) {
        // After a refused leg the rest are not sent.
        const error =
          closes.refused.length > 0
            ? this.skipClose(position, closes)
            : await this.sendClose(ctx, exchange, position, sizeArg, closes);
        // Thrown alone, a later leg's refusal would hide the closes already accepted.
        if (error && closes.placed === 0) throw error;
        if (error) this.printError(ctx, `${position.symbol}: ${error.message}`);
      }
    };

    const prove = provePositions(exchange);
    const waiting = possibleSymbols.flatMap(openOn).filter((p) => closeNeedsRead(exchange, p.symbol));
    // A second leg makes a partial close ambiguous, and an old size makes it wrong, so those look first. A full close
    // sends what it sees at once, unless it is a plain order.
    let leftOut: readonly string[] | undefined;
    const part = stale && isPart(sizeArg);
    if (part || waiting.length > 0) {
      leftOut = await this.readFirst(exchange, () => possibleSymbols.flatMap(openOn), waiting, part, closes);
      if (closes.refused.length > 0) return this.nothingSent(closes);
    } else if (sizeArg && unsure.length > 0) leftOut = await prove();
    const ambiguous = sizeArg && possibleSymbols.find((symbol) => openOn(symbol).length > 1);
    if (ambiguous) {
      return this.error(
        `Multiple positions on ${ambiguous} — use 'close long <size>' or 'close short <size>' to disambiguate`,
      );
    }
    try {
      await closeListed(possibleSymbols);
    } catch (e) {
      const [refused] = closes.refused;
      if (sizeArg && refused?.outcome === 'notSent') return this.failed(refused, '');
      throw e;
    }
    if (!sizeArg && waiting.length === 0 && unsure.length > 0) {
      leftOut = await prove();
      await closeListed(unsure);
    }

    const { stillOpen, list } = await confirmClosed(exchange, closes.full);
    if (list) leftOut = this.leftOutOf(list, closes, side);
    const proven = (symbol: string) => leftOut !== undefined && !leftOut.includes(symbol);
    const flat = unsure.filter((symbol) => attemptedOn(symbol) === 0 && proven(symbol));
    const unlisted = unsure.filter((symbol) => attemptedOn(symbol) === 0 && !proven(symbol));
    const oneLeg = unsure.filter((symbol) => attemptedOn(symbol) === 1 && !side && !proven(symbol));
    const notes: string[] = [];
    const none = flat.length > 0 ? `No open ${held} on ${flat.join(', ')}` : '';
    if (none && closes.attempted.size === 0) notes.push(none);
    if (unlisted.length > 0)
      notes.push(`No ${held} is listed on ${unlisted.join(', ')}, ${UNCONFIRMED} one may still be open`);
    if (oneLeg.length > 0)
      notes.push(`Only one side is listed on ${oneLeg.join(', ')}, ${UNCONFIRMED} the other may still be open`);

    if (closes.attempted.size === 0) {
      if (unlisted.length > 0) return this.failed(undefined, [...notes, 'Nothing was closed'].join('. '));
      this.printInfo(ctx, none);
      return this.success();
    }
    const partial = sizeArg && closes.full.length < closes.placed;
    const failed = this.settle(ctx, closes, stillOpen, notes.join('. '), () => {
      if (partial) return 'Partial close placed';
      return notes.length > 0 ? `Closed ${closes.placed} listed position(s)` : 'Positions closed';
    });
    if (none) this.printWarning(ctx, none);
    return failed ?? this.success();
  }

  /** Sends one close. A refusal is kept in `closes` and returned: the caller decides what else to send. */
  private async sendClose(
    ctx: CommandContext,
    exchange: Exchange,
    position: Position,
    sizeArg: string | null,
    closes: Closes,
  ): Promise<Error | undefined> {
    closes.attempted.add(legOf(position));
    // Before the send: the other position is listed once this one is gone.
    const other = secondPositionOf(exchange.secondPositions, position);
    // In one-way mode it can be on the other side, which a sweep closes next.
    closes.others = closes.others.filter((p) => legOf(p) !== legOf(position) || p.marginType !== position.marginType);
    let sending = false;
    try {
      const { order, full } = this.closeOrder(exchange, position, sizeArg);
      const prepared = prepareCliOrder(exchange, order, this.cutNotice(ctx));
      sending = true;
      const orderIds = await exchange.placeOrder!(prepared);
      closes.placed++;
      closes.orderIds.push(...(orderIds ?? []));
      if (order.amount >= full) {
        closes.full.push(sentClose(position, orderIds, other));
        if (other) closes.others.push(other);
      }
      return undefined;
    } catch (e) {
      const error = serializeCommandError(e);
      closes.refused.push({ ...error, outcome: sending ? (error.outcome ?? 'unknown') : 'notSent' });
      // A size that can't be worked out is refused before the request, so the command may be sent again.
      return sending ? (e as Error) : notSent(e);
    }
  }

  /**
   * Asks the exchange before a close an old size makes wrong: a `part` of one can be the whole position, and one of the
   * `plain` orders could open the other side. Refuses each such leg it gave no size for, and a plain one now on the
   * other side. Resolves with the symbols its list leaves out, if it answered.
   */
  private async readFirst(
    exchange: Exchange,
    listed: () => Position[],
    plain: readonly Position[],
    part: boolean,
    closes: Closes,
  ): Promise<readonly string[] | undefined> {
    let skipped: readonly string[] | undefined;
    let cause = 'the exchange’s answer left it out';
    try {
      ({ skipped } = await readPositionsNow(exchange));
    } catch (e) {
      cause = serializeCommandError(e).message.replace(/\.$/, '');
    }
    const was = (symbol: string) => plain.filter((p) => p.symbol === symbol).map(legOf);
    const asked = listed().filter((p) => part || was(p.symbol).length > 0 || closeNeedsRead(exchange, p.symbol));
    const now = new Set(asked.map(legOf));
    for (const leg of asked) {
      const { symbol, side } = leg;
      const unread = !skipped || skipped.includes(symbol);
      const flipped = was(symbol).length > 0 && !was(symbol).some((old) => now.has(old));
      if (closes.attempted.has(legOf(leg)) || (!unread && !flipped)) continue;
      closes.attempted.add(legOf(leg));
      const message = unread
        ? `Couldn’t read your ${symbol} position, so the close wasn’t sent: ${cause}.`
        : `Your ${symbol} position is now ${side}, so the close wasn’t sent.`;
      closes.refused.push({ message, outcome: 'notSent' });
    }
    return skipped;
  }

  /** The answer when every leg was refused and nothing sent. */
  private nothingSent(closes: Closes): CommandResult {
    const said = new Set(closes.refused.map(({ message }) => message));
    return this.failed({ message: [...said].join(' '), outcome: 'notSent' }, '');
  }

  private skipClose(position: Position, closes: Closes): Error {
    closes.attempted.add(legOf(position));
    closes.refused.push({ message: 'not sent', outcome: 'notSent' });
    return new Error('not sent');
  }

  /** The symbols a proven list can't account for: skipped, or open with no close sent. */
  private leftOutOf(list: PositionList, closes: Closes, side?: PositionSide): string[] {
    const open = list.open.filter(
      (row) => row.contracts !== 0 && (!side || row.side === side) && !closes.attempted.has(legOf(row)),
    );
    return [...list.skipped, ...open.map((row) => row.symbol)];
  }

  /**
   * Prints `said` only when no close was refused or is still open. `unsure` names what the position list may have left
   * out. Returns the failure, if any.
   */
  private settle(
    ctx: CommandContext,
    closes: Closes,
    stillOpen: Error | undefined,
    unsure: string,
    said: () => string,
  ): CommandResult | undefined {
    const failure = combineCloseFailures(closes.refused, stillOpen, closes);
    if (!failure) this.printSuccess(ctx, said());
    const { exchange } = ctx;
    if (exchange) closes.others.forEach((other) => this.printWarning(ctx, otherStillOpenText(exchange, other)));
    return failure || unsure ? this.failed(failure, unsure) : undefined;
  }

  private failed(failure: SerializedCommandError | undefined, unsure: string): CommandResult {
    const says = [unsure && `${unsure}.`, failure?.message].filter(Boolean).join(' ');
    const message = unsure && !says.includes('Check your positions') ? `${says} Check your positions.` : says;
    return {
      ...this.error(message),
      errorDetails: { ...failure, message, outcome: unsure ? 'unknown' : failure?.outcome },
    };
  }

  private openPositions(exchange: Exchange, side?: PositionSide): Position[] {
    return (exchange.store?.positions ?? []).filter((p) => p.contracts !== 0 && (!side || p.side === side));
  }

  /** The reduce-only market order that closes `position`, or `sizeArg` of it. `full` is the whole of it. */
  private closeOrder(
    exchange: Exchange,
    position: Position,
    sizeArg: string | null,
  ): { order: PlaceOrderOpts; full: number } {
    const { symbol, side } = position;
    // Cap at the position size — `close 200%` should not flip the position. Both
    // must be NATIVE for the comparison to mean anything; `contracts` is base.
    const full = nativeCloseSize(exchange, position);
    const amount = sizeArg
      ? this.capCloseAmount(
          exchange,
          symbol,
          this.parseSizeAndConvertIfUsd(exchange, symbol, sizeArg, true, side, 'position'),
          full,
        )
      : full;
    const order: PlaceOrderOpts = {
      symbol,
      side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
      type: OrderType.Market,
      amount,
      reduceOnly: true,
    };
    return { order, full };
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
    head: string,
  ): Promise<CommandResult> {
    const sizeArg = this.findSizeToken(args);
    const side = head === 'longs' ? PositionSide.Long : head === 'shorts' ? PositionSide.Short : undefined;
    const label = side ?? 'open';
    const held = side ? `${side} position` : 'position';

    // Drop whitelisted symbols before counting / firing. Whitelist is
    // a soft safety net for "I never want this auto-touched" — most
    // useful for long-term holds that share an exchange with active
    // trading positions.
    const whitelisted = (symbol: string) => ctx.preprocessStore?.isWhitelisted(symbol) ?? false;
    const closes = newCloses();
    const skipped = new Set<string>();

    const closeListed = async (): Promise<void> => {
      const rows = this.openPositions(exchange, side).filter((p) => !closes.attempted.has(legOf(p)));
      const targets = rows.filter((p) => !whitelisted(p.symbol));
      const kept = rows.map((p) => p.symbol).filter((symbol) => whitelisted(symbol) && !skipped.has(symbol));
      kept.forEach((symbol) => skipped.add(symbol));
      if (kept.length > 0 && targets.length + closes.attempted.size > 0)
        this.printWarning(ctx, `Skipping whitelisted: ${[...new Set(kept)].sort().join(', ')}`);
      // One symbol whose market has not loaded, or whose close is refused, must not abort the rest of the sweep.
      for (const position of targets) {
        const error = await this.sendClose(ctx, exchange, position, sizeArg, closes);
        if (error) this.printError(ctx, `${position.symbol}: ${error.message}`);
      }
    };

    const prove = provePositions(exchange);
    let leftOut: readonly string[] | undefined;
    const listed = () => this.openPositions(exchange, side).filter((p) => !whitelisted(p.symbol));
    const waiting = listed().filter((p) => closeNeedsRead(exchange, p.symbol));
    const part = isPart(sizeArg) && positionsStale(exchange);
    if (part || waiting.length > 0) {
      leftOut = await this.readFirst(exchange, listed, waiting, part, closes);
      const refusals = closes.refused.map(({ message }) => message);
      await closeListed();
      const nothingSent = closes.placed === 0 && closes.refused.every(({ outcome }) => outcome === 'notSent');
      if (refusals.length > 0 && nothingSent && !leftOut?.length) return this.nothingSent(closes);
      refusals.forEach((message) => this.printError(ctx, message));
    } else if (sizeArg && positionsStale(exchange)) {
      leftOut = await prove();
      await closeListed();
    } else {
      await closeListed();
      // The listed ones never wait for this read. It may show positions the store didn't have yet.
      leftOut = await prove();
      await closeListed();
    }
    const { stillOpen, list } = await confirmClosed(exchange, closes.full);
    if (list) leftOut = this.leftOutOf(list, closes, side);

    const skippedNote = skipped.size > 0 ? ` (skipped whitelisted: ${[...skipped].sort().join(', ')})` : '';
    const proven = leftOut?.every(whitelisted) === true;
    if (closes.attempted.size === 0) {
      if (!proven)
        return this.failed(
          undefined,
          `No ${side ? `${side} ` : ''}positions are listed, ${UNCONFIRMED} one may still be open. Nothing was closed${skippedNote}`,
        );
      this.printInfo(ctx, `No open ${side ? `${side} ` : ''}positions${skippedNote}`);
      return this.success();
    }
    const unsure = proven
      ? ''
      : `This covers only the listed positions. The position list couldn't be confirmed, so another ${held} may still be open`;
    const failed = this.settle(ctx, closes, stillOpen, unsure, () =>
      closes.full.length === closes.placed
        ? `Closed ${closes.placed} ${label} position(s)`
        : `Partial close placed on ${closes.placed} ${label} position(s)`,
    );
    return failed ?? this.success();
  }
}
