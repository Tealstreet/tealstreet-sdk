import type { Exchange } from '../../exchanges/base';

import { sleep } from '@tealstreet/sleep/src/sleep';
import { isErrorReported, isPhemexTradingCapacityRefusal } from '../../commandOutcome';
import {
  Order,
  OrderFillEvent,
  OrderRejectReason,
  OrderSide,
  OrderStatus,
  OrderTimeInForce,
  OrderType,
  PositionSide,
  StoreData,
} from '../../types';
import { diagnosticConsole } from '../../utils/diagnosticRedaction';
import { getTickerPredictedBestAsk } from '../../utils/getTickerPredictedBestAsk';
import { getTickerPredictedBestBid } from '../../utils/getTickerPredictedBestBid';
import { adjust } from '../../utils/safe-math';
import { isUnknownOutcome } from '../../utils/unknownSendOutcome';
import { ChaserOrderInstance, placementFilled } from './ChaserOrderInstance';
import {
  CHASER_KEPT_ORDER_STOP_REASON,
  CHASER_UNCONFIRMED_ORDER_STOP_REASON,
  ChaserCompleteEvent,
} from './ChaserOrderOptions';
import { phemexChaseQuantity, PhemexChaseSettlement, phemexTerminalFill } from './phemexChaseSettlement';

/**
 * A placement refusal a re-priced retry only repeats, as its stop reason: a refused key, or an
 * order no price fixes (a reduce-only size above the position, unaffordable, malformed, unsupported).
 */
const settledRefusal = (error: unknown): string | undefined => {
  if (!(error instanceof Error) || isUnknownOutcome(error)) return undefined;
  const { kind, partialOrderIds } = error as { kind?: unknown; partialOrderIds?: unknown[] };
  if (partialOrderIds?.length) return undefined;
  if (kind === 'authInvalid' || kind === 'authPermission') return "The venue refused this account's key";
  if (kind === 'invalidInput' || kind === 'insufficientBalance' || kind === 'unsupported') {
    return 'The venue refused the order';
  }
  return undefined;
};

const FILL_RECONCILED_VENUES = new Set(['hyperliquid', 'grvt', 'bybitdemo']);

const CHASER_PRICE_CHECK_MIN_INTERVAL_MS = 50;
const CHASER_MISSING_ORDER_CONFIRMATIONS = 2;
const BYBIT_DEMO_PRIVATE_WS_STARTUP_GRACE_ATTEMPTS = 4;
const BYBIT_DEMO_PRIVATE_WS_STARTUP_GRACE_INTERVAL_MS = 500;

// After observing a partial fill on the tracked order, freeze the
// cancel+replace path for this long. The order is at the touch and
// actively trading; canceling now races the in-flight fills (the cancel
// REST round-trip is ~tens-of-ms while another fill can complete on
// the exchange in <1ms). If we cancel mid-fill, the cancel arrives
// after the order has fully filled, the exchange replies "Unknown
// order" (silently swallowed), and we still go on to place a fresh
// order for the "remaining" size — overfilling the user's target.
// 1000ms is enough to absorb a normal multi-tranche fill burst; if no
// more fills arrive within the window, normal chasing resumes.
const CHASER_HOLD_STEADY_AFTER_PARTIAL_FILL_MS = 1000;

// After a send whose outcome is unknown. Shorter than the web's 45s: a chase is
// waiting on it, and an unconfirmed order stops the chase instead of retrying.
const LOST_PLACEMENT_CHECKS_MS = [1_000, 2_000, 4_000, 8_000];

export class ChaserOrderManager {
  private _chaserOrderInstances: ChaserOrderInstance[] = [];
  private readonly phemexSettlements = new WeakMap<ChaserOrderInstance, PhemexChaseSettlement>();
  private readonly phemexCleanups = new Map<ChaserOrderInstance, Promise<void>>();

  log(message: string, instance: ChaserOrderInstance) {
    if (instance.exchange.isDisposed) return;
    instance.exchange.emitter.emit('log', `[CHASER${instance.id}] ${message}`);
    // console.log(`[CHASER${instance.id}] ${message}`);
  }

  /**
   * Detect that a Bybit Demo private WebSocket is genuinely not running, so the
   * chase can announce that it is reconciling over REST instead.
   *
   * This is a diagnostic, **not** a refusal. Degraded or absent private
   * connectivity is an expected mode on Bybit Demo in geo-restricted regions,
   * and refusing to chase there simply removed the feature for those users. The
   * REST fallback — `fetchFillsForOrderIds` plus the target-position completion
   * check — exists precisely so a chase still works without private frames.
   *
   * `privateReconnectPaused` means the socket crossed its failure-streak
   * threshold and stopped retrying, so no order event will ever arrive.
   * `privateInitialized` stays false until the socket's first inbound frame, so
   * it catches a socket that never came up (`waitForBybitDemoPrivateWs` below
   * separates that from a cold start).
   *
   * Deliberately NOT signals:
   * - `privateHealthy === false` alone. That is a socket that is down but still
   *   retrying, and it recovers within seconds. This check used to also run on
   *   every store update, so one routine 1006 close killed a live chase and
   *   cancelled its resting order, turning a self-healing gap into certain
   *   failure. What keeps the order safe across that gap is Bybit's
   *   `recentlyPlacedOrders` snapshot shield, not stopping the chase.
   * - Absent `socketHealth`. Missing telemetry is not evidence of a dead
   *   socket; treating it as one blocked the chaser outright.
   */
  private getBybitDemoDeadPrivateWsReason(exchange: Exchange) {
    if (exchange.name !== 'bybitdemo') {
      return undefined;
    }

    const socketHealth = exchange.store.socketHealth;
    if (!socketHealth) {
      return undefined;
    }

    if (socketHealth.privateReconnectPaused === true) {
      const closeCode = socketHealth.privateCloseCode;
      return `reconnects are paused after repeated failures${
        closeCode !== undefined ? ` (last close code ${closeCode})` : ''
      }`;
    }

    if (socketHealth.privateInitialized !== true) {
      return 'it has never delivered a message';
    }

    return undefined;
  }

  /**
   * `store.socketHealth` only republishes on the socket's first message and
   * then on the 10s watchdog, so a just-connected account momentarily looks
   * uninitialized. Give it a short grace window to prove itself instead of
   * refusing a chase that would have been fine. A paused socket is
   * already-decided and short-circuits.
   */
  private async waitForBybitDemoPrivateWs(exchange: Exchange) {
    let reason = this.getBybitDemoDeadPrivateWsReason(exchange);

    for (let attempt = 1; reason && attempt <= BYBIT_DEMO_PRIVATE_WS_STARTUP_GRACE_ATTEMPTS; attempt++) {
      if (exchange.store.socketHealth?.privateReconnectPaused === true) {
        return reason;
      }

      await sleep(BYBIT_DEMO_PRIVATE_WS_STARTUP_GRACE_INTERVAL_MS);
      if (exchange.isDisposed) return undefined;
      reason = this.getBybitDemoDeadPrivateWsReason(exchange);
    }

    return reason;
  }

