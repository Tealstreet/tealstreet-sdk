import { parseSubstitutedNumber } from '../../order/orderNumber';
import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { OrderSide, OrderStatus, OrderType, type Order } from '@tealstreet/safe-cex/src/types';
import { ordersCancelledBySide } from '@tealstreet/script-api-core/src/order/attachedLegs';
import { ID_SUFFIX_RE } from '../../preprocess/parserUtils';
import { marketRefusal } from '../../utils/resolveMarketSymbol';
import type { ExchangeLike } from '../../types';

const FILTER_KEYWORDS = [
  'buys', 'sells', 'stops', 'limits', 'buy', 'sell',
  'top', 'bottom', 'first', 'last',
  'ro', 'xro', 'from', 'to',
];

function isLimit(o: Order): boolean {
  return o.type === OrderType.Limit;
}

function isStop(o: Order): boolean {
  return o.type !== OrderType.Limit && o.type !== OrderType.Market;
}

/**
 * Cancel command - cancels orders.
 *
 * Filters compose:
 *   - side:     buys / sells
 *   - kind:     limits / stops (default: limits)
 *   - reduce:   ro (reduce-only) / xro (excluding reduce-only)
 *   - position: top N / bottom N (by price); first N / last N (by age)
 *   - range:    from <p1> to <p2> (price-range; limits only)
 *   - id:       a trailing ID match (3+ chars of [A-Za-z0-9_-])
 *
 * A final `anyway` also cancels an order kept because its filled part could not get a stop of its
 * own (Hyperliquid, TEAL-1267).
 *
 * An optional trailing market must be a complete name. Unsupported argument
 * order and leftover tokens refuse before cancellation.
 */
export class CancelCommand extends TradingBaseCommand {
  readonly name = 'cancel';
  readonly description = 'Cancel orders';
  readonly category = CommandCategory.Trading;
  readonly aliases = ['x'];
  readonly examples = [
    'cancel',
    'cancel ETHUSDT',
    'cancel buys',
    'cancel buys ETHUSDT',
    'cancel sells',
    'cancel stops',
    'cancel limits',
    'cancel ro',
    'cancel xro',
    'cancel buys ro',
    'cancel sells xro',
    'cancel buy stops',
    'cancel top 3',
    'cancel bottom 5 ETHUSDT',
    'cancel first 2',
    'cancel last 1',
    'cancel from 49000 to 50000',
    'cancel 1234abcd',
    'cancel 1234abcd anyway',
  ];
  readonly requiresConnection = true;

