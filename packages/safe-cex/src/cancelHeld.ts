/** What the engine ends every held cancel with (`CANCEL_HELD` in `sdk-rs/engine/src/error.rs`). */
export const CANCEL_HELD = 'cancelling now would leave the filled part without a stop';

export interface CancelOrdersOptions {
  /** Cancel even where the filled part is left without a stop. Only ever a trader's own choice. */
  withoutStop?: boolean;
}

/**
 * Whether an order was kept because its filled part could not get a stop of its own (TEAL-1267).
 * Offer "Cancel anyway" on it: the same cancel with `withoutStop`.
 */
export const isCancelHeld = (error: unknown): boolean => {
  const message = (error as { message?: unknown } | null | undefined)?.message;
  return typeof message === 'string' && message.includes(CANCEL_HELD);
};
