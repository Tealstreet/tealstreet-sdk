import { BaseCommand } from '../BaseCommand';
import type { CommandContext, CommandResult } from '../Command';
import type { ExchangeLike } from '../../types';
import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { add, adjust } from '@tealstreet/safe-cex/src/utils/safe-math';
import { roundToNearestMultipleDown } from '@tealstreet/math/src/roundToNearestMultiple';
import { amountPrecisionOf } from '../../utils/marketPrecision';
import { resolveMarketSymbol } from '../../utils/resolveMarketSymbol';
import { baseToNativeContracts } from '@tealstreet/safe-cex/src/utils/baseToNativeContracts';
import { deserializeCommandError, serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import { releaseUnsentCliOrders } from '../../order/enforcedRisk/gate';
import { nativeCloseSize, prepareCliAmendPrice } from '../../order/prepareCliOrder';
import type { Market, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import { nativeAmountRules } from '@tealstreet/script-api-core/src/order/nativeAmountRules';
import { roundPercentageCloseSize } from '@tealstreet/script-api-core/src/order/orderPricing';
import {
  isPriceToken,
  isUsdSizeToken,
  looksLikeNonSymbolToken,
  parseOrderSize,
  parsePriceToken,
  usdSizeAmount,
} from '../../order/orderTokens';

// Preserve MEXC's original native intent until shared preparation can validate it.
const roundParsedSize = (
  exchange: ExchangeLike,
  market: Market | undefined,
  raw: number,
  roundDown = false,
): number => {
  const rules = market ? nativeAmountRules(market, exchange.name) : undefined;
  if (roundDown) return roundToNearestMultipleDown(raw, rules?.step ?? amountPrecisionOf(market));
  return rules?.basePerContract !== undefined ? raw : adjust(raw, amountPrecisionOf(market));
};

class OrderArgumentError extends Error {
  override name = 'OrderArgumentError';
  readonly kind = 'invalidInput';
  readonly outcome = 'notSent';
}

/**
 * Base class for trading commands with utility methods for size/price processing
 */
export abstract class TradingBaseCommand extends BaseCommand {
  /** For `prepareCliOrder`: warns when resting orders made a reduce-only order smaller than asked. */
  protected cutNotice(ctx: CommandContext): (cut: string) => void {
    return (cut) => this.printWarning(ctx, cut);
  }

  // Resolve the leading symbol slot before scanning modifiers, so an alias
  // such as REDUCE has only its symbol role in this position.
  protected resolveLeadingSymbolSlot(ctx: CommandContext, index: number): CommandContext {
    const token = ctx.args._[index];
    if (!ctx.exchange || !token) return ctx;
    const symbols = this.validateSymbols(ctx.exchange, token.split(','));
    if (symbols.length === 0) return ctx;
    const args = [...ctx.args._];
    args[index] = symbols.join(',');
    return { ...ctx, args: { ...ctx.args, _: args } };
  }

  protected refuseAmbiguousOrderToken(token: string): never {
    const message = `Ambiguous argument "${token}": use a full market symbol or an explicit leading symbol. Nothing was sent.`;
    throw new OrderArgumentError(message);
  }

  // Modifier aliases need a resolved scope. Operand slots (including TWAP's
  // two-token timeout policy) cannot establish that scope or become symbols.
  protected assertUnambiguousOrderModifiers(
    ctx: CommandContext,
    leadingSymbolIndex: number,
    modifiers: readonly string[],
    operands: Readonly<Record<string, number>> = {},
    symbolAfter = leadingSymbolIndex,
  ): void {
    const exchange = ctx.exchange;
    if (exchange === null) return;
    const args = ctx.args._;
    if (args[leadingSymbolIndex] === '%all%') return;
    if (this.validateSymbols(exchange, args[leadingSymbolIndex]?.split(',')).length > 0) return;
    const operandSlots = new Set<number>();
    const keywordSlots = new Set<number>();
    for (let index = 1; index < args.length; index++) {
      if (operandSlots.has(index)) continue;
      const count = operands[args[index].toLowerCase()] ?? 0;
      if (count > 0 && args[index + 1] !== undefined) {
        keywordSlots.add(index);
        for (let offset = 1; offset <= count; offset++) operandSlots.add(index + offset);
      }
    }
    const candidates: string[] = [];
    for (let index = Math.max(1, symbolAfter + 1); index < args.length; index++) {
      if (operandSlots.has(index) || keywordSlots.has(index)) continue;
      const token = args[index];
      if (token === '%all%') return;
      const listed = token
        .split(',')
        .every((symbol) => !this.tokenLooksLikeNonSymbol(symbol) && resolveMarketSymbol(exchange, symbol) !== undefined);
      if (listed === false) continue;
      if (modifiers.includes(token.toLowerCase())) candidates.push(token);
      else return;
    }
    const ambiguous = candidates[0];
    if (ambiguous !== undefined) this.refuseAmbiguousOrderToken(ambiguous);
  }

  protected refuseUnknownOrderArgs(
    ctx: CommandContext,
    consumed: number[],
    {
      allowSymbol = true,
      symbolLists = false,
      symbolAfter = 0,
      allowAll = false,
      side,
    }: {
      allowSymbol?: boolean;
      symbolLists?: boolean;
      symbolAfter?: number;
      allowAll?: boolean;
      side?: PositionSide;
    } = {},
  ): CommandResult | undefined {
    if (allowSymbol && ctx.exchange) {
      for (let i = ctx.args._.length - 1; i > symbolAfter; i--) {
        if (consumed.includes(i)) continue;
        const parts = ctx.args._[i].split(',');
        if (!symbolLists && parts.length > 1) continue;
        if (this.validateSymbols(ctx.exchange, parts, allowAll, side).length > 0) {
          consumed.push(i);
          break;
        }
      }
    }
    return this.refuseUnknownArgs(ctx, consumed);
  }

  /**
   * Check if a string looks like a price (e.g., "100", "100.5", "+100", "-50", "5%", "$100")
   */
  protected looksLikePrice(str: string | number): boolean {
    // Optional `$` prefix, optional +/- prefix, a number with an optional
    // decimal part, and an optional trailing `%` (`orderTokens.ts`).
    //
    // The percent used to be a separate `\d+%` alternative, which accepted `1%`
    // and rejected `0.1%` — and `stop at 0.1%` is StopCommand's own first
    // documented example, so it threw "Price 0.1% does not look like a price".
    // Fractional percentages are the normal case for a tight stop.
    return isPriceToken(String(str));
  }

  /**
   * Check if a string looks like a USD size. Both `$1000` (prefix) and
   * `1000$` (suffix) accepted per Phase 0 decision 1; bare numbers must
   * be rejected (callers throw a "USD or % required" error so a typo
   * like `buy 100` fails loud rather than coercing).
   */
  protected looksLikeSize(str: string | number): boolean {
    return isUsdSizeToken(String(str));
  }

  /** Strip the leading or trailing `$` and parse the number. Caller
   *  must have already verified `looksLikeSize`. */
  protected parseUsdAmount(size: string): number {
    const amount = usdSizeAmount(size);
    if (amount === undefined || !Number.isFinite(amount)) throw new Error(`Invalid USD size: ${size}`);
    return amount;
  }

  /**
   * Convert a percentage string to an absolute price
   */
  protected convertPercentageToPrice(percentage: string, currentPrice: number): number {
    const cleanPercentage = this.parseOrderNumber(percentage.replace('%', ''));
    return currentPrice + currentPrice * (cleanPercentage / 100);
  }

  /**
   * Process a price argument - handles percentages and relative prices
   */
  protected processPrice(price: string, currentPrice: number): string {
    const parsed = parsePriceToken(price);
    if (!parsed) {
      throw new Error(`Price ${price} does not look like a price`);
    }
    if (parsed.kind === 'percent') {
      return this.convertPercentageToPrice(parsed.text, currentPrice).toString();
    }
    if (parsed.kind === 'offset') {
      return String(add(currentPrice, parsed.amount));
    }
    return parsed.text;
  }

  /**
   * The leg a percentage size is measured on. An order that reduces closes the opposite side; an entry uses its own
   * side when a hedge account holds it, else the only position there is.
   */
  protected sizingSide(
    exchange: ExchangeLike,
    symbol: string,
    side: OrderSide,
    reduceOnly: boolean,
  ): PositionSide | undefined {
    const [opens, closes] =
      side === OrderSide.Buy ? [PositionSide.Long, PositionSide.Short] : [PositionSide.Short, PositionSide.Long];
    if (reduceOnly) return closes;
    const holdsOwnSide = (exchange.store?.positions ?? []).some(
      (position) => position.symbol === symbol && position.side === opens && position.contracts !== 0,
    );
    return holdsOwnSide ? opens : undefined;
  }

  /**
   * Parse a size argument and convert to contract size.
   *
   * Accepted forms (Phase 0 decision 1):
   *   - `$1000` / `1000$`        — USD notional (always)
   *   - `50%`                    — percent; defaults per `defaultPercentScope`
   *   - `50%bal`                 — explicit percent of free balance
   *   - `50%pos`                 — explicit percent of open position
   *
   * Bare numbers throw — `buy 100` (without a marker) is a dangerous
   * typo and must not silently coerce to either coins or USD.
   *
   * For percent-of-balance the contract count is
   * `(balance.free * leverage * pct/100) / price`, where leverage
   * comes from an open position if any and otherwise defaults to 1x.
   *
   * @param defaultPercentScope which scope a bare `%` resolves to
   *        when no `%bal`/`%pos` suffix is present. Entry commands
   *        (`buy`, non-reduce `chase`) pass `'balance'`; exit commands
   *        (`close`, reduce-only `stop`/`chase`) pass `'position'`.
   * @param price resolved order price; omitted for market-price sizing.
   * @param sizeFraction share of the requested size, applied before lot rounding.
   * @param roundDown floor scale shares so lot rounding cannot exceed the allocation.
   */
  protected parseSizeAndConvertIfUsd(
    exchange: ExchangeLike,
    symbol: string,
    size: string,
    allowPercentage = false,
    side?: PositionSide,
    defaultPercentScope: 'position' | 'balance' = 'position',
    price?: number,
    sizeFraction = 1,
    roundDown = false,
  ): number {
    const parsed = parseOrderSize(size, { allowPercent: allowPercentage, defaultPercentScope });
    if (!parsed.ok) {
      throw new Error(
        parsed.reason === 'invalidPercentage'
          ? `Invalid percentage: ${size}`
          : `Invalid size "${size}". Use $1000, 1000$, or NN% (or NN%bal / NN%pos).`,
      );
    }

    if (parsed.size.kind === 'percent') {
      const { percent: pct, scope } = parsed.size;
      const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
      if (!market) {
        throw new Error(`Market data not found for symbol ${symbol}`);
      }

      if (scope === 'position') {
        const position = exchange.store?.positions?.find(
          (p) => p.symbol === symbol && (side === undefined || p.side === side),
        );
        if (!position) {
          throw new Error(`No ${side ?? ''} position found for symbol ${symbol}`.replace(/\s+/g, ' ').trim());
        }
        // NATIVE contracts. `position.contracts` is base and differs by
        // `contractSize`, so `close 50%` on an OKX-shaped market asked for a
        // multiple of the position rather than half of it.
        const full = nativeCloseSize(exchange, position);
        return defaultPercentScope === 'position'
          ? roundPercentageCloseSize(full, Math.min(pct, 100) * sizeFraction, market, exchange.name)
          : roundParsedSize(exchange, market, (full * pct * sizeFraction) / 100, roundDown);
      }

      // balance scope
      const balance = exchange.store?.balance;
      if (!balance) {
        throw new Error('Balance not available yet, try again');
      }
      const positionForLev = (exchange.store?.positions ?? []).find(
        (p) => p.symbol === symbol && p.contracts !== 0 && (side === undefined || p.side === side),
      );
      const leverage = positionForLev?.leverage ?? 1;
      const notional = (balance.free * leverage * pct * sizeFraction) / 100;
      // Inverse contracts are USD-denominated: each contract is
      // `contractSize` USD (1 for Bybit/Bitget; 100 or 10 for
      // Binance Coin-M / Deribit). The contract count is notional /
      // contractSize. No divide-by-price; we also skip the ticker
      // lookup, since it's irrelevant on this path. See the longer
      // explanation in `notionalToSize`.
      if (market.isInverse) {
        const contractSize = market.contractSize && market.contractSize > 0 ? market.contractSize : 1;
        return roundParsedSize(exchange, market, notional / contractSize, roundDown);
      }
      const conversionPrice =
        price === undefined
          ? exchange.store?.tickers?.find((t) => t.symbol === symbol)?.last
          : prepareCliAmendPrice(exchange, symbol, price);
      if (!conversionPrice) {
        throw new Error(`Price not available for ${symbol}`);
      }
      // See notionalToSize — linear venues can still carry a ctVal (OKX).
      return roundParsedSize(exchange, market, baseToNativeContracts(market, notional / conversionPrice), roundDown);
    }

    return this.notionalToSize(exchange, symbol, parsed.size.usd * sizeFraction, price, roundDown);
  }

  /**
   * Convert USD notional to contract size.
   *
   * Most exchanges are **linear**: 1 contract = 1 base coin, so a $100
   * notional on BTC at $50k is 0.002 BTC and `amount = notional/price`.
   *
   * **Inverse contracts** flip this: each contract represents a fixed
   * USD amount (the `contractSize`), so the amount you send is
   * `notional / contractSize`. Dividing by price (the linear formula)
   * would round to zero against the typical precision (1) and the
   * order goes out empty — that's the `orderQty is required`
   * rejection a user reported on BitMEX (retired 2026-10).
   *
   * Inverse contract-size landscape across exchanges:
   *   - Bybit inverse BTCUSD       → $1   per contract (contractSize unset; default 1)
   *   - Bitget inverse BTCUSD      → $1   per contract (contractSize unset; default 1)
   *   - Binance Coin-M BTCUSD_PERP → $100 per contract (if we ever support it)
   *   - Binance Coin-M ETHUSD_PERP → $10  per contract (same)
   *   - Deribit BTC-PERPETUAL      → $10  per contract (same)
   *
   * We read `market.contractSize` when set and default to 1 for the
   * exchanges we support today. New inverse-quoting exchanges should
   * populate `contractSize` in their `fetchMarkets` mapping so this
   * formula stays correct without per-exchange branches here.
   */
  protected notionalToSize(
    exchange: ExchangeLike,
    symbol: string,
    notional: number,
    price?: number,
    roundDown = false,
  ): number {
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);

    if (market?.isInverse) {
      const contractSize = market.contractSize && market.contractSize > 0 ? market.contractSize : 1;
      return roundParsedSize(exchange, market, notional / contractSize, roundDown);
    }

    // Use the same validated tick-rounded price that order preparation sends.
    const conversionPrice =
      price === undefined
        ? exchange.store?.tickers?.find((ticker) => ticker.symbol === symbol)?.last
        : prepareCliAmendPrice(exchange, symbol, price);
    if (!conversionPrice) {
      throw new Error('Price data is not available yet for a symbol');
    }
    // Linear is NOT always 1 contract = 1 base coin — OKX publishes a real ctVal
    // on its linear swaps (1000 DOGE, 0.01 BTC), so the base amount has to be
    // divided by it to get the native contract count.
    const baseAmount = notional / conversionPrice;
    return roundParsedSize(
      exchange,
      market,
      baseToNativeContracts(market ?? { contractSize: 1 }, baseAmount),
      roundDown,
    );
  }

  /**
   * Check if a symbol exists in the exchange
   */
  protected validateSymbol(exchange: ExchangeLike, symbol: string): boolean {
    return exchange.store?.tickers?.some((ticker) => ticker.symbol === symbol) ?? false;
  }

  /**
   * The exchange's own symbol for typed input, or the input uppercased when no market matches, so
   * the caller's `validateSymbol` reports it as unknown.
   */
  protected transformSymbol(exchange: ExchangeLike, symbol: string): string {
    return resolveMarketSymbol(exchange, symbol) ?? symbol.trim().toUpperCase();
  }

  /**
   * Validate and transform multiple symbols
   */
  protected validateSymbols(
    exchange: ExchangeLike,
    symbols?: string[],
    allowAll?: boolean,
    side?: PositionSide,
  ): string[] {
    if (!Array.isArray(symbols)) {
      return [];
    }
    if (symbols.includes('%all%')) {
      if (!allowAll || symbols.length !== 1) return [];
      return (exchange.store?.positions ?? [])
        .filter((position) => position.side === side)
        .map((position) => position.symbol);
    }
    const resolved = symbols.map((symbol) => {
      if (this.tokenLooksLikeNonSymbol(symbol)) return undefined;
      const market = resolveMarketSymbol(exchange, symbol);
      return market !== undefined && this.validateSymbol(exchange, market) ? market : undefined;
    });
    if (!resolved.every((symbol): symbol is string => symbol !== undefined)) return [];
    this.assertUniqueSymbols(resolved);
    return resolved;
  }

  protected assertUniqueSymbols(symbols: string[]): void {
    const seen = new Set<string>();
    for (const symbol of symbols) {
      if (seen.has(symbol)) throw new Error(`Duplicate market target "${symbol}". Nothing was sent.`);
      seen.add(symbol);
    }
  }

  /**
   * Reject anything that already parses as a size, price, or percent
   * before it reaches `transformSymbol`. Without this, tokens like
   * `'1000$'` slip through `transformSymbol`'s fuzzy base-prefix
   * matching when an exchange has a market with a base that prefixes
   * `'1000'` (some chains list a literal `'1000'` token, and the
   * `1000$` size suffix happens to start with that). The result was
   * `buy 1000$` getting routed as a SYMBOL instead of a SIZE → no
   * `args[2]` for size → either "Size argument missing" or, on
   * downstream paths, an empty `qty` field hitting the exchange
   * ("orderQty is required").
   */
  protected tokenLooksLikeNonSymbol(token: string): boolean {
    return typeof token === 'string' && looksLikeNonSymbolToken(token);
  }

  /**
   * Check if an argument is present in the args array
   */
  protected hasArgValue(args: string[], key: string): boolean {
    return args.includes(key);
  }

  /**
   * Find the index of an argument in the args array
   */
  protected findArgIndex(args: string[], key: string): number {
    return args.indexOf(key);
  }

  /**
   * Get the raw args array from context (for legacy command porting)
   */
  protected getRawArgs(ctx: CommandContext): string[] {
    return ctx.args._;
  }

  /**
   * Get target symbol from args - checks last args for a valid symbol
   */
  protected getTargetSymbol(ctx: CommandContext, skipKeywords: string[] = []): string {
    const exchange = ctx.exchange;
    if (!exchange) return ctx.symbol;

    const args = this.getRawArgs(ctx);
    // Check from end backwards for valid symbol
    for (let i = args.length - 1; i >= 1; i--) {
      const arg = args[i];
      // Skip known keywords
      if (skipKeywords.includes(arg.toLowerCase())) continue;
      const validated = this.validateSymbols(exchange, [arg]);
      if (validated.length > 0) {
        return validated[0];
      }
    }
    return ctx.symbol;
  }

  /**
   * Throw if a per-individual order would exceed the user-set
   * fatfinger limit for the symbol. Sized order commands call this
   * just before placeOrder. The check is per-call (matching ichibot)
   * — `buy 1, repeat 11` is allowed even if the running total would
   * exceed the limit.
   *
   * Returns silently when:
   *   - There's no PreprocessStore on the context (e.g. raw command
   *     dispatch with no user state).
   *   - No limit is set for the symbol (or it's set to <= 0).
   *
   * Throws otherwise — callers should catch and surface as a command
   * error, NOT a hard exception.
   */
  protected enforceFatfinger(ctx: CommandContext, symbol: string, contracts: number): void {
    const limit = ctx.preprocessStore?.getFatfinger(symbol);
    if (limit === undefined || !Number.isFinite(limit) || limit <= 0) return;
    if (Math.abs(contracts) > limit) {
      throw new Error(
        `fatfinger: ${symbol} order size ${Math.abs(contracts)} exceeds limit ${limit}. ` +
          `Use \`fatfinger ${limit * 2} ${symbol}\` to raise it or \`unfatfinger ${symbol}\` to remove.`,
      );
    }
  }

  /**
   * Convert a normalized order `amount` (base units / contract count, as
   * produced by parseSizeForEntry / notionalToSize) back to USD notional
   * — the inverse of `notionalToSize`. Inverse contracts ARE USD
   * (notional = amount × contractSize); linear/quanto are contracts × contractSize × price.
   * Returns 0 when price is unavailable so the budget gate fails open
   * rather than mis-counting.
   */
  protected sizeToNotional(exchange: ExchangeLike, symbol: string, amount: number, orderPrice?: number): number {
    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (market?.isInverse) {
      const contractSize = market.contractSize && market.contractSize > 0 ? market.contractSize : 1;
      return Math.abs(amount) * contractSize;
    }
    const price = orderPrice ?? exchange.store?.tickers?.find((t) => t.symbol === symbol)?.last;
    if (!price) return 0;
    // The inverse of `baseToNativeContracts`: a linear contract (OKX, BloFin) is `contractSize` base.
    const contractSize = market?.contractSize && market.contractSize > 0 ? market.contractSize : 1;
    return Math.abs(amount) * contractSize * price;
  }

  /**
   * Aggregate-budget CHECK (TSBUG-106). When an opt-in cap is set, throw
   * if this order's USD notional would push session spend over the cap.
   * Does NOT charge — returns the notional so the caller can charge it
   * via `store.addBudgetSpent(...)` ONLY after the order actually places
   * (a rejected order must not consume budget). Off by default (no cap →
   * returns 0). Caller should only invoke this for exposure-increasing
   * orders (skip reduce-only). Throws on breach — callers catch and
   * surface as a command error.
   */
  protected checkBudget(
    ctx: CommandContext,
    exchange: ExchangeLike,
    symbol: string,
    amount: number,
    orderPrice?: number,
    pendingNotional = 0,
  ): number {
    const store = ctx.preprocessStore;
    const cap = store?.getBudget();
    if (!store || !cap || cap <= 0) return 0;
    const notional = this.sizeToNotional(exchange, symbol, amount, orderPrice);
    if (notional <= 0) return 0; // can't price → don't gate (fail open)
    const spent = store.getBudgetSpent() + pendingNotional;
    if (spent + notional > cap) {
      throw new Error(
        `budget: $${spent.toFixed(2)} spent + $${notional.toFixed(2)} this order exceeds the $${cap.toFixed(2)} cap. ` +
          `Use \`budget reset\` to clear, \`budget <usd>\` to raise it, or \`budget off\` to disable.`,
      );
    }
    return notional;
  }

  /**
   * Send orders `prepareCliOrder(s)` made, in turn. Each one that adds exposure first passes the health, fatfinger and
   * budget checks, and is charged to the budget once accepted. A refusal releases what the unsent orders reserved.
   */
  protected async submitPreparedOrders(ctx: CommandContext, prepared: PlaceOrderOpts[]): Promise<string[]> {
    const exchange = ctx.exchange;
    if (!exchange) throw new Error('Not connected to exchange');
    if (typeof exchange.placeOrder !== 'function') throw new Error('Exchange does not support placing orders');
    // read after preparing: enforced risk mode wraps the method to settle what its gate admitted
    const placeOrder = exchange.placeOrder;
    const notionals = new Map<PlaceOrderOpts, number>();
    let pendingNotional = 0;
    try {
      for (const order of prepared) {
        if (order.reduceOnly) continue;
        const blocked = this.healthGate(ctx);
        if (blocked) throw new Error(blocked);
        this.enforceFatfinger(ctx, order.symbol, order.amount);
        const notional = this.checkBudget(ctx, exchange, order.symbol, order.amount, order.price, pendingNotional);
        notionals.set(order, notional);
        pendingNotional += notional;
      }
    } catch (error) {
      // nothing was sent: the enforced-risk reservations these orders took hold nothing
      releaseUnsentCliOrders(prepared);
      throw error;
    }

    const ids: string[] = [];
    let accepted = 0;
    for (const order of prepared) {
      try {
        if (!order.reduceOnly) {
          const blocked = this.healthGate(ctx);
          if (blocked) throw new Error(blocked);
        }
        ids.push(...((await placeOrder.call(exchange, order)) ?? []));
      } catch (error) {
        // the orders after this one are never sent; a dispatched order is settled by its own answer
        releaseUnsentCliOrders(prepared);
        if (accepted === 0) throw error;
        const details = serializeCommandError(error);
        // Keep native Unknown/client-ID attribution and any inner partial batch.
        // Earlier accepted legs also forbid retrying this whole command.
        throw deserializeCommandError({
          ...details,
          partialOrderIds: [...ids, ...(details.partialOrderIds ?? [])],
          partialOrderCount:
            Math.max(accepted, ids.length) +
            Math.max(details.partialOrderCount ?? 0, details.partialOrderIds?.length ?? 0),
        });
      }
      accepted++;
      const notional = notionals.get(order) ?? 0;
      if (notional > 0) ctx.preprocessStore?.addBudgetSpent(notional);
    }
    return ids;
  }
}
