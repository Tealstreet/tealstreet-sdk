import type { HistoryCompleteness } from '../historyCompleteness';
import type { Execution, HistoricalOrder, IncomeRecord, PositionSide } from '../types';
import type { BybitReconstruction } from './bybit.lifecycles';

import { bybitExecutionEvidence, reconstructBybitLifecycles } from './bybit.lifecycles';

const DAY = 24 * 60 * 60_000;
/** Lookback reads are aligned to these spans, one Bybit query window each, so windows can share them. */
export const BYBIT_EVIDENCE_SPAN_MS = 7 * DAY;
/** Bybit serves two years of history; the margin keeps a slow read inside it. */
export const BYBIT_HISTORY_MS = 729 * DAY;
/** The executions, log and closed-PnL reads of one close can disagree this long after it. */
export const BYBIT_SETTLE_MS = 60 * 60_000;

export type BybitClosedRow = Record<string, unknown>;

export type BybitEvidence = {
  readonly rows: readonly BybitClosedRow[];
  readonly orders: readonly HistoricalOrder[];
  readonly fills: readonly Execution[];
  readonly income: readonly IncomeRecord[];
  readonly legs: ReadonlyMap<string, PositionSide | 'both'>;
  /** Symbols whose search for a missing order was cut short, so a retry may still find it. */
  readonly unsettledLegs: ReadonlySet<string>;
  /** `retry`: a passing failure. `unavailable`: no retry can read this range's executions. */
  readonly gap?: { readonly retry: HistoryCompleteness } | 'unavailable';
};

export type BybitEvidenceRead = (range: { symbol: string; from: number; to: number }) => Promise<BybitEvidence>;

export const bybitRowTime = (row: BybitClosedRow): number => Number(row.updatedTime) || Number(row.createdTime) || 0;

const reconstruct = (evidence: BybitEvidence): BybitReconstruction =>
  reconstructBybitLifecycles(
    evidence.fills,
    (orderId) => evidence.legs.get(orderId),
    bybitExecutionEvidence(evidence.income),
  );

const merge = (older: BybitEvidence, newer: BybitEvidence): BybitEvidence => ({
  rows: [...older.rows, ...newer.rows],
  orders: [...older.orders, ...newer.orders],
  fills: [...older.fills, ...newer.fills],
  income: [...older.income, ...newer.income],
  legs: new Map([...older.legs, ...newer.legs]),
  unsettledLegs: new Set([...older.unsettledLegs, ...newer.unsettledLegs]),
});

/** Symbols where a close in the window belongs to a position, or an order, that began before `start`. */
const symbolsBegunEarlier = (
  evidence: BybitEvidence,
  { unopened, executed }: BybitReconstruction,
  from: number,
  start: number,
): Set<string> => {
  const inWindow = evidence.rows.filter((row) => bybitRowTime(row) >= from);
  const closing = new Set(inWindow.map((row) => String(row.orderId ?? '')));
  const symbols = new Set(
    unopened
      .filter(({ closedAt, closingOrderIds }) => closedAt >= from || closingOrderIds.some((id) => closing.has(id)))
      .map(({ symbol }) => symbol),
  );
  const created = new Map(evidence.orders.map((order) => [String(order.id), order.createdTime ?? 0]));
  for (const row of inWindow) {
    const id = String(row.orderId ?? '');
    // A resting order that closed one position earlier and another now reports one row for both.
    // One the reads have not listed was created before them.
    if ((created.get(id) ?? 0) < start && executed.get(id)?.lt(String(row.closedSize))) symbols.add(String(row.symbol));
  }
  return symbols;
};

/**
 * Read further back only while a close in the window has no opening, one span at a time, until
 * the evidence shows the position flat, Bybit refuses, or its two years end.
 */
export const proveBybitLifecycles = async (
  window: BybitEvidence,
  { from, now, read }: { from: number; now: number; read: BybitEvidenceRead },
): Promise<{ evidence: BybitEvidence; reconstruction: BybitReconstruction }> => {
  const floor = now - BYBIT_HISTORY_MS;
  let evidence = window;
  let reconstruction = reconstruct(evidence);
  let start = from;
  let symbols = symbolsBegunEarlier(evidence, reconstruction, from, start);
  while (symbols.size > 0 && start > floor) {
    const earlier = Math.max(floor, (Math.ceil(start / BYBIT_EVIDENCE_SPAN_MS) - 1) * BYBIT_EVIDENCE_SPAN_MS);
    for (const symbol of [...symbols]) {
      const span = await read({ symbol, from: earlier, to: start - 1 });
      if (typeof span.gap === 'object') return { evidence: { ...evidence, gap: span.gap }, reconstruction };
      if (span.gap) symbols.delete(symbol);
      else evidence = merge(span, evidence);
    }
    start = earlier;
    reconstruction = reconstruct(evidence);
    const still = symbolsBegunEarlier(evidence, reconstruction, from, start);
    // Never re-admit a symbol whose earlier span was skipped: its evidence has a hole.
    symbols = new Set([...symbols].filter((symbol) => still.has(symbol)));
  }
  return { evidence, reconstruction };
};
