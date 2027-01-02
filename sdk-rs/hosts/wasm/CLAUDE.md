# CLAUDE.md: the wasm host and its frame reader

## A server may be newer than the app that reads it

Phones update late, and `js/wire.mjs` refuses a whole snapshot for one value it can't read: the account
then never loads (TEAL-1299).

**A server must not send a new value in any of these until a released phone app can read it.** They decide
how orders are sent, so an unknown value stays refused. Never map one to a value the reader knows.

- `CAPABILITIES`: `account`, `cancelAll`, `leverageQuery`, `maxLeverage`, `quantityUnits`
- `MARKETS`: a market's own quantity units
- a known section at a higher revision than the reader's
- `MANAGED_ORDERS`: a field of an order's owner

An unknown value of these only turns off what it describes, and the rest of the account loads:

| Field                                     | Read as       | What the user meets                               |
| ----------------------------------------- | ------------- | ------------------------------------------------- |
| `positionHistory`, `closedPositionFormat` | `unsupported` | no closed-position history                        |
| `fillHistoryTime`                         | `unknown`     | with the page's own engine, reading fills refuses |
| option `accountGreeks`, `rfq`             | `none`        | not offered; asking for greeks says the same      |

The fills read is refused only where the page's own engine would have to apply the rule. A read forwarded
to the server still goes out, because the server converts the window itself.

`RustEngineExchange` logs each such field once per account, with its number. A record that arrives as JSON
is not decoded here, so it keeps the newer name: test for the values you know (`unknownCapabilityFields`),
never for the absence of one.

## An engine is set up once, and never beside an unfinished setup

wasm-bindgen's web output keeps one module-wide memory, and the setup that ends last replaces it. A second setup started
beside a slow first one can therefore swap the memory of an engine that is already running. `js/family-loader.mjs` keeps
one setup per family and settles only when that setup has ended.

- **A download that delivers nothing for 20 s is aborted** and fails as `ENGINE_DOWNLOAD_STALLED`, so the next load
  starts a new one. It counts silence, not total time: a slow connection that keeps delivering is waited for.
- The loader fetches the file itself and hands the engine the response, so the browser still compiles while it arrives.
  Each web loader names the file beside the import (`fileOf`). A loader without it waits as before.
- **Not covered:** the small JavaScript file around the engine. An import cannot be aborted or started again.
