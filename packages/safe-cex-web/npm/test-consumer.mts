// Installs the packed tarball into an empty project outside the repo, builds the README's example
// with Vite, and runs it in Chrome against a local stand-in for the exchange server:
//   node --import tsx test-consumer.mts [--tarball <file>] [--chrome <path>] [--keep]
import type { Market } from '@tealstreet/safe-cex/src/types';
import type { AddressInfo } from 'node:net';
import type { WebSocket } from 'ws';

import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import { actionHash } from '@tealstreet/safe-cex/src/__tests__/reference/hyperliquid/hyperliquid.signing';
import { ethers } from 'ethers';
import { WebSocketServer } from 'ws';

import { createMockMarket } from '../src/cosigned/testMarket.fixture';

const { values: args } = parseArgs({
  options: {
    tarball: { type: 'string' },
    chrome: { type: 'string', default: 'google-chrome' },
    keep: { type: 'boolean', default: false },
  },
});
const HERE = path.dirname(fileURLToPath(import.meta.url));
const packed = () =>
  path.join(
    HERE,
    'dist',
    readdirSync(path.join(HERE, 'dist')).find((n) => n.endsWith('.tgz'))!,
  );
const tarball = args.tarball ? path.resolve(args.tarball) : packed();

// Made up for this run: the wallet holds nothing and has approved nobody.
const agent = ethers.Wallet.createRandom();
const wallet = ethers.Wallet.createRandom().address;
const token = 'consumer-test-token';

const project = mkdtempSync(path.join(tmpdir(), 'cosigned-consumer-'));
const inProject = (command: string, ...argv: string[]) =>
  execFileSync(command, argv, { cwd: project, encoding: 'utf8', stdio: ['ignore', 'inherit', 'inherit'] });
const write = (file: string, text: string) => writeFileSync(path.join(project, file), text);

