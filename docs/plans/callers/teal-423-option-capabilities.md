# Option capability record (TEAL-423)

`safe_cex_engine::Capabilities.options` is now `Option<OptionCapabilities>`: the
option order shapes and reads a venue answers (chain, account-greek source, IV
orders, market orders, trigger orders, resting reduce-only, native amend, the
time-in-force set, RFQ). The engine refuses an option order the record lacks
`unsupported`/`notSent` before I/O. Bybit (options on) and Binance Options fill it.

Wire and JSON: the record travels as `optionCapabilities` (null without options)
beside the unchanged `options` boolean, and as a third CAPABILITIES word that older
readers ignore. A reader of an older engine sees no `optionCapabilities` key.

Callers:

- **NX** (`apps/web/src/utils/exchange/delegatedExchange.ts`, after the import):
  map `optionChain`/`optionExpiries` from `optionCapabilities?.chain` and
  `accountGreeks` from `optionCapabilities?.accountGreeks === 'venue'`, as
  `RustEngineExchange.capabilities` does, instead of from `options`.
- **Mobile**: the same mapping wherever it reads `fetchEngineCapabilities`.

Deletion prerequisites added: the `options` boolean (JSON key and CAPABILITIES
flag bit 10) can go only once every deployed DELEGATED client stops validating it
as a boolean; NX `delegatedExchange.ts` rejects the whole record without it.
