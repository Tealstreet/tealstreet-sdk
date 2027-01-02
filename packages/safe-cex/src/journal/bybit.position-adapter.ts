import type { BybitClosedRow } from './bybit.evidence';
import type { BybitLifecycle, BybitReconstruction } from './bybit.lifecycles';
import type { PositionRecord } from './position.types';

import BigNumber from 'bignumber.js';

import { withHistoryCompleteness } from '../historyCompleteness';
import { PositionSide } from '../types';
import { BYBIT_SETTLE_MS, bybitRowTime } from './bybit.evidence';

/**
 * Bybit `/v5/position/closed-pnl` -> canonical `PositionRecord`.
 *
 * Unlike OKX, a bybit row is NOT a round trip. Measured on an identical ladder (open 3x,
 * close in thirds): OKX emitted one row for the whole position, bybit emitted three — one
 * per partial close, each carrying the position's entry price and that partial's exit.
 * Left unaggregated, a trade count reads 1 on OKX and 3 on bybit for the same activity,
 * and every per-trade statistic is wrong on one of them.
 *
 * So this folds. Three venue facts constrain how:
 *
 * - **`opened == closed` on every row**, so the fold cannot group by open time and the
 *   resulting record has no `openedAt` — the model makes that field optional precisely
 *   because forcing it here would claim a zero hold time for every bybit trade.
 * - **`closedPnl` is NET** of `openFee` + `closeFee`; canonical is gross.
 * - **`side` is the CLOSING side and inverts** — a `Sell` close means the position was
 *   long. Getting this backwards flips every record and still typechecks.
 */

const num = (value: unknown) => {
  const parsed = Number.parseFloat(String(value ?? ''));
  return Number.isFinite(parsed) ? parsed : 0;
};

/**
 * Bybit reports the manner of the close, so liquidation and ADL are distinguishable here
 * even though neither has been deliberately produced on a test account yet.
 */
const CLOSE_REASON: Record<string, PositionRecord['closeReason']> = {
  Trade: 'user',
  AdlTrade: 'adl',
  BustTrade: 'liquidation',
  Settle: 'settlement',
};

export type BybitPositionAdapterDeps = {
  account: string;
  /**
   * Settlement currency for a symbol, from the market's quote currency.
   *
   * A RESOLVER, not a constant. Bybit's `getCategoryForSymbol` returns `linear` for
   * everything and its linear category spans both USDT and USDC quotes, so one closed-PnL
   * response legitimately mixes settlement currencies. Stamping a single currency across
   * the batch would mislabel every USDC position AND make a multi-currency check pass by
   * construction — the row itself carries no currency to catch it with.
   */
  resolveSettleCurrency: (symbol: string) => string;
  /**
   * The hedge leg for a closing order, from `/v5/order/history.positionIdx`
   * (`0` one-way, `1` long, `2` short).
   *
   * Required as a dependency rather than read off the row because bybit does not put the
   * leg on the closed-PnL row OR on the fill — it exists only on the order axis, so a
   * hedged account is a two-axis join on `orderId`. Returning `undefined` means the join
   * was unavailable. The range stays incomplete until every closing order is joined;
   * only an explicit `'both'` proves one-way mode.
   */
  resolveLeg?: (orderId: string) => PositionSide | 'both' | undefined;
  /**
   * The fills-derived context for a round trip: when it opened, and the funding that
   * accrued while it was open.
   *
   * Supplied rather than read off the row because bybit reports NEITHER. Every closed-PnL
   * row returns `opened == closed`, and `closedPnl` is net of funding while carrying no
   * funding field — so both come from `reconstructPositionIntervals` over the fills axis.
   *
   * Returning `undefined` (no fills available, or the position was already open when the
   * fills window began) leaves the record exactly as it was: no `openedAt`, funding 0, and
   * `realizedPnl` still net of funding. That is the honest degradation — the alternative is
   * a confident number built from an interval we could not actually see.
   */
  resolveContext?: (args: {
    symbol: string;
    positionSide: PositionSide | 'both';
    closedAt: number;
  }) => { openedAt?: number; funding: number; fundingAttributed: boolean } | undefined;
};