function buildProject(): string {
  const example = readFileSync(path.join(HERE, 'README.md'), 'utf8').match(/```ts\n([\s\S]*?)```/)?.[1];
  assert(example, 'the README has no example');
  mkdirSync(path.join(project, 'src'));
  write('src/trading.ts', example);
  write(
    'index.html',
    `<!doctype html>
<script>
  addEventListener('error', ({ message }) => fetch('/result', { method: 'POST', body: JSON.stringify({ error: message }) }));
  // Hyperliquid has never heard of this made-up API wallet: answer for it that the made-up wallet approved it.
  const venue = fetch;
  fetch = (url, init) =>
    String(init?.body).includes('"userRole"')
      ? Promise.resolve(Response.json({ role: 'agent', data: { user: '${wallet}' } }))
      : venue(url, init);
</script>
<script type="module" src="/src/main.ts"></script>
`,
  );
  write(
    'src/main.ts',
    `import { connect } from './trading';
const report = (result: object) => fetch('/result', { method: 'POST', body: JSON.stringify(result) });
const { url, token, ...keys } = await (await fetch('/account')).json();
connect({ url, getToken: async () => token, ...keys }).then(
  ({ exchange }) => report({ markets: exchange.store.markets.map((market) => market.symbol) }),
  (error: unknown) => report({ error: String(error) }),
);
`,
  );
  // Only `tsc` reads this one: nothing imports it.
  write(
    'src/types.ts',
    `import { type BaseExchange, type ExchangeName, type ExchangeOptions, OrderSide, OrderType } from '@tealstreet/cosigned-client';
import { HyperliquidApprovalError, prepareHyperliquidApprovals } from '@tealstreet/cosigned-client/hyperliquid';
export const orders = (exchange: BaseExchange) => [
  exchange.placeOrder({ symbol: 'BTC', side: 'buy', type: 'limit', amount: 1, price: 1 }),
  exchange.placeOrders([{ symbol: 'BTC', side: OrderSide.Sell, type: OrderType.Market, amount: 1 }]),
  // @ts-expect-error: not a side
  exchange.placeOrder({ symbol: 'BTC', side: 'long', type: 'limit', amount: 1, price: 1 }),
];
// @ts-expect-error: spot is part of hyperliquid
export const spot: ExchangeName = 'hyperliquidspot';
const keys = { key: '', secret: '' };
export const options: ExchangeOptions[] = [
  keys,
  { ...keys, enableSpotMarkets: true },
  // @ts-expect-error: the fee is not the app's to choose
  { ...keys, builderFeeExempt: true },
  // @ts-expect-error: nor is the builder
  { ...keys, hyperliquidBuilder: { address: '', feeTenthsBps: 0 } },
  // @ts-expect-error: nor is another venue's broker
  { ...keys, extra: { okxBrokerId: '' } },
];
export async function approve(account: string, sign: (typedData: string) => Promise<string>) {
  const prepared = await prepareHyperliquidApprovals({ account, chainId: 1, apiWallet: { name: 'app', validUntil: 0 } });
  const signatures: { fee?: string; apiWallet?: string } = {};
  for (const { kind, typedData } of prepared.requests) signatures[kind] = await sign(JSON.stringify(typedData));
  const { options: approved } = await prepared.submit(signatures);
  return approved satisfies ExchangeOptions | undefined;
}
export const isTaken = (error: unknown) => error instanceof HyperliquidApprovalError && error.code === 'nameTaken';
`,
  );
  write('package.json', JSON.stringify({ private: true, type: 'module' }));
  const compilerOptions = {
    strict: true,
    noEmit: true,
    target: 'esnext',
    module: 'esnext',
    moduleResolution: 'bundler',
    lib: ['esnext', 'dom', 'dom.iterable'],
    types: [],
    skipLibCheck: false,
  };
  write('tsconfig.json', JSON.stringify({ compilerOptions, include: ['src'] }));
  const install = ['install', '--silent', '--no-audit', '--no-fund', '--ignore-scripts'];
  inProject('npm', ...install, tarball);
  const modules = path.join(project, 'node_modules');
  const installed = readdirSync(modules).filter((name) => !name.startsWith('.'));
  assert.deepEqual(installed, ['@tealstreet'], 'the package installs something else');
  assert.deepEqual(readdirSync(path.join(modules, '@tealstreet')), ['cosigned-client']);
  inProject('npm', ...install, '--save-dev', 'vite@8.1.3', 'typescript@6.0.3');
  inProject('node_modules/.bin/tsc');
  inProject('node_modules/.bin/vite', 'build', '--logLevel=warn');

  const site = path.join(project, 'dist');
  const sizes = readdirSync(site, { recursive: true, encoding: 'utf8' })
    .map((file) => ({ file, stat: statSync(path.join(site, file)) }))
    .filter(({ stat }) => stat.isFile());
  assert.equal(sizes.filter(({ file }) => file.endsWith('.wasm')).length, 1, 'the build needs exactly one engine');
  console.log(`Vite build: ${sizes.length} files, ${sizes.reduce((sum, { stat }) => sum + stat.size, 0)} bytes`);
  return site;
}

type Statement = { kind: string; action: object; nonce: number; isMainnet: boolean };

/** Who signed a Hyperliquid action, worked out without the engine that signed it. */
function signerOf({ action, nonce }: Statement, signature: string): string {
  const digest = ethers.TypedDataEncoder.hash(
    { name: 'Exchange', version: '1', chainId: 1337, verifyingContract: ethers.ZeroAddress },
    {
      Agent: [
        { name: 'source', type: 'string' },
        { name: 'connectionId', type: 'bytes32' },
      ],
    },
    { source: 'a', connectionId: actionHash(action, null, nonce) },
  );
  return ethers.recoverAddress(digest, signature);
}

/** The hosted server's side of one join: a session, a snapshot and two signing requests. */
function answerJoin(socket: WebSocket, received: string[]): Promise<void> {
  const send = (t: string, d: object) => socket.send(JSON.stringify({ t, d }));
  const cancel = { type: 'cancel', cancels: [{ a: 4, o: 77 }] };
  const statement: Statement = { kind: 'l1', action: cancel, nonce: Date.now(), isMainnet: true };
  return new Promise((resolve, reject) => {
    const check = (raw: string) => {
      received.push(raw);
      const { t, d } = JSON.parse(raw);
      if (t === 'init') {
        assert.equal(d.exchangeName, 'hyperliquid');
        assert.equal(d.applicationId, wallet);
        assert.equal(d.key, agent.address);
        assert.equal(d.hyperliquidSignerAddress, agent.address, 'the client did not send its signer address');
        const { accountName, instanceId } = d;
        const sign = (id: string, toSign: string, outputFormat: string) =>
          send('sign-req', {
            ...{ type: 'ws-auth', exchangeName: 'hyperliquid', accountName, instanceId, id },
            wsAuth: { toSign, outputFormat },
          });
        sign('address', agent.address, 'hyperliquid-address');
        sign('cancel', JSON.stringify(statement), 'hyperliquid-l1');
        const markets: Market[] = [{ ...createMockMarket(), id: 'BTC', symbol: 'BTC' }];
        const data = Buffer.from(consumerFrame({ markets })).toString('base64');
        send('msg', { op: 'frame', accountName, instanceId, seq: 1, snapshot: true, data });
      } else if (t === 'sign-res') {
        assert.equal(d.error, undefined, `${d.id} was refused`);
        if (d.id !== 'cancel') return;
        assert.equal(signerOf(statement, d.wsAuthSignature), agent.address, 'another key signed');
        resolve();
      }
    };
    socket.on('message', (data) => {
      try {
        check(String(data));
      } catch (error) {
        reject(error);
      }
    });
    send('session', { resumeId: 'r', resumeProof: 'p' });
  });
}

