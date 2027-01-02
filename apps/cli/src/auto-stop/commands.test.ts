import { describe, expect, it, vi } from 'vitest';

const disableAutoStopLoss = vi.hoisted(() => vi.fn());
const autoStopSessionStatus = vi.hoisted(() => vi.fn());
const settingsCurrent = vi.hoisted(() => vi.fn(() => true));

vi.mock('../auth', () => ({ getAuthState: () => ({ state: 'signed_in' }) }));
vi.mock('../config', () => ({}));
vi.mock('../enforced-risk-settings', () => ({
  disableAutoStopLoss,
  enforcedRiskSettingsCurrent: settingsCurrent,
  refreshEnforcedRiskSettings: async () => undefined,
  readEnforcedRiskSnapshot: () => ({ settings: { enabled: true, autoStopLoss: true }, readAt: Date.now() }),
}));
vi.mock('./index', () => ({ autoStopSessionStatus }));

import { runAutoStopCommand } from './commands';

describe('autosl on', () => {
  it('directs activation to the app without calling the server', async () => {
    const out = { printInfo: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn(), printError: vi.fn() };
    await expect(runAutoStopCommand(out, 'on')).resolves.toBe(false);
    expect(disableAutoStopLoss).not.toHaveBeenCalled();
    expect(out.printError).toHaveBeenCalledWith(expect.stringContaining('web or mobile app'));
  });
});

describe('autosl status', () => {
  const printed = async (accounts: unknown[]) => {
    autoStopSessionStatus.mockReturnValue({ running: true, gateway: 'authed', available: true, accounts });
    const out = { printInfo: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn(), printError: vi.fn() };
    await expect(runAutoStopCommand(out, 'status')).resolves.toBe(true);
    return { info: out.printInfo.mock.calls.flat(), warnings: out.printWarning.mock.calls.flat() };
  };

  it('shows each position Auto SL waits on, for what and since when', async () => {
    const since = Date.now() - 180_000;
    const wait = { side: 'long', reason: 'balanceUnread', stop: 'none', currency: 'BTC', since };
    const { info, warnings } = await printed([
      {
        account: 'main',
        standing: 'holder',
        waits: [
          { ...wait, symbol: 'BTCUSD' },
          { ...wait, symbol: 'ETHUSD', currency: 'ETH', stop: 'resting' },
        ],
      },
      { account: 'alt', standing: 'holder', waits: [{ reason: 'accountLoading', stop: 'notSeen', since }] },
      { account: 'other', standing: 'standby', waits: [] },
    ]);
    expect(warnings).toEqual([
      '    waiting since 3m ago: No stop on BTCUSD long: the BTC balance has not loaded',
      '    waiting since 3m ago: No position is checked on alt: its positions and orders have not loaded',
    ]);
    expect(info).toEqual([
      'Auto SL: on',
      '  main: maintained by this CLI',
      '    waiting since 3m ago: ETHUSD long keeps its stop, but Auto SL cannot move it yet: the ETH balance has not loaded',
      '  alt: maintained by this CLI',
      '  other: maintained by another device',
    ]);
  });

  it('says unknown, never no waits, where the positions are not proven or the waits cannot be read', async () => {
    const { warnings } = await printed([
      { account: 'main', standing: 'holder', waits: [], unknown: 'positions' },
      { account: 'alt', standing: 'holder', waits: [], unknown: 'unreadable' },
    ]);
    expect(warnings).toEqual([
      '    waiting: unknown. The list of positions is incomplete or out of date, so it may miss one without a stop.',
      '    waiting: unknown. Auto SL could not tell what it waits for.',
    ]);
  });

  it('says that no stop is written while the settings are not current', async () => {
    settingsCurrent.mockReturnValueOnce(false);
    const { warnings } = await printed([]);
    expect(warnings).toEqual(['  Your settings are not current; this CLI writes no stops until a newer read lands.']);
  });
});
