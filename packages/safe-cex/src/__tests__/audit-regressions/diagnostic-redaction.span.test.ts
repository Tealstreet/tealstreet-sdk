import { describe, expect, it } from 'vitest';

import { diagnosticText, redactDiagnosticData } from '../../utils/diagnosticRedaction';

// Public canary built from short pieces so no fixture reads as a real credential.
const CANARY = ['Zq7', 'Wm4', 'Xr9', 'Lp2', 'Kc5'].join('');

// TEALSTREET-NEXT-E48: a credential label used to replace the whole worker
// message, so the page reported the error titled only "[REDACTED]".
describe('worker credential roles scrub only their span', () => {
  it.each([
    ['Exchange Error: API key: missing', 'Exchange Error: API key: [REDACTED]'],
    ['Exchange Error: Bybit Demo session: stale', 'Exchange Error: Bybit Demo session: [REDACTED]'],
    [
      'Exchange Error: socket did not open (authentication: timeout)',
      'Exchange Error: socket did not open (authentication: [REDACTED]',
    ],
    ['token: expired', 'token: [REDACTED]'],
  ])('keeps the text before the role in %j', (input, expected) => {
    expect(redactDiagnosticData(input)).toBe(expected);
  });

  it.each([
    `Exchange Error: apiKey: ${CANARY}`,
    `Exchange Error: token=${CANARY} rejected`,
    `Exchange Error: session: ${CANARY}, retrying`,
    `login failed type: auth args: ["${CANARY}"]`,
    `Exchange Error: signature: ${CANARY} {"retCode":10004}`,
    `refused apiKey${CANARY}0: value`,
  ])('still removes the secret from %j', (input) => {
    const output = redactDiagnosticData(input);
    expect(output).not.toContain(CANARY);
    expect(output).toContain('[REDACTED]');
    expect(output).not.toBe('[REDACTED]');
  });

  it('groups two messages that differ only in the secret', () => {
    const reversed = CANARY.split('').reverse().join('');
    expect(redactDiagnosticData(`Exchange Error: apiKey: ${CANARY}`)).toBe(
      redactDiagnosticData(`Exchange Error: apiKey: ${reversed}`),
    );
  });

  it('keeps the shape of a worker error message and stack', () => {
    const error = new Error(`Exchange Error: apiKey: ${CANARY}`);
    const output = diagnosticText({ error });
    expect(output).not.toContain(CANARY);
    expect(output).toContain('Exchange Error: apiKey: [REDACTED]');
  });
});

describe('a labelled marker before a JSON record', () => {
  it.each([`token: [REDACTED]["${CANARY}"]`, `apiKey=[REDACTED]{"0":"${CANARY}"}`])('drops the record in %s', (input) => {
    expect(redactDiagnosticData(input)).not.toContain(CANARY);
  });

  it('keeps a record whose prefix carries no role', () => {
    expect(redactDiagnosticData('request failed {"status":503}')).toBe('request failed {"status":503}');
  });
});
