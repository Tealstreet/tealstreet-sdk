import { answerRows } from './answerRows';

/**
 * An opening order the engine cut to the exchange's step before sending it (TEAL-1400). `entered` and `rounded` are in
 * the unit of an order's `amount`; `index` is the order's place in the command. An order not listed went out as entered.
 */
export type RoundedSize = {
  readonly index: number;
  readonly symbol: string;
  readonly entered: number;
  readonly rounded: number;
};

const isRoundedSize = (value: unknown): value is RoundedSize => {
  if (typeof value !== 'object' || value === null) return false;
  const { index, symbol, entered, rounded } = value as Record<string, unknown>;
  return Number.isInteger(index) && typeof symbol === 'string' && Number.isFinite(entered) && Number.isFinite(rounded);
};

const rows = answerRows('roundedSizes', isRoundedSize);

/** The sizes the engine rounded down for this placement's or amend's answer; empty when all went out as entered. */
export const roundedSizesOf = rows.of;

/** Puts the sizes back on an answer that crossed a worker or a server, where array properties do not survive. */
export const withRoundedSizes = rows.put;
