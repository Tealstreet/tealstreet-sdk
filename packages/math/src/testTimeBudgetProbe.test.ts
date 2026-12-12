import { it } from 'vitest';

it('TEAL-544 budget probe: synchronous 200 s default test', () => {
  const end = Date.now() + 200_000;
  while (Date.now() < end) {
    // Deliberately block the event loop to exercise the completed-test duration gate.
  }
}, 240_000);
