import { describe, expect, it } from 'vitest';

import {
  classifiedError,
  deserializeCommandError,
  exchangeErrorCategory,
  engineEventClassified,
  exchangeErrorTags,
  isErrorReported,
  markErrorReported,
  serializeCommandError,
} from './commandOutcome';

// The worker and normal CLI share this exact allowlist at their clone boundary.
describe('command outcome serialization', () => {
  it('carries an amend target across the worker clone into closed diagnostic tags', () => {
    const amendTarget = { orderType: 'stop_market', reduceOnly: false, market: 'builderPerp' };
    const source = { message: 'not sent', outcome: 'notSent', amendTarget: { ...amendTarget, symbol: 'X' } };
    const restored = deserializeCommandError(structuredClone(serializeCommandError(source)));
    expect(restored.amendTarget).toEqual(amendTarget);
    expect(classifiedError(restored)?.amendTarget).toEqual(amendTarget);
    expect(exchangeErrorTags(restored)).toMatchObject({
      amend_order_type: 'stop_market',
      amend_reduce_only: 'false',
      amend_market: 'builderPerp',
    });
    expect(exchangeErrorTags({ amendTarget: { ...amendTarget, market: 'BTC-PERP' } })).not.toHaveProperty('amend_market');
  });

  it('preserves the terminal route cause through worker cloning and diagnostic tags', () => {
    const detail = { kind: 'unsupported', causeCode: 'UNSUPPORTED_VENUE_ROUTE' };
    const restored = deserializeCommandError(structuredClone(serializeCommandError({ message: 'route refused', ...detail })));
    expect(classifiedError(restored)).toMatchObject(detail);
    expect(engineEventClassified({ code: 'request.failed', fields: detail })).toMatchObject(detail);
    expect(exchangeErrorTags(restored)).toMatchObject({ cause_code: 'UNSUPPORTED_VENUE_ROUTE' });
  });

  // TEALSTREET-NEXT-ERT: Bybit's code-less private auth refusals reach Sentry as a closed reading.
  it('tags how the engine read a code-less auth refusal, and only its closed readings', () => {
    const lapsed = { code: 'stream.unavailable', fields: { authRefusal: 'lapsed' } };
    expect(engineEventClassified(lapsed)).toEqual({ authRefusal: 'lapsed' });
    expect(exchangeErrorTags(engineEventClassified(lapsed))).toEqual({ auth_refusal: 'lapsed' });
    const invalid = { code: 'auth.rejected', fields: { authRefusal: 'keyInvalid', kind: 'authInvalid' } };
    expect(exchangeErrorTags(engineEventClassified(invalid))).toMatchObject({
      auth_refusal: 'keyInvalid',
      error_kind: 'authInvalid',
    });
    expect(exchangeErrorTags(classifiedError({ authRefusal: 'unrecognised' }))).toEqual({ auth_refusal: 'unrecognised' });
    expect(classifiedError({ authRefusal: 'Params Error' })).toBeUndefined();
    expect(exchangeErrorTags({ authRefusal: 'API key is invalid.' })).toEqual({});
  });

  // TEALSTREET-NEXT-FAY: ApeX Omni's code-less socket auth refusals carry a reading and no kind.
  it('tags ApeX login refusals without classifying the key', () => {
    for (const authRefusal of ['loginRefused', 'notLoggedIn']) {
      const event = { code: 'auth.rejected', fields: { authRefusal } };
      expect(engineEventClassified(event)).toEqual({ authRefusal });
      expect(exchangeErrorTags(engineEventClassified(event))).toEqual({ auth_refusal: authRefusal });
    }
    expect(classifiedError({ authRefusal: 'Auth not allowed' })).toBeUndefined();
    expect(classifiedError({ authRefusal: 'login authority err' })).toBeUndefined();
  });

  it('preserves reporting state through the shared worker and CLI allowlist', () => {
    const original = new Error('reported');
    markErrorReported(original);
    expect(original).toHaveProperty('errorReported', true);
    expect(isErrorReported(original)).toBe(true);
    const restored = deserializeCommandError(structuredClone(serializeCommandError(original)));
    expect(restored).toHaveProperty('errorReported', true);
    expect(isErrorReported(restored)).toBe(true);
  });

  it('records frozen-error reporting without replacing or mutating its command outcome', () => {
    const original = Object.freeze(
      Object.assign(new Error('interrupted'), {
        outcome: 'unknown',
        clientOrderIds: ['requested'],
        actualClientOrderIds: ['actual'],
        partialOrderIds: ['accepted'],
      }),
    );
    markErrorReported(original);
    expect(original).not.toHaveProperty('errorReported');
    expect(isErrorReported(original)).toBe(true);
    expect(serializeCommandError(original)).toMatchObject({
      errorReported: true,
      outcome: 'unknown',
      clientOrderIds: ['requested'],
      actualClientOrderIds: ['actual'],
      partialOrderIds: ['accepted'],
    });
    expect(isErrorReported(new Error('interrupted'))).toBe(false);
    expect(serializeCommandError({ message: 'unreported', errorReported: 'true' })).toEqual({ message: 'unreported' });
    expect(serializeCommandError({ message: 'unreported', errorReported: false })).toEqual({
      message: 'unreported',
      errorReported: false,
    });
  });

  it('keeps primitive failures out of the reporting ledger', () => {
    for (const value of ['same text', undefined, null, 1]) {
      markErrorReported(value);
      expect(isErrorReported(value)).toBe(false);
    }
  });
  it.each(['ENGINE_DEAD', 'COMMAND_TIMEOUT', 'ENGINE_DISPOSED'])(
    'round trips %s attribution through structured clone',
    (code) => {
      const error = Object.assign(new Error('Write interrupted'), {
        name: 'InterruptedCommandError',
        code,
        command: 'placeOrders',
        timeoutMs: 120000,
        outcome: 'unknown',
        clientOrderId: 'caller-a',
        clientOrderIds: ['caller-a', 'caller-b'],
        request: { secret: 'must not cross' },
        cause: new Error('internal'),
      });
      const details = serializeCommandError(error);
      const restored = deserializeCommandError(structuredClone(details));
      expect(restored).toBeInstanceOf(Error);
      expect(restored).toMatchObject({
        message: 'Write interrupted',
        name: 'InterruptedCommandError',
        code,
        command: 'placeOrders',
        timeoutMs: 120000,
        outcome: 'unknown',
        clientOrderId: 'caller-a',
        clientOrderIds: ['caller-a', 'caller-b'],
      });
      expect(restored).not.toHaveProperty('request');
      expect(restored).not.toHaveProperty('cause');
      expect(details.clientOrderIds).not.toBe(error.clientOrderIds);
    },
  );

  it('retains known partial failure receipts without inventing an unknown outcome', () => {
    const error = Object.assign(new Error('Second order refused'), {
      code: 400,
      command: 'placeOrders',
      partialOrderIds: ['venue-accepted'],
      partialOrderCount: 1,
      totalOrderCount: 2,
      failedOrderIndex: 1,
    });
    const restored = deserializeCommandError(structuredClone(serializeCommandError(error)));
    expect(restored).toMatchObject({
      message: error.message,
      code: 400,
      command: 'placeOrders',
      partialOrderIds: ['venue-accepted'],
      partialOrderCount: 1,
      totalOrderCount: 2,
      failedOrderIndex: 1,
    });
    expect(restored).not.toHaveProperty('outcome');
    expect(restored).not.toHaveProperty('clientOrderId');
    expect(restored.partialOrderIds).not.toBe(error.partialOrderIds);
  });

  it('copies actual receipts without conflating requested IDs or numeric identity namespaces', () => {
    const error = Object.assign(new Error('Interrupted'), {
      receiptKey: 'host-session:7',
      commandId: 7,
      clientOrderId: 'requested-parent',
      clientOrderIds: ['requested-parent'],
      actualClientOrderIds: ['selected-parent', 'generated-child'],
      orderIdentities: [
        { symbol: 'BTCUSDT', kind: 'clientOrderId', identity: 'selected-parent', raw: { secret: 'excluded' } },
        { symbol: 'BTCUSDT', kind: 'clientOrderId', identity: 'generated-child' },
        { symbol: 'ETHUSDT', kind: 'clientOrderIndex', identity: '9007199254740993' },
        { symbol: 'BTCUSDT', kind: 'orderCode', identity: '00000000000000000017' },
      ],
    });
    const details = serializeCommandError(error);
    const restored = deserializeCommandError(structuredClone(details));
    expect(restored).toMatchObject({
      receiptKey: 'host-session:7',
      commandId: 7,
      clientOrderId: 'requested-parent',
      clientOrderIds: ['requested-parent'],
      actualClientOrderIds: ['selected-parent', 'generated-child'],
      orderIdentities: [
        { symbol: 'BTCUSDT', kind: 'clientOrderId', identity: 'selected-parent' },
        { symbol: 'BTCUSDT', kind: 'clientOrderId', identity: 'generated-child' },
        { symbol: 'ETHUSDT', kind: 'clientOrderIndex', identity: '9007199254740993' },
        { symbol: 'BTCUSDT', kind: 'orderCode', identity: '00000000000000000017' },
      ],
    });
    expect(details.actualClientOrderIds).not.toBe(error.actualClientOrderIds);
    expect(details.orderIdentities).not.toBe(error.orderIdentities);
    expect(details.orderIdentities?.[0]).not.toBe(error.orderIdentities[0]);
    expect(details.orderIdentities?.[0]).not.toHaveProperty('raw');
    error.orderIdentities[0].identity = 'mutated';
    expect(details.orderIdentities?.[0].identity).toBe('selected-parent');
  });

  it.each([
    { receipts: [{ symbol: 'BTCUSDT', kind: 'clientOrderIndex', identity: 9007199254740992 }] },
    { receipts: [{ symbol: 'BTCUSDT', kind: 'nonce', identity: 'secret-nonce' }] },
    { receipts: [{ symbol: 123, kind: 'clientOrderId', identity: 'actual' }] },
    { receipts: [null] },
  ])('drops malformed receipt arrays without fabricating identities', ({ receipts }) => {
    expect(
      serializeCommandError({
        message: 'Interrupted',
        orderIdentities: receipts,
        commandId: Number.MAX_SAFE_INTEGER + 1,
        actualClientOrderIds: ['valid', 123],
        receiptKey: 123,
      }),
    ).toEqual({ message: 'Interrupted' });
  });

  it('drops invalid metadata and does not coerce mixed identity arrays or unsafe counts', () => {
    expect(
      serializeCommandError({
        message: 'Rejected',
        name: 1,
        code: NaN,
        command: {},
        timeoutMs: Infinity,
        outcome: 'success',
        clientOrderId: 123,
        clientOrderIds: ['valid', 1],
        partialOrderIds: [null],
        partialOrderCount: -1,
        totalOrderCount: Number.MAX_SAFE_INTEGER + 1,
        failedOrderIndex: 0.5,
        arbitrary: () => {},
      }),
    ).toEqual({ message: 'Rejected' });
    expect(serializeCommandError({ message: 'Bad timeout', timeoutMs: 2147483648 })).toEqual({
      message: 'Bad timeout',
    });
  });

  it('preserves plain failures and read interruption without adding write uncertainty', () => {
    expect(serializeCommandError('plain failure')).toEqual({ message: 'plain failure' });
    expect(serializeCommandError(null)).toEqual({ message: 'null' });
    const error = Object.assign(new Error('Read interrupted'), { code: 'ENGINE_DISPOSED', command: 'fetchOHLCV' });
    expect(serializeCommandError(error)).not.toHaveProperty('outcome');
  });

  it('carries a classified venue failure across the worker boundary', () => {
    const error = Object.assign(new Error('Margin is insufficient.'), {
      kind: 'rejected',
      outcome: 'rejected',
      venueCode: '-2019',
      venueMessage: 'Margin is insufficient.',
      retryAfterMs: 1000,
    });
    const restored = deserializeCommandError(serializeCommandError(error));
    expect(restored).toMatchObject({
      message: 'Margin is insufficient.',
      kind: 'rejected',
      outcome: 'rejected',
      venueCode: '-2019',
      venueMessage: 'Margin is insufficient.',
      retryAfterMs: 1000,
    });
    expect(exchangeErrorCategory(restored)).toBe('order_rejected');
    expect(serializeCommandError({ message: 'x', kind: 'bogus', outcome: 'maybe', retryAfterMs: -1 })).toEqual({
      message: 'x',
    });
  });

  it('carries what a refused protective edit left the position with, and nothing else', async () => {
    const { ExchangeError } = await import('@tealstreet/safe-cex-wasm/host');
    for (const protection of ['restored', 'unprotected'] as const) {
      const error = new ExchangeError('Your BTCUSDT stop is unchanged', { message: 'x', kind: 'rejected', protection });
      expect(error.protection).toBe(protection);
      expect(deserializeCommandError(serializeCommandError(error))).toMatchObject({ protection });
    }
    expect(new ExchangeError('x', { message: 'x', protection: 'maybe' as never }).protection).toBeUndefined();
    expect(serializeCommandError({ message: 'x', protection: 'maybe' })).toEqual({ message: 'x' });
  });

  it('maps each classified kind onto the health categories and leaves unclassified errors to text', () => {
    expect(exchangeErrorCategory({ kind: 'authExpired' })).toBe('auth_expired');
    expect(exchangeErrorCategory({ kind: 'venueUnavailable' })).toBe('exchange_down');
    expect(exchangeErrorCategory({ kind: 'insufficientBalance' })).toBe('insufficient_balance');
    expect(exchangeErrorCategory(new Error('plain'))).toBeUndefined();
  });
});