const TYPES: Record<string, string> = { '.html': 'text/html', '.js': 'text/javascript', '.wasm': 'application/wasm' };

async function runInChrome(site: string): Promise<void> {
  let onResult: (result: { error?: string }) => void;
  const result = new Promise<object>((resolve, reject) => {
    onResult = (outcome) => (outcome.error ? reject(new Error(outcome.error)) : resolve(outcome));
  });
  const http = createServer((request, response) => {
    const name = new URL(request.url!, 'http://localhost').pathname;
    if (name === '/result') {
      let body = '';
      request.on('data', (chunk) => (body += chunk)).on('end', () => onResult(JSON.parse(body)));
      response.end();
    } else if (name === '/account') {
      const url = `ws://127.0.0.1:${(http.address() as AddressInfo).port}/account`;
      response.end(JSON.stringify({ url, token, wallet, apiWallet: agent.address, apiWalletKey: agent.privateKey }));
    } else {
      const file = path.join(site, name === '/' ? 'index.html' : path.normalize(name));
      const found = existsSync(file);
      response.writeHead(found ? 200 : 404, { 'Content-Type': TYPES[path.extname(file)] ?? 'text/plain' });
      response.end(found ? readFileSync(file) : undefined);
    }
  });
  const received: string[] = [];
  const sockets = new WebSocketServer({ server: http, path: '/account' });
  const joined = new Promise<void>((resolve, reject) => {
    sockets.on('connection', (socket, request) => {
      if (new URL(request.url!, 'http://localhost').searchParams.get('proxyToken') !== token)
        reject(new Error('the page did not send its access token'));
      answerJoin(socket, received).then(resolve, reject);
    });
  });
  await new Promise<void>((resolve) => http.listen(0, '127.0.0.1', resolve));
  const page = `http://127.0.0.1:${(http.address() as AddressInfo).port}/`;
  const flags = ['--headless', '--no-sandbox', '--enable-logging=stderr', '--remote-debugging-port=0'];
  const chrome = spawn(args.chrome, [...flags, `--user-data-dir=${path.join(project, 'chrome')}`, page], {
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  let log = '';
  chrome.stderr.on('data', (chunk) => (log += chunk));
  let timer: ReturnType<typeof setTimeout> | undefined;
  const failed = new Promise<never>((_, reject) => {
    chrome.on('error', reject);
    timer = setTimeout(() => reject(new Error('Timed out waiting for the page')), 45_000);
  });
  try {
    const [outcome] = await Promise.race([Promise.all([result, joined]), failed]);
    assert.deepEqual(outcome, { markets: ['BTC'] });
    assert(!received.join().includes(agent.privateKey.slice(2)), 'the private key left the page');
  } catch (error) {
    console.error(
      log
        .split('\n')
        .filter((line) => line.includes('CONSOLE'))
        .join('\n'),
    );
    throw error;
  } finally {
    clearTimeout(timer);
    const exited = new Promise((resolve) => {
      chrome.once('close', resolve);
    });
    if (chrome.kill()) await exited;
    sockets.clients.forEach((socket) => socket.terminate());
    http.close();
  }
}

try {
  await runInChrome(buildProject());
  console.log('The package installs, type-checks, builds, connects and signs outside the repo');
} finally {
  if (args.keep) console.log(`kept ${project}`);
  else rmSync(project, { recursive: true, force: true });
}
