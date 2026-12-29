import type { Market, OrderSide, Position } from '@tealstreet/safe-cex/src/types';
import type { SpikeClaimAnswer } from './claimAnswers';
import type { SpikeFirings } from './types';

/** The JSON shapes of `sdk-rs/algos/enforced-risk/src/spike`; the wasm `SpikeEngineHost` export takes and returns them. */
export type SpikeMessageParam = string | number | SpikeMessage | { readonly parenthesized: SpikeMessageParam };
export type SpikeMessage = {
  readonly key: string;
  readonly params: Readonly<Record<string, SpikeMessageParam>>;
  /** The English text, already filled in. */
  readonly text: string;
};

export type PlannedExecution =
  | { readonly style: 'market' }
  | { readonly style: 'chase' }
  | { readonly style: 'limit'; readonly price: number; readonly restMs: number };

/** One order in the venue's native unit, already rounded to its lot. */
export type SpikeAction = {
  readonly symbol: string;
  readonly side: `${OrderSide}`;
  readonly size: number;
  readonly execution: PlannedExecution;
} & ({ readonly kind: 'close'; readonly positionSide: 'long' | 'short' } | { readonly kind: 'reduceOnly' | 'open' });

export type SpikeRecordStep = {
  readonly step: 'record';
  readonly id: string;
  readonly ruleId: string;
  readonly armedAt: number;
  readonly ruleUpdatedAt: number;
  readonly host: string;
  readonly criticalRevision: number;
};
export type SpikeSendStep = {
  readonly step: 'send';
  readonly id: number;
  readonly ruleId: string;
  readonly firingId: string;
  readonly account: string;
  readonly action: SpikeAction;
};
export type SpikeCancelStep = {
  readonly step: 'cancel';
  readonly id: number;
  readonly ruleId: string;
  readonly firingId: string;
  readonly target:
    | {
        readonly kind: 'placement';
        readonly action: number;
        readonly clientOrderIds: string[];
        readonly orderIds: string[];
      }
    | { readonly kind: 'chase'; readonly action: number; readonly job: string };
};
export type SpikeEventKind =
  | 'fired'
  | 'placed'
  | 'sizedDown'
  | 'resting'
  | 'filled'
  | 'partial'
  | 'expired'
  | 'kept'
  | 'unprotected'
  /** Made by the host, never by the engine: a full close whose stops may still be open (`stopsLeft.ts`). */
  | 'stopsLeft'
  | 'chasing'
  | 'chaseEnded'
  | 'refused'
  | 'unknown'
  | 'skipped'
  | 'stopped'
  | 'partlySent'
  | 'done'
  | 'notFired'
  | 'recordFailed'
  | 'ruleRefused'
  | 'pricesStalled';
export type SpikeEventStep = {
  readonly step: 'event';
  readonly kind: SpikeEventKind;
  /** Whether the trader hears it; the engine decides. */
  readonly feed: boolean;
  readonly ruleId?: string;
  readonly firingId?: string;
  readonly message: SpikeMessage;
};
export type SpikeStep = SpikeRecordStep | SpikeSendStep | SpikeCancelStep | SpikeEventStep;

export type SpikeActionResult =
  /** A market order without `filled` is unproven, and the firing stops there. */
  | { readonly kind: 'placed'; readonly orderIds: readonly string[]; readonly sent: number; readonly filled?: number }
  | { readonly kind: 'chaseStarted'; readonly job: string; readonly sent?: number }
  /** `unprotected`: the filled size left without a stop. */
  | { readonly kind: 'ended'; readonly filled: number; readonly reason?: string; readonly unprotected?: number }
  /** Answers a cancel: the limit stays open, since no stop for its filled part was confirmed. */
  | { readonly kind: 'kept'; readonly filled: number; readonly reason?: string }
  /** Definitely not sent. */
  | { readonly kind: 'refused'; readonly reason: string }
  /** May have taken effect. */
  | { readonly kind: 'unknown'; readonly reason?: string };

export type SpikeStanding = 'holder' | 'standby' | 'pending' | 'fallback' | 'off';

export type SpikeAccountView = {
  readonly venue: string;
  readonly markets: readonly Market[];
  readonly positions: readonly Position[];
  readonly locked: readonly { readonly symbol: string; readonly side: 'long' | 'short' }[];
  readonly hedged: boolean;
  readonly autoStopLabels: readonly string[];
};

/** A filled close's stops, and what to say of them where nothing newer is known. */
export type SpikeStopsHeld = {
  readonly orderIds: readonly string[];
  readonly message: SpikeMessage;
  /** What a later host needs to say it from what it sees itself, once it can prove the position closed. */
  readonly close?: {
    readonly symbol: string;
    readonly positionSide: 'long' | 'short';
    /** Of `orderIds`: those that may be the other hedge position's, and those that open a position when they trigger. */
    readonly unknownIds: readonly string[];
    readonly openingIds: readonly string[];
  };
};

/** A running firing as a page closing now would leave it. */
export type SpikeUnfinished = {
  readonly firingId: string;
  /** False while its claim is out: it fired only if the server has the firing. */
  readonly claimed: boolean;
  /** Its steps as sent, not confirmed and not sent; null when all went or the trader was already told. */
  readonly message: SpikeMessage | null;
  readonly resting: readonly { readonly orderIds: readonly string[]; readonly order: SpikeMessage }[];
  /** Added by the host: a filled close's stops while it waits to cancel them, told only if one is still open. */
  readonly stops?: SpikeStopsHeld;
};

/** `now` is a monotonic clock in ms. Every call also meets the deadlines already due. */
export interface SpikeEngine {
  configure: (rules: readonly unknown[], firings: SpikeFirings, view: SpikeAccountView, now: number) => SpikeStep[];
  setSettingsCurrent: (current: boolean, revision: number, view: SpikeAccountView, now: number) => SpikeStep[];
  setStanding: (standing: SpikeStanding, takeover: boolean, now: number) => SpikeStep[];
  /** `last` null: a row arrived without a new trade price. */
  observe: (symbol: string, last: number | null, view: SpikeAccountView, now: number) => SpikeStep[];
  resetSymbol: (symbol: string, now: number) => SpikeStep[];
  recordResult: (firingId: string, answer: SpikeClaimAnswer, view: SpikeAccountView, now: number) => SpikeStep[];
  resolve: (id: number, result: SpikeActionResult, view: SpikeAccountView, now: number) => SpikeStep[];
  onAccount: (view: SpikeAccountView, now: number) => SpikeStep[];
  tick: (view: SpikeAccountView, now: number) => SpikeStep[];
  nextWake: () => number | undefined;
  /** Symbols of the armed, unspent rules: what the host keeps receiving prices for. */
  watchedSymbols: () => string[];
  unfinished: () => readonly SpikeUnfinished[];
  free: () => void;
}
