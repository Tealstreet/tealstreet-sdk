import { describe, expect, it } from 'vitest';
import { diagnosticText, redactDiagnosticData } from '../diagnostic-redaction';

// Public canary built from short pieces so no fixture reads as a real credential.
const CANARY = ['Zq7', 'Wm4', 'Xr9', 'Lp2', 'Kc5'].join('');

// TEALSTREET-NEXT-E48: a credential label used to replace the whole message,
// so a worker error reached Sentry titled only "[REDACTED]".
describe('credential roles in free text scrub only their span', () => {
  it.each([
    ['Exchange Error: API key: missing', 'Exchange Error: API key: [REDACTED]'],
    ['Exchange Error: Bybit Demo session: stale', 'Exchange Error: Bybit Demo session: [REDACTED]'],
    [
      'Exchange Error: private socket did not open (auth: timeout)',
      'Exchange Error: private socket did not open (auth: [REDACTED]',
    ],
    ['token: expired', 'token: [REDACTED]'],
  ])('keeps the text before the role in %j', (input, expected) => {
    expect(redactDiagnosticData(input)).toBe(expected);
  });

  it.each([
    `Exchange Error: API key: ${CANARY}`,
    `Exchange Error: token=${CANARY} rejected`,
    `Exchange Error: session: ${CANARY}, retrying`,
    `login failed type: auth args: ["${CANARY}"]`,
    `request failed ["X-BAPI-SIGN", "${CANARY}"]`,
    `Exchange Error: sign: ${CANARY} {"retCode":10004}`,
  ])('still removes the secret from %j', (input) => {
    const output = redactDiagnosticData(input);
    expect(output).not.toContain(CANARY);
    expect(output).toContain('[REDACTED]');
    expect(output).not.toBe('[REDACTED]');
  });

  it('groups two messages that differ only in the secret', () => {
    const a = redactDiagnosticData(`Exchange Error: API key: ${CANARY}`);
    const b = redactDiagnosticData(`Exchange Error: API key: ${CANARY.split('').reverse().join('')}`);
    expect(a).toBe(b);
  });

  it('does not retain a label that could itself carry a value', () => {
    const output = diagnosticText(`refused key${CANARY}0: value`);
    expect(output).not.toContain(CANARY);
  });

  it('applies to messages inside structured diagnostics', () => {
    expect(redactDiagnosticData({ error: { message: `Exchange Error: API key: ${CANARY}` } })).toEqual({
      error: { message: 'Exchange Error: API key: [REDACTED]' },
    });
  });
});

// Review B on SDK #3879: the URL pass scrubbed the label's own value first, so the
// prefix no longer read as a role and the JSON record after it was copied.
describe('a credential role in a prefix drops the JSON record after it', () => {
  it.each([
    `session: abc["${CANARY}"]`,
    `op: auth apiKey: x args: ["${CANARY}"]`,
    `token: [REDACTED]["${CANARY}"]`,
    `session: [REDACTED]{"0":"${CANARY}"}`,
  ])('%s', (input) => {
    const output = redactDiagnosticData(input);
    expect(output).not.toContain(CANARY);
    expect(output).toContain('[REDACTED]');
  });

  it('keeps a record whose prefix carries no role', () => {
    expect(redactDiagnosticData('request failed {"status":503}')).toBe('request failed {"status":503}');
  });
});
