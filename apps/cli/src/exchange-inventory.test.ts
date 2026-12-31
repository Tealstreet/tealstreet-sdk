import { expect, it } from 'vitest';

import { getSupportedExchangeInfos } from '@tealstreet/cli-core';
import { isBetaVenue } from '@tealstreet/safe-cex/src/exchanges/rust/betaVenues';
import { getSupportedExchangeNames } from './exchange-factory';

it('lists Derive in the CLI with its LOCAL account credentials', () => {
  expect(getSupportedExchangeNames()).toContain('derive');
  expect(getSupportedExchangeInfos().find(({ exchange }) => exchange === 'derive')).toMatchObject({
    exchange: 'derive',
    displayName: 'Derive',
    requiredFields: ['apiKey', 'apiSecret', 'applicationId'],
    optionalFields: expect.arrayContaining(['subaccount', 'testnet']),
  });
  expect(isBetaVenue('derive')).toBe(true);
});
