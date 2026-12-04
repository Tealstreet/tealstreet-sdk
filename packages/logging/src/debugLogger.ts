import createHash from 'create-hash';

import { grafanaLog } from './log';
import { LogSeverity } from './LogSeverity';

// Conditional Sentry import - may not be available in all contexts
let Sentry: any;
try {
  Sentry = require('@sentry/nextjs');
} catch {
  // Sentry not available (e.g., in Web Workers)
  Sentry = undefined;
}

export enum DebugLevel {
  Local = 'Local',
  Warning = 'Warning',
  Error = 'Error',
  Info = 'Info',
}

interface DebugLoggerOptions {
  /** The prefix to use in console.log and Grafana logs */
  prefix: string;
  /** Function to check if console logging should be enabled */
  shouldLogToConsole?: (level: DebugLevel) => boolean;
  /** Whether to always enable console logging */
  enableConsoleLog?: boolean;
  /** Override for production check (for use in Web Workers) */
  isProduction?: boolean;
  /** Force external logging even in development */
  forceExternalLogging?: boolean;
  /** Whether to throttle duplicate messages (default: true) */
  throttleDuplicates?: boolean;
  /** Throttle interval in milliseconds (default: 15000) */
  throttleIntervalMs?: number;
  /** Sanitize the complete argument vector once, after gating and before every sink. */
  sanitizeArgs?: (args: any[]) => any[];
}

// Keep only a digest in the throttle map; stableHash caches reversible raw values.
function messageFingerprint(args: any[]): string | undefined {
  try {
    const seen = new WeakSet<object>();
    const serialized = JSON.stringify(args, (_key, value) => {
      if (typeof value === 'bigint') return `${value}n`;
      if (value && typeof value === 'object') {
        if (seen.has(value)) return '[Circular]';
        seen.add(value);
        if (value instanceof Error) return { ...value, name: value.name, message: value.message, stack: value.stack };
      }
      return value;
    });
    return createHash('sha256').update(serialized).digest('hex');
  } catch {
    // Uninspectable inputs still cross the sanitizer, without caching raw data.
    return undefined;
  }
}

/**
 * Creates a debug logger function that logs to console (conditionally) and Grafana
 *
 * @example
 * ```typescript
 * // Basic usage with custom condition
 * const debug = createDebugLogger({
 *   prefix: 'MyComponent',
 *   shouldLogToConsole: () => getDevOverrides().otherLogging
 * });
 *
 * // Always log to console
 * const debug = createDebugLogger({
 *   prefix: 'MyComponent',
 *   enableConsoleLog: true
 * });
 *
 * // Usage
 * debug(DebugLevel.Info, 'Something happened', { data: 123 });
 * debug(DebugLevel.Error, 'An error occurred', error);
 * ```
 */
