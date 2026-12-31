// Only literal API vocabulary survives; opaque path segments, queries and origins never do.
const SEGMENTS = new Set(('api v1 v2 v3 v4 v5 fapi dapi sapi openApi swap spot market public private account trade orders order positions position balance balances wallet instruments-info tickers realtime list info all wallet-balance fee-rate config funds assets time order-history cancel-all account-info batch instruments pending-algo asset orders-pending orders-tpsl-pending orders-algo-pending margin-mode position-mode batch-leverage-info').split(' '));
const METHODS = new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS']);

/** Closed labels only: never stringify a provider error, its config or nested cause. */
export function transportFailureMessage(error) {
  let cause = 'unknown';
  try {
    // Never invoke error accessors. Descriptor traps can reenter, so callers
    // recheck resource liveness before publishing the resulting closed label.
    const own = (key) => Object.getOwnPropertyDescriptor(error, key)?.value;
    let name = own('name');
    if (name === undefined && error instanceof TypeError) name = 'TypeError';
    if (name === undefined && typeof DOMException === 'function' && error instanceof DOMException)
      name = Object.getOwnPropertyDescriptor(DOMException.prototype, 'name').get.call(error);
    // The SDK engine transport's deadline aborts a sent request with `HttpPreparationError('timedOut')`.
    if (name === undefined && own('code') === 'HTTP_PREPARATION_TIMED_OUT') name = 'TimeoutError';
    switch (name) {
      case 'TradeTunnelTimeoutError': case 'TradeTunnelReadinessError': case 'TimeoutError': cause = 'timeout'; break;
      case 'TradeTunnelCanceledError': case 'AbortError': cause = 'aborted'; break;
      case 'TradeTunnelDisposedError': cause = 'disposed'; break;
      case 'TradeTunnelResponseDecodeError': cause = 'response-decode'; break;
      case 'UnsupportedVenueRouteError':
        if (own('code') === 'UNSUPPORTED_VENUE_ROUTE') cause = 'unsupported-venue-route';
        break;
      case 'TradeTunnelError':
        cause = own('originalError') === 'TradeTunnel connection lost, reconnecting...' ? 'disconnect' : 'tunnel';
        break;
      case 'TypeError': {
        const message = own('message');
        // Chromium appends the unreachable host: "Failed to fetch (api.example.com)".
        if (typeof message === 'string' && (/^Failed to fetch(?: \([^()]*\))?$/.test(message)
          || message === 'fetch failed' || message === 'Load failed'
          || message === 'NetworkError when attempting to fetch resource.')) cause = 'direct-fetch';
      }
    }
  } catch { /* Hostile descriptors and foreign errors disclose no caller text. */ }
  return `HTTP transport request failed (cause: ${cause})`;
}

/** Only the SDK transport's own mark, set on the proxy edge's exact refusal: nothing was forwarded. */
export function proxyRefusedBeforeForwarding(error) {
  try { return Object.getOwnPropertyDescriptor(error, 'code')?.value === 'PROXY_AUTHORIZATION_REFUSED'; }
  catch { return false; }
}


// Encoded class names survive the canonical SyntaxError text scrub without an exemption.
const ERROR_NAMES = new Map([
  ['Error', 'error'], ['TypeError', 'type_error'], ['SyntaxError', 'syntax_error'], ['RangeError', 'range_error'],
  ['URIError', 'uri_error'], ['ReferenceError', 'reference_error'], ['EvalError', 'eval_error'],
  ['AbortError', 'abort_error'], ['TimeoutError', 'timeout_error'], ['ProxyTokenUnavailableError', 'proxy_token_unavailable'],
  ['TradeTunnelTimeoutError', 'tunnel_timeout'], ['TradeTunnelReadinessError', 'tunnel_readiness'],
  ['TradeTunnelCanceledError', 'tunnel_canceled'], ['TradeTunnelDisposedError', 'tunnel_disposed'],
  ['UnsupportedVenueRouteError', 'unsupported_venue_route'],
  ['TradeTunnelResponseDecodeError', 'tunnel_response_decode'], ['TradeTunnelError', 'tunnel_error'],
]);
/** A finite class label; never call provider accessors or stringify a cause. */
export function failureErrorName(error) {
  try {
    const name = Object.getOwnPropertyDescriptor(error, 'name');
    if (name) return ERROR_NAMES.get(name.value) ?? 'other';
    if (typeof DOMException === 'function' && error instanceof DOMException) {
      const value = Object.getOwnPropertyDescriptor(DOMException.prototype, 'name').get.call(error);
      return ERROR_NAMES.get(value) ?? 'other';
    }
    for (const Class of [SyntaxError, TypeError, RangeError, URIError, ReferenceError, EvalError, Error])
      if (error instanceof Class) return ERROR_NAMES.get(Class.name);
  } catch { /* Foreign objects disclose no caller text. */ }
  return 'other';
}

