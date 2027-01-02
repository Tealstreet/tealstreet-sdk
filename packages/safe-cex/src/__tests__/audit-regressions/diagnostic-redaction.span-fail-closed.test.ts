import { describe, expect, it } from 'vitest';
import { isSafeDiagnosticPrefix, stripDiagnosticUrlQueries } from '@tealstreet/http-over-websocket/src/diagnosticUrl';
import { redactDiagnosticData as telemetry } from '@tealstreet/service-telemetry/src/diagnosticRedaction';
import { redactDiagnosticData as safeCex } from '@tealstreet/safe-cex/src/utils/diagnosticRedaction';

import { stripDiagnosticUrlQueries as legacyHow } from './legacy-redaction/diagnosticUrl';
import { redactDiagnosticData as legacySafeCex } from './legacy-redaction/safeCexDiagnosticRedaction';
import { redactDiagnosticData as legacyTelemetry } from './legacy-redaction/telemetryDiagnosticRedaction';

// Review A on SDK #3879, verbatim: each passes on the merge-base and failed at e0327d61.
const c = (...p: string[]) => p.join('');
const JWT = c('eyJhbGciOiJIUzI1NiJ9', '.', 'eyJzdWIiOiIxMjM0NTY3ODkwIn0', '.', 'dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U');
const HEX = c('d6da42199a1441214d17e0ba6023bda3', '73c04466610e18ec313ec5f415a777a8');
const SHORT = c('be179098', 'db205d29', 'baabe808');
const cases: [string, (s: string) => unknown, string, string][] = [
  ['safe-cex positional args', safeCex, 'SIGVALUE456', c('op=login, args=[REDACTED]["APIKEYVALUE123","1700000000","', 'SIGVALUE456', '"]')],
  ['safe-cex JSON suffix', safeCex, 'SECRETPOSITIONAL1', c('apiKey=abc sign=[REDACTED]["', 'SECRETPOSITIONAL1', '"]')],
  ['safe-cex JWT prefix', safeCex, JWT, `Authorization header ${JWT} then apiKey=x`],
  ['safe-cex unlisted header', safeCex, 'SIGVALUE7890abcd', c('X-CH-SIGN: ', 'SIGVALUE7890abcd', ' X-CH-APIKEY: k')],
  ['HOW header tuple', stripDiagnosticUrlQueries, 'SIGVALUE7890abcd', c('[["X-CH-SIGN","', 'SIGVALUE7890abcd', '"],["X-CH-APIKEY","k"]]')],
  ['HOW hex prefix', stripDiagnosticUrlQueries, HEX, `request failed: ${HEX}&authorization: Bearer abc`],
  ['HOW url-encoded', stripDiagnosticUrlQueries, 'SECRETVALUE123456', c('Bearer token%3D', 'SECRETVALUE123456', ' apiKey=x')],
  ['telemetry short prefix', telemetry, SHORT, `request failed: pwd=${SHORT}, apiKey=x`],
  ['telemetry url-encoded', telemetry, 'SECRETVALUE123456', c('Bearer token%3D', 'SECRETVALUE123456', ' apiKey=x')],
];
describe('E48 span cut keeps no secret the whole-string policy removed', () => {
  it.each(cases)('%s', (_n, redact, secret, input) => expect(String(redact(input))).not.toContain(secret));
});

const redactors: [string, (s: string) => unknown][] = [
  ['safe-cex', safeCex],
  ['telemetry', telemetry],
  ['http-over-websocket', stripDiagnosticUrlQueries],
];

