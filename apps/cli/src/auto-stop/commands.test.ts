import { describe, expect, it, vi } from 'vitest';

const disableAutoStopLoss = vi.hoisted(() => vi.fn());

vi.mock('../auth', () => ({}));
vi.mock('../config', () => ({}));
vi.mock('../enforced-risk-settings', () => ({ disableAutoStopLoss }));
vi.mock('../rust-engine', () => ({}));
vi.mock('./index', () => ({}));

import { runAutoStopCommand } from './commands';

describe('autosl on', () => {
  it('directs activation to the app without calling the server', async () => {
    const out = { printInfo: vi.fn(), printSuccess: vi.fn(), printWarning: vi.fn(), printError: vi.fn() };
    await expect(runAutoStopCommand(out, 'on')).resolves.toBe(false);
    expect(disableAutoStopLoss).not.toHaveBeenCalled();
    expect(out.printError).toHaveBeenCalledWith(expect.stringContaining('web or mobile app'));
  });
});
