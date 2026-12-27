import type { HttpPacket, HttpResponse, PreparedHttp, Transport } from '@tealstreet/safe-cex-wasm/host';

/** Values a signed read changes on every send, which would make a repeat look like a new read. */
const VOLATILE =
  /(["?&]?\b(?:timestamp|signature|sign|sig|nonce|recv_?window|expires|expiry)"?\s*[=:]\s*"?|"id"\s*:\s*)[^&",}]*/gi;

const readKey = ({ method, url, body }: HttpPacket) =>
  `${method} ${url} ${typeof body === 'string' ? body : ''}`.replace(VOLATILE, '$1');

/**
 * Calls `onNewRead` when a read finishes that had not finished before (TEAL-119). A venue polled
 * over and over with the same answer is not getting anywhere, so a repeat does not count, and
 * neither does a refusal or a body that breaks off. Only looks while `watching`, and each
 * response goes on unchanged.
 */
export const withReadProgress = (transport: Transport, watching: () => boolean, onNewRead: () => void): Transport => {
  const finished = new Set<string>();
  const observed = (packet: HttpPacket, sent: Promise<HttpResponse>): Promise<HttpResponse> => {
    if (watching()) return sent.then((response) => observe(packet, response));
    finished.clear();
    return sent;
  };
  const observe = (packet: HttpPacket, response: HttpResponse): HttpResponse => {
    if (response.status < 200 || response.status >= 300) return response;
    const done = () => {
      const key = readKey(packet);
      if (finished.has(key)) return;
      finished.add(key);
      onNewRead();
    };
    const { body } = response;
    if (body instanceof Uint8Array) {
      done();
      return response;
    }
    return {
      ...response,
      body: (async function* () {
        yield* body;
        done();
      })(),
    };
  };
  // Members are forwarded explicitly: a class instance's methods do not spread.
  const prepared = (inner: PreparedHttp): PreparedHttp => ({
    expiresAt: inner.expiresAt,
    bind: (packet) => {
      const bound = inner.bind(packet);
      return {
        ready: () => bound.ready(),
        ...(bound.admitDispatch ? { admitDispatch: (handoff: () => void) => bound.admitDispatch!(handoff) } : {}),
        dispatch: () => observed(packet, bound.dispatch()),
        ...(bound.cancel ? { cancel: () => bound.cancel!() } : {}),
      };
    },
    ...(inner.cancel ? { cancel: () => inner.cancel!() } : {}),
  });
  return {
    ...transport,
    request: (packet) => observed(packet, transport.request(packet)),
    ...(transport.prepareHttp
      ? {
          prepareHttp: (packet: Parameters<NonNullable<Transport['prepareHttp']>>[0]) => {
            const inner = transport.prepareHttp!(packet);
            return inner instanceof Promise ? inner.then(prepared) : prepared(inner);
          },
        }
      : {}),
  };
};
