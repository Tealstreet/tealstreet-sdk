import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { prepareCliOrder } from '../../order/prepareCliOrder';
import { OrderSide, OrderType, type PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';
import { adjust } from '@tealstreet/safe-cex/src/utils/safe-math';
import { nativeAmountRules } from '@tealstreet/script-api-core/src/order/nativeAmountRules';
import { assertCloseLikeOrderAmount } from '@tealstreet/script-api-core/src/order/orderPricing';
import { notSent, settleOrders, swarmSummary } from '../../order/orderOutcome';
import { isOptionMarket, optionRefusal } from '../../order/optionMarket';

/**
 * `swarm <side> <size> into <count> [reduce] [irregular]` — fire N
 * market orders that together sum to <size>. Equal-sized slices by
 * default; with `irregular`, sizes are randomly distributed around
 * the mean (each slice in [0.5x .. 1.5x of mean], normalised).
 *
 * All orders fire concurrently via `Promise.all` — the swarm is a
 * one-shot fragmentation, not a long-running task. If you want pacing
 * use `twap` instead.
 *
 * Sizing rules follow Phase 0 decision 1: only `$N` / `N$` / `N%` /
 * `N%bal` / `N%pos` accepted. Bare numbers throw.
 */
export class SwarmCommand extends TradingBaseCommand {
  readonly name = 'swarm';
  readonly description = 'Fire N market orders that sum to <size>';
  readonly category = CommandCategory.Trading;
  readonly aliases: string[] = [];
  readonly examples = [
    'swarm buy $1000 into 5',
    'swarm sell $500 into 10 reduce',
    'swarm buy $1000 into 5 irregular',
    'swarm sell $1000 into 10 irregular reduce ETHUSDT',
  ];
  readonly requiresConnection = true;

  /** Exposed for testing — overridable so tests can pin distribution. */
  protected randomMultiplier(): number {
    return 0.5 + Math.random();
  }

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (this.simulationGate(ctx)) return this.success();
    const exchange = ctx.exchange;
    if (!exchange) return this.error('Not connected to exchange');
    if (!exchange.placeOrder) return this.error('Exchange does not support placing orders');

    this.assertUnambiguousOrderModifiers(ctx, 2, ['reduce', 'irregular', 'into'], { into: 1 });
    ctx = this.resolveLeadingSymbolSlot(ctx, 2);
    const args = this.getRawArgs(ctx);
    const duplicate = this.refuseDuplicateModifiers(ctx, [['reduce'], ['irregular']]);
    if (duplicate) return duplicate;
    const assignment = this.refuseOrderAssignments(ctx);
    if (assignment) return assignment;

    // Side
    const sideStr = args[1]?.toLowerCase();
    if (sideStr !== 'buy' && sideStr !== 'sell') {
      return this.error("swarm: first argument must be 'buy' or 'sell'");
    }
    const side: OrderSide = sideStr === 'buy' ? OrderSide.Buy : OrderSide.Sell;

    // Optional leading symbol: `swarm buy SYMBOL $100 into 5`
    let i = 2;
    let symbol = ctx.symbol;
    let explicitSymbol = false;
    if (args[i]?.includes(',') && !this.tokenLooksLikeNonSymbol(args[i])) return this.error('swarm supports only one symbol per command');
    const leading = this.validateSymbols(exchange, args[i] ? [args[i]] : []);
    if (leading.length > 0) {
      symbol = leading[0];
      explicitSymbol = true;
      i++;
    }

    // Size
    const sizeArg = args[i];
    if (!sizeArg) {
      return this.error('swarm: missing size');
    }
    i++;

    // `into <count>` is required
    if (args[i] !== 'into') {
      return this.error("swarm: expected 'into <count>' after size");
    }
    const count = this.parseOrderNumber(args[i + 1]);
    if (!Number.isSafeInteger(count) || count <= 0) {
      return this.error("swarm: 'into' must be followed by a positive integer count");
    }
    i += 2;

    // Walk remaining args for reduce / irregular / trailing symbol
    let reduceOnly = false;
    let irregular = false;
    for (; i < args.length; i++) {
      const a = args[i];
      if (a === 'reduce') {
        reduceOnly = true;
        continue;
      }
      if (a === 'irregular') {
        irregular = true;
        continue;
      }
      const trailing = this.validateSymbols(exchange, [a]);
      if (trailing.length > 0) {
        if (explicitSymbol) return this.error('swarm accepts only one symbol per command');
        explicitSymbol = true;
        symbol = trailing[0];
        continue;
      }
      return this.error(this.unknownOrderArgument(ctx, a));
    }

    if (isOptionMarket(exchange.store?.markets?.find((market) => market.symbol === symbol))) {
      return this.error(optionRefusal('Swarm', symbol));
    }

    // Health gate — block opening exposure when the private stream is
    // degraded; reduce-only swarms reduce risk and stay allowed. Gated
    // after arg parsing so malformed swarms surface their parse error
    // rather than the degraded message (TSBUG-106).
    if (!reduceOnly) {
      const blocked = this.healthGate(ctx);
      if (blocked) return this.error(blocked);
    }

    // Resolve total contracts. For entries (non-reduce) % is balance; for
    // reduce-only % is position — same defaults as buy/sell vs close.
    let totalContracts: number;
    try {
      totalContracts = this.parseSizeAndConvertIfUsd(
        exchange,
        symbol,
        sizeArg,
        true,
        this.sizingSide(exchange, symbol, side, reduceOnly),
        reduceOnly ? 'position' : 'balance',
      );
    } catch (e) {
      return this.error((e as Error).message);
    }

    if (totalContracts <= 0) {
      return this.error('swarm: total size resolved to zero contracts');
    }

    const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
    if (!market) {
      return this.error(`Market not found for ${symbol}`);
    }

    assertCloseLikeOrderAmount(totalContracts, { type: OrderType.Market, reduceOnly }, market, exchange.name);
    const lotStep = nativeAmountRules(market, exchange.name).step;
    const slices = this.distribute(totalContracts, count, irregular, lotStep);
    if (slices.some((s) => s <= 0)) {
      return this.error(`swarm: total size too small to split into ${count} (precision ${lotStep})`);
    }

    const orders: PlaceOrderOpts[] = [];
    for (const amount of slices) {
      if (amount <= 0) continue;
      orders.push({
        symbol,
        side,
        type: OrderType.Market,
        amount,
        reduceOnly,
      });
    }

    // Fatfinger — per-slice. Skip for reduce-only swarms (closing).
    // Budget is aggregate (whole swarm's notional), checked before but
    // charged AFTER placement, proportional to the slices that landed.
    let budgetNotional = 0;
    if (!reduceOnly) {
      try {
        for (const o of orders) {
          this.enforceFatfinger(ctx, symbol, o.amount);
        }
        budgetNotional = this.checkBudget(ctx, exchange, symbol, totalContracts);
      } catch (e) {
        return this.error((e as Error).message);
      }
    }

    // Fire all simultaneously. Errors on individual orders are gathered
    // so a single bad slice doesn't stop the rest.
    // `async` on the map body is load-bearing: `prepareCliOrder` throws
    // synchronously when a slice fails the order policy, and a synchronous
    // throw inside `.map` would reject the whole batch. Inside an async
    // callback it becomes one rejected promise, which is what the comment
    // above asks for — a single bad slice does not stop the rest.
    const results = await Promise.allSettled(
      orders.map(async (o) => {
        let sending = false;
        try {
          // prepare before reading `placeOrder`: enforced risk mode wraps it on its first reservation
          const prepared = prepareCliOrder(exchange, o, this.cutNotice(ctx));
          sending = true;
          return await exchange.placeOrder!(prepared);
        } catch (error) {
          throw sending ? error : notSent(error);
        }
      }),
    );
    const settled = settleOrders(results);
    const { orderIds, placed, unconfirmed, errorDetails } = settled;
    const summary = swarmSummary(settled, symbol, sideStr);
    // Charge the budget for exactly the slices that placed — sum their
    // own amounts (results is index-aligned with orders), so irregular
    // swarms with unequal slices are charged accurately, not prorated by
    // count. Failed slices consume nothing.
    if (budgetNotional > 0 && placed > 0) {
      let placedAmount = 0;
      results.forEach((r, i) => {
        if (r.status === 'fulfilled') placedAmount += Math.abs(orders[i].amount);
      });
      const charged = this.sizeToNotional(exchange, symbol, placedAmount);
      if (charged > 0) ctx.preprocessStore?.addBudgetSpent(charged);
    }
    if (placed === 0 || unconfirmed > 0)
      return { success: false, error: summary, errorDetails, ...(placed > 0 && { data: { orderIds } }) };
    if (errorDetails) this.printWarning(ctx, summary);
    else this.printSuccess(ctx, summary);
    // `data` carries only the accepted IDs, so a partial capture is honest about what landed.
    return { ...this.successWithData({ orderIds }), ...(errorDetails && { errorDetails }) };
  }

  /** Split `total` into `count` slices, snapped to `precision`. */
  protected distribute(total: number, count: number, irregular: boolean, precision: number): number[] {
    if (!irregular) {
      const equal = total / count;
      const sliced = Array(count)
        .fill(0)
        .map(() => adjust(equal, precision));
      // Last slice absorbs the rounding remainder so the sum lands on total.
      const sum = sliced.reduce((a, b) => a + b, 0);
      const delta = adjust(total - sum, precision);
      sliced[sliced.length - 1] = adjust(sliced[sliced.length - 1] + delta, precision);
      return sliced;
    }
    // Irregular: random weights in [0.5, 1.5], then renormalise.
    const weights = Array.from({ length: count }, () => this.randomMultiplier());
    const wSum = weights.reduce((a, b) => a + b, 0);
    const sliced = weights.map((w) => adjust((w / wSum) * total, precision));
    // Re-balance the last slice to absorb the rounding sum drift.
    const sum = sliced.reduce((a, b) => a + b, 0);
    const delta = adjust(total - sum, precision);
    sliced[sliced.length - 1] = adjust(sliced[sliced.length - 1] + delta, precision);
    return sliced;
  }
}