// Each case leaks under one of Review A's surviving mutants of the cut.
describe('the cut keeps only a value-free prefix', () => {
  it.each([
    // Each uses a label the URL pass (which runs inside both other redactors) does not
    // treat as a credential, so the redactor's own cut is what is tested.
    // SC1: safe-cex never keeps a label with digits (`session` is safe-cex's own role).
    ['a digit label (safe-cex)', redactors.slice(0, 1), 'session9x', 'Exchange Error: session9x: hunter'],
    // SC8: nor does telemetry (`proof` is telemetry's own role).
    ['a digit label (telemetry)', redactors.slice(1, 2), 'proof9x', 'Exchange Error: proof9x: hunter'],
    ['a digit label (URL pass)', redactors.slice(2), 'apiKey9Zq', 'Exchange Error: apiKey9Zq: hunter'],
    // SC3/ST3: positional args before the operation are inside the cut.
    ['args before the operation', redactors.slice(0, 2), 'hunter', 'Exchange Error: args: hunter op: auth'],
    // SC4: a later auth operation never moves an earlier credential cut.
    ['an earlier credential role', redactors.slice(0, 1), 'hunter', 'Exchange Error: jwtx: hunter args: x op: auth'],
    // ST1: the earliest role wins.
    ['the earliest of two roles', redactors.slice(1, 2), 'hunter', 'Exchange Error: proofx: hunter challengex: y'],
    // HW1: a header tuple's prefix is redacted too.
    // `expires` is an auth-timing role the URL pass redacts but no credential word names.
    ['a role before a header tuple', redactors, 'hunter', 'expires: hunter ["X-BAPI-SIGN","v"]'],
  ] as const)('%s', (_name, targets, secret, input) => {
    for (const [, redact] of targets) expect(String(redact(input))).not.toContain(secret);
  });

  it.each([
    ['Exchange Error: API key: missing', 'Exchange Error: API key: [REDACTED]'],
    ['[bybit] Bybit Demo session: stale', '[bybit] Bybit Demo session: [REDACTED]'],
    ['Exchange Error: private socket did not open (authentication: timeout)', 'Exchange Error: private socket did not open (authentication: [REDACTED]'],
  ])('keeps a plain prefix: %s', (input, expected) => {
    expect(safeCex(input)).toBe(expected);
    expect(telemetry(input)).toBe(expected);
  });

  it.each([
    ['a lone - separator', 'Exchange Error - session: x', 'Exchange Error - session: [REDACTED]'],
    ['a hyphenated word', 'socket private-uninitialized, session: x', 'socket private-uninitialized, session: [REDACTED]'],
    ['an underscored word', 'socket private_uninitialized session: x', 'socket private_uninitialized session: [REDACTED]'],
    ['a hyphenated venue tag', '[lighter-robinhood] stream stopped, session: x', '[lighter-robinhood] stream stopped, session: [REDACTED]'],
    ['a 3-part joined word', 'socket private-read-only, session: x', 'socket private-read-only, session: [REDACTED]'],
    // An order's refusal names its market and price; whole-string redaction lost the reason (moved from the list below).
    ['a multiplied market symbol', '1000PEPEUSDT order failed, session: x', '1000PEPEUSDT order failed, session: [REDACTED]'],
    ['a joined market symbol', 'BTC-PERP order failed, session: x', 'BTC-PERP order failed, session: [REDACTED]'],
    ['a swap symbol', 'BTC-USDT-SWAP order failed, session: x', 'BTC-USDT-SWAP order failed, session: [REDACTED]'],
    ['a pair', 'ETH/USDT order failed, session: x', 'ETH/USDT order failed, session: [REDACTED]'],
    ['a decimal', 'size 0.5 refused, session: x', 'size 0.5 refused, session: [REDACTED]'],
    ['a contraction', "can't place it, session: x", "can't place it, session: [REDACTED]"],
  ])('keeps %s', (_name, input, expected) => {
    expect(safeCex(input)).toBe(expected);
    expect(telemetry(input)).toBe(expected);
  });

  it.each([
    ['mixed letters and digits', '1000PEPE4USDT order failed, session: x'],
    ['another multiplier', '2741PEPEUSDT order failed, session: x'],
    ['no quote currency', '1000PEPE order failed, session: x'],
    ['another ending', 'BTC-HUNTER order failed, session: x'],
    ['a lowercase symbol', '1000hunterusdt order failed, session: x'],
    ['a base over 10 letters', '1000ABCDEFGHIJKUSDT order failed, session: x'],
    ['a pair with a path before it', '/ETH/USDT order failed, session: x'],
    ['a decimal over 8 digits', 'size 12345.6789 refused, session: x'],
    ['two decimal points', 'size 10.20.30 refused, session: x'],
    // A credential word stays one when it is written like a market or with a price after it.
    ['a credential word as the base', 'KEY-USDT hunter session: x'],
    ['a multiplied credential word', '1000PWDUSDT hunter session: x'],
    ['a credential word before a price', 'pin 0.1234 session: x'],
    ['a credential word before a market', 'password 1000PEPEUSDT session: x'],
    ['a URL path', 'request (/v5/position/list) failed, session: x'],
    ['an apostrophe', "the venue's reply, session: x"],
    ['a joined header name', 'X-CH-SIGN hunter session: x'],
    // P8: a lowercase joined word with a credential part.
    ['a lowercase joined header name', 'x-ch-sign hunter session: x'],
    ['a camelCase credential word', 'listenKey hunter session: x'],
    ['a credential word in a tag', '[secret] hunter session: x'],
    ['a hyphenated tag with a digit', '[lighter-2] stream stopped, session: x'],
    ['a signed number', 'Binance -2015 refused, session: x'],
    // Review B @5d6bd194: a passphrase-shaped joined word (4 parts) goes whole.
    ['a 4-part joined word', 'correct-horse-battery-staple apiKey=x'],
    ['a joined word over 32 characters', 'abcdefghijklmno-abcdefghijklmno-abc apiKey=x'],
  ])('redacts the whole string for %s', (_name, input) => {
    expect(safeCex(input)).toBe('[REDACTED]');
    expect(telemetry(input)).toBe('[REDACTED]');
  });

  it.each([
    'Exchange Error: orderId=123 apiKey=x',
    'Exchange Error: "Private Account" token: x',
    'Exchange Error: sеcret value token: x',
    'Exchange Error: [REDACTED] token: x',
    'Exchange Error: AKIAIOSFODNN7EXAMPLE token: x',
  ])('redacts the whole string when the prefix is in doubt: %s', (input) => {
    expect(safeCex(input)).toBe('[REDACTED]');
    expect(telemetry(input)).toBe('[REDACTED]');
  });
});

