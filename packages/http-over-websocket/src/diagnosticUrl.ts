// A webhook URL's last segment is its secret (REALTIME_EVENTS_v1 §13.3, TEAL-656): plain,
// JSON-escaped or percent-encoded slashes, any case, escapes inside the secret included. The
// webhook id before it is kept; one exposed only by decoding redacts the whole string.
const HOOK_SECRET = /((?:\/|\\\/|%2F)hooks(?:\/|\\\/|%2F)v1(?:\/|\\\/|%2F)[^/\\%\s?#"'<>`]+(?:\/|\\\/|%2F))(?:%(?!2F)[0-9A-F]{2}|[^/\\%\s?#&"'<>`])+/gi;

/** Replaces a webhook URL's secret segment; every diagnostic sink applies it. */
export const redactHookSecrets = (text: string): string => text.replace(HOOK_SECRET, '$1[REDACTED]');

/** Diagnostic context only: the original signed URL must remain unchanged on the wire. */
export const diagnosticUrl = (url: string): string => redactEncodedHookSecrets(projectDiagnosticUrl(url));

/** A projection keeps path escapes: a webhook path visible only once decoded is shown decoded and redacted. */
const redactEncodedHookSecrets = (projected: string): string => {
  let layer = projected;
  for (let depth = 0; depth < 4; depth++) {
    const redacted = redactHookSecrets(layer);
    if (redacted !== layer) return redacted;
    let decoded: string;
    try {
      decoded = decodeURIComponent(layer);
    } catch {
      return projected;
    }
    if (decoded === layer) return projected;
    layer = decoded;
  }
  return redactHookSecrets(layer) !== layer ? redactHookSecrets(layer) : projected;
};

const projectDiagnosticUrl = (url: string): string => {
  if (typeof url !== 'string') return '[invalid URL]';
  try {
    const parsed = new URL(url);
    // Blob pathname already embeds its source URL; project that URL only once.
    const source = parsed.protocol === 'blob:' ? new URL(parsed.pathname) : parsed;
    if (
      parsed.protocol === 'blob:' &&
      (parsed.origin === 'null' || source.origin === 'null' ||
        (source.protocol !== 'http:' && source.protocol !== 'https:') ||
        source.username !== '' || source.password !== '')
    ) return '[invalid URL]';
    source.username = '';
    source.password = '';
    return `${source.origin}${source.pathname}`;
  } catch {
    return url.startsWith('/') && !url.startsWith('//') ? url.split(/[?#]/, 1)[0] : '[invalid URL]';
  }
};

const stripLiteralUrlQueries = (message: string): string =>
  message.replace(/(?:https?|wss?):\/\/[^\s<>"'`]+|\/[^\s<>"'`?#]*\?[^\s<>"'`]+/gi, (url) => {
    const suffix = url.match(/[)\]},;.!]+$/)?.[0] ?? '';
    return diagnosticUrl(url.slice(0, url.length - suffix.length)) + suffix;
  });

/** Covers relative, escaped and encoded upstream diagnostics as well as literal URLs. */
export const stripDiagnosticUrlQueries = (message: string): string =>
  stripLiteralUrlQueries(redactDiagnosticSecrets(stripLiteralUrlQueries(message)));

const REDACTED = '[REDACTED]';
const MAX_DECODE_DEPTH = 4;

const decodeDiagnosticLayer = (text: string): string =>
  text
    .replace(/&#([0-9]+);?|&#x([0-9a-f]+);?|&(quot|apos|lt|gt|amp);/gi, (_, decimal, hex, named) => {
      if (named)
        return ({ quot: '"', apos: "'", lt: '<', gt: '>', amp: '&' } as Record<string, string>)[named.toLowerCase()];
      const point = parseInt(decimal ?? hex, decimal ? 10 : 16);
      return point > 0 && point <= 0x10ffff ? String.fromCodePoint(point) : '\uFFFD';
    })
    .replace(
      /\\(?:u([0-9a-f]{4})|x([0-9a-f]{2})|(["'\\/]))/gi,
      (_, unicode, hex, escaped) => escaped ?? String.fromCharCode(parseInt(unicode ?? hex, 16)),
    )
    .replace(/(?:%[0-9a-f]{2})+/gi, (encoded) => {
      try {
        return decodeURIComponent(encoded);
      } catch {
        return encoded.replace(/%([0-9a-f]{2})/gi, (_, hex) => String.fromCharCode(parseInt(hex, 16)));
      }
    });

// Short names that mean a credential only as the whole name of a parameter or field.
const SHORT_SECRET_NAME =
  /^(?:pass|passwd|pwd|pw|passcode|pin|otp|totp|creds?|credentials?|bearer|jwt|hmac|seed|mnemonic|privkey|pkey|[as]k)$/;

/** `normalized` is the name in lowercase without separators. */
export const isShortSecretName = (normalized: string): boolean => SHORT_SECRET_NAME.test(normalized);

export const isDiagnosticSecretKey = (key: string, includeAuthTiming = false): boolean => {
  let decoded = key;
  for (let depth = 0; depth < MAX_DECODE_DEPTH; depth++) {
    const next = decodeDiagnosticLayer(decoded);
    if (next === decoded) break;
    decoded = next;
  }
  if (decodeDiagnosticLayer(decoded) !== decoded || /[%\\]/.test(decoded)) return true;
  const normalized = decoded.replace(/[^a-z0-9]/gi, '').toLowerCase();
  return (
    /^(?:key|sign|sig|auth|session|.*(?:api|access)sign)$/.test(normalized) ||
    isShortSecretName(normalized) ||
    /^(?:sub)?accountid$/.test(normalized) ||
    /apikey|secret|password|passphrase|privatekey|accesskey|token|signature|authorization|listenkey|cookie/.test(
      normalized,
    ) ||
    (includeAuthTiming &&
      /^(?:timestamp|recvwindow|nonce|expires|expiry|expiration|validuntil|requesttime|reqtime)$|timestamp$/.test(
        normalized,
      ))
  );
};

/**
 * Text kept before a cut credential role (TEALSTREET-NEXT-E48) must be plainly free of
 * values: ASCII words of at most 15 letters (lowercase hyphen- or underscore-joined words of
 * at most 3 parts and 32 characters, so `private-uninitialized`), numbers of at most 8 digits in all
 * (so `0.0123`), a market symbol (`1000PEPEUSDT`, `BTC-PERP`), a listed contraction (`can't`), a lone `-`,
 * and `[tag]` tokens such as `[lighter-robinhood]`. Anything else fails and the caller redacts the
 * whole string as before: other mixed letters and digits, other uppercase joined words,
 * paths, other apostrophes, assignments, quotes, `%` escapes, hex/base64 runs,
 * JWTs, markers, non-ASCII lookalikes, and joined words with a credential part
 * (`X-CH-SIGN`). Fail closed: a kept prefix is the only text the cut can leak.
 */
// A joined word is capped at 3 parts and 32 characters: a longer one is passphrase-shaped.
const PLAIN_WORD = /^(?:[A-Za-z]{1,15}|[a-z]{1,15}(?:[-_][a-z]{1,15}){1,2})$/;
const CREDENTIAL_PART =
  /^(?:sign|signature|sig|key|apikey|token|passphrase|password|passwd|pwd|pass|secret|auth|authorization|authentication|session|timestamp|cookie|nonce|jwt|hmac|seed|mnemonic|proof|challenge|credential|credentials|bearer|otp|pin|pw|passcode|creds|totp|privkey|pkey)$/;
const CREDENTIAL_SUBSTRING =
  /apikey|listenkey|privatekey|accesskey|passphrase|password|secret|signature|(?<!un)authori[sz]|authent|credential|mnemonic|token|session|cookie|jwt|hmac|apisign|accesssign|kcapi|okaccess|xbapi|xmbx/;
const credentialPart = (word: string): boolean =>
  word
    .replace(/([a-z])([A-Z])/g, '$1 $2')
    .split(/[-_\s]/)
    .some((part) => CREDENTIAL_PART.test(part.toLowerCase()));
// A credential word anywhere in the kept text is a label without a separator: its value
// follows it, so the word fails (Review A @4d97f26f). Parts split on -, _ and camelCase,
// and the whole word is also matched with - and _ stripped, the normalisation the key
// matchers use, so `j-w-t` and `se-cret` count (Review A @06ad470d).
const isCredentialWord = (word: string): boolean => {
  const joined = word.toLowerCase().replace(/[-_]/g, '');
  return (
    CREDENTIAL_SUBSTRING.test(word.toLowerCase()) ||
    CREDENTIAL_SUBSTRING.test(joined) ||
    CREDENTIAL_PART.test(joined) ||
    credentialPart(word)
  );
};
const isShapedWord = (word: string): boolean => PLAIN_WORD.test(word) && word.length <= 32;
const isPlainWord = (word: string): boolean => isShapedWord(word) && !isCredentialWord(word);
// Only a quote currency or contract suffix makes it a market, and only a 10, 100, 1000... multiplier may
// carry digits, so the base holds no more than a plain word could.
const MARKET_SYMBOL = /^(?:10{1,6})?([A-Z]{2,10})[-_/]?(?:USDT|USDC|USD|PERP)(?:-(?:SWAP|PERP))?$/;
const isMarketSymbol = (word: string): boolean => {
  const base = MARKET_SYMBOL.exec(word)?.[1];
  return base !== undefined && !isCredentialWord(base) && !isCredentialWord(word);
};
const isPlainNumber = (word: string): boolean => /^\d+(?:\.\d+)?$/.test(word) && word.replace('.', '').length <= 8;
const CONTRACTION = /^(?:ca|wo|do|did|does|is|are|was|were|has|have|had|could|would|should)n['’]t$/i;
// A credential word is prose, not a label, when every word after it to the end of the
// prefix is one of these (bare punctuation skipped), and there is at least one:
// `API key is invalid (`. The run does not stop at punctuation: `password is: <value>`
// would then judge the value alone (Review A @f831ee80). Checking only the next word
// would keep `password is hunter2`'s value.
const CREDENTIAL_PROSE = new Set([
  'is', 'was', 'are', 'has', 'does', 'not', 'invalid', 'expired', 'rejected', 'missing',
  'failed', 'required', 'denied', 'revoked', 'disabled', 'mismatch', 'error',
  // `does not exist` is a common venue phrase, and neither word can be a value.
  'exist', 'exists',
]);
const stripWord = (token: string): string => token.replace(/^\(/, '').replace(/[.,:;!?)]+$/, '');
// Words that only qualify a credential word: `apiKey`, `listenKey`, `private-key`.
const CREDENTIAL_QUALIFIER = new Set(['api', 'listen', 'private', 'access', 'account', 'sub', 'ws']);
// Every part of the credential word must be a credential part or a qualifier, so the
// word cannot carry its own value (`token-<value>`, `tokenValue`; Review A @f831ee80).
const isBareCredentialWord = (word: string): boolean =>
  isShapedWord(word) &&
  word
    .replace(/([a-z])([A-Z])/g, '$1 $2')
    .split(/[-_\s]/)
    .every((part) => CREDENTIAL_PART.test(part.toLowerCase()) || CREDENTIAL_QUALIFIER.has(part.toLowerCase()));
const isCredentialProse = (tokens: string[], index: number): boolean => {
  if (!isBareCredentialWord(stripWord(tokens[index]))) return false;
  let seen = 0;
  for (let next = index + 1; next < tokens.length; next++) {
    const word = stripWord(tokens[next]);
    if (word === '') continue;
    if (!CREDENTIAL_PROSE.has(word.toLowerCase())) return false;
    seen++;
  }
  return seen > 0;
};
export const isSafeDiagnosticPrefix = (text: string): boolean => {
  // The worker's fixed timeout template has a duration, not an identifier.
  const prefix = text.replace(/\b(Exchange start timed out after) [0-9]{1,8}s(?=;|$)/g, '$1');
  const tokens = prefix.split(/\s+/).filter((token) => token !== '');
  return tokens.every((token, index) => {
    const word = stripWord(token);
    return (
      word === '' ||
      word === '-' ||
      isPlainWord(word) ||
      isCredentialProse(tokens, index) ||
      isPlainNumber(word) ||
      isMarketSymbol(word) ||
      CONTRACTION.test(word) ||
      (/^\[[^\]]+\]$/.test(word) && word !== REDACTED && isPlainWord(word.slice(1, -1)))
    );
  });
};

/** A letters-only label of at most 15 characters cannot carry a value, so it may stay as context. */
export const isRetainableDiagnosticLabel = (label: string): boolean =>
  /^["']?[A-Za-z][A-Za-z._-]{0,14}["']?\s*[:=]\s*$/.test(label);

const redactAssignments = (message: string): string => {
  // Serialized header tuples and compound auth values have ambiguous value boundaries,
  // so the sensitive span runs to the end; the text before it stays (TEALSTREET-NEXT-E48).
  for (const header of message.matchAll(/\[\s*["']([^"']+)["']\s*,/g)) {
    if (isDiagnosticSecretKey(header[1], true)) {
      const prefix = message.slice(0, header.index);
      return redactAssignments(prefix) === prefix && isSafeDiagnosticPrefix(prefix) ? prefix + REDACTED : REDACTED;
    }
  }
  const keys = /(?:^|[^A-Za-z0-9_.-])["']?([A-Za-z0-9_.-]+)["']?\s*[:=]\s*/g;
  let output = '';
  let cursor = 0;
  let match: RegExpExecArray | null;
  while ((match = keys.exec(message))) {
    if (!isDiagnosticSecretKey(match[1], true)) {
      // A label's final separator or space may also introduce the next key.
      keys.lastIndex--;
      continue;
    }
    const start = keys.lastIndex;
    const tail = message.slice(start);
    const labelOffset = match[0].search(/["']?[A-Za-z0-9_.-]+["']?\s*[:=]\s*$/);
    const prefix = output + message.slice(cursor, match.index + labelOffset);
    const label = isRetainableDiagnosticLabel(match[0].slice(labelOffset)) ? message.slice(match.index + labelOffset, start) : '';
    // Any doubt about the kept prefix redacts the whole string, as before E48.
    const cutTail = () => (isSafeDiagnosticPrefix(prefix) ? prefix + label + REDACTED : REDACTED);
    if (/^[{\[]/.test(tail) && !tail.startsWith(REDACTED)) return cutTail();
    const value = message.slice(start).match(/^("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,"'}&]+)/)?.[0];
    if (!value) continue;
    const quote = value[0] === '"' || value[0] === "'" ? value[0] : '';
    // Only an exact marker is already redacted; `[REDACTED][…` still carries a record.
    if (!quote && value !== REDACTED) return cutTail();
    output += message.slice(cursor, start) + quote + REDACTED + quote;
    cursor = keys.lastIndex = start + value.length;
  }
  return output + message.slice(cursor);
};

const redactParameterValues = (message: string): string =>
  redactAssignments(
    redactHookSecrets(message)
      .replace(/\bBearer\s+[A-Za-z0-9._~+\/-]+=*/gi, 'Bearer [REDACTED]')
      .replace(/([?&]([^?&#\s="'<>]+)=)([^&#\s"'<>]*)/g, (match, prefix, key) =>
        isDiagnosticSecretKey(key, true) ? `${prefix}${REDACTED}` : match,
      ),
  );

/** Newly exposed encoded secrets lose the entire string, avoiding ambiguous decoded value boundaries. */
const redactDiagnosticParameters = (message: string): string => {
  let current = message;
  for (let depth = 0; depth < MAX_DECODE_DEPTH; depth++) {
    // Entity ampersands can be part of a value rather than true query delimiters.
    if (/&(?:#|quot;|apos;|lt;|gt;|amp;)/i.test(current)) {
      const decodedEntities = decodeDiagnosticLayer(current);
      if (redactParameterValues(decodedEntities) !== decodedEntities) return REDACTED;
    }
    const safe = redactParameterValues(current);
    const decoded = decodeDiagnosticLayer(safe);
    if (decoded === safe) return safe;
    // Decoded text is never emitted beside a redaction: `token%3DSECRET` must not become `=SECRET`.
    if (safe !== current || redactParameterValues(decoded) !== decoded) return REDACTED;
    current = decoded;
  }
  return decodeDiagnosticLayer(current) === current ? redactParameterValues(current) : REDACTED;
};

const MAX_BASE64_TOKEN_LENGTH = 4096;
const MAX_BASE64_TOKENS = 64;

const redactBase64Tokens = (message: string, depth = 0, budget = { remaining: MAX_BASE64_TOKENS }): string =>
  message.replace(/[A-Za-z0-9+/_-]{14,}={0,2}/g, (token) => {
    if (token.length < 16) return token;
    if (
      typeof atob !== 'function' ||
      token.length > MAX_BASE64_TOKEN_LENGTH ||
      budget.remaining-- <= 0 ||
      depth >= MAX_DECODE_DEPTH
    )
      return REDACTED;
    let decoded: string;
    try {
      decoded = atob(token.replace(/-/g, '+').replace(/_/g, '/'));
    } catch {
      return token;
    }
    // UTF-8 where valid; otherwise atob's Latin-1 text can still name auth parameters.
    try {
      decoded = new TextDecoder('utf-8', { fatal: true }).decode(
        Uint8Array.from(decoded, (char) => char.charCodeAt(0)),
      );
    } catch {
      /* Keep Latin-1. */
    }
    if (/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F-\u009F]/.test(decoded)) return token;
    for (let layer = 0; layer < MAX_DECODE_DEPTH; layer++) {
      if ([...decoded.matchAll(/[A-Za-z0-9_.%+-]+/g)].some(([key]) => isDiagnosticSecretKey(key, true)))
        return REDACTED;
      const next = decodeDiagnosticLayer(decoded);
      if (next === decoded) break;
      decoded = next;
    }
    if (decodeDiagnosticLayer(decoded) !== decoded) return REDACTED;
    return redactBase64Tokens(decoded, depth + 1, budget) !== decoded ? REDACTED : token;
  });

export const redactDiagnosticSecrets = (message: string): string =>
  redactBase64Tokens(redactDiagnosticParameters(redactHookSecrets(message)));
