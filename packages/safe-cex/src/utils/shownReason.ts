import { diagnosticText } from './diagnosticRedaction';

const MAX_LENGTH = 200;
/** Far more than is shown, so a huge body costs little to scrub. */
const MAX_INPUT = 16_384;
const REQUEST_FAILED = 'HTTP request failed';
const UNREADABLE = '[unserializable diagnostic]';
const HTML = /<(?:!doctype\s+html|html|head|body|title|center|h1|script)\b/i;

/** A page says nothing a trader can use, so only its HTTP status is kept: before the markup, or in its heading. */
const pageReason = (text: string, start: number): string => {
  const status =
    /\bHTTP\D{0,3}([1-5]\d{2})\b/i.exec(text.slice(0, start))?.[1] ??
    /<(?:title|h1)\b[^>]{0,200}>[^<]{0,200}?\b([45]\d{2})\b/i.exec(text)?.[1];
  return status ? `HTTP ${status}` : REQUEST_FAILED;
};

/** Cuts at a nearby space where there is one, so the last value is not left in part. */
const bounded = (text: string): string => {
  if (text.length <= MAX_INPUT) return text;
  const space = text.lastIndexOf(' ', MAX_INPUT);
  return text.slice(0, space > MAX_INPUT - 1_024 ? space : MAX_INPUT);
};

/**
 * A failure's reason as a message may show it: short and free of account data. The cut to
 * the shown length comes after the scrubber, which must see whole values to recognize them.
 */
export const shownReason = (given: string): string => {
  const reason = bounded(given);
  const page = HTML.exec(reason);
  if (page) return pageReason(reason, page.index);
  let text = diagnosticText(reason);
  // A cut record the scrubber will not judge: keep the words before it.
  if (text === UNREADABLE) text = diagnosticText(reason.slice(0, reason.search(/[[{]/))).trim() || REQUEST_FAILED;
  const characters = Array.from(text);
  return characters.length > MAX_LENGTH ? `${characters.slice(0, MAX_LENGTH - 1).join('')}…` : characters.join('');
};
