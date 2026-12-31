import { answerRows } from './answerRows';

/**
 * What an order sized in coins or dollars went out as (TEAL-1400), in the unit it was entered in: coins (`base`), or
 * dollars (`quote`) on an inverse market. `entered` is absent for a whole position; `index` is the order's place in the
 * command. An order the engine refused or left out is not listed, nor is one sized by `amount`.
 */
export type SentSize = {
  readonly index: number;
  readonly symbol: string;
  readonly unit: 'base' | 'quote';
  readonly entered?: number;
  readonly sent: number;
};

const isSentSize = (value: unknown): value is SentSize => {
  if (typeof value !== 'object' || value === null) return false;
  const { index, symbol, unit, entered, sent } = value as Record<string, unknown>;
  return (
    Number.isInteger(index) &&
    typeof symbol === 'string' &&
    (unit === 'base' || unit === 'quote') &&
    (entered === undefined || Number.isFinite(entered)) &&
    Number.isFinite(sent)
  );
};

const rows = answerRows('sentSizes', isSentSize);

/** The rows of an error's own `sentSizes` field. */
export const sentSizesOfError = (error: unknown): SentSize[] => {
  const sizes: unknown = typeof error === 'object' && error !== null ? Reflect.get(error, 'sentSizes') : undefined;
  return Array.isArray(sizes) ? sizes.filter(isSentSize) : [];
};

/**
 * What the sized orders of this placement's or amend's answer went out as, or of the error it failed with; empty from an
 * engine that takes no `size`. A size on an error only says what was sent. What became of the order is in its `elements`,
 * and unknown when it has none, as after a timeout.
 */
export const sentSizesOf = (answer: unknown): readonly SentSize[] => {
  const own = rows.of(answer);
  return own.length > 0 ? own : sentSizesOfError(answer);
};

/** Puts them back on an answer that crossed a worker or a server. */
export const withSentSizes = rows.put;
