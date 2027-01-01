/** What the engine ends every held cancel with (`CANCEL_HELD` in `sdk-rs/engine/src/error.rs`). */
export const CANCEL_HELD = 'cancelling now would leave the filled part without a stop';

/** In the text of a cancel kept back because the exchange would end a linked order too (`CANCEL_LINKED`, same file). */
export const CANCEL_LINKED = 'and cancelling one cancels';

export interface CancelOrdersOptions {
  /**
   * Cancel even where the filled part is left without a stop, or where a linked order ends too. Only ever a trader's
   * own choice.
   */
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

/**
 * Whether an order was kept because the exchange linked it to another and would cancel both (TEAL-1561).
 * Offer "Cancel anyway" on it too; the engine then warns which other order ended.
 */
export const isCancelLinked = (error: unknown): boolean => {
  const message = (error as { message?: unknown } | null | undefined)?.message;
  return typeof message === 'string' && message.includes(CANCEL_LINKED);
};
