import { diagnosticText, redactDiagnosticData } from './utils/diagnosticRedaction';

export type CommandTelemetryIdentity = Readonly<{ instanceId: string; commandId: number }>;
export type CommandTelemetryObserver = (identity: CommandTelemetryIdentity) => void;

/**
 * Where safe-cex reports errors and product events. Nothing is sent unless the host
 * registers a sink with `setTelemetrySink`; the SDK never ships telemetry itself.
 */
export interface TelemetryContext {
  /** Page-engine correlation only; never derived from an account or its credentials. */
  engine?: { instanceId: string; commandId?: number };
  tags?: Record<string, unknown>;
  extra?: Record<string, unknown>;
}

export interface TelemetrySink {
  event?(name: string, data: Record<string, unknown>): void;
  captureException?(error: unknown, context: TelemetryContext): void;
}

let sink: TelemetrySink = {};

export const setTelemetrySink = (next: TelemetrySink): void => {
  sink = next;
};

export const reportEvent = (name: string, data: Record<string, unknown>): void => {
  sink.event?.(diagnosticText(name), redactDiagnosticData(data));
};

export const reportException = (error: unknown, context: TelemetryContext): void => {
  sink.captureException?.(redactDiagnosticData(error), redactDiagnosticData(context));
};
