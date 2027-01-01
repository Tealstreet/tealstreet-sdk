import {
  capturePlacementIntent,
  placementLegIntent,
  runWithPlacementIntent,
} from '../../../safe-cex/src/placementIntentContext';
import type {
  Balance,
  Candle,
  ExchangeName,
  Market,
  Order,
  PlaceOrderOpts,
  Position,
  Ticker,
  UpdateOrderOpts,
} from '@tealstreet/safe-cex/src/types';

import type {
  AccountInfo,
  BatchOrderResult,
  CancelFilter,
  ClosePositionOpts,
  ClosePositionResult,
  CombinedBalance,
  HistoricalPosition,
  PlaceOrderOptions,
  PlaceOrderResult,
  PrintKind,
  ReducedOrderCut,
  RunCommandResult,
  UpdateOrderPatch,
  UpdateOrderResult,
} from '../api/CoreApi.types';
import type { CoreAdapter } from './AdapterContext';
import type {
  HostBindings,
  HostExchange,
  HostOpeningAdmission,
  HostOpeningOrderPolicy,
  HostWriteEvent,
} from './HostBindings';
import { dispatchAcknowledgedOrders } from './dispatchAcknowledgedOrders';
import { ownerChangedBeforeSend, ScriptOwnerChangedError } from './ScriptOwnerChangedError';

