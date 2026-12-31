import { TradingBaseCommand } from './TradingBaseCommand';
import { CommandCategory, type CommandContext, type CommandResult } from '../Command';
import { nativeCloseSize, prepareCliAmendPrice, prepareCliOrder } from '../../order/prepareCliOrder';
import { hasOnlySizedMarketStops, sizedStopNote, wholeStopAmount } from '../../order/wholeStop';
import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { isSpotBuy } from '@tealstreet/script-api-core/src/order/spotBuy';

/**
 * Stop command - creates stop orders
 */
export class StopCommand extends TradingBaseCommand {
  readonly name = 'stop';
  readonly description = 'Create a stop order';
  readonly category = CommandCategory.Trading;
  readonly aliases = [];
  readonly examples = [
    // `at` is optional; the bare form is listed first because it is what
    // people type before reading anything.
    'stop 18500',
    'stop at 0.1%',
    'stop at 0.1% ETHUSDT',
    'stop at 18500',
    'stop buy at +100',
    'stop sell at 18500',
    'stop $500 at 18500',
    'stop $500 at 3000 ETHUSDT',
    'stop buy $500 at 1%',
    // Limit stops: trigger keyword separates trigger from limit price.
    'stop at 0.1% trigger 18500',
    'stop buy at +100 trigger 19500',
    'stop 500$ at 18900 trigger 19000',
    'stop buy 500$ at 1% trigger 1500',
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
    const duplicate = this.refuseDuplicateModifiers(ctx, [['at'], ['trigger']]);
    if (duplicate) return duplicate;
    const assignment = this.refuseOrderAssignments(ctx);
    if (assignment) return assignment;

    const sideWord = args[1]?.toLowerCase();
    const side = sideWord === 'buy' ? OrderSide.Buy : sideWord === 'sell' ? OrderSide.Sell : undefined;
    const isBuySellFirstArg = side !== undefined;
    const sizePosition = this.looksLikeSize(args[1]) ? 1 : isBuySellFirstArg && this.looksLikeSize(args[2]) ? 2 : -1;

    // `at` is OPTIONAL. The price is whatever follows it, or -- when it is
    // absent -- the first price-shaped argument after the side and the size. A
    // bare number can never be a size (`looksLikeSize` requires a `$`), so
    // `stop 18500` is unambiguous. Reported from Discord 2026-09-29: `stop
    // 0.049570` is the natural thing to type, and it fell through to the
    // catch-all at the bottom of this method, which named neither the problem
    // nor the expected form.
    const atIdx = this.findArgIndex(args, 'at');
    const pricePosition =
      atIdx !== -1
        ? atIdx + 1
        : args.findIndex((arg, index) => index > 0 && index !== sizePosition && this.looksLikePrice(arg));

    // Only `$` sizes count, and an ignored size would stop the whole position.
    const triggerOperand = this.findArgIndex(args, 'trigger') + 1;
    const stray = args.find(
      (arg, index) =>
        index > 0 &&
        index !== sizePosition &&
        index !== pricePosition &&
        index !== triggerOperand &&
        (this.looksLikeSize(arg) || this.looksLikePrice(arg)),
    );
    const consumed = [sizePosition, pricePosition];
    if (isBuySellFirstArg) consumed.push(1);
    for (const keyword of ['at', 'trigger']) {
      const index = args.indexOf(keyword);
      if (index > 0) {
        consumed.push(index);
        if (keyword === 'trigger' && args[index + 1] !== undefined) consumed.push(index + 1);
      }
    }
    const symbolIndex = args.findIndex((_, index) => index > 0 && !consumed.includes(index));
    const invalid = this.refuseUnknownOrderArgs(ctx, consumed);
    if (invalid && stray === undefined) {
      if (pricePosition <= 0) {
        return this.error(
          `${invalid.error} stop: could not find a trigger price in "${ctx.raw}". Expected e.g. \`stop 18500\`.`,
        );
      }
      return invalid;
    }
    if (stray !== undefined) {
      const refusal = `stop: refusing "${stray}": it would be ignored and the stop would cover the whole position. A stop size needs a $, e.g. \`stop sell $500 at 18500\`; nothing was placed`;
      this.printError(ctx, refusal);
      return this.error(refusal);
    }

    if (symbolIndex > 0 && symbolIndex <= pricePosition) this.refuseAmbiguousOrderToken(args[symbolIndex]);
    const targetSymbol = symbolIndex > 0 ? this.validateSymbols(exchange, [args[symbolIndex]])[0] : ctx.symbol;
    if (targetSymbol === undefined) return this.error(this.unknownOrderArgument(ctx, args[symbolIndex]));
    if (pricePosition > 0 && args[pricePosition] !== undefined) {
      const ticker = exchange.store?.tickers?.find((ticker) => ticker.symbol === targetSymbol);
      const currentPrice = ticker?.last;
      if (!currentPrice) {
        return this.error(`Current price is not available for ticker ${targetSymbol}, try again.`);
      }

      const limitPrice = Number(this.processPrice(args[pricePosition], currentPrice));

      // Optional `trigger <abs>` keyword turns this into a true limit
      // stop. Without it, trigger == limit (market stop). Spec: trigprice
      // must be absolute, so processPrice is intentionally NOT applied.
      const triggerIdx = this.findArgIndex(args, 'trigger');
      let triggerPrice = limitPrice;
      if (triggerIdx !== -1) {
        const triggerArg = args[triggerIdx + 1];
        if (!triggerArg) {
          return this.error('trigger: missing absolute price argument');
        }
        const parsed = this.parseOrderNumber(triggerArg);
        if (!Number.isFinite(parsed) || parsed <= 0) {
          return this.error(`trigger: '${triggerArg}' must be an absolute positive price`);
        }
        triggerPrice = parsed;
        if (triggerPrice !== limitPrice && hasOnlySizedMarketStops(exchange)) {
          return this.error(
            `${exchange.name} stops run at market once triggered and can't take a limit price. Use \`stop ${triggerArg}\`; nothing was placed`,
          );
        }
      }
      // The price the exchange gets decides between a stop and a take profit, not the typed one.
      triggerPrice = prepareCliAmendPrice(exchange, targetSymbol, triggerPrice);

      // Use mark price if available, otherwise use last price
      const mark = ticker?.mark ?? currentPrice;

      const hasExplicitSize = sizePosition !== -1 && sizePosition < args.length;
      const targetMarket = exchange.store?.markets?.find((market) => market.symbol === targetSymbol);
      const unsizedSpotBuy = `stop: ${targetSymbol} is a spot market, so there is no position for a stop buy to close. Give it a size, e.g. \`stop buy $500 at 1%\`; nothing was placed`;
      if (side && isSpotBuy(targetMarket, side) && !hasExplicitSize) return this.error(unsizedSpotBuy);
      const positionSides: { side: PositionSide; contracts?: number }[] = [];
      if (side) {
        const closes = side === OrderSide.Buy ? PositionSide.Short : PositionSide.Long;
        const held = exchange.store?.positions?.find(
          (p) => p.symbol === targetSymbol && p.side === closes && p.contracts !== 0,
        );
        if (!held && !hasExplicitSize && hasOnlySizedMarketStops(exchange)) {
          return this.error(`No ${closes} position found for ${targetSymbol}`);
        }
        positionSides.push({ side: closes, contracts: held?.contracts });
      } else {
        // When side is not specified, find all positions for the symbol
        const positions = (exchange.store?.positions ?? []).filter(
          (position) => position.symbol === targetSymbol && position.contracts !== 0,
        );
        if (positions.length > 1) {
          return this.error('More than one position are opened, specify <buy|sell> in a command.');
        }
        positionSides.push(...positions.map((p) => ({ side: p.side, contracts: p.contracts })));
      }

      if (positionSides.length === 0) {
        return this.error(`No position found for ${targetSymbol}`);
      }

      // Spot has no position for a whole stop to cover, and the balance row includes what other orders hold.
      const isSpot = exchange.store?.markets?.find((m) => m.symbol === targetSymbol)?.isSpot === true;
      if (isSpot && !hasExplicitSize && positionSides.some(({ side: held }) => held === PositionSide.Long)) {
        // The trader's own prices and market: a made-up `1%` is above the market, so it would be a take profit.
        const trigger = triggerIdx !== -1 ? ` trigger ${args[triggerIdx + 1]}` : '';
        const elsewhere = targetSymbol === ctx.symbol ? '' : ` ${targetSymbol}`;
        const example = `stop sell $500 at ${args[pricePosition]}${trigger}${elsewhere}`;
        return this.error(
          `stop: ${targetSymbol} is a spot market, so a stop sell needs a size, e.g. \`${example}\`; nothing was placed`,
        );
      }

      // A Spot buy opens like any other, so it rounds down; a stop that protects is never cut short (TEAL-1400).
      const protects = !(side && isSpotBuy(targetMarket, side));
      const usd = hasExplicitSize ? this.parseUsdAmount(args[sizePosition]) : 0;
      let sizedAmount = hasExplicitSize
        ? this.notionalToSize(exchange, targetSymbol, usd, limitPrice, false, protects)
        : undefined;
      // Exchanges run a whole-position stop at market only, so a limit stop is sized to the position (TEAL-1178).
      if (!hasExplicitSize && triggerPrice !== prepareCliAmendPrice(exchange, targetSymbol, limitPrice)) {
        const [{ side: held }] = positionSides;
        const position = (exchange.store?.positions ?? []).find(
          (candidate) => candidate.symbol === targetSymbol && candidate.side === held && candidate.contracts !== 0,
        );
        if (!position) {
          return this.error(`No open ${held} on ${targetSymbol} to size the limit stop from. Nothing was placed.`);
        }
        sizedAmount = nativeCloseSize(exchange, position);
      }
      // Zero is the Full/Infinity sentinel; an explicit sub-lot size must not
      // silently become a stop for the entire position.
      if (sizedAmount !== undefined && (!Number.isFinite(sizedAmount) || sizedAmount <= 0)) {
        if (!hasExplicitSize) return this.error(`Position size is unknown for ${targetSymbol} — stop not placed.`);
        return this.error(
          `Size "${args[sizePosition]}" is below the lot step or invalid for ${targetSymbol} — stop not placed.`,
        );
      }

      const placed: string[] = [];
      for (const { side, contracts = 0 } of positionSides) {
        const isLong = side === PositionSide.Long;
        const reduceOnly = !isSpotBuy(targetMarket, isLong ? OrderSide.Sell : OrderSide.Buy);
        if (!reduceOnly && !hasExplicitSize) return this.error(unsizedSpotBuy);
        const amount = sizedAmount ?? wholeStopAmount(exchange, { contracts });
        // TP vs SL is decided by trigger vs mark — that's when the
        // order fires, regardless of what limit price it routes to.
        const stopOrder = {
          symbol: targetSymbol,
          side: isLong ? OrderSide.Sell : OrderSide.Buy,
          type: isLong
            ? triggerPrice > mark
              ? OrderType.TakeProfit
              : OrderType.StopLoss
            : triggerPrice <= mark
              ? OrderType.TakeProfit
              : OrderType.StopLoss,
          // No timeInForce: every venue then uses its own for a stop, and Derive refuses good-till-cancelled.
          reduceOnly,
          price: limitPrice,
          triggerPrice,
          amount,
        };
        const prepared = prepareCliOrder(exchange, stopOrder, this.cutNotice(ctx));
        await this.submitPreparedOrders(ctx, [prepared]);
        const kind = triggerIdx !== -1 ? 'limit ' : '';
        const note = hasExplicitSize ? '' : sizedStopNote(prepared.amount);
        const message =
          stopOrder.type === OrderType.TakeProfit
            ? `Placing a ${kind}take profit order, not a stop: ${triggerPrice} is ${isLong ? 'above' : 'at or below'} the market`
            : `Placing a ${kind}stop order`;
        placed.push(`${message}${note && `.${note}`}`);
      }

      for (const message of placed) this.printSuccess(ctx, message);
      return this.success();
    }

    // Naming the expected form matters more than it looks: the previous message
    // here was the bare string "Not implemented", which a user reasonably read
    // as "this command does not exist yet" and gave up on.
    const usage = `stop: could not find a trigger price in "${ctx.raw}". Expected e.g. \`stop 18500\`, \`stop sell $500 at 18500\`.`;
    this.printError(ctx, usage);
    return this.error(usage);
  }
}
