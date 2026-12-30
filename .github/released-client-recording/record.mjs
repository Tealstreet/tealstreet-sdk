// record.mjs <image> <seconds>: public market data only. The server gets a throwaway key made here.
import { execFileSync, spawnSync } from 'node:child_process';
import { createSign, generateKeyPairSync } from 'node:crypto';
import { relayed, startRelay } from './relay.mjs';
import { chmodSync, createWriteStream, mkdirSync, readFileSync, writeFileSync } from 'node:fs';

const [image, seconds] = process.argv.slice(2);
const markets = {
  mexc: { BTCUSDT: 'BTC_USDT', DOGEUSDT: 'DOGE_USDT', PEPEUSDT: 'PEPE_USDT', BTCUSD: 'BTC_USD' },
  okx: { BTCUSDT: 'BTC-USDT-SWAP', DOGEUSDT: 'DOGE-USDT-SWAP', PEPEUSDT: 'PEPE-USDT-SWAP', BTCUSD: 'BTC-USD-SWAP' },
  bitrue: { 'E-BTC-USDT': 'E-BTC-USDT', 'E-DOGE-USDT': 'E-DOGE-USDT', 'E-1000PEPE-USDT': 'E-1000PEPE-USDT' },
  blofin: { BTCUSDT: 'BTC-USDT', DOGEUSDT: 'DOGE-USDT', PEPEUSDT: 'PEPE-USDT' },
};
const depth = {
  mexc: (s) => `https://contract.mexc.com/api/v1/contract/depth/${s}?limit=200`,
  okx: (s) => `https://www.okx.com/api/v5/market/books?instId=${s}&sz=200`,
  bitrue: (s) => `https://fapi.bitrue.com/fapi/v1/depth?contractName=${s}&limit=100`,
  blofin: (s) => `https://openapi.blofin.com/api/v1/market/books?instId=${s}&size=100`,
};
const now = () => Math.floor(Date.now() / 1000);
const klines = {
  mexc: (s) => `https://contract.mexc.com/api/v1/contract/kline/${s}?interval=Min1&start=${now() - 900}&end=${now()}`,
  okx: (s) => `https://www.okx.com/api/v5/market/candles?instId=${s}&bar=1m&limit=15`,
  bitrue: (s) => `https://fapi.bitrue.com/fapi/v1/klines?contractName=${s}&interval=1min&limit=15`,
  blofin: (s) => `https://openapi.blofin.com/api/v1/market/candles?instId=${s}&bar=1m&limit=15`,
};
const extra = {
  mexc: ['https://contract.mexc.com/api/v1/contract/ticker', 'https://contract.mexc.com/api/v1/contract/detail'],
  okx: ['https://www.okx.com/api/v5/market/tickers?instType=SWAP', 'https://www.okx.com/api/v5/public/instruments?instType=SWAP'],
  bitrue: ['https://fapi.bitrue.com/fapi/v1/contracts', ...['E-BTC-USDT', 'E-DOGE-USDT', 'E-1000PEPE-USDT'].map((s) => `https://fapi.bitrue.com/fapi/v1/ticker?contractName=${s}`)],
  blofin: ['https://openapi.blofin.com/api/v1/market/tickers', 'https://openapi.blofin.com/api/v1/market/instruments'],
};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const { privateKey, publicKey } = generateKeyPairSync('rsa', { modulusLength: 4096 });
// The image's own binary, with only its built-in public key replaced by the throwaway one of the same length.
const docker = (...args) => execFileSync('docker', args, { encoding: 'utf8' }).trim();
startRelay();
docker('create', '--name', 'server', '-p', '23456:23456', image);
const { Entrypoint, Cmd } = JSON.parse(docker('inspect', 'server'))[0].Config;
const path = [...(Entrypoint ?? []), ...(Cmd ?? [])].map((word) => word.split(' ').at(-1)).find((word) => word.endsWith('exchange-server'));
const binaryPath = path?.startsWith('/') ? path : '/usr/local/bin/exchange-server';
console.log('entry', Entrypoint, Cmd, binaryPath);
docker('cp', `server:${binaryPath}`, 'server.bin');
const binary = readFileSync('server.bin');
const begin = binary.indexOf('-----BEGIN PUBLIC KEY-----\nMIICIjANBgkqhkiG9w0BAQEFAAOCAg8AMIICCgKCAgEA');
const end = binary.indexOf('-----END PUBLIC KEY-----', begin) + 24;
const pem = Buffer.from(publicKey.export({ format: 'pem', type: 'spki' }).trim());
if (begin < 0 || pem.length !== end - begin) throw new Error(`public key not replaceable: ${begin} ${end - begin} ${pem.length}`);
pem.copy(binary, begin);
// Bitrue's REST uses our WebSocket tunnel; this copy sends it to the relay like the others.
const table = binary.indexOf('"bitrue": {');
const flag = binary.indexOf('"enforceWsTunnel": true', table);
if (table < 0 || flag < 0 || flag - table > 600) throw new Error(`bitrue route not found: ${table} ${flag}`);
binary.write('"enforceWsTunnel":false', flag, 'latin1');
const ours = 'https://fsjnpy143pbz-tyo.tealstreet.io/api/exchange_proxy';
let replaced = 0;
for (let at = binary.indexOf(ours); at >= 0; at = binary.indexOf(ours, at + 1), replaced++)
  binary.write('http://172.17.0.1:8081/'.padEnd(ours.length, 'r'), at, 'latin1');
