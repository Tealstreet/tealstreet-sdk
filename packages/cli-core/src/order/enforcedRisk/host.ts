import type { ExchangeLike } from '../../types';
import type {
  CliAdmitInput,
  CliAdmitOutcome,
  CliAlgoStartInput,
  CliAlgoStartOutcome,
  CliGateBase,
  EnforcedRiskModeSettings,
  EnforcedRiskPlannedStops,
} from './policy';

/**
 * What the host knows about the trader's synced `trade.enforcedRiskMode` setting (TEAL-471).
 *
 * - `known`: the signed-in user's setting, as last read from the server (the host keeps the last good read when
 *   a later one fails, so an outage or an expired login never switches an enabled mode off).
 * - `off`: nothing to enforce: not signed in, or never read for this user.
 */
export type CliEnforcedRiskSettingsRead =
  | {
      readonly status: 'known';
      readonly settings: EnforcedRiskModeSettings;
      readonly plannedStops: EnforcedRiskPlannedStops;
    }
  | { readonly status: 'off' }
  /**
   * A newer revision was pushed (or a resync) and no read has caught up with a stored read that has the mode on, or
   * with none at all. Openings wait for the read; closes and fills still use the stored one. A stored read with the
   * mode off is `known`: it is never held up. `cause`: why no read has landed, when the host knows.
   */
  | {
      readonly status: 'updating';
      readonly settings: EnforcedRiskModeSettings;
      readonly plannedStops: EnforcedRiskPlannedStops;
      readonly cause?: string;
    };

/** An opening on an Auto SL account, admitted at send time: the exact `cliAdmitOrder` input. */
export interface CliAutoStopAdmitRequest<R> {
  readonly exchange: ExchangeLike;
  readonly account: string;
  /** The admission's input, read from the store at each call: the maintainer reads it again after its tighten. */
  readonly inputOf: () => CliAdmitInput;
  /** Holds the crate's answer. Called synchronously with the admission, so no other opening slips between them. */
  readonly apply: (outcome: CliAdmitOutcome) => R;
}

/** An Auto SL opening's send answered (web's settle): what `AutoStopMaintainer.noteOwnEntry` records. */
export interface CliAutoStopEntryAnswer {
  readonly symbol: string;
  readonly side: 'long' | 'short';
  readonly trigger: number;
  readonly restless: boolean;
  /** The answer's venue ids, and a journal's placed entry legs. */
  readonly entryIds: readonly string[];
  /** False only for a definitive notSent/rejected. */
  readonly mayBePlaced: boolean;
}

/** The trader's Full stop takes the side's slot: refused, or the ids that were Auto SL's, to hand back on a refusal. */
export type CliTraderFullStopHandoff = { readonly refused: string } | { readonly taken: readonly string[] };

/**
 * Auto SL in this process (TEAL-751). Where it is active for an opening's side, the opening is decided at send time by
 * `AutoStopMaintainer.admitOrder`: in the REPL after the side's stop was tightened, as web does; in a one-shot
 * command, which moves no stop, only where the order also fits with the stops as they are (`stopsStay`).
 */
export interface CliAutoStopHost {
  /**
   * Auto SL is active for `side` (the position side the opening grows) on this trade. Also true while it is on but
   * still starting: the send then waits for it.
   */
  active(exchange: ExchangeLike, account: string, symbol: string, side: 'long' | 'short'): boolean;
  /**
   * Tighten (where this process maintains), then admit. It waits for settings still being read, so the gate sends it
   * openings whose settings are `updating`. Rejecting withholds the opening NotSent.
   */
  tightenThenAdmit<R>(request: CliAutoStopAdmitRequest<R>): Promise<R>;
  /** Record an answered opening's entries and stop leg as Auto SL's, and send that record to the server. */
  noteOwnEntry?(exchange: ExchangeLike, account: string, answer: CliAutoStopEntryAnswer): void;
  /**
   * Before the trader's size-less stop goes out: the side's Full slot is theirs from now on (persisted). So are the
   * stops `edited` names, on every venue.
   */
  takeFullSlot?(
    exchange: ExchangeLike,
    account: string,
    symbol: string,
    side: 'long' | 'short',
    edited?: readonly string[],
  ): CliTraderFullStopHandoff;
  /** `takeFullSlot`'s refusal, asked without taking the slot: before the stop it replaces is cancelled. */
  fullSlotRefusal?(exchange: ExchangeLike, account: string, symbol: string, side: 'long' | 'short'): string | undefined;
  /** The trader's Full stop was definitively refused: what `takeFullSlot` took is Auto SL's again (persisted). */
  restoreFullSlot?(exchange: ExchangeLike, account: string, ids: readonly string[]): void;
  /**
   * An opening chase or TWAP on a side Auto SL runs (`AutoStopMaintainer.algoStart`): priced at the side's frozen max
   * loss, refused while the account is being taken over or the settings are not current, and in a one-shot command,
   * where nothing moves the stop as it fills. Without it such a start refuses.
   */
  algoStart?(
    exchange: ExchangeLike,
    account: string,
    input: CliGateBase & { readonly input: CliAlgoStartInput; readonly sendId: string },
  ): CliAlgoStartOutcome;
}

/**
 * The standalone CLI registers this; the web worker and `exchange-mcp` never do, so the gate stays inert there (the
 * web host refuses a governed account's CLI line before it reaches cli-core). The policy itself is the crate's,
 * registered separately (`setEnforcedRiskPolicy`).
 */
export interface CliEnforcedRiskHost {
  readSettings(): CliEnforcedRiskSettingsRead;
  /** The saved account name the exchange runs (overrides and planned stops are keyed by it). */
  accountOf(exchange: ExchangeLike): string | undefined;
  /** A sized-down order is never silent: the host prints this before the send. */
  report(message: string): void;
  /** The standalone CLI's, REPL and one-shot alike; without it every opening is admitted by `cliAdmitOrder`. */
  readonly autoStop?: CliAutoStopHost;
}

let host: CliEnforcedRiskHost | undefined;

export const setCliEnforcedRiskHost = (next: CliEnforcedRiskHost | undefined): void => {
  host = next;
};

export const cliEnforcedRiskHost = (): CliEnforcedRiskHost | undefined => host;
