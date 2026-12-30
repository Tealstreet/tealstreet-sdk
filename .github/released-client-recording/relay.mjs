// Public market data REST for the test copy of the server, which our own relays rightly refuse.
// GET only, no headers passed on, on the runner's own docker network.
import { createServer } from 'node:http';

export const relayed = {};

export const startRelay = () =>
  createServer(async (request, response) => {
    const target = /^\/r+\/(https:\/\/.*)$/.exec(request.url)?.[1];
    if (!target || request.method !== 'GET') {
      console.log('relay refused', request.method, request.url.slice(0, 120));
      response.writeHead(404).end();
      return;
    }
    try {
      const answer = await fetch(target, { signal: AbortSignal.timeout(15_000) });
      const body = Buffer.from(await answer.arrayBuffer());
      const label = `${new URL(target).host} ${answer.status}`;
      relayed[label] = (relayed[label] ?? 0) + 1;
      response.writeHead(answer.status, { 'content-type': answer.headers.get('content-type') ?? 'application/json' });
      response.end(body);
    } catch (error) {
      console.log('relay failed', target.slice(0, 90), error.message);
      response.writeHead(502).end();
    }
  }).listen(8081, '0.0.0.0');
