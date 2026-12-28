import { redactDiagnosticData } from '../utils/diagnosticRedaction';

export type SerializableWorkerError = {
  message: string;
  name: string;
  stack?: string;
};

const readStringProperty = (value: unknown, key: string): string | undefined => {
  if (!value || typeof value !== 'object') return undefined;
  const property = (value as Record<string, unknown>)[key];
  return typeof property === 'string' && property.length > 0 ? property : undefined;
};

export const serializeWorkerErrorForSentry = (
  error: unknown,
  fallbackMessage: string,
  fallbackName = 'Error',
): SerializableWorkerError => {
  const serialized: SerializableWorkerError = {
    message: readStringProperty(error, 'message') ?? fallbackMessage,
    name: readStringProperty(error, 'name') ?? fallbackName,
  };
  const stack = readStringProperty(error, 'stack');
  if (stack) serialized.stack = stack;
  return serialized;
};

type WorkerErrorOp = { op: 'error'; data: [message: string, options: Record<string, unknown>] };

/** Named parts, not a pair: after an auth-sounding message the policy would drop the options as its value. */
export const redactWorkerError = ({ op, data: [message, options] }: WorkerErrorOp): WorkerErrorOp => {
  const safe: { message: string; options: Record<string, unknown> } | string = redactDiagnosticData({
    message,
    options,
  });
  // The whole copy is omitted when it can't be inspected; the user still hears that something failed.
  return typeof safe === 'string' ? { op, data: [safe, {}] } : { op, data: [safe.message, safe.options] };
};
