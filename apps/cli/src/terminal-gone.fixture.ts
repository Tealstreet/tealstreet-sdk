// Run by terminal-gone.test.ts inside a real pty: a chase is running when its terminal hangs up.
// `detached` is a recorder or daemon started under nohup: it reads no stdin and outlives the hangup.
// `watch` is the REPL after a watch screen: the real WatchMode, then the real recreateReadline.
// The stub transport keeps every event local, so nothing reaches Sentry.
import { appendFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
import * as Sentry from '@sentry/bun';
import {
  endOnDeadTerminal,
  endQuietlyOnClosedOutput,
  isDeadTerminalError,
  onTerminalGone,
  stopOnce,
} from './broken-pipe';
import { recreateReadline } from './repl';
import { endReplSessionOnClose, setReplSessionStop } from './repl-session-end';
import { captureCliError, cliSentryOptions, flushCliSentry } from './sentry';
import { WatchMode } from './utils/watch-mode';

const [logPath, mode] = process.argv.slice(2);
const log = (line: string) => appendFileSync(logPath, `${line}\n`);

process.env.TEALSTREET_FORCE_SENTRY = '1';
// The CLI's own options, so Sentry's default uncaught-exception integration is installed as in a release.
Sentry.init({
  ...cliSentryOptions(),
  transport: () => ({
    send: async (envelope) => {
      for (const [item, payload] of envelope[1]) {
        if (item.type === 'event') log(`sentry-event ${(payload as Sentry.Event).exception?.values?.[0]?.value}`);
      }
      return {};
    },
    flush: async () => true,
  }),
});

// index.ts's crash handler, routed the same way.
process.on('uncaughtException', (error) => {
  if (isDeadTerminalError(error)) {
    log('terminal-error');
    return endOnDeadTerminal();
  }
  captureCliError(error, { handler: 'uncaughtException' });
  void flushCliSentry().finally(() => process.exit(1));
});
endQuietlyOnClosedOutput(() => 0);
process.on('exit', (code) => log(`exit ${code}`));

// A chase whose cleanup (cancelling its order, waiting for the venue) outlasts the hangup.
const stopChase = stopOnce(async () => {
  log('chase-stopping');
  await new Promise((resolve) => setTimeout(resolve, 300));
  log('chase-stopped');
});
onTerminalGone(stopChase);
if (mode === 'detached') {
  // Long enough for the driver to hang up, then finish on its own.
  const started = Date.now();
  const work = () => {
    process.stdout.write('recording\n');
    if (Date.now() - started < 1_500) setTimeout(work, 20);
    else {
      log('finished');
      process.exit(0);
    }
  };
  work();
} else if (mode === 'watch') {
  // startRepl's readline and stop, a watch screen of the chase, then the readline the REPL rebuilds.
  setReplSessionStop(stopChase);
  let replacing = false;
  const first = createInterface({ input: process.stdin, output: process.stdout });
  endReplSessionOnClose(first, () => replacing);
  const watch = new WatchMode({
    mode: 'repl',
    onCleanup: () => {
      replacing = true;
      first.close();
      replacing = false;
      recreateReadline();
      log('ready');
    },
  });
  watch.enter();
  watch.render('chasing');
  setTimeout(() => watch.exit(), 200);
} else {
  // The REPL's readline close, which EOF on a hung-up pty fires too, awaits the same stop.
  createInterface({ input: process.stdin }).on('close', async () => {
    await stopChase();
    process.exit(0);
  });

  // A watch screen redrawing the chase, toggling raw mode as watch mode does on enter and exit.
  let frame = 0;
  const render = () => {
    frame += 1;
    process.stdout.write(`chasing ${frame}\n`);
    process.stdin.setRawMode(frame % 2 === 0);
    setTimeout(render, 20);
  };
  render();
}
if (mode === 'crash') setTimeout(() => void (null as unknown as { boom(): void }).boom(), 100);
if (mode !== 'watch') log('ready');
