import { describe, expect, it } from 'vitest';
import { stripDiagnosticUrlQueries } from '@tealstreet/http-over-websocket/src/diagnosticUrl';
import { redactDiagnosticData as telemetry } from '@tealstreet/service-telemetry/src/diagnosticRedaction';
import { redactDiagnosticData as safeCex } from '@tealstreet/safe-cex/src/utils/diagnosticRedaction';

const secret = ['hunter', 'word'].join('');

// Review B @06ad470d: the credential-word rule redacted the very errors E48 is about.
// A credential word followed only by closed-set prose to the end of the prefix stays readable.
describe('real credential errors keep their prose', () => {
  it.each([
    ['[bybitdemo] retCode 10003: API key is invalid (apiKey: x)', '[bybitdemo] retCode 10003: API key is invalid (apiKey: [REDACTED]'],
    ['[bybitdemo] Exchange Error: 10003 - API key is invalid. sign: x', '[bybitdemo] Exchange Error: 10003 - API key is invalid. sign: [REDACTED]'],
    ['Exchange Error: HTTP 401 Unauthorized, token: x', 'Exchange Error: HTTP 401 Unauthorized, token: [REDACTED]'],
    ['Exchange Error: authentication failed: auth: x', 'Exchange Error: authentication failed: auth: [REDACTED]'],
    ['[bitget] 40037 Apikey does not exist (key: x)', '[bitget] 40037 Apikey does not exist (key: [REDACTED]'],
    ['[bitget] 40037: Apikey does not exist (key: x)', '[bitget] 40037: Apikey does not exist (key: [REDACTED]'],
    // A camelCase credential word made only of credential parts and qualifiers reads as prose.
    ['listenKey expired (token: x)', 'listenKey expired (token: [REDACTED]'],
    ['privateKey is invalid (token: x)', 'privateKey is invalid (token: [REDACTED]'],
    // The auth-operation cut starts at the boundary before `op`, so no space is kept.
    ['[bybitdemo] ws auth failed: op: auth args: ["x"]', '[bybitdemo] ws auth failed:[REDACTED]'],
  ])('%s', (input, expected) => {
    expect(safeCex(input)).toBe(expected);
    expect(telemetry(input)).toBe(expected);
  });
});

// Two of Review B's nine stay whole: `for` is outside the closed set (it would make no
// real message readable, since `for this request` is never all closed-set words), and
// `Sign` has no closed-set word after it. Pinned so widening the set is a deliberate change.
it.each([
  'Exchange Error: Signature for this request is not valid. signature: x',
  '[okx] Exchange Error: 50113 Invalid Sign (OK-ACCESS-SIGN: x)',
  // `for` is the only word outside the set here, so this pins `for` itself (M10).
  'token for expired apiKey=x',
])('outside the closed set, %s is redacted whole', (input) => {
  expect(safeCex(input)).toBe('[REDACTED]');
  expect(telemetry(input)).toBe('[REDACTED]');
});

describe('a credential word followed by anything else still redacts the whole string', () => {
  it.each([
    `password is ${secret} apiKey=x`,
    `passphrase ${secret} rejected, apiKey: x`,
    `secret, ${secret} apiKey=x`,
    `token ${secret} expired, apiKey=x`,
    `API key is invalid ${secret} apiKey=x`,
    `API key is ${secret}. apiKey=x`,
    `Apikey does not exist ${secret} apiKey=x`,
    `token apiKey=x`,
    `listen-key is invalid ${secret} apiKey=x`,
    `[secret] is invalid apiKey=x`,
  ])('%s', (input) => {
    for (const redact of [safeCex, telemetry, stripDiagnosticUrlQueries]) {
      const output = String(redact(input));
      expect(output).not.toContain(secret);
      expect(output).not.toMatch(/^(?:password|passphrase|secret|token|API|listen|\[secret)/);
    }
  });

  it('does not read Unauthorized as a credential word, but still reads authorization', () => {
    expect(safeCex('HTTP 401 unauthorised, token: x')).toBe('HTTP 401 unauthorised, token: [REDACTED]');
    expect(safeCex(`authorization ${secret} token: x`)).toBe('[REDACTED]');
  });
});
