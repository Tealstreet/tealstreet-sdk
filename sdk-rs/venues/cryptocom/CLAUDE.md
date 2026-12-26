# Crypto.com agent notes

Crypto.com amend acks also answer the command and move no row, with the same 250 ms
and 2 s censuses (TEAL-226). See
[`sdk-rs/venues/cryptocom/README.md`](README.md#amend-acknowledgements-teal-226).

**Broker attribution.** Every create sends signed `params.broker_id`: Tealstreet's `TEAL`, or
the account's sub-broker code from `Options.broker_id` (`extra.cryptocomBrokerId`), which
`Cryptocom::new` drops unless it is 1-32 alphanumerics or `_`. The field is ccxt's, not in
Crypto.com's public docs. The tradetunnel's broker check (NX `infra/tradetunnel/src/broker.rs`)
lists the accepted codes, so a new sub-broker code needs a tunnel roll before it is assigned.
