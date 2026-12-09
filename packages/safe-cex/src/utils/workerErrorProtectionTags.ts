type WorkerErrorSafetyTags = {
  worker_error_unprotected?: true;
  worker_error_restored?: true;
  worker_error_partial?: true;
};

const isUnprotected = (value: object): boolean => 'protection' in value && value.protection === 'unprotected';
const isRestored = (value: object): boolean => 'protection' in value && value.protection === 'restored';

// Same test as the page's `hasPartialEffect`: a batch or plan that landed part of its writes.
const hasPartialEffect = (value: object): boolean => {
  const { partialOrderIds, partialOrderCount, elements } = value as Record<string, unknown>;
  return (
    (Array.isArray(partialOrderIds) && partialOrderIds.length > 0) ||
    (typeof partialOrderCount === 'number' && partialOrderCount > 0) ||
    (Array.isArray(elements) && elements.length > 0)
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