  async execute(ctx: CommandContext): Promise<CommandResult> {
    if (this.simulationGate(ctx)) return this.success();
    const exchange = ctx.exchange;
    if (!exchange) {
      return this.error('Not connected to exchange');
    }

    const raw = this.getRawArgs(ctx);
    const anyway = raw.length > 2 && raw[raw.length - 1].toLowerCase() === 'anyway';
    const args = anyway ? raw.slice(0, -1) : raw;
    const cancel = (picked: Order[]) =>
      anyway ? exchange.cancelOrders!(picked, null, { withoutStop: true }) : exchange.cancelOrders!(picked);
    const assignment = this.refuseOrderAssignments(ctx);
    if (assignment) return assignment;
    const orders = exchange.store?.orders ?? [];
    const head = (args[1] ?? '').toLowerCase();
    const sub = (args[2] ?? '').toLowerCase();
    const namedMarket = this.resolveCancelMarket(exchange, args[1] ?? '');
    // Read as an order id instead, `cancel BTCUSDC` would report no match without saying why.
    const unread = [args[1], args.length > 2 ? args[args.length - 1] : undefined].find(
      (token) => token && !FILTER_KEYWORDS.includes(token.toLowerCase()) && !this.tokenLooksLikeNonSymbol(token) && marketRefusal(exchange, token),
    );
    if (unread) return this.error(`${marketRefusal(exchange, unread)} Nothing was cancelled.`);
    if (namedMarket && args.length > 2) {
      return this.error('Invalid cancel arguments: put filters before the market, e.g. cancel buys BTCUSDT');
    }

    // Consume each supported selector before interpreting an optional market.
    let filterEnd = 2;
    if (['top', 'bottom', 'first', 'last'].includes(head)) filterEnd = 3;
    else if (head === 'from') filterEnd = 5;
    else if (
      (['buys', 'sells'].includes(head) && ['ro', 'xro'].includes(sub)) ||
      (['buy', 'sell'].includes(head) && sub === 'stops')
    ) filterEnd = 3;

    const trailing = args.slice(filterEnd);
    if (trailing.length > 1) {
      return this.error('Invalid cancel arguments: only one trailing market is supported; no filters may be ignored');
    }
    const explicitMarket = trailing.length ? this.resolveCancelMarket(exchange, trailing[0]) : undefined;
    if (trailing.length && !explicitMarket) {
      return this.error(`Invalid cancel market "${trailing[0]}": use a full symbol, supported base, or base+quote alias`);
    }
    const targetSymbol = namedMarket ?? explicitMarket ?? ctx.symbol;

    // Top/bottom/first/last <n> — selectors over open limit orders
    if (['top', 'bottom', 'first', 'last'].includes(head)) {
      if (!exchange.cancelOrders) {
        return this.error('Exchange does not support canceling specific orders');
      }
      const n = parseSubstitutedNumber(args[2]);
      if (!Number.isSafeInteger(n) || n <= 0) {
        return this.error(`Usage: cancel ${head} <n> [SYMBOL]`);
      }
      const limitOrders = orders.filter(
        (o) =>
          o.symbol === targetSymbol &&
          o.type === OrderType.Limit &&
          o.status === OrderStatus.Open,
      );
      if (limitOrders.length === 0) {
        this.printInfo(ctx, `No open limit orders on ${targetSymbol}`);
        return this.success();
      }
      let picked: typeof limitOrders;
      switch (head) {
        case 'top':
          picked = [...limitOrders].sort((a, b) => b.price - a.price).slice(0, n);
          break;
        case 'bottom':
          picked = [...limitOrders].sort((a, b) => a.price - b.price).slice(0, n);
          break;
        case 'first':
          // Oldest first by lastUpdate (proxy for createdAt; safe-cex
          // doesn't expose a separate creation timestamp).
          picked = [...limitOrders].sort((a, b) => a.lastUpdate - b.lastUpdate).slice(0, n);
          break;
        case 'last':
        default:
          picked = [...limitOrders].sort((a, b) => b.lastUpdate - a.lastUpdate).slice(0, n);
          break;
      }
      await cancel(picked);
      this.printSuccess(ctx, `Cancelling ${picked.length} ${head} ${targetSymbol} order(s)`);
      return this.success();
    }

    // `cancel from <p1> to <p2> [SYMBOL]` — price-range over limits.
    if (head === 'from') {
      if (!exchange.cancelOrders) {
        return this.error('Exchange does not support canceling specific orders');
      }
      const p1 = parseSubstitutedNumber(args[2]);
      const toKw = (args[3] ?? '').toLowerCase();
      const p2 = parseSubstitutedNumber(args[4]);
      if (!Number.isFinite(p1) || toKw !== 'to' || !Number.isFinite(p2)) {
        return this.error('Usage: cancel from <p1> to <p2> [SYMBOL]');
      }
      const lo = Math.min(p1, p2);
      const hi = Math.max(p1, p2);
      const inRange = orders.filter(
        (o) =>
          o.symbol === targetSymbol &&
          o.type === OrderType.Limit &&
          o.status === OrderStatus.Open &&
          o.price >= lo &&
          o.price <= hi,
      );
      if (inRange.length === 0) {
        this.printInfo(ctx, `No ${targetSymbol} limit orders in [${lo}, ${hi}]`);
        return this.success();
      }
      await cancel(inRange);
      this.printSuccess(
        ctx,
        `Cancelling ${inRange.length} ${targetSymbol} order(s) in [${lo}, ${hi}]`,
      );
      return this.success();
    }

    // `cancel ro` / `cancel xro` (optionally combined with side).
    if (head === 'ro' || head === 'xro') {
      if (!exchange.cancelOrders) {
        return this.error('Exchange does not support canceling specific orders');
      }
      const wantRO = head === 'ro';
      const filtered = orders.filter(
        (o) =>
          o.symbol === targetSymbol &&
          o.type === OrderType.Limit &&
          (wantRO ? o.reduceOnly : !o.reduceOnly),
      );
      await cancel(filtered);
      this.printSuccess(
        ctx,
        `Cancelling ${filtered.length} ${targetSymbol} ${wantRO ? 'reduce-only' : 'non-reduce-only'} order(s)`,
      );
      return this.success();
    }

    // `cancel limits` — non-stop limits only (explicit version of the
    // default symbol-scope cancel; useful when you want to keep stops).
    if (head === 'limits') {
      if (!exchange.cancelOrders) {
        return this.error('Exchange does not support canceling specific orders');
      }
      const lims = orders.filter((o) => o.symbol === targetSymbol && isLimit(o));
      await cancel(lims);
      this.printSuccess(ctx, `Cancelling ${lims.length} ${targetSymbol} limit order(s)`);
      return this.success();
    }

    if (!args[1] || namedMarket) {
      if (exchange.cancelSymbolOrders) {
        await exchange.cancelSymbolOrders(targetSymbol);
      } else if (exchange.cancelOrders) {
        const symbolOrders = orders.filter((o) => o.symbol === targetSymbol);
        await cancel(symbolOrders);
      } else {
        return this.error('Exchange does not support canceling orders');
      }
      this.printSuccess(ctx, `Cancelling all ${targetSymbol} orders`);
      return this.success();
    }

    // Check if cancelOrders is available for filtered cancels
    if (!exchange.cancelOrders) {
      return this.error('Exchange does not support canceling specific orders');
    }

    switch (head) {
      case 'buys':
      case 'sells': {
        const wantSide = head === 'buys' ? OrderSide.Buy : OrderSide.Sell;
        const candidates = orders.filter(
          (o) =>
            o.symbol === targetSymbol &&
            o.type === OrderType.Limit &&
            o.side === wantSide,
        );
        let picked: typeof candidates;
        let label: string;
        if (sub === 'ro') {
          picked = candidates.filter((o) => o.reduceOnly);
          label = `${head} reduce-only`;
        } else if (sub === 'xro') {
          picked = candidates.filter((o) => !o.reduceOnly);
          label = `${head} non-reduce-only`;
        } else {
          picked = candidates;
          label = head;
        }
        await cancel(picked);
        this.printSuccess(ctx, `Cancelling ${picked.length} ${targetSymbol} ${label} order(s)`);
        return this.success();
      }
      case 'stops': {
        const stops = orders.filter((o) => o.symbol === targetSymbol && isStop(o));
        await cancel(stops);
        this.printSuccess(ctx, `Cancelling all ${targetSymbol} stops`);
        return this.success();
      }
      case 'buy':
      case 'sell': {
        if (sub === 'stops') {
          const wantSide = head === 'buy' ? OrderSide.Buy : OrderSide.Sell;
          // Stops are what was asked for, so the attached ones go too
          const { cancelled: sideStops, kept } = ordersCancelledBySide(
            orders,
            { symbol: targetSymbol, side: wantSide },
            { among: isStop, takeAttached: { exchange: exchange.name } },
          );
          if (sideStops.length === 0 && kept.length > 0) {
            this.printInfo(
              ctx,
              `Nothing was cancelled: the only ${targetSymbol} ${head} stops are part of orders that are still waiting, and cancelling them would cancel those orders`,
            );
            return this.success();
          }
          await cancel(sideStops);
          if (kept.length > 0) {
            this.printSuccess(ctx, `Cancelling ${sideStops.length} ${targetSymbol} ${head} stop(s)`);
            this.printInfo(
              ctx,
              `${kept.length} not cancelled: part of orders that are still waiting, and cancelling them would cancel those orders`,
            );
            return this.success();
          }
          this.printSuccess(ctx, `Cancelling all ${targetSymbol} ${head} stops`);
          return this.success();
        }
        this.printError(ctx, 'Not implemented');
        return this.error('Not implemented');
      }
      default: {
        // Captured comma-lists and suffixes share the same optional market scope.
        // An explicit scope never falls back to matching orders in another market.
        const pieces = args[1].split(',').map((p) => p.trim()).filter((p) => p);
        if (pieces.length > 0 && pieces.every((p) => ID_SUFFIX_RE.test(p))) {
          const matches = orders.filter(
            (o) =>
              o.status === OrderStatus.Open &&
              (explicitMarket === undefined || o.symbol === explicitMarket) &&
              pieces.some((p) => o.id === p || o.id.endsWith(p)),
          );
          if (matches.length === 0) {
            const label = pieces.length === 1 ? `id "${pieces[0]}"` : `ids ${pieces.map((p) => `"${p}"`).join(', ')}`;
            this.printError(ctx, `No open order matching ${label}`);
            return this.error('Order not found');
          }
          await cancel(matches);
          this.printSuccess(
            ctx,
            pieces.length === 1
              ? matches.length === 1
                ? `Cancelling order ${matches[0].id}`
                : `Cancelling ${matches.length} orders matching "${pieces[0]}"`
              : `Cancelling ${matches.length} order(s) matching ${pieces.length} id(s)`,
          );
          return this.success();
        }
        this.printError(ctx, 'Not implemented');
        return this.error('Not implemented');
      }
    }
  }

  private resolveCancelMarket(exchange: ExchangeLike, input: string): string | undefined {
    const token = input.trim();
    if (!token || FILTER_KEYWORDS.includes(token.toLowerCase())) return undefined;
    return this.validateSymbols(exchange, [token])[0];
  }
}
