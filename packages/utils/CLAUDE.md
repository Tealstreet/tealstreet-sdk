# CLAUDE.md — @tealstreet/utils

General-purpose utility functions for compression, formatting, account parsing, and API policy management.

- **Key files**:
  - `formatting/` — `formatPrice.ts`, `formatCurrencyValue.ts`, `formatCompact.ts`, `formatLargeAmounts.ts`, `formatAtStep.ts` (a price or amount in a message: the market's step plus two decimals, or 12 significant digits)
  - `accounts/` — `parseImportAccountData.ts`
  - `compression.ts`, `base64ToBlob.ts`, `stableHash.ts`, `sleep.ts`
  - `getApiPolicy.ts`, `getApiPolicyUrl.ts` — API endpoint configuration
- **Build**: `yarn build-force` (tsup)
- **Has barrel export** from `index.ts` (intentional — API surface)
- **Dependencies**: `@tealstreet/sleep`
