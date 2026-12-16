// `autosl` and `risk`: the REPL commands and their top-level subcommands (TEAL-751). They print the synced settings
// and this process's maintainer standing; they decide nothing (the crate does).

import { getAuthState } from '../auth';
import { listAccounts } from '../config';
import {
  enforcedRiskSettingsCurrent,
  readEnforcedRiskSnapshot,
  refreshEnforcedRiskSettings,
  setAutoStopLoss,
  type EnforcedRiskSnapshot,
} from '../enforced-risk-settings';
import { loadBundledRustEngine } from '../rust-engine';
import { autoStopSessionStatus, syncAutoStop } from './index';
import type { LeaseStanding } from './lease';

export interface AutoStopPrinter {
  printInfo(text: string): void;
  printSuccess(text: string): void;
  printWarning(text: string): void;
  printError(text: string): void;
}

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const ago = (at: number, now = Date.now()): string => {
  const seconds = Math.max(0, Math.round((now - at) / 1000));
  if (seconds < 90) return `${seconds}s ago`;
  const minutes = Math.round(seconds / 60);
  return minutes < 90 ? `${minutes}m ago` : `${Math.round(minutes / 60)}h ago`;
};

const maxLossText = (raw: unknown): string => {
  if (!isRecord(raw) || typeof raw.value !== 'number') return 'unknown';
  return raw.kind === 'percentOfAdjustedBalance'
    ? `${raw.value}% of the adjusted balance`
    : `${raw.value} in the market's quote currency`;
};

const STANDING_TEXT: Record<LeaseStanding, string> = {
  holder: 'maintained by this CLI',
  standby: 'maintained by another device',
  pending: 'waiting for the lease (this CLI writes nothing until it holds it)',
};

/** The settings as the crate parsed them, loading the engine first when no exchange has loaded it yet. */
const snapshot = async (): Promise<EnforcedRiskSnapshot | null> => {
  await refreshEnforcedRiskSettings();
  try {
    return readEnforcedRiskSnapshot();
  } catch {
    await loadBundledRustEngine();
    return readEnforcedRiskSnapshot();
  }
};

const notSignedIn = (out: AutoStopPrinter): boolean => {
  if (getAuthState().state !== 'not_logged_in') return false;
  out.printInfo('Not logged in: enforced risk and Auto SL are not applied to CLI orders. Run "login" first.');
  return true;
};

export async function cmdRiskStatus(out: AutoStopPrinter): Promise<void> {
  if (notSignedIn(out)) return;
  const snap = await snapshot();
  if (!snap) {
    out.printWarning('Enforced risk settings have not been read yet, so they are not enforced in this CLI.');
    return;
  }
  // the crate's settings are opaque to the host; these fields are only displayed
  const settings = snap.settings as typeof snap.settings & Record<string, unknown>;
  out.printInfo(`Enforced risk mode: ${settings.enabled ? 'on' : 'off'}`);
  out.printInfo(`  Max loss: ${maxLossText(settings.maxLoss)}`);
  if (typeof settings.bufferBps === 'number') out.printInfo(`  Slippage buffer: ${settings.bufferBps} bps`);
  out.printInfo(`  Auto SL: ${settings.autoStopLoss === true ? 'on' : 'off'}`);
  const overrides = isRecord(settings.accountOverrides) ? settings.accountOverrides : {};
  const accounts = listAccounts();
  if (accounts.length > 0) {
    out.printInfo('  Accounts:');
    for (const { name } of accounts) {
      const override = overrides[name];
      const policy = !isRecord(override)
        ? 'uses the max loss above'
        : override.exempt === true
          ? 'exempt'
          : `max loss ${maxLossText(override.maxLoss)}`;
      out.printInfo(`    ${name}: ${policy}`);
    }
  }
  const current = enforcedRiskSettingsCurrent();
  out.printInfo(
    `  Settings read ${ago(snap.readAt)}${current ? '' : ' (not current: Auto SL writes nothing until a newer read lands)'}`,
  );
}

export async function cmdAutoStopStatus(out: AutoStopPrinter): Promise<void> {
  if (notSignedIn(out)) return;
  const snap = await snapshot();
  const on = snap?.settings.autoStopLoss === true;
  const modeOn = snap?.settings.enabled === true;
  if (!snap) out.printWarning('Auto SL: unknown (the settings have not been read yet)');
  else if (!on) out.printInfo('Auto SL: off');
  else if (!modeOn) out.printWarning('Auto SL: on, but enforced risk mode is off, so no stop is maintained');
  else out.printInfo('Auto SL: on');
  const status = autoStopSessionStatus();
  if (!status.running) {
    out.printInfo(
      'This command is not running the maintainer: Auto SL is maintained only while the interactive CLI is open.',
    );
    return;
  }
  if (on && modeOn && !status.available)
    out.printWarning('  This CLI cannot maintain Auto SL (its engine has no maintainer).');
  if (status.gateway !== 'authed')
    out.printWarning(`  Lease connection: ${status.gateway}; this CLI writes no stops until it is back.`);
  if (status.accounts.length === 0) {
    if (on && modeOn) out.printInfo('  No enabled account is maintained here.');
    return;
  }
  for (const account of status.accounts) {
    out.printInfo(`  ${account.account}: ${STANDING_TEXT[account.standing]}`);
    if (account.lastAction) out.printInfo(`    last: ${account.lastAction.text} (${ago(account.lastAction.at)})`);
  }
}

export async function cmdAutoStopSet(out: AutoStopPrinter, on: boolean): Promise<boolean> {
  const result = await setAutoStopLoss(on);
  if (!result.ok) {
    out.printError(result.message);
    return false;
  }
  syncAutoStop();
  let modeOn = false;
  try {
    modeOn = readEnforcedRiskSnapshot()?.settings.enabled === true;
  } catch {
    modeOn = false;
  }
  if (!on) out.printSuccess('Auto SL is off on every device. Existing stops stay where they are.');
  else if (modeOn) out.printSuccess('Auto SL is on.');
  else
    out.printWarning('Auto SL is on, but enforced risk mode is off, so no stop is maintained until it is turned on.');
  return true;
}

/** `autosl [status|on|off]`; false for an unknown subcommand. */
export async function runAutoStopCommand(out: AutoStopPrinter, args: string): Promise<boolean> {
  const sub = args.trim().toLowerCase();
  if (sub === '' || sub === 'status') {
    await cmdAutoStopStatus(out);
    return true;
  }
  if (sub === 'on' || sub === 'off') return cmdAutoStopSet(out, sub === 'on');
  out.printError('Usage: autosl [status|on|off]');
  return false;
}

/** `risk [status]`; false for an unknown subcommand. */
export async function runRiskCommand(out: AutoStopPrinter, args: string): Promise<boolean> {
  const sub = args.trim().toLowerCase();
  if (sub === '' || sub === 'status') {
    await cmdRiskStatus(out);
    return true;
  }
  out.printError('Usage: risk [status]');
  return false;
}
