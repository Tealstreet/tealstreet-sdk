import { expect, it } from 'vitest';
import { stripDiagnosticUrlQueries } from '@tealstreet/http-over-websocket/src/diagnosticUrl';
import { redactDiagnosticData as telemetry } from '@tealstreet/service-telemetry/src/diagnosticRedaction';
import { redactDiagnosticData as safeCex } from '@tealstreet/safe-cex/src/utils/diagnosticRedaction';

const secret = ['hunter', 'word'].join('');

// Review A @f831ee80: each is `[REDACTED]` at #3879 (36dcb9c2) and on the merge-base,
// and keeps the plain-letters value at f831ee80. The prose run stops at punctuation,
// so a value after it is judged alone; and the credential word may itself carry one.
it.each([
  `password is: ${secret} apiKey=x`,
  `Your password is: ${secret} token: x`,
  `secret is, ${secret} apiKey=x`,
  `token expired, ${secret} apiKey=x`,
  `passphrase invalid. ${secret} apiKey=x`,
  `(password is) ${secret} apiKey=x`,
  `password is ( ${secret} apiKey=x`,
  `token-${secret} is invalid apiKey=x`,
  `secret_${secret} is invalid apiKey=x`,
  `tokenHunterword is invalid apiKey=x`,
  `passphrase-${secret}-abc is invalid apiKey=x`,
])('%s keeps no value', (input) => {
  for (const redact of [safeCex, telemetry, stripDiagnosticUrlQueries])
    expect(String(redact(input)).toLowerCase()).not.toContain(secret);
});

// Review B @f831ee80: the same punctuation stop, and the normalisation halves untested.
it.each([
  `API key is: ${secret} apiKey=x`,
  // Twelve hex letters are a plain word, so only the prose rule stands in the way.
  'signature mismatch: expected deadbeefcafe sign: x',
])('%s keeps no value', (input) => {
  for (const redact of [safeCex, telemetry, stripDiagnosticUrlQueries]) {
    const output = String(redact(input)).toLowerCase();
    expect(output).not.toContain(secret);
    expect(output).not.toContain('deadbeefcafe');
  }
});

// One per half of the separator normalisation: `p-w` is caught only by the exact credential
// part on the joined word, `my-sec-ret` only by the substring on it.
it.each([
  ['the joined word as a credential part', 'request p-w hunter apiKey=x'],
  ['the joined word by substring', 'request my-sec-ret hunter apiKey=x'],
])('%s is a credential word', (_name, input) => {
  for (const redact of [safeCex, telemetry, stripDiagnosticUrlQueries])
    expect(String(redact(input))).not.toContain('hunter');
});

// Review B @ee58ca06 (M18: skip any token without letters): a number after the prose
// words is still a value, so the skip must stay limited to bare punctuation.
it.each(['pin is: 1234 apiKey=x', 'password is ( 12345678 apiKey=x', 'key is invalid 12345678 apiKey=x'])(
  '%s keeps no value',
  (input) => {
    for (const redact of [safeCex, telemetry, stripDiagnosticUrlQueries]) expect(String(redact(input))).not.toMatch(/1234/);
  },
);
