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
