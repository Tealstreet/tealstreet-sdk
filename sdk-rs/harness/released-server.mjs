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
const REMOVE = 'To remove it: stop any chase or TWAP there and run this command again, ' +
  'or add the account in the app as the same user and delete it there.';

/** `text` on one line without the account's values, addresses of servers, or anything as long as a key. */
function masked(text, values) {
  const forms = values.filter(Boolean).flatMap((value) => [value, JSON.stringify(value).slice(1, -1), encodeURIComponent(value)]);
  return forms.sort((a, b) => b.length - a.length)
    .reduce((line, value) => line.replaceAll(value, '[hidden]'), text)
    .replace(/\b(?:wss?|https?):\/\/[^\s"]+/gi, '[address]')
    .replace(/[\w+/=.-]{24,}/g, (run) => (/\d/.test(run) ? '[hidden]' : run))
    .replace(/\p{Cc}+/gu, ' ');
}

/** Resolves to whether everything arrived and the account was removed; `print` never gets a credential. */
export async function checkServer({ url, account, print, timeoutMs = 60_000, signal }) {
  const { apiKey, secret, passphrase, proxyToken } = account;
  for (const field of ['exchange', 'apiKey', 'secret', 'proxyToken']) {
    if (typeof account[field] !== 'string' || !account[field]) throw new Error(`The account file has no ${field}`);
  }
  const exchangeName = account.exchange.toLowerCase();
  const say = (text) => print(masked(text, [secret, proxyToken, passphrase, apiKey]));
  const app = await appAt(released.sdkCommit);
  const { store, ingest } = app.account(exchangeName);

  // The parser's own error carries the address, and this one gets the token.
  if (!/^(?:ws|http)s?:$/.test(URL.parse(url)?.protocol)) throw new Error('The server URL is not an http or ws address');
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
    let removalAnswered;
    const notes = new Set();
    const note = (text) => !notes.has(text) && notes.add(text) && say(`note ${exchangeName}: the server said: ${text}`);

    /** Removes the account and returns why it may still be there, if so. */
    const remove = async () => {
      if (socket.readyState !== WebSocket.OPEN) return 'the connection closed first';
      // Removing an account also stops its algos, so only one known to run none is removed.
      if (!store.loaded.orders) return 'its orders never arrived, so a chase or TWAP may be running';
      if (store.activeChasers.length || store.activeTWAPs.length) return 'a chase or TWAP is running';
      const answered = new Promise((answer) => { removalAnswered = answer; });
      const patience = setTimeout(removalAnswered, Math.min(timeoutMs, 10_000), false);
      send('dispose', {});
      // The answer lists the accounts this connection still holds.
      socket.send(JSON.stringify({ t: 'ping', d: {} }));
      const removed = await answered;
      clearTimeout(patience);
      return removed ? undefined : 'the server did not confirm the removal';
    };
    const finish = async (problem) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (problem) say(`FAIL ${exchangeName} ${waiting[0]}: ${problem}`);
      const kept = joining && (await remove());
      if (kept) say(`!!!! ${exchangeName}: THE ACCOUNT IS STILL ON THE SERVER: ${kept}. ${REMOVE}`);
      else if (joining) say(`ok   ${exchangeName} account removed from the server`);
      socket.close();
      resolve(!problem && !kept);
    };
    const timer = setTimeout(() => finish(`did not arrive within ${timeoutMs / 1000} s`), timeoutMs);
    signal?.addEventListener('abort', () => finish('stopped by hand'));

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
      try {
        const { t, d } = JSON.parse(text);
        if (t === 'pong') removalAnswered?.(!d.accounts.includes(accountName));
        if (t !== 'msg' || d.accountName !== accountName) return;
        const refused = d.op === 'error' && d.data?.[1]?.initRefused;
        // A refused account was never added, so there is none to remove.
        if (refused) joining = false;
        if (d.op === 'error' && (done || (candleSymbol && !refused))) note(JSON.stringify(d.data));
        if (done) return;
        if (d.op === 'delegated-key') join(d);
        else if (d.op === 'frame') frame(d);
        else if (d.op === 'start-status' && d.data?.ok === false)
          finish(`the account did not start: ${JSON.stringify(d.data.detail)}`);
        else if (d.op === 'error' && (!candleSymbol || refused)) finish(`the server refused: ${JSON.stringify(d.data)}`);
      } catch (error) {
        finish(error.message);
      }
    });
    socket.on('unexpected-response', (request, response) => {
      request.destroy();
      finish(`the server refused the connection: ${response.statusCode} ${response.statusMessage}`);
    });
    socket.on('close', (code, reason) => {
      removalAnswered?.(false);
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
  const stop = new AbortController();
  process.once('SIGINT', () => stop.abort());
  try {
    process.exitCode = (await checkServer({ url, account, print: console.log, signal: stop.signal })) ? 0 : 1;
  } catch (error) {
    console.error(masked(`cannot run the check: ${error.message}`, Object.values(account ?? {}).map(String)));
    process.exitCode = 2;
  }
}