describe('exchange error tags', () => {
  it('tags only the closed set of classified fields', () => {
    expect(
      exchangeErrorTags(
        Object.assign(new Error('rejected key'), { kind: 'authInvalid', outcome: 'rejected', venueCode: '10003' }),
      ),
    ).toEqual({ error_kind: 'authInvalid', error_category: 'auth_invalid', error_outcome: 'rejected', venue_code: '10003' });
    expect(exchangeErrorTags(Object.assign(new Error('Margin is insufficient.'), { kind: 'insufficientBalance' }))).toEqual({
      error_kind: 'insufficientBalance',
      error_category: 'insufficient_balance',
    });
    expect(exchangeErrorTags(Object.assign(new Error('x'), { kind: 'made-up', venueCode: 'has spaces and more' }))).toEqual({});
    expect(exchangeErrorTags('plain text')).toEqual({});
  });
});


it('keeps a closed native history cause separately from the venue code through worker serialization', () => {
  const error = Object.assign(new Error('history refused'), {
    kind: 'rateLimited', causeCode: 'HISTORY_RATE_LIMITED', venueCode: '100410',
  });
  expect(deserializeCommandError(JSON.parse(JSON.stringify(serializeCommandError(error))))).toMatchObject({
    message: 'history refused', kind: 'rateLimited', causeCode: 'HISTORY_RATE_LIMITED', venueCode: '100410',
  });
  expect(serializeCommandError({ message: 'bad cause', causeCode: 'https://signed?secret' }))
    .not.toHaveProperty('causeCode');
});

