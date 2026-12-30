// Public market data REST for the test copy of the server, which our own relays rightly refuse.
// GET only, no headers passed on. The certificate is made here and trusted only by that copy.
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:https';

export const relayHost = 'relay.test.tealstreet.io';
export const relayed = {};

export const startRelay = () => {
  execFileSync(
    'openssl',
    ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', `/CN=${relayHost}`]
      .concat(['-addext', `subjectAltName=DNS:${relayHost}`, '-keyout', 'relay-a.txt', '-out', 'relay-b.txt']),
    { stdio: 'pipe' },
  );
  createServer({ key: readFileSync('relay-a.txt'), cert: readFileSync('relay-b.txt') }, async (request, response) => {
    const target = /^\/r\/(https:\/\/.*)$/.exec(request.url)?.[1];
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
  }).listen(8443, '0.0.0.0');
  const roots = [readFileSync('/etc/ssl/certs/ca-certificates.crt'), readFileSync('relay-b.txt')];
  writeFileSync('roots.txt', Buffer.concat(roots), { mode: 0o644 });
};
