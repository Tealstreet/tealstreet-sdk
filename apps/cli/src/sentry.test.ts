import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { expect, it } from 'vitest';

// v0.10.25 printed "[Sentry] No diagnostics-channel injection detected" on every
// command once @sentry/bun reached 11.21. Run the CLI's own Sentry options under Bun.
it('initialises Sentry without a stderr warning and still captures', () => {
  const result = spawnSync('bun', [join(import.meta.dirname, 'sentry-bun.fixture.ts')], {
    encoding: 'utf8',
    timeout: 20_000,
  });
  expect(result.error).toBeUndefined();
  expect(result.stderr).not.toContain('[Sentry]');
  expect(result.stdout.trim().split('\n').at(-1)).toBe('EVENTS 1');
});
