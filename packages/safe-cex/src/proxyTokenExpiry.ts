import jwt from 'jsonwebtoken';

import { virtualClock } from './utils/virtualClock';

export const PROXY_TOKEN_REFRESH_BUFFER_MS = 60_000;

/** Shared proxy-JWT expiry contract for both token access paths. */
export function isTokenExpired(token: string, bufferMs = 0): boolean {
  if (!token) return true;

  try {
    const decoded = jwt.decode(token, { json: true });
    if (!decoded) return true;

    const expiration = (decoded.exp || 0) * 1000;
    return expiration <= virtualClock.getCurrentTimeMs() + bufferMs;
  } catch {
    return true;
  }
}
