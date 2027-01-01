/** The order IDs of an answer: a placement's own array, or the one inside a worker's or a client-ID answer. */
const idsOf = (answer: unknown): unknown[] | undefined => {
  if (Array.isArray(answer)) return answer;
  const orderIds = typeof answer === 'object' && answer !== null ? Reflect.get(answer, 'orderIds') : undefined;
  return Array.isArray(orderIds) ? orderIds : undefined;
};

/**
 * Rows that ride an answer's order IDs under `key`, optional and not enumerable: existing callers still get plain IDs.
 * `put` adds them again after a worker or a server, where array properties do not survive.
 */
export const answerRows = <Row>(key: string, isRow: (value: unknown) => value is Row) => ({
  of: (answer: unknown): readonly Row[] => {
    const ids = idsOf(answer);
    const rows: unknown = ids && Reflect.get(ids, key);
    return Array.isArray(rows) ? rows.filter(isRow) : [];
  },
  put: <T>(answer: T, rows: unknown): T => {
    const ids = idsOf(answer);
    const valid = Array.isArray(rows) ? rows.filter(isRow) : [];
    if (ids && valid.length > 0 && Object.isExtensible(ids)) {
      Object.defineProperty(ids, key, { value: valid, writable: true, configurable: true });
    }
    return answer;
  },
});
