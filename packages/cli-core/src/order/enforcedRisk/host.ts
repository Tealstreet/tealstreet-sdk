import type { ExchangeLike } from '../../types';
import type {
  CliAdmitInput,
  CliAdmitOutcome,
  CliGateOrder,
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
  | { readonly status: 'off' };

/** An opening on an Auto SL account, admitted at send time. */
export interface CliAutoStopAdmitRequest {
  readonly exchange: ExchangeLike;
  readonly account: string;
  readonly symbol: string;
  /** The position side the opening grows. */
  readonly side: 'long' | 'short';
  readonly order: CliGateOrder;
  /**
   * The exact `cliAdmitOrder` input, read when called: call it inside the queued step once the tighten has finished
   * (the tighten itself takes `order` and `buildInput().trade` at that moment), right before admitting.
   */
  readonly buildInput: () => CliAdmitInput;
}

/**
 * The REPL's Auto SL maintainer (TEAL-751). Where it is active for an opening's side, the opening is decided as web
 * decides it: tighten the side's stop first, then admit (`AutoStopMaintainer.admitOrder`), both at send time.
 */
export interface CliAutoStopHost {
  /** Auto SL is active for `side` (the position side the opening grows) on this trade. */
  active(exchange: ExchangeLike, account: string, symbol: string, side: 'long' | 'short'): boolean;
  /** Tighten, then admit (`buildInput()` straight into `admitOrder`). Rejecting withholds the opening NotSent. */
  tightenThenAdmit(request: CliAutoStopAdmitRequest): Promise<CliAdmitOutcome>;
}

/**
 * The standalone CLI registers this; the web worker and `exchange-mcp` never do, so the gate stays inert there (the
 * web host refuses a governed account's CLI line before it reaches cli-core). The policy itself is the crate's,
 * registered separately (`setEnforcedRiskPolicy`).
 */
export interface CliEnforcedRiskHost {
  /** May throw (the CLI computes defaults through the crate): an opening then refuses NotSent. */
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
