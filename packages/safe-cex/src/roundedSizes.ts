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

/** The order IDs of an answer: a placement's own array, or the one inside a worker's or a client-ID answer. */
const idsOf = (answer: unknown): unknown[] | undefined => {
  if (Array.isArray(answer)) return answer;
  const orderIds = typeof answer === 'object' && answer !== null ? Reflect.get(answer, 'orderIds') : undefined;
  return Array.isArray(orderIds) ? orderIds : undefined;
};

/** The sizes the engine rounded down for this placement's or amend's answer; empty when all went out as entered. */
export const roundedSizesOf = (answer: unknown): readonly RoundedSize[] => {
  const ids = idsOf(answer);
  const sizes: unknown = ids && Reflect.get(ids, 'roundedSizes');
  return Array.isArray(sizes) ? sizes.filter(isRoundedSize) : [];
};

/** Puts the sizes back on an answer that crossed a worker or a server, where array properties do not survive. */
export const withRoundedSizes = <T>(answer: T, sizes: unknown): T => {
  const ids = idsOf(answer);
  const valid = Array.isArray(sizes) ? sizes.filter(isRoundedSize) : [];
  if (ids && valid.length > 0 && Object.isExtensible(ids)) {
    Object.defineProperty(ids, 'roundedSizes', { value: valid, writable: true, configurable: true });
  }
  return answer;
};
