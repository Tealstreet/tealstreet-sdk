// Joins ONE running server with a test account as the released app does, and prints whether
// balance, positions, orders and candles arrived. Read-only; see CLAUDE.md in this directory.
import { randomUUID } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { computeAddress } from 'ethers';
import WebSocket from 'ws';
import { appAt } from './released-reader.mjs';

const released = JSON.parse(readFileSync(new URL('./released-app.json', import.meta.url), 'utf8'));
const LISTS = ['balance', 'positions', 'orders'];

/** Resolves to whether everything arrived; `print` gets one line per item and never a credential. */
export async function checkServer({ url, account, print, timeoutMs = 60_000 }) {
  const { apiKey, secret, passphrase, proxyToken } = account;
  for (const field of ['exchange', 'apiKey', 'secret', 'proxyToken']) {
    if (typeof account[field] !== 'string' || !account[field]) throw new Error(`The account file has no ${field}`);
  }
  const exchangeName = account.exchange.toLowerCase();
  const say = (text) => {
    const hidden = [secret, proxyToken, passphrase, apiKey].filter(Boolean);
    print(hidden.reduce((line, value) => line.replaceAll(value, '[hidden]'), text));
  };
  const app = await appAt(released.sdkCommit);
  const { store, ingest } = app.account(exchangeName);

  const target = new URL('/account', url);
  target.protocol = target.protocol.replace(/^http/, 'ws');
  target.searchParams.set('proxyToken', proxyToken);
  const socket = new WebSocket(target);
  const accountName = `released-check-${randomUUID()}`;
  const send = (t, d) => socket.send(JSON.stringify({ t, d: { accountName, ...d } }));

  return new Promise((resolve) => {
    const waiting = [...LISTS, 'candles'];
    let joining = false;
    let candleSymbol;
    let candles = false;
    let done = false;
    const finish = (problem) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (problem) say(`FAIL ${exchangeName} ${waiting[0]}: ${problem}`);
      if (joining && socket.readyState === WebSocket.OPEN) {
        // Removing an account also stops its algos, so only one known to run none is removed.
        const idle = store.loaded.orders && !store.activeChasers.length && !store.activeTWAPs.length;
        if (idle) send('dispose', {});
        else say(`note ${exchangeName}: the account stays on the server, which erases its key after 48 h`);
      }
      socket.close();
      resolve(!problem);
    };
    const timer = setTimeout(() => finish(`nothing arrived within ${timeoutMs / 1000} s`), timeoutMs);

    const join = ({ publicKey, attemptId, bootId }) => {
      const sealed = app.sealDelegatedHandover({
        publicKey, attemptId, bootId, exchangeName, key: apiKey, secret, passphrase: passphrase || undefined,
      });
      joining = true;
      send('init', {
        exchangeName, key: apiKey, signingMode: 'delegated', sealed,
        ...(exchangeName.startsWith('hyperliquid') && { hyperliquidSignerAddress: computeAddress(secret).toLowerCase() }),
      });
    };
    const frame = ({ data, snapshot }) => {
      const rows = ingest(Buffer.from(data, 'base64'), snapshot);
      candles ||= rows.some((row) => row.symbol === candleSymbol);
      while (LISTS.includes(waiting[0]) && store.loaded[waiting[0]]) say(`ok   ${exchangeName} ${waiting.shift()}`);
      if (!candleSymbol) {
        const market = store.markets.find((row) => row.base === 'BTC' && row.active) ?? store.markets[0];
        if (!market) return;
        candleSymbol = market.symbol;
        send('msg', { op: 'subscribeOHLCV', data: { symbol: candleSymbol, interval: '1m' } });
      }
      if (waiting[0] === 'candles' && candles) {
        say(`ok   ${exchangeName} candles (${candleSymbol})`);
        finish();
      }
    };

    socket.on('open', () => send('msg', { op: 'delegated-key-req', data: { exchangeName } }));
    socket.on('message', (text) => {
      if (done) return;
      try {
        const { t, d } = JSON.parse(text);
        if (t !== 'msg' || d.accountName !== accountName) return;
        if (d.op === 'delegated-key') join(d);
        else if (d.op === 'frame') frame(d);
        else if (d.op === 'start-status' && d.data?.ok === false) finish(`the account did not start: ${d.data.detail}`);
        // Once frames arrive, an error is about one read; what is missing decides the result.
        else if (d.op === 'error' && (!candleSymbol || d.data?.[1]?.initRefused))
          finish(`the server refused: ${JSON.stringify(d.data)}`);
      } catch (error) {
        finish(error.message);
      }
    });
    socket.on('unexpected-response', (request, response) => {
      request.destroy();
      finish(`the server refused the connection: ${response.statusCode} ${response.statusMessage}`);
    });
    socket.on('close', (code, reason) => {
      const why = code === 4100 ? ': it is draining, or the router holds no lease for this user here' : '';
      finish(`the server closed the connection (${code} ${reason})${why}`);
    });
    socket.on('error', (error) => finish(`no connection: ${error.message}`));
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [url, file] = process.argv.slice(2);
  if (!url || !file) {
    console.error('usage: node --import tsx sdk-rs/harness/released-server.mjs <server url> <account file>');
    process.exit(2);
  }
  let account;
  try {
    account = JSON.parse(readFileSync(file, 'utf8'));
  } catch {
    // The parser's own message quotes the file, which holds the key.
    console.error(`cannot read ${file} as JSON`);
    process.exit(2);
  }
  process.exitCode = (await checkServer({ url, account, print: console.log })) ? 0 : 1;
}
