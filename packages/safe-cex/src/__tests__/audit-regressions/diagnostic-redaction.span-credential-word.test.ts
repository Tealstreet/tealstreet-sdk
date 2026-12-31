import { describe, expect, it } from 'vitest';
import { stripDiagnosticUrlQueries } from '@tealstreet/http-over-websocket/src/diagnosticUrl';
import { redactDiagnosticData as telemetry } from '@tealstreet/service-telemetry/src/diagnosticRedaction';
import { redactDiagnosticData as safeCex } from '@tealstreet/safe-cex/src/utils/diagnosticRedaction';

// Review A on SDK #3879 @4d97f26f, verbatim: passes at the merge-base, failed at 4d97f26f.
const secret = ['hunter', 'word'].join('');
const redactors = { how: stripDiagnosticUrlQueries, telemetry, safeCex } as Record<string, (s: string) => unknown>;
describe.each(Object.entries(redactors))('%s', (_n, redact) => {
  it.each([
    `Bitget passphrase ${secret} rejected, apiKey: x`,
    `password ${secret} token=x`,
    `secret ${secret} signature=abc`,
    `listenKey ${secret} apiKey=x`,
  ])('a credential word keeps no value: %s', (input) => expect(String(redact(input))).not.toContain(secret));
});
// Kills S6: a label HOW does not know, so safe-cex's own earliest-role rule decides.
it('safe-cex earliest role wins', () => {
  expect(String(safeCex(`jwt: ${secret} authentication=x`))).not.toContain(secret);
});
