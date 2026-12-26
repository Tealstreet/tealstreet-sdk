// The REPL's Auto SL session: one news-gateway socket (lease + settings revisions), the lease contenders and the
// driver, built for the signed-in user. Started from `startRepl` only, like the hosted-webhook relay: one-shot
// commands never open the socket and never maintain. A login change tears it down (releasing every lease while the
// old login's socket is still up) and builds it again for the new user.

import type { ExchangeLike } from '@tealstreet/cli-core';
import type { CliAutoStopAdmitRequest, CliAutoStopHost } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import { getProxyTokenFromConfig } from '../auth';
import {
  enforcedRiskSettingsBehindPush,
  enforcedRiskSettingsCurrent,
  noteEnforcedRiskRevisionPushed,
  noteEnforcedRiskSettingsLink,
  noteEnforcedRiskSettingsResync,
  onEnforcedRiskSettingsChanged,
  enforcedRiskSettingsReadSeq,
  readEnforcedRiskSnapshot,
  requestEnforcedRiskReadAfterNow,
  writeAutoStopExcludedForget,
  writeAutoStopFrozen,
  writeAutoStopOwned,
} from '../enforced-risk-settings';
import { loadBundledRustEngine, autoStopMaintainerClass } from '../rust-engine';
import { getStorageEpoch, getStorageOwner, isStorageSessionCurrent, onStorageOwnerChange } from '../storage-context';
import { wrapWasmMaintainer, type AutoStopSide } from './core';
import {
  createGatewaySocket,
  type GatewayFrame,
  type GatewaySocket,
  type GatewayStatus,
  type RelaySocket,
} from './gateway';
import { autoStopDeviceId, createAutoStopLeases, type AutoStopLeases } from './lease';
import { createAutoStopDriver, type AutoStopDriver, type MaintainedAccount } from './maintainer';

export interface AutoStopSessionOptions {
  readonly accounts: () => MaintainedAccount[];
  readonly warn: (text: string) => void;
  readonly createSocket?: (url: string) => RelaySocket;
  /** The REPL's persisted simulation mode: while it is on, Auto SL stands down and sends nothing to the venue. */
  readonly simulating?: () => boolean;
}

interface Session {
  readonly gateway: GatewaySocket;
  readonly leases: AutoStopLeases;
  readonly driver: AutoStopDriver;
  readonly dispose: () => void;
}

let session: Session | null = null;
let lastOptions: AutoStopSessionOptions | null = null;

const build = (opts: AutoStopSessionOptions): Session => {
  const epoch = getStorageEpoch();
  const deviceId = autoStopDeviceId();
  const gateway = createGatewaySocket({
    url: process.env.TEALSTREET_NEWS_WS_URL,
    createSocket: opts.createSocket,
    getToken: getProxyTokenFromConfig,
  });
  const leases = createAutoStopLeases({ gateway, deviceId: () => deviceId });
  let engineLoad: Promise<unknown> | undefined;
  const driver = createAutoStopDriver({
    leases,
    createCore: (settings) => {
      const Class = autoStopMaintainerClass();
      if (Class) return wrapWasmMaintainer(Class, settings);
      if (engineLoad) return undefined;
      engineLoad = loadBundledRustEngine().then(
        () => driver.sync(),
        (error: unknown) =>
          opts.warn(`Auto stop loss could not load its engine: ${(error as Error)?.message ?? error}`),
      );
      return 'loading';
    },
    accounts: opts.accounts,
    readSettings: readEnforcedRiskSnapshot,
    settingsCurrent: () => enforcedRiskSettingsCurrent(),
    settingsBehindPush: enforcedRiskSettingsBehindPush,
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
  return {
    gateway,
    leases,
    driver,
    dispose: () => {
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

/** Whether Auto SL governs the order's side in this process. Outside the REPL (no maintainer) it is false. */
export const autoStopActive = (exchange: ExchangeLike, account: string, symbol: string, side: AutoStopSide): boolean =>
  session?.driver.active(exchange, account, symbol, side) ?? false;

/**
 * The gate's path for an order Auto SL governs: the pre-entry tighten (on this device, whatever its lease standing),
 * then the crate's admission under this process's Auto SL state.
 */
export const tightenThenAdmitAutoStop = <R>(request: CliAutoStopAdmitRequest<R>): Promise<R> => {
  if (!session) return Promise.reject(new Error('auto stop loss runs only in the interactive CLI'));
  return session.driver.tightenThenAdmit(request);
};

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

/** The gate's Auto SL host (`setCliEnforcedRiskHost`'s `autoStop`): every call goes to this session's driver. */
export const cliAutoStopHost: CliAutoStopHost = {
  active: autoStopActive,
  tightenThenAdmit: tightenThenAdmitAutoStop,
  noteOwnEntry: (exchange, account, answer) => session?.driver.noteOwnEntry(exchange, account, answer),
  takeFullSlot: (exchange, account, symbol, side, edited) =>
    session?.driver.takeFullSlot(exchange, account, symbol, side, edited) ?? { taken: [] },
  fullSlotRefusal: (exchange, account, symbol, side) =>
    session?.driver.fullSlotRefusal(exchange, account, symbol, side),
  restoreFullSlot: (exchange, account, ids) => session?.driver.restoreFullSlot(exchange, account, ids),
  algoStart: (exchange, account, input) =>
    session?.driver.algoStart(exchange, account, input) ?? {
      kind: 'refused',
      message: 'Not started. Auto stop loss runs only in the interactive CLI.',
    },
};
