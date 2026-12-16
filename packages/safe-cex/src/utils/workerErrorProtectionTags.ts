type WorkerErrorSafetyTags = {
  worker_error_unprotected?: true;
  worker_error_restored?: true;
  worker_error_partial?: true;
};

const isUnprotected = (value: object): boolean => 'protection' in value && value.protection === 'unprotected';
const isRestored = (value: object): boolean => 'protection' in value && value.protection === 'restored';

// An element landed only when it was placed or applied; an Unknown one is carried by `outcome`.
const landed = (element: unknown): boolean => {
  if (element === null || typeof element !== 'object') return false;
  const status = (element as Record<string, unknown>).status;
  return status === 'placed' || status === 'applied';
};

// A batch or plan that landed part of its writes (TEAL-288). A lone lost write is Unknown,
// not partial (TEAL-807); the page's `hasPartialEffect` must apply the same element test.
const hasPartialEffect = (value: object): boolean => {
  const { partialOrderIds, partialOrderCount, elements } = value as Record<string, unknown>;
  return (
    (Array.isArray(partialOrderIds) && partialOrderIds.length > 0) ||
    (typeof partialOrderCount === 'number' && partialOrderCount > 0) ||
    (Array.isArray(elements) && elements.some(landed))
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
  };
};
