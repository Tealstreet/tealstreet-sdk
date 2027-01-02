import {
  isDiagnosticSecretKey,
  isRetainableDiagnosticLabel,
  isSafeDiagnosticPrefix,
  isShortSecretName,
  redactDiagnosticSecrets,
  stripDiagnosticUrlQueries,
} from '@tealstreet/http-over-websocket/src/diagnosticUrl';

const voidTags = [
  'area',
  'base',
  'br',
  'col',
  'embed',
  'hr',
  'img',
  'input',
  'keygen',
  'link',
  'meta',
  'param',
  'source',
  'track',
  'wbr',
  'menuitem',
];
const typeofNames = ['undefined', 'null', 'object', 'string', 'number', 'boolean', 'symbol', 'bigint', 'function'];
const fiberTag = (arg: string): boolean => /^\d{1,2}$/.test(arg);
const oneOf =
  (values: readonly string[]) =>
  (arg: string): boolean =>
    values.some((value) => encodeURIComponent(value) === arg);
const empty = (arg: string): boolean => arg === '';

// React's own codes whose arguments are drawn from closed sets, by arity.
// Codes with free-form arguments (31's object keys, 65, 443, 444, 438, 490…) are absent.
const reactErrorArgs: ReadonlyMap<string, ReadonlyArray<(arg: string) => boolean>> = new Map([
  ['130', [oneOf(typeofNames), empty]],
  ['137', [oneOf(voidTags)]],
  ['156', [fiberTag]],
  ['399', [oneOf(voidTags)]],
  ['418', [oneOf(['HTML', 'text']), empty]],
  ['435', [fiberTag]],
  ['545', [oneOf(['`<html>`', '`<head>`', '`<body>`'])]],
]);

const reactProductionError =
  /^Minified React error #(\d{1,4}); visit https:\/\/react\.dev\/errors\/(\d{1,4})\?args\[\]=([^\s&]*)((?:&args\[\]=[^\s&]*)*) for the full message or use the non-minified dev environment for full errors and additional helpful warnings\.$/;

/**
 * Sentry's React decoder needs these query args, which query stripping removed
 * (TEAL-557). Only the whole template with every encoded arg in its code's closed set qualifies.
 * Kept here rather than in its own module: NX loads this policy with a closed dependency set.
 */
export const isReactProductionErrorMessage = (value: string): boolean => {
  const match = reactProductionError.exec(value);
  if (!match || match[1] !== match[2]) return false;
  const expected = reactErrorArgs.get(match[1]);
  const args = [match[3], ...match[4].split('&args[]=').slice(1)];
  return expected !== undefined && args.length === expected.length && args.every((arg, index) => expected[index](arg));
};

// One short word without a separator: no rule below can change it, and most field names and codes are one.
const isPlainToken = (value: string): boolean =>
  value.length < 14 && /^[A-Za-z0-9_.-]*$/.test(value) && !/eyJ|SyntaxError/.test(value);

// Credential roles apply regardless of venue, event name or field spelling.
const isCredentialKey = (key: string): boolean => {
  const normalized = (isPlainToken(key) ? key : stripDiagnosticUrlQueries(key))
    .replace(/[^a-z0-9]/gi, '')
    .toLowerCase();
  return (
    /sign|hmac|proof|auth|jwt|token|key|passphrase|session|challenge|cookie|secret|password|seed|mnemonic/.test(normalized) ||
    /^(?:sub)?accountid$/.test(normalized) ||
    isShortSecretName(normalized) ||
    /^(?:sig$|kcapi|okaccess|xbapi|xmbx|accesssign)/.test(normalized)
  );
};

const entropy = (value: string): number => {
  const counts = new Map<string, number>();
  for (const char of value) counts.set(char, (counts.get(char) ?? 0) + 1);
  return [...counts.values()].reduce((sum, count) => {
    const p = count / value.length;
    return sum - p * Math.log2(p);
  }, 0);
};

// A passphrase named in prose: quoted, or a next word that holds a digit or an inner symbol.
const namedPassphrase =
  /\b(pass(?:phrase|word)\s+)(?!(?:error|code|invalid|incorrect)\b)("[^"]+"|'[^']+'|(?=\S*(?:\d|[!@#$%^&*~+=?]\S))[^\s("'[]\S{3,})/gi;

// The word after an API key, secret or bearer named in prose: quoted, or shaped like a value. Plain words stay.
const namedCredential =
  /((?:api[ _-]?(?:key|secret|token)|secret(?:[ _-]?key)?|bearer)s?\s+)("[^"]+"|'[^']+'|[^\s("'[]{4,})/gi;
