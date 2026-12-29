import type { SpikeAction, SpikeMessage } from './engine';

import { joinSpikeMessages } from './messages';

/** Why a rule's full close left the side's stops open. */
export type SpikeStopsLeft = {
  /**
   * `refused` and `unconfirmed` are about the cancel, on a side proven flat; the others kept the stops on purpose.
   * `sideUnknown`: that side's own went, and what is left may be the other hedge position's.
   */
  readonly cause: 'refused' | 'unconfirmed' | 'unproven' | 'open' | 'sideUnknown';
  /** The venue's own words for a refused cancel. */
  readonly reason?: string;
  /** One of them is not reduce-only, so on a flat side it opens a position when it triggers. */
  readonly mayOpen: boolean;
  /** Beside a cancel that failed, others stayed because they may be the other hedge position's. */
  readonly keptUnknown?: true;
};

const KEY = {
  refused: 'trade.spike-trigger-stops-cancel-refused',
  unconfirmed: 'trade.spike-trigger-stops-cancel-unconfirmed',
  unproven: 'trade.spike-trigger-stops-kept-unproven',
  open: 'trade.spike-trigger-stops-kept-open',
  sideUnknown: 'trade.spike-trigger-stops-side-unknown',
} as const;

const SAYS = {
  refused: (reason: string) =>
    `the position is closed, but its stops couldn’t be cancelled${reason && ` (${reason})`}. Cancel them yourself.`,
  unconfirmed: () =>
    'the position is closed, but we couldn’t confirm that its stops were cancelled. Check your open orders.',
  unproven: () =>
    'we couldn’t confirm that the position closed, so its stops were kept. Check your position and open orders.',
  open: () => 'the position is still open, so its stops were kept. Check your position and open orders.',
  sideUnknown: () =>
    'the position is closed. Some stop orders were kept, because we couldn’t tell which position they belong to. Check your open orders.',
} as const;

const MAY_OPEN: SpikeMessage = {
  key: 'trade.spike-trigger-stops-may-open',
  params: {},
  text: 'At least one of them is not reduce-only, so it can open a new position if it triggers.',
};

export const spikeStopsLeftMessage = (
  close: Pick<SpikeAction & { readonly kind: 'close' }, 'symbol' | 'positionSide'>,
  { cause, reason = '', mayOpen, keptUnknown }: SpikeStopsLeft,
): SpikeMessage => {
  const { symbol, positionSide: side } = close;
  const left: SpikeMessage = {
    key: KEY[cause],
    params: { symbol, side, ...(cause === 'refused' ? { reason: { parenthesized: reason } } : {}) },
    text: `Spike rule: ${symbol} ${side}: ${SAYS[cause](reason)}`,
  };
  // "cancel them yourself" is about its own stops, so the ones it must not be read for are named beside it
  const kept = keptUnknown ? [spikeStopsLeftMessage(close, { cause: 'sideUnknown', mayOpen: false })] : [];
  return joinSpikeMessages([left, ...kept, ...(mayOpen ? [MAY_OPEN] : [])]);
};
