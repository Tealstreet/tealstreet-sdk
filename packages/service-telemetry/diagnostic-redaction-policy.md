# Diagnostic role redaction

`redactDiagnosticData` is the single policy for Requests Log, Loki, diagnostic
console, Sentry events/breadcrumbs, worker diagnostics and exchange-server logs.
`diagnosticText` and `diagnosticConsole`
only format or forward copies produced by that function. It has one option, `dropUrlQueries`,
which drops every URL's whole query and fragment; safe-cex always sets it. Add no other
sink-specific switch.

Credential roles use case-insensitive name substrings (sign/signature, hmac,
proof, auth, JWT, token, key, passphrase, session, challenge, cookie, password, seed and mnemonic),
the short whole names in `isShortSecretName` (http-over-websocket `diagnosticUrl.ts`; add new ones there)
and authenticated header families. Independently of field names, remove long
hex (40+ characters, excluding constant low-entropy runs), signature-length 0x values, PEM blocks, JWTs, and base64 /
base64url runs of 32+ characters with at least 3 bits/character entropy. UUIDs,
short IDs, numbers, symbols and prices remain useful context. Base64 decoding
is bounded at four levels, 64 tokens and 4096 characters/token; mixed binary
content never skips credential inspection. Valid prefixed JSON is copied and
scrubbed; ambiguous credential text is discarded from its credential role to the
end (the span rule below). A role in the text before a JSON record drops the whole
record, even when that role's own value is already a `[REDACTED]` marker; a marker
is a label's complete value only when no record is glued to it.

**What must stay readable.** Traders and live listeners read these copies. An order id
named as one stays. In text it follows the whole word `order`, `orders` or `order id(s)`, alone or
after `client`, `algo`, `parent` or `link`, and is `0x` plus at most 40 hex characters or at most 40
word characters with a digit. In a field or list its name is one of `orderIdKeys` exactly, and it may
be `0x` plus at most 64 hex characters. The same run anywhere else, or a longer one, is redacted. A V8, Safari or Firefox frame with
a source or wasm coordinate (`stack`, or a lone `frame`) is judged per path segment, so a chunk
path survives; a line whose location holds a label is ordinary text. Error copies keep their `cause`. Snake-case field names are names at any length,
`parameterNames` is a list of names when every entry is letters, `_` and `-`, and `receiptKey` keeps the host's
`<uuid>:<instance>:<command>` form. A record after a `[venue]` tag is parsed like any other.

A passphrase or password named in prose loses the quoted value after it, or a next word that
holds a digit or an inner symbol; plain words (`Passphrase error`) stay. The word after `api key`, `api secret`, `api token`, `secret`,
`secret key` or `bearer` goes the same way, also when it mixes case (`abcDEF`) or runs to 16 letters; a shorter
one-case word cannot be told from prose and stays, except after `bearer`. `user:pass@host` without a scheme
loses everything before the `@`, for a name of at most 64
characters and a password of at most 256. A `bg_` name of 16 or
more characters after the prefix is redacted.

**What a sentence says about the account.** `redactAccountFacts` and its Rust copy
(`sdk-rs/engine/src/diagnostic/account_facts.rs`) judge text of two or more words, so an id alone in a
field stays. They hide a UUID where the sentence speaks of a key, an unlabelled run of 16 or more letters
and digits in mixed case, the number after `uid`, `user id`, `sub-account`, `account index` and the like (4 or more
digits after a bare `user` or `account`), an IP address where the sentence says `IP`, and the account, order and time
parameters of a request written as `a=1&b=2`. An id named as an order's or a request's stays. A JSON parser's message loses the input it
repeats. Change both copies together: one list of cases, `src/accountFactCases.json`, tests them.

