import type { Market, Order, OrderSide, OrderType, Position } from '@tealstreet/safe-cex/src/types';
import type { OpeningOrderSizing } from '@tealstreet/script-api-core/src/api/CoreApi.types';
import type { ClassifyExposure } from '@tealstreet/script-api-core/src/adapter/HostBindings';

/**
 * The one binding between the CLI host and the enforced-risk crate (`safe-cex-enforced-risk`, TEAL-751). Every
 * decision, sizing message, reservation step and settings default is the crate's, reached through the combined
 * wasm engine's `enforcedRiskCall(op, input)`. cli-core is shared with the web worker, so it never imports the
 * wasm package: the standalone CLI registers the call (`setEnforcedRiskPolicy`). Op shapes live only here.
 */

/** `enforcedRiskCall`: JSON in, `{"ok": output}` or `{"error": message}` out. Undefined: the engine is not loaded. */
export type EnforcedRiskCall = (op: string, input: string) => string | undefined;

let policyCall: EnforcedRiskCall | undefined;

export const setEnforcedRiskPolicy = (call: EnforcedRiskCall | undefined): void => {
  policyCall = call;
};

export const enforcedRiskPolicyRegistered = (): boolean => policyCall !== undefined;

/** The crate could not answer: no policy registered, an engine without the op, or an input it cannot decode. */
export class EnforcedRiskPolicyError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'EnforcedRiskPolicyError';
  }
}

/** Non-finite numbers travel as `{"$f": "NaN" | "Infinity" | "-Infinity"}` both ways (the parity oracle's encoding). */
export const encodeWire = (value: unknown): string =>
  JSON.stringify(value, (_key, v: unknown) => (typeof v === 'number' && !Number.isFinite(v) ? { $f: String(v) } : v));

export const decodeWire = <T = unknown>(text: string): T =>
  JSON.parse(text, (_key, v: unknown) =>
    v !== null && typeof v === 'object' && Object.keys(v).length === 1 && '$f' in v
      ? Number((v as { $f: string }).$f)
      : v,
  ) as T;

export const callEnforcedRisk = <T>(op: string, input: unknown): T => {
  if (!policyCall) throw new EnforcedRiskPolicyError('the enforced risk engine is not loaded');
  const answer = policyCall(op, encodeWire(input));
  if (answer === undefined) throw new EnforcedRiskPolicyError(`the enforced risk engine has no answer for ${op}`);
  const decoded = decodeWire<{ ok?: T; error?: unknown }>(answer);
  if (decoded !== null && typeof decoded === 'object' && 'ok' in decoded) return decoded.ok as T;
  const error = (decoded as { error?: unknown } | null)?.error;
  throw new EnforcedRiskPolicyError(typeof error === 'string' ? error : `the enforced risk engine refused ${op}`);
};

// ── Crate shapes (serde camelCase of the crate's types) ────────────────────────────────────────────────────

/** The stored `trade.enforcedRiskMode` with defaults applied (crate `ModeSettings`); the host reads only these. */
export interface EnforcedRiskModeSettings {
  readonly enabled: boolean;
  readonly autoStopLoss?: true;
}

/** Account name -> symbol -> the planned stop price per side while flat. */
export type EnforcedRiskPlannedStops = Readonly<
  Record<string, Readonly<Record<string, { readonly long?: number; readonly short?: number }>>>
>;

export type ReservationLeg = 'net' | 'long' | 'short';
export type ReservationLegPositions = Partial<Record<ReservationLeg, number | null>>;

/** The fields of a held send the host reads; the crate owns the rest of the row. */
export interface EnforcedRiskReservation {
  readonly sendId: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly venueOrderIds: readonly string[];
  readonly clientIds: readonly string[];
  readonly readAfter?: number;
  readonly pendingAmends?: readonly unknown[];
  readonly [field: string]: unknown;
}

/** One account's ledger (crate `Reservations`), passed back to the crate unchanged. */
export interface EnforcedRiskReservations {
  readonly sends: readonly EnforcedRiskReservation[];
  readonly journals: readonly {
    readonly account?: string;
    readonly symbol?: string;
    readonly baseline?: number | null;
  }[];
}

export const EMPTY_RESERVATIONS: EnforcedRiskReservations = { sends: [], journals: [] };

/** What the TS store shows for one trade; the crate builds its `TradeRead` from it. */
export interface CliTradeSpec {
  readonly exchangeName: string;
  readonly market: Market;
  /** The smallest order the venue takes, in order units (`cliSmallestOrder`); only a gate decision reads it. */
  readonly minimumAmount?: number;
  /** `market.limits.amount.max`; 0 when unpublished. */
  readonly maximumAmount: number;
  readonly reduceOnlyMarket: boolean;
  readonly balanceInQuote: boolean;
  /** The margin-currency slice plus its unrealized PnL; NaN while no balance is loaded. */
  readonly adjustedBalance: number;
  readonly positions: readonly Position[];
  readonly positionsLoaded: boolean;
  /** The list is known to hold every open position: only then is a missing one proof of none. */
  readonly positionsComplete: boolean;
  /** A stream gap may have outdated the list: its sizes prove nothing, zero or not (TEAL-1180). */
  readonly positionsStale: boolean;
  /** The account reports hedge mode: read where a flat trade lists no row and the ledger holds nothing. */
  readonly accountHedged: boolean;
  /** The symbol's rows in store order, attached legs not folded. */
  readonly orders: readonly Order[];
  readonly nativeRemaining: Readonly<Record<string, number>>;
  readonly referencePrice?: number;
  readonly lotStep?: number;
  readonly bid?: number;
  readonly ask?: number;
  readonly last?: number;
}

