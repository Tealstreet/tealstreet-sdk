import { describe, expect, it, vi } from 'vitest';

import { diagnosticConsole, diagnosticText, redactDiagnosticData } from './diagnosticRedaction';

const hex32 = '1f2e3d4c5b6a79880011223344556677';
const hash = `0x${hex32}${hex32}`;
const cloid = `0x${hex32}`;
const brokerId = `x-madeup${hex32.slice(0, 28)}`;

describe('order ids stay readable', () => {
  it.each([
    `Order ${hash} may still be open`,
    `Order ${cloid}, ${hash} and ${brokerId} may still be open.`,
    `orderId=${cloid} was not cancelled`,
    `client order id: ${brokerId}`,
    `Order: ${hash}`,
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

  it('has a trace method', () => {
    const trace = vi.spyOn(console, 'trace').mockImplementation(() => undefined);
    diagnosticConsole.trace('context', 'apiKey', 'made-up');
    expect(trace).toHaveBeenCalledWith('context', 'apiKey', '[REDACTED]');
    trace.mockRestore();
  });

  it('stays fast on long text', () => {
    const start = performance.now();
    for (const part of ['order 1,', 'at a ', 'a.', 'orders ', 'passphrase ', '[', '0x1 and ']) diagnosticText(part.repeat(8_000));
    expect(performance.now() - start).toBeLessThan(3_000);
  });
});