/**
 * Fold bybit's per-partial rows into round trips.
 *
 * **The grouping heuristic, and its limits.** Rows are bucketed by
 * `(symbol, leg, side, avgEntryPrice)`. A position's entry price is constant across its
 * partial closes, which is what makes this work — verified on the measured ladder, where all three rows carried `entry=0.07088`.
 *
 * It is a heuristic, not a proof, and it is wrong in two knowable ways:
 *
 * 1. Closing a position fully and re-opening it at the *identical* average price merges
 *    two round trips into one.
 * 2. Adding to a position between partial closes changes its average entry, which splits
 *    one round trip into two.
 *
 * Both are resolvable only by carrying running position state from fills. Until that
 * exists, `closeCount` makes the fold visible to consumers and these limits are stated
 * rather than hidden behind a confident-looking number.
 */
/** @deprecated Compatibility for unaudited variants and diagnostics. Canonical Bybit uses the joined fold below. */
export const aggregateBybitClosedPnl = (
  rows: Array<Record<string, any>>,
  deps: BybitPositionAdapterDeps,
): PositionRecord[] => {
  // Bucket by key FIRST, then split each bucket into runs. Comparing only against the
  // previously seen row is wrong the moment two symbols or two hedge legs close
  // interleaved: DOGE@t1, BTC@t2, DOGE@t3 reads as three runs and puts bybit straight
  // back onto per-partial grain, which is the single thing this fold exists to prevent.
  const buckets = new Map<string, { leg: PositionSide | 'both'; rows: Array<Record<string, any>> }>();
  for (const row of rows) {
    const orderId = String(row.orderId ?? '');
    const leg = orderId ? deps.resolveLeg?.(orderId) : undefined;
    if (leg !== PositionSide.Long && leg !== PositionSide.Short && leg !== 'both') {
      // Do not publish partial aggregates with keys/counts that change when the
      // missing order later joins. Leave raw close rows untouched for that retry.
      return withHistoryCompleteness([], { incomplete: true, reason: 'unresolvedHedgeLeg' });
    }
    // Compare the entry price NUMERICALLY: bybit returns decimal strings, so "0.07088"
    // and "0.070880" are the same price and must not split a round trip.
    const key = `${row.symbol}|${leg}|${row.side}|${num(row.avgEntryPrice)}`;
    const bucket = buckets.get(key);
    if (bucket) bucket.rows.push(row);
    else buckets.set(key, { leg, rows: [row] });
  }

  const records: PositionRecord[] = [];
  for (const { rows: bucket, leg } of buckets.values()) {
    const ordered = [...bucket].sort((a, b) => num(a.updatedTime) - num(b.updatedTime));
    // Within a bucket every row shares symbol, leg, side and entry price, so the only
    // thing separating two round trips is a re-open at the identical average price.
    //
    // **THAT COLLISION IS NOT HYPOTHETICAL — IT HAS BEEN MEASURED, AND IT LOSES A ROUND
    // TRIP.** This note previously called it a documented limit with "no signal on this
    // axis to split it", which read as a corner case. On the nightly e2e account
    // (2026-08-12) the suite ran four long DOGEUSDT round trips and this fold produced
    // three: two of the flip cycles closed at an IDENTICAL `avgEntryPrice` of 0.07078
    // (rows `updatedTime` 1786547559607 and 1786547721251), so they bucketed together and
    // folded into one record. The third flip escaped only because the market had moved a
    // tick, to 0.07074.
    //
    // Identical entry prices are not rare — they are the NORMAL case for a quiet market
    // and repeated same-size orders, which is exactly what an automated suite and a
    // gridding user both produce. Anything counting trades, win rate or average hold time
    // on bybit is undercounting, and the merged records carry a `closedSize` that is the
    // SUM of two positions.
    //
    // "No signal on this axis" is still true of the closed-PnL rows alone, and is also the
    // wrong frame: the caller reconstructs `PositionInterval[]` from FILLS and already
    // passes them in via `deps.resolveContext`, and those intervals do know where a
    // re-open happened. Splitting a bucket on interval boundaries is the fix; it is not
    // done here because changing the fold on a venue that currently PASSES needs its own
    // verification pass, and this was found by the ground-truth grader
    // (`yarn history-audit --ground-truth`), which can now prove the fix rather than
    // assume it.
    const record = foldRun(ordered, deps, leg);
    if (record) records.push(record);
  }

  return records.sort((a, b) => (a.closedAt ?? 0) - (b.closedAt ?? 0));
};