  add(instance: ChaserOrderInstance) {
    if (instance.exchange.isDisposed) {
      instance.markComplete('Exchange disposed while chase was active');
      return;
    }
    if (instance.exchange.name === 'phemex') this.phemexSettlements.set(instance, new PhemexChaseSettlement());
    this._chaserOrderInstances.push(instance);
    void this.processInstance(instance).catch((error) => this.handleSupervisorError(instance, error, 'startup'));
  }

  private async handleSupervisorError(instance: ChaserOrderInstance, error: unknown, phase: string) {
    if (instance.exchange.isDisposed) return;
    const detail = error instanceof Error ? error.message : String(error);
    const message = `Chaser supervisor failed during ${phase} for ${instance.options.symbol}: ${detail}`;
    this.log(message, instance);
    if (!instance.isStopped) {
      instance.markComplete(`Chaser ${phase} failed`);
    }
    instance.exchange.emitter.emit('error', message);
    await this.cleanupInstance(instance);
  }

  private getCurrentOrders(instance: ChaserOrderInstance) {
    return instance.exchange.store.orders.filter((order) => instance.currentOrderIds.includes(order.id)) || [];
  }

  /**
   * Position-size completion check for Bybit Demo.
   *
   * When the private WebSocket never delivers order updates, the order-status
   * path can never observe a fill, so the chase would run forever against an
   * order that is already done. The position row still arrives over REST
   * polling, so reaching the target contract count is treated as completion.
   * Entry-only: a reduce-only chase has its own position-gone check.
   */
  private hasReachedTargetPosition(instance: ChaserOrderInstance) {
    if (
      instance.exchange.name !== 'bybitdemo' ||
      instance.options.reduceOnly ||
      instance.targetPositionContracts === undefined
    ) {
      return false;
    }

    const targetSide = instance.options.side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
    const position = (instance.exchange.store.positions || []).find(
      (p) => p.symbol === instance.options.symbol && p.side === targetSide,
    );
    const contracts = Math.abs(position?.contracts || 0);
    return contracts >= instance.targetPositionContracts - 1e-12;
  }

  private findBestPrice(instance: ChaserOrderInstance) {
    const exchange = instance.exchange;

    const market =
      exchange.store.marketsBySymbol[instance.options.symbol] ||
      exchange.store.markets.find((market) => market.symbol === instance.options.symbol);
    const ticker =
      exchange.store.tickersBySymbol[instance.options.symbol] ||
      exchange.store.tickers.find((market) => market.symbol === instance.options.symbol);

    if (!ticker || !market) {
      this.log('no market or ticker found', instance);
      instance.markComplete('No market or ticker found');
      exchange.emitter.emit('error', `Market data for ${instance.options.symbol} isn’t available yet`);
      throw new Error(`No market or ticker found for ${instance.options.symbol}`);
    }

    const bestBid = ticker && market ? getTickerPredictedBestBid(ticker, market) : 0;
    const bestAsk = ticker && market ? getTickerPredictedBestAsk(ticker, market) : 0;
    const precision = market?.precision.price;

    // Safety guard for stale/locked quotes:
    // always keep buy prices below ask and sell prices above bid, then apply tick distance.
    let rawPrice =
      instance.options.side === OrderSide.Buy
        ? bestBid - precision * instance.minTickDistance
        : bestAsk + precision * instance.minTickDistance;

    if (instance.options.side === OrderSide.Buy && bestAsk > 0) {
      rawPrice = Math.min(rawPrice, bestAsk - precision);
    }
    if (instance.options.side === OrderSide.Sell && bestBid > 0) {
      rawPrice = Math.max(rawPrice, bestBid + precision);
    }

    const price = adjust(Math.max(rawPrice, precision), precision);
    return price;
  }

  private placeOrders(instance: ChaserOrderInstance): Promise<string[]> {
    const phemex = this.phemexSettlements.get(instance);
    if (!phemex) return this.tryPlaceOrders(instance);
    const placement = Promise.resolve()
      .then(() => this.tryPlaceOrders(instance))
      .then(async (ids) => {
        // Adopt the acknowledged IDs before releasing the pending placement.
        if (instance.isStopped) {
          instance.trackOrderIds(ids);
          if (this._chaserOrderInstances.includes(instance)) void this.cleanupInstance(instance);
          await this.settleStoppedOrders(instance, phemex, ids);
          return [];
        }
        instance.currentOrderIds = ids;
        return ids;
      })
      .finally(() => {
        instance.pendingPlacement = undefined;
      });
    instance.pendingPlacement = placement;
    return placement;
  }

