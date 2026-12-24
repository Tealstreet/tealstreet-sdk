# MEXC agent notes

MEXC has no regular-limit modify. A limit amend that would cancel first reads the live band
(`maxBidPrice`/`minAskPrice` from the contract ticker) and refuses `NotSent` past it or when it
cannot be read; computing it from cached quotes failed live (TEAL-29).
See `sdk-rs/venues/mexc/README.md` "Limit amends".