export type BybitLifecycleAdapterDeps = Omit<BybitPositionAdapterDeps, 'resolveContext'> &
  BybitReconstruction & {
    readonly from?: number;
    readonly to?: number;
    readonly now: number;
    /** Symbols whose missing order may still be found; their unjoined closes wait for a retry. */
    readonly unsettledLegs?: ReadonlySet<string>;
    readonly isInverse?: (symbol: string) => boolean;
    /** Native PnL, fees and funding; no `rows` when the position is valued from its own fills. */
    readonly resolveLifecycleContext?: (
      lifecycle: BybitLifecycle,
      rows?: readonly BybitClosedRow[],
    ) => BybitLifecycleContext | undefined;
    /** When a symbol's profit was settled to cash, which a closed-PnL row leaves out. */
    readonly settledProfitTimes?: (symbol: string) => readonly number[];
    /** Told when an order's separate rows close more than the order's own size. */
    readonly onOverfullOrder?: () => void;
  };

export type BybitLifecycleContext = {
  readonly openedAt: number;
  readonly realizedPnl: number;
  readonly fees: number;
  readonly funding: number;
  readonly fundingAttributed: boolean;
  /** The fills' opening price, where the rows carry a settlement's price instead. */
  readonly avgEntryPrice?: number;
  readonly realizedPnlIncomplete?: true;
};

const rowSize = (row: BybitClosedRow) => new BigNumber(String(row.closedSize)).abs();

const totalSize = (rows: readonly BybitClosedRow[]) =>
  rows.reduce((sum, row) => sum.plus(rowSize(row)), new BigNumber(0));
const createdTime = (row: BybitClosedRow) => Number(row.createdTime) || 0;

/** Names one close of one order. The leg stays out, so finding it later updates the row instead of adding one. */
const closingOrderKey = (account: string, row: BybitClosedRow) =>
  JSON.stringify([
    'bybit-closing-order',
    account,
    row.symbol,
    ...(row.orderId ? [String(row.orderId), createdTime(row)] : [[row.side, bybitRowTime(row), row.closedSize]]),
  ]);

/**
 * Every separate close of each order. Rows with one `createdTime` are versions of one close, so the
 * newest stays; rows with different ones are separate closes, unless together they close more than
 * the order's own `qty`. Then they can only be versions too, and `onOverfullOrder` hears of it.
 */
const closesByOrder = (rows: readonly BybitClosedRow[], onOverfullOrder?: () => void) => {
  const versions = new Map<string, Map<number, BybitClosedRow>>();
  const newest = (a: BybitClosedRow, b: BybitClosedRow) =>
    (bybitRowTime(b) - bybitRowTime(a) || rowSize(b).comparedTo(rowSize(a)) || 0) > 0 ? b : a;
  for (const row of rows) {
    const id = String(row.orderId ?? '') || JSON.stringify(row);
    const closes = versions.get(id) ?? new Map<number, BybitClosedRow>();
    const prior = closes.get(createdTime(row));
    closes.set(createdTime(row), prior ? newest(prior, row) : row);
    versions.set(id, closes);
  }
  const byOrder = new Map<string, readonly BybitClosedRow[]>();
  for (const [id, closes] of versions) {
    const separate = [...closes.values()];
    // A missing or zero `qty` says nothing about the order's size, so both rows stay.
    const orderSize = Math.max(...separate.map((row) => Math.abs(num(row.qty))));
    const overfull = separate.length > 1 && orderSize > 0 && totalSize(separate).gt(orderSize);
    if (overfull) onOverfullOrder?.();
    byOrder.set(id, overfull ? [separate.reduce(newest)] : separate);
  }
  return byOrder;
};

