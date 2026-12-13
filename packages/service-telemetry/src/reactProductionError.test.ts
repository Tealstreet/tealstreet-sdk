import { describe, expect, it } from 'vitest';

import { redactDiagnosticData } from './diagnosticRedaction';
import { isReactProductionErrorMessage } from './reactProductionError';

const tail =
  ' for the full message or use the non-minified dev environment for full errors and additional helpful warnings.';
const react = (code: string, query: string, urlCode = code, host = 'https://react.dev/errors/') =>
  `Minified React error #${code}; visit ${host}${urlCode}${query}${tail}`;
const sentryEvent = (value: string) => ({ exception: { values: [{ type: 'Error', value }] } });
const exceptionValue = (value: string): string => redactDiagnosticData(sentryEvent(value)).exception.values[0].value;

// Public canaries built from short pieces, per the package fixture convention.
const hex40 = ['0123456789', 'abcdef0123', '456789abcd', 'ef01234567'].join('');
const jwt = [
  'eyJhbGciOi',
  'JIUzI1NiJ9',
  '.eyJzdWIiOi',
  'IxMjM0NTY3',
  'ODkwIn0.c2',
  'lnbmF0dXJlLX',
  'Zha2UtY2FuYXJ5',
].join('');
const base64 = ['Zm9vYmFyQm', 'F6UXV4MTIz', 'NDU2Nzg5Rk', 'FLRUNBTkFSWQ'].join('');
const apiKey = ['fake', 'Canary', 'Key', '77'].join('');

describe('React production error messages keep their closed-set arguments (TEAL-557)', () => {
  it.each([
    ['137', '?args[]=input'],
    ['399', '?args[]=link'],
    ['130', '?args[]=undefined&args[]='],
    ['418', '?args[]=HTML&args[]='],
    ['545', `?args[]=${encodeURIComponent('`<body>`')}`],
    ['435', '?args[]=5'],
  ])('keeps #%s %s verbatim in exception values and plain strings', (code, query) => {
    const message = react(code, query);
    expect(isReactProductionErrorMessage(message)).toBe(true);
    expect(exceptionValue(message)).toBe(message);
    expect(redactDiagnosticData(message)).toBe(message);
  });

  it.each([
    ['an account-name-like word', react('137', '?args[]=hunter2'), 'hunter2'],
    ['a 40-hex value', react('137', `?args[]=${hex40}`), hex40],
    ['a JWT', react('137', `?args[]=${jwt}`), jwt],
    ['a base64 secret', react('137', `?args[]=${base64}`), base64],
    ['an extra argument', react('137', `?args[]=input&args[]=${apiKey}`), apiKey],
    ['an extra query parameter', react('137', `?args[]=input&apiKey=${apiKey}`), apiKey],
    ['a filled empty slot on #130', react('130', `?args[]=undefined&args[]=${apiKey}`), apiKey],
    ['a filled empty slot on #418', react('418', `?args[]=HTML&args[]=${apiKey}`), apiKey],
    ['a mismatched code', react('137', `?args[]=${apiKey}`, '138'), apiKey],
    [
      'an unlisted code with object keys',
      react('31', `?args[]=${encodeURIComponent(`object with keys {${apiKey}}`)}`),
      apiKey,
    ],
    ['a reactjs.org host', react('137', `?args[]=${apiKey}`, '137', 'https://reactjs.org/errors/'), apiKey],
    ['another host', react('137', `?args[]=${apiKey}`, '137', 'https://evil.example/errors/'), apiKey],
  ])('still strips %s', (_, message, secret) => {
    expect(isReactProductionErrorMessage(message)).toBe(false);
    expect(exceptionValue(message)).not.toContain(secret);
  });

  it.each([
    ['uppercase', react('137', '?args[]=INPUT')],
    ['percent-encoded', react('137', '?args[]=%69nput')],
    ['unencoded backticks', react('545', '?args[]=`<body>`')],
    ['a missing empty argument', react('130', '?args[]=undefined')],
    ['a three-digit fiber tag', react('435', '?args[]=123')],
  ])('refuses the %s variant of a closed value', (_, message) => {
    expect(isReactProductionErrorMessage(message)).toBe(false);
    expect(exceptionValue(message)).not.toContain('?args');
  });

  it('applies normal redaction to surrounding text', () => {
    const valid = react('137', '?args[]=input');
    for (const message of [`${valid} apiKey=${apiKey}`, `token=${apiKey} ${valid}`]) {
      expect(isReactProductionErrorMessage(message)).toBe(false);
      expect(exceptionValue(message)).not.toContain(apiKey);
    }
  });
});
