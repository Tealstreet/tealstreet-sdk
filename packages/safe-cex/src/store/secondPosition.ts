import type { MarginType, PositionSide } from '../types';

/** An open position behind a listed one: same market and side, the other margin mode. */
export type SecondPosition = {
  readonly symbol: string;
  readonly side: PositionSide;
  readonly marginType: MarginType;
  /** In the coin, like `Position.contracts`. */
  readonly contracts: number;
};

/** The position behind `listed`, if there is one. */
export const secondPositionOf = (
  seconds: readonly SecondPosition[] | undefined,
  listed: { readonly symbol: string; readonly side: PositionSide },
): SecondPosition | undefined => seconds?.find(({ symbol, side }) => symbol === listed.symbol && side === listed.side);
