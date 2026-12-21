// Run by broken-pipe.test.ts: writes until its reader closes, like `tealstreet ... | head`.
import { endQuietlyOnClosedOutput } from './broken-pipe';

process.on('uncaughtException', (error) => {
  process.stderr.write(`crashed: ${error.message}\n`);
  process.exit(1);
});
endQuietlyOnClosedOutput(() => 0);
const line = `${'x'.repeat(1023)}\n`;
setInterval(() => {
  for (let i = 0; i < 64; i++) process.stdout.write(line);
}, 1);
