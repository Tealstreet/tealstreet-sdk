import { describe, expect, it } from 'vitest';

import { redactDiagnosticDataWithOutcome } from '../diagnostic-redaction';

describe('startup diagnostic parser discovery', () => {
  it('keeps bracketed section breadcrumbs without spending the JSON parse budget', () => {
    const input = {
      message: 'Exchange start timed out after 120s; still waiting for balance, orders, positions',
      breadcrumbs: Array.from({ length: 70 }, (_, index) => ({ message: `[orders] waiting ${index}` })),
      tags: { startup_elapsed_ms: '120005', startup_deadline_ms: '120000' },
    };
    expect(redactDiagnosticDataWithOutcome(input)).toEqual({ status: 'redacted', value: input });
  });

  it.each(['[orders] ', '{section} ', '[REDACTED] ', '[falsehood] '])(
    'still discovers a later parser record after repeated %s text',
    (prefix) => {
      const excerpt = ['synthetic', 'parser', 'excerpt'].join('-');
      const input = {
        reason: excerpt,
        error: prefix.repeat(70) + JSON.stringify({ name: 'SyntaxError', message: excerpt }),
      };
      const output = redactDiagnosticDataWithOutcome(input);
      expect(output.status).toBe('redacted');
      expect(output.value).toMatchObject({ reason: '[REDACTED]' });
      expect(JSON.stringify(output)).not.toContain(excerpt);
    },
  );
});
