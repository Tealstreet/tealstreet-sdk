import type { ExchangeLike } from '../../types';
import type { CliAdmitInput, CliAdmitOutcome, EnforcedRiskModeSettings, EnforcedRiskPlannedStops } from './policy';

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
   * A newer revision was pushed (or a resync) and no read has caught up: the stored read may be out of date. Openings
   * wait for the read; closes and fills still use the stored one.
   */
  | {
      readonly status: 'updating';
      readonly settings: EnforcedRiskModeSettings;
      readonly plannedStops: EnforcedRiskPlannedStops;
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

/**
 * The REPL's Auto SL maintainer (TEAL-751). Where it is active for an opening's side, the opening is decided as web
 * decides it: tighten the side's stop first, then admit (`AutoStopMaintainer.admitOrder`), both at send time.
 */
export interface CliAutoStopHost {
  /** Auto SL is active for `side` (the position side the opening grows) on this trade. */
  active(exchange: ExchangeLike, account: string, symbol: string, side: 'long' | 'short'): boolean;
  /** Tighten, then admit. Rejecting withholds the opening NotSent. */
  tightenThenAdmit<R>(request: CliAutoStopAdmitRequest<R>): Promise<R>;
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
  /** Only the REPL has one; without it every opening is admitted synchronously by `cliAdmitOrder`. */
  readonly autoStop?: CliAutoStopHost;
}

let host: CliEnforcedRiskHost | undefined;

export const setCliEnforcedRiskHost = (next: CliEnforcedRiskHost | undefined): void => {
  host = next;
};

export const cliEnforcedRiskHost = (): CliEnforcedRiskHost | undefined => host;