  private async tryPlaceOrders(instance: ChaserOrderInstance, tries = 1): Promise<string[]> {
    const exchange = instance.exchange;
    const phemex = this.phemexSettlements.get(instance);
    const maxTries = exchange.name === 'binance' ? 20 : 10;

    // Bail out on user-cancel BEFORE placing anything. Without these
    // guards, a user clicking STOP while a placeOrder is in flight
    // (post-only retries, slow HTTP) would still see a fresh order
    // land in the book after `cleanupInstance` already read the
    // stale `currentOrderIds` and spliced the instance.
    if (instance.isStopped || exchange.isDisposed) {
      this.log(`tryPlaceOrders early-exit: instance is stopped`, instance);
      return [];
    }

    if (!instance.remainingSize) {
      this.log('size is 0', instance);
      instance.markComplete('No remaining size. User likely cancelled order');
      exchange.emitter.emit('error', 'The chase stopped because no order size remains');
      throw new Error('size is 0');
    }

    if (tries >= maxTries) {
      this.log(`failed to place orders after ${maxTries} tries`, instance);
      exchange.emitter.emit('error', `The chase stopped after ${maxTries} unsuccessful order attempts`);
      instance.markComplete(`Failed to place orders after ${maxTries} tries`);
      this.checkAndMarkIfComplete(instance);
      this.cleanupInstance(instance);
      return [];
    }

    // hack for bybit for 1st order rejection
    instance.freshOrder = tries === 1;

    const amount = phemex ? phemexChaseQuantity(instance) : instance.remainingSize;
    if (phemex && amount <= 0) {
      exchange.emitter.emit(
        'warning',
        `The chase on ${instance.options.symbol} ended. Its remaining size is below the exchange’s minimum order size.`,
      );
      instance.markComplete('No tradable chase remainder');
      return [];
    }
    const price = this.findBestPrice(instance);
    this.log(
      `tryPlaceOrders try=${tries} price=${price} size=${instance.remainingSize} tickDist=${instance.minTickDistance}`,
      instance,
    );

    const placeOpts = {
      symbol: instance.options.symbol,
      side: instance.options.side,
      type: OrderType.Limit,
      price,
      amount,
      reduceOnly: instance.options.reduceOnly,
      timeInForce: OrderTimeInForce.PostOnly,
    };
    // Undefined where the venue would refuse a caller id: the chase then behaves as before.
    const clientOrderId = exchange.mintClientOrderId?.(placeOpts);
    if (phemex) phemex.clientOrderId = clientOrderId;

    let orderIds: string[] = [];
    let placementError: unknown;
    try {
      orderIds = await exchange.placeOrder(clientOrderId ? { ...placeOpts, clientOrderId } : placeOpts);
      this.log(`placeOrder returned: ${JSON.stringify(orderIds)}`, instance);
    } catch (e) {
      if (exchange.isDisposed) return [];
      if (phemex) {
        const ids = (e as { partialOrderIds?: unknown } | null)?.partialOrderIds;
        if (Array.isArray(ids)) {
          orderIds = [...new Set(ids.filter((id): id is string => typeof id === 'string' && id.length > 0))];
        }
      }
      if (isPhemexTradingCapacityRefusal(e)) {
        if (phemex) phemex.placementRefused = true;
        if (!instance.isStopped) {
          if (!isErrorReported(e)) exchange.emitter.emit('warning', e.message);
          instance.markComplete(e.message);
          this.checkAndMarkIfComplete(instance);
          void this.cleanupInstance(instance);
        }
        return orderIds;
      }
      placementError = e;
      if (phemex && orderIds.length) {
        phemex.placementUnknown = true;
        if (isUnknownOutcome(e)) this.stopUnconfirmedPlacement(instance);
        else if (!instance.isStopped) instance.markComplete('Chase placement only partially confirmed');
      }
      diagnosticConsole.error(e);
      this.log(`placeOrder exception: ${e}`, instance);
    }

    if (exchange.isDisposed) return [];

    const outcome = (placementError as { outcome?: unknown } | undefined)?.outcome;
    const phemexUnconfirmed = phemex && orderIds.length === 0 && outcome !== 'rejected' && outcome !== 'notSent';
    if (clientOrderId && orderIds.length === 0) {
      const lost = phemexUnconfirmed || (placementError !== undefined && isUnknownOutcome(placementError));
      // An empty result is checked once: some adapters swallow a lost response
      // into `[]`, but most return it for an ordinary rejection, which retries.
      if (lost || placementError === undefined) {
        const order = await this.findLostPlacement(instance, clientOrderId, lost ? LOST_PLACEMENT_CHECKS_MS : [0]);
        if (exchange.isDisposed) return [];
        const terminalFill = phemex ? phemexTerminalFill(order) : undefined;
        const finished = phemex
          ? terminalFill !== undefined
          : order?.status === OrderStatus.Closed || order?.status === OrderStatus.Canceled;
        if (order && !finished) {
          orderIds = [order.id];
        } else if (order) {
          // Filled, or cancelled (a post-only reject) after a partial fill: count it, then retry what is left.
          instance.setFilledAmount(order.id, terminalFill ?? placementFilled(order));
          if (instance.isStopped) return [];
        } else if (lost) {
          if (phemex) phemex.placementUnknown = true;
          // Placing again could double it. The order may still land, so say where to look —
          // also when a STOP arrived during the lookups, which is no evidence it did not.
          const message = phemex
            ? `The chase order on ${instance.options.symbol} may still be open. Check open orders.`
            : `Chase for ${instance.options.symbol} was interrupted before its order was confirmed. Check your open orders before starting it again.`;
          this.log(message, instance);
          exchange.emitter.emit('error', message);
          if (!instance.isStopped) {
            instance.markComplete(CHASER_UNCONFIRMED_ORDER_STOP_REASON);
            // Off the manager now, like the maxTries stop: a TWAP slice timeout then
            // finds no chase and does not fire a market order on top of this one.
            this.checkAndMarkIfComplete(instance);
            void this.cleanupInstance(instance);
          }
          return [];
        }
      }
    }
    if (phemexUnconfirmed && !clientOrderId) {
      phemex.placementUnknown = true;
      this.stopUnconfirmedPlacement(instance);
      return [];
    }

    const settled = orderIds.length === 0 ? settledRefusal(placementError) : undefined;
    if (settled && !instance.isStopped) {
      const message = `Chaser for ${instance.options.symbol} stopped: ${settled.toLowerCase()}: ${(placementError as Error).message}`;
      this.log(message, instance);
      exchange.emitter.emit('error', message);
      instance.markComplete(settled);
      this.checkAndMarkIfComplete(instance);
      void this.cleanupInstance(instance);
      return [];
    }

    // If the user cancelled while `placeOrder` was in flight, cancel
    // the just-placed order(s) ourselves rather than handing them back
    // to the (now-detached) supervisor. `cleanupInstance` may have
    // already read `instance.currentOrderIds` (still empty/stale at
    // this point) and finished — these IDs would otherwise be orphan
    // resting orders the user can't see in the chaser list.
    if (orderIds.length > 0) {
      if (instance.isStopped && !phemex) {
        await this.cancelLateOrders(instance, orderIds);
        return [];
      }
      return orderIds;
    }

    if (instance.isStopped) {
      return [];
    }

    instance.minTickDistance++;
    // Longer delay for Hyperliquid to allow rejection to be processed
    const retryDelay = exchange.name === 'hyperliquid' ? 500 : 100;
    await sleep(retryDelay);

    // Re-check after the retry sleep — user may have cancelled during it.
    if (instance.isStopped) {
      return [];
    }

    return this.tryPlaceOrders(instance, tries + 1);
  }

  private stopUnconfirmedPlacement(instance: ChaserOrderInstance) {
    instance.exchange.emitter.emit(
      'warning',
      `Some ${instance.options.symbol} chase orders may still be open. Phemex could not confirm placement. Check your open orders.`,
    );
    if (!instance.isStopped) instance.markComplete(CHASER_UNCONFIRMED_ORDER_STOP_REASON);
  }

  private async cancelLateOrders(instance: ChaserOrderInstance, orderIds: string[]) {
    if (!orderIds.length) return;
    this.log(`isStopped after placeOrder; cancelling just-placed ${JSON.stringify(orderIds)}`, instance);
    for (const orderId of orderIds) {
      if (instance.exchange.isDisposed) break;
      try {
        await this.cancelChaseOrders(instance, [{ id: orderId, symbol: instance.options.symbol } as Order]);
      } catch {
        // Continue settling the other accepted orders.
      }
    }
  }