it('keeps closed history row evidence through worker serialization without extra properties', () => {
  const error = Object.assign(new Error('invalid row'), {
    kind: 'internal', causeCode: 'HISTORY_DECODE',
    historyDecode: { schema: 'bitgetClassicOrders', reason: 'quantity', raw: 'must not cross' },
  });
  const serialized = serializeCommandError(error);
  expect(serialized).toHaveProperty('historyDecode', { schema: 'bitgetClassicOrders', reason: 'quantity' });
  expect(deserializeCommandError(structuredClone(serialized))).toHaveProperty('historyDecode', { schema: 'bitgetClassicOrders', reason: 'quantity' });
});


describe('closed history diagnostic tags', () => {
  it.each([
    'ORDER_GONE',
    'STALE_NONCE',
    'ORDER_FENCED',
    'PROTECTIVE_AMEND_REFUSED',
    'REDUCE_ONLY_NO_POSITION',
    'POST_ONLY_WOULD_TAKE',
    'HISTORY_RATE_LIMITED',
    'HISTORY_AUTH_INVALID',
    'HISTORY_AUTH_PERMISSION',
    'HISTORY_INVALID_PARAMS',
    'HISTORY_VENUE_ERROR',
    'HISTORY_HTTP_ERROR',
    'HISTORY_DECODE',
    'HISTORY_CURSOR_STALLED',
    'HISTORY_PAGE_LIMIT',
    'HISTORY_WINDOW_MISMATCH',
    'HISTORY_NETWORK',
    'HISTORY_TIMEOUT',
  ])('keeps the native cause %s', (causeCode) => {
    expect(exchangeErrorTags({ causeCode })).toEqual({ cause_code: causeCode });
  });

  it('copies only closed schema/reason tags, even when the original row is attached', () => {
    expect(
      exchangeErrorTags({
        causeCode: 'HISTORY_DECODE',
        historyDecode: {
          schema: 'krakenOrders',
          reason: 'filledQuantityExceedsQuantity',
          row: { uid: 'private-row', quantity: 123 },
        },
      }),
    ).toEqual({
      cause_code: 'HISTORY_DECODE',
      history_schema: 'krakenOrders',
      history_reason: 'filledQuantityExceedsQuantity',
    });
  });

  it.each(['PRIVATE_ROW_123', 'HISTORY_SECRET_AMOUNT_123', 'HISTORY_DECODE extra', 123, null])(
    'drops unknown causes %s',
    (causeCode) => {
      expect(exchangeErrorTags({ causeCode })).toEqual({});
    },
  );

  it.each([
    { schema: 'private-row', reason: 'quantity' },
    { schema: 'krakenOrders', reason: 'private-amount' },
    { schema: 'krakenOrders' },
    ['krakenOrders', 'quantity'],
    null,
  ])('drops malformed history details %j', (historyDecode) => {
    expect(exchangeErrorTags({ causeCode: 'HISTORY_DECODE', historyDecode })).toEqual({ cause_code: 'HISTORY_DECODE' });
  });

  it('ignores throwing diagnostic getters without losing ordinary classification', () => {
    const error = {
      kind: 'internal',
      get historyDecode() {
        throw new Error('private-row');
      },
    };
    expect(exchangeErrorTags(error)).toEqual({ error_kind: 'internal', error_category: 'unknown' });
    expect(
      exchangeErrorTags({
        get causeCode() {
          throw new Error('private-row');
        },
      }),
    ).toEqual({});
  });
});