export function requestFailureFields(packet) {
  let path = '/:unknown';
  try {
    const parts = new URL(packet.url).pathname.split('/').filter(Boolean);
    path = '/' + parts.slice(0, 8).map((part) => SEGMENTS.has(part) ? part : ':segment').join('/');
    if (parts.length > 8) path += '/:more';
    if (path.length > 160) path = '/:more';
  } catch { /* Invalid URLs disclose no caller text. */ }
  return { method: METHODS.has(packet.method) ? packet.method : 'OTHER', path };
}

// Credential-shaped values: long opaque runs (hex signatures, base64 keys, tokens),
// long digit runs (nonces, account and key indices), URL userinfo, bearer values and
// assignments to any secret-named key (quoted or camelCase) and quoted values.
const SECRET_KEY = /[\w-]*(?:authori[sz]ation|auth|signature|sign|key|secret|token|nonce|passphrase|password|pwd|credential|session|cookie)[\w-]*/.source;
const SECRET_ASSIGNMENT = new RegExp(`(["']?${SECRET_KEY}["']?)(\\s*[:=]\\s*)(?:bearer\\s+)?["']?[^\\s,;&)"'}]+`, 'gi');
// Platforms echo offending values in quotes, e.g. an invalid header value.
const QUOTED_VALUE = /(["'])(?=[^"'\s]*\d|[^"'\s]{12})[^"'\s]+\1/g;
const BEARER = /\bbearer\s+[^\s,;&)"'}]+/gi;
const USERINFO = /\/\/[^\s/@]*@/g;
// A run needs a digit unless very long, so API words and paths survive; `/` splits runs.
const OPAQUE_RUN = /(?=[A-Za-z+_-]*\d)[A-Za-z0-9+_-]{24,}={0,2}|[A-Za-z0-9+_-]{40,}={0,2}/g;
const DIGIT_RUN = /\d{5,}/g;
// Our own and platform error classes; any other own `name` is reported as a plain Error.
const CLASS_NAME = /^[A-Z][A-Za-z]{0,47}(?:Error|Refusal|Exception)$/;

/**
 * The bind/preparation error's class and a redacted, bounded message for the
 * reported refusal. Never invokes accessors; anything unreadable yields undefined.
 */
export function preparationDetail(error) {
  try {
    if (!error || typeof error !== 'object') return undefined;
    const own = (key) => Object.getOwnPropertyDescriptor(error, key)?.value;
    let name = own('name');
    if (typeof name !== 'string') {
      name = undefined;
      for (const Class of [SyntaxError, TypeError, RangeError, URIError, ReferenceError, EvalError, Error])
        if (error instanceof Class) { name = Class.name; break; }
    }
    if (!name || !CLASS_NAME.test(name)) name = 'Error';
    let message = own('message');
    message = typeof message === 'string' ? message.slice(0, 1_000) : '';
    message = message
      .replace(/[\u0000-\u001f\u007f-\uffff]+/g, ' ')
      .replace(USERINFO, '//:redacted@')
      .replace(/\?\S*/g, '?:query')
      .replace(BEARER, 'Bearer :redacted')
      .replace(SECRET_ASSIGNMENT, '$1$2:redacted')
      .replace(QUOTED_VALUE, ':redacted')
      .replace(OPAQUE_RUN, ':redacted')
      .replace(DIGIT_RUN, ':n')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 160);
    return message ? `${name}: ${message}` : name;
  } catch { return undefined; }
}