import { demoNamesOutsideTotal } from '@tealstreet/safe-cex/src/accounts/demoTotals';
import { serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';

import { BatchOrderLeftOutError, cutText, type ReduceOrderLock } from '../order/downSizeReduceOrder';
import { clampReduceOnlyOrder, prepareOrder } from '../order/prepareOrder';
import {
  assertCloseLikeOrderAmount,
  assertMinimumPrice,
  assertSendableOrderSize,
  assertWholeSubLotClose,
  roundMarketCloseSize,
  roundPercentageCloseSize,
  roundOrderPrice,
  sendableOrderSize,
} from '../order/orderPricing';
import { nativePositionSize } from '../order/positionSizing';
import { attachedStopLegOf, namesOrder, withoutLegsOfKeptEntries } from '../order/attachedLegs';
import { marketsNotLoadedMessage } from '../order/marketsNotLoaded';
import { ScriptValidationError } from '../order/ScriptValidationError';
import { bySymbol } from './HostBindings';
import { ScriptBatchOrderError } from './ScriptBatchOrderError';

/**
 * The `CoreAdapter` body — written ONCE, for every runtime.
 *
 * Web, CLI and mobile each used to hand-roll this. They shared a contract and
 * nothing else, so they drifted where nobody was looking: the CLI applied no
 * rounding and no minimum-size validation, only web ran the reduce-only clamp,
 * and mobile threw on every write. Three implementations of one interface is
 * three chances to be wrong about the same thing.
 *
 * Everything host-specific arrives through `HostBindings`. If you find
 * yourself adding a `if (host.kind === 'web')` here, the thing you are
 * branching on is a missing binding.
 *
 * ## What this deliberately does NOT do
 *
 * No toasts, no order beep, no optimistic order ids, no fat-finger modal.
 * Those live in `apps/web/src/order/*` and belong to a human clicking a
 * button — fat-finger in particular would block a headless script behind a
 * modal that nothing is there to dismiss. This layer owns the NUMBERS.
 */

const EMPTY: readonly never[] = Object.freeze([]);

interface Batch {
  readonly sized: PlaceOrderOpts[];
  readonly resting: readonly Order[];
}

const lower = (name: string | undefined, fallback: ExchangeName): ExchangeName =>
  (name ?? fallback).toLowerCase() as ExchangeName;

// The store keeps terminal rows a while; to a script they are not resting orders.
const isNotTerminal = (order: Pick<Order, 'status'>): boolean =>
  order.status !== OrderStatus.Canceled && order.status !== OrderStatus.Closed;

export const createCoreAdapter = (host: HostBindings): CoreAdapter => {
  const requireExchange = (account: string): HostExchange => {
    const exchange = host.getExchange(account);
    if (!exchange) throw new Error(`exchange not connected for account '${account}'`);
    return exchange;
  };

  const requireMethod = <K extends keyof HostExchange>(
    exchange: HostExchange,
    method: K,
    account: string,
  ): NonNullable<HostExchange[K]> => {
    const fn = exchange[method];
    if (!fn) throw new Error(`account '${account}' does not support ${String(method)}`);
    return fn;
  };

  const findMarket = (symbol: string, account: string): Market | undefined =>
    host.findMarket
      ? host.findMarket(symbol, account)
      : host.getStore(account)?.markets?.find((market) => market.symbol === symbol);

  const requireMarket = (symbol: string, account: string, cache?: Map<string, Market>): Market => {
    const cached = cache?.get(symbol);
    if (cached) return cached;
    const market = findMarket(symbol, account);
    if (!market) {
      const listed = host.readMarkets?.(account) ?? host.getStore(account)?.markets;
      throw new ScriptValidationError(
        marketsNotLoadedMessage(symbol, listed) ?? `unknown market '${symbol}' on account '${account}'`,
      );
    }
    cache?.set(symbol, market);
    return market;
  };

  const findTicker = (symbol: string, account: string): Ticker | undefined =>
    host.findTicker
      ? host.findTicker(symbol, account)
      : host.getStore(account)?.tickers?.find((ticker) => ticker.symbol === symbol);

  /**
   * The order policy is `order/prepareOrder.ts`, not this closure. It used to
   * live here, which made it reachable only by holding an adapter — and the
   * CLI's trading commands cannot hold one (they run from three hosts, two of
   * which build a `CommandContext` with a bare exchange handle and no
   * account). So they wrote to the venue unrounded. These two wrappers supply
   * the host-shaped inputs and nothing else.
   */
  const toSafeCexPlaceOrder = (
    opts: Omit<PlaceOrderOptions, 'account'>,
    account: string,
    cache?: Map<string, Market>,
  ): PlaceOrderOpts =>
    prepareOrder(opts, {
      market: requireMarket(opts.symbol, account, cache),
      exchangeName: host.getExchange(account)?.name,
    });

  const restingOrdersOf = (account: string): readonly Order[] =>
    // A binding because web holds OPTIMISTIC in-progress rows that exist
    // nowhere else. A host without it clamps against the store, which is
    // correct — just less current.
    host.readRestingOrders?.(account) ?? host.getStore(account)?.orders ?? EMPTY;

  /** One call's orders. The resting list is read once: an order sent on the way may already be in the next one. */
  const startBatch = (account: string): Batch => ({ sized: [], resting: restingOrdersOf(account) });

  const clampReduceOnly = (
    order: PlaceOrderOpts,
    account: string,
    market: Market,
    cuts: ReducedOrderCut[],
    batch?: Batch,
  ): PlaceOrderOpts => {
    const exchange = host.getExchange(account);
    let cut: ReduceOrderLock | undefined;
    // `getStore` first: the CLI's exchange handle and a mobile bridge do not
    // both carry a `store`, and an empty position list clamps to nothing at
    // all rather than failing loudly.
    const store = host.getStore(account);
    const listed = store?.positions ? store : exchange?.store;
    const clamped = clampReduceOnlyOrder(order, {
      market,
      exchangeName: exchange?.name,
      positions: listed?.positions ?? EMPTY,
      loaded: listed?.loaded,
      restingOrders: batch?.resting ?? restingOrdersOf(account),
      batch: batch?.sized,
      ticker: findTicker(order.symbol, account),
      bitgetAccountMode: exchange?.bitgetAccountMode,
      onCut: (lock) => {
        cut = lock;
      },
    });
    if (cut) {
      cuts.push({
        symbol: order.symbol,
        requestedSize: order.amount,
        sentSize: clamped.amount,
        reason: cutText(cut, market.precision?.amount),
      });
    }
    return clamped;
  };

  const admitOpening = (account: string, orders: readonly PlaceOrderOpts[]): HostOpeningAdmission | undefined => {
    const admitted = host.admitOpeningOrders?.(account, orders);
    if (admitted && admitted.orders.length !== orders.length)
      throw new Error(`enforced risk admission returned ${admitted.orders.length} orders for ${orders.length}`);
    return admitted;
  };

  const acknowledged = async (
    orders: readonly PlaceOrderOpts[],
    account: string,
    exchange: HostExchange,
    cuts: ReducedOrderCut[],
    dispatch: (order: PlaceOrderOpts) => Promise<readonly string[]>,
    policy?: HostOpeningOrderPolicy,
    batchAdmission?: HostOpeningAdmission,
  ) => {
    const cutOf = new Map<number, ReducedOrderCut>();
    const batch = startBatch(account);
    const sent = await dispatchAcknowledgedOrders({
      orders,
      policy: policy ?? {
        reduceOnlyMarket: (symbol) =>
          !requireMarket(symbol, account).isSpot && exchange.capabilities?.enforcesReduceOnly === true,
        admit: () => {
          throw new Error('Opening acknowledgement is unavailable');
        },
      },
      ...(batchAdmission ? { batchAdmission } : {}),
      ...(host.classifyExposure ? { classify: host.classifyExposure } : {}),
      market: (symbol) => requireMarket(symbol, account),
      positions: (symbol) =>
        (host.getStore(account)?.positions ?? exchange.store?.positions ?? EMPTY).filter(
          (position) => position.symbol === symbol,
        ),
      prepare: (order, index) => {
        const own: ReducedOrderCut[] = [];
        const market = requireMarket(order.symbol, account);
        const clamped = clampReduceOnly(toSafeCexPlaceOrder(order, account), account, market, own, batch);
        if (own[0]) cutOf.set(index, own[0]);
        return clamped;
      },
      dispatch,
      assertCurrent: () => {
        if (requireExchange(account) !== exchange) throw new Error('Account changed before send');
      },
    });
    // A cut says what went out, so one whose close was never sent is left out.
    for (const { index, parts } of sent.result.results) {
      const cut = cutOf.get(index);
      if (cut && parts.some((part) => part.kind === 'closing' && part.outcome !== 'notSent')) cuts.push(cut);
    }
    return sent;
  };

  const readAdmission = (account: string, orders: readonly PlaceOrderOpts[]) => {
    try {
      return { admitted: admitOpening(account, orders) };
    } catch (error) {
      return { refusal: { error } };
    }
  };

  const refusalPolicy = (error: unknown, exchange: HostExchange, account: string): HostOpeningOrderPolicy => ({
    reduceOnlyMarket: (symbol) =>
      !requireMarket(symbol, account).isSpot && exchange.capabilities?.enforcesReduceOnly === true,
    admit: () => {
      throw error;
    },
  });

  /**
   * Settles an admission's reservation with the send's own outcome, success or failure. A failed send throws its own
   * error whatever settling does; a settling error then only goes into `note`, for the observer.
   */
  const settled = async (
    send: () => Promise<readonly string[] | undefined>,
    settle: ((outcome: { ids?: readonly string[]; error?: unknown }) => void) | undefined,
    note: { settlingError?: string },
  ): Promise<{
    readonly orderIds: readonly string[];
    readonly settling?: Pick<HostWriteEvent, 'error' | 'failure'>;
  }> => {
    let ids: readonly string[] | undefined;
    try {
      ids = await send();
    } catch (error) {
      try {
        settle?.({ error });
      } catch (settlingError) {
        note.settlingError = messageOf(settlingError);
      }
      throw error;
    }
    const orderIds = Object.freeze((ids ?? []).slice());
    try {
      settle?.({ ids: orderIds });
    } catch (error) {
      // The order was accepted, and stays so: the observer is told of this beside its IDs.
      return { orderIds, settling: { error: messageOf(error), failure: error } };
    }
    return { orderIds };
  };

  /** The write log names what was sent, not what was asked for. */
  const sizedSummary = (
    summary: string,
    admitted: HostOpeningAdmission | undefined,
    cuts: readonly ReducedOrderCut[],
  ): string => {
    const reasons = [...(admitted?.sizing ?? []), ...cuts].map(({ reason }) => reason);
    return reasons.length > 0 ? `${summary} (${reasons.join(' ')})` : summary;
  };

  /** Every write calls this first. A host that declines writes declines ALL
   *  of them, including any added later — which is the failure mode nine
   *  hand-written throws have. */
  const guardWrites = (): void => {
    if (host.writesRefusedReason) throw new Error(host.writesRefusedReason);
  };

  /** Fires the host's write observer, success or failure, from inside the
   *  body — a wrapper outside it could not see a partial `orderIds` on a
   *  thrown `closePosition`. It never consults the host's owner: a reply that
   *  lands after a replacement is still the venue's outcome, and a host that
   *  retires a binding decides itself what to publish. */
  const observe = (
    method: string,
    account: string,
    summary: string,
    ok: boolean,
    extra: Omit<HostWriteEvent, 'method' | 'account' | 'summary' | 'ok'> = {},
  ): void => {
    host.onWrite?.({ method, account, summary, ok, ...extra });
  };

  /** What the observer is told of orders sent one by one, when a part of them failed. */
  const partFailure = (
    results: readonly BatchOrderResult[],
    failure: { readonly error: unknown; readonly settlingError?: string } | undefined,
  ): Partial<HostWriteEvent> =>
    failure
      ? {
          error: messageOf(failure.error),
          failure: failure.error,
          ...(failure.settlingError !== undefined && { settlingError: failure.settlingError }),
          results,
          ...(results.some((row) => row.parts.some((part) => part.outcome === 'unknown')) && { outcome: 'unknown' }),
        }
      : {};

  const summarizeBalance = (accounts: readonly string[] | undefined): CombinedBalance => {
    // `accounts ?? streaming` and not `accounts?.length ? … : streaming` — an
    // explicitly empty list means "no accounts", not "all of them". The three
    // old copies disagreed on exactly this.
    const names = accounts ?? host.readStreamingAccounts();
    const saved = host.readAllAccounts();
    // Judged on the saved accounts, not the connected ones: while a real account reconnects, the demo
    // must not become the total a script sizes a real order from.
    const outside = demoNamesOutsideTotal(
      accounts
        ? accounts.map((name) => ({ name, exchange: saved.find((account) => account.name === name)?.exchange }))
        : saved.filter((account) => account.active !== false),
    );
    let totalEquity = 0;
    let totalAvailable = 0;
    let totalUsed = 0;
    let totalUpnl = 0;
    let longExposure = 0;
    let shortExposure = 0;
    for (const name of names) {
      if (outside.has(name)) continue;
      const store = host.getStore(name);
      if (!store) continue;
      const balance = store.balance;
      if (balance) {
        totalEquity += balance.total ?? 0;
        totalAvailable += balance.free ?? 0;
        totalUsed += balance.used ?? 0;
        totalUpnl += balance.upnl ?? 0;
      }
      for (const position of store.positions ?? []) {
        const notional = position.notional;
        if (typeof notional !== 'number' || !Number.isFinite(notional)) {
          throw new Error('Position notional is unknown; combined exposure is unavailable');
        }
        if (position.side === 'long') longExposure += notional;
        else if (position.side === 'short') shortExposure += notional;
      }
    }
    if (!Number.isFinite(longExposure) || !Number.isFinite(shortExposure)) {
      throw new Error('Position notional is unknown; combined exposure is unavailable');
    }
    return { totalEquity, totalAvailable, totalUsed, totalUpnl, longExposure, shortExposure, currency: 'USD' };
  };

  const amendOrder = async (orderId: string, patch: UpdateOrderPatch, account: string): Promise<UpdateOrderResult> => {
    guardWrites();
    const exchange = requireExchange(account);
    const updateOrder = requireMethod(exchange, 'updateOrder', account);
    const summary = `updateOrder ${orderId}`;
    try {
      const order = (host.getStore(account)?.orders ?? []).find((candidate) => namesOrder(orderId, candidate));
      if (!order) throw new Error(`updateOrder: no order with id '${orderId}' on account '${account}'`);
      const market = requireMarket(order.symbol, account);
      // A new size follows the placement rule (TEAL-1400): on an opening order it rounds
      // down, so an edit can't make the order larger than entered. A price-only amend
      // sends no size, so the resting one stays exactly as it is.
      const update = patch.update;
      const rounded: { price?: number; amount?: number } = { ...update };
      // A key present and `undefined` is not the same as an absent key: the
      // venue-side `updateOrder` decides "price or amount?" with
      // `Object.hasOwn`, so an explicit `undefined` would read as sent.
      if ('price' in update && update.price === undefined) delete rounded.price;
      if ('amount' in update && update.amount === undefined) delete rounded.amount;
      if ('price' in update && update.price !== undefined) {
        const price = roundOrderPrice(update.price, market);
        if (!Number.isFinite(price) || price <= 0) {
          throw new ScriptValidationError(`updateOrder: invalid price for '${order.symbol}': ${update.price}`);
        }
        assertMinimumPrice(price, market);
        rounded.price = price;
      }
      if ('amount' in update && update.amount !== undefined) {
        assertCloseLikeOrderAmount(update.amount, order, market, exchange.name);
        const amount = sendableOrderSize(update.amount, order, market, exchange.name);
        assertSendableOrderSize(update.amount, amount, order);
        rounded.amount = amount;
      }
      const options = { ...patch, update: rounded, order } as UpdateOrderOpts;
      if (host.submitOrderAmend) await host.submitOrderAmend(account, options);
      else await updateOrder(options);
      observe('updateOrder', account, summary, true);
      return Object.freeze(rounded.amount === undefined ? {} : { sentSize: rounded.amount });
    } catch (error) {
      observe('updateOrder', account, summary, false, { error: messageOf(error) });
      throw error;
    }
  };

  return {
    captureAccountOwners: () => {
      const names = new Set([
        ...host.readAllAccounts().map((account) => account.name),
        ...host.readStreamingAccounts(),
        host.readActiveAccount(),
      ]);
      // A host may throw for an account with no live connection (the web
      // does); that account is unbound for this run and refuses only its own writes.
      const owners = new Map<string, HostExchange | undefined>();
      for (const account of names) {
        try {
          owners.set(account, host.getExchange(account));
        } catch {
          owners.set(account, undefined);
        }
      }
      return (account) => {
        const owner = owners.get(account);
        // Pre-send: a host refusal here propagates, as master's lookup did.
        const current = host.getExchange(account);
        if (owner === undefined && current === undefined) {
          throw new Error(`exchange not connected for account '${account}'`);
        }
        if (current !== owner) throw ownerChangedBeforeSend(account);
      };
    },

    // ── Ambient ──────────────────────────────────────────────────────────
    getActiveAccount: () => host.readActiveAccount(),
    getActiveAccounts: () => host.readStreamingAccounts(),
    getActiveSymbol: () => host.readActiveSymbol(),
    getActiveExchange: (): ExchangeName => {
      const account = host.readActiveAccount();
      // The binding first: web resolves this through a name map with fallbacks
      // the body cannot see, and without it an unknown account reads as the
      // default rather than as an error.
      const named = host.readExchangeNameForAccount?.(account);
      if (named) return lower(named, 'bybit');
      const fromExchange = host.getExchange(account)?.name;
      if (fromExchange) return lower(fromExchange, 'bybit');
      const row = host.readAllAccounts().find((candidate) => candidate.name === account);
      return lower(row?.exchange, 'bybit');
    },
    getAccounts: (): readonly AccountInfo[] => {
      const streaming = new Set(host.readStreamingAccounts());
      return host.readAllAccounts().map((account) => ({
        name: account.name,
        exchange: lower(account.exchange, 'bybit'),
        isStreaming: streaming.has(account.name),
      }));
    },

    // ── Store reads ──────────────────────────────────────────────────────
    getMarkets: (account): readonly Market[] => host.readMarkets?.(account) ?? host.getStore(account)?.markets ?? EMPTY,
    getMarket: (symbol, account): Market | undefined => findMarket(symbol, account),
    getTicker: (symbol, account): Ticker | undefined => findTicker(symbol, account),
    getTickers: (symbols, account): readonly Ticker[] => {
      if (host.readTickers) return host.readTickers(symbols, account);
      const tickers = host.getStore(account)?.tickers;
      if (!tickers) return EMPTY;
      // An empty `symbols` list means NO symbols, not every symbol — the same
      // rule `getCombinedBalance` applies to an empty account list. Mobile's
      // copy returned all of them.
      const want = new Set(symbols);
      return tickers.filter((ticker) => want.has(ticker.symbol));
    },
    getPositions: ({ account, symbol }): readonly Position[] =>
      bySymbol(host.getStore(account)?.positions ?? EMPTY, symbol),
    getOrders: ({ account, symbol }): readonly Order[] =>
      bySymbol((host.getStore(account)?.orders ?? EMPTY).filter(isNotTerminal), symbol),
    getBalance: (account): Balance | undefined =>
      host.readBalance ? host.readBalance(account) : host.getStore(account)?.balance,
    getCombinedBalance: ({ accounts }): CombinedBalance => summarizeBalance(accounts),

    // ── Reads with a host-owned source ───────────────────────────────────
    getHistoricalPosition: (opts): HistoricalPosition | undefined | Promise<HistoricalPosition | undefined> =>
      host.readHistoricalPosition ? host.readHistoricalPosition(opts) : undefined,
    getOrderbook: (symbol, opts) => host.readOrderbook(symbol, opts),
    getCandles: async (symbol, timeframe, opts): Promise<readonly Candle[]> => {
      if (host.readCandles) return host.readCandles(symbol, timeframe, opts);
      const exchange = requireExchange(opts.account);
      // Throws rather than returning empty: "this venue has no candles" and
      // "this venue returned no candles" are different answers, and the web
      // copy used to conflate them by returning `[]` for both. The wording is
      // the CLI's, which said which capability was missing.
      const fetchOHLCV = exchange.fetchOHLCV;
      if (!fetchOHLCV) {
        throw new Error(`getCandles: account '${opts.account}' does not support OHLCV candles`);
      }
      const candles = await fetchOHLCV({
        symbol,
        interval: timeframe,
        from: opts.from,
        to: opts.to,
        limit: opts.limit,
      });
      return candles ?? EMPTY;
    },

    // ── Writes ───────────────────────────────────────────────────────────
    placeOrder: async (opts, account) => {
      guardWrites();
      const exchange = requireExchange(account);
      const placeOrder = requireMethod(exchange, 'placeOrder', account);
      const cuts: ReducedOrderCut[] = [];
      const summary = `placeOrder ${opts.symbol} ${opts.side} ${opts.amount}`;
      const note: { settlingError?: string } = {};
      let isObserved = false;
      /** Tells the observer first: an order whose only part failed then throws what that part threw. */
      const answer = ({ result, failure }: Awaited<ReturnType<typeof acknowledged>>): PlaceOrderResult => {
        const { parts } = result.results[0];
        const isAccepted = parts.every((part) => part.outcome === 'accepted');
        observe('placeOrder', account, sizedSummary(summary, undefined, cuts), isAccepted, {
          orderIds: result.orderIds,
          ...partFailure(result.results, failure),
        });
        isObserved = true;
        if (failure && parts.length === 1 && !isAccepted) throw failure.error;
        return {
          orderIds: result.orderIds,
          parts,
          ...(result.sizing?.[0] ? { sizing: result.sizing[0] } : {}),
          ...(cuts[0] ? { cut: cuts[0] } : {}),
        };
      };
      try {
        const policy = host.openingOrderPolicy?.(account);
        if (policy) return answer(await acknowledged([opts], account, exchange, cuts, placeOrder, policy));
        const order = toSafeCexPlaceOrder(opts, account);
        const clamped = clampReduceOnly(order, account, requireMarket(opts.symbol, account), cuts);
        const { admitted, refusal } = readAdmission(account, [clamped]);
        if (admitted?.beforeSend || refusal) {
          // Clamped again as it is sent: from the size asked, or resting orders would be taken off twice.
          cuts.length = 0;
          return answer(
            await acknowledged(
              [order],
              account,
              exchange,
              cuts,
              placeOrder,
              refusal ? refusalPolicy(refusal.error, exchange, account) : undefined,
              admitted,
            ),
          );
        }
        const settle = admitted?.reserve();
        const { orderIds, settling } = await settled(() => placeOrder(admitted?.orders[0] ?? clamped), settle, note);
        observe('placeOrder', account, sizedSummary(summary, admitted, cuts), true, { orderIds, ...settling });
        const sizing = admitted?.sizing?.[0];
        return { orderIds, ...(sizing ? { sizing } : {}), ...(cuts[0] ? { cut: cuts[0] } : {}) };
      } catch (error) {
        if (!isObserved)
          observe('placeOrder', account, summary, false, { error: messageOf(error), failure: error, ...note });
        throw error;
      }
    },
    placeOrders: async (orders, account) => {
      guardWrites();
      const exchange = requireExchange(account);
      const placeOrders = requireMethod(exchange, 'placeOrders', account);
      const cuts: ReducedOrderCut[] = [];
      const summary = `placeOrders ${orders.length}x ${orders[0]?.symbol ?? ''}`.trim();
      const note: { settlingError?: string } = {};
      try {
        const policy = host.openingOrderPolicy?.(account);
        if (policy) {
          const { result, failure } = await acknowledged(
            orders,
            account,
            exchange,
            cuts,
            (order) => placeOrders([order]),
            policy,
          );
          observe(
            'placeOrders',
            account,
            sizedSummary(summary, undefined, cuts),
            result.results.every((row) => row.parts.every((part) => part.outcome === 'accepted')),
            {
              orderIds: result.orderIds,
              ...partFailure(result.results, failure),
            },
          );
          return cuts.length > 0 ? { ...result, cuts } : result;
        }
        const cache = new Map<string, Market>();
        const rounded = orders.map((order) => toSafeCexPlaceOrder(order, account, cache));
        const batch = startBatch(account);
        const payload: PlaceOrderOpts[] = [];
        const kept: number[] = [];
        const leftOut: { index: number; error: BatchOrderLeftOutError }[] = [];
        for (const [index, order] of rounded.entries()) {
          try {
            payload.push(clampReduceOnly(order, account, requireMarket(order.symbol, account, cache), cuts, batch));
            kept.push(index);
          } catch (error) {
            if (!(error instanceof BatchOrderLeftOutError)) throw error;
            leftOut.push({ index, error });
            cuts.push({ symbol: order.symbol, requestedSize: order.amount, sentSize: 0, reason: error.message });
          }
        }
        const { admitted, refusal } = readAdmission(account, payload);
        if (admitted?.beforeSend || refusal) {
          cuts.length = 0; // As in placeOrder.
          // The admission answered for the orders kept, so those go in, and the answer gets every order back.
          const { result: sent, failure } = await acknowledged(
            kept.map((index) => rounded[index]),
            account,
            exchange,
            cuts,
            (order) => placeOrders([order]),
            refusal ? refusalPolicy(refusal.error, exchange, account) : undefined,
            admitted,
          );
          if (refusal && !sent.results.some((row) => row.parts.some((part) => part.kind === 'closing')))
            throw refusal.error;
          const result = {
            ...sent,
            results: [
              ...sent.results.map((row) => ({ ...row, index: kept[row.index] })),
              ...leftOut.map(({ index, error }) => ({
                index,
                parts: [
                  {
                    kind: 'closing' as const,
                    amount: rounded[index].amount,
                    outcome: 'notSent' as const,
                    orderIds: EMPTY,
                    error: error.message,
                  },
                ],
              })),
            ].sort((a, b) => a.index - b.index),
          };
          observe(
            'placeOrders',
            account,
            sizedSummary(summary, undefined, cuts),
            result.results.every((row) => row.parts.every((part) => part.outcome === 'accepted')),
            {
              orderIds: result.orderIds,
              ...partFailure(result.results, failure),
            },
          );
          return cuts.length > 0 ? { ...result, cuts } : result;
        }
        const settle = admitted?.reserve();
        const { orderIds, settling } = await settled(
          () => placeOrders(admitted ? [...admitted.orders] : payload),
          settle,
          note,
        );
        observe('placeOrders', account, sizedSummary(summary, admitted, cuts), true, { orderIds, ...settling });
        return {
          orderIds,
          ...(admitted?.sizing?.length ? { sizing: admitted.sizing } : {}),
          ...(cuts.length > 0 ? { cuts } : {}),
        };
      } catch (error) {
        const partial = ScriptBatchOrderError.from(error);
        observe('placeOrders', account, summary, false, {
          error: messageOf(error),
          failure: error,
          ...note,
          ...(partial && {
            partialOrderIds: partial.partialOrderIds,
            ...(partial.outcome !== undefined && { outcome: partial.outcome }),
            ...(partial.partialOrderCount !== undefined && { partialOrderCount: partial.partialOrderCount }),
            ...(partial.totalOrderCount !== undefined && { totalOrderCount: partial.totalOrderCount }),
          }),
        });
        throw partial ?? error;
      }
    },
    cancelOrder: async (orderId, { account, symbol }) => {
      guardWrites();
      const exchange = requireExchange(account);
      const cancelOrders = requireMethod(exchange, 'cancelOrders', account);
      const summary = `cancelOrder ${orderId}`;
      try {
        // Re-resolved against the host's own store: the caller's copy is a
        // snapshot, and several venues cancel-and-replace from the object they
        // are handed.
        const order = (host.getStore(account)?.orders ?? []).find(
          (candidate) => namesOrder(orderId, candidate) && (symbol === undefined || candidate.symbol === symbol),
        );
        if (!order) throw new Error(`cancelOrder: no order with id '${orderId}' on account '${account}'`);
        await cancelOrders([order]);
        observe('cancelOrder', account, summary, true);
      } catch (error) {
        observe('cancelOrder', account, summary, false, { error: messageOf(error) });
        throw error;
      }
    },
    cancelOrders: async (filter: CancelFilter, account) => {
      guardWrites();
      const exchange = requireExchange(account);
      const cancelOrders = requireMethod(exchange, 'cancelOrders', account);
      const listed = (host.getStore(account)?.orders ?? []).filter(isNotTerminal);
      let candidates = listed;
      let keptAttached = 0;
      // An id list answers the question the other fields exist to ask, so it
      // REPLACES them — a caller that enumerated 25 of 40 resting orders must
      // not have symbol/side widen that back to 40.
      if (filter.ids !== undefined) {
        const wanted = filter.ids;
        candidates = candidates.filter((order) => wanted.some((id) => namesOrder(id, order)));
      } else {
        if (filter.symbol !== undefined) candidates = candidates.filter((o) => o.symbol === filter.symbol);
        if (filter.side !== undefined) candidates = candidates.filter((o) => o.side === filter.side);
        if (filter.reduceOnly !== undefined) {
          const want = Boolean(filter.reduceOnly);
          candidates = candidates.filter((o) => Boolean(o.reduceOnly) === want);
        }
        if (filter.side !== undefined || filter.reduceOnly !== undefined) {
          const matched = candidates.length;
          candidates = withoutLegsOfKeptEntries(candidates, listed);
          keptAttached = matched - candidates.length;
        }
      }
      const kept = keptAttached > 0 ? { keptAttached } : {};
      const summary = `cancelOrders ${candidates.length}x ${filter.symbol ?? ''}`.trim();
      if (candidates.length === 0) return { canceled: 0, ...kept };
      try {
        await cancelOrders(candidates);
        observe('cancelOrders', account, summary, true);
        return { canceled: candidates.length, ...kept };
      } catch (error) {
        observe('cancelOrders', account, summary, false, { error: messageOf(error) });
        throw error;
      }
    },
    updateOrder: (orderId, patch: UpdateOrderPatch, account) => amendOrder(orderId, patch, account),
    amendEntryStop: async (entryOrderId, stopPrice, account) => {
      guardWrites();
      const summary = `amendEntryStop ${entryOrderId}`;
      const orders = host.getStore(account)?.orders ?? [];
      const entry = orders.find((candidate) => candidate.id === entryOrderId);
      // the attached stop is an order row of its own; moving it is an amend of that row (TEAL-541)
      const leg = entry && attachedStopLegOf(entry, orders);
      if (!leg) {
        const error = new ScriptValidationError(
          entry
            ? `amendEntryStop: order '${entryOrderId}' has no attached stop loss; adding one is not supported`
            : `amendEntryStop: no order with id '${entryOrderId}' on account '${account}'`,
        );
        observe('amendEntryStop', account, summary, false, { error: error.message });
        throw error;
      }
      await amendOrder(leg.id, { update: { price: stopPrice } }, account);
    },
    closePosition: async (opts: Omit<ClosePositionOpts, 'account'>, account) => {
      const intent = capturePlacementIntent();
      guardWrites();
      const exchange = requireExchange(account);
      const summary = `closePosition ${opts.symbol}${opts.side ? ` ${opts.side}` : ''}`;
      const orderIds: string[] = [];
      let sentLegs = 0;
      try {
        if (opts.amount !== undefined && opts.percent !== undefined) {
          throw new ScriptValidationError('Set only one of close amount and percent');
        }
        const candidates = (host.getStore(account)?.positions ?? []).filter(
          (position) =>
            position.symbol === opts.symbol &&
            (!opts.side || position.side === opts.side) &&
            (opts.id === undefined || position.id === opts.id),
        );
        if (candidates.length === 0) return { orderIds: Object.freeze([]) };
        const market = requireMarket(opts.symbol, account);
        const pending = new Set(candidates);
        let batchOpen = true;
        let firstFailure: { error: unknown } | undefined;
        const executions: Promise<void>[] = [];
        const executePosition = async (position: Position): Promise<readonly string[]> => {
          if (!batchOpen) throw new ScriptValidationError('Close batch is closed');
          if (firstFailure) throw firstFailure.error;
          if (!pending.delete(position))
            throw new ScriptValidationError('Close candidate is invalid or already executed');
          // The next leg's pre-send fence. A host may refuse here itself (the
          // web throws on a retired binding); either way the catch records the
          // legs already sent without consulting the host again.
          if ((host.runPositionCloses || sentLegs > 0) && host.getExchange(account) !== exchange) {
            throw new ScriptOwnerChangedError('closePosition', account, sentLegs, orderIds);
          }
          // `position.contracts` is BASE and `placeOrder.amount` is NATIVE —
          // they differ by `contractSize`, so the old fallback asked a
          // thousandfold on OKX's `DOGE-USDT-SWAP` and a fraction of the
          // position on a Bybit inverse market. `opts.amount` is already
          // native by contract; only the fallback needed converting.
          const amount =
            opts.percent !== undefined
              ? roundPercentageCloseSize(nativePositionSize(position, market), opts.percent, market, exchange.name)
              : (opts.amount ?? nativePositionSize(position, market));
          if (amount === null)
            throw new ScriptValidationError(
              `closePosition: native size is unknown for '${opts.symbol}'; refresh the position before closing`,
            );
          const closeAmount = roundMarketCloseSize(amount, market, exchange.name);
          if (!Number.isFinite(closeAmount) || closeAmount <= 0) {
            throw new ScriptValidationError(`closePosition: non-positive size for '${opts.symbol}'`);
          }
          const side = position.side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy;
          const close = { symbol: opts.symbol, side, type: OrderType.Market };
          const { loaded } = host.getStore(account) ?? {};
          assertWholeSubLotClose(closeAmount, close, market, { positions: [position], loaded }, exchange.name);
          const placeOrder = requireMethod(exchange, 'placeOrder', account);
          const child = intent
            ? placementLegIntent(intent, JSON.stringify([position.symbol, position.side, position.id]))
            : undefined;
          const ids = await runWithPlacementIntent(child?.id, () =>
            placeOrder({
              ...close,
              amount: closeAmount,
              reduceOnly: true,
            } as PlaceOrderOpts),
          );
          sentLegs += 1;
          for (const id of ids ?? []) orderIds.push(id);
          return Object.freeze([...(ids ?? [])]);
        };
        const execute = (position: Position): Promise<readonly string[]> => {
          const execution = executePosition(position);
          executions.push(
            execution.then(
              () => {},
              (error) => {
                firstFailure ??= { error };
              },
            ),
          );
          return execution;
        };
        let result: ClosePositionResult | undefined;
        try {
          if (host.runPositionCloses) result = await host.runPositionCloses(account, candidates, execute);
          else for (const position of candidates) await execute(position);
        } catch (error) {
          firstFailure ??= { error };
        } finally {
          // A settled hook cannot schedule another send; started sends retain their receipts.
          batchOpen = false;
          await Promise.all(executions);
        }
        if (firstFailure) throw firstFailure.error;
        observe('closePosition', account, summary, true, { orderIds });
        return { orderIds: Object.freeze(orderIds), ...(result?.skipped ? { skipped: result.skipped } : {}) };
      } catch (error) {
        // Partial ids matter here: some legs may already be live.
        observe('closePosition', account, summary, false, { orderIds, error: messageOf(error) });
        throw sentLegs > 0 ? partlyClosed(error, sentLegs, orderIds) : error;
      }
    },
    setLeverage: async (symbol, leverage, account, side) => {
      guardWrites();
      const exchange = requireExchange(account);
      const setLeverage = requireMethod(exchange, 'setLeverage', account);
      const summary = `setLeverage ${symbol} ${leverage}${side ? ` ${side}` : ''}`;
      try {
        await setLeverage(symbol, leverage, side);
        observe('setLeverage', account, summary, true);
      } catch (error) {
        observe('setLeverage', account, summary, false, { error: messageOf(error) });
        throw error;
      }
    },
    setPositionMode: async (mode, account) => {
      guardWrites();
      const exchange = requireExchange(account);
      const change = requireMethod(exchange, 'changePositionMode', account);
      const summary = `setPositionMode ${String(mode)}`;
      try {
        await change(String(mode) === 'hedged');
        observe('setPositionMode', account, summary, true);
      } catch (error) {
        observe('setPositionMode', account, summary, false, { error: messageOf(error) });
        throw error;
      }
    },
    setMarginType: async (symbol, marginType, account) => {
      guardWrites();
      const exchange = requireExchange(account);
      const change = requireMethod(exchange, 'changeMarginType', account);
      const summary = `setMarginType ${symbol} ${String(marginType)}`;
      try {
        // `(isolated, symbol?)`, NOT `(symbol, marginType)`. Passing a symbol
        // where the boolean is read coerces truthy and sets isolated on every
        // call — which is what this did until the seam stopped using `unknown`.
        await change(String(marginType) === 'isolated', symbol);
        observe('setMarginType', account, summary, true);
      } catch (error) {
        observe('setMarginType', account, summary, false, { error: messageOf(error) });
        throw error;
      }
    },

    // ── Side channels ────────────────────────────────────────────────────
    /**
     * `guardWrites()` FIRST. `runCommand` is a write — it is in
     * `CORE_WRITE_API_PATHS`, and `OEMS_WRITE_API_PATHS` excludes it by name
     * as "the REPL escape hatch", because `runCommand('buy $1000')` places an
     * order without touching any other verb on this interface.
     *
     * It was the one write that did not call `guardWrites`, so a host
     * declaring `writesRefusedReason` still executed it. Nothing bound a
     * `runCommand` on such a host, so it was latent rather than live — but
     * "latent" is what the declared property exists to stop being load-bearing.
     * The refusal test enumerated nine methods by hand and missed this one,
     * which is precisely the by-hand omission the property replaced; it is
     * derived from the interface now.
     */
    runCommand: async (command, opts): Promise<RunCommandResult> => {
      guardWrites();
      if (!host.runCommand) {
        throw new Error('runCommand is not available on this host');
      }
      return host.runCommand(command, opts);
    },
    print: (text: string, kind: PrintKind) => host.print?.(text, kind),

    signer: undefined,
  };
};

/**
 * A later leg's classified failure alone would deny the closes already sent. The same error is kept, because hosts
 * recognise theirs by type; one with no outcome is left as it is.
 */
const partlyClosed = (error: unknown, sentLegs: number, orderIds: readonly string[]): unknown => {
  const { outcome, message, partialOrderIds } = serializeCommandError(error);
  if (outcome === undefined) return error;
  const known = [...orderIds, ...(partialOrderIds ?? [])];
  return Object.assign(error as Error, {
    message: known.length > 0 ? `${message} (Orders already sent: ${known.join(', ')})` : message,
    outcome: outcome === 'notSent' ? 'rejected' : outcome,
    partialOrderIds: known,
    partialOrderCount: Math.max(sentLegs, known.length),
  });
};

const messageOf = (error: unknown): string =>
  error instanceof Error ? error.message : typeof error === 'string' ? error : 'Unknown error';
