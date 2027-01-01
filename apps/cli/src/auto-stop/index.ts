// Auto SL in this process. One-shot commands use `one-shot.ts`; the rest is the REPL's session: one news-gateway socket (lease + settings revisions), the lease contenders and the
// driver, built for the signed-in user. Started from `startRepl` only, like the hosted-webhook relay: one-shot
// commands never open the socket and never maintain. A login change tears it down (releasing every lease while the
// old login's socket is still up) and builds it again for the new user.

import type { ExchangeLike } from '@tealstreet/cli-core';
import type { CliAutoStopAdmitRequest, CliAutoStopHost } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import { getProxyTokenFromConfig } from '../auth';
import {
  enforcedRiskSettingsBehindPush,
  confirmEnforcedRiskSettings,
  enforcedRiskSettingsConfirmed,
  enforcedRiskSettingsCurrent,
  enforcedRiskSettingsProblem,
  noteEnforcedRiskRevisionPushed,
  noteEnforcedRiskSettingsLink,
  noteEnforcedRiskSettingsResync,
  onEnforcedRiskSettingsChanged,
  enforcedRiskSettingsReadSeq,
  readEnforcedRiskSnapshot,
  refreshEnforcedRiskSettings,
  requestEnforcedRiskReadAfterNow,
  writeAutoStopExcludedForget,
  writeAutoStopFrozen,
  writeAutoStopOwned,
} from '../enforced-risk-settings';
import { getStorageEpoch, getStorageOwner, isStorageSessionCurrent, onStorageOwnerChange } from '../storage-context';
import { autoStopMaintainerClass, wrapWasmMaintainer, type AutoStopCoreSettings, type AutoStopSide } from './core';
import {
  createGatewaySocket,
  type GatewayFrame,
  type GatewaySocket,
  type GatewayStatus,
  type RelaySocket,
} from './gateway';
import { autoStopDeviceId, createAutoStopLeases, type AutoStopLeases } from './lease';
import { createAutoStopDriver, type AutoStopDriver, type MaintainedAccount } from './maintainer';
import { createOneShotAutoStop } from './one-shot';

export interface AutoStopSessionOptions {
  readonly accounts: () => MaintainedAccount[];
  readonly warn: (text: string) => void;
  readonly info?: (text: string) => void;
  readonly createSocket?: (url: string) => RelaySocket;
  /** The REPL's persisted simulation mode: while it is on, Auto SL stands down and sends nothing to the venue. */
  readonly simulating?: () => boolean;
  /** Runs what shares this session's socket (the spike rules); the answer stops it, before the socket closes. */
  readonly onGateway?: (gateway: GatewaySocket, deviceId: string) => () => void;
}

interface Session {
  readonly gateway: GatewaySocket;
  readonly leases: AutoStopLeases;
  readonly driver: AutoStopDriver;
  readonly dispose: () => void;
}

let session: Session | null = null;
let lastOptions: AutoStopSessionOptions | null = null;

const coreOf = (settings: AutoStopCoreSettings) => {
  const Class = autoStopMaintainerClass();
  return Class && wrapWasmMaintainer(Class, settings);
};

const oneShot = createOneShotAutoStop({
  createCore: coreOf,
  readSettings: readEnforcedRiskSnapshot,
  settingsCurrent: () => enforcedRiskSettingsCurrent(),
  settingsProblem: enforcedRiskSettingsProblem,
  refreshSettings: refreshEnforcedRiskSettings,
  persistOwned: writeAutoStopOwned,
});

/** Before a one-shot run exits: what to tell the trader when a stop's ownership record was not saved. */
export const flushOneShotAutoStop = (): Promise<string | undefined> => oneShot.flush();

