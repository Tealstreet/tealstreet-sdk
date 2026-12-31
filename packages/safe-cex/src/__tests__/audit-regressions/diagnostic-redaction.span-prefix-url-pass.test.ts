import { describe, expect, it } from 'vitest';

import { redactDiagnosticData as pageRedact } from '@tealstreet/service-telemetry/diagnostic-redaction';
import { redactDiagnosticData } from '../../utils/diagnosticRedaction';

const CANARY = ['Zq7', 'Wm4', 'Xr9', 'Lp2', 'Kc5'].join('');

// Review B on SDK #3879 @6c82310d: the URL pass erases the whole unsafe prefix, so the
// role it contained no longer sets `cut` and the JSON record is appended. Master and
// 356dc104 both returned no canary for these.
describe('a prefix the URL pass erased whole still drops its JSON record', () => {
  it.each([`[REDACTED] apiKey: x ["${CANARY}"]`, `{"a":1} token: x ["${CANARY}"]`])('%s', (input) => {
    const worker = redactDiagnosticData(input);
    expect(worker).not.toContain(CANARY);
    expect(pageRedact(worker)).not.toContain(CANARY);
  });
});
