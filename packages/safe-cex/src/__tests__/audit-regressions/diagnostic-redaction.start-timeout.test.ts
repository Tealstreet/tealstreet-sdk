import { redactDiagnosticData as telemetry } from '@tealstreet/service-telemetry/diagnostic-redaction';
import { describe, expect, it } from 'vitest';

import { redactDiagnosticData as worker } from '../../utils/diagnosticRedaction';

const canary = ['Zq7', 'Wm4', 'Xr9', 'Lp2', 'Kc5'].join('');
const timeout = 'Exchange start timed out after 120s; still waiting for balance, orders, positions; ';

describe.each([['worker', worker], ['telemetry', telemetry]] as const)('%s startup diagnostics', (_name, redact) => {
  it('keeps the timeout template, section names and timing numbers beside a redacted detail', () => {
    const input = {
      message: `${timeout}apiKey: ${canary} accountId=76543210`,
      accountId: '76543210',
      tags: { startup_elapsed_ms: '120005', startup_deadline_ms: '120000' },
    };
    const output = redact(input);
    expect(output).toEqual({
      message: `${timeout}apiKey: [REDACTED]`,
      accountId: '[REDACTED]',
      tags: input.tags,
    });
    expect(JSON.stringify(output)).not.toContain(canary);
    expect(JSON.stringify(output)).not.toContain('76543210');
    expect(input.message).toContain(canary);
  });

  it('redacts query values and never treats arbitrary duration-shaped text as prose', () => {
    const output = redact(`${timeout}https://example.invalid/orders?apiKey=${canary}&accountId=76543210`);
    expect(output).toContain(timeout);
    expect(output).not.toContain(canary);
    expect(output).not.toContain('76543210');
    for (const prefix of ['request 120s; ', 'Exchange start timed out after 120sExtra; ']) {
      expect(redact(`${prefix}apiKey: x`)).toBe('[REDACTED]');
    }
    expect(redact(`accountId=${canary} ${timeout}apiKey: x`)).toBe('accountId=[REDACTED]');
  });
});
