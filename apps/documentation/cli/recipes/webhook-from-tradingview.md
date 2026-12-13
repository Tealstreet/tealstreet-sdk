---
title: Webhook from TradingView
---

TradingView alerts are no longer relayed to the CLI or to a browser tab. The
`webhook`, `webhook claim` and `webhook release` commands have been removed,
and the REPL no longer opens a connection to receive alerts.

Hosted TradingView webhooks now run on your DELEGATED session instead of on
a CLI or browser listener.

The CLI still runs **local hooks**: a fixed command fired by
`POST /hook/<id>` on the loopback listener. `127.0.0.1` is unreachable from
the public internet, so TradingView cannot call a local hook directly.

## Related

- [Operations → Hooks & webhooks](../operations/hooks-and-webhooks.md) — local hooks