  /**
   * Looks the order up by its client id after each delay; a failed lookup is a
   * miss. A STOP ends the wait early with one last look, so an order that did
   * land is still found and cancelled by the caller rather than left resting.
   */
  private async findLostPlacement(
    instance: ChaserOrderInstance,
    clientOrderId: string,
    delaysMs: number[],
  ): Promise<Order | undefined> {
    const lookup = async () => {
      if (instance.exchange.isDisposed) return undefined;
      try {
        const result = await instance.exchange.findOrderByClientOrderId(instance.options.symbol, clientOrderId);
        if (instance.exchange.isDisposed) return undefined;
        return result.found ? result.order : undefined;
      } catch (e) {
        this.log(`client order id lookup failed: ${e}`, instance);
        return undefined;
      }
    };
    for (const delayMs of delaysMs) {
      if (instance.exchange.isDisposed) return undefined;
      if (instance.isStopped) return lookup();
      if (delayMs > 0) await sleep(delayMs);
      const order = await lookup();
      if (order) return order;
    }
    return undefined;
  }

  private async processInstance(instance: ChaserOrderInstance) {
    const exchange = instance.exchange;
    const phemex = this.phemexSettlements.get(instance);

    this.log(`processInstance starting for ${instance.options.symbol}`, instance);
    const deadPrivateWsReason = await this.waitForBybitDemoPrivateWs(exchange);
    if (exchange.isDisposed) return;
    if (deadPrivateWsReason) {
      const message =
        `Chaser for ${instance.options.symbol} is reconciling over REST: the Bybit Demo private WebSocket is not running - ${deadPrivateWsReason}. ` +
        `Fills are recovered from REST fill history and position size, so completion can lag by a poll interval. ` +
        `A VPN or Tealstreet IP routing usually restores the private socket.`;
      this.log(message, instance);
      exchange.emitter.emit('warning', message);
    }

    if (instance.isStopped) {
      await this.cleanupInstance(instance);
      return;
    }

    const initialOrderIds = await this.placeOrders(instance);
    if (exchange.isDisposed) return;
    if (!phemex) instance.currentOrderIds = initialOrderIds;
    this.log(`initial orderIds: ${JSON.stringify(instance.currentOrderIds)}`, instance);
    await sleep(1000);
    if (instance.isStopped || exchange.isDisposed) return;

    if (instance.currentOrderIds.length > 0) {
      // Use fill-based tracking for exchanges where order status updates may be delayed
      // or missed during cancel/replace cycles (pendingOrdersUpdate race condition)
      const useFillBasedTracking =
        exchange.name === 'hyperliquid' || exchange.name === 'grvt' || exchange.name === 'bybitdemo';
      this.log(`monitoring started, useFillBasedTracking=${useFillBasedTracking}`, instance);
      let priceCheckTimeout: ReturnType<typeof setTimeout> | undefined;
      let queuedOrdersTimeout: ReturnType<typeof setTimeout> | undefined;
      let isCleanedUp = false;
      let onUpdate:
        ((data: StoreData, observed?: { orders: boolean; positions: boolean }) => void | Promise<void>) | undefined;
      let stopObservations: (() => void) | undefined;
      let onFill: ((fill: OrderFillEvent) => void) | undefined;
      // Track whether the current order IDs have appeared in the store. This
      // is intentionally reset after each replace, because new order IDs can
      // arrive in the private store after placeOrder returns.
      let hasSeenOrders = false;
      let consecutiveMissingOrderUpdates = 0;
      let queuedOrdersCheck = false;
      let runPriceCheck: ((orders: Order[], confirmMissingOrders?: boolean) => Promise<void>) | undefined;
      let scheduleQueuedOrdersCheck: (() => void) | undefined;

      // Helper to cleanup all event subscriptions
      const cleanup = () => {
        if (isCleanedUp) {
          return;
        }

        isCleanedUp = true;
        stopObservations?.();
        if (priceCheckTimeout) {
          clearTimeout(priceCheckTimeout);
          priceCheckTimeout = undefined;
        }
        if (queuedOrdersTimeout) {
          clearTimeout(queuedOrdersTimeout);
          queuedOrdersTimeout = undefined;
        }

        if (onUpdate) {
          exchange?.off('update', onUpdate);
        }
        if (useFillBasedTracking && onFill) {
          exchange?.off('fill', onFill);
        }
      };

      // Make `cleanup` reachable from `cleanupInstance` so a user STOP
      // detaches the WS listeners synchronously instead of waiting for
      // the next `'update'` event. The closure's `isCleanedUp` guard
      // keeps it idempotent if a queued event also calls it.
      instance.registerDisposer(cleanup);

      const applyOrderFillState = async (orders: Order[]) => {
        for (const order of orders) {
          if (phemex) {
            const filled =
              order.status === OrderStatus.Canceled || order.status === OrderStatus.Closed
                ? phemexTerminalFill(order)
                : placementFilled(order);
            if (filled !== undefined && Number.isFinite(filled) && filled <= order.amount) {
              instance.setFilledAmount(order.id, filled);
            }
          } else if (order.status === OrderStatus.Canceled && order.extra?.rejectReason === OrderRejectReason.PostOnly) {
            continue;
          } else {
            instance.subtractFilledSize(order);
          }
        }

        // If all orders are closed = all of them are filled, also finishing chaser
        if (orders.every((order) => order.status === OrderStatus.Closed)) {
          this.log('all orders are closed (executed) - marking ourselves completed', instance);
          instance.markComplete();
          cleanup();
          await this.cleanupInstance(instance);
          return true;
        }

        if (instance.isStopped) {
          cleanup();
          await this.cleanupInstance(instance);
          return true;
        }

        return false;
      };

      const updateOrders = async (orders: Order[]) => {
        if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
        if (instance.pendingOrdersUpdate) {
          queuedOrdersCheck = true;
          await applyOrderFillState(orders);
          return;
        }

        instance.pendingOrdersUpdate = true;

        try {
          const orderPrice = orders.find((o) => o.status === OrderStatus.Open)?.price;
          const lastPrice = this.findBestPrice(instance);

          // check if reduce only and position is already gone
          if (instance.options.reduceOnly) {
            if (
              !(exchange?.store.positions || []).find(
                (position) =>
                  position.symbol === instance.options.symbol &&
                  position.side ===
                    (instance.options.side === OrderSide.Buy ? PositionSide.Short : PositionSide.Long) &&
                  position.contracts !== 0,
              )
            ) {
              instance.markComplete();
              cleanup();
              await this.cleanupInstance(instance);
              return;
            }
          }

          const isFilledOrStopped = await applyOrderFillState(orders);
          if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;

          if (instance.freshOrder) {
            instance.freshOrder = false;
            if (orders.every((order) => order.status === OrderStatus.Canceled)) {
              instance.minTickDistance++;
            }
          }

          if (isFilledOrStopped) {
            return;
          } else if (
            orderPrice &&
            ((instance.options.side === OrderSide.Buy && lastPrice < orderPrice) ||
              (instance.options.side === OrderSide.Sell && lastPrice > orderPrice))
          ) {
            // this.log('inner condition', instance);
            return;
          } else if (
            instance.lastPartialFillAt > 0 &&
            Date.now() - instance.lastPartialFillAt < CHASER_HOLD_STEADY_AFTER_PARTIAL_FILL_MS
          ) {
            // Order is currently filling — don't yank it out from under
            // an in-flight fill. See the constant's comment above for
            // the race this guards against.
            this.log(`hold steady: ${Date.now() - instance.lastPartialFillAt}ms since last partial fill`, instance);
            return;
          } else if (orderPrice !== lastPrice) {
            instance.incrementAttempts();
            if (instance.isStopped) {
              cleanup();
              await this.cleanupInstance(instance);
              return;
            }

            const ordersToCancel = orders.filter(
              (order) => order.status !== OrderStatus.Closed && order.status !== OrderStatus.Canceled,
            );
            if (ordersToCancel.length > 0 || phemex) {
              this.log('cancelling orders', instance);
              try {
                if (phemex) {
                  const cancel = (orders: Order[]) => this.cancelChaseOrders(instance, orders);
                  const settled = await phemex.cancel(instance, instance.currentOrderIds, cancel);
                  if (!settled && !instance.isStopped) instance.markComplete('Failed to confirm cancellation and fills');
                  // Also stopped when the last fills arrived with the cancel.
                  if (instance.isStopped) {
                    await this.cleanupInstance(instance);
                    return;
                  }
                  instance.currentOrderIds = [];
                } else {
                  await this.cancelChaseOrders(instance, ordersToCancel);
                }
                if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
              } catch (cancelError: any) {
                if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
                if (isPhemexTradingCapacityRefusal(cancelError)) {
                  instance.markComplete(cancelError.message);
                  cleanup();
                  await this.cleanupInstance(instance);
                  return;
                }
                // For Hyperliquid: "already canceled, or filled" is expected when order was filled
                // before we could cancel it - check fills via REST to confirm
                const errorMsg = String(cancelError?.message || cancelError || '');
                const isAlreadyFilledOrCanceled =
                  errorMsg.includes('already canceled') ||
                  errorMsg.includes('already filled') ||
                  errorMsg.includes('never placed');

                if (useFillBasedTracking && isAlreadyFilledOrCanceled) {
                  this.log(`Cancellation wasn’t confirmed: ${errorMsg}`, instance);
                  // Don't stop - we'll check fills via REST below
                } else {
                  cleanup();
                  exchange?.emitter.emit('error', 'The chase stopped because its orders couldn’t be cancelled. Check your open orders.');
                  instance.markComplete('Failed to cancel orders');
                  this.log('failed to cancel orders', instance);
                  throw new Error('Failed to cancel orders');
                }
              }
            }

            // Fill-based exchanges must reconcile authoritatively before
            // replacement. Cancellation can have won even when its response is
            // ambiguous, so an unavailable or failed REST read is unsafe.
            if (useFillBasedTracking) {
              if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
              try {
                if (typeof (exchange as any).fetchFillsForOrderIds !== 'function') {
                  throw new Error('fill reconciliation is unavailable');
                }
                const fillsMap = await (exchange as any).fetchFillsForOrderIds(instance.currentOrderIds);
                if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
                for (const [orderId, filledAmount] of fillsMap) {
                  // Only update if we got more filled than we knew about
                  this.log(`REST fills check: orderId=${orderId}, filledAmount=${filledAmount}`, instance);
                  instance.setFilledAmount(orderId, filledAmount);
                }
                // Check if fully filled after REST update
                if (instance.isStopped) {
                  this.log('fully filled after REST check - marking ourselves completed', instance);
                  cleanup();
                  await this.cleanupInstance(instance);
                  return;
                }
              } catch (e) {
                if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
                const message = `Chaser reconciliation failed after cancellation; stopped before replacement: ${e}`;
                this.log(message, instance);
                instance.markComplete('Failed to reconcile fills after cancellation');
                exchange?.emitter.emit('error', message);
                await this.cleanupInstance(instance);
                return;
              }
            }

            if (instance.isStopped || isCleanedUp) {
              return;
            }

            const orderIds = await this.placeOrders(instance);
            if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
            if (!phemex) instance.currentOrderIds = orderIds;
            hasSeenOrders = false;
            await sleep(1000);
            if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
            this.log('created new orders', instance);
          }
        } finally {
          instance.pendingOrdersUpdate = false;
          if (queuedOrdersCheck && !exchange.isDisposed && !isCleanedUp && !instance.isStopped) {
            queuedOrdersCheck = false;
            scheduleQueuedOrdersCheck?.();
          }
        }
      };

      let lastOrdersUpdateId = -1;
      let lastPositionsUpdateId = -1;
      let lastPriceCheckAt = 0;

      const handleTrackedOrders = async (orders: Order[], confirmMissingOrders: boolean) => {
        if (orders.length > 0) {
          hasSeenOrders = true;
          consecutiveMissingOrderUpdates = 0;
          await updateOrders(orders);
          if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
        }

        // A wholesale REST snapshot can have been fetched before the chaser's
        // WS order frame and applied after it, making a live resting order
        // disappear for one updateId. Require two distinct order mutations to
        // agree that the order is gone; ticker-only notifies do not count.
        if (!orders.length && !instance.pendingOrdersUpdate && hasSeenOrders && confirmMissingOrders) {
          consecutiveMissingOrderUpdates += 1;
          if (consecutiveMissingOrderUpdates < CHASER_MISSING_ORDER_CONFIRMATIONS) {
            this.log('tracked orders missing once; waiting for confirmation', instance);
            return;
          }

          this.log('tracked orders absent across confirmed order updates; stopping safely', instance);
          instance.markComplete('Tracked orders disappeared from store');
          exchange?.emitter.emit(
            'warning',
            `Chaser for ${instance.options.symbol} stopped: its order left the order book (filled or cancelled externally); any resting remainder was cancelled`,
          );
          cleanup();
          await this.cleanupInstance(instance);
        }
      };

      const filterCurrentOrders = (orders: Order[]) =>
        orders.filter((order) => instance.currentOrderIds.includes(order.id));

      runPriceCheck = async (orders: Order[], confirmMissingOrders = false) => {
        if (exchange.isDisposed || instance.isStopped || isCleanedUp) return;
        lastPriceCheckAt = Date.now();

        // `chase ... to <length>` termination — evaluate before any
        // cancel/replace work. If the live price has moved past the
        // user's threshold in the unfavorable direction, stop chasing
        // and let cleanupInstance cancel the resting order.
        if (instance.options.terminate) {
          const ticker =
            exchange?.store.tickersBySymbol[instance.options.symbol] ||
            exchange?.store.tickers.find((t) => t.symbol === instance.options.symbol);
          const livePrice = ticker?.last;
          if (livePrice && instance.shouldTerminate(livePrice)) {
            this.log(
              `terminating: live=${livePrice} breached ${instance.options.terminate.type}=${instance.options.terminate.value}`,
              instance,
            );
            instance.markComplete('Terminated by length condition');
            cleanup();
            await this.cleanupInstance(instance);
            return;
          }
        }

        if (this.hasReachedTargetPosition(instance)) {
          this.log('target position reached - marking ourselves completed', instance);
          instance.markComplete();
          cleanup();
          await this.cleanupInstance(instance);
          return;
        }

        await handleTrackedOrders(orders, confirmMissingOrders);
      };

      // Updates that arrive while a cancel/reprice pass is awaiting network I/O
      // still apply fill state immediately, but their follow-up reprice is one
      // bounded trailing check. Calling runPriceCheck recursively from finally
      // allowed an order-update storm to chain cancel/replace passes forever.
      scheduleQueuedOrdersCheck = () => {
        if (isCleanedUp || queuedOrdersTimeout) return;
        queuedOrdersTimeout = setTimeout(async () => {
          queuedOrdersTimeout = undefined;
          if (isCleanedUp || instance.isStopped) return;
          try {
            await runPriceCheck!(this.getCurrentOrders(instance));
          } catch (error) {
            await this.handleSupervisorError(instance, error, 'queued order update');
          }
        }, CHASER_PRICE_CHECK_MIN_INTERVAL_MS);
      };

      const scheduleTickerPriceCheck = () => {
        if (isCleanedUp || priceCheckTimeout) {
          return;
        }

        const wait = Math.max(CHASER_PRICE_CHECK_MIN_INTERVAL_MS - (Date.now() - lastPriceCheckAt), 0);
        priceCheckTimeout = setTimeout(async () => {
          priceCheckTimeout = undefined;
          try {
            if (instance.isStopped) {
              this.log('instance is stopped from outside, stopping queued price check', instance);
              instance.markComplete();
              cleanup();
              await this.cleanupInstance(instance);
              return;
            }

            await runPriceCheck(this.getCurrentOrders(instance));
          } catch (error) {
            await this.handleSupervisorError(instance, error, 'queued price update');
          }
        }, wait);
      };

      onUpdate = async (data: StoreData, observed) => {
        try {
          if (instance.isStopped) {
            this.log('instance is stopped from outside, unsubbing', instance);
            instance.markComplete();
            cleanup();
            await this.cleanupInstance(instance);
            return;
          }

          const ordersUpdateId = data.updateIds?.orders;
          const hasOrderUpdate =
            observed?.orders ?? (ordersUpdateId === undefined || ordersUpdateId !== lastOrdersUpdateId);
          if (ordersUpdateId !== undefined) {
            lastOrdersUpdateId = ordersUpdateId;
          }
          // Position mutations drive the Bybit Demo target-position completion
          // check, which is the only fill signal when private order frames
          // never arrive. `confirmMissingOrders` stays tied to order updates —
          // a position-only notify is not evidence an order vanished.
          const positionsUpdateId = data.updateIds?.positions;
          const hasPositionUpdate =
            observed?.positions ?? (positionsUpdateId === undefined || positionsUpdateId !== lastPositionsUpdateId);
          if (positionsUpdateId !== undefined) {
            lastPositionsUpdateId = positionsUpdateId;
          }

          if (hasOrderUpdate || hasPositionUpdate) {
            if (priceCheckTimeout) {
              clearTimeout(priceCheckTimeout);
              priceCheckTimeout = undefined;
            }
            if (queuedOrdersTimeout) {
              clearTimeout(queuedOrdersTimeout);
              queuedOrdersTimeout = undefined;
            }
            await runPriceCheck(filterCurrentOrders(data.orders), hasOrderUpdate);
            return;
          }

          if (Date.now() - lastPriceCheckAt >= CHASER_PRICE_CHECK_MIN_INTERVAL_MS) {
            await runPriceCheck(filterCurrentOrders(data.orders));
            return;
          }

          scheduleTickerPriceCheck();
        } catch (error) {
          await this.handleSupervisorError(instance, error, 'store update');
        }
      };

      // Fill event handler - provides faster fill detection than order status updates
      onFill = (fill: OrderFillEvent) => {
        try {
          // Check if this fill belongs to one of our chaser orders
          if (!fill.orderId || !instance.currentOrderIds.includes(fill.orderId)) {
            return;
          }

          // Also verify it's for the correct symbol
          if (fill.symbol !== instance.options.symbol) {
            return;
          }

          this.log(`fill event received: orderId=${fill.orderId}, amount=${fill.amount}`, instance);

          // Track the fill amount
          instance.addFillAmount(fill.orderId, fill.amount);

          // Check if fully filled via fill events
          if (instance.isStopped) {
            this.log('fully filled via fill events - marking ourselves completed', instance);
            cleanup();
            void this.cleanupInstance(instance);
          }
        } catch (error) {
          void this.handleSupervisorError(instance, error, 'fill update');
        }
      };

      exchange.on('update', onUpdate);
      // Equal native censuses prove disappearance without incrementing UI mutation IDs.
      let observations = exchange.store.observationIds;
      stopObservations = exchange.store.subscribeAccountObservations((ids) => {
        const observed = {
          orders: ids.orders !== observations.orders,
          positions: ids.positions !== observations.positions,
        };
        observations = ids;
        void onUpdate?.(exchange.store.data, observed);
      });
      // Only subscribe to fill events for exchanges that use fill-based tracking
      if (useFillBasedTracking) {
        exchange.on('fill', onFill);
      }
      return;
    }

    // We didn't manage to even start a chaser. `tryPlaceOrders` returns [] for
    // user-stop and after its own error-emitting failure paths (which already
    // set a stop reason), but if we get here with the instance NOT stopped, the
    // chaser is dying without anything having told the user.
    if (!instance.isStopped) {
      exchange.emitter.emit('warning', `Chaser for ${instance.options.symbol} could not start - no order was placed`);
      instance.markComplete('No order placed');
    }
    // cleanup routine
    await this.cleanupInstance(instance);
  }