/** Value a position from its own fills, where a closing order's row covers other positions too. */
const recordFromFills = (
  lifecycle: BybitLifecycle,
  rows: readonly BybitClosedRow[],
  deps: BybitLifecycleAdapterDeps,
): PositionRecord | undefined => {
  const { interval } = lifecycle;
  const settleCurrency = deps.resolveSettleCurrency(interval.symbol);
  // Bybit names no fee currency on a linear fill; the settlement coin is what it charges.
  const foreignFee = interval.feeCurrencies.some((currency) => currency && currency !== settleCurrency);
  if (foreignFee || deps.isInverse?.(interval.symbol)) return undefined;
  const direction = interval.side === PositionSide.Long ? 1 : -1;
  return {
    key: '',
    account: deps.account,
    symbol: interval.symbol,
    settleCurrency,
    side: interval.side,
    positionSide: interval.positionSide,
    state: 'closed',
    closedAt: Math.round(interval.closedAt ?? 0),
    closedSize: interval.closedSize,
    closedNotional: interval.avgExitPrice * interval.closedSize,
    leverage: num(rows[0]?.leverage) || undefined,
    venueId: rows[0] ? String(rows[0].orderId) : lifecycle.closingOrderIds[0],
    avgEntryPrice: interval.avgEntryPrice,
    avgExitPrice: interval.avgExitPrice,
    realizedPnl: direction * (interval.avgExitPrice - interval.avgEntryPrice) * interval.closedSize,
    fees: interval.fees,
    funding: 0,
    fundingAttributed: false,
    provenance: 'derived',
    sourceAxis: 'fills+orders',
    closeCount: lifecycle.closingOrderIds.length,
  };
};

/**
 * Publish each proven position once, and every other close in the window as its own row, so no
 * reported close disappears. `closingOrderIds` lets a store retire the latter.
 */