export function createDebugLogger(options: DebugLoggerOptions) {
  const {
    prefix,
    shouldLogToConsole,
    enableConsoleLog = false,
    isProduction,
    forceExternalLogging,
    throttleDuplicates = true,
    throttleIntervalMs = 15000,
    sanitizeArgs,
  } = options;

  // Map to track throttled messages
  const throttledMessages = new Map<string, number>();

  return (level: DebugLevel, ...args: any[]) => {
    const logToConsole = level === DebugLevel.Error || enableConsoleLog || Boolean(shouldLogToConsole?.(level));
    let isDevelopment: boolean;
    let shouldForceExternal: boolean;
    if (typeof process !== 'undefined' && process.env) {
      isDevelopment = process.env.NODE_ENV !== 'production';
      shouldForceExternal = forceExternalLogging || process.env.NEXT_PUBLIC_FORCE_EXTERNAL_LOGGING === '1';
    } else {
      isDevelopment = isProduction === false;
      shouldForceExternal = forceExternalLogging || false;
    }
    const logExternally = level !== DebugLevel.Local && (!isDevelopment || shouldForceExternal);
    if (!logToConsole && !logExternally) return;

    // Create a unique key for the message
    const fingerprint = throttleDuplicates ? messageFingerprint(args) : undefined;
    if (fingerprint !== undefined) {
      const messageKey = `${level}:${fingerprint}`;
      const now = Date.now();
      const lastLogged = throttledMessages.get(messageKey);

      if (lastLogged !== undefined && now - lastLogged < throttleIntervalMs) {
        // Skip this message as it was recently logged
        return;
      }

      // Update the last logged time
      throttledMessages.set(messageKey, now);

      // Clean up old entries periodically
      if (throttledMessages.size > 100) {
        const cutoff = now - throttleIntervalMs;
        for (const [key, time] of throttledMessages.entries()) {
          if (time < cutoff) {
            throttledMessages.delete(key);
          }
        }
      }
    }
    // All sinks below consume the same detached diagnostic copy.
    args = sanitizeArgs ? sanitizeArgs(args) : args;
    if (logToConsole) {
      switch (level) {
        case DebugLevel.Warning:
          console.warn(`[${prefix}]`, ...args);
          break;
        case DebugLevel.Error:
          console.error(`[${prefix}]`, ...args);
          break;
        default:
          console.log(`[${prefix}]`, ...args);
          break;
      }
    }
    if (!logExternally) return;

    // Determine log severity
    let logSeverity: LogSeverity = LogSeverity.Info;
    if (level === DebugLevel.Warning) {
      logSeverity = LogSeverity.Warning;
    } else if (level === DebugLevel.Error) {
      logSeverity = LogSeverity.Error;
    }

    // Format message safely
    let errorObject: Error | null = null;

    const formatArg = (arg: any): string => {
      try {
        if (arg === null) return 'null';
        if (arg === undefined) return 'undefined';

        // Handle Error objects specially
        if (arg instanceof Error) {
          errorObject = arg; // Store for Sentry
          return `Error: ${arg.message}`; // Only log message to Grafana, not stack
        }

        // Handle primitive types
        if (typeof arg !== 'object') {
          return String(arg);
        }

        // For objects, use JSON.stringify with safety measures
        const seen = new WeakSet();
        return JSON.stringify(
          arg,
          (key, value) => {
            // Handle circular references
            if (typeof value === 'object' && value !== null) {
              if (seen.has(value)) {
                return '[Circular]';
              }
              seen.add(value);
            }

            // Redact potential sensitive fields
            if (
              key.toLowerCase().includes('key') ||
              key.toLowerCase().includes('secret') ||
              key.toLowerCase().includes('password') ||
              key.toLowerCase().includes('token')
            ) {
              return '[REDACTED]';
            }

            return value;
          },
          2,
        ).substring(0, 1000); // Limit length to prevent huge logs
      } catch {
        // If all else fails, just return a safe string
        return `[Object: ${arg?.constructor?.name || 'Unknown'}]`;
      }
    };

    const message = args.map(formatArg).join(' ');

    // Send error to Sentry if we have one
    // Only if Sentry is available (not in all Web Worker contexts)
    if (errorObject && level === DebugLevel.Error && typeof Sentry !== 'undefined') {
      // Check if we should send to Sentry
      const shouldSendToSentry =
        !isDevelopment ||
        shouldForceExternal ||
        (typeof process !== 'undefined' && process.env?.NEXT_PUBLIC_FORCE_SENTRY === '1');

      if (shouldSendToSentry) {
        Sentry.captureException(errorObject, {
          tags: {
            module: prefix,
            severity: 'error',
          },
          extra: {
            message,
            debugLevel: level,
          },
        });
      }
    }

    // Always log message to Grafana (without stack trace)
    if (message.length > 0) {
      grafanaLog(message, logSeverity, `[${prefix}] `);
    }
  };
}

// Re-export DebugLevel for convenience
export { DebugLevel as LogLevel };