/** Crate `RunningChase`. */
export interface CliRunningChase {
  readonly id: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly reduceOnly: boolean;
  readonly twapId?: string;
  readonly isStopped: boolean;
  readonly remainingSize: number;
}

/** Crate `RunningTwap`. */
export interface CliRunningTwap {
  readonly id: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly reduceOnly: boolean;
  readonly completed: boolean;
  readonly ordersSizes: readonly number[];
  readonly inFlight?: number;
}

export type CliSettingsWire =
  | {
      readonly status: 'known';
      readonly settings: EnforcedRiskModeSettings;
      readonly plannedStops: EnforcedRiskPlannedStops;
    }
  | { readonly status: 'off' };

export interface SentBrackets {
  readonly long?: number;
  readonly short?: number;
}

/** What every gate op reads (`engine.d.mts`). `ledger` null: the account has no ledger yet. */
export interface CliGateBase {
  readonly settings: CliSettingsWire;
  readonly account?: string;
  readonly freshPositionsRead: boolean;
  readonly trade: CliTradeSpec;
  readonly chases: readonly CliRunningChase[];
  readonly twaps: readonly CliRunningTwap[];
  readonly ledger: EnforcedRiskReservations | null;
  /** Sends in `ledger` kept counted through a lost connection: an answer they cause names them. */
  readonly held?: readonly string[];
  readonly sentBrackets: SentBrackets;
  readonly at: number;
}

export interface CliGateOrder {
  readonly symbol: string;
  readonly side: OrderSide;
  readonly type: OrderType;
  readonly amount: number;
  readonly price?: number;
  readonly triggerPrice?: number;
  readonly stopLoss?: number;
  readonly reduceOnly?: boolean;
  readonly close?: boolean;
  /** An IOC/FOK limit cannot rest, so the side's Full stop may cover it (`cannotRest`). */
  readonly timeInForce?: string;
  /** Its closing part was already sent: all of it is priced as an opening (web's gate `opening`). */
  readonly opening?: true;
}

/** Auto SL's own stop an admitted opening carries: its answer records the entry and this leg as Auto SL's. */
export interface CliAutoStopLeg {
  readonly trigger: number;
  /** An entry that cannot rest, whose leg no pass sees before the fill. */
  readonly restless: boolean;
}

/** The exact `cliAdmitOrder` input; the Auto SL host hands it to `AutoStopMaintainer.admitOrder` unchanged. */
export interface CliAdmitInput extends CliGateBase {
  readonly order: CliGateOrder;
  /** The id the crate reserves the send under, when it reserves one. */
  readonly sendId: string;
}

export type CliAdmitOutcome =
  | { readonly kind: 'ungoverned' }
  | { readonly kind: 'refused'; readonly message: string; readonly ledger?: EnforcedRiskReservations }
  | {
      readonly kind: 'admitted';
      readonly amount: number;
      readonly reduceOnly?: true;
      readonly stopLoss?: number;
      readonly ledger: EnforcedRiskReservations;
      readonly reserved: boolean;
      /** The trade's whole bracket record after the send: the host stores it as is. */
      readonly sentBrackets: SentBrackets;
      /** `reason` is the line the host prints before the send. */
      readonly sizing?: OpeningOrderSizing;
      /** Only from the Auto SL maintainer's admission: where the side's stop goes for this order. */
      readonly autoStopPrice?: number;
      /** Only from the Auto SL maintainer's admission: the order carries Auto SL's own stop. */
      readonly autoStopLeg?: CliAutoStopLeg;
    };

export const cliAdmitOrder = (input: CliAdmitInput): CliAdmitOutcome => callEnforcedRisk('cliAdmitOrder', input);

/**
 * The crate's split of a placement into what it closes and what it opens, for the script adapter's dispatch
 * (`HostBindings.classifyExposure`): the close the CLI sends first is the crate's, as its gate's admission is.
 */
export const cliClassifyExposure: ClassifyExposure = (candidate, positions, market, options = {}) =>
  callEnforcedRisk('classifyExposure', { candidate, book: { positions, ctx: { market } }, options });

export interface CliAlgoStartInput {
  readonly symbol: string;
  readonly side: OrderSide;
  /** The whole algo's size, native. */
  readonly nativeSize: number;
  readonly reduceOnly: boolean;
  readonly kind: 'chase' | 'TWAP';
}