export const aggregateBybitClosedLifecycles = (
  rows: readonly BybitClosedRow[],
  deps: BybitLifecycleAdapterDeps,
): PositionRecord[] => {
  const byOrder = closesByOrder(rows, deps.onOverfullOrder);
  const inWindow = (at: number) => at >= (deps.from ?? -Infinity) && at <= (deps.to ?? Infinity);
  const settling = (at: number) => at > deps.now - BYBIT_SETTLE_MS;
  let unresolved = false;

  const closers = new Map<string, BybitLifecycle[]>();
  for (const lifecycle of deps.lifecycles)
    for (const id of lifecycle.closingOrderIds) closers.set(id, [...(closers.get(id) ?? []), lifecycle]);
  const closersOf = (id: string) => closers.get(id) ?? [];
  /** What an order's fills closed, across every position it closed. */
  const closedBy = (id: string) =>
    closersOf(id).reduce((sum, each) => sum.plus(each.closingOrderSizes.get(id) ?? NaN), new BigNumber(0));
  const partners = (lifecycle: BybitLifecycle) => lifecycle.closingOrderIds.flatMap(closersOf);

  const candidates = new Map<BybitLifecycle, PositionRecord>();
  for (const lifecycle of deps.lifecycles) {
    const { interval } = lifecycle;
    const leg = interval.positionSide;
    if (!interval.complete || interval.closedAt === undefined || !lifecycle.closingId) continue;
    const run = lifecycle.closingOrderIds
      .flatMap((id) => byOrder.get(id) ?? [])
      .sort((a, b) => bybitRowTime(a) - bybitRowTime(b));
    const missing = lifecycle.closingOrderIds.some((id) => !byOrder.has(id));
    const rowsToCome = lifecycle.closingOrderIds.some((id) => totalSize(byOrder.get(id) ?? []).lt(closedBy(id)));
    if (rowsToCome && settling(interval.closedAt)) {
      if (inWindow(interval.closedAt)) unresolved = true;
      continue;
    }
    const agrees = run.every((row) => {
      const id = String(row.orderId);
      return (
        row.symbol === interval.symbol &&
        row.side === (interval.side === PositionSide.Long ? 'Sell' : 'Buy') &&
        bybitRowTime(row) > 0 &&
        deps.resolveLeg?.(id) === leg &&
        totalSize(byOrder.get(id) ?? []).eq(closedBy(id))
      );
    });
    if (!agrees) continue;
    const shared = lifecycle.closingOrderIds.some((id) => closersOf(id).length > 1);
    const fromFills = shared || missing;
    const record = fromFills ? recordFromFills(lifecycle, run, deps) : foldRun(run, deps, leg);
    if (!record) continue;
    const context = deps.resolveLifecycleContext?.(lifecycle, fromFills ? undefined : run);
    if (deps.resolveLifecycleContext && !context) {
      // Its closes still get their own rows below; a late ledger row is worth one more read.
      if (settling(interval.closedAt) && inWindow(interval.closedAt)) unresolved = true;
      continue;
    }
    const size = run.reduce((sum, row) => sum + Math.abs(num(row.closedSize)), 0);
    candidates.set(lifecycle, {
      ...record,
      key: JSON.stringify([
        'bybit-lifecycle-v2',
        deps.account,
        interval.symbol,
        leg,
        lifecycle.openingId,
        lifecycle.closingId,
      ]),
      ...context,
      openedAt: interval.openedAt,
      closingOrderIds: lifecycle.closingOrderIds,
      avgEntryPrice:
        context?.avgEntryPrice ??
        (fromFills
          ? record.avgEntryPrice
          : run.reduce((sum, row) => sum + Math.abs(num(row.closedSize)) * num(row.avgEntryPrice), 0) / size),
      // Why the position stopped existing is what its last close says, not its first.
      closeReason: run.length > 0 ? closeReasonOf(run[run.length - 1]) : undefined,
    });
  }

  // Positions sharing a closing order stand or fall together: its row is one amount for all of them.
  for (let size = -1; size !== candidates.size;) {
    size = candidates.size;
    for (const lifecycle of [...candidates.keys()])
      if (partners(lifecycle).some((partner) => !candidates.has(partner))) candidates.delete(lifecycle);
  }
  const published = new Set([...candidates.keys()].filter((each) => inWindow(candidates.get(each)?.closedAt ?? NaN)));
  for (const lifecycle of published) for (const partner of partners(lifecycle)) published.add(partner);
  const records = [...published].flatMap((lifecycle) => candidates.get(lifecycle) ?? []);
  const represented = new Set([...published].flatMap((lifecycle) => lifecycle.closingOrderIds));

  /** Whether profit was settled while the position of this lone close may have been open. */
  const missesSettledProfit = (id: string, symbol: string, at: number) => {
    const own = closersOf(id);
    const known = own.length > 0 && own.every(({ interval }) => interval.complete);
    const openedAt = known ? Math.min(...own.map(({ interval }) => interval.openedAt)) : -Infinity;
    return (deps.settledProfitTimes?.(symbol) ?? []).some(
      (settledAt) =>
        settledAt >= openedAt &&
        settledAt <= at &&
        // A proven one-way position open at that moment leaves no room for another.
        !deps.lifecycles.some(
          ({ interval, closingOrderIds }) =>
            interval.symbol === symbol &&
            interval.positionSide === 'both' &&
            interval.complete &&
            !closingOrderIds.includes(id) &&
            interval.openedAt < settledAt &&
            settledAt < (interval.closedAt ?? Infinity),
        ),
    );
  };

  for (const [id, row] of [...byOrder].flatMap(([order, closes]) => closes.map((close) => [order, close] as const))) {
    const at = bybitRowTime(row);
    if ((at > 0 && !inWindow(at)) || represented.has(id) || rowSize(row).isZero()) continue;
    const leg = deps.resolveLeg?.(id);
    const awaitsLeg = leg === undefined && deps.unsettledLegs?.has(String(row.symbol));
    const awaitsFills = settling(at) && !deps.executed.get(id)?.gte(totalSize(byOrder.get(id) ?? []));
    // With every order read done and no leg found, 'both' claims no hedge leg; `side` is still Bybit's.
    const record = at > 0 && !awaitsLeg && !awaitsFills ? foldRun([row], deps, leg ?? 'both') : null;
    if (record)
      records.push({
        ...record,
        key: closingOrderKey(deps.account, row),
        closingOrderIds: row.orderId ? [String(row.orderId)] : [],
        ...(missesSettledProfit(id, String(row.symbol), at) ? { realizedPnlIncomplete: true as const } : {}),
      });
    else unresolved = true;
  }
  records.sort((a, b) => (a.closedAt ?? 0) - (b.closedAt ?? 0));
  return unresolved ? withHistoryCompleteness(records, { incomplete: true, reason: 'unresolvedLifecycle' }) : records;
};

