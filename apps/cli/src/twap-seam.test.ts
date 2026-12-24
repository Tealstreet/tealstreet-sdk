import { readFileSync } from 'fs';
import { join } from 'path';
import { describe, expect, it } from 'vitest';

// Merge 43fb0925c (#6595) silently dropped this seam: repl.ts went back to an
// inline TwapOptions literal carrying ms where TwapInstance reads minutes, and
// every CLI TWAP stalled after its first slice. Reads source, as repl.ts parses
// argv and opens a terminal on import.
const repl = readFileSync(join(__dirname, 'repl.ts'), 'utf8');

describe('repl.ts TWAP seam', () => {
  it('builds every TwapInstance through twapTaskParamsToOptions', () => {
    const constructions = [...repl.matchAll(/new TwapInstance\(([\s\S]*?)\n\s*\(\) =>/g)];
    expect(constructions.length).toBeGreaterThan(0);
    for (const [, args] of constructions) expect(args).toContain('twapTaskParamsToOptions(');
  });

  it('never hands TwapInstance a raw task duration', () => {
    expect(repl).not.toMatch(/duration:\s*twapParams\.duration/);
  });
});
