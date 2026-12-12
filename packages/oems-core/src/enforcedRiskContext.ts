import type { OemsEnforcedRiskBudget, OemsRiskSideBudget } from './context.types';

export class OemsContextError extends Error {
  constructor() {
    super('Invalid enforcedRisk budget in the OEMS context');
    this.name = 'OemsContextError';
  }
}

const record = (value: unknown): Record<string, unknown> => {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) throw new OemsContextError();
  return value as Record<string, unknown>;
};

const nonnegative = (value: unknown): number => {
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) throw new OemsContextError();
  return value;
};

const sideBudget = (value: unknown): OemsRiskSideBudget | null => {
  if (value === null) return null;
  const row = record(value);
  const stopState = row.stopState;
  if (
    stopState !== 'none' &&
    stopState !== 'planned' &&
    stopState !== 'fully' &&
    stopState !== 'sizedLadder' &&
    stopState !== 'partially'
  )
    throw new OemsContextError();
  if (typeof row.overRisked !== 'boolean') throw new OemsContextError();
  return {
    availableSize: row.availableSize === null ? null : nonnegative(row.availableSize),
    maxLoss: nonnegative(row.maxLoss),
    overRisked: row.overRisked,
    stopState,
  };
};

/** Validate only this optional extension; project fields by name so arbitrary input cannot enter the prompt. */
export const parseOemsEnforcedRiskBudget = (value: unknown): OemsEnforcedRiskBudget => {
  const row = record(value);
  const marketPrice = row.marketPrice === null ? null : nonnegative(row.marketPrice);
  if (marketPrice === 0) throw new OemsContextError();
  const long = sideBudget(row.long);
  const short = sideBudget(row.short);
  if (marketPrice === null && (long?.availableSize != null || short?.availableSize != null)) {
    throw new OemsContextError();
  }
  return { marketPrice, long, short };
};
