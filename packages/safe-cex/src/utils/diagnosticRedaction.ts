// Diagnostic policy parity: tealstreet-next origin/master 6fde9450cf.
import {
  isDiagnosticSecretKey,
  isRetainableDiagnosticLabel,
  isSafeDiagnosticPrefix,
  stripDiagnosticUrlQueries,
} from '@tealstreet/http-over-websocket/src/diagnosticUrl';

// HTTP query redaction does not cover every exchange's headers or WS auth protocol.
const isExchangeCredentialKey = (key: string): boolean =>
  /authent|jwt|session/.test(
    stripDiagnosticUrlQueries(key)
      .replace(/[^a-z0-9]/gi, '')
      .toLowerCase(),
  );
const isCredentialKey = (key: string): boolean => isDiagnosticSecretKey(key) || isExchangeCredentialKey(key);
const isAuthOperation = (value: unknown): boolean =>
  typeof value === 'string' && /(?:^|[._:-])(?:auth(?:ent\w*)?|login)(?:$|[._:-])/i.test(value);

const isAuthOperationField = (key: string, value: unknown): boolean =>
  /^(?:op|method|event|action|type)$/i.test(key) && isAuthOperation(value);

const isCredentialHeaderTuple = (value: unknown): boolean =>
  Array.isArray(value) &&
  value.length === 2 &&
  typeof value[0] === 'string' &&
  typeof value[1] === 'string' &&
  /^[!#$%&'*+.^_`|~0-9A-Za-z-]+$/.test(value[0]) &&
  isCredentialKey(value[0]);

/** Detached diagnostic copy. Never mutate the message still needed by trading. */
export function redactDiagnosticData<T>(input: T): T {
  const seen = new WeakMap<object, unknown>();
  const text = (value: string): string => scrub(value).value;
  // `cut` reports a credential role, so a caller never infers one from the output text.
  // Before a JSON record a role drops the record even when its own value is a marker.
  const scrub = (value: string, beforeRecord = false): { value: string; cut: boolean } => {
    // Parse complete JSON before decoding escapes, including a log prefix.
    // Bound failed suffix probes so malformed diagnostics cannot cause quadratic work.
    for (const candidate of [value, stripDiagnosticUrlQueries(value)]) {
      let attempts = 0;
      for (const start of candidate.matchAll(/[\[{]/g)) {
        if (++attempts > 16) break;
        let parsed: unknown;
        try {
          parsed = JSON.parse(candidate.slice(start.index));
        } catch {
          continue;
        }
        if (parsed && typeof parsed === 'object') {
          const prefix = candidate.slice(0, start.index);
          const safePrefix = prefix ? scrub(prefix, true) : { value: '', cut: false };
          // A prefix can itself introduce positional auth values in the JSON suffix.
          if (safePrefix.cut) return safePrefix;
          return { value: safePrefix.value + JSON.stringify(visit(parsed)), cut: false };
        }
      }
    }
    const safe = stripDiagnosticUrlQueries(value);
    // A role's value boundary is ambiguous, so the sensitive span runs from it to the
    // end. The text before it stays only when plainly value-free; otherwise the whole
    // string goes, as before (TEALSTREET-NEXT-E48).
    const findRole = (subject: string): { start: number; label: string } | undefined => {
      let role: { start: number; label: string } | undefined;
      const keys = /(?:^|[^A-Za-z0-9_.-])["']?([A-Za-z0-9_.-]+)["']?\s*[:=]\s*/g;
      let match: RegExpExecArray | null;
      while ((match = keys.exec(subject))) {
        // Revisit the label's final separator or space as the next key's boundary.
        keys.lastIndex--;
        const tail = subject.slice(match.index + match[0].length);
        const omitted = /^(?:"\[REDACTED\]"|'\[REDACTED\]'|\[REDACTED\])(?=$|[\s,}\]&;])/.test(tail);
        if (isExchangeCredentialKey(match[1]) || (isCredentialKey(match[1]) && (beforeRecord || !omitted))) {
          const offset = match[0].search(/["']?[A-Za-z0-9_.-]+["']?\s*[:=]\s*$/);
          const label = match[0].slice(offset);
          role = { start: match.index + offset, label: isRetainableDiagnosticLabel(label) ? label : '' };
          break;
        }
      }
      // Truncated auth frames use exactly the structured operation-key/value policy.
      const args = subject.search(/(?:args|params)["']?\s*[:=]/i);
      if (args >= 0) {
        // Inspect values without consuming them: a label's value may be the next key.
        const fields = /(?:^|[^A-Za-z0-9_.-])["']?([A-Za-z0-9_.-]+)["']?\s*[:=]\s*(?=["']?([A-Za-z0-9_.:-]+))/g;
        while ((match = fields.exec(subject))) {
          fields.lastIndex--;
          if (isAuthOperationField(match[1], match[2])) {
            // Positional values may precede the operation, so the earliest of the two cuts.
            const start = Math.min(args, match.index);
            if (!role || start < role.start) role = { start, label: '' };
            break;
          }
        }
      }
      return role;
    };
    const role = findRole(safe);
    if (!role) {
      // Before a record, any change the URL pass made (it can erase a label whole) still
      // drops the record: `cut` must not depend on labels that survive that pass. A raw
      // label with no change is already found above, so no separate raw search is needed.
      if (beforeRecord && safe !== value) return { value: '[REDACTED]', cut: true };
      return { value: safe, cut: false };
    }
    const prefix = safe.slice(0, role.start);
    return { value: isSafeDiagnosticPrefix(prefix) ? `${prefix}${role.label}[REDACTED]` : '[REDACTED]', cut: true };
  };
  const visit = (value: unknown): unknown => {
    if (typeof value === 'function') return '[function omitted]';
    if (typeof value === 'string') return text(value);
    if (!value || typeof value !== 'object') return value;
    if (value instanceof Date) return new Date(value.getTime());
    if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) return '[binary omitted]';
    if (seen.has(value)) return seen.get(value);
    const output: object = value instanceof Error ? new Error() : Array.isArray(value) ? [] : {};
    seen.set(value, output);
    const header = isCredentialHeaderTuple(value);
    const entries =
      value instanceof Error
        ? Object.entries({
            ...value,
            name: value.name,
            message: value.message,
            stack: value.stack,
            ...('cause' in value ? { cause: value.cause } : {}),
          })
        : Object.entries(value);
    const auth = entries.some(([key, operation]) => isAuthOperationField(key, operation));
    for (const [key, child] of entries) {
      Object.defineProperty(output, stripDiagnosticUrlQueries(key), {
        value:
          (header && key === '1') || isCredentialKey(key) || (auth && /^(?:args|params)$/i.test(key))
            ? '[REDACTED]'
            : visit(child),
        enumerable: !(value instanceof Error && /^(?:name|message|stack|cause)$/.test(key)),
        configurable: true,
        writable: true,
      });
    }
    return output;
  };
  try {
    return visit(input) as T;
  } catch {
    // Logging a lazy/host object must not throw from an existing error handler.
    return '[unserializable diagnostic]' as T;
  }
}

/** Console formatting must happen after redaction, including Error.config/data. */
export function diagnosticText(value: unknown): string {
  try {
    const safe = redactDiagnosticData(value);
    return typeof safe === 'string'
      ? safe
      : (JSON.stringify(safe, (_key, child) =>
          child instanceof Error
            ? {
                ...child,
                name: child.name,
                message: child.message,
                stack: child.stack,
                ...('cause' in child ? { cause: child.cause } : {}),
              }
            : child,
        ) ?? String(safe));
  } catch {
    return '[unserializable diagnostic]';
  }
}

/** Opt-in sink wrapper; unlike replacing global console this affects only its caller. */
export const diagnosticConsole = {
  log: (...args: unknown[]) => globalThis.console.log(...args.map((arg) => redactDiagnosticData(arg))),
  info: (...args: unknown[]) => globalThis.console.info(...args.map((arg) => redactDiagnosticData(arg))),
  warn: (...args: unknown[]) => globalThis.console.warn(...args.map((arg) => redactDiagnosticData(arg))),
  error: (...args: unknown[]) => globalThis.console.error(...args.map((arg) => redactDiagnosticData(arg))),
  debug: (...args: unknown[]) => globalThis.console.log(...args.map((arg) => redactDiagnosticData(arg))),
  trace: (...args: unknown[]) => globalThis.console.trace(...args.map((arg) => redactDiagnosticData(arg))),
};
