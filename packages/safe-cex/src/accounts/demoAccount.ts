/**
 * Opens Tealstreet's built-in demo account (venue `paper`): `POST /v1/account` on
 * the demo service with the user's proxy JWT, idempotent per owner. The one copy
 * the web app and the CLI share. The origin matches the SDK's `Variant::Paper`.
 */
export const PAPER_SERVICE_ORIGIN = 'https://paper-tyo.tealstreet.io';

export type DemoAccountErrorReason = 'signed-out' | 'unavailable';

/** A refusal the user sees; `message` is the service's own text when it sent one. */
export class DemoAccountError extends Error {
  constructor(
    readonly reason: DemoAccountErrorReason,
    message: string,
  ) {
    super(message);
    this.name = 'DemoAccountError';
  }
}

export type DemoKey = { apiKey: string; apiSecret: string };

export type MintDemoKeyOptions = {
  getToken: () => Promise<string>;
  /** Development override; empty or absent uses the production service. */
  origin?: string;
  fetchImpl?: (input: string, init: RequestInit) => Promise<Response>;
};

const UNAVAILABLE = 'The demo account is unavailable right now';

const readError = async (response: Response): Promise<string | undefined> => {
  try {
    const body: unknown = await response.json();
    const error = (body as { error?: unknown } | null)?.error;
    return typeof error === 'string' && error ? error : undefined;
  } catch {
    return undefined;
  }
};

export const mintDemoKey = async ({ getToken, origin, fetchImpl = fetch }: MintDemoKeyOptions): Promise<DemoKey> => {
  let token = '';
  try {
    token = await getToken();
  } catch {
    token = '';
  }
  if (!token) throw new DemoAccountError('signed-out', 'Sign in to use the demo account');

  let response: Response;
  try {
    // The bearer is the only credential; the service sets no cookie and needs none.
    response = await fetchImpl(`${origin?.replace(/\/+$/, '') || PAPER_SERVICE_ORIGIN}/v1/account`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${token}` },
      credentials: 'omit',
    });
  } catch {
    throw new DemoAccountError('unavailable', UNAVAILABLE);
  }

  if (!response.ok) {
    const message = (await readError(response)) ?? UNAVAILABLE;
    throw new DemoAccountError(response.status === 401 ? 'signed-out' : 'unavailable', message);
  }

  const body = (await response.json().catch(() => null)) as Partial<DemoKey> | null;
  if (typeof body?.apiKey !== 'string' || !body.apiKey || typeof body.apiSecret !== 'string' || !body.apiSecret) {
    throw new DemoAccountError('unavailable', UNAVAILABLE);
  }
  return { apiKey: body.apiKey, apiSecret: body.apiSecret };
};

const nameKey = (name: string | undefined): string => name?.trim().toLocaleLowerCase() || '';

/**
 * `base`, or `base 2`, `base 3`... when taken. Saving under a taken name would
 * replace that account's keys; names compare trimmed and case-insensitively.
 */
export const freeDemoAccountName = (base: string, takenNames: readonly (string | undefined)[]): string => {
  const taken = new Set(takenNames.map(nameKey));
  let name = base;
  for (let n = 2; taken.has(nameKey(name)); n += 1) name = `${base} ${n}`;
  return name;
};
