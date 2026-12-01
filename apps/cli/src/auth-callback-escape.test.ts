import { expect, it } from 'vitest';

import { escapeHtml } from './auth';

// The OAuth callback page echoes `error`, which any page can put in a localhost link.
it('escapes the callback error before it reaches the page', () => {
  expect(escapeHtml(`<img src=x onerror="alert(1)">&'`)).toBe(
    '&#60;img src=x onerror=&#34;alert(1)&#34;&#62;&#38;&#39;',
  );
});
