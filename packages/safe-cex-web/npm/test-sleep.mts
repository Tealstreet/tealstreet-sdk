// Checks what an order already sent reports when the device sleeps before its answer is read:
//   node --import tsx test-sleep.mts
import assert from 'node:assert/strict';

// A sleep moves every clock on, and on waking the overdue timers run before anything else does.
let slept = 0;
const RealDate = Date;
const realNow = performance.now.bind(performance);
globalThis.Date = class extends RealDate {
  constructor(...at: any[]) {
    super(...((at.length ? at : [RealDate.now() + slept]) as [number]));
  }
  static now = () => RealDate.now() + slept;
} as DateConstructor;
performance.now = () => realNow() + slept;
const timers = new Map<unknown, { run: () => void; dueAt: number }>();
const { setTimeout: later, clearTimeout: forget } = globalThis;
globalThis.setTimeout = ((fn: (...args: any[]) => void, ms = 0, ...args: any[]) => {
  const run = () => {
    timers.delete(handle);
    fn(...args);
  };
  const handle = later(run, ms);
  timers.set(handle, { run, dueAt: performance.now() + ms });
  return handle;
}) as typeof setTimeout;
globalThis.clearTimeout = ((handle: any) => {
  timers.delete(handle);
  forget(handle);
}) as typeof clearTimeout;
const wait = (ms = 50) => new Promise((resolve) => later(resolve, ms));
const sleep = (ms: number) => {
  slept += ms;
  const overdue = [...timers].filter(([, { dueAt }]) => dueAt <= performance.now());
  for (const [handle, { run }] of overdue.sort(([, a], [, b]) => a.dueAt - b.dueAt)) {
    if (!timers.has(handle)) continue;
    forget(handle as NodeJS.Timeout);
    run();
  }
};

const { actions, limitBuy, openClient, server, trader, tunnel, venue } = await import('./test-page.mjs');
later(() => {
  console.error('Timed out');
  process.exit(1);
}, 60_000);

const outcome = (sent: Promise<unknown>) =>
  sent.then(
    () => 'accepted',
    (error) => error.outcome,
  );
let issued = 0;
const flowstackToken = () => {
  const exp = Math.floor(Date.now() / 1000) + 3600 + ++issued;
  const part = (value: object) => Buffer.from(JSON.stringify(value)).toString('base64url');
  return `${part({ alg: 'RS256' })}.${part({ iss: 'https://api.flowstack.build', exp })}.signature`;
};

// Straight to the venue, and through the trade tunnel.
let answerDirect: () => void = () => {};
const routes = [
  {
    token: () => 'token',
    grace: 5_000,
    sent: actions,
    hold: () => (venue.answers = new Promise<void>((resolve) => (answerDirect = resolve))),
    answer: () => answerDirect(),
  },
  {
    token: flowstackToken,
    // The old connection closes sooner, because new orders wait for the next one.
    grace: 2_000,
    sent: tunnel.requests,
    hold: () => (tunnel.handle = (socket: any, nonce: string) => (tunnelled = { socket, nonce })),
    answer: () =>
      tunnel.reply(tunnelled!.socket, tunnelled!.nonce, {
        status: 200,
        headers: {},
        data_raw: JSON.stringify({
          status: 'ok',
          response: { type: 'order', data: { statuses: [{ resting: { oid: 77 } }] } },
        }),
      }),
  },
];
let tunnelled: { socket: any; nonce: string } | undefined;
for (const [index, { token, sent, hold, answer, grace }] of routes.entries()) {
  const client = openClient(token);
  let exchange = await trader(client, `Trader ${index}`);
  let result: Promise<string> | undefined;
  const start = async () => {
    const before = sent.length;
    result = outcome(exchange.placeOrder({ ...limitBuy, price: 50_000 + sent.length }));
    while (sent.length === before) await wait(10);
    await wait();
  };
  // The limit is 20 s. Waking soon after it counts as much as a long sleep, and a busy page is no sleep.
  for (const ms of [3_000, 21_500, 25_000, 28_000, 60_000]) {
    hold();
    await start();
    const connection = tunnel.socket;
    const hosted = server.inits.at(-1)!.socket;
    sleep(ms);
    await wait();
    answer();
    assert.equal(await result, 'accepted', `route ${index}: an answer that arrived was thrown away after ${ms} ms`);
    if (ms > 10_000) continue;
    await wait(200);
    assert.equal(server.inits.at(-1)!.socket, hosted, `route ${index}: a busy page opened a new connection`);
    assert.equal(tunnel.socket, connection);
  }

  // The guarantee: once the time runs out, the order is unknown and nothing is ever sent again.
  const staysUnknown = async (count: number) => {
    assert.equal(await result, 'unknown', `route ${index}`);
    sleep(60_000);
    await wait(500);
    assert.equal(sent.length, count, `route ${index}: an order without an answer was sent again`);
  };
  hold();
  await start();
  let count = sent.length;
  sleep(60_000);
  const woke = realNow();
  assert.equal(await result, 'unknown', `route ${index}`);
  const waited = realNow() - woke;
  assert(waited > grace - 500 && waited < grace + 2_000, `route ${index}: waited ${waited} ms for an answer`);
  await staysUnknown(count);

  // A device that keeps falling asleep gets three extensions, not one after another forever.
  // Another account, since the unknown order holds back new ones on the first.
  exchange = await trader(client, `Trader ${index} again`);
  hold();
  await start();
  count = sent.length;
  for (let slept = 0; slept < 4; slept++) {
    sleep(120_000);
    await wait();
  }
  assert.equal(await Promise.race([result, wait(1_000)]), 'unknown', `route ${index}: still waiting after four sleeps`);
  await staysUnknown(count);
  client.close();
}
console.log(
  'An order answered after a sleep is accepted; one without an answer is unknown within 5 s and never resent',
);
process.exit(0);
