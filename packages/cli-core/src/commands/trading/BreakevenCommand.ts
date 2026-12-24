import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { prepareCliOrder } from '../../order/prepareCliOrder';
import { isRestingEntryLeg } from '@tealstreet/script-api-core/src/order/attachedLegs';
import { breakevenPrice } from '@tealstreet/script-api-core/src/order/breakevenPrice';
import { OrderSide, OrderStatus, OrderTimeInForce, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { CommandOutcome } from '@tealstreet/safe-cex/src/commandOutcome';
import type { Order, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';

/**
 * Move the protective stop to break-even.
 *
 * Asked for in these words: "would like to utilise wait so then TP1 is hit,
 * price moves to Entry - ideally entry + say 3% (to allow for slippage)"
 * (Discord, 2026-09-29). `be` was typed twice before it was reported missing,
 * so the name is the one the user reached for.
 *
 * **It cancels STOP LOSSES only, never take-profits.** The obvious spelling of
 * this by hand is `cancel stops; stop $entry`, and `cancel stops` uses the
 * repo's `isStop` — "not a limit and not a market" — which sweeps up every
 * TP ladder rung along with the protective stop. Doing that here would close
 * the targets the position exists to reach.
 */
export class BreakevenCommand extends TradingBaseCommand {
  readonly name = 'be';
  readonly description = 'Move the stop loss to break-even';
  readonly category = CommandCategory.Trading;
  readonly aliases = ['breakeven'];
  readonly examples = ['be', 'be +3%', 'be +100', 'be ETHUSDT'];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (this.simulationGate(ctx)) return this.success();
    const exchange = ctx.exchange;
    if (!exchange) return this.error('Not connected to exchange');
    if (!exchange.placeOrder) return this.error('Exchange does not support placing orders');

    const args = this.getRawArgs(ctx);
    const assignment = this.refuseOrderAssignments(ctx);
    if (assignment) return assignment;
    const operandIndex = args.findIndex((arg, index) => index > 0 && this.looksLikePrice(arg));
    const invalid = this.refuseUnknownOrderArgs(ctx, operandIndex > 0 ? [operandIndex] : []);
    if (invalid) return invalid;
    const targetSymbol = this.getTargetSymbol(ctx, []);

    const positions = (exchange.store?.positions ?? []).filter(
      (position) => position.symbol === targetSymbol && position.contracts !== 0,
    );
    if (positions.length === 0) return this.error(`No position found for ${targetSymbol}`);
    if (positions.length > 1) {
      return this.error(`More than one position is open on ${targetSymbol}; close one or use \`stop\` directly.`);
    }
    const position = positions[0];

    const ticker = exchange.store?.tickers?.find((t) => t.symbol === targetSymbol);
    const mark = ticker?.mark ?? ticker?.last;
    if (!mark) return this.error(`Current price is not available for ticker ${targetSymbol}, try again.`);

    /**
     * Supplies NO `bankedPnl`, so the answer is the ENTRY price.
     *
     * `Position.realizedPnl` is the field that looks like the missing input.
     * It briefly was wired in here behind a per-venue capability flag; that
     * was reverted because three of the five entries were assertions and one
     * was contradicted by our own measurements:
     *
     *   - bitunix — `docs/POSITION_MODEL_VENUE_EVIDENCE_v1.md` measures
     *     `realizedPNL` over a funding-bearing 90-day window and concludes it
     *     is net of fees AND funding. Captured `position` frames in
     *     `bitunix.ws-private.ts` show it equal to `fee` on a fresh open.
     *   - bybit — `curRealisedPnl` appears in three mapper lines and nowhere
     *     else: no fixture, test, comment or doc says what it means. What
     *     evidence exists points the other way, since `bybit/CLAUDE.md` and
     *     the journal adapter both treat bybit's position-level realised
     *     figure as net of fees and funding.
     *   - paradex — inferred from the field's NAME, which is not evidence.
     *
     * And on the venues that do report something: lifetime per symbol on
     * asterdex, surviving the close on lighter, funding and fees folded in on
     * bitget, base-denominated against a quote entry on every inverse
     * contract, absent entirely on binance, okx, blofin, kraken, woo and
     * coinbase among others.
     *
     * The web app does not read this field either. It derives banked PnL and
     * fees from the user's own FILLS (`processTrades`), reconstructing each
     * position lifecycle itself. That is the only sound route, and the CLI
     * cannot take it yet — it never calls `fetchHistoricalFills`. Until it
     * does, entry is the honest answer and the user docs say so.
     */
    const base = breakevenPrice({
      entryPrice: position.entryPrice,
      size: position.contracts,
      side: position.side,
    });
    // An offset is relative to BREAK-EVEN, not to the mark, and it is a plain
    // direction rather than a side-aware one: `+` is up the price axis for
    // both sides. On a long `be +3%` locks a little in; on a short the
    // profitable side is down, so the same buffer is `be -3%` and `+3%` there
    // WIDENS the stop. `processPrice` gives the same `+N` / `+N%` / absolute
    // grammar the rest of the CLI uses.
    const offsetArg = args.find((arg, index) => index > 0 && this.looksLikePrice(arg));
    const price = offsetArg ? parseFloat(this.processPrice(offsetArg, base)) : base;
    if (!Number.isFinite(price) || price <= 0) {
      return this.error(`Break-even price for ${targetSymbol} is not a usable price (${price}).`);
    }

    const isLong = position.side === PositionSide.Long;
    const orderSide = isLong ? OrderSide.Sell : OrderSide.Buy;

    // Cancel the protective stop we are replacing. Take-profits are left alone
    // on purpose -- see the class comment. A waiting entry's own stop is not
    // the position's, and on Bitunix cancelling it cancels the entry (TEAL-1183).
    const storeOrders = exchange.store?.orders ?? [];
    const existingStops = storeOrders.filter(
      (order: Order) =>
        isLive(order) &&
        order.symbol === targetSymbol &&
        order.type === OrderType.StopLoss &&
        order.side === orderSide &&
        !isRestingEntryLeg(order, storeOrders),
    );

    // Same rule as `stop`: what the order IS depends on which side of the mark
    // it sits, because that is when it fires.
    const type = isLong
      ? price > mark
        ? OrderType.TakeProfit
        : OrderType.StopLoss
      : price <= mark
        ? OrderType.TakeProfit
        : OrderType.StopLoss;

    // Prepared before the cancel: an order we would refuse ourselves must not cost the position its stops.
    // It carries no size to go stale: amount 0 is the whole position, resolved when the order is sent.
    const replacement = prepareCliOrder(
      exchange,
      {
        symbol: targetSymbol,
        side: orderSide,
        type,
        timeInForce: OrderTimeInForce.GoodTillCancel,
        reduceOnly: true,
        price,
        triggerPrice: price,
        amount: 0,
      },
      existingStops,
    );
    // A failed cancel may already have removed some stops, so the replacement is still sent.
    // Placing first is not safe: with one stop per position, the later cancel would remove the new one.
    const cancels = existingStops.length > 0 && Boolean(exchange.cancelOrders);
    const cancelError = cancels ? await failureOf(async () => exchange.cancelOrders!(existingStops)) : undefined;
    let placeError = await failureOf(async () => exchange.placeOrder!(replacement));
    // An "order not found" cancel blocks the symbol until orders are read again. ORDER_FENCED
    // proves nothing was sent, so only that refusal is tried again.
    // Both clocks: one can stop while a device sleeps, the other can be set back, and
    // neither may let an old price go out late.
    const deadline = Date.now() + FENCED_WAIT_MS;
    const monotonicDeadline = performance.now() + FENCED_WAIT_MS;
    while (cancels && isFenced(placeError)) {
      await sleep(FENCED_RETRY_MS);
      if (exchange.isDisposed || Date.now() > deadline || performance.now() > monotonicDeadline) break;
      placeError = await failureOf(async () => exchange.placeOrder!(replacement));
    }
    if (cancelError) {
      const listed = new Set((exchange.store?.orders ?? []).filter(isLive).map((order: Order) => order.id));
      throw unconfirmedCancel(
        replacement,
        existingStops.filter((stop) => listed.has(stop.id)),
        cancelError,
        placeError,
      );
    }
    if (placeError) throw cancels ? unprotected(targetSymbol, placeError) : placeError;

    const moved = price === base ? '' : ` (break-even ${base}, offset ${offsetArg})`;
    this.printSuccess(ctx, `Stop moved to ${price}${moved}`);
    // An UNDERWATER position has its break-even on the far side of the mark, so
    // the order above is a take-profit and the protective stop this command
    // just cancelled has not been replaced by one. Saying "Stop moved" and
    // leaving it there would report protection the position does not have.
    if (type === OrderType.TakeProfit) {
      this.printWarning(
        ctx,
        `Break-even for ${targetSymbol} is on the far side of the market, so that is a reduce-only ` +
          `take-profit at ${price}, not a stop — the position has no stop loss now.`,
      );
    }
    return this.success();
  }
}

// Some venues keep finished orders in the store; cancelling one can block new orders on the symbol.
const isLive = (order: Order): boolean => order.status !== OrderStatus.Closed && order.status !== OrderStatus.Canceled;

// Same wait as the Rust exec; OKX and BloFin can need over 3 s on a slow connection.
const FENCED_WAIT_MS = 6_000;
const FENCED_RETRY_MS = 250;
const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));
const isFenced = (error: Error | undefined): boolean =>
  (error as { causeCode?: string } | undefined)?.causeCode === 'ORDER_FENCED';