const isValueShaped = (word: string): boolean =>
  /^["']|\d|[a-z][A-Z]|[!@#$%^&*~+=?]\S|[A-Za-z]{16}/.test(word);

// `user:pass@host` without a scheme, which the URL pass cannot see. Every length is bounded: a match
// may start after any delimiter, so an open run would rescan long text from each one.
const bareUserinfo =
  /(?<![^\s"'<>()[\]{},;=])[^\s"'<>()[\]{},;=:@/]{0,64}:(?!\/\/)[^\s"'<>@]{1,256}@(?=(?:(?:[a-z\d-]{1,63}\.){1,8}[a-z]{2,63}|(?:\d{1,3}\.){3}\d{1,3}|\[[\da-f:]{2,45}\]|localhost|[a-z][\w-]{0,62}:\d{1,5})(?![\w-]))/gi;

// Value roles catch compact/unknown field names. UUIDs, short IDs and numeric
// prices remain context; long proof-shaped runs are never useful log payloads.
const redactRunShapes = (value: string): string =>
  value
    .replace(namedPassphrase, '$1[REDACTED]')
    .replace(namedCredential, (all, label: string, word: string) => (isValueShaped(word) ? `${label}[REDACTED]` : all))
    .replace(/\bbg_[a-z0-9]{16,}\b/gi, '[REDACTED]')
    .replace(/-----BEGIN [^-]+-----[\s\S]*?-----END [^-]+-----/g, '[REDACTED]')
    .replace(/[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}/g, '[REDACTED]')
    .replace(/0x[a-f0-9]{40,}/gi, '[REDACTED]')
    .replace(/[a-f0-9]{40,}/gi, (run) => (entropy(run) >= 1 ? '[REDACTED]' : run))
    .replace(/[A-Za-z0-9+/_-]{32,}={0,2}/g, (run) =>
      /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/i.test(run) || entropy(run) < 3 ? run : '[REDACTED]',
    );

// Traders act on order ids, so one named as an order stays readable. A field named for order ids
// holds longer native ids than text may: there only the whole words below name one.
const wordId = String.raw`(?=[\w-]*\d)[\w-]{1,40}`;
const listOf = (id: string): string => String.raw`(?:${id})(?:(?:\s*,\s*|\s+and\s+)(?:${id}))*`;
const namedOrderIds = new RegExp(
  String.raw`(?<![\w.-])(?:(?:client|algo|parent|link)[ _-]?)?orders?(?:[ _-]?ids?)?(?:\s*[:=]\s*|\s+)` +
    String.raw`${listOf(String.raw`0x[\da-f]{1,40}(?![\da-z])|(?!0x)${wordId}`)}(?!\.?[\w+/=-])`,
  'gi',
);
const onlyOrderIds = new RegExp(`^${listOf(String.raw`0x[\da-f]{1,64}|${wordId}`)}$`, 'i');
// Exact names, compared without separators or case. Add a new order id field here.
const orderIdKeys = new Set(
  [
    'order', 'clientOrder', 'actualClientOrder', 'parentOrder', 'linkOrder', 'orderLink', 'algo', 'algoOrder',
    'clientAlgo', 'clientAlgoOrder', 'partialOrder', 'placedOrder', 'targetOrder', 'origClientOrder', 'newClientOrder',
  ].flatMap((name) => [`${name}id`.toLowerCase(), `${name}ids`.toLowerCase()]),
);
const isOrderIdKey = (key: string | undefined): boolean =>
  key !== undefined && orderIdKeys.has(key.replace(/[_-]/g, '').toLowerCase());

const redactOutsideOrderIds = (value: string, redact: (rest: string) => string): string => {
  let output = '';
  let cursor = 0;
  for (const match of value.matchAll(namedOrderIds)) {
    output += redact(value.slice(cursor, match.index)) + match[0];
    cursor = match.index + match[0].length;
  }
  return output + redact(value.slice(cursor));
};

const redactValueShapes = (value: string): string => redactOutsideOrderIds(value, redactRunShapes);

// Snake-case words, so a long field name is not mistaken for a long value.
const plainFieldName = /^[a-z]{1,15}(?:_[a-z]{1,15})+$/;

// What an exchange's sentence says about the account and not about the order: unlabelled keys, user and
// account numbers, addresses and the rest of a signed request. The Rust copy is
// `sdk-rs/engine/src/diagnostic/account_facts.rs`; both are tested on `accountFactCases.json`.
const MARKER = '[REDACTED]';
// Whole names, lowercase without separators, whose number names the account.
const accountLabels = new Set([
  'uid', 'userid', 'subuid', 'subaccount', 'subaccountno', 'accountindex', 'accountno', 'accountnumber', 'memberid',
]);
// Parameters of a signed request that name the account, the order or the request's time.
const requestNames = new Set([
  ...accountLabels,
  'account', 'accountid', 'subaccountid', 'orderid', 'clientorderid', 'recvwindow', 'timestamp', 'nonce',
]);
const plainWord = (word: string): string => word.replace(/[^a-z\d]/gi, '').toLowerCase();
// `lead` is an address's own `::`, which is no punctuation.
const trimEdges = (word: string, lead = ''): string =>
  lead + word.replace(/^["'`()[\]{}<>,;:.!?#]+|["'`()[\]{}<>,;:.!?#]+$/g, '');
const isUuid = (word: string): boolean => /^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(word);
// 16 or more letters and digits in mixed case, as exchanges issue keys. A hex id has one case.
const isKeyShaped = (word: string): boolean =>
  /^[A-Za-z\d]{16,}$/.test(word) && /\d/.test(word) && /[a-z]/.test(word) && /[A-Z]/.test(word);
const isV4 = (word: string): boolean => {
  const parts = word.split('.');
  return parts.length === 4 && parts.every((part) => /^\d{1,3}$/.test(part) && Number(part) < 256);
};
const isAddress = (word: string): boolean => {
  if (isV4(word)) return true;
  // `fe80::1%eth0` names its interface and `::ffff:192.0.2.1` ends in the older form.
  const parts = word.replace(/%[a-z\d]+$/i, '').split(':');
  const last = parts.at(-1) ?? '';
  const count = isV4(last) ? parts.length + 1 : parts.length;
  return (
    (count === 8 || (word.includes('::') && count >= 3 && count <= 8)) &&
    parts.every((part, index) => /^[\da-f]{0,4}$/i.test(part) || (index === parts.length - 1 && isV4(part)))
  );
};
// Whether this word, alone or after the one before it, names an order: "order", "order id".
const namesOrder = (word: string): boolean => /^orders?$|orderids?$/.test(word);

// `a=1&uid=2&recvWindow=3`, with or without the address before it.
const redactRequest = (word: string): string | undefined => {
  if (!word.includes('&')) return undefined;
  const clean = word
    .split('&')
    .map((part) => {
      const at = part.indexOf('=');
      const name = part.slice(0, at);
      if (at < 0 || at === part.length - 1 || !requestNames.has(plainWord(name.slice(name.lastIndexOf('?') + 1)))) return part;
      return `${name}=${MARKER}`;
    })
    .join('&');
  return clean === word ? undefined : clean;
};

/**
 * Removes the account facts from a sentence. One word alone is an id or a code, and stays, as does an id that the
 * sentence names as an order's or a request's.
 */
const redactAccountFacts = (text: string): string => {
  if (!/\s/.test(text.trim())) return text;
  const aboutKeys = text.split(/\s+/).some((word) => /key|passphrase/.test(plainWord(word)));
  const aboutAddresses = /(?<![a-z\d])ips?(?![a-z\d])/i.test(text);
  let [earlier, before, order] = ['', '', false];
  return text.replace(/\S+/g, (word) => {
    const request = redactRequest(word);
    if (request !== undefined) {
      [earlier, before, order] = ['', '', false];
      return request;
    }
    const core = trimEdges(word, /^::/.test(word) ? '::' : '');
    const at = isAddress(core) ? -1 : core.search(/[:=]/);
    const name = at < 0 ? '' : plainWord(core.slice(0, at));
    const value = at < 0 ? core : trimEdges(core.slice(at + 1));
    const label = name || before;
    const account =
      /^\d+$/.test(value) &&
      (accountLabels.has(label) ||
        (!name && accountLabels.has(earlier + before)) ||
        (/^(?:user|account)$/.test(label) && value.length >= 4));
    const key = !order && !namesOrder(name) && (isKeyShaped(value) || (aboutKeys && isUuid(value)));
    const plain = plainWord(core);
    // "Signing request aB3…" names our own request; "Bad request: aB3…" names nothing.
    order =
      namesOrder(plain) ||
      (plain === 'request' && word === core) ||
      namesOrder(name) ||
      (order && (/^(?:|ids?|and)$/.test(plain) || /\d/.test(plain)));
    [earlier, before] = [before, plain];
    if (!account && !key && !(aboutAddresses && isAddress(value))) return word;
    const start = word.lastIndexOf(value);
    return word.slice(0, start) + MARKER + word.slice(start + value.length);
  });
};

// A parser's message without the input it repeats.
const withoutParserInput = (text: string): string =>
  text
    .replace(/(?:Unexpected token|")[\s\S]*is not valid JSON/, 'invalid JSON')
    .replace(/(invalid (?:type|value): string )"(?:[\s\S]*"|[\s\S]*$)/, `$1${MARKER}`);

const isAuthOperation = (value: unknown): boolean =>
  typeof value === 'string' && /(?:^|[._:/-])(?:auth(?:ent\w*)?|login)(?:$|[._:/-])/i.test(value);

// V8 (`at fn (url:1:2)`) and Firefox/Safari (`fn@url:1:2`) frames, without a query.
const sourceCoordinate =
  /^\s*(?:at (?:async )?(?:(?:[A-Za-z0-9_$.[\]<>]+ )+\()?|[A-Za-z0-9_$.[\]<>/*]*@)(?:(?:file|https?):\/\/)?[A-Za-z0-9_./@:~-]+\.[cm]?[jt]sx?:\d+(?::\d+)?\)?$/;

// The same frames inside a wasm module: its URL or `wasm://wasm/<hash>`, the function's index and its offset.
const wasmCoordinate =
  /^\s*(?:at (?:async )?(?:[A-Za-z0-9_$.:[\]<>]+ \()?|[A-Za-z0-9_$.[\]<>/*]*@)(?:https?:\/\/[A-Za-z0-9_./@:~-]+\.wasm|wasm:\/\/wasm\/[A-Za-z0-9_.-]+):wasm-function\[\d+\]:0x[\da-f]+\)?$/i;

// The file with its position, and the host, name code; the rest of the line must hold no label.
const labelledPart = (line: string): string =>
  line
    .replace(/[^/:@]+\.[cm]?[jt]sx?:\d+(?::\d+)?\)?$/, '')
    .replace(/[^/:@]+(?:\.wasm)?:wasm-function\[\d+\]:0x[\da-f]+\)?$/i, '')
    .replace(/(?:https?|file|wasm):\/\/[^/]*/i, '');

const isCoordinate = (line: string): boolean =>
  (sourceCoordinate.test(line) || wasmCoordinate.test(line)) && !containsCredentialRoles(labelledPart(line));

type CredentialRole = { start: number; label: string };

// Earliest credential role in free text. Its value boundary is ambiguous, so
// everything from it to the end is the sensitive span (TEALSTREET-NEXT-E48).
// Before a JSON record a label counts even when its own value is a marker.
const findCredentialRole = (value: string, beforeRecord = false): CredentialRole | undefined => {
  let role: CredentialRole | undefined;
  const consider = (start: number | undefined, label = '') => {
    if (start !== undefined && (!role || start < role.start)) role = { start, label };
  };
  for (const match of value.matchAll(/\[\s*["']([^"']+)["']\s*,/g)) {
    if (isCredentialKey(match[1])) consider(match.index);
  }
  for (const match of value.matchAll(/(?<![A-Za-z0-9_.-])["']?([A-Za-z0-9_.-]+)["']?\s*[:=]/g)) {
    if (match.index === undefined) continue;
    if (
      isCredentialKey(match[1]) &&
      // A marker is the label's whole value only when no record is glued to it.
      (beforeRecord || !/^[\s"']*\[REDACTED\](?![\s"']*[[{])/i.test(value.slice(match.index + match[0].length)))
    )
      consider(match.index, isRetainableDiagnosticLabel(match[0]) ? `${match[0]} ` : '');
  }
  const args = value.search(/(?:args|params)["']?\s*[:=]/i);
  if (args >= 0) {
    for (const match of value.matchAll(
      /(?:^|[^A-Za-z0-9_.-])["']?(?:op|method|event|action|type)["']?\s*[:=]\s*["']?([A-Za-z0-9_./:-]+)/gi,
    )) {
      if (isAuthOperation(match[1]) && match.index !== undefined) consider(Math.min(args, match.index));
    }
  }
  return role;
};

// Fallback strings and decoded tokens must use the same exchange policy as objects.
const containsCredentialRoles = (value: string): boolean => findCredentialRole(value) !== undefined;

// Bound work across nested base64/base64url tokens, including tokens inside JSON.
const redactEncodedCredentials = (value: string, depth = 0, budget = { remaining: 64 }): string =>
  redactOutsideOrderIds(value, (rest) => redactEncodedRuns(rest, depth, budget));

const redactEncodedRuns = (value: string, depth: number, budget: { remaining: number }): string =>
  value.replace(/[A-Za-z0-9+/_-]{14,}={0,2}/g, (token) => {
    if (token.length < 16) return token;
    if (token.length > 4096 || budget.remaining-- <= 0 || depth >= 4 || typeof atob !== 'function') return '[REDACTED]';
    let decoded: string;
    try {
      decoded = atob(token.replace(/-/g, '+').replace(/_/g, '/'));
    } catch {
      return token;
    }
    try {
      decoded = new TextDecoder('utf-8', { fatal: true }).decode(
        Uint8Array.from(decoded, (char) => char.charCodeAt(0)),
      );
    } catch {
      // Latin-1 can still contain recognizable credential field names.
    }
    const normalized = stripDiagnosticUrlQueries(scrubUrlUserinfo(decoded));
    if (normalized !== decoded || containsCredentialRoles(normalized) || redactValueShapes(decoded) !== decoded)
      return '[REDACTED]';
    return redactEncodedCredentials(normalized, depth + 1, budget) !== normalized ? '[REDACTED]' : token;
  });

const scrubUrlUserinfo = (value: string): string =>
  redactDiagnosticSecrets(value).replace(/(?:(?:https?|wss?):)?\/\/[^\s<>"'`]+/gi, (url) => {
    try {
      const relative = url.startsWith('//');
      const parsed = new URL(url, 'https://diagnostic.invalid');
      if (!parsed.username && !parsed.password) return url;
      parsed.username = '';
      parsed.password = '';
      return relative ? `//${parsed.host}${parsed.pathname}${parsed.search}${parsed.hash}` : parsed.href;
    } catch {
      return '[invalid URL]';
    }
  }).replace(bareUserinfo, '[REDACTED]@');

const serializedFragmentEnd = (value: string, start: number): number | undefined => {
  let depth = 0;
  let inString = false;
  let escaped = false;
  for (let index = start; index < value.length; index++) {
    const char = value[index];
    if (inString) {
      if (escaped) escaped = false;
      else if (char === '\\') escaped = true;
      else if (char === '"') inString = false;
    } else if (char === '"') inString = true;
    else if (char === '{' || char === '[') depth++;
    else if ((char === '}' || char === ']') && --depth === 0) return index + 1;
  }
  return undefined;
};

// Closed literals emitted by NX hostedSignRefusalTelemetry.ts, including its fallback.
const signRefusalReasons = new Set([
  'no_account', 'undeliverable', 'unsupported_type', 'delegated', 'stale_registration',
  'engine_disposed', 'no_key', 'sign_failed', 'page_sign_slow', 'worker_sign_slow', 'other',
]);

const isSignRefusalSource = (value: unknown): boolean => value === 'host' || value === 'page';

// Closed Sentry shape tags stay in the common policy after cutover.
const safeSentryShapeTag = (key: string, value: unknown): boolean => {
  if (typeof value !== 'string') return false;
  switch (key) {
    case 'sign_refusal_source':
      return isSignRefusalSource(value);
    case 'sign_refusal_reason':
      return signRefusalReasons.has(value);
    case 'sign_kind':
      return value === 'ws-auth' || value === 'rest' || value === 'other';
    case 'key_check_path':
      return value === 'add' || value === 'engine' || value === 'hosted';
    case 'signing_mode':
      return value === 'local' || value === 'hosted_cosign' || value === 'hosted_delegated';
    case 'passphrase_len':
      return /^(?:0|[1-9][0-9]{0,5})$/.test(value);
    case 'passphrase_trim_differs':
    case 'passphrase_non_ascii':
      return value === 'true' || value === 'false';
    case 'passphrase_autofilled':
      return value === 'yes' || value === 'no' || value === 'unknown';
    case 'passphrase_entry':
      return value === 'pasted' || value === 'typed' || value === 'unknown';
    default:
      return false;
  }
};

export type DiagnosticOmissionReason =
  | 'serialized_depth'
  | 'serialized_size'
  | 'parser_budget'
  | 'inspection_failure';

export type DiagnosticOmission = {
  reason: DiagnosticOmissionReason;
  stage: 'parser_inspection' | 'copy';
  inspectedStringBytes: number;
  byteCountCapped: boolean;
};

export type DiagnosticRedactionOutcome<T> =
  | { status: 'redacted'; value: T }
  | { status: 'omitted'; value: '[unserializable diagnostic]'; omission: DiagnosticOmission };

export type DiagnosticRedactionOptions = {
  /** Drop every URL's whole query and fragment, not only its credential values. */
  dropUrlQueries?: boolean;
};

const parserDepthOmission = Symbol('serialized_depth');
const parserSizeOmission = Symbol('serialized_size');
const parserBudgetOmission = Symbol('parser_budget');
const maxInspectedStringBytes = 1_048_576;

/** Detached diagnostic copy. Never mutate the message still needed by trading. */
export function redactDiagnosticData<T>(input: T, options?: DiagnosticRedactionOptions): T {
  return redactDiagnosticDataWithOutcome(input, options).value as T;
}

/** Closed failure metadata; never exposes input, property names or thrown values. */
export function redactDiagnosticDataWithOutcome<T>(
  input: T,
  { dropUrlQueries = false }: DiagnosticRedactionOptions = {},
): DiagnosticRedactionOutcome<T> {
  let stage: DiagnosticOmission['stage'] = 'parser_inspection';
  let inspectedStringBytes = 0;
  let byteCountCapped = false;
  // Count unique inspected string values (including decoded JSON), not payload size.
  // Bounded UTF-8 accounting neither encodes whole strings nor reads objects again.
  const countStringBytes = (value: string): void => {
    if (byteCountCapped) return;
    for (let index = 0; index < value.length; index++) {
      const code = value.charCodeAt(index);
      let width = code < 0x80 ? 1 : code < 0x800 ? 2 : 3;
      if (code >= 0xd800 && code <= 0xdbff) {
        const next = value.charCodeAt(index + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          width = 4;
          index++;
        }
      }
      if (inspectedStringBytes + width > maxInspectedStringBytes) {
        inspectedStringBytes = maxInspectedStringBytes;
        byteCountCapped = true;
        return;
      }
      inspectedStringBytes += width;
    }
  };
  const seen = new WeakMap<object, unknown>();
  const parserMessages = new Set<string>();
  const inspected = new WeakSet<object>();
  const inspectedStrings = new Set<string>();
  let parserStringBudget = 64;
  const isParserProjection = (value: string): boolean => {
    for (const message of parserMessages) if (value.includes(message)) return true;
    return false;
  };
  // Process handlers and Sentry project parser messages into sibling fields.
  // Collect their class context before visiting any projected text.
  const inspectParsers = (value: unknown, serializedDepth = 0): void => {
    if (typeof value === 'string') {
      if (inspectedStrings.has(value)) return;
      inspectedStrings.add(value);
      countStringBytes(value);
      if (isPlainToken(value)) return;
      for (const candidate of new Set([value, scrubUrlUserinfo(value)])) {
        let nextStart = 0;
        // Logger prefixes and suffixes can surround several complete JSON records.
        for (const match of candidate.matchAll(/[\[{]/g)) {
          const start = match.index;
          if (start === undefined || start < nextStart) continue;
          // Preserve the original ordered limits and shared candidate budget.
          if (serializedDepth >= 4) throw parserDepthOmission;
          if (candidate.length > 65_536) throw parserSizeOmission;
          // Bracketed prose is not JSON; still scan inside it for later records.
          const tail = candidate.slice(start + 1).trimStart();
          if (tail && !(candidate[start] === '{'
            ? /^(?:"|})/.test(tail)
            : /^(?:["\[\]{}0-9-]|true\b|false\b|null\b)/.test(tail))) continue;
          if (parserStringBudget-- <= 0) throw parserBudgetOmission;
          const end = serializedFragmentEnd(candidate, start);
          if (end === undefined) continue;
          let parsed: unknown;
          try { parsed = JSON.parse(candidate.slice(start, end)); } catch { continue; }
          inspectParsers(parsed, serializedDepth + 1);
          nextStart = end;
        }
      }
      return;
    }
    if (!value || typeof value !== 'object' || inspected.has(value)) return;
    if (value instanceof Date || value instanceof ArrayBuffer || ArrayBuffer.isView(value)) return;
    inspected.add(value);
    if (
      value instanceof SyntaxError ||
      ('name' in value && value.name === 'SyntaxError') ||
      ('type' in value && value.type === 'SyntaxError')
    ) {
      for (const message of [
        'message' in value ? value.message : undefined,
        'value' in value ? value.value : undefined,
      ]) {
        if (typeof message === 'string' && message && message !== 'Invalid diagnostic syntax') parserMessages.add(message);
      }
    }
    // Native Error causes and AggregateError members are non-enumerable.
    if ('cause' in value) inspectParsers(value.cause, serializedDepth);
    if ('errors' in value) inspectParsers(value.errors, serializedDepth);
    for (const child of Object.values(value)) inspectParsers(child, serializedDepth);
  };
  const sanitizeText = (value: string): string => {
    const safe = scrubUrlUserinfo(value).replace(/\beyJ[A-Za-z0-9_-]*(?:\.[A-Za-z0-9_-]*)*/g, '[REDACTED]');
    return dropUrlQueries ? stripDiagnosticUrlQueries(safe) : safe;
  };
  // Path segments are judged one by one, so a long chunk path keeps its frame.
  const coordinateText = (line: string): string =>
    sanitizeText(line)
      .split('/')
      .map((segment) => redactValueShapes(redactEncodedCredentials(segment)))
      .join('/');
  // A validated source coordinate is a code-location role, not a field label.
  const stackLine = (line: string): string => {
    if (!isCoordinate(line)) return text(line);
    if (!isParserProjection(line)) return coordinateText(line);
    // The parser's message is only the frame's function name: drop the name, keep the location.
    const frame = /^(\s*(?:at (?:async )?)?)[^@(]+?( \(|@)(.+)$/.exec(line);
    return frame && !isParserProjection(frame[3])
      ? `${frame[1]}[REDACTED]${frame[2]}${coordinateText(frame[3])}`
      : text(line);
  };
  // Keep the text before a credential role; drop the role's value and everything after it.
  const scrubCredentialTail = (safe: string, beforeRecord = false): string | undefined => {
    const role = findCredentialRole(safe, beforeRecord);
    if (!role) return undefined;
    // The kept prefix must be plainly value-free; any doubt redacts the whole string.
    const prefix = safe.slice(0, role.start);
    return isSafeDiagnosticPrefix(prefix) ? `${prefix}${role.label}[REDACTED]` : '[REDACTED]';
  };
  const text = (value: string): string => {
    if (isParserProjection(value)) return '[REDACTED]';
    if (isPlainToken(value)) return value;
    // Parse before decoding escapes so nested serialized frames keep their boundaries.
    for (const candidate of [value, sanitizeText(value)]) {
      let attempts = 0;
      // A `[venue]` tag may come before the record; bound the probes it costs.
      for (const { index: start } of candidate.matchAll(/[\[{]/g)) {
        if (++attempts > 16) break;
        try {
          const parsed: unknown = JSON.parse(candidate.slice(start));
          if (parsed && typeof parsed === 'object') {
            inspectParsers(parsed);
            const rawPrefix = candidate.slice(0, start);
            const prefix = sanitizeText(rawPrefix);
            if (isParserProjection(value) || isParserProjection(prefix)) return '[REDACTED]';
            // A role in the prefix drops the record, even one the URL pass already scrubbed.
            const scrubbedPrefix = scrubCredentialTail(prefix, true);
            if (scrubbedPrefix !== undefined) return scrubbedPrefix;
            // Any change the inner pass made is a cut too, so an erased label cannot hide one;
            // an unchanged prefix's labels were already found just above.
            if (prefix !== rawPrefix) return '[REDACTED]';
            return redactValueShapes(redactEncodedCredentials(prefix)) + JSON.stringify(visit(parsed));
          }
        } catch {
          // Non-JSON console text still crosses the conservative text boundary below.
        }
      }
    }
    const safe = sanitizeText(redactAccountFacts(withoutParserInput(value)));
    if (/\bSyntaxError\b/.test(safe)) return '[REDACTED]';
    return scrubCredentialTail(safe) ?? redactValueShapes(redactEncodedCredentials(safe));
  };
  const visit = (value: unknown, path: string[] = [], authTiming = false): unknown => {
    if (typeof value === 'function') return '[function omitted]';
    if (typeof value === 'string') {
      // A closed-set React production error carries no input; see isReactProductionErrorMessage.
      if (!dropUrlQueries && isReactProductionErrorMessage(value)) return value;
      const sentryQueryRole = path.includes('breadcrumbs') || path[0] === 'exception' ||
        (path[0] === 'contexts' && (path[1] === 'request' || path[1] === 'axios'));
      // An existing redaction marker is query data, not trailing URL punctuation.
      if (sentryQueryRole)
        return text(stripDiagnosticUrlQueries(value.replaceAll('[REDACTED]', '%5BREDACTED%5D')));
      if (path.at(-1) === 'stack') {
        return value.split('\n').map(stackLine).join('\n');
      }
      // A single host frame carries no `at`.
      if (path.at(-1) === 'frame' && !isParserProjection(value) && isCoordinate(`at ${value}`))
        return coordinateText(value);
      const idRole = /^\d+$/.test(path.at(-1) ?? '') ? path.at(-2) : path.at(-1);
      if (isOrderIdKey(idRole) && onlyOrderIds.test(value) && !isParserProjection(value)) return value;
      return text(value);
    }
    if (!value || typeof value !== 'object') return value;
    if (value instanceof Date) return new Date(value.getTime());
    if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) return '[binary omitted]';
    if (seen.has(value)) return seen.get(value);
    const output: object = value instanceof Error ? new Error() : Array.isArray(value) ? [] : {};
    seen.set(value, output);
    const header =
      Array.isArray(value) &&
      typeof value[0] === 'string' &&
      (isCredentialKey(value[0]) || isDiagnosticSecretKey(value[0], true));
    // Worker serialization loses instanceof while preserving the parser class.
    const parserError =
      value instanceof SyntaxError ||
      ('name' in value && value.name === 'SyntaxError') ||
      ('type' in value && value.type === 'SyntaxError');
    if (parserError) {
      Object.assign(output, { name: 'SyntaxError', message: 'Invalid diagnostic syntax' });
      if (output instanceof Error) output.stack = undefined;
      if ('type' in value && value.type === 'SyntaxError')
        Object.assign(output, { type: 'SyntaxError', value: 'Invalid diagnostic syntax' });
      return output;
    }
    const entries = Object.entries(
      value instanceof Error
        ? {
            ...value,
            name: value.name,
            message: value.message,
            stack: value.stack,
            ...(value.cause === undefined ? {} : { cause: value.cause }),
          }
        : value,
    );
    // Validate the same snapshot we copy: getters must not swap in uninspected values.
    const signRefusalFingerprint = path.length === 1 && path[0] === 'fingerprint' &&
      Array.isArray(value) && entries.length === 3 && entries.every(([key], index) => key === String(index)) &&
      (entries[0][1] === 'hosted-sign-slow' || entries[0][1] === 'hosted-sign-refused') &&
      isSignRefusalSource(entries[1][1]) && typeof entries[2][1] === 'string' && signRefusalReasons.has(entries[2][1]);
    // `parameterNames` lists field names, so no entry is the value of the one before it.
    const nameList =
      path.at(-1) === 'parameterNames' &&
      entries.every(([, name]) => typeof name === 'string' && /^[A-Za-z][A-Za-z_-]{0,31}$/.test(name));
    const auth = entries.some(
      ([key, operation]) => /^(?:op|method|event|action|type)$/i.test(key) && isAuthOperation(operation),
    );
    const breadcrumb = !Array.isArray(value) && ('category' in value || path.includes('breadcrumbs'));
    for (const [key, child] of entries) {
      const countRole =
        path.slice(-2).join('.') === 'contexts.client_cpu_pressure' &&
        /^(?:reportsThisSession|maxReportsPerSession)$/.test(key) &&
        typeof child === 'number' &&
        Number.isSafeInteger(child) &&
        child >= 0;
      const correlationRole =
        (path.at(-1) === 'stream' && path.includes('streams') && key === 'sessionKey') ||
        // The host's own `<uuid>:<instance>:<command>` receipt name.
        (key === 'receiptKey' && typeof child === 'string' && /^[a-f\d]{8}-(?:[a-f\d]{4}-){3}[a-f\d]{12}(?::\d{1,10}){1,3}$/i.test(child));
      const shapeRole = path.length === 1 && path[0] === 'tags' && safeSentryShapeTag(key, child);
      // Diagnostic argument vectors may prepend context before a header/value pair.
      const previous = Array.isArray(value) ? value[Number(key) - 1] : undefined;
      const positional = !signRefusalFingerprint && !nameList;
      const positionalCredential = positional && typeof previous === 'string' && isCredentialKey(previous);
      const headerCredential = positional && header && key === '1';
      const credential =
        isCredentialKey(key) || ((authTiming || path.at(-1) === 'headers') && isDiagnosticSecretKey(key, true));
      // Omit changed credential-shaped keys entirely: renaming several keys to
      // the same marker would collide and could retain misleading map entries.
      const safeKey = plainFieldName.test(key) ? key : text(key);
      if (safeKey !== key && (safeKey.includes('[REDACTED]') || isCredentialKey(safeKey))) continue;
      Object.defineProperty(output, safeKey, {
        value:
          !countRole &&
          !correlationRole &&
          !shapeRole &&
          (headerCredential || positionalCredential || credential || (auth && /^(?:args|params)$/i.test(key)))
            ? '[REDACTED]'
            : visit(child, [...path, key], authTiming || (breadcrumb && key === 'data')),
        enumerable: true,
        configurable: true,
        writable: true,
      });
    }
    return output;
  };
  try {
    inspectParsers(input);
    stage = 'copy';
    return { status: 'redacted', value: visit(input) as T };
  } catch (failure) {
    // Identity comparisons cannot invoke getters or coercion on a hostile throw.
    const reason: DiagnosticOmissionReason = failure === parserDepthOmission ? 'serialized_depth'
      : failure === parserSizeOmission ? 'serialized_size'
        : failure === parserBudgetOmission ? 'parser_budget' : 'inspection_failure';
    return {
      status: 'omitted',
      value: '[unserializable diagnostic]',
      omission: { reason, stage, inspectedStringBytes, byteCountCapped },
    };
  }
}

/** Console formatting must happen after redaction, including Error.config/data. */
export function diagnosticText(value: unknown, options?: DiagnosticRedactionOptions): string {
  try {
    const safe = redactDiagnosticData(value, options);
    return typeof safe === 'string' ? safe : (JSON.stringify(safe) ?? String(safe));
  } catch {
    return '[unserializable diagnostic]';
  }
}

/** Opt-in sink wrapper; unlike replacing global console this affects only its caller. */
export const createDiagnosticConsole = (options?: DiagnosticRedactionOptions) => {
  // An omitted copy is one marker, not a list to spread.
  const safe = (args: unknown[]): unknown[] => {
    const copy: unknown = redactDiagnosticData(args, options);
    return Array.isArray(copy) ? copy : [copy];
  };
  return {
    log: (...args: unknown[]) => globalThis.console.log(...safe(args)),
    info: (...args: unknown[]) => globalThis.console.info(...safe(args)),
    warn: (...args: unknown[]) => globalThis.console.warn(...safe(args)),
    error: (...args: unknown[]) => globalThis.console.error(...safe(args)),
    debug: (...args: unknown[]) => globalThis.console.log(...safe(args)),
    trace: (...args: unknown[]) => globalThis.console.trace(...safe(args)),
  };
};

export const diagnosticConsole = createDiagnosticConsole();
