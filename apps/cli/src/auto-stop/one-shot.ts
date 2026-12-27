// Auto SL for a one-shot command (TEAL-751): no maintainer runs, so nothing here moves, places or cancels a stop. An
// opening still carries Auto SL's own stop, priced by the crate from the side's stored frozen max loss, and goes only
// where the whole position fits that max loss with its stops as they are. Every decision is the crate's.

import type { ExchangeLike } from '@tealstreet/cli-core';
import type { CliAutoStopAdmitRequest, CliAutoStopEntryAnswer } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import type { CliAlgoStartInput, CliAlgoStartOutcome } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import type { AutoStopCore, AutoStopCoreSettings, AutoStopSide } from './core';
import type { AutoStopSettingsRead } from './maintainer';

export interface OneShotAutoStopEnv {
  /** The crate's maintainer class behind its boundary; undefined while no engine with one is loaded. */
  readonly createCore: (settings: AutoStopCoreSettings) => AutoStopCore | undefined;
  readonly readSettings: () => AutoStopSettingsRead | null;
  readonly settingsCurrent: () => boolean;
  /** Why the settings are not current, as a clause. */
  readonly settingsProblem: () => string;
  readonly refreshSettings: () => Promise<void>;
  readonly persistOwned: (record: unknown) => Promise<void>;
  readonly now?: () => number;
}

export interface OneShotAutoStop {
  active(exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): boolean;
  admit<R>(request: CliAutoStopAdmitRequest<R>): Promise<R>;
  noteOwnEntry(exchange: ExchangeLike, account: string, answer: CliAutoStopEntryAnswer): void;
  algoStart(input: { readonly input: CliAlgoStartInput }): CliAlgoStartOutcome;
  /** Before the process exits: resolves with what the trader must be told when a stop's record was not saved. */
  flush(): Promise<string | undefined>;
}

const PERSIST_ATTEMPTS = 2;

const messageOf = (error: unknown): string => (error instanceof Error ? error.message : String(error));

export const createOneShotAutoStop = (env: OneShotAutoStopEnv): OneShotAutoStop => {
  const now = env.now ?? Date.now;
  let core: AutoStopCore | undefined;
  let saving: Promise<void> = Promise.resolve();
  let unsaved: string | undefined;

  /** The crate's state on the settings as read now, the stored frozen max loss included. */
  const coreOn = (read: AutoStopSettingsRead): AutoStopCore | undefined => {
    const settings = { mode: read.settings, owned: read.owned, frozen: read.frozen ?? null, excluded: read.excluded };
    if (core) core.setSettings(settings);
    else core = env.createCore(settings);
    return core;
  };

  const persist = async (record: unknown): Promise<void> => {
    for (let attempt = 1; ; attempt++) {
      try {
        return await env.persistOwned(record);
      } catch (error) {
        if (attempt < PERSIST_ATTEMPTS) continue;
        unsaved = `Auto SL could not save that the stop on this order is its own (${messageOf(error)}). Your other devices may treat it as yours and not move it.`;
        return;
      }
    }
  };

  return {
    active: (exchange, account, symbol, side) => {
      let read: AutoStopSettingsRead | null;
      try {
        read = env.readSettings();
      } catch {
        // unreadable without the engine: the gate's own read refuses with that cause
        return false;
      }
      if (!read || read.settings.enabled !== true || read.settings.autoStopLoss !== true) return false;
      const market = exchange.store?.markets?.find((m) => m.symbol === symbol);
      if (!market) return false;
      // with no core the send refuses with the cause, rather than going out on another path's price
      return coreOn(read)?.active({ account, market, exchangeName: exchange.name, side }) ?? true;
    },
    admit: async ({ inputOf, apply }) => {
      if (!env.settingsCurrent()) await env.refreshSettings();
      if (!env.settingsCurrent())
        return apply({
          kind: 'refused',
          message: `Not sent. Auto SL could not read the max loss saved for this position: ${env.settingsProblem()}. Try again in a moment.`,
        });
      const read = env.readSettings();
      const held = read ? coreOn(read) : undefined;
      if (!held)
        return apply({
          kind: 'refused',
          message: 'Not sent. Auto SL is on, but its engine is not loaded in this CLI, so the stop cannot be priced.',
        });
      // admitted and reserved in one synchronous step, as the REPL's
      return apply(held.admitOrder({ ...inputOf(), at: now(), stopsStay: true }));
    },
    noteOwnEntry: (exchange, account, answer) => {
      if (!core?.noteOwnEntry) return;
      core.noteOwnEntry({ account, exchangeName: exchange.name, ...answer, now: now() });
      const record = core.takeOwnedRecord();
      if (record !== undefined) saving = saving.then(() => persist(record));
    },
    algoStart: ({ input }) => ({
      kind: 'refused',
      message: `Not started. Auto SL has to move the stop as this ${input.kind} fills, and only the interactive CLI does that. Start it there.`,
    }),
    flush: async () => {
      await saving;
      const problem = unsaved;
      unsaved = undefined;
      return problem;
    },
  };
};
