import { describe, expect, it, vi } from 'vitest';

import accountFactCases from './accountFactCases.json';
import { diagnosticConsole, diagnosticText, redactDiagnosticData } from './diagnosticRedaction';

const hex32 = '1f2e3d4c5b6a79880011223344556677';
const hash = `0x${hex32}${hex32}`;
const cloid = `0x${hex32}`;
const brokerId = `x-madeup${hex32.slice(0, 28)}`;

describe('order ids stay readable', () => {
  it.each([
    `Order ${cloid} may still be open`,
    `Orders ${cloid}, 562954843470472 and ${brokerId} may still be open.`,
    `orderId=${cloid} was not cancelled`,
    `client order id: ${brokerId}`,
    `Order: ${cloid}`,
    `algo order ${brokerId}, parentOrderId=${cloid}`,
    `GRVT order 0x${hex32}00 filled`,
  ])('in text: %s', (text) => {
    expect(diagnosticText(text)).toBe(text);
  });

  it('in fields and lists named as order ids', () => {
    const event = {
      code: 'order.cancelled',
      fields: { orderId: hash, clientOrderId: cloid, placedOrderIds: `${cloid},${hash}`, symbol: 'BTCUSDT' },
      orderIds: [hash, brokerId],
    };
    expect(redactDiagnosticData(event)).toEqual(event);
  });

  it.each([
    ['a longer value', `Order ${hash} may still be open`, 'Order [REDACTED] may still be open'],
    ['a longer value in a list', `Order ${cloid}, ${hash}`, `Order ${cloid}, [REDACTED]`],
    ['a word that ends in order', `reorder ${cloid}${hex32}`, 'reorder [REDACTED]'],
    ['another word before order', `madeup_order ${brokerId}`, 'madeup_order [REDACTED]'],
    ['another prefix', `madeupOrderId=${brokerId}`, 'madeupOrderId=[REDACTED]'],
  ])('but not %s in text', (_label, text, shown) => {
    expect(diagnosticText(text)).toBe(shown);
  });

  it.each(['madeupOrderId', 'reorderId', 'recorderId', 'orderIdentity', 'order'])('but not in a field named %s', (field) => {
    expect(redactDiagnosticData({ [field]: hash })).toEqual({ [field]: '[REDACTED]' });
    expect(redactDiagnosticData({ [field]: [hash] })).toEqual({ [field]: ['[REDACTED]'] });
  });

  it('but not other text in an order id field', () => {
    expect(JSON.stringify(redactDiagnosticData({ orderId: 'apiKey=made-up1' }))).not.toContain('made-up1');
  });

  it('only where they are named, and only in an order id shape', () => {
    const run = `${hex32}Zz`;
    expect(diagnosticText(`request ${hash} failed`)).toBe('request [REDACTED] failed');
    expect(diagnosticText(`Order rejected with ${run}`)).toBe('Order rejected with [REDACTED]');
    expect(diagnosticText(`Order 12 ${run}`)).toBe('Order 12 [REDACTED]');
    expect(diagnosticText(`Order ${run}${run}`)).toBe('Order [REDACTED]');
    expect(redactDiagnosticData({ orderId: `${run}${run}` })).toEqual({ orderId: '[REDACTED]' });
    expect(redactDiagnosticData({ orderId: `${hash}${hex32}` })).toEqual({ orderId: '[REDACTED]' });
  });
});

describe('an exchange reason stays readable', () => {
  it.each([
    'Phemex refused the API key (Request IP mismatch)',
    'Invalid API-key, IP, or permissions for action',
    'Passphrase error',
    'Incorrect passphrase',
    'The passphrase does not match this API key',
    'passphrase error:50105',
    'Wrong passphrase!',
    'Insufficient margin to place order. asset=1',
    'Order price is out of permissible range (110007)',
  ])('%s', (reason) => {
    expect(diagnosticText(reason)).toBe(reason);
  });

  it.each([
    ['Incorrect passphrase made-up7', 'Incorrect passphrase [REDACTED]'],
    ['Passphrase "made up" is wrong', 'Passphrase [REDACTED] is wrong'],
    [`Apikey bg_${hex32.slice(0, 20)} does not exist`, 'Apikey [REDACTED] does not exist'],
  ])('without the value it quotes: %s', (reason, shown) => {
    expect(diagnosticText(reason)).toBe(shown);
  });

  it.each([
    ['invalid api key abc123XYZ9', 'invalid api key [REDACTED]'],
    ['api-key abc12 is unknown', 'api-key [REDACTED] is unknown'],
    ['API key abcDEFghi expired', 'API key [REDACTED] expired'],
    ['apiSecret made-up7, refused', 'apiSecret [REDACTED] refused'],
    ['Secret key "made up" rejected', 'Secret key [REDACTED] rejected'],
    ['the secret madeupmadeupmadeup is wrong', 'the secret [REDACTED] is wrong'],
    ['sent Bearer madeup1', 'sent Bearer [REDACTED]'],
    ['sent bearer madeup', 'sent Bearer [REDACTED]'],
    ['proxy made:up1@proxy.example:80 failed', 'proxy [REDACTED]@proxy.example:80 failed'],
    ['dial (made:u/p@203.0.113.7)', 'dial ([REDACTED]@203.0.113.7)'],
    ['dial made:up@proxy:8080', 'dial [REDACTED]@proxy:8080'],
  ])('without the value it names: %s', (reason, shown) => {
    expect(diagnosticText(reason)).toBe(shown);
    expect(diagnosticText(shown)).toBe(shown);
  });

  it.each([
    'Invalid API key',
    'API key is invalid',
    'API key permissions are missing',
    'api secret is wrong',
    'mail help@venue.example',
    'https://venue.example/a:b/@c',
    'closed at 12:30 @ 97250.5',
  ])('with no value to lose: %s', (reason) => {
    expect(diagnosticText(reason)).toBe(reason);
  });

  it('drops a labelled header value', () => {
    expect(diagnosticText('refused ACCESS-SIGN=made/up+value=')).not.toContain('made/up');
  });

  it('keeps the fields of a record after a [venue] tag', () => {
    const record = { code: 'close.diagnostic', fields: { reason: 'not enough position\n"native"', count: 2 } };
    const text = diagnosticText(`[bitget] ${JSON.stringify(record)}`);
    expect(JSON.parse(text.slice('[bitget] '.length))).toEqual(record);
  });
});

