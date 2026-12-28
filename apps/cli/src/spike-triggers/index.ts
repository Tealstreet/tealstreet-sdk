// Spike rules in this process (TEAL-1316): one `SpikeEngineHost` per account with rules, beside Auto SL and on its
// gateway socket. REPL only, as Auto SL's maintainer is. Every decision is the Rust engine's; this file only connects
// it to the CLI's settings, orders, terminal and audit log.

import type { CLIPlatformAdapter, PreprocessStore } from '@tealstreet/cli-core';
import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { SpikeStanding } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';
import type { SpikeAnswer } from '@tealstreet/script-api-core/src/order/spikeTriggers/execute';
import type { GatewaySocket } from '../auto-stop/gateway';
import type { MaintainedAccount } from '../auto-stop/maintainer';

import { createHash, randomUUID } from 'node:crypto';

import { OrderStatus } from '@tealstreet/safe-cex/src/types';
import { chaserOrderManagerInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { hasSpikeRulesFor, runSpikeAccount } from '@tealstreet/script-api-core/src/order/spikeTriggers/accountRunner';
import { spikeAccountView } from '@tealstreet/script-api-core/src/order/spikeTriggers/accountView';
import { createSpikeExecutor } from '@tealstreet/script-api-core/src/order/spikeTriggers/execute';
import {
  SPIKE_EVENT_WEIGHT,
  spikeLeftOpenText,
  spikeMessageText,
} from '@tealstreet/script-api-core/src/order/spikeTriggers/messages';
import { trackPriceAge } from '@tealstreet/script-api-core/src/order/spikeTriggers/priceAge';
import { isReadableSpikeRule } from '@tealstreet/script-api-core/src/order/spikeTriggers/rules';
import { englishText } from '@tealstreet/script-api-core/src/order/spikeTriggers/text';
import { createWasmSpikeEngine } from '@tealstreet/script-api-core/src/order/spikeTriggers/wasmEngine';
import { recordSpikeEvent, runWithAuditRunId } from '../audit-log';
import { autoStopActive } from '../auto-stop';
import { autoStopLeaseKey, createAutoStopLeases } from '../auto-stop/lease';
import { BRAND } from '../brand';
import {
  enforcedRiskSettingsCurrent,
  onEnforcedRiskSettingsChanged,
  readSpikeSettings,
  refreshEnforcedRiskSettings,
} from '../enforced-risk-settings';
import { describeCause } from '../error-cause';
import { claimSpikeFiring, readSpikeFirings } from './claims';
import { loadSpikeEngineHost } from './core';
import { createSpikeElection } from './election';
import { createSpikeLeftBehind } from './left-behind';
import { createCliSpikeOrders } from './orders';

/** How often connected accounts are matched with the rules, besides on every settings read. */
const SYNC_MS = 2_000;
/** An armed rule on settings that are not current asks for a read this often at most. */
const SETTINGS_ASK_MS = 2_000;
/** What a stopping CLI waits for its limits' cancels and its chases' ends. */
const STOP_WAIT_MS = 5_000;
const STOP_LOOK_MS = 100;

export interface SpikeSessionOptions {
  readonly accounts: () => MaintainedAccount[];
  readonly out: Pick<CLIPlatformAdapter, 'printInfo' | 'printSuccess' | 'printWarning'>;
  readonly limits: PreprocessStore;
}

interface RunningAccount {
  readonly name: string;
  readonly exchange: MaintainedAccount['exchange'];
  readonly standing: () => SpikeStanding;
  readonly stop: () => void;
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const rulesNow = () => readSpikeSettings()?.spikeTriggers?.rules ?? [];
const settingsCurrent = () => enforcedRiskSettingsCurrent() && readSpikeSettings()?.spikeTriggers !== undefined;
/** Everything one firing sends and says carries one audit run id. */
const auditRunOf = (firingId: string) => createHash('sha256').update(firingId).digest('hex').slice(0, 8);

/** Orders being ended by a host that is stopping. */
const ending = new Set<Promise<unknown>>();
const track = (work: Promise<unknown>) => {
  const done = work.catch(() => undefined).finally(() => ending.delete(done));
  ending.add(done);
};

let running = new Map<string, RunningAccount>();

const runAccount = (
  { name, exchange }: MaintainedAccount,
  accountKey: string,
  leases: ReturnType<typeof createAutoStopLeases>,
  { out, limits }: SpikeSessionOptions,
): RunningAccount => {
  const full = exchange as unknown as Exchange;
  const { store } = full;
  const simulating = () => {
    try {
      return limits.getSimulation();
    } catch {
      return true;
    }
  };
  const election = createSpikeElection({ account: name, accountKey, leases, simulating, settingsCurrent });
  let standing: SpikeStanding = 'pending';
  let askedAt = 0;
  const locks = () => readSpikeSettings()?.positionLocks ?? [];
  const prices = trackPriceAge(store);
  const shortestWindow = (symbol: string) =>
    Math.min(
      ...rulesNow()
        .filter(isReadableSpikeRule)
        .filter((rule) => rule.armed && rule.accountKey === accountKey && rule.symbol === symbol)
        .map((rule) => rule.trigger.windowMs),
    );
  const orders = createCliSpikeOrders({
    account: name,
    exchange,
    limits,
    simulating,
    fatFingerCeiling: () => readSpikeSettings()?.fatFingerCeiling ?? 0,
    autoStopActive: (symbol, side) => autoStopActive(exchange, name, symbol, side),
    priceStalled: (symbol) => prices.stalled(symbol, shortestWindow(symbol)),
    isLocked: (symbol, side) =>
      locks().some((lock) => lock.account === name && lock.symbol === symbol && lock.side === side),
    notice: (text) => out.printWarning(`[${name}] ${text}`),
  });
  const stopChase = (job: string): boolean => {
    const before = new Set(chaserOrderManagerInstance.instances);
    if (!orders.stopChase(job)) return false;
    const mine = [...before].find((instance) => instance.options.clientId === job);
    track(
      (async () => {
        while (mine && chaserOrderManagerInstance.instances.includes(mine)) await sleep(STOP_LOOK_MS);
      })(),
    );
    return true;
  };
  const createExecutor = (answer: SpikeAnswer) => {
    const executor = createSpikeExecutor(full, { ...orders, stopChase }, answer);
    return {
      ...executor,
      send: (step: Parameters<typeof executor.send>[0]) =>
        runWithAuditRunId(auditRunOf(step.firingId), () => executor.send(step)),
      cancel: (step: Parameters<typeof executor.cancel>[0]) => {
        const cancelled = runWithAuditRunId(auditRunOf(step.firingId), () => executor.cancel(step));
        track(cancelled);
        return cancelled;
      },
    };
  };

  const stopRules = runSpikeAccount({
    exchange: full,
    subscribeSettings: onEnforcedRiskSettingsChanged,
    // Hyperliquid's last price is a traded one only while its trades stream
    streamTrades: (symbol) => full.listenOHLCV({ symbol, interval: '1m' }, () => undefined),
    reportFailure: (error) => {
      const armed = rulesNow().some(
        (rule) => hasSpikeRulesFor([rule], name, accountKey) && (rule as { armed?: unknown }).armed === true,
      );
      if (armed) out.printWarning(`[${name}] Spike rules are not running (${describeCause(error)}). Trying again.`);
    },
    start: async () => {
      const EngineHost = await loadSpikeEngineHost();
      const hostId = `cli-${randomUUID()}`;
      const leftBehind = createSpikeLeftBehind(accountKey, hostId);
      return {
        engine: createWasmSpikeEngine(new EngineHost(JSON.stringify({ host: hostId, account: name, accountKey }))),
        deps: {
          accountKey,
          createExecutor,
          election: {
            ...election,
            read: () => {
              const now = election.read();
              standing = now.standing;
              return now;
            },
          },
          readSettings: () => ({
            rules: rulesNow(),
            current: settingsCurrent(),
            revision: readSpikeSettings()?.revision ?? null,
          }),
          positionsCurrent: () => store.loaded.positions && store.loaded.positionsStale !== true,
          requestSettingsRead: () => {
            if (performance.now() - askedAt < SETTINGS_ASK_MS) return;
            askedAt = performance.now();
            void refreshEnforcedRiskSettings();
          },
          readView: (symbols, ruleLabels) =>
            spikeAccountView({
              account: name,
              exchange: full,
              symbols,
              ruleLabels,
              locks: locks(),
              // the side an order opens is asked again as it is sent (`orders.ts`)
              autoStopActive: (symbol) =>
                autoStopActive(exchange, name, symbol, 'long') || autoStopActive(exchange, name, symbol, 'short'),
            }),
          claim: claimSpikeFiring,
          readFirings: readSpikeFirings,
          onFirings: () => undefined,
          // each step is printed and audited as it happens
          noteOutcome: () => undefined,
          onEvent: ({ kind, feed, firingId, message }) => {
            if (!feed) return;
            const { severity } = SPIKE_EVENT_WEIGHT[kind];
            const text = spikeMessageText(message);
            const print = { info: out.printInfo, success: out.printSuccess, warning: out.printWarning }[severity];
            print.call(out, `[${name}] ${text}`);
            const record = () => recordSpikeEvent(name, text, { ok: severity !== 'warning' });
            if (firingId) runWithAuditRunId(auditRunOf(firingId), record);
            else record();
          },
          saveUnfinished: leftBehind.save,
          reportLeftBehind: (firings) => {
            if (!store.loaded.orders) return false;
            const { messages, open } = leftBehind.take(firings, (id) =>
              store.orders.some((order) => order.id === id && order.status === OrderStatus.Open),
            );
            const told = [
              ...messages.map((message) => spikeMessageText(message)),
              ...open.map((order) => spikeLeftOpenText(spikeMessageText(order), BRAND.displayName, englishText)),
            ];
            for (const text of told) {
              out.printWarning(`[${name}] ${text}`);
              recordSpikeEvent(name, text, { ok: false });
            }
            return true;
          },
        },
      };
    },
  });
  const stop = () => {
    stopRules();
    prices.stop();
  };
  return { name, exchange, standing: () => standing, stop };
};

/** Runs the rules of every connected account that has any, until the returned stop. */
export const startSpikeTriggers = (opts: SpikeSessionOptions, gateway: GatewaySocket, deviceId: string) => {
  const leases = createAutoStopLeases({ gateway, deviceId: () => deviceId });
  const mine = (running = new Map<string, RunningAccount>());
  let timer: ReturnType<typeof setTimeout> | undefined;
  const sync = () => {
    const rules = rulesNow();
    const wanted = new Map<string, MaintainedAccount>();
    for (const account of opts.accounts()) {
      const key = autoStopLeaseKey(account.accountConfig);
      // two labels of one venue account run once, under the first
      if (key && !wanted.has(key) && hasSpikeRulesFor(rules, account.name, key)) wanted.set(key, account);
    }
    for (const [key, account] of mine) {
      const next = wanted.get(key);
      if (next?.name === account.name && next.exchange === account.exchange) continue;
      mine.delete(key);
      account.stop();
    }
    for (const [key, account] of wanted) if (!mine.has(key)) mine.set(key, runAccount(account, key, leases, opts));
  };
  const tick = () => {
    sync();
    timer = setTimeout(tick, SYNC_MS);
    timer.unref?.();
  };
  const offSettings = onEnforcedRiskSettingsChanged(sync);
  tick();
  return () => {
    clearTimeout(timer);
    offSettings();
    for (const account of mine.values()) account.stop();
    mine.clear();
    leases.leaveAll();
    leases.dispose();
  };
};

/** Before the process ends its connections: the rules' own limits are cancelled and chases stopped by then. */
export const spikeOrdersEnded = async (): Promise<void> => {
  const deadline = Date.now() + STOP_WAIT_MS;
  while (ending.size > 0 && Date.now() < deadline) await Promise.race([Promise.all(ending), sleep(STOP_LOOK_MS)]);
};

/** The accounts whose rules this process runs, and whether it or another device leads them. */
export const spikeStandings = (): ReadonlyMap<string, SpikeStanding> =>
  new Map([...running.values()].map(({ name, standing }) => [name, standing()]));