  checkAndMarkIfComplete(instance: ChaserOrderInstance) {
    const exchange = instance.exchange;
    if (instance.options.reduceOnly) {
      if (
        !exchange.store.positions.find(
          (position) =>
            position.symbol === instance.options.symbol &&
            position.side === (instance.options.side === OrderSide.Buy ? PositionSide.Short : PositionSide.Long) &&
            position.contracts !== 0,
        )
      ) {
        instance.markComplete();
        return;
      }
    }
    if (Boolean(instance.currentOrderIds?.length)) {
      const myOrders = this.getCurrentOrders(instance);
      this.log(`my order ids ${myOrders.map((order) => `${order.id}:${order.status}`).join(',')}`, instance);
      if (myOrders?.length && myOrders.every((order) => order.status === OrderStatus.Closed)) {
        instance.markComplete();
        if (!this.phemexSettlements.has(instance)) instance.currentOrderIds = [];
        return;
      }
    }
  }

  private async cancelChaseOrders(instance: ChaserOrderInstance, orders: Order[]) {
    const exchange = instance.exchange;
    // An order the store already shows ended needs no cancel, and is never reported possibly open.
    const notEnded = (candidates: Order[]) => {
      const ended = new Set(
        exchange.store.orders
          .filter((order) => order.status === OrderStatus.Closed || order.status === OrderStatus.Canceled)
          .map((order) => order.id),
      );
      return candidates.filter((order) => !ended.has(order.id));
    };
    const pending = notEnded(orders);
    if (!pending.length || exchange.isDisposed) return;
    try {
      await exchange.cancelOrders(pending);
    } catch (error) {
      if (!exchange.isDisposed) exchange.syncAccountState?.();
      const open = notEnded(pending);
      if (!open.length) throw error;
      if (isPhemexTradingCapacityRefusal(error)) {
        if (!exchange.isDisposed) {
          for (const order of open) this.phemexSettlements.get(instance)?.reportedOpen.add(order.id);
          exchange.emitter.emit(
            'warning',
            `The chase stopped. ${instance.options.symbol} orders ${open.map((order) => order.id).join(', ')} may still be open. Cancel them from your open orders.`,
          );
        }
      } else if (exchange.name === 'phemex' && instance.isStopped && !exchange.isDisposed) {
        this.warnUnconfirmedCancel(instance, open.map((order) => order.id));
      }
      throw error;
    }
  }

