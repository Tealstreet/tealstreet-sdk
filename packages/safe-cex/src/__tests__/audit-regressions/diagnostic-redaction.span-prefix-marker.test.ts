import { describe, expect, it } from 'vitest';

import { redactDiagnosticData as pageRedact } from '@tealstreet/service-telemetry/diagnostic-redaction';
import { redactDiagnosticData } from '../../utils/diagnosticRedaction';

const CANARY = ['Zq7', 'Wm4', 'Xr9', 'Lp2', 'Kc5'].join('');

// Review B on SDK #3879: master returned '[REDACTED]' for each of these.
describe('a role prefix that already ends in a marker still drops its JSON suffix', () => {
  it.each([
    `type: auth args: [REDACTED]["${CANARY}"]`,
    `op: login args: [REDACTED]{"0":"${CANARY}"}`,
    `session: [REDACTED]["${CANARY}"]`,
  ])('%s', (input) => {
    const worker = redactDiagnosticData(input);
    expect(worker).not.toContain(CANARY);
    // The page pass after postMessage does not recover it either.
    expect(pageRedact(worker)).not.toContain(CANARY);
  });
});