export type CliAlgoStartOutcome =
  | { readonly kind: 'ungoverned' }
  | { readonly kind: 'refused'; readonly message: string; readonly ledger?: EnforcedRiskReservations }
  | {
      readonly kind: 'start';
      readonly nativeSize: number;
      readonly report?: string;
      readonly ledger: EnforcedRiskReservations;
      /** A TWAP's start reservation was taken under `sendId`. */
      readonly reserved: boolean;
    };

export const cliAlgoStart = (
  input: CliGateBase & { readonly input: CliAlgoStartInput; readonly sendId: string },
): CliAlgoStartOutcome => callEnforcedRisk('cliAlgoStart', input);

export type CliGovernedOutcome =
  | { readonly kind: 'ungoverned' }
  | { readonly kind: 'governed'; readonly account: string }
  | { readonly kind: 'refused'; readonly message: string };

/** Whether a fill's trade is governed, and for which account (`governedPolicy`). */
export const cliGovernedAccount = (input: CliGateBase): CliGovernedOutcome =>
  callEnforcedRisk('cliGovernedAccount', input);

/** The ledger calls the host makes, shaped as the TS functions they replace (the parity `Op` union). */
export type ReservationOp =
  | {
      readonly op: 'acknowledgeSend';
      readonly id: string;
      readonly ack: { readonly venueOrderIds?: readonly string[]; readonly readAfter: number };
    }
  | { readonly op: 'releaseNotSent'; readonly id: string }
  | {
      readonly op: 'recordFill';
      readonly event: {
        readonly account: string;
        readonly symbol: string;
        readonly leg: ReservationLeg;
        readonly side: OrderSide;
        readonly nativeSize: number;
        readonly price: number;
        readonly orderId?: string;
        readonly heardAt: number;
      };
      readonly positionBefore: number | null;
    }
  | {
      readonly op: 'absorbFills';
      readonly account: string;
      readonly symbol: string;
      readonly positions: ReservationLegPositions;
    }
  | {
      readonly op: 'applyVenueRead';
      readonly account: string;
      readonly symbol: string;
      readonly read: {
        readonly issuedAt: number;
        readonly orders: readonly Order[];
        readonly positions: ReservationLegPositions;
      };
    }
  /** The positions list went out of date: no move from before it to after it proves a fill. */
  | { readonly op: 'positionsGap'; readonly account: string }
  /** Reserves the opening rows of `before` that `trade` no longer lists; `held` are the sends earlier calls added. */
  | {
      readonly op: 'holdUnlisted';
      readonly account: string;
      readonly trade: CliTradeSpec;
      readonly before: CliTradeSpec;
      readonly held: readonly string[];
      readonly at: number;
    }
  /** The list is current again, asked for after `asOf`: each leg it shows is settled by itself. */
  | {
      readonly op: 'currentList';
      readonly account: string;
      readonly symbol: string;
      readonly asOf: number;
      readonly positions: ReservationLegPositions;
      readonly held: readonly string[];
      /** There was no gap: `positions` come from a read asked for after `asOf`. */
      readonly read?: true;
    };

/** The ledger refused the step and is unchanged (crate `ReservationError`). */
export class EnforcedRiskReservationError extends Error {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = 'EnforcedRiskReservationError';
  }
}

export const reservationOp = (state: EnforcedRiskReservations | null, op: ReservationOp): EnforcedRiskReservations => {
  const out = callEnforcedRisk<{ state: EnforcedRiskReservations } | { error: { code: string; message: string } }>(
    'reservationOp',
    { state, op },
  );
  if ('error' in out) throw new EnforcedRiskReservationError(out.error.code, out.error.message);
  return out.state;
};

/** The store's native size per leg for one symbol; null where a row's size cannot be read. */
export const legPositions = (
  positions: readonly Position[],
  symbol: string,
  market: Market,
): { legs: Record<ReservationLeg, number | null> } => callEnforcedRisk('legPositions', { positions, symbol, market });

/**
 * Whether the symbol trades in hedge mode: the crate's one rule for the leg an order is held on (its gate reads the
 * same) and the leg its fill is booked on. They must agree, or the order counts again beside itself (TEAL-1266).
 */
export const isHedgedTrade = (input: {
  readonly positions: readonly Position[];
  readonly symbol: string;
  readonly ledger: EnforcedRiskReservations | null;
  readonly accountHedged: boolean;
}): boolean => callEnforcedRisk('isHedgedTrade', input);

/** A row that may still fill as an opening on `side`: attached legs belong to their entry. */
export const isWorkingOpeningRow = (order: Order, side: OrderSide, orders: readonly Order[]): boolean =>
  callEnforcedRisk('isWorkingOpeningRow', { order, side, orders });

/** A raw stored `trade.enforcedRiskMode` value as the settings every host reads. */
export const withEnforcedRiskDefaults = (raw: unknown): EnforcedRiskModeSettings =>
  callEnforcedRisk('withEnforcedRiskDefaults', raw ?? null);