const build = (opts: AutoStopSessionOptions): Session => {
  const epoch = getStorageEpoch();
  const deviceId = autoStopDeviceId();
  const gateway = createGatewaySocket({
    url: process.env.TEALSTREET_NEWS_WS_URL,
    createSocket: opts.createSocket,
    getToken: getProxyTokenFromConfig,
  });
  const leases = createAutoStopLeases({ gateway, deviceId: () => deviceId });
  let engine: 'idle' | 'loading' | 'loaded' | { readonly failed: unknown } = 'idle';
  const driver = createAutoStopDriver({
    leases,
    createCore: (settings) => {
      const core = coreOf(settings);
      if (core || engine === 'loaded') return core;
      if (engine === 'loading') return 'loading';
      if (engine !== 'idle') {
        // said once by the driver; the next sync loads it again
        const { failed } = engine;
        engine = 'idle';
        throw failed;
      }
      engine = 'loading';
      // imported only here: loading the module reads the wasm asset, which most commands never need
      void import('../rust-engine')
        .then((rust) => rust.loadBundledRustEngine())
        .then(
          () => (engine = 'loaded'),
          (error: unknown) => (engine = { failed: error }),
        )
        .then(() => driver.sync());
      return 'loading';
    },
    accounts: opts.accounts,
    readSettings: readEnforcedRiskSnapshot,
    settingsCurrent: () => enforcedRiskSettingsCurrent(),
    settingsConfirmed: () => enforcedRiskSettingsConfirmed(),
    confirmSettings: confirmEnforcedRiskSettings,
    settingsBehindPush: enforcedRiskSettingsBehindPush,
    settingsProblem: enforcedRiskSettingsProblem,
    settingsReadSeq: enforcedRiskSettingsReadSeq,
    requestSettingsRead: requestEnforcedRiskReadAfterNow,
    persistFrozen: writeAutoStopFrozen,
    persistOwned: writeAutoStopOwned,
    persistExcludedForget: writeAutoStopExcludedForget,
    simulating: opts.simulating,
    owner: () => getStorageOwner() ?? '',
    lifetime: () => epoch,
    sessionCurrent: () => isStorageSessionCurrent(epoch),
    warn: opts.warn,
    info: opts.info,
  });
  // as web's critical settings link: every (re)subscription, resync or interruption needs a fresh read before a write,
  // and while the link is down a read is current for less (`ENFORCED_RISK_LINK_DOWN_CURRENT_MS`)
  const onSettingsFrame = (frame: GatewayFrame) => {
    switch (frame.type) {
      case 'settings.changed':
        if (typeof frame.revision === 'number') noteEnforcedRiskRevisionPushed(frame.revision);
        return;
      case 'settings.subscribed':
        // `live: false`: the gateway's listener is down, so no push can arrive yet
        noteEnforcedRiskSettingsLink(frame.live !== false);
        noteEnforcedRiskSettingsResync();
        return;
      case 'settings.resync':
        noteEnforcedRiskSettingsLink(true);
        noteEnforcedRiskSettingsResync();
        return;
      case 'settings.unavailable':
        noteEnforcedRiskSettingsLink(false);
        noteEnforcedRiskSettingsResync();
        return;
      case 'settings.error':
        noteEnforcedRiskSettingsLink(false);
        return;
      default:
    }
  };
  const onStatus = (status: GatewayStatus) => {
    noteEnforcedRiskSettingsLink(false);
    if (status === 'authed') gateway.send({ type: 'settings.subscribe' });
  };
  const offFrames = gateway.subscribeFrames('settings.', onSettingsFrame);
  const offStatus = gateway.subscribeStatus(onStatus);
  const offSettings = onEnforcedRiskSettingsChanged(() => driver.sync());
  gateway.start();
  driver.start();
  const stopSharing = opts.onGateway?.(gateway, deviceId);
  return {
    gateway,
    leases,
    driver,
    dispose: () => {
      stopSharing?.();
      // releases go out on the socket before it closes, so another device takes over at once
      driver.stop();
      leases.leaveAll();
      leases.dispose();
      offFrames();
      offStatus();
      offSettings();
      gateway.stop();
    },
  };
};

/** REPL only. Signed out, the socket waits for a token; nothing is maintained without a current settings read. */
export function startAutoStop(opts: AutoStopSessionOptions): void {
  lastOptions = opts;
  if (session) return;
  session = build(opts);
}

export function stopAutoStop(): void {
  session?.dispose();
  session = null;
}

function restartAutoStop(): void {
  if (!session || !lastOptions) return;
  stopAutoStop();
  startAutoStop(lastOptions);
}

onStorageOwnerChange(restartAutoStop);

/** Whether Auto SL governs the order's side: by the REPL's session, else by the one-shot rules. */
export const autoStopActive = (exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): boolean =>
  (session?.driver ?? oneShot).active(exchange, account, symbol, side);

/**
 * The gate's path for an order Auto SL governs: the pre-entry tighten (on this device, whatever its lease standing),
 * then the crate's admission under this process's Auto SL state. A one-shot command admits without a tighten.
 */
export const tightenThenAdmitAutoStop = <R>(request: CliAutoStopAdmitRequest<R>): Promise<R> =>
  session ? session.driver.tightenThenAdmit(request) : oneShot.admit(request);

export interface AutoStopSessionStatus {
  readonly running: boolean;
  readonly gateway: GatewayStatus | 'off';
  readonly available: boolean;
  readonly accounts: ReturnType<AutoStopDriver['status']>['accounts'];
}

export const autoStopSessionStatus = (): AutoStopSessionStatus => {
  if (!session) return { running: false, gateway: 'off', available: false, accounts: [] };
  const { available, accounts } = session.driver.status();
  return { running: true, gateway: session.gateway.status(), available, accounts };
};

/** After `autosl off` or a login: look at the settings and accounts now rather than at the next tick. */
export const syncAutoStop = (): void => session?.driver.sync();

/** The gate's Auto SL host (`setCliEnforcedRiskHost`'s `autoStop`): the session's driver, or the one-shot rules. */
export const cliAutoStopHost: CliAutoStopHost = {
  active: autoStopActive,
  tightenThenAdmit: tightenThenAdmitAutoStop,
  noteOwnEntry: (exchange, account, answer) => (session?.driver ?? oneShot).noteOwnEntry(exchange, account, answer),
  takeFullSlot: (exchange, account, symbol, side, edited) =>
    session?.driver.takeFullSlot(exchange, account, symbol, side, edited) ?? { taken: [] },
  fullSlotRefusal: (exchange, account, symbol, side) =>
    session?.driver.fullSlotRefusal(exchange, account, symbol, side),
  restoreFullSlot: (exchange, account, ids) => session?.driver.restoreFullSlot(exchange, account, ids),
  algoStart: (exchange, account, input) =>
    session ? session.driver.algoStart(exchange, account, input) : oneShot.algoStart(input),
};