describe('context a report needs', () => {
  const url = 'https://app.example/_next/static/chunks/turbopack-0f3a9b1c2d4e5f60.js';

  it('keeps the coordinates of V8, Safari and Firefox frames', () => {
    const stack = [
      'Error: failed',
      `    at a.placeOrder (${url}:1:23456)`,
      `    at async ${url}:2:99`,
      `placeOrder@${url}:1:23456`,
    ].join('\n');
    expect(redactDiagnosticData({ stack })).toEqual({ stack });
    expect(redactDiagnosticData({ frame: `t (${url}:1:23456)` })).toEqual({ frame: `t (${url}:1:23456)` });
  });

  it('keeps the coordinates of wasm frames', () => {
    const engine = 'https://app.example/_next/static/immutable/media/made_up_engine_bg.012abc3defgh_.wasm';
    const stack = [
      `    at ${engine}:wasm-function[1234]:0x45678`,
      `    at made_up::step (${engine}:wasm-function[1234]:0x45678)`,
      '    at wasm://wasm/0012abcd:wasm-function[77]:0x1ab2',
      `step@${engine}:wasm-function[1234]:0x45678`,
    ].join('\n');
    expect(redactDiagnosticData({ stack })).toEqual({ stack });
  });

  it("drops a frame name that repeats a parser's message, not the frame's location", () => {
    const copy = redactDiagnosticData({
      parser: { name: 'SyntaxError', message: 'madeUpInput' },
      stack: [`madeUpInput@${url}:2:8081`, `    at madeUpInput (${url}:2:8081)`, `    at a (https://app.example/madeUpInput/a.js:1:2)`].join('\n'),
    });
    expect(copy.stack.split('\n')).toEqual([`[REDACTED]@${url}:2:8081`, `    at [REDACTED] (${url}:2:8081)`, '[REDACTED]']);
    // A second pass, as after the worker, changes nothing.
    expect(redactDiagnosticData(copy)).toEqual(copy);
  });

  it.each([
    'https://app.example/token:made-up1/a.js:1:2',
    'https://app.example/token:made-up1.js:1:2',
    'https://app.example/token:made-up1/a.wasm:wasm-function[1]:0x1',
  ])('cleans a frame location: %s', (location) => {
    for (const line of [`    at a (${location})`, `    at ${location}`, `a@${location}`]) {
      expect(diagnosticText(redactDiagnosticData({ stack: line }))).not.toContain('made-up1');
    }
    expect(diagnosticText(redactDiagnosticData({ frame: `a (${location})` }))).not.toContain('made-up1');
  });

  it('keeps a frame whose file or host is named after a credential', () => {
    const stack = [
      '    at signRequest (https://auth.example:3000/chunks/signer.js:1:2)',
      '    at https://app.example/media/signer.wasm:wasm-function[1]:0x1',
      'useSession@https://app.example/chunks/useAuth.ts:1:2',
    ].join('\n');
    expect(redactDiagnosticData({ stack })).toEqual({ stack });
  });

  it('judges each segment of a frame path', () => {
    const { stack } = redactDiagnosticData({ stack: `    at a (https://app.example/${hex32}${hex32}/a.js:1:2)` });
    expect(stack).toBe('    at a (https://app.example/[REDACTED]/a.js:1:2)');
  });

  it('keeps an error cause, a long field name, a receipt name and a list of field names', () => {
    const error = redactDiagnosticData(new Error('outer', { cause: new Error('inner') }));
    expect((error.cause as Error).message).toBe('inner');
    const record = {
      startup_last_failed_private_read_kind: 'state',
      receiptKey: '3f8a2c1e-7b4d-4e9f-a1c2-5d6e7f809a1b:2:1',
      parameterNames: ['signature', 'symbol'],
    };
    expect(redactDiagnosticData(record)).toEqual(record);
    expect(redactDiagnosticData({ receiptKey: 'made-up' })).toEqual({ receiptKey: '[REDACTED]' });
  });

  it('cleans what those fields hold', () => {
    const cause = Object.assign(new Error('refused signature=made-up1'), { apiKey: 'made-up1' });
    const error = redactDiagnosticData(new Error('outer', { cause }));
    expect(String((error.cause as Error).message)).toMatch(/^refused/);
    expect(JSON.stringify(error)).not.toContain('made-up1');
    expect(redactDiagnosticData({ parameterNames: ['apiKey', 'made-up1'] })).toEqual({
      parameterNames: ['apiKey', '[REDACTED]'],
    });
    const record = { startup_api_key: 'made-up1', long_field_of_a_report: 'signature=made-up1' };
    expect(JSON.stringify(redactDiagnosticData(record))).not.toContain('made-up1');
    const tagged = `[bitget] ${JSON.stringify({ url: 'https://api.example/x?apiKey=made-up1', headers: { sign: 'made-up1' } })}`;
    expect(diagnosticText(tagged)).toMatch(/^\[bitget\] \{/);
    expect(diagnosticText(tagged)).not.toContain('made-up1');
  });

  it.each(['pass', 'pwd', 'passcode', 'pin', 'otp', 'creds', 'ak', 'sk'])('cleans a %s field', (name) => {
    expect(redactDiagnosticData({ [name]: 'made-up1' })).toEqual({ [name]: '[REDACTED]' });
    expect(diagnosticText(`https://api.example/x?symbol=BTC&${name}=made-up1`)).not.toContain('made-up1');
    expect(diagnosticText(`refused ${name}=made-up1`)).not.toContain('made-up1');
  });

  it('drops a whole URL query and fragment only when asked', () => {
    const text = 'GET https://api.example/x?symbol=BTC#part failed';
    expect(diagnosticText(text)).toContain('symbol=BTC');
    for (const shown of [
      diagnosticText(text, { dropUrlQueries: true }),
      JSON.stringify(redactDiagnosticData({ nested: [text], json: JSON.stringify({ text }) }, { dropUrlQueries: true })),
    ]) {
      expect(shown).toContain('https://api.example/x');
      expect(shown).not.toMatch(/symbol|part/);
    }
  });

  it('prints one marker when the arguments cannot be copied', () => {
    const log = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    diagnosticConsole.log({ get broken() { throw new Error('unreadable'); } });
    expect(log).toHaveBeenCalledExactlyOnceWith('[unserializable diagnostic]');
    log.mockRestore();
  });

  it('has a trace method', () => {
    const trace = vi.spyOn(console, 'trace').mockImplementation(() => undefined);
    diagnosticConsole.trace('context', 'apiKey', 'made-up');
    expect(trace).toHaveBeenCalledWith('context', 'apiKey', '[REDACTED]');
    trace.mockRestore();
  });

  it.each(['=:', ',1:2', ';a:', '(a:', ',a:b@', 'a:b@a.'])('stays fast on long text without spaces: %s', (part) => {
    const text = part.repeat(Math.ceil(65_536 / part.length));
    const start = performance.now();
    diagnosticText(text);
    expect(performance.now() - start).toBeLessThan(3_000);
  });

  it('stays fast on long text', () => {
    const start = performance.now();
    for (const part of ['order 1,', 'at a ', 'a.', 'orders ', 'passphrase ', 'secret ', 'a:', 'a:b@', '[', '0x1 and ']) diagnosticText(part.repeat(8_000));
    expect(performance.now() - start).toBeLessThan(3_000);
  });
});

it.each([
  'Order 1000PEPEUSDT refused at 0.0123: request timed out',
  "Can't edit BTC-PERP: price 97250.5 is too far from the market",
])('keeps the market, the price and the reason before a labelled value: %s', (reason) => {
  expect(diagnosticText(`${reason} signature=made-up-value`)).toBe(`${reason} signature=[REDACTED]`);
});

// The Rust cleaner runs the same cases (`sdk-rs/engine/tests/credential_diagnostics.rs`).
it.each(accountFactCases)('keeps the reason and drops the account from: %s', (said, shown) => {
  expect(diagnosticText(said)).toBe(shown);
  expect(diagnosticText(shown)).toBe(shown);
});

it('keeps an id that stands alone', () => {
  const record = { intentId: '1f2e3d4c-5b6a-4798-8011-223344556677', instance: 'aB3dE6gH9jK2mN5pQ8' };
  expect(redactDiagnosticData(record)).toEqual(record);
});
