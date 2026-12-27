import type { IncomeRecord } from '../types';
import type { BybitClosedRow } from './bybit.evidence';
import type { BybitLifecycle } from './bybit.lifecycles';
import type { BybitLifecycleContext } from './bybit.position-adapter';

import BigNumber from 'bignumber.js';

import { parseBybitDecimal } from './bybit.lifecycles';

/**
 * The cash flow of a USDC settlement: eight hours of profit, booked beside the funding of the same row.
 * Matched by id, because engines before the income mapper's fix call it funding.
 */
const SETTLEMENT_PROFIT = /(^|-)SETTLEMENT-\d+:flow$/;

/** Index once: native flow/fee projections can repeat one execution's evidence. */
export const bybitFinancialContext = (
  income: readonly IncomeRecord[],
  resolveSettleCurrency: (symbol: string) => string,
) => {
  const cashFlow = new Map<string, BigNumber>();
  const conflicts = new Set<string>();
  const settledBySymbol = new Map<string, { row: IncomeRecord; isProfit: boolean }[]>();
  const key = (id: string, symbol: string, asset: string) => JSON.stringify([id, symbol, asset]);
  for (const row of income) {
    const isProfit = SETTLEMENT_PROFIT.test(row.tranId ?? '');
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
    let gross = new BigNumber(0);
    for (const id of lifecycle.closingExecutionIds) {
      const value = cashFlow.get(key(id, interval.symbol, asset));
      // Missing is unknown. An explicitly reported zero is kept in the map.
      if (value === undefined) return undefined;
      gross = gross.plus(value);
    }
    let funding = new BigNumber(0);
    let fundingAttributed = true;
    for (const { row, isProfit } of settledBySymbol.get(interval.symbol) ?? []) {
      if (!Number.isFinite(row.timestamp)) return undefined;
      if (row.timestamp < interval.openedAt || row.timestamp > interval.closedAt) continue;
      const amount = parseBybitDecimal(row.income);
      if (!amount.isFinite() || row.asset !== asset) return undefined;
      // The symbol ledger cannot prove a hedge-leg allocation. Do not invent one.
      if (interval.positionSide !== 'both') {
        // Gross without its settled profit would be wrong, not merely incomplete like funding.
        if (isProfit) return undefined;
        fundingAttributed = false;
        continue;
      }
      if (isProfit) gross = gross.plus(amount);
      else funding = funding.plus(amount);
    }
    let net = new BigNumber(0);
    let fees = new BigNumber(rows ? 0 : interval.fees);
    for (const row of rows ?? []) {
      const pnl = parseBybitDecimal(row.closedPnl);
      const openFee = parseBybitDecimal(row.openFee);
      const closeFee = parseBybitDecimal(row.closeFee);
      if (!pnl.isFinite() || !openFee.isFinite() || !closeFee.isFinite()) return undefined;
      net = net.plus(pnl);
      fees = fees.plus(openFee).plus(closeFee);
    }
    // Independent native cash flow excludes fees and funding. Bound rounding
    // reconciliation at 1e-8 per input term; publish the native gross value.
    // Unattributed leg funding stays inside native net, so that leg cannot reconcile.
    const tolerance = new BigNumber('0.00000001').times((rows?.length ?? 0) + lifecycle.closingExecutionIds.length + 1);
    if (rows && fundingAttributed && net.plus(fees).minus(funding).minus(gross).abs().gt(tolerance)) return undefined;
    const result: BybitLifecycleContext = {
      openedAt: interval.openedAt,
      realizedPnl: gross.toNumber(),
      fees: fees.toNumber(),
      funding: funding.toNumber(),
      fundingAttributed,
    };
    if (![result.realizedPnl, result.fees, result.funding].every(Number.isFinite)) return undefined;
    return result;
  };
};
