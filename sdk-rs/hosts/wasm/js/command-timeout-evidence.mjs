// What a timed command had reached when the host's caller deadline fired: closed
// fields only, never a URL, body or identifier (TEALSTREET-NEXT-ES4). Diagnostic
// evidence: it never changes the outcome, and `ownedSent: false` is not proof of notSent.
export const COMMAND_TIMEOUT_STAGES = Object.freeze(['accepted', 'signed', 'sent', 'response']);
const FIELDS = ['stage', 'ownedSent', 'unattributedSend', 'socketSend'];

/** A frozen copy of exactly the closed record, or undefined. */
export function commandTimeoutEvidenceOf(value) {
  try {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return undefined;
    const keys = Object.keys(value);
    if (keys.length !== FIELDS.length || !FIELDS.every((field) => keys.includes(field))) return undefined;
    const { stage, ownedSent, unattributedSend, socketSend } = value;
    if (!COMMAND_TIMEOUT_STAGES.includes(stage) || typeof ownedSent !== 'boolean'
      || typeof unattributedSend !== 'boolean' || typeof socketSend !== 'boolean') return undefined;
    return Object.freeze({ stage, ownedSent, unattributedSend, socketSend });
  } catch {
    return undefined;
  }
}

/** The evidence of a host command timeout; any other error carries none. */
export function commandTimeoutEvidenceFromError(value) {
  try {
    if (!value || typeof value !== 'object' || value.code !== 'COMMAND_TIMEOUT') return undefined;
    return commandTimeoutEvidenceOf(value.timeoutEvidence);
  } catch {
    return undefined;
  }
}