  private warnUnconfirmedCancel(instance: ChaserOrderInstance, ids: string[]) {
    for (const id of ids) this.phemexSettlements.get(instance)?.reportedOpen.add(id);
    instance.exchange.emitter.emit(
      'warning',
      `The chase could not confirm cancellation. ${instance.options.symbol} orders ${ids.join(', ')} may still be open. Check your open orders.`,
    );
  }

  /** Cancels a stopped Phemex chase's orders, one request each, and reports any it cannot settle. */
  private async settleStoppedOrders(instance: ChaserOrderInstance, phemex: PhemexChaseSettlement, ids: string[]) {
    const { exchange, options } = instance;
    const hasEnded = (id: string) =>
      exchange.store.orders.some(
        (order) => order.id === id && (order.status === OrderStatus.Closed || order.status === OrderStatus.Canceled),
      );
    const settle = async (id: string) => {
      // A repricing cancel in flight answers first. Only a refused or unsent cancel is retried.
      const inFlight = phemex.pendingCancel(id);
      if (inFlight) await inFlight.catch(() => {});
      try {
        if (await phemex.cancel(instance, [id], (orders) => this.cancelChaseOrders(instance, orders))) return;
      } catch {
        phemex.cancelUnconfirmed = true;
        if (exchange.isDisposed || phemex.reportedOpen.has(id)) return;
        // A repricing cancel that failed before the chase stopped has not named its order yet.
        if (!hasEnded(id)) {
          this.warnUnconfirmedCancel(instance, [id]);
          return;
        }
      }
      phemex.cancelUnconfirmed = true;
      if (exchange.isDisposed || phemex.stoppedExternally) return;
      exchange.emitter.emit(
        'error',
        hasEnded(id)
          ? `Couldn’t confirm the final fills of chase order ${id} on ${options.symbol}. Check your position.`
          : `Couldn’t confirm the cancellation and final fills of chase order ${id} on ${options.symbol}. The order may still be open. Check open orders.`,
      );
    };
    await Promise.all(ids.map(settle));
  }