const failureOf = async (call: () => Promise<unknown>): Promise<Error | undefined> => {
  try {
    await call();
    return undefined;
  } catch (error) {
    return error instanceof Error ? error : new Error(String(error));
  }
};

/** Definite only when neither call can still take effect, so a caller may retry. */
const combinedOutcome = (...errors: Error[]): CommandOutcome => {
  const outcomes = errors.map((error) => (error as { outcome?: CommandOutcome }).outcome);
  if (outcomes.every((outcome) => outcome === 'notSent')) return 'notSent';
  return outcomes.every((outcome) => outcome === 'notSent' || outcome === 'rejected') ? 'rejected' : 'unknown';
};

const unprotected = (symbol: string, placeError: Error): Error =>
  Object.assign(
    new Error(
      `${symbol}: stop-loss removed, replacement not confirmed — ${
        combinedOutcome(placeError) === 'unknown'
          ? 'the position may be unprotected, check your open orders for a new stop'
          : 'position unprotected; no stop is in place'
      }: ${placeError.message}`,
    ),
    placeError,
  );

const unconfirmedCancel = (
  replacement: PlaceOrderOpts,
  stillOpen: Order[],
  cancelError: Error,
  placeError: Error | undefined,
): Error => {
  const openText = stillOpen.length
    ? `Old stops still listed as open: ${stillOpen.map((stop) => `${stop.price} (${stop.id})`).join(', ')}`
    : 'No old stop is listed as open now, check your open orders';
  const kind = replacement.type === OrderType.TakeProfit ? 'take-profit' : 'stop';
  const summary = placeError
    ? `cancelling the old stops was not confirmed, and neither was the new ${kind}`
    : `new ${kind} placed at ${replacement.price}, but cancelling the old stops was not confirmed`;
  const causes = placeError ? `${cancelError.message}; ${placeError.message}` : cancelError.message;
  // Keeps one error's venue details, the placement's when it failed: mixing two would describe neither.
  return Object.assign(
    new Error(`${replacement.symbol}: ${summary}. ${openText}: ${causes}`),
    placeError ?? cancelError,
    {
      outcome: placeError ? combinedOutcome(cancelError, placeError) : 'unknown',
    },
  );
};
