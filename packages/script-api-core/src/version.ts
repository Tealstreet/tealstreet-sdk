/**
 * Independent of the npm `version` in package.json. Bumped only when the
 * runtime-visible CoreApi contract changes (additions allowed in minor,
 * breaking changes require major). Phase 1 ships the full read-side
 * surface + ApiProxy seam + targetCheck.
 *
 * 1.0.0 — Phase 1: read-side getters, ApiProxy + InProcessProxy, AdapterContext,
 *         targetCheck, accountResolver, utils, constants. Action/io/storage
 *         types ship but impls land in later phases.
 * 1.1.0 — Add typed Bybit BBO and TickSize execution controls to place-order
 *         inputs. Hosts pass these POJO fields through unchanged.
 * 1.1.1 — No contract change. `script.ts` gained a corrected doc-path
 *         reference when the types-bundle test moved to
 *         `packages/script-authoring`; bumped because `check:api-versions`
 *         watches the file, and a patch bump is cheaper than teaching the
 *         gate to distinguish comments from surface.
 * 1.2.0 — Three ADDITIVE order-flow extensions, all needed so the OEMS slice
 *         could be expressed on this surface rather than beside it:
 *         `CancelFilter.ids` cancels exactly the enumerated orders (the other
 *         fields are ignored when it is present); `setLeverage` takes an
 *         optional `side` for one leg of a hedge-mode position; and
 *         `UpdateOrderPatch` replaces `UpdateOrderOpts` in `updateOrder`,
 *         making `order` optional because every host discards it and
 *         re-resolves by id. Existing callers keep typechecking.
 * 1.3.0 — `PlaceOrderOptions` gains `triggerPrice` and `triggerType`, so a
 *         standalone stop-like order can be expressed here at all. safe-cex's
 *         `PlaceOrderOpts` has always carried both; omitting them meant every
 *         caller placing a bare stop had to go around this surface, which is
 *         how the CLI's `stop` command ended up sending an unrounded trigger.
 *         `triggerPrice` is rounded to the venue tick like `price`.
 * 1.3.1 — `api.constants.ExchangeName` gains `txflow`, matching the
 *         safe-cex ExchangeName union for the dev-only TxFlow scaffold.
 * 1.3.2 — `api.constants.ExchangeName` gains `binanceinverse`, matching the
 *         safe-cex ExchangeName union for Binance COIN-M inverse support.
 * 1.3.3 — `api.constants.ExchangeName` gains `binanceoptions`, matching the
 *         safe-cex ExchangeName union for Binance European options.
 * 1.4.0 — Add `ClosePositionOpts.percent`: partial native closes floor to
 *         the venue step; 100% preserves the full native position size.
 * 1.5.0 — Add id-targeted closes and optional host close-policy skip results.
 * 1.5.1 — `api.constants.ExchangeName` gains `derive`, matching the
 *         safe-cex ExchangeName union for the dev-only Derive scaffold.
 * 2.0.0 — Position greeks are each `number | null` (null is unpublished),
 *         gain `rho` and a `convention`, so a newly stamped script cannot load
 *         on a host that returns them as numbers with no rho (TEAL-424).
 * 2.1.0 — `placeOrder` / `placeOrders` results may carry `sizing`
 *         (`OpeningOrderSizing`): enforced risk mode sized an opening order
 *         down to fit the max loss instead of refusing it (TEAL-462, Sam
 *         2026-12-11). Hosts gate through `HostBindings.admitOpeningOrders`.
 * 2.2.0 — Acknowledged host policies dispatch closes immediately and report
 *         per-order parts on partial program batches. Only openings await
 *         their own acknowledgement; absent policies retain native batches.
 * 2.3.0 — `exchange.amendEntryStop(entryOrderId, stopPrice)` moves the stop
 *         loss attached to a resting entry by amending that stop's own row
 *         through `updateOrder`'s path (TEAL-541). An entry with no attached
 *         stop is refused; adding one is not supported.
 * 2.3.1 — `api.constants.ExchangeName` gains `paper`, matching the safe-cex
 *         ExchangeName union for the Tealstreet Demo account (TEAL-553).
 * 2.4.0 — `placeOrder` results may carry `cut` and `placeOrders` results `cuts`
 *         (`ReducedOrderCut`): resting orders made a reduce-only order go out
 *         smaller than asked, which used to be silent (TEAL-1174).
 * 2.4.1 — `getCombinedBalance` leaves the demo account out beside a real one,
 *         so a size taken from it is never based on demo money (TEAL-591).
 * 2.4.2 — `api.constants.ExchangeName` gains `okxspot` and `okxdemospot` (TEAL-756).
 * 2.5.0 — `cancelOrder` / `cancelOrders` may reject for an order that was
 *         already gone: on the venues `CoreExchange.cancelOrder` names, one that
 *         filled first (`causeCode: 'ORDER_GONE'`) or whose end is unconfirmed
 *         no longer resolves as cancelled (TEAL-1262). Orders may carry
 *         `positionSide`, the hedge leg the venue names (TEAL-487).
 *         `closePosition` failing on a later leg no longer reports the whole
 *         close as not sent; the error names the orders already sent
 *         (TEAL-1108). An order refused because the account's markets have not
 *         loaded says so (TEAL-1250).
 * 2.6.0 — `updateOrder` resolves with `UpdateOrderResult`: `sentSize`, the new
 *         total as sent, when the edit changed the size (TEAL-1400).
 * 2.6.1 — The reduce-only orders of one `placeOrders` call count each other.
 *         One the earlier orders leave nothing for is not sent and is named
 *         in `cuts` with `sentSize: 0`, or as `notSent` in `results` (TEAL-1534).
 * 2.7.0 — `cancelOrders` by `side` or `reduceOnly` leaves the stop and take
 *         profit attached to a waiting entry, unless the call cancels that
 *         entry too, and says how many stayed in `keptAttached` (TEAL-1576).
 */
export const CORE_API_VERSION = '2.7.0';