  cleanupInstance(instance: ChaserOrderInstance): Promise<void> {
    if (instance.exchange.name !== 'phemex') return this.cleanupOrders(instance);
    const existing = this.phemexCleanups.get(instance);
    if (existing) return existing;
    let resolveCleanup!: (work: Promise<void>) => void;
    const cleanup = new Promise<void>((resolve) => {
      resolveCleanup = resolve;
    }).finally(() => {
      this.phemexCleanups.delete(instance);
    });
    // Register before cleanup synchronously detaches the chase.
    this.phemexCleanups.set(instance, cleanup);
    resolveCleanup(this.cleanupOrders(instance));
    return cleanup;
  }

  private async cleanupOrders(instance: ChaserOrderInstance) {
    const exchange = instance.exchange;
    const phemex = this.phemexSettlements.get(instance);
    const placement = instance.pendingPlacement;
    // Claimed on entry: a second, concurrent cleanup finds no ids left to
    // cancel and must not report the fill before the first one's cancel lands.
    const ownsCompletion = instance.claimCompleteEmission();

    // Detach the supervisor's event listeners and pending timeouts up
    // front, before we start awaiting cancels. Without this, an
    // in-flight `onUpdate` could pass its `isStopped` check on a
    // stale microtask and still call `tryPlaceOrders` between our
    // awaits below — the order would land in the book after this
    // function returned. `tryPlaceOrders` also now guards against
    // this, but detaching here is the cheaper belt-and-braces fix.
    instance.dispose();

    // Stop exposing and retaining the instance before any remote cancellation
    // await. A slow or hung exchange request must not keep a disposed account
    // reachable through the module singleton.
    const index = this._chaserOrderInstances.indexOf(instance);
    if (index > -1) {
      this._chaserOrderInstances.splice(index, 1);
    }

    if (phemex) {
      const ids = instance.currentOrderIds;
      instance.currentOrderIds = [];
      await this.settleStoppedOrders(instance, phemex, ids);
      // A kept order's repricing cancel is relinquished, but must answer before a disconnect.
      await phemex.pendingCancels();
    } else if (instance.currentOrderIds?.length) {
      // Snapshot the IDs and clear synchronously so an in-flight
      // `updateOrders` that reassigns `currentOrderIds` after our
      // await doesn't leak a fresh order past us. We cancel by ID
      // rather than filtering `exchange.store.orders` because a
      // freshly-placed order may not be in the store yet (WS lag) —
      // the old filter-then-cancel form would skip it and the user
      // would see an "orphan" resting order after STOP.
      const idsToCancel = [...instance.currentOrderIds];
      instance.currentOrderIds = [];
      try {
        for (const orderId of idsToCancel) {
          if (exchange.isDisposed) break;
          const order =
            exchange.store.orders.find((o) => o.id === orderId) ||
            ({ id: orderId, symbol: instance.options.symbol } as Order);
          try {
            await this.cancelChaseOrders(instance, [order]);
          } catch {
            // already cancelled / filled / never placed — fine
          }
        }
      } catch {
        // never trip the splice below on a cancel-loop error
      }
    }

    if (placement) await placement.catch((error) => this.log(`Pending chase placement failed: ${error}`, instance));
    if (ownsCompletion) await this.emitComplete(instance);
  }

