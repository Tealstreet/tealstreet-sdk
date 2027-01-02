import type { MarginType, PositionSide } from '../types';

/** An open position behind a listed one: same ID, the other margin mode, in one-way mode maybe the other side. */
export type SecondPosition = {
  /** The listed position's too. */
  readonly id: string;
  readonly symbol: string;
  readonly side: PositionSide;
  readonly marginType: MarginType;
  /** In the coin, like `Position.contracts`. */
  readonly contracts: number;
};

/** Exchanges that hold a cross and an isolated position of one coin and side apart, under one ID of ours. */
export const holdsSecondPositions = (exchangeName: string): boolean =>
  exchangeName.startsWith('okx') || exchangeName === 'blofin';

/** The position behind `listed`, if there is one. */
export const secondPositionOf = (
  seconds: readonly SecondPosition[] | undefined,
  listed: { readonly id: string },
): SecondPosition | undefined => seconds?.find(({ id }) => id === listed.id);
