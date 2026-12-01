import { getProxyTokenFromConfig, getTealstreetApiBaseUrl, isLoggedIn } from './auth';
import { getPairingSecret } from './listener/state';

const ALLOWED_PLATFORMS = new Set(['darwin', 'win32', 'linux']);

/**
 * What became of this process's check-in. Anything but `ok` means a browser
 * or desktop app that has never paired with this CLI will not offer to
 * connect, so account sync cannot start from there.
 */
export type CheckinOutcome =
  | { kind: 'ok' }
  | { kind: 'not-logged-in' }
  | { kind: 'rejected-login'; status: 401 | 403 }
  | { kind: 'too-many-installs' }
  | { kind: 'unsupported-platform'; platform: string }
  | { kind: 'failed'; reason: string };

let outcome: Promise<CheckinOutcome> | null = null;

/**
 * Best-effort POST /api/cli/checkin so the web app knows this user
 * has the CLI running on this platform. Never throws and never blocks
 * startup. It does not print either, because it runs for every
 * subcommand: the REPL's listener reports a bad outcome through
 * `checkinOutcome()` (see `listener/index.ts`).
 *
 * Why: the web only probes `ws://127.0.0.1:53219` when this device has
 * paired before or a fresh check-in exists for its platform, so users who
 * never run the CLI get no connection errors. This function is how that
 * check-in is written. When it fails, first-time sync is impossible from
 * every browser, and for months that failure was silent (TEAL-54).
 *
 * It also registers this CLI's pairing secret (`listener/state.ts`), which only
 * a token from the CLI's own `login` may do. A browser pairs for the first time
 * only with a listener whose answer to its challenge the server verifies
 * against a secret registered under the user's login, so another local process
 * bound to the port cannot receive their keys.
 *
 * At most one check-in per CLI invocation (module-level latch).
 */
export function fireCheckin(): void {
  if (outcome) return;
  outcome = postCheckin();
}

/** The outcome of this process's check-in; `null` if `fireCheckin` never ran. */
export function checkinOutcome(): Promise<CheckinOutcome> | null {
  return outcome;
}

async function postCheckin(): Promise<CheckinOutcome> {
  if (!isLoggedIn()) return { kind: 'not-logged-in' };
  const token = getProxyTokenFromConfig();
  if (!token) return { kind: 'not-logged-in' };

  const platform = process.platform;
  if (!ALLOWED_PLATFORMS.has(platform)) return { kind: 'unsupported-platform', platform };

  try {
    const pairingSecret = getPairingSecret();
    const response = await fetch(`${getTealstreetApiBaseUrl()}/api/cli/checkin`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ platform, pairingSecret }),
    });
    if (response.ok) return { kind: 'ok' };
    // A restart sends the same token again; only a fresh `login` helps. 401: it
    // expired. 403: it was not minted by the CLI login, so it may not register
    // a pairing secret (a login from before pairing existed).
    if (response.status === 401 || response.status === 403) return { kind: 'rejected-login', status: response.status };
    // The server pairs at most ten installs per platform seen in 30 days.
    if (response.status === 409) return { kind: 'too-many-installs' };
    return { kind: 'failed', reason: `HTTP ${response.status}` };
  } catch (err) {
    return { kind: 'failed', reason: err instanceof Error ? err.message : String(err) };
  }
}

/**
 * The line the REPL prints for an outcome that stops browsers finding this
 * CLI, or `null` when there is nothing to say.
 */
export function describeCheckinProblem(result: CheckinOutcome, displayName: string): string | null {
  const consequence = `A browser or the ${displayName} desktop app that has not paired with this CLI before will not offer to connect, so accounts cannot sync from it`;
  switch (result.kind) {
    case 'ok':
      return null;
    case 'not-logged-in':
      return `listener: not logged in. ${consequence}. Run \`login\` with the same account you use in ${displayName}, then restart the CLI.`;
    case 'rejected-login':
      return `listener: ${displayName} rejected this CLI's login (HTTP ${result.status}). ${consequence}. Run \`login\` again, then restart the CLI.`;
    case 'too-many-installs':
      return `listener: ${displayName} already pairs the most CLI installs it allows on this platform in 30 days (HTTP 409). ${consequence}. Use an install that has paired before, or wait for an unused one to expire.`;
    case 'unsupported-platform':
      return `listener: account sync from ${displayName} is not available on ${result.platform}. Add accounts here with \`account add\`.`;
    case 'failed':
      return `listener: could not tell ${displayName} this CLI is running (${result.reason}). ${consequence}. Restart the CLI to retry, or add the account here with \`account add\`.`;
  }
}

/** Test hook. Do not call from product code. */
export function __resetCheckinFiredForTest(): void {
  outcome = null;
}
