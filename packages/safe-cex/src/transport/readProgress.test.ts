import type { HttpPacket, HttpResponse, PreparedHttp, Transport } from '@tealstreet/safe-cex-wasm/host';

import { expect, it } from 'vitest';

import { withReadProgress } from './readProgress';

const packet = (url: string, body?: string): HttpPacket =>
  ({ method: body ? 'POST' : 'GET', url, headers: {}, body, signal: new AbortController().signal }) as HttpPacket;
const drain = async ({ body }: HttpResponse) => {
  const chunks: number[] = [];
  if (body instanceof Uint8Array) chunks.push(...body);
  else for await (const chunk of body) chunks.push(...chunk);
  return chunks;
};
const setup = (response: () => HttpResponse) => {
  let count = 0;
  let watching = true;
  const inner = {
    request: async () => response(),
    prepareHttp: (): PreparedHttp =>
      ({ bind: () => ({ ready: () => true, dispatch: async () => response() }) }) as unknown as PreparedHttp,
  } as unknown as Transport;
  const transport = withReadProgress(
    inner,
    () => watching,
    () => (count += 1),
  );
  return { transport, count: () => count, loaded: () => (watching = false) };
};
const bytes = () => ({ status: 200, body: new Uint8Array([1, 2]) });

it('counts a prepared read, as the managed path sends it', async () => {
  const { transport, count } = setup(bytes);
  const prepared = await transport.prepareHttp!(packet('https://v/list?cursor=1'));
  expect(await drain(await prepared.bind(packet('https://v/list?cursor=1')).dispatch())).toEqual([1, 2]);
  expect(count()).toBe(1);
});

it('counts each page and body once, however a repeat is signed', async () => {
  const { transport, count } = setup(bytes);
  const send = async (url: string, body?: string) => drain(await transport.request(packet(url, body)));
  await send('https://v/list?limit=250&cursor=a');
  await send('https://v/list?limit=250&cursor=b');
  await send('https://v/info', '{"type":"meta"}');
  await send('https://v/info', '{"type":"state"}');
  expect(count()).toBe(4);
  await send('https://v/account?timestamp=1&recvWindow=5000&signature=aa');
  await send('https://v/account?timestamp=2&recvWindow=5000&signature=bb');
  await send('https://v/rpc', '{"id":1,"method":"balance","nonce":1,"sig":"aa"}');
  await send('https://v/rpc', '{"id":2,"method":"balance","nonce":2,"sig":"bb"}');
  expect(count()).toBe(6);
});

it('counts a streamed body only at its end, and passes every byte on', async () => {
  const { transport, count } = setup(() => ({
    status: 200,
    body: (async function* () {
      yield new Uint8Array([1]);
      yield new Uint8Array([2]);
    })(),
  }));
  const response = await transport.request(packet('https://v/list'));
  expect(count()).toBe(0);
  expect(await drain(response)).toEqual([1, 2]);
  expect(count()).toBe(1);
});

it('leaves traffic alone once the account has loaded', async () => {
  const { transport, count, loaded } = setup(bytes);
  loaded();
  await transport.request(packet('https://v/list'));
  expect(count()).toBe(0);
});