console.log('entry relay address replaced', replaced);
writeFileSync('server.bin', binary, { mode: 0o755 });
chmodSync('server.bin', 0o755);
docker('cp', 'server.bin', `server:${binaryPath}`);
docker('start', 'server');
const part = (value) => Buffer.from(JSON.stringify(value)).toString('base64url');
const head = `${part({ alg: 'RS256', typ: 'JWT' })}.${part({ userId: 'recording', exp: now() + 900 })}`;
const token = `${head}.${createSign('RSA-SHA256').update(head).sign(privateKey, 'base64url')}`;
let health;
for (let i = 0; i < 60 && !health; i++) { await sleep(1000); health = await fetch('http://127.0.0.1:23456/health').then((r) => r.json()).catch(() => undefined); }
console.log('health', JSON.stringify(health));

mkdirSync('out', { recursive: true });
const run = async (venue) => {
  const file = createWriteStream(`out/${venue}.jsonl`);
  const write = (row) => file.write(`${JSON.stringify({ t: Date.now(), ...row })}\n`);
  const symbols = Object.keys(markets[venue]);
  const count = {};
  const accountName = `__pub_${venue}`;
  const socket = new WebSocket(`ws://127.0.0.1:23456/account?proxyToken=${token}`);
  let closed;
  socket.onmessage = ({ data }) => {
    write({ kind: 'ws', text: data });
    try { const m = JSON.parse(data); const op = m.d?.op ?? m.d?.msg?.op ?? m.t; count[op] = (count[op] ?? 0) + 1; if (/error|refus/i.test(op)) console.log(venue, data.slice(0, 300)); } catch {}
  };
  socket.onclose = (event) => { closed = `${event.code} ${event.reason}`; };
  await new Promise((resolve) => { socket.onopen = resolve; socket.onerror = resolve; });
  const send = (d) => socket.readyState === 1 && socket.send(JSON.stringify(d));
  send({ t: 'init', d: { accountName, exchangeName: venue, publicOnly: true } });
  await sleep(12_000);
  const msg = (op, data) => send({ t: 'msg', d: { op, accountName, data } });
  for (const symbol of symbols) {
    msg('subscribeOrderBook', { symbol });
    msg('subscribeOHLCV', { symbol, interval: '1m' });
    msg('callMethod', { requestId: `candles:${symbol}`, method: 'fetchOHLCV', args: [{ symbol, interval: '1m' }] });
  }
  const get = async (what, symbol, url) => {
    const from = Date.now();
    const body = await fetch(url, { signal: AbortSignal.timeout(8000) }).then((r) => r.text()).catch((error) => `failed: ${error.message}`);
    write({ kind: 'rest', what, symbol, from, body });
    return body.length;
  };
  const end = Date.now() + Number(seconds) * 1000;
  while (Date.now() < end) {
    await Promise.all(symbols.map((s) => get('depth', s, depth[venue](markets[venue][s]))));
    await sleep(1500);
  }
  await Promise.all(symbols.map((s) => get('klines', s, klines[venue](markets[venue][s]))));
  for (const url of extra[venue]) await get('extra', url, url);
  console.log(venue, JSON.stringify(count), 'closed', closed);
  socket.close();
  await new Promise((resolve) => file.end(resolve));
};
await Promise.all(Object.keys(markets).map((venue) => run(venue).catch((error) => console.log(venue, error))));
console.log('relayed', JSON.stringify(relayed));
console.log(spawnSync('docker', ['logs', '--tail', '40', 'server'], { encoding: 'utf8' }).stdout?.slice(-6000));
process.exit(0);
