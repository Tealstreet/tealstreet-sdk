/**
 * Accounts this page removed that the hosted server may still run. A `dispose` sent while
 * offline, or into a dead socket, is lost, and a resumed session takes the account back with its
 * algos, so each removal stays owed until the server is known to have read it.
 */
export function createOwedRemovals(send: (message: object) => boolean) {
  /** Each account with the pong that will show the server has read its `dispose`. */
  const owed = new Map<string, number>();
  let pingsSent = 0;
  let pongsReceived = 0;

  /**
   * Call when an account is removed, connected or not. It releases only this session's hold, so an
   * account another device or tab holds keeps running. `signStop` asks for this page to sign the
   * cancels of algos this stops (`createSigningStops`); a repeat never does. False if not sent now.
   */
  function remove(accountName: string, signStop = false): boolean {
    owed.set(accountName, pingsSent + 1);
    return send({ t: 'dispose', d: { accountName, ...(signStop ? { signStop } : {}) } });
  }

  return {
    remove,
    /** While true, accept only frames and signing requests stamped with the current `instanceId`. */
    has: (accountName: string): boolean => owed.has(accountName),
    /**
     * Call on every open, after any `resume` frame and before any `init`, which would otherwise
     * adopt what was removed. Without a session to resume, the server has nothing left to stop.
     */
    connectionOpened(resuming: boolean): void {
      pingsSent = 0;
      pongsReceived = 0;
      if (!resuming) owed.clear();
      for (const accountName of owed.keys()) remove(accountName);
    },
    /** Call for every `ping` that was sent; the server answers each with one pong. */
    pingSent(): void {
      pingsSent++;
    },
    pongReceived(): void {
      pongsReceived++;
      for (const [accountName, pong] of owed) if (pong <= pongsReceived) owed.delete(accountName);
    },
    /** Call on the first snapshot stamped with a re-added account's own `instanceId`. */
    readmitted(accountName: string): void {
      owed.delete(accountName);
    },
  };
}

export type OwedRemovals = ReturnType<typeof createOwedRemovals>;