  /**
   * One `chaser:complete` per chase. Listeners are already detached, so the
   * fill count is refreshed from the store's rows for every order it placed,
   * and on bybitdemo — whose order frames may never arrive — from the position.
   */
  private async emitComplete(instance: ChaserOrderInstance) {
    if (instance.exchange.isDisposed) return;
    const stopReason = instance.state.stopReason;
    const orderIds = [...instance.everTrackedOrderIds];
    for (const orderId of orderIds) {
      const order = instance.exchange.store?.orders?.find((o) => o.id === orderId);
      if (order) instance.setFilledAmount(order.id, placementFilled(order));
    }
    // Rows of filled orders vanish (Hyperliquid/GRVT) or never arrive (bybitdemo),
    // so only REST sees a fill that beat the final cancel. Paged and sequential, so
    // only for a chase someone awaits. Best effort: undercount on failure.
    let reconciledOverRest = false;
    const fetchFills = (instance.exchange as any).fetchFillsForOrderIds;
    if (
      instance.options.clientId &&
      orderIds.length &&
      FILL_RECONCILED_VENUES.has(instance.exchange.name) &&
      typeof fetchFills === 'function'
    ) {
      try {
        const fillsMap: Map<string, number> = await fetchFills.call(instance.exchange, orderIds);
        if (instance.exchange.isDisposed) return;
        for (const [orderId, filledAmount] of fillsMap) instance.setFilledAmount(orderId, filledAmount);
        reconciledOverRest = true;
      } catch (e) {
        this.log(`chaser:complete fill reconciliation failed: ${e}`, instance);
      }
    }
    if (instance.exchange.isDisposed) return;
    const event: ChaserCompleteEvent = {
      id: instance.id,
      clientId: instance.options.clientId,
      symbol: instance.options.symbol,
      side: instance.options.side,
      reduceOnly: Boolean(instance.options.reduceOnly),
      size: instance.options.size,
      // The position delta counts any same-side trade, so it is only the
      // fallback for when REST could not say what this chase filled.
      filled: reconciledOverRest
        ? instance.filledSize
        : Math.max(instance.filledSize, this.bybitDemoPositionFill(instance)),
      placed: orderIds.length > 0,
      stopReason,
    };
    try {
      instance.exchange.emitter.emit('chaser:complete', event);
    } catch (e) {
      this.log(`chaser:complete listener threw: ${e}`, instance);
    }
  }

  private bybitDemoPositionFill(instance: ChaserOrderInstance) {
    if (instance.exchange.name !== 'bybitdemo' || instance.targetPositionContracts === undefined) return 0;
    const startingContracts = instance.targetPositionContracts - instance.options.size;
    const targetSide = instance.options.side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
    const position = (instance.exchange.store?.positions || []).find(
      (p) => p.symbol === instance.options.symbol && p.side === targetSide,
    );
    const delta = Math.abs(position?.contracts || 0) - startingContracts;
    return Math.min(instance.options.size, Math.max(0, delta));
  }

  async cleanupExchange(exchange: Exchange, reason = 'Exchange disposed while chase was active') {
    const instances = this._chaserOrderInstances.filter((instance) => instance.exchange === exchange);
    const started = instances.map((instance) => {
      this.noteExternalStop(instance);
      if (!instance.isStopped) {
        instance.markComplete(reason);
        exchange.emitter.emit(
          'warning',
          `Chaser for ${instance.options.symbol} was stopped because the exchange connection was disposed`,
        );
      }
      // Detach and splice synchronously, then let callers await the cancellations.
      return this.cleanupInstance(instance);
    });
    for (const [instance, pending] of this.phemexCleanups) {
      if (instance.exchange !== exchange) continue;
      this.noteExternalStop(instance);
      started.push(pending);
    }
    if (exchange.name !== 'phemex') {
      await Promise.all(started);
      return;
    }
    const results = await Promise.allSettled(new Set(started));
    for (const result of results) {
      if (result.status === 'rejected') throw result.reason;
    }
  }

  /**
   * A nuke's first step: stop every running chase on `exchange` and wait until
   * each has cancelled its resting order, so none places again behind the nuke.
   * Returns the ids it stopped. The exchange stays up, so no disposal warning.
   */
  async stopForNuke(exchange: Exchange, reason = 'Stopped by nuke'): Promise<string[]> {
    const instances = this._chaserOrderInstances.filter((instance) => instance.exchange === exchange);
    const stopped: string[] = [];
    for (const instance of instances) {
      this.noteExternalStop(instance);
      if (!instance.isStopped) {
        instance.markComplete(reason);
        stopped.push(instance.id);
      }
    }
    for (const instance of instances) await this.cleanupInstance(instance);
    return stopped;
  }

  remove(id: string) {
    const instance = this._chaserOrderInstances.find((instance) => instance.id === id);
    if (instance) {
      this.noteExternalStop(instance);
      instance.markComplete('User cancelled');
      this.checkAndMarkIfComplete(instance);
      this.cleanupInstance(instance);
    }
  }

  private noteExternalStop(instance: ChaserOrderInstance) {
    const phemex = this.phemexSettlements.get(instance);
    if (phemex) phemex.stoppedExternally = true;
  }

  async settlePhemexSlice(instance: ChaserOrderInstance): Promise<number | undefined> {
    const phemex = this.phemexSettlements.get(instance);
    if (!phemex || phemex.stoppedExternally || instance.exchange.isDisposed) return;
    if (!instance.isStopped) instance.markComplete('Slice timed out');
    await this.cleanupInstance(instance);
    if (phemex.stoppedExternally || phemex.placementRefused || phemex.placementUnknown || phemex.cancelUnconfirmed) return;
    if (instance.exchange.isDisposed) return;
    return phemexChaseQuantity(instance);
  }

  /**
   * Like `remove`, but leaves any current open order alive in the book.
   * Used for `chase cancel keep` from the CLI — stops the supervisor
   * loop without yanking the resting order.
   */
  removeKeepOrder(id: string) {
    const instance = this._chaserOrderInstances.find((instance) => instance.id === id);
    if (!instance) return;
    this.noteExternalStop(instance);
    instance.markComplete(CHASER_KEPT_ORDER_STOP_REASON);
    // Relinquish the resting IDs before detaching. Phemex still needs
    // to finish any already submitted placement or cancel before disconnect.
    instance.currentOrderIds = [];
    if (instance.exchange.name === 'phemex') {
      void this.cleanupInstance(instance);
      return;
    }
    // Detach the supervisor's WS listeners synchronously — same
    // reason as `cleanupInstance` does it. Without this, the
    // listeners stay subscribed until the next `'update'` event
    // arrives (which then no-ops via the `isStopped` guard). That
    // window leaks if the exchange disconnects before the next
    // tick fires, and it leaves room for an in-flight `updateOrders`
    // to keep running past STOP.
    instance.dispose();
    const index = this._chaserOrderInstances.indexOf(instance);
    if (index > -1) this._chaserOrderInstances.splice(index, 1);
    if (instance.claimCompleteEmission()) void this.emitComplete(instance);
  }

  get instances() {
    return this._chaserOrderInstances;
  }
}

export const chaserOrderManagerInstance = new ChaserOrderManager();
