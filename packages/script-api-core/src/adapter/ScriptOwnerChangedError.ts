/** Refusal before anything is sent: the account's connection is not the one the
 *  operation started on. Nothing reached the venue, so starting over is safe. */
export const ownerChangedBeforeSend = (account: string): Error =>
  new Error(`account '${account}' owner changed; start a new operation`);

/** The account's connection was replaced while a script run was in progress.
 *  Writes it already sent were kept and recorded; it may not be safe to rerun. */
export const ownerChangedDuringRun = (account: string): Error =>
  new Error(
    `account '${account}' owner changed during the run; writes already sent were kept and recorded. ` +
      'Check the account before running again',
  );

/**
 * A multi-leg write stopped because the account's connection was replaced after
 * some legs were sent. `partialOrderIds` are what the venue accepted for those
 * legs, named as on `ScriptBatchOrderError`; the remaining legs were never sent.
 */
export class ScriptOwnerChangedError extends Error {
  readonly partialOrderIds: readonly string[];

  constructor(method: string, account: string, sentLegs: number, orderIds: readonly string[]) {
    super(
      `${method}: account '${account}' owner changed after ${sentLegs} leg(s) were sent` +
        ` (order ids: ${orderIds.join(', ') || 'none'}); the remaining legs were not sent`,
    );
    this.name = 'ScriptOwnerChangedError';
    this.partialOrderIds = Object.freeze([...orderIds]);
  }
}
