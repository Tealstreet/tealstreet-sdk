// The CLI gate's TypeScript as it shipped before TEAL-751 moved it into the crate, kept here only as the
// parity oracle for `cliFamilies.ts`; nothing else imports it. Change it only with `src/cli_gate.rs`,
// for a deliberate change of the CLI's rule.

import type { ExchangeLike } from '../../../../../packages/cli-core/src/types';
import type {
  EnforcedRiskModeSettings,
  EnforcedRiskPlannedStops,
} from '@tealstreet/script-api-core/src/order/enforcedRiskSettings';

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

/**
 * The standalone CLI registers this; the web worker and `exchange-mcp` never do, so the gate stays inert there (the
 * web host refuses a governed account's CLI line before it reaches cli-core).
 */
export interface CliEnforcedRiskHost {
  readSettings(): CliEnforcedRiskSettingsRead;
  /** The saved account name the exchange runs (overrides and planned stops are keyed by it). */
  accountOf(exchange: ExchangeLike): string | undefined;
  /** A sized-down order is never silent: the host prints this before the send. */
  report(message: string): void;
}

let host: CliEnforcedRiskHost | undefined;

export const setCliEnforcedRiskHost = (next: CliEnforcedRiskHost | undefined): void => {
  host = next;
};

export const cliEnforcedRiskHost = (): CliEnforcedRiskHost | undefined => host;
