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
