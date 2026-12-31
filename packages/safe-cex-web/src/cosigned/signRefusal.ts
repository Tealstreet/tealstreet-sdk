/**
 * Why a COSIGNED sign-req was answered with `{id, error, reason}` instead of a signature (TEAL-174).
 * The box reads only `error`; `reason` is ours. Host-neutral: the hosted worker and the page share it.
 */
export type SignRefusalReason =
  // Hosted worker
  | 'no_account' // no registration for the request's account
  // Main-thread host client
  | 'undeliverable' // no current facade listener took it
  // Page
  | 'unsupported_type' // neither `http` nor `ws-auth`
  | 'delegated' // a Delegated registration never signs on the page
  | 'stale_registration' // the registration it was routed to has ended
  | 'engine_disposed' // the page engine has been disposed
  | 'no_key' // a public-data engine holds no key
  // Either
  | 'sign_failed'; // signing threw, or the engine returned an error

/**
 * A sign still running at SIGN_SLOW_AFTER_MS: reported, never refused. The box counts a refusal
 * toward disposing the account but reads silence as a slow page, and slow is not unable.
 */
export type SignDelayReason = 'page_sign_slow' | 'worker_sign_slow';

export const SIGN_SLOW_AFTER_MS = 10_000;

// Upper bound from the hosted box, which starts its deadline before the request reaches the browser.
export const SIGN_REQUEST_TIMEOUT_MS = 15_000;

export type SignRefusal = { id: string | undefined; error: string; reason: SignRefusalReason };

/** A refusal or delay reported to the page's telemetry. Never carries request contents. */
export type HostSignRefusalReport = {
  reason: SignRefusalReason | SignDelayReason;
  accountName?: string;
  exchangeName?: string;
  kind?: string;
};