it('preserves a closed settled-write command through worker classification and Sentry tags', () => {
  for (const command of ['placeOrders', 'cancelOrders', 'cancelOrdersWithSymbols', 'amendOrder',
    'amendOrderWithSymbol', 'cancelSymbolOrders', 'setLeverage', 'setMarginType', 'setPositionMode',
    'setStpMode', 'setAccountTier', 'scheduleCancel']) {
    const error = Object.assign(new Error('Order does not exist'), {
      command, kind: 'rejected', venueCode: '51400',
    });
    const restored = deserializeCommandError(structuredClone(serializeCommandError(error)));
    expect(exchangeErrorTags(classifiedError(restored))).toEqual({
      error_kind: 'rejected', error_category: 'order_rejected', venue_code: '51400', error_command: command,
    });
  }
});

// TEALSTREET-NEXT-F3T: a read that hit the host's 120 s command wait reported no action at all.
it('names a failed read command through worker classification and Sentry tags, apart from writes', () => {
  const timeout = Object.assign(new Error('This action timed out after 120000 ms'), {
    name: 'CommandTimeoutError', code: 'COMMAND_TIMEOUT', command: 'fetchOrderHistory', timeoutMs: 120000,
  });
  const restored = deserializeCommandError(structuredClone(serializeCommandError(timeout)));
  const classified = classifiedError(restored);
  expect(classified).toEqual({ readCommand: 'fetchOrderHistory' });
  expect(exchangeErrorTags(classified)).toEqual({ error_read_command: 'fetchOrderHistory' });
  expect(exchangeErrorTags(restored)).toEqual({ error_read_command: 'fetchOrderHistory' });
  // A write keeps its own tag and never doubles as a read.
  expect(exchangeErrorTags({ command: 'placeOrders' })).toEqual({ error_command: 'placeOrders' });
  for (const command of ['fetchOHLCV', 'PRIVATE_COMMAND_CANARY', 'subscribeCandles', {}, 7]) {
    expect(classifiedError({ command })).toBeUndefined();
    expect(exchangeErrorTags({ readCommand: command })).not.toHaveProperty('error_read_command');
  }
});