// A generated corpus of secret shapes x prefixes x credential roles, compared against
// the frozen merge-base redactors: wherever the old policy removed the secret, the
// span cut must remove it too (old vs new, Review A on SDK #3879).
describe('generated corpus: the cut never leaks where the old policy removed the secret', () => {
  const secrets = [
    HEX,
    SHORT,
    JWT,
    c('QUJDREVGR0hJSktMTU5PUFFSU1RVVldY', 'WVo0NTY3'),
    c('aB3dE5gH7jK9', 'mN1pQ3rS'),
    c('Hunter2', '!x9'),
    c('?token=', 'abc123zz'),
    c('/keys/', 'AKIAIOSFODNN7EXAMPLE'),
    c('token%3D', 'ZZSECRET77'),
    Buffer.from(c('apiKey=', 'hidden99')).toString('base64'),
  ];
  // A distinctive piece of each secret to search the output for.
  const needles = secrets.map((secret) =>
    secret.includes('%3D') ? 'ZZSECRET77' : secret.startsWith('?token=') ? 'abc123zz' : secret.replace(/^\/keys\//, ''),
  );
  const prefixes = [
    '{S} then ',
    'request failed: {S}, ',
    'pwd={S} ',
    'X-CH-SIGN: {S} ',
    '[["X-CH-SIGN","{S}"]] ',
    'sеcret={S} ',
    'ｓecret: {S} ',
    'Authorization header {S} ',
    'Exchange Error: {S} ',
    '"{S}" ',
    'Exchange Error: ',
    'args: {S} ',
    '[REDACTED] ',
    '{"a":1} ',
    // Credential words read as prose only before closed-set words (readability follow-up).
    'password is {S} ',
    'API key is invalid {S} ',
    'token expired, {S} ',
    'secret, {S} ',
  ];
  const roles = [
    'apiKey=x',
    'ApIkEy: x',
    '"token": "x"',
    '["X-BAPI-SIGN", "x"]',
    'op=login args=x',
    'session: x',
    'signature=x',
    'key=x token=y',
    'apiKey={S}',
    'token: {S} more',
    'type: auth args: {S}',
    'Authorization: Bearer {S}',
  ];
  // Every role is also followed by a JSON record carrying the secret (Review B @6c82310d).
  const shapes = roles.flatMap((role) => [role, `${role} ["{S}"]`]);
  const corpus = prefixes.flatMap((prefix) =>
    shapes.flatMap((role) => secrets.map((secret, i) => ({ input: (prefix + role).replaceAll('{S}', secret), needle: needles[i] }))),
  );
  const pairs: [string, (s: string) => unknown, (s: string) => unknown][] = [
    ['safe-cex', safeCex, legacySafeCex],
    ['telemetry', telemetry, legacyTelemetry],
    ['http-over-websocket', stripDiagnosticUrlQueries, legacyHow],
  ];

  it.each(pairs)('%s', (_name, redact, legacy) => {
    expect(corpus.length).toBe(18 * 24 * 10);
    const leaks = corpus.filter(
      ({ input, needle }) => !String(legacy(input)).includes(needle) && String(redact(input)).includes(needle),
    );
    expect(leaks.map(({ input }) => input)).toEqual([]);
    // The cut is not vacuous: plain prefixes keep their text.
    expect(corpus.some(({ input }) => String(redact(input)).startsWith('Exchange Error: '))).toBe(true);
  });
});

// The one shape the cut cannot tell from prose: an unlabelled letters-only word of at
// most 15 letters before a role. It is kept; anything with a digit, symbol, quote,
// escape or label goes whole. Pinned so a change to that boundary is a decision.
it('keeps an unlabelled plain word before a role (documented residual)', () => {
  expect(safeCex('Exchange Error: hunterword apiKey=x')).toBe('Exchange Error: hunterword apiKey=[REDACTED]');
  expect(safeCex('Exchange Error: hunter2word apiKey=x')).toBe('[REDACTED]');
});

// S8 / T3: before a record, a change the URL pass made is itself a cut. `Bearer x`
// carries no label, so nothing but that change drops the record after it.
it.each([
  ['safe-cex', safeCex],
  ['telemetry', telemetry],
] as const)('%s drops a record after a prefix the URL pass changed', (_name, redact) => {
  const canary = c('Zq7', 'Wm4', 'Xr9', 'Lp2');
  expect(String(redact(`Bearer hunterword ["${canary}"]`))).not.toContain(canary);
});

// Why S6 and SC4 (a later role or auth operation moving the cut) are equivalent mutants:
// every label safe-cex and the URL pass treat as a role, in any shape the safe prefix
// otherwise allows, is itself a credential word, so a prefix still holding an earlier
// label fails whatever the cut order. That holds because the predicate matches with - and
// _ stripped, as the key matchers do; before that, `j-w-t` and `sess-ion` were labels the
// predicate missed (Review A @06ad470d). Pinned per label family.
it.each([
  'key', 'Key', 'SIGN', 'sig', 'auth', 'session', 'apiKey', 'api_key', 'listenKey', 'secret', 'password',
  'passphrase', 'privateKey', 'accessKey', 'token', 'signature', 'Authorization', 'authentication',
  'cookie', 'jwt', 'myjwt', 'XBAPISIGN', 'OKACCESSSIGN', 'kcapisign', 'hmac', 'nonce', 'timestamp',
  'j-w-t', 'sess-ion', 'se-cret', 'to-ken',
])('a prefix holding the role word %s is never kept', (label) => {
  expect(isSafeDiagnosticPrefix(`request ${label} hunter `)).toBe(false);
});

// Review A @06ad470d: its S6/SC4 kill cases (separator-split labels), a split credential
// word with no separator after it, the added synonyms, and P15 (camelCase split only).
// The URL pass recognises neither `j-w-t` nor `authentication` (nor did the merge-base).
it('j-w-t: hunterword authentication=x keeps no value in safe-cex and telemetry', () => {
  for (const [, redact] of redactors.slice(0, 2))
    expect(String(redact('j-w-t: hunterword authentication=x'))).not.toContain('hunterword');
});
it.each([
  'sess-ion: hunterword authentication=x',
  'se-cret hunterword apiKey=x',
  'pw hunterword apiKey=x',
  'passcode 12345678 token=x',
  'creds hunterword apiKey=x',
  'totp 12345678 apiKey=x',
  'privkey hunterword apiKey=x',
  'pkey hunterword apiKey=x',
  'myKey hunterword apiKey=x',
])('%s keeps no value', (input) => {
  for (const [, redact] of redactors) {
    const output = String(redact(input));
    expect(output).not.toContain('hunterword');
    expect(output).not.toContain('12345678');
  }
});
