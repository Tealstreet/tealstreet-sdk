import { getTealstreetApiBaseUrl } from './auth';
import { cliUserAgent } from './version';

type SiteRequest = Omit<RequestInit, 'headers'> & { headers?: Record<string, string> };

/** The one way the CLI calls the web app's API: Bun's own user agent does not say who is asking. */
export const siteFetch = (path: string, init: SiteRequest = {}): Promise<Response> =>
  fetch(`${getTealstreetApiBaseUrl()}${path}`, { ...init, headers: { 'user-agent': cliUserAgent(), ...init.headers } });
