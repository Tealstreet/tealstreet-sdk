type WorkerErrorSafetyTags = {
  worker_error_unprotected?: true;
  worker_error_restored?: true;
  worker_error_partial?: true;
  worker_error_leverage_no_effect?: true;
};

const isUnprotected = (value: object): boolean => 'protection' in value && value.protection === 'unprotected';
const isRestored = (value: object): boolean => 'protection' in value && value.protection === 'restored';

// An element landed only when it was placed or applied; an Unknown one is carried by `outcome`.
const landed = (element: unknown): boolean => {
  if (element === null || typeof element !== 'object') return false;
  const status = (element as Record<string, unknown>).status;
  return status === 'placed' || status === 'applied';
};

// Some write landed: order IDs, a partial count, or a placed/applied element (TEAL-288). A lone
// lost or refused write is not partial (TEAL-807); the page's `hasPartialEffect` uses the same test.
const hasPartialEffect = (value: object): boolean => {
  const { partialOrderIds, partialOrderCount, elements } = value as Record<string, unknown>;
  return (
    (Array.isArray(partialOrderIds) && partialOrderIds.length > 0) ||
    (typeof partialOrderCount === 'number' && partialOrderCount > 0) ||
    (Array.isArray(elements) && elements.some(landed))
  );
};

const isLeverageRiskLimitRejection = (value: Record<string, unknown>): boolean =>
  value.kind === 'rejected' &&
  value.outcome === 'rejected' &&
  value.venueCode === '110013' &&
  value.protection === undefined &&
  value.partial === undefined &&
  value.partialOrderIds === undefined &&
  value.partialOrderCount === undefined;

const leverageRefusedWithoutEffect = (value: object): boolean => {
  const error = value as Record<string, unknown>;
  if (error.command !== 'setLeverage' || !isLeverageRiskLimitRejection(error)) return false;
  const { elements } = error;
  if (!Array.isArray(elements) || elements.length !== 1) return false;
  const [row] = elements;
  // Bybit records the one REST call as notSent, with the venue's rejection on the row.
  const refusal = row?.error;
  return (
    row?.index === 0 &&
    row.status === 'notSent' &&
    refusal !== null &&
    typeof refusal === 'object' &&
    refusal.elements === undefined &&
    isLeverageRiskLimitRejection(refusal)
  );
};

// Diagnostics must not introduce another failure from a foreign error getter.
const safely = (read: () => boolean): boolean => {
  try {
    return read();
  } catch {
    return false;
  }
};

/** Closed safety facts: native Error properties do not survive worker structured cloning. */
export const workerErrorProtectionTags = (value: unknown): WorkerErrorSafetyTags => {
  if (value === null || typeof value !== 'object') return {};
  return {
    ...(safely(() => isUnprotected(value)) ? { worker_error_unprotected: true } : {}),
    ...(safely(() => isRestored(value)) ? { worker_error_restored: true } : {}),
    ...(safely(() => hasPartialEffect(value)) ? { worker_error_partial: true } : {}),
    ...(safely(() => leverageRefusedWithoutEffect(value)) ? { worker_error_leverage_no_effect: true } : {}),
  };
};