Absolute and scheme-relative URL userinfo and credential query values are
scrubbed. Safe query context survives outside Sentry breadcrumb/exception and
request/Axios-context roles, which retain master's query-free route projection.
Existing redaction markers inside queries never become trailing URL punctuation.
One exception, `isReactProductionErrorMessage`: a string that is WHOLLY React's
`Minified React error #<code>; visit https://react.dev/errors/<code>?args[]=…`
template keeps its query, because Sentry's React decoder needs the args and
renders `<redacted>` without them (TEAL-557). Only listed codes qualify, with the
exact arity and every still-encoded arg in that code's closed set (void tag
names, `typeof` names, `HTML`/`text`, the three `<html|head|body>` literals,
fiber-tag numbers, and an empty trailing slot where React passes one). Free-form
codes (31's object keys and the like), other hosts, extra params and surrounding
text keep normal redaction.
Serialized SyntaxError / Sentry exception
records retain fixed metadata, never parser input excerpts. Copies never mutate
live signing, order or transport inputs, and diagnostic binary bodies are omitted.

Roles also preserve validated numeric CPU report counters only inside
`contexts.client_cpu_pressure`, and diagnostic correlation IDs in the fixed Loki
stream label schema. Breadcrumb request timing is scrubbed, event timing kept.
The standalone breadcrumb adapter supplies its schema role even without category.
Inspection-limit or host-object failures retain a fixed omitted breadcrumb, never
throw while extracting the redacted schema result.
The five exact top-level Sentry `tags.passphrase_*` shape fields retain only
master's closed string formats (length, boolean, autofill and entry mode).
The exact `key_check_path` and `signing_mode` tags likewise retain only the
existing add/engine/hosted and local/hosted_cosign/hosted_delegated enums.
The exact top-level `sign_refusal_source`, `sign_refusal_reason` and `sign_kind`
tags keep only NX's hosted-sign telemetry literals: source `host`/`page`, kind
`ws-auth`/`rest`/`other`, and reasons `no_account`, `undeliverable`,
`unsupported_type`, `delegated`, `stale_registration`, `engine_disposed`, `no_key`,
`sign_failed`, `page_sign_slow`, `worker_sign_slow`, `other` (the producer fallback).
Only a complete top-level three-part `fingerprint` with family `hosted-sign-slow`
or `hosted-sign-refused`, one of those sources and one of those reasons is exempt
from credential header/value-pair detection. All parts still cross text, value-shape
and parser-provenance scrubbing; other arrays retain credential-pair detection.
Nested copies, alternate spellings and credential-shaped values remain redacted.
Encoded aliases cannot overwrite an exact safe tag. Structured Sentry
`contexts.request.url` keeps master's query-free request-location projection.
A webhook URL's secret, the path segment after the id in `/hooks/v1/<id>/<secret>`
(REALTIME_EVENTS_v1 §13.3, TEAL-656), is replaced in every string and in `diagnosticUrl`'s
projection, whether its slashes are plain, JSON-escaped or percent-encoded; the id is kept.
The secret is too short for the value-shape rules, so this path rule is what removes it.
These rules live here and apply identically whichever sink invokes the function.

The venue audit fixtures cover every supported beta venue and alias, plus Bitrue's
retained signing carriers after SDK #3317 removed it from beta admission. Keep the
coverage check and output value-shape scanner: field-only assertions cannot
prove that compact or newly named signature fields are safe.

Console arguments cross the shared function as one argument vector, so a short
credential retains the role of its preceding header/field label even after a
context prefix. Do not redact arguments individually before spreading them.

Dynamic property names cross the same text/shape policy as values. Entries whose
keys contain credential material are omitted, avoiding collisions between
multiple redacted keys; input maps and safe entries remain unchanged.

Parser context is collected before copying sibling fields, so a process handler's
`reason: error.message` and Sentry `extra.reason` cannot recover a SyntaxError
excerpt. Discovery includes non-enumerable Error causes and AggregateError members,
using the same cycle and serialized-work bounds as enumerable children.
Fixed parser metadata is stable across repeated passes and carries no
stack excerpt. Validated source coordinates inside a non-parser stack retain
frame structure, while their text still crosses value-shape and URL redaction. A frame whose
function name repeats a parser's message loses the name and keeps its location.

Serialized parser context is pre-collected before sibling projections, independent
of property order. Prefix text cannot hide a later valid serialized record.
Discovery is bounded to four serialized levels, 64 parses and 65,536 characters
per candidate; exceeding a bound returns the existing omitted-diagnostic marker
rather than copying text whose parser provenance could not be established.
Bracketed or brace-bearing prefixes cannot hide a later serialized parser record:
each plausible JSON start consumes that same shared parse budget. Bracketed prose
whose first token cannot begin JSON (such as `[orders]` or `[REDACTED]`) does not
spend a parse attempt; discovery still scans inside and after it for records.
Discovery reads complete balanced JSON fragments, respecting quoted brackets and
escapes, so trailing log text or adjacent records cannot hide parser context.
Already-parsed fragments are skipped; nested records are inspected recursively.

The local exchange policy additionally treats case-insensitive `Authent*`, JWT,
and session field/header names as credentials (including GRVT's
`x-ts-grvt-session`). Auth/login operations discard positional `args`/`params`.
Serialized JSON crosses the same object policy, including nested JSON strings;
ambiguous prefixed or truncated credential text is discarded from the credential
role to the end. That cut FAILS CLOSED. The text before the earliest role (a
label, header tuple or auth operation) is kept only when `isSafeDiagnosticPrefix`
(http-over-websocket `diagnosticUrl.ts`, shared by all three redactors) finds it
plainly value-free: ASCII words of at most 15 letters, lowercase hyphen- or
underscore-joined words of at most 3 parts and 32 characters (`private-uninitialized`),
a lone `-`, numbers of at most 8
digits in all, with or without a decimal point (`0.0123`), a market symbol, a listed
contraction (`can't`) and `[tag]` tokens (`[lighter-robinhood]`). A market symbol is an optional
10, 100, 1000… multiplier, 2 to 10 capitals and a `USDT`, `USDC`, `USD` or `PERP` ending
(`1000PEPEUSDT`, `BTC-PERP`, `BTC-USDT-SWAP`), whose capitals are not themselves a credential word: an
order's refusal names its market and price, and without them the trader lost the reason.
Other mixed letters and digits, other uppercase joined words, paths, other
apostrophes, an assignment, quote, `%` escape, hex/base64 run, JWT, joined header
name (`X-CH-SIGN`), marker or non-ASCII lookalike redacts the whole string, as before:
short alphanumeric secrets are exactly what the check cannot tell apart.
A duration of at most eight digits in the exact `Exchange start timed out after
<seconds>s;` template is also context. The rest of the prefix must still pass the
same checks; arbitrary duration-shaped words remain disallowed. This preserves
the worker's timeout title and section names beside a redacted detail. Labelled
`accountId` and `subaccountId` values (including separator/case variants) are
redacted in text, query parameters and structured copies.
A label is kept only when letters-only and at most 15 characters. A text role used
to erase the whole string, so a worker error reached Sentry titled only
`[REDACTED]` (TEALSTREET-NEXT-E48); `Exchange Error: API key: [REDACTED]` is the
shape the cut exists for. A credential word anywhere in the kept prefix (`passphrase`,
`password`, `secret`, `listenKey`, `token`, `jwt`…, matched case-insensitively, by
hyphen/underscore/camelCase part, by substring for the long forms, and with - and _
stripped as the key matchers do, so `j-w-t` counts; `pw`, `passcode`, `creds`, `totp`,
`privkey` and `pkey` are included) is a label
without a separator, so it fails too (Review A @4d97f26f), with one exception: it reads
as prose when the word itself is made only of credential parts and the qualifiers
`api listen private access account sub ws`, and every word after it, to the end of the
prefix, is one of `is was are has does not invalid expired rejected missing failed
required denied revoked disabled mismatch error exist exists`, with at least one
(`API key is invalid (`). The run does not stop at punctuation: a token that is only a
leading `(` and trailing `.,:;!?)` (such as `(` or `,`) is skipped, and that punctuation
is stripped from words (`is:`, `expired,`). Any other punctuation token (`-`, `[`, `"`)
fails the exception, and a number is a value, not punctuation. The words after it are
still judged (`password is: <value>` and `token expired, <value>` go
whole; Review A and B @f831ee80). Checking only the next word would keep
`password is <value>`. `for` is not in the set: it begins an object phrase
(`Signature for this request`) that is never all closed-set words, so it would make no
real message readable, and the set stays minimal.
`Unauthorized`/`unauthorised` are not credential words; `authorization` is.

**Accepted residuals (Review A @4d97f26f).** With no credential word in the prefix,
these shapes are kept even when they happen to hold a value, because the predicate
cannot tell them from prose: a lone letters-only word of at most 15 letters; a number
of at most 8 digits (so a short numeric PIN); a word shaped as a market symbol; a `[tag]` token; a lowercase joined word
of at most 3 parts and 32 characters (`correct-horse-battery`); and any of these with
trailing `.,:;!?)` stripped (`Hunter!` counts as a word). Also kept: a plain word after
`Unauthorized`, which is not a credential word (`Unauthorized hunterword apiKey=x`),
and a value placed before a credential word that reads as prose
(`hunterword password is invalid apiKey=x`), since that value is judged as a plain
word (Review A @f831ee80). No exchange key, secret,
signature or token format fits them. The safe-cex `span-fail-closed` test pins each
boundary. Decoded text is never emitted beside a redaction: if a decoding layer and
any redaction meet, the whole string goes. Before a JSON record, any change an inner
pass made to the prefix is a cut: the record is dropped even when the URL pass
already erased the label (Review B @6c82310d); an unchanged prefix's labels are
found by the ordinary search. Parser-provenance and `SyntaxError`
text still lose the whole string.
The safe-cex `span-fail-closed` test compares all three redactors against frozen
merge-base copies over a generated corpus; keep it when changing the cut. This includes an
API-key/secret/passphrase assignment whose closing quote was clipped; only an
already-redacted value may remain after the shared string scrubber. Unlabelled
base64url JSON/JWT strings and clipped prefixes are discarded conservatively,
before downstream length limits can retain part of a token. Property names cross
the same text projection before object serialization can clip a credential. Keep the final
Requests Log and Loki sink regressions for the actual exchange auth shapes.

Text key boundaries must not consume the separator needed by a following key
(`error:apiKey=`). Ambiguous auth text uses the same operation keys (including
`type`) and auth/login value predicate as structured frames, before any caps.

This is for diagnostic copies and persisted snapshots, never signing inputs or
the live trading transport. Keep timestamps and ordinary IDs intact. Callers
that need a stronger schema should project only their known fields first.

## Closed omission outcomes

`redactDiagnosticDataWithOutcome` runs that same policy once. Success returns
`status: redacted` and the detached copy; refusal returns `status: omitted`, the
existing marker and only closed metadata: reason (`serialized_depth`,
`serialized_size`, `parser_budget`, `inspection_failure`) and stage
(`parser_inspection`, `copy`). Arbitrary thrown values are never read or coerced.
The legacy `redactDiagnosticData` still returns exactly the outcome's value.
No sink behavior, parser limits, credential matching or grouping changes here.

`inspectedStringBytes` counts UTF-8 bytes of unique string values reached by
parser discovery, including decoded nested JSON strings, capped at 1,048,576.
`byteCountCapped` means additional bytes were encountered. This is partial work,
not total input/serialized size: inaccessible properties, property names and
unvisited siblings are not counted. Accounting reads no objects again and does
not encode or serialize a raw payload. Metadata never carries input excerpts,
property paths, exception text or inferred producer labels; consumers supply
closed producer labels at their own boundary.
