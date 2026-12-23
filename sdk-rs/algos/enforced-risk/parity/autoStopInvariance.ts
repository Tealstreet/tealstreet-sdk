import { isDeepStrictEqual } from 'node:util';

/**
 * `EnforcedRiskBook.autoStopLoss` only words messages (TEAL-615). For each case drawn with the flag, the oracle runs
 * it again without: both answers must be equal but for the wording, and under the flag no answer offers `addStopAt` or
 * asks the trader for a stop. Parity then holds Rust to the same.
 */

/** What the flag may change: the text, its translation metadata, and the entry stop an advice offers. */
const WORDING = new Set(['message', 'messageInfo', 'addStopAt', 'autoStopLoss']);
const ASKS_FOR_STOP = /\b(add|place|set|needs?)\b[^.]*\bstop\b/i;

const isObject = (value: unknown): value is Record<string, unknown> => value !== null && typeof value === 'object';

const without = (value: unknown, keys: ReadonlySet<string>): unknown => {
  if (Array.isArray(value)) return value.map((item) => without(item, keys));
  if (!isObject(value)) return value;
  return Object.fromEntries(
    Object.entries(value).flatMap(([key, item]) => (keys.has(key) ? [] : [[key, without(item, keys)]])),
  );
};

const some = (value: unknown, test: (key: string, item: unknown) => boolean): boolean =>
  isObject(value) && Object.entries(value).some(([key, item]) => test(key, item) || some(item, test));

/** A `BookSpec` drawn with the flag; `autoStopLoss` is also the name of an unrelated setting. */
const isAutoStopBook = (value: unknown) => isObject(value) && 'hooks' in value && value.autoStopLoss === true;

/** Whether the case was drawn with the flag, so has a flag-off twin to compare. */
export const drawsAutoStop = (input: unknown) =>
  isAutoStopBook(input) || some(input, (_key, item) => isAutoStopBook(item));

const FLAG: ReadonlySet<string> = new Set(['autoStopLoss']);

/** Why the flag changed more than the wording, or undefined. */
export const autoStopDifference = (
  input: unknown,
  withFlag: unknown,
  run: (input: never) => unknown,
): string | undefined => {
  const off = run(without(input, FLAG) as never);
  if (!isDeepStrictEqual(without(withFlag, WORDING), without(off, WORDING))) return 'changed more than the wording';
  if (some(withFlag, (key, item) => key === 'addStopAt' && item !== undefined)) return 'offers a stop to add';
  if (some(withFlag, (key, item) => key === 'message' && typeof item === 'string' && ASKS_FOR_STOP.test(item)))
    return 'asks the trader for a stop';
  return undefined;
};