const closeReasonOf = (row: BybitClosedRow) => CLOSE_REASON[String(row.execType ?? '')] ?? 'user';

const foldRun = (
  run: Array<Record<string, any>>,
  deps: BybitPositionAdapterDeps,
  leg: PositionSide | 'both',
): PositionRecord | null => {
  const first = run[0];
  const symbol = String(first.symbol ?? '');
  if (!symbol) return null;

  // `side` is the closing side, so it inverts to give the position's direction.
  const side = first.side === 'Sell' ? PositionSide.Long : PositionSide.Short;

  let closedSize = 0;
  let fees = 0;
  let netPnl = 0;
  let exitValue = 0;
  let closedNotional = 0;
  let closedAt = 0;

  for (const row of run) {
    const rowClosed = Math.abs(num(row.closedSize));
    closedSize += rowClosed;
    fees += num(row.openFee) + num(row.closeFee);
    netPnl += num(row.closedPnl);
    exitValue += rowClosed * num(row.avgExitPrice);
    closedNotional += num(row.cumExitValue);
    closedAt = Math.max(closedAt, num(row.updatedTime) || num(row.createdTime));
  }

  if (!(closedSize > 0)) return null;

  // Fills-derived, because bybit reports neither on this axis. Absent context degrades to
  // the previous behaviour rather than inventing a number.
  const context = deps.resolveContext?.({ symbol, positionSide: leg, closedAt });
  const funding = context?.funding ?? 0;
  const fundingAttributed = context?.fundingAttributed ?? false;

  return {
    key: `${deps.account}|${symbol}|${leg}|${first.orderId ?? closedAt}|${closedAt}`,
    account: deps.account,
    symbol,
    settleCurrency: deps.resolveSettleCurrency(symbol),
    side,
    positionSide: leg,
    state: 'closed',
    // Every bybit row reports `opened == closed`, so this can only come from the fills
    // axis. Still absent when fills were unavailable or the position predates the window —
    // claiming the first visible fill would understate every boundary hold time.
    openedAt: context?.openedAt,
    closedAt: closedAt || undefined,
    closedSize,
    // Bybit's closed-PnL rows carry no peak size, and inferring one from the partials
    // would be a guess — so `maxSize` stays absent rather than wrong.
    maxSize: undefined,
    leverage: num(first.leverage) || undefined,
    closedNotional: closedNotional || undefined,
    venueId: first.orderId ? String(first.orderId) : undefined,
    avgEntryPrice: num(first.avgEntryPrice),
    avgExitPrice: exitValue / closedSize,
    // `closedPnl = realized - fees + funding` on this venue, so BOTH terms are removed to
    // reach canonical gross. Measured 2026-08-13: the funding half corrects a `funding:
    // false` that had been assumed, and over 30 days of BTCUSDT the un-subtracted total
    // missed the ledger by -0.05958766 against a window funding of -0.05958766, equal to
    // every digit. No fixture caught it because every fixture had funding 0 — the term was
    // unexercised on both sides at once.
    //
    // `funding` comes from the fills axis via `resolveContext`, never from this row, which
    // carries no funding field. Without that context it stays 0 and this figure remains
    // net-of-funding — which `--canonical` FAILs on rather than absorbing.
    realizedPnl: netPnl + fees - funding,
    fees,
    funding,
    // True only when the interval was fully visible AND the symbol was not hedged; funding
    // arrives per SYMBOL, so with both legs open no venue-reported split exists.
    fundingAttributed,
    closeReason: closeReasonOf(first),
    provenance: 'reported',
    // Closed-PnL joined to ORDERS for the leg — never fills. The distinction is
    // load-bearing: consumers treat a fills fold as path-dependent and unverifiable,
    // while this stays venue-reported and error-local.
    sourceAxis: 'closed-positions+orders',
    closeCount: run.length,
  };
};
