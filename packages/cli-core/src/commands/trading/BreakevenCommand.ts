import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { failed, moveStop, named, positionStops, watchForListing } from '../../order/moveStop';
import { nativeCloseSize, prepareCliOrder } from '../../order/prepareCliOrder';
import { sizedStopNote, wholeStopAmount } from '../../order/wholeStop';
import { breakevenPrice } from '@tealstreet/script-api-core/src/order/breakevenPrice';
import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { Order } from '@tealstreet/safe-cex/src/types';

/**
 * Move the protective stop to break-even.
 *
 * Asked for in these words: "would like to utilise wait so then TP1 is hit,
 * price moves to Entry - ideally entry + say 3% (to allow for slippage)"
 * (Discord, 2026-09-29). `be` was typed twice before it was reported missing,
 * so the name is the one the user reached for.
 *
 * **It replaces STOP LOSSES only, never take-profits.** The obvious spelling of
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

    const existingStops = positionStops(exchange, targetSymbol, orderSide);

    // Same rule as `stop`: what the order IS depends on which side of the mark
    // it sits, because that is when it fires.
    const type = isLong
      ? price > mark
        ? OrderType.TakeProfit
        : OrderType.StopLoss
      : price <= mark
        ? OrderType.TakeProfit
        : OrderType.StopLoss;

    // Amount 0 is the whole position, resolved when the order is sent, so it can't go stale. A venue with only sized
    // stops gets the size held now; left over from a larger position it still only closes, as it is reduce-only.
    const target = prepareCliOrder(
      exchange,
      {
        symbol: targetSymbol,
        side: orderSide,
        type,
        // No timeInForce: see StopCommand.
        reduceOnly: true,
        price,
        triggerPrice: price,
        amount: wholeStopAmount(exchange, position),
      },
      this.cutNotice(ctx),
      existingStops,
    );
    const size = nativeCloseSize(exchange, position);
    // A stop with a limit price can miss a fast move, so it doesn't count. OKX lists -1 for none.
    const covers = (order: Order): boolean =>
      !(Number(order.extra?.conditionalOrderPrice) > 0) && (order.amount === 0 || order.amount >= size * (1 - 1e-9));
    const offset = price === base ? '' : ` (break-even ${base}, offset ${offsetArg})`;
    const sized = sizedStopNote(target.amount);
    const note = sized && `.${sized}`;

    if (type === OrderType.StopLoss) {
      const end = await moveStop(exchange, target, existingStops, covers);
      if (end === 'closed') return this.closed(ctx, targetSymbol);
      const said = { moved: 'Stop moved to', accepted: 'New stop accepted at', already: 'Your stop is already at' }[
        end
      ];
      this.printSuccess(ctx, `${said} ${target.price}${offset}${note}`);
      return this.success();
    }

    // Beyond the market break-even can only be a take profit, which protects nothing: every stop stays.
    const protection = (): string => {
      const stops = positionStops(exchange, targetSymbol, orderSide);
      return stops.length ? `Your stop stays: ${named(stops)}` : 'The position has no stop loss';
    };
    const waitForListing = watchForListing(exchange, target, covers);
    let ids: string[];
    try {
      ids = await exchange.placeOrder(target);
    } catch (error) {
      const why = error instanceof Error ? error.message : String(error);
      const { outcome } = error as SerializedCommandError;
      const ended = outcome === 'rejected' || outcome === 'notSent' ? 'refused' : 'not confirmed';
      throw failed(
        `${targetSymbol}: break-even is beyond the market, and the take profit at ${target.price} was ${ended}. ${protection()}: ${why}`,
        error,
      );
    }
    const listed = await waitForListing(ids);
    if (listed === 'closed') return this.closed(ctx, targetSymbol);
    const beyond = `Break-even for ${targetSymbol} is on the far side of the market, so it can't be a stop. ${protection()}.`;
    if (!listed) {
      throw failed(
        `The exchange took a take profit at ${target.price}${offset} but hasn't confirmed it among its open orders. ${beyond} Check your open orders`,
        undefined,
        'unknown',
      );
    }
    this.printSuccess(ctx, `Take profit ${listed.proven ? 'placed' : 'accepted'} at ${target.price}${offset}${note}`);
    this.printWarning(ctx, beyond);
    return this.success();
  }

  /** The market reached break-even while the order was on its way, so nothing is left to protect. */
  private closed(ctx: CommandContext, symbol: string): CommandResult {
    this.printSuccess(ctx, `The ${symbol} position has closed, so there is nothing left to protect`);
    return this.success();
  }
}
