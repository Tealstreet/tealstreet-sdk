/**
 * The one reader of a number a trader types (TEAL-1156). It reads the whole text or refuses it:
 * `parseFloat` stops at the first character it does not know, so `87,500` became 87.
 *
 * No imports: `orderTokens.ts` bundles this for the router Worker (`orderCommandPurity.test.ts`).
 */

/**
 * An unsigned number, as regex source for the token shapes built on it. A comma is taken only as
 * clear grouping: `1,000,000` or `1,234.56`. `87,500` could mean 87500 or 87.5, so it never matches.
 * The grouped forms come first: unanchored, the plain form would match `1` out of `1,234.5`.
 */
export const ORDER_NUMBER = String.raw`(?:[1-9]\d{0,2}(?:,\d{3})+\.\d+|[1-9]\d{0,2}(?:,\d{3}){2,}|\d+(?:\.\d+)?)`;

const TYPED_NUMBER_RE = new RegExp(String.raw`^[+-]?(?:${ORDER_NUMBER}|\d+\.|\.\d+)$`);

/** The number `token` spells, or NaN. The caller strips a unit such as `$` or `%` first. */
export function parseOrderNumber(token: string | undefined): number {
  return token !== undefined && TYPED_NUMBER_RE.test(token) ? Number(token.replaceAll(',', '')) : NaN;
}

/**
 * `parseOrderNumber`, plus the exponent our own substitution writes for a tiny value
 * (`String(1e-7)` is `1e-7`): for a value that may come from a variable or a `$constant`.
 */
export function parseSubstitutedNumber(token: string | undefined): number {
  const typed = parseOrderNumber(token);
  const value = Number(token);
  return Number.isNaN(typed) && Number.isFinite(value) && String(value) === token ? value : typed;
}

const CLEAR_NUMBER_RE = new RegExp(`^${ORDER_NUMBER}$`);
// Digits and separators holding a comma, not part of a word: `1000PEPE,1INCH` has none, `slices=1,5` and `1,5h` do.
const COMMA_NUMBER_RE = /(?<![\w.,])[\d.,]*\d,[\d.,]*\d(?=(?:ms|[a-z])?(?!\w))/gi;

/** What to type instead of the first unclear comma number in `text`, in the command bar's words. */
export function commaNumberHint(text: string): string | undefined {
  const written = text.match(COMMA_NUMBER_RE)?.find((number) => !CLEAR_NUMBER_RE.test(number));
  if (written === undefined) return undefined;
  const dotted = written.replace(',', '.');
  if (/^[1-9]\d{0,2},\d{3}$/.test(written)) {
    return `${written} is unclear: type ${written.replace(',', '')} or ${dotted}`;
  }
  if (/^\d+,\d+$/.test(written)) return `Type ${dotted} instead of ${written}`;
  if (/^[1-9]\d{0,2}(?:\.\d{3})+,\d+$/.test(written)) {
    return `Type ${written.replaceAll('.', '').replace(',', '.')} instead of ${written}`;
  }
  return `"${written}" is not a number. Use a dot for decimals, like 1234.5`;
}