it('never copies arbitrary command text into classified error tags', () => {
  for (const command of ['apiKey=PRIVATE_COMMAND_CANARY', 'https://signed?secret=PRIVATE_COMMAND_CANARY',
    'fetchOHLCV', '__proto__', {}, 123]) {
    const error = { kind: 'rejected', command };
    expect(classifiedError(error)).not.toHaveProperty('command');
    expect(exchangeErrorTags(error)).not.toHaveProperty('error_command');
  }
});

it('keeps a protective edit refusal through worker and event classification', () => {
  const error = {
    message: 'Refresh and check your open orders',
    kind: 'invalidInput',
    outcome: 'notSent',
    causeCode: 'PROTECTIVE_AMEND_REFUSED',
  };
  const serialized = serializeCommandError(error);
  expect(classifiedError(deserializeCommandError(structuredClone(serialized)))).toMatchObject({
    kind: 'invalidInput',
    outcome: 'notSent',
    causeCode: 'PROTECTIVE_AMEND_REFUSED',
  });
  expect(engineEventClassified({ code: 'order.rejected', fields: error })).toMatchObject({
    kind: 'invalidInput',
    outcome: 'notSent',
    causeCode: 'PROTECTIVE_AMEND_REFUSED',
  });
});

it.each(['REDUCE_ONLY_NO_POSITION', 'POST_ONLY_WOULD_TAKE'] as const)('keeps %s through the worker and public error event', (causeCode) => {
  const error = { message: 'localized venue text', kind: 'rejected', outcome: 'rejected', causeCode };
  const serialized = serializeCommandError(error);
  expect(classifiedError(serialized)).toMatchObject({ kind: 'rejected', outcome: 'rejected', causeCode });
  expect(engineEventClassified({ code: 'order.rejected', fields: { causeCode } })).toEqual({ causeCode });
  expect(classifiedError({ causeCode: 'UNRECOGNIZED_CODE' })).toBeUndefined();
});
