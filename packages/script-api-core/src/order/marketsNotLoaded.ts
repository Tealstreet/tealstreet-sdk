/**
 * Why a symbol has no market while the account's list is still empty: it has not loaded, so calling the symbol
 * unknown would be the wrong cause. Undefined once any market is listed, or when the host cannot show its list.
 */
export const marketsNotLoadedMessage = (symbol: string, markets: readonly unknown[] | undefined): string | undefined =>
  markets?.length === 0
    ? `Markets have not loaded yet, so an order on ${symbol} cannot be checked; try again in a moment`
    : undefined;
