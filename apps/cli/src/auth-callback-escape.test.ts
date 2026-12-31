import { expect, it } from 'vitest';

import { escapeHtml, stripControlChars } from './auth';

// The OAuth callback page echoes `error`, which any page can put in a localhost link.
it('escapes the callback error before it reaches the page', () => {
  expect(escapeHtml(`<img src=x onerror="alert(1)">&'`)).toBe(
    '&#60;img src=x onerror=&#34;alert(1)&#34;&#62;&#38;&#39;',
  );
});

// Review on #3948 at bdf1eb7e: the error is also printed, so no escape sequence reaches the terminal.
it('strips control characters before the callback error is printed', () => {
  expect(stripControlChars('denied\u001b]0;pwned\u0007\u001b[2J\r\n\u009b31m')).toBe('denied]0;pwned[2J31m');
});
