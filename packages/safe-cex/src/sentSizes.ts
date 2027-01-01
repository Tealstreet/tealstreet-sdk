import { answerRows } from './answerRows';

/**
 * The size of an order sized in coins or dollars (TEAL-1400), in the unit it was entered in: coins (`base`), or dollars
 * (`quote`) on an inverse market. On an answer, these are the orders that went out. On an error, they are the sizes
 * prepared for sending, and there are none when nothing was sent (`sentSizesOfError`). `entered` is absent for a whole
 * position; `index` is the order's place in the command. An order the engine refused or left out is not listed, nor is
 * one sized by `amount`.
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

/** Whether the error says of every write of its command that it was not sent. */
const sentNothing = (error: object): boolean => {
  const elements: unknown = Reflect.get(error, 'elements');
  return Array.isArray(elements) && elements.length > 0 && elements.every((element) => element?.status === 'notSent');
};

/**
 * The rows of an error's own `sentSizes` field, or none when nothing was sent. After a batch sent in part it keeps every
 * row: the sizes prepared for sending, not proof that each order went out.
 * Never match a row to `elements` by `index`: a row's is the order's place, an element's counts writes, and an order with
 * a stop has several, so a live order could lose its size. No screen may show these sizes after a batch sent in part
 * until every element names its order (TEAL-1400).
 */
export const sentSizesOfError = (error: unknown): SentSize[] => {
  if (typeof error !== 'object' || error === null || sentNothing(error)) return [];
  const sizes: unknown = Reflect.get(error, 'sentSizes');
  return Array.isArray(sizes) ? sizes.filter(isSentSize) : [];
};

/**
 * What the sized orders of this placement's or amend's answer went out as, or of the error it failed with; empty from an
 * engine that takes no `size`. On an error they are the sizes prepared for sending (`sentSizesOfError`). What became of
 * the orders is in its `elements`, and unknown when it has none, as after a timeout.
 */
export const sentSizesOf = (answer: unknown): readonly SentSize[] => {
  const own = rows.of(answer);
  return own.length > 0 ? own : sentSizesOfError(answer);
};

/** Puts them back on an answer that crossed a worker or a server. */
export const withSentSizes = rows.put;
