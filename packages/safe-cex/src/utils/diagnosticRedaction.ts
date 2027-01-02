// service-telemetry owns the one policy; never add a second matcher here.
import {
  createDiagnosticConsole,
  diagnosticText as sharedDiagnosticText,
  redactDiagnosticData as sharedRedactDiagnosticData,
} from '@tealstreet/service-telemetry/diagnostic-redaction';

// A request URL's query is never context here, so all of it goes.
const options = { dropUrlQueries: true };

export const redactDiagnosticData = <T>(input: T): T => sharedRedactDiagnosticData(input, options);
export const diagnosticText = (value: unknown): string => sharedDiagnosticText(value, options);
export const diagnosticConsole = createDiagnosticConsole(options);
