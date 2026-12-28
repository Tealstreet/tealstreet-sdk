# Native exchange server

**Change.** A new binary crate, `safe-cex-exchange-server` (bin `exchange-server`), at
`sdk-rs/hosts/server`. It serves today's `wss /account` envelope over FrameServer
accounts. Store data is base64 SCXF frames in `msg` op `frame`. `callMethod`
translates into engine commands. Private accounts sign through the client via
`safe-cex-remote-signer`, and routing comes from `safe_cex_native::resolve`.
`safe_cex_native::AccountHandle` gains `capabilities()` and `read()`.

**Callers.**
- The web hosted client (NX `hostedFrameClient`) connects to it at `wss://connect-tyo.tealstreet.io/account`.
- The image is `hosts/server/Dockerfile`.

**Algos.** chaser, TWAP and exec run per private account through an
`AccountPort` over `AccountHandle`. Disposal runs in order: TWAP `terminate_all`,
then chaser `shutdown`, then the scope, then the engine. `Change.fills` comes from
each flush frame's FILLS section (`safe_cex_engine::wire::fills`). Private-socket
health is reported as unknown, because the engine exposes none.

**Pacing.** Account starts run at about 7 per second per process, with up to 60 ms of jitter.

**Not yet wired.** Shared public feeds.

- `engine_options` (hosts/server/src/accounts.rs): the Hyperliquid builder fee goes out as an integer `feeTenthsBps`, since the registry parses it as u32; a fractional, negative or out-of-range fee falls back to the default builder, and an explicit 0 stays 0 (TEAL-927).
- `methods::translate` placeOrderWithClientOrderId: reads `clientOrderId` from the single order argument (base.ts shape), refuses a call without one, and replies `{orderIds, clientOrderId}` via `Reply::Placed`; `Plan::Command.returns_unit` became `reply: Reply`.
- `audit` (hosts/server/src/audit.rs): one `order audit` info line per order-affecting callMethod (at settle, or on refusal), per algo op (start/stop/terminate, socket close, dispose), and per algo-sent order command. Fields are allowlisted: user, account, venue, origin (`socket:N/client:M`, `socket:N`, `algo`), op, symbol, side, amount, price, clientOrderId(s), ids, leverage/isolated/hedged, and result (`ok` or error name/kind/message/outcome). `algos::run` takes `audit::Who` in place of venue and name; `AlgoInput::Op` carries `origin`.
