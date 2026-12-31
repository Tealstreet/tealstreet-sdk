import { afterEach, expect, it, vi } from 'vitest';

import { openLoginPage } from './auth';

afterEach(() => vi.restoreAllMocks());

const URL = 'https://preview.tealstreet.io/api/cli/login?callback=x&state=y';

// TEALSTREET-CLI-7: Bun's spawn rejects with this when the host has no `xdg-open`.
it('prints the login link instead of failing when no browser opener exists', async () => {
  const log = vi.spyOn(console, 'log').mockImplementation(() => {});
  const missing = vi.fn(async () => {
    throw new Error('Executable not found in $PATH: "xdg-open"');
  });
  await expect(openLoginPage(URL, missing)).resolves.toBe(false);
  expect(missing).toHaveBeenCalledWith(URL);
  expect(log.mock.calls.flat()).toContain(URL);
});

it('opens the browser when it can', async () => {
  const log = vi.spyOn(console, 'log').mockImplementation(() => {});
  const opener = vi.fn(async () => undefined);
  await expect(openLoginPage(URL, opener)).resolves.toBe(true);
  expect(opener).toHaveBeenCalledWith(URL);
  expect(log).not.toHaveBeenCalled();
});
