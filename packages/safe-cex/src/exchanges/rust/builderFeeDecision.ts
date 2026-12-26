import constructionRules from './construction-rules.json';

const rules = constructionRules.builderFee;

type AccountMode = keyof typeof rules.modes;
type FeeVenue = keyof typeof rules.venues;

/** Select the venue's fee protocol for the effective account mode and confirmed TS UID opt-out. */
export function builderFeeDecision(venue: string, mode: AccountMode, exempt: boolean): string | undefined {
  const selector = rules.modes[mode][Number(exempt)];
  if (selector !== 'venue' || !Object.hasOwn(rules.venues, venue)) return undefined;
  return rules.venues[venue as FeeVenue];
}
