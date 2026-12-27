import type { IncomeRecord } from '../types';
import type { BybitClosedRow } from './bybit.evidence';
import type { BybitLifecycle } from './bybit.lifecycles';
import type { BybitLifecycleContext } from './bybit.position-adapter';
import type { PositionInterval } from './position-intervals';

import BigNumber from 'bignumber.js';

import { parseBybitDecimal } from './bybit.lifecycles';

/**
 * The cash flow of a USDC settlement: eight hours of profit, booked beside the funding of the same row.
 * Matched by id, because engines before the income mapper's fix call it funding.
 */
const SETTLEMENT_PROFIT = /(^|-)SETTLEMENT-\d+:flow$/;
const isSettledProfit = (row: IncomeRecord) => SETTLEMENT_PROFIT.test(row.tranId ?? '');

/** When each symbol's profit was settled. Bybit's closed-PnL rows restart there and leave that profit out. */
export const bybitSettledProfitTimes = (income: readonly IncomeRecord[]) => {
  const times = new Map<string, number[]>();
  for (const row of income)
    if (isSettledProfit(row)) times.set(row.symbol, [...(times.get(row.symbol) ?? []), row.timestamp]);
  return (symbol: string): readonly number[] => times.get(symbol) ?? [];
};

/** Index once: native flow/fee projections can repeat one execution's evidence. */
export const bybitFinancialContext = (
  income: readonly IncomeRecord[],
  resolveSettleCurrency: (symbol: string) => string,
  lifecycles: readonly BybitLifecycle[],
) => {
  const cashFlow = new Map<string, BigNumber>();
  const conflicts = new Set<string>();
  const settledBySymbol = new Map<string, { row: IncomeRecord; isProfit: boolean }[]>();
  const intervals = new Map<string, PositionInterval[]>();
  for (const { interval } of lifecycles)
    intervals.set(interval.symbol, [...(intervals.get(interval.symbol) ?? []), interval]);
  /** The symbol ledger names no position: only a one-way position alone at that moment owns the row. */
  const ownsAlone = ({ symbol, positionSide }: PositionInterval, at: number) =>
    positionSide === 'both' &&
    (intervals.get(symbol) ?? []).filter((each) => each.openedAt <= at && at <= (each.closedAt ?? Infinity)).length <=
      1;
  const key = (id: string, symbol: string, asset: string) => JSON.stringify([id, symbol, asset]);
  for (const row of income) {
    const isProfit = isSettledProfit(row);
    if (isProfit || row.category === 'funding') {
      const list = settledBySymbol.get(row.symbol) ?? [];
      list.push({ row, isProfit });
      settledBySymbol.set(row.symbol, list);
    }
    if (!row.tradeId || !('tradeCashFlow' in row)) continue;
    const id = key(row.tradeId, row.symbol, row.asset);
    if (conflicts.has(id)) continue;
    const amount = parseBybitDecimal(row.tradeCashFlow);
    const previous = cashFlow.get(id);
    if (!amount.isFinite() || (previous !== undefined && !previous.eq(amount))) {
      cashFlow.delete(id);
      conflicts.add(id);
    } else cashFlow.set(id, amount);
  }

  return (lifecycle: BybitLifecycle, rows?: readonly BybitClosedRow[]): BybitLifecycleContext | undefined => {
    const interval = lifecycle.interval;
    if (
      !interval.complete ||
      interval.closedAt === undefined ||
      lifecycle.closingExecutionIds.length === 0 ||
      rows?.length === 0
    )
      return undefined;
    const asset = resolveSettleCurrency(interval.symbol);
    /** What the closes themselves booked: everything since the last settlement. */
    let closingProfit = new BigNumber(0);
    for (const id of lifecycle.closingExecutionIds) {
      const value = cashFlow.get(key(id, interval.symbol, asset));
      // Missing is unknown. An explicitly reported zero is kept in the map.
      if (value === undefined) return undefined;
      closingProfit = closingProfit.plus(value);
    }
    let funding = new BigNumber(0);
    let fundingAttributed = true;
    let settledProfit = new BigNumber(0);
    let restarted = false;
    let realizedPnlIncomplete: true | undefined;
    for (const { row, isProfit } of settledBySymbol.get(interval.symbol) ?? []) {
      if (!Number.isFinite(row.timestamp)) return undefined;
      if (row.timestamp < interval.openedAt || row.timestamp > interval.closedAt) continue;
      const amount = parseBybitDecimal(row.income);
      if (!amount.isFinite() || row.asset !== asset) return undefined;
      const owned = ownsAlone(interval, row.timestamp);
      if (isProfit) {
        restarted = true;
        if (owned) settledProfit = settledProfit.plus(amount);
        else realizedPnlIncomplete = true;
      } else if (owned) funding = funding.plus(amount);
      else fundingAttributed = false;
    }
    let net = new BigNumber(0);
    let rowFees = new BigNumber(0);
    for (const row of rows ?? []) {
      const pnl = parseBybitDecimal(row.closedPnl);
      const openFee = parseBybitDecimal(row.openFee);
      const closeFee = parseBybitDecimal(row.closeFee);
      if (!pnl.isFinite() || !openFee.isFinite() || !closeFee.isFinite()) return undefined;
      net = net.plus(pnl);
      rowFees = rowFees.plus(openFee).plus(closeFee);
    }
    // Independent native cash flow excludes fees and funding. Bound rounding
    // reconciliation at 1e-8 per input term; publish the native gross value.
    // Unattributed leg funding stays inside native net, so that leg cannot reconcile.
    const tolerance = new BigNumber('0.00000001').times((rows?.length ?? 0) + lifecycle.closingExecutionIds.length + 1);
    const agrees = (rowProfit: BigNumber) => rowProfit.minus(closingProfit).abs().lte(tolerance);
    const rowGross = net.plus(rowFees);
    // Whether a restarted row still contains earlier funding is not known, so either may agree.
    if (rows && fundingAttributed && !agrees(rowGross.minus(funding)) && !(restarted && agrees(rowGross)))
      return undefined;
    if (restarted && interval.feeCurrencies.some((currency) => currency && currency !== asset)) return undefined;
    const result: BybitLifecycleContext = {
      openedAt: interval.openedAt,
      realizedPnl: closingProfit.plus(settledProfit).toNumber(),
      // A restarted row's price is the settlement's, and its fees may start there too; the fills have both.
      fees: rows && !restarted ? rowFees.toNumber() : interval.fees,
      ...(restarted ? { avgEntryPrice: interval.avgEntryPrice } : {}),
      ...(realizedPnlIncomplete ? { realizedPnlIncomplete } : {}),
      funding: funding.toNumber(),
      fundingAttributed,
    };
    if (![result.realizedPnl, result.fees, result.funding].every(Number.isFinite)) return undefined;
    return result;
  };
};
