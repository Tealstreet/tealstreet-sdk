// Invoked only by sentry.test.ts under Bun: the warning only prints on Bun. The stub
// transport keeps every event local, so nothing reaches Sentry.
import * as Sentry from '@sentry/bun';
import { cliSentryOptions } from './sentry';

// Release health also sends a session envelope; count only the captured event.
let events = 0;
Sentry.init({
  ...cliSentryOptions(),
  transport: () => ({
    send: async (envelope) => {
      for (const [item] of envelope[1]) if (item.type === 'event') events++;
      return {};
    },
    flush: async () => true,
  }),
});
Sentry.captureException(new Error('sentry fixture probe'));
await Sentry.flush(2000);
console.log(`EVENTS ${events}`);
