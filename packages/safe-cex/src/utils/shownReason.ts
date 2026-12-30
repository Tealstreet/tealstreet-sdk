import { diagnosticText } from './diagnosticRedaction';

const MAX_LENGTH = 200;
const HTML = /<(?:!doctype\s+html|html|head|body|title|center|h1|script)\b/i;

/** A page says nothing a trader can use, so only its HTTP status is kept: before the markup, or in its heading. */
const pageReason = (text: string, start: number): string => {
  const status =
    /\bHTTP\D{0,3}([1-5]\d{2})\b/i.exec(text.slice(0, start))?.[1] ??
    /<(?:title|h1)\b[^>]{0,200}>[^<]{0,200}?\b([45]\d{2})\b/i.exec(text)?.[1];
  return status ? `HTTP ${status}` : 'HTTP request failed';
};

/**
 * A failure's reason as a message may show it: short and free of account data. The cut comes
 * after the scrubber, which must see whole values to recognize them.
 */
export const shownReason = (reason: string): string => {
  const page = HTML.exec(reason);
  if (page) return pageReason(reason, page.index);
  const characters = Array.from(diagnosticText(reason));
  return characters.length > MAX_LENGTH ? `${characters.slice(0, MAX_LENGTH - 1).join('')}…` : characters.join('');
};
