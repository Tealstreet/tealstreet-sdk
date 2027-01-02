# WASM cap history

Append-only provenance for `wasm-caps.json`. Until the generated-caps cutover (AGT-23),
every cap raise was a hand-edited, vetoable commit to `wasm-budget.mjs` whose comments are
preserved verbatim below; the per-round measurement census tests they referenced
(`wasm-budget.test.mjs` at `d68c0f8d2053`) remain in git history. After the cutover the
`WASM caps` workflow raises caps from master CI measurements; its bot PRs carry their own
measurement tables, so new rows here are only needed for a hand-approved ceiling change.

## 2027-01-02 — #5079 raises combined for the look at the exchange's own order list

The same code as in the ApeX entry below, compiled for every venue: it adds about 104 KB here. Master `c4f79727` measures
[25585029 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/53248960977/job/164901797206), 55931 B under the cap. CI measured
#5079 (`40fc059b`) at the size below, 48288 B over. The cap is rule 17 on that: plus the 131072 B reserve, rounded up to a KiB. #5110,
merged into this branch since, is not in that size; the reserve holds it.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [25689248](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/53257494657/job/164928924955) | 25640960 | 25821184 |

## 2027-01-02 — #5079 raises ApeX for the look at the exchange's own order list

A cancel of every order on a symbol now also reads the exchange's own order list, cancels what ours lacks and says so when that
list can't be read whole. The code is in the engine, so every module has it. ApeX's own cancel of a symbol needs no such look, but
#5089, which builds on this, uses it there for a cancel of the whole account. Master `c4f79727` measures
[3193348 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/53248960977/job/164901797710), 18940 B under the cap. CI measured
#5079 (`5c30fa02`) at the size below, 1901 B over. Keeping the new helpers out of line saved only 206 B, so that was dropped. The
cap is rule 17 on the measured size: plus the 131072 B reserve, rounded up to a KiB. Every other module fits its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | [3214189](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/53245145936/job/164890708587) | 3212288 | 3345408 |

## 2027-01-01 — combined is raised once for the fixes of one evening

Several engine fixes merge today, and each adds a little to this module. Master `c18bef1b` left about 10 KB under the cap, so #5079,
#5100 and #5110 are over it in CI for the same reason. This raises it once for all of them, ahead of their merges. CI measured
#5079 (`79efdf0a`), the largest head so far, at the size below, 61720 B over: a cancel of a whole symbol now also reads the
exchange's own order list (TEAL-1215). The cap is rule 17 on that: plus the 131072 B reserve, rounded up to a KiB. #5089
builds on #5079 and adds about 37 KB more, which the reserve holds. The family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [25509144](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/53157681121/job/164611301860) | 25447424 | 25640960 |

## 2026-12-31 — #4804 raises combined for a filled part's own stop before a cancel

A cancel of a partly filled order now places the filled part's stop first on BloFin too, from the engine's shared `cover`
module (TEAL-1292). Master `f7a52fd5` measures
[25030312 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52977806203/job/164029774034), 15704 B under its cap; #4804
adds 68889 B. CI measured `c76be3bb`, which has that master merged in, at the size below, 53185 B over. The cap is rule 17 on
that: plus the 131072 B reserve, rounded up to a KiB. #5005 raised the cap to 25161728
meanwhile, and the higher one stays. The family caps are the bot's from #5005.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [25099201](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52980362543/job/164038121867) | 25046016 | 25230336 |

## 2026-12-31 — #4977 raises Bitrue and Kraken after another merge of master

With master `1b64b665` merged in, CI measured `5aa5e186` at the sizes below. That master measures
[2789054 B and 3101112 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52940459020); Bitrue's managed connections (#4992) and
coin-sized orders (#4982) are the larger part of what both gained since #4986 set their caps. A cancel beside other commands
(TEAL-1426) adds 73690 B and 98410 B to that. The sizes were 51864 B and 6690 B over. The caps are rule 17 on them: plus the
131072 B reserve, rounded up to a KiB. Combined measured 24958347 B in the same run, under its cap, and stays, as do the other families.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitrue | [2862744](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52941429504/job/163908752117) | 2810880 | 2994176 |
| kraken | [3199522](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52941429504/job/163908752247) | 3192832 | 3331072 |

## 2026-12-31 — #4977 raises combined and ApeX after a merge of master

The rows of #4977 below were measured on master `2c5ffbc7`. With `c223ff7f` merged in, CI measured `20c0c9b0` at the sizes below.
Since `2c5ffbc7` master itself gained 158442 B in combined and 63434 B in ApeX, most of both from the ApeX edit that keeps
a stop (#4984) and from orders that are never larger than entered (#4978), and measures
[24777570 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52913641946) and 2922127 B. A cancel beside other commands (TEAL-1426) adds
136430 B and 100407 B to that. The sizes were 45136 B and 32454 B over. The caps are rule 17 on them: plus the
131072 B reserve, rounded up to a KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24914000](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52917184292/job/163828805492) | 24868864 | 25046016 |
| apexomni | [3022534](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52917184292/job/163828806393) | 2990080 | 3153920 |

## 2026-12-31 — #4977 raises KuCoin Spot and WOO for a cancel beside other commands

The same code as in the entry below, in two modules whose caps stood closest to it (TEAL-1426). Over master `2c5ffbc7`, KuCoin
Spot grows by 124975 B and WOO by 119529 B. 16205 B and 16233 B of that came after `7347f167`: a cancel of a whole symbol now
leaves out what is already cancelled, goes on after a cancel that stopped partway, and says how many orders may be open. CI
measured `eaf000a6` at the sizes below, 8564 B and 3724 B over. The caps are rule 17 on them: plus the 131072 B reserve,
rounded up to a KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| kucoinspot | [3642740](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52902858872/job/163781970381) | 3634176 | 3774464 |
| woo | [3934860](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52902858872/job/163781970469) | 3931136 | 4066304 |

## 2026-12-31 — #4977 raises combined for a cancel beside other commands

A cancel, or a cancel of a whole symbol, now goes out beside a command that has one of its orders (TEAL-1426). The growth is
118204 B: new code in the engine's generic parts, compiled once for each venue, for the record of what a symbol's cancel runs
beside. The split itself was in this module before, as its features are unified. Master `2c5ffbc7` measures
[24619128 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52874073621/job/163686880420), and CI measured `7347f167`,
which has it merged in, at the size below, 29236 B over. The cap is rule 17 on that: plus the 131072 B reserve, rounded up to
a KiB. The family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24737332](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52887597534/job/163732058146) | 24708096 | 24868864 |

## 2026-12-31 — #5000 raises bitrue for order ends and fills read from Bitrue

Bitrue looks up how an order ended and reads its trades when the account stream did not report them (TEAL-1447). The growth is
all in the Bitrue venue: the look-ups with their timers, the pages of trades, and the pause after a limit. CI measured
`5f04d80a` at the size below, 23000 B over. The cap is rule 17 on that: plus the 131072 B reserve, rounded up to a KiB. The
combined cap stays: the same run measured [24885318 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52942253151/job/163911470187),
under its 24936448.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitrue | [2833880](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52942253151/job/163911471380) | 2810880 | 2965504 |

## 2026-12-31 — #4973 raises combined for a trader's action that goes before a grid's writes

On Hyperliquid a trader's own action now leaves before every write of a grid that has not left yet. The growth is 27376 B:
the Hyperliquid venue's choice of the next write and its limits, and the engine's order locks, which let a repeated cancel
share the answer of one already under way. Master `172c92a9` measures
[24777570 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52914329102/job/163820172873), itself 3938 B over the
cap that #4986 set, and CI measured `d4868692` merged into it at the size below, 31314 B over. The cap is rule 17 on that:
plus the 131072 B reserve, rounded up to a KiB. The family caps are the bot's from #4986.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24804946](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52914650311/job/163821061289) | 24773632 | 24936448 |

## 2026-12-31 — #4992 raises combined for Bitrue history on managed sockets

Bitrue reads candle and trade history over a connection of its own, and its price and account streams moved to the engine's
managed sockets with it (TEAL-1442). Master `c223ff7f` measures
[24777570 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52915912717/job/163824776292), already 3938 B over; #4992
adds 25549 B, all in the Bitrue venue: the history queue with its timers, and the three managed connections. CI measured
`4c22142c` at the size below, 29487 B over. The cap is rule 17 on that: plus the 131072 B reserve, rounded up to a KiB. The
family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24803119](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52916320231/job/163826123933) | 24773632 | 24934400 |

## 2026-12-29 — #4941 raises combined for protection that passes a write without an answer

On Hyperliquid a stop loss, a target, a close or a cancel no longer waits behind a write without an answer (TEAL-1370). The
growth is 13561 B, all in the Hyperliquid venue: the jobs under way beside the active one with their own timers and reads,
the rules for what may pass, and the step that brings a job back for its answer. Master `5f400168` measures
[24477054 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52500967322/job/162423012725), and CI measured
`4d976ccc` merged into it at the size below, 3703 B over. The review fix after it adds 472 B to the Hyperliquid module
(3321760 to 3322232 B, same local toolchain), so the cap is rule 17 on 24491087 B: plus the 131072 B reserve, rounded up to
a KiB. The family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24490615](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52504175773/job/162433971328) | 24486912 | 24623104 |

## 2026-12-28 — #4905 raises combined for one result per cancelled order

A cancel of several orders on Binance, BingX, Bitget, BloFin and OKX now gives every order its own cancel and its own
result (TEAL-1306). The growth is the engine's shared code that splits such a cancel, now built into five more venues, and in
each of them the code that ties a result to its order's ID and keeps a stop whose entry was not cancelled. CI measured
`3744d37a` at the size below, 9887 B over. The cap is rule 17 on that: plus the 131072 B reserve, rounded up to a KiB. The
family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [24276639](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52395955911/job/162072611005) | 24266752 | 24408064 |

## 2026-12-28 — combined after #4750 met the PRs merged before it

#4750 raised the cap for the size CI measured on master `138caab4`. The PRs merged between that commit and #4750 (`git log
--first-parent 138caab4..2db23ee3`) add another 146461 B, so master `673467dd` is 14909 B over. The cap is rule 17 on the size
measured there: plus the 131072 B reserve, rounded up to a KiB. The family caps are the bot's from #4857.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [23976509](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52291844131/job/161717671075) | 23961600 | 24108032 |

## 2026-12-28 — #4750 raises combined for the gone-order proofs

A plain cancel now waits for proof of how an already gone order ended, with each venue's own read and parser (#4740, #4742,
#4746, #4750). CI measured `9fa7e441` (master `138caab4` merged in) at the size below, 36384 B over. The cap is rule 17 on
that: plus the 131072 B reserve, rounded up to a KiB. The family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [23830048](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52270788103/job/161650317615) | 23793664 | 23961600 |

## 2026-12-28 — #4863 landing batch

CI failed the combined module of the batch of reviewed PRs at `fb028417`. Rule 17 on that measured size: plus the 131072 B
reserve, rounded up to a KiB. Master measured 23451504 B just before it (`603fa4b9`), so the batch adds 210797 B. Every family
module of the same run fits its current cap, so the family caps stay.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [23662301](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52252593957/job/161587588394) | 23572480 | 23793664 |

## 2026-12-28 — #4752 with #4847's 128 KiB reserve

#4752 (with #4717) merged with #4747 and #4847. Each family cap is the larger of #4847's and rule 17 on the size CI measured at
`f69413bf` (links in the #4752 entry below): plus the 131072 B reserve, rounded up to a KiB. Combined is expected, not
measured: 23402202 B there, plus the 7250 B of #4671 and the 31380 B of #4747, both merged after it.

| module | size B | cap before (#4847) | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2751564 | 2564096 | 2883584 |
| asterdex | 2969930 | 2767872 | 3101696 |
| backpack | 2801954 | 2599936 | 2933760 |
| binance | 3116643 | 2911232 | 3248128 |
| bingx | 2978360 | 2781184 | 3109888 |
| bitget | 3658982 | 3435520 | 3790848 |
| bitrue | 2567091 | 2364416 | 2698240 |
| bitunix | 2729016 | 2513920 | 2861056 |
| blofin | 2809847 | 2598912 | 2940928 |
| bybit | 3390322 | 3192832 | 3521536 |
| coinbase | 2982059 | 2780160 | 3113984 |
| cryptocom | 2463878 | 2264064 | 2595840 |
| derive | 2704958 | 2507776 | 2836480 |
| grvt | 2782407 | 2566144 | 2914304 |
| hyperliquid | 3067127 | 2853888 | 3198976 |
| kraken | 2934202 | 2721792 | 3065856 |
| kucoin | 2527446 | 2323456 | 2659328 |
| kucoinspot | 3354371 | 3053568 | 3485696 |
| lighter | 2958067 | 2762752 | 3089408 |
| mexc | 2600708 | 2405376 | 2732032 |
| okx | 2816161 | 2609152 | 2948096 |
| orderly | 2407725 | 2201600 | 2539520 |
| paradex | 2991272 | 2803712 | 3123200 |
| phemex | 2820621 | 2610176 | 2952192 |
| polymarket | 2290224 | 2068480 | 2421760 |
| txflow | 2798911 | 2587648 | 2930688 |
| weex | 2652316 | 2465792 | 2784256 |
| woo | 3621554 | 3320832 | 3752960 |
| combined (expected) | 23440832 | 23189504 | 23572480 |

## 2026-12-28 — #4752 links the spike rule engine into every build (TEAL-750)

CI measured `f69413bf` (with #4717, on master `6a1c6fb6`) at the sizes below. Each cap is rule 17 on that: plus the 10240 B
reserve, rounded up to a KiB. Combined also gets the 13312 B its cap rose by with #4671, merged after the measurement.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | [2751564](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540235) | 2452480 | 2762752 |
| asterdex | [2969930](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540225) | 2656256 | 2980864 |
| backpack | [2801954](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540269) | 2488320 | 2812928 |
| binance | [3116643](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540282) | 2799616 | 3127296 |
| bingx | [2978360](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540246) | 2669568 | 2989056 |
| bitget | [3658982](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540256) | 3332096 | 3670016 |
| bitrue | [2567091](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540257) | 2252800 | 2577408 |
| bitunix | [2729016](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540302) | 2393088 | 2740224 |
| blofin | [2809847](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540245) | 2487296 | 2820096 |
| bybit | [3390322](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540356) | 3087360 | 3400704 |
| coinbase | [2982059](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540367) | 2668544 | 2993152 |
| cryptocom | [2463878](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540420) | 2153472 | 2475008 |
| derive | [2704958](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540377) | 2396160 | 2715648 |
| grvt | [2782407](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540370) | 2455552 | 2793472 |
| hyperliquid | [3067127](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540351) | 2743296 | 3078144 |
| kraken | [2934202](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540405) | 2612224 | 2945024 |
| kucoin | [2527446](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540353) | 2211840 | 2538496 |
| kucoinspot | [3354371](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540293) | 2949120 | 3364864 |
| lighter | [2958067](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540468) | 2651136 | 2968576 |
| mexc | [2600708](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540464) | 2293760 | 2611200 |
| okx | [2816161](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540480) | 2487296 | 2827264 |
| orderly | [2407725](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540536) | 2091008 | 2418688 |
| paradex | [2991272](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540426) | 2692096 | 3002368 |
| phemex | [2820621](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540633) | 2498560 | 2831360 |
| polymarket | [2290224](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540552) | 1957888 | 2300928 |
| txflow | [2798911](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540541) | 2476032 | 2809856 |
| weex | [2652316](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540462) | 2354176 | 2663424 |
| woo | [3621554](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450540529) | 3216384 | 3632128 |
| combined | [23402202](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207954865/job/161450539970) | 23068672 | 23426048 |

## 2026-12-28 — #4717 raises the families master left without room

CI measured `f604c369` (master `6a1c6fb6` merged in) at the sizes below. Each cap is rule 17 on that: plus the 10240 B
reserve, rounded up to a KiB. Families not listed fit the caps in the next entry with the reserve, or passed as they were.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | [2442164](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567965) | 2438144 | 2452480 |
| asterdex | [2645773](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567932) | 2642944 | 2656256 |
| backpack | [2477272](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567910) | 2468864 | 2488320 |
| binance | [2789212](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567870) | 2786304 | 2799616 |
| bingx | [2659321](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567898) | 2667520 | 2669568 |
| bitget | [3321374](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567919) | 3326976 | 3332096 |
| bitrue | [2241668](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567920) | 2238464 | 2252800 |
| blofin | [2476206](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568001) | 2469888 | 2487296 |
| bybit | [3076931](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568177) | 3080192 | 3087360 |
| coinbase | [2657529](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567987) | 2654208 | 2668544 |
| cryptocom | [2142356](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568100) | 2139136 | 2153472 |
| derive | [2385112](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568087) | 2380800 | 2396160 |
| grvt | [2444559](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567926) | 2440192 | 2455552 |
| hyperliquid | [2733016](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568021) | 2740224 | 2743296 |
| kraken | [2601318](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567905) | 2607104 | 2612224 |
| kucoin | [2201084](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567927) | 2196480 | 2211840 |
| kucoinspot | [2938445](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568166) | 2944000 | 2949120 |
| lighter | [2640348](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568014) | 2633728 | 2651136 |
| mexc | [2282750](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568019) | 2276352 | 2293760 |
| orderly | [2079900](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568016) | 2084864 | 2091008 |
| paradex | [2681826](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568003) | 2672640 | 2692096 |
| phemex | [2487409](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567982) | 2492416 | 2498560 |
| polymarket | [1946916](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567994) | 1943552 | 1957888 |
| txflow | [2465441](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567954) | 2462720 | 2476032 |
| weex | [2343014](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447568031) | 2337792 | 2354176 |
| woo | [3205603](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52207814739/job/161447567988) | 3212288 | 3216384 |

## 2026-12-28 — #4717 merged with master: ceilings

Merging master `b317ce4cf4` into #4717, last measured on base `1df925b6`. Each cap is master + PR - base, so the PR keeps the
raise CI measured for it below. Families not listed are master's.

| module | cap base | cap PR | cap master | cap after |
| --- | ---: | ---: | ---: | ---: |
| bingx | 2656256 | 2667520 | 2656256 | 2667520 |
| bitget | 3308544 | 3326976 | 3308544 | 3326976 |
| bybit | 3061760 | 3080192 | 3061760 | 3080192 |
| hyperliquid | 2727936 | 2740224 | 2727936 | 2740224 |
| kraken | 2595840 | 2607104 | 2595840 | 2607104 |
| kucoinspot | 2926592 | 2942976 | 2927616 | 2944000 |
| orderly | 2073600 | 2084864 | 2073600 | 2084864 |
| phemex | 2471936 | 2483200 | 2481152 | 2492416 |
| woo | 3195904 | 3210240 | 3197952 | 3212288 |
| combined | 20242432 | 20274176 | 23036928 | 23068672 |

## 2026-12-27 — #4717 raises the Woo and Orderly and Phemex and Hyperliquid and Bingx and Kraken and Bybit and Kucoinspot and Bitget and combined ceilings

feat(engine): report every delivery of a watched ticker and whether its last is a trade (TEAL-750) CI measured `a85d8192` at the sizes below. Each cap is rule 17 on that: plus the
10240 B reserve, rounded up to a KiB.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| woo | [3197762](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056691005) | 3193856 | 3208192 |
| orderly | [2071569](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690947) | 2071552 | 2082816 |
| phemex | [2469993](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690939) | 2469888 | 2481152 |
| hyperliquid | [2726929](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690912) | 2725888 | 2738176 |
| bingx | [2653346](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690888) | 2653184 | 2664448 |
| kraken | [2594675](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690816) | 2593792 | 2605056 |
| bybit | [3067095](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690797) | 3059712 | 3078144 |
| kucoinspot | [2930639](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690794) | 2924544 | 2940928 |
| bitget | [3314458](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690710) | 3306496 | 3324928 |
| combined | [20254832](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52086814415/job/161056690082) | 20234240 | 20265984 |

## 2026-12-28 — rule-17 reserve raised from 10 KiB to 128 KiB, every cap

Under a 10 KiB reserve almost every engine change needed its own cap raise. Every cap is now the size
[master CI](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52198732113) measured at `5b3024dc21`, plus the
131072 B reserve, rounded up to a KiB by `update-wasm-caps.mjs`. The combined size also counts the 7250 B that #4671 adds
(its row is below): 23019195 B measured, 23026445 B expected. #4747 merged first and adds 31380 B (its row is below), so the combined cap is rule 17 on 23057825 B. From here a PR touches the caps only when CI fails it for
exceeding one.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined (expected) | 23057825 | 23068672 | 23189504 |
| apexomni | 2432974 | 2438144 | 2564096 |
| asterdex | 2636401 | 2642944 | 2767872 |
| backpack | 2467997 | 2468864 | 2599936 |
| binance | 2779917 | 2786304 | 2911232 |
| bingx | 2650053 | 2656256 | 2781184 |
| bitget | 3304398 | 3308544 | 3435520 |
| bitrue | 2232338 | 2238464 | 2364416 |
| bitunix | 2382384 | 2393088 | 2513920 |
| blofin | 2466882 | 2469888 | 2598912 |
| bybit | 3060762 | 3061760 | 3192832 |
| coinbase | 2648275 | 2654208 | 2780160 |
| cryptocom | 2132959 | 2139136 | 2264064 |
| derive | 2375994 | 2380800 | 2507776 |
| grvt | 2435007 | 2440192 | 2566144 |
| hyperliquid | 2721967 | 2727936 | 2853888 |
| kraken | 2590354 | 2595840 | 2721792 |
| kucoin | 2191783 | 2196480 | 2323456 |
| kucoinspot | 2922164 | 2927616 | 3053568 |
| lighter | 2631047 | 2633728 | 2762752 |
| mexc | 2273391 | 2276352 | 2405376 |
| okx | 2477466 | 2487296 | 2609152 |
| orderly | 2070522 | 2073600 | 2201600 |
| paradex | 2672499 | 2672640 | 2803712 |
| phemex | 2478087 | 2481152 | 2610176 |
| polymarket | 1937136 | 1943552 | 2068480 |
| txflow | 2456352 | 2462720 | 2587648 |
| weex | 2333850 | 2337792 | 2465792 |
| woo | 3189384 | 3197952 | 3320832 |

## 2026-12-28 — #4747 combined ceiling after #4671

The expected size adds CI figures; it is not a measurement of the merge. This PR (TEAL-1266, TEAL-1163, TEAL-1099)
adds 31380 B: `a09eebb11a` at [23050575](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52202792085/job/161436569356) B
over its master `5b3024dc21` at 23019195 B. Master with #4671 is expected at 23026445 B. The cap is rule 17 on the sum: plus
the 10240 B reserve, rounded up to a KiB. No family cap changes.

| module | expected B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 23057825 | 23036928 | 23068672 |

## 2026-12-28 — #4671 raises the combined ceiling after #4728

The expected size adds two CI figures; it is not a measurement of the merge. Master `5b3024dc21` has the same tree as
#4728's `8a4919ee67`, measured at [23019195](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52190372287/job/161397472338) B.
SDK #4671 (TEAL-1205) adds 7,250 B: `c28a214c1a` at [23007758](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52186786397/job/161387315119) B
over its master `ca78efd16e` at [23000508](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52180861878/job/161360870922) B.
The cap is rule 17 on that: plus the 10240 B reserve, rounded up to a KiB.

| module | expected B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 23026445 | 23023616 | 23036928 |

## 2026-12-27 — #4728 raises the combined ceiling

SDK #4728 (TEAL-1011) CI measured `c14f75c009` at the size below. Each cap is rule 17 on that: plus the
10240 B reserve, rounded up to a KiB.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [23012403](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52175441413/job/161342068858) | 23003136 | 23023616 |

## 2026-12-27 — combined ceiling for #4789 from CI's measurement on master

CI measured the combined module at 22992259 B at `514e976c74`, this PR merged with master `774cb20944` (which
includes #4715, #4803, #4779, #4782 and #4588). It replaces the earlier estimate of 22987829 B. Rule 17 adds the
10240 B reserve and rounds up to a KiB. No family cap changes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 22992259 | 22986752 | 23003136 |

## 2026-12-27 — #4789 combined ceiling from CI's measurement

CI measured 22978138 B at 8eb1c254. Master `7aebf06472` was already 22966033 B, over its own cap (#4790 raises it to
22976512), and the Spot buy refusal adds 12105 B, 1626 B more than that raise leaves room for. The cap is rule 17:
plus the 10240 B reserve, rounded up to a KiB.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [22978138](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52140450119/job/161228529856) | 22942720 | 22988800 |

## 2026-12-27 — #4789 Bitunix ceiling from CI's measurement

The engine's Spot buy refusal (TEAL-1255) is compiled into every venue; only Bitunix had less room left than it needs.
CI measured 2382384 B at 8eb1c254, 560 B over. The cap is rule 17: plus the 10240 B reserve, rounded up to a KiB.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitunix | [2382384](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52140450119/job/161228530606) | 2381824 | 2393088 |

## 2026-12-27 — combined module for #4715 on master with #4489

CI measured `112218919192` on master `7aebf06472` (#4361, #4489) at 22975724 B. Web and Node modules are
byte-identical. Master's own raise to 22976512 (#4790) landed first and changed no Rust, so this measurement stands; it
leaves only 788 B under that cap, less than the reserve. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. No
family cap changes.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | [22975724](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52138197858/job/161221182404) | 22976512 | 22986752 | 11028 | `63abbad1886661479df80f27b1461d1618cdeb88ed18626c7c2712125542470f` |

## 2026-12-27 — master `7aebf06472`: combined ceiling from CI's measurement

Master went over its own combined cap once #4667 and #4489 merged side by side, each within its own raise. CI measured
`7aebf06472` at 22966033 B for both targets, SHA-256 `1b882eb08c920ac65ba818b4c408595b84cdcd393f9bd6800f6107983c64e220`,
23313 B over the cap. `b21cff8a73` (#4784) changes no Rust. The cap is rule 17 on CI's figure: plus the 10240 B
reserve, rounded up to a KiB. Every family cap is unchanged.

| module | master B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [22966033](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52136952161/job/161217067298) | 22942720 | 22976512 |

## 2026-12-27 — #4361 combined ceiling from CI's measurement

After merging master into #4361 (3eba0edc), CI measured the combined wasm at 22932278 B, 2870 B over the projected
22929408. The cap is rule 17 on CI's number: plus the 10240 B reserve, rounded up to a KiB. Master's combined cap is still
22906880, so no other change shares this raise.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [22932278](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52125268304/job/161179992294) | 22929408 | 22942720 |

## 2026-12-27 — #4355 merged with master `fc71f36e73`: combined ceiling

Base `1df925b677` combined cap 20242432; #4355 22871040 (+2628608, the enforced-risk crate); master 20278272 (+35840,
#4482). Combined = master + this PR's growth = 22906880. Each family keeps the higher cap, which is master's. No local
build: CI's combined measurement on the merged head supersedes this if it differs.

| module | cap base | cap PR | cap master | cap after |
| --- | ---: | ---: | ---: | ---: |
| combined | 20242432 | 22871040 | 20278272 | 22906880 |

## 2026-12-27 — #4355 merged with master `1df925b677`: combined ceiling

Base `8884c92fd9` combined cap 20234240; #4355 22862848 (+2628608, the enforced-risk crate); master 20242432 (+8192).
Combined = max(master, PR, master + PR - base) = 22871040. Family caps are master's (#4355 changed none). No local
build: CI's combined measurement on the merged head supersedes this if it differs.

| module | cap base | cap PR | cap master | cap after |
| --- | ---: | ---: | ---: | ---: |
| combined | 20234240 | 22862848 | 20242432 | 22871040 |

## 2026-12-27 — #4355 merged with master: combined ceiling

Merging master `fdfb5b6041` into #4355. Base `95883333c3` combined cap 20114432; #4355 22715392 (+2600960, the
enforced-risk crate); master 20148224 (+33792). Combined = max(master, PR, master + PR - base) = 22749184. Family
caps are master's (#4355 changed none). CI's combined measurement on the merged head supersedes this if it differs.

| module | cap base | cap PR | cap master | cap after |
| --- | ---: | ---: | ---: | ---: |
| combined | 20114432 | 22715392 | 20148224 | 22749184 |

## 2026-12-26 — #4355 raises the combined ceiling

The combined engine now carries the enforced-risk crate and its Auto SL maintainer, so the CLI runs the hosted
engine's rules (TEAL-751). Family builds leave the feature out, so no family cap changes. CI measured `f1d3bd333d`
at the size below, 314 B over the local estimate the first cap (22714368) came from. The cap is rule 17 on CI's
number: plus the 10240 B reserve, rounded up to a KiB. The review fixes on top add about 4.1 KB (local build 22708939 B,
against 22704818 B before them), which the reserve holds.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [22704289](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52018098681/job/160836509438) | 20114432 | 22715392 |

## 2026-12-26 — #4652 raises the Bitget and combined ceilings

Keeping the other leg of a whole-position stop right when it changes around a placement, and sizing one
leg alone (TEAL-1189). CI measured `e6d48ad49b` at the sizes below. Each cap is rule 17 on that: plus the
10240 B reserve, rounded up to a KiB.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | [3251370](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52013187156/job/160820996785) | 3240960 | 3262464 |
| combined | [20133932](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52013187156/job/160820995935) | 20123648 | 20145152 |

## 2026-12-24 — #4652 raises the combined ceiling

Bitget's whole-position stops (TEAL-1189), merged with master `256f56b292`, put the combined module over its cap.
CI measured `436880d7ed` at the size below. The cap is rule 17 on that: plus the 10240 B reserve, rounded up to a
KiB. Bitget's own cap is unchanged.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [20086842](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51669531673/job/159719250064) | 20078592 | 20098048 |

## 2026-12-26 — #4372 raises the Derive and combined ceilings

Derive's read-only option catalogue, per-expiry snapshots and streaming quote fields (TEAL-432) link
option commands, derivative metadata and option ticker frames into the Derive family. Both sizes are
local release builds of this PR merged with master `fce64a645a`, with Rust 1.99.0, wasm-bindgen 0.2.129
and Binaryen 132. Each cap is rule 17: plus the 10240 B reserve, rounded up to a KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| derive | 2368767 (local) | 2276352 | 2379776 |
| combined | 20189225 (local) | 20114432 | 20200448 |

## 2026-12-26 — #4682 raises the combined ceiling

The long scaled order fix (TEAL-1219) on a master already 10847 B under the combined cap. CI measured
`89b9a83c80` at the size below. The cap is rule 17 on that: plus the 10240 B reserve, rounded up to a
KiB. No family cap changes.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | [20104162](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52001943180/job/160784652355) | 20101120 | 20114432 |

## 2026-12-26 — #4682 raises the Phemex ceiling

Long scaled orders finishing inside the minute limit (TEAL-1219) add the leg spacing, the two honest
early stops and the single read after the last leg. CI measured `1bbc47dc85` at the size below. The cap
is rule 17 on that: plus the 10240 B reserve, rounded up to a KiB. The combined cap is unchanged.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| phemex | [2459495](https://github.com/Tealstreet/tealstreet-sdk/commit/1bbc47dc8540da7da1f484ff30e2e6102b4724ba) | 2457600 | 2469888 |

## 2026-12-24 — #4567 raises the Bitunix ceiling

Telling a whole-position TP/SL from a sized one after a reload (TEAL-972) adds a fills read and its
proofs, on top of the 4.7 to 4.8 KB #4568 added to every family. CI measured `d714e2fef5` at the size
below. The review fixes after it add 122 B (2350797 to 2350919 B, both built with one local toolchain),
so about 2349519 B in CI. The cap is rule 17 on that: plus the 10240 B reserve, rounded up to a KiB.
The combined cap is unchanged.

| module | PR B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitunix | [2349397](https://github.com/Tealstreet/tealstreet-sdk/commit/d714e2fef55c9b2680d33067dba68116a4fa5fe4) | 2343936 | 2360320 |

## 2026-12-24 — one-off combined ceiling for six named PRs

Master `dd09eaa6e2` measures 19951785 B in [its run](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136198750),
1879 B under the cap, so several open PRs would each have to raise the same line. This one raise covers
#4403, #4380, #4501, #4462, #4548 and #4507. Each was measured by its own CI merged with that master:

| PR | combined B | growth B |
| --- | ---: | ---: |
| #4403 | [19964093](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51496735390/job/159146108852) | +12308 |
| #4380 | [19953926](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51497123424/job/159147575212) | +2141 |
| #4501 | [19963788](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492836437/job/159136147163) | +12003 |
| #4462 | [19954401](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492930311/job/159136307360) | +2616 |
| #4548 | [19951785](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51495045323/job/159140838127) | +0 |
| #4507 | [19992316](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51493906829/job/159151666219) | +40531 |
| all six | 20021384 (sum) | +69599 |

The sum is a projection; the six were not built together. #4403's size is from its head `0e9e40a537`; the run
for its newer head `81555e091f` had not finished. The cap leaves 57208 B above the projection. It is a
decision, not rule 17, which would give 20032512 B. Whoever merges the last of the six
measures again and trims the cap if more than about 32 KiB of slack remains.

| module | master B | projected B | cap before | cap after |
| --- | ---: | ---: | ---: | ---: |
| combined | 19951785 | 20021384 | 19953664 | 20078592 |

## 2026-12-24 — Phemex and WEEX ceilings after merges that fit alone but not together

Master `dd09eaa6e2` is 770 B over on Phemex and 754 B over on WEEX in
[its run](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851). Both families have been over since `112be83ddf`. Growth since
[`15788b04f9`](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51464994638), traced run by run:

| merge | phemex B | weex B |
| --- | ---: | ---: |
| #4568 (swarm result) | +5123 | +5152 |
| #4552 (TWAP refusal numbers) | -12 | -15 |
| #4574 (late chase landings before a nuke) | +1367 | +1532 |

The later merges (#4558, #4559, #4561, #4547) changed neither size. Each cap is rule 17 on master's size:
plus the 10240 B reserve, rounded up to a KiB. Every other family passed.

| module | `15788b04f9` B | master B | cap before | cap after |
| --- | ---: | ---: | ---: | ---: |
| phemex | 2432436 | [2438914](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200347) | 2438144 | 2449408 |
| weex | 2303205 | [2309874](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200289) | 2309120 | 2320384 |

The same run left ten more families under 2 KiB below their caps, so the next shared change would turn
master red again. They are raised by the same rule. The remaining family caps and the combined cap are
unchanged.

| module | master B | room before | cap before | cap after |
| --- | ---: | ---: | ---: | ---: |
| kraken | [2567112](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200130) | 56 | 2567168 | 2577408 |
| blofin | [2437483](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136199948) | 661 | 2438144 | 2448384 |
| woo | [3160005](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200269) | 1083 | 3161088 | 3170304 |
| backpack | [2438918](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136199999) | 1274 | 2440192 | 2449408 |
| kucoinspot | [2890395](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200160) | 1381 | 2891776 | 2900992 |
| asterdex | [2613724](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136199985) | 1572 | 2615296 | 2624512 |
| apexomni | [2408907](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200150) | 1589 | 2410496 | 2419712 |
| bitrue | [2210011](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200003) | 1829 | 2211840 | 2221056 |
| orderly | [2045031](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136200315) | 1945 | 2046976 | 2056192 |
| cryptocom | [2110529](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51492767851/job/159136199987) | 1983 | 2112512 | 2121728 |

## 2026-12-24 — #4568 raises five family ceilings

The swarm's combined result (TEAL-1082) first added about 7.4 KB to every family. Writing it with
fewer inlined map operations left 4.7 to 4.8 KB (6.2 KB on WOO), which still passes the cap on the five
families master had left with the least room. Sizes are from
[the PR's run](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151) at `dad9927f68`
and [master's](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51437531246) at `a42e6305fc`.
Each cap is rule 17 on the PR's size: plus the 10240 B reserve, rounded up to a KiB. The other caps
are unchanged.

| module | master B | PR B | cap before | cap after |
| --- | ---: | ---: | ---: | ---: |
| binance | 2750824 | [2755581](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151/job/158956198114) | 2754560 | 2765824 |
| kucoin | 2157987 | [2162745](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151/job/158956198264) | 2162688 | 2173952 |
| lighter | 2598491 | [2603188](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151/job/158956198621) | 2603008 | 2614272 |
| mexc | 2240154 | [2244915](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151/job/158956198333) | 2244608 | 2255872 |
| txflow | 2429845 | [2434596](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51439765151/job/158956198594) | 2434048 | 2445312 |

## 2026-12-23 — thirteen family ceilings with under 4 KiB of room on master `95ec9b300`

Master's own [Rust SDK run](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541)
at `95ec9b30053a` left these families under 4 KiB below their caps, so unrelated PRs failed the
size check and each would have raised its own cap here. The room went to that day's merges:

- #4530 (TWAP minimum order value): about 1.4 to 2.0 KB on each of the five families traced run by run
  (Bitrue, Bybit, Coinbase, Hyperliquid, KuCoin spot).
- #4528 (late cancels in a nuke): 673 B on KuCoin spot.
- #4529 (Hyperliquid market orders): 1934 B on Hyperliquid.
- #4525 and #4532 (Bybit attached-stop cancels): 824 B and 4159 B on Bybit.

Each cap is rule 17 on master's measurement: plus the 10240 B reserve, rounded up to a KiB.
Bybit's is rule 17 on #4507 (TEAL-943) instead, whose algo price reads and ticker interest
exceed master's reserve. #4507's sizes are from
[its run](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268848102) at `434a35053ff8`
merged with this master. The replay jobs read the same caps. The combined cap is unchanged:
master measured 19906753 B and #4507 19948746 B, against 19953664 B.

| module | master B | room before | #4507 B | cap before | cap after |
| --- | ---: | ---: | ---: | ---: | ---: |
| bingx | [2617808](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525718) | 2608 |  | 2620416 | 2628608 |
| bitget | [3168334](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525790) | 1970 |  | 3170304 | 3179520 |
| bitrue | [2187590](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525825) | 698 | 2189207 | 2188288 | 2198528 |
| bitunix | [2333023](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525723) | 1697 |  | 2334720 | 2343936 |
| bybit | [2967359](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525735) | 193 | 3021860 | 2967552 | 3033088 |
| coinbase | [2617120](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525777) | 2272 |  | 2619392 | 2627584 |
| grvt | [2404714](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369526094) | 2710 |  | 2407424 | 2415616 |
| hyperliquid | [2667670](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369526145) | 874 | 2669224 | 2668544 | 2678784 |
| kucoinspot | [2880720](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525988) | 816 | 2882451 | 2881536 | 2891776 |
| okx | [2412837](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369526169) | 2779 |  | 2415616 | 2423808 |
| paradex | [2596804](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369526221) | 3132 |  | 2599936 | 2607104 |
| polymarket | [1907406](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369525978) | 3378 |  | 1910784 | 1917952 |
| woo | [3150315](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51268835541/job/158369526095) | 1557 | 3152084 | 3151872 | 3161088 |

## 2026-12-21 — #4355 raises the combined cap after merging master `28195134`

Merging master `28195134` (TEAL-755's resident mark trigger, TEAL-959/960) into #4355
(TEAL-751), with the review fixes since (the crate's trader Full-stop check, the tighten's
Full-slot recheck and the CLI's `slTriggerType`). Still the combined build alone: no family
cap moves. At head `5689e3a252e11bb36c065cfde681c532f4d313c7`, the combined consumers job
([run 50747014658, job 156596109160](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50747014658/job/156596109160))
measured 22052775 B for both targets, SHA-256
`6fd91c4ccfe030618fabfafbd0b2c9785051618bebd49dba3ad8d03eafbd3d65`. The commits after it change
no Rust. Rule 17 adds 10240 B of reserve and rounds up to the next KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 22052775 | 21723136 | 22063104 |

## 2026-12-21 — #4355 raises the combined cap after merging master `371945bf`

Merging master `371945bf` into #4355 (TEAL-751) adds master's growth since the last #4355
measurement (TEAL-828/844/858 floor work, TEAL-835's resident, TEAL-755) to this PR's
enforced-risk build. Still the combined build alone: no family cap moves. At merge head
`71a50e055d0eb7d1f0184a55d364259ff9590a5d`, the replay combined consumers job
([run 50733961736, job 156554717358](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50733961736/job/156554717358))
measured 21712676 B for both targets, SHA-256
`740636cd9562f6e5b86587bc9566b0ae7439f62ea9fefed2d5049a324b850369`. Rule 17 adds 10240 B of
reserve and rounds up to the next KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 21712676 | 21600256 | 21723136 |

## 2026-12-18 — #4391 raises the combined ceiling after merging master `b8a3960`

At merge head `d4f81da631c98b59539af8f63e699d364a461ab8`, both optimized targets in
[combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50283469933/job/155096262900)
and [replay combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50283469933/job/155096263196)
measured 19880321 B, SHA-256
`4414e09c617fd0e032c302f2f8e028434ab623e7d22abf9421662800e1d2b248`.
The earlier 19861585 B measurement already carried this PR's Bitunix growth. The
18736 B since then came from merging master `778108a9..b8a3960`, which no Bitunix
change in this PR touches. That range includes #4407 (the TEAL-798 shared host hook)
and #4420 (BloFin, +634 B on its family module). Adding the 10240 B reserve gives
19890561 B, rounded up to 19891200 B.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19880321 | 19872768 | 19891200 |

## 2026-12-17 — #4391 raises the combined and Derive ceilings from CI

At `e0a6cc73fb34c941388baf2e7904d89f40a849a8`, both optimized targets in
[combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50057929516/job/154321795411)
and [replay combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50057929516/job/154321795402)
measured 19861585 B, SHA-256
`5f8bdd609ebf0191b886b3ada875e355d32528f4ef5b3f2648698321134febe3`.
The CI measurement plus the 10240 B reserve is 19871825 B, rounded up to 19872768 B.

The [Derive family](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50057929516/job/154321796755)
and [Derive replay](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50057929516/job/154321797235)
measured 2177438 B with SHA-256
`651af1f4c1fa7e01debce42044daa234761ce6cca2c60bde4afb9cb4cfc2acd9`.
The pinned pre-merge build at `e415acee1d9b` measured 2172461 B and
[master replay at 778108a9](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50053549811/job/154306774826)
measured 2176931 B. The merged build adds 507 B over master. Adding the
10240 B reserve gives 2187678 B, rounded up to 2188288 B.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19861585 | 19856384 | 19872768 |
| derive | 2177438 | 2177024 | 2188288 |

## 2026-12-17 — #4391 measures the Bitunix cap after merging #4386

Bitunix web and Node both measured 2265226 B on the former SDK base
`ae381c35e3c6` ([CI job 154014398308](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49966376765/job/154014398308))
and 2274686 B on master `778108a91c4e`
([CI job 154306774078](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50053549811/job/154306774078)).
Both targets measured 2300802 B at pre-merge repair `e415acee1d9b` and 2310262 B
at merged repair `7ad99abbee98fc1f9ed74016ea030934379bf1a4` using pinned Rust
1.99.0, wasm-bindgen 0.2.129 and Binaryen 132. The master and PR merge deltas
are both 9460 B. Rule 17 adds 10240 B of reserve and rounds up to KiB.

| module | measured B | cap before | cap after | SHA-256 |
| --- | ---: | ---: | ---: | --- |
| bitunix | 2310262 | 2304000 | 2321408 | `f73cc5f13c9ffb7490225255ac44c7598a18f5fefac5657748c5f5fd5612ccc1` |

## 2026-12-17 — #4391 measures Hyperliquid after the SDK base merge

The repaired merged tree at `bb33b2c87bfe5a9aeba5b02d2082bb7a3adefb81`
built identical optimized web and Node Hyperliquid modules with pinned Rust
1.99.0, wasm-bindgen 0.2.129 and Binaryen 132. The merged engine and the
closed Unknown cause classification are shared by the family build. The
measurement exceeded the previous ceiling by 1758 B. Rule 17 adds 10240 B
and rounds up to KiB.

| module | measured B | cap before | cap after | SHA-256 |
| --- | ---: | ---: | ---: | --- |
| hyperliquid | 2634462 | 2632704 | 2644992 | `9c6fd8469fcc7c6ae50a3e2c3f23a48144821a0e120ad33a0544ed040f5204a1` |

## 2026-12-17 — #4391 remeasures both caps after the readback proof fixes

Pinned Rust 1.99.0, wasm-bindgen 0.2.129 and Binaryen 132 built identical web and
Node bytes for each profile at `74815fa1f99d3ef81bbb2e6bb4d5458a8a028ef5`.
The cap in each row adds 10240 B of Rule 17 reserve and rounds up to KiB.

| module | measured B | cap before | cap after | SHA-256 |
| --- | ---: | ---: | ---: | --- |
| bitunix | 2293662 | 2300928 | 2304000 | `db1d89b63df66a5c948d530306882fd69d0961b0f2cc13f68e6df00c83c9a649` |
| combined | 19810170 | 19818496 | 19820544 | `ae2ac46b35625dfbb329bd5dd8ea167d3f806f0eb5c0a5fd0b7491a37723d83c` |

## 2026-12-17 — #4391 raises the combined cap

Both [combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49957072649/job/153983675501)
and [replay combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49957072649/job/153983675447)
exceeded the previous cap at the initial head. The pinned build at repaired head
`328391da0ca20d309a6ee3756c9b74d243387fd4` measured 19807651 B for both web
and Node (identical SHA-256
`cafc8eacf79101a4d1e91f933922f26a4fa17bbbd17d3c48a67fad3e3b76d62c`).
It used Rust 1.99.0, wasm-bindgen 0.2.129 and Binaryen 132. The cap below adds
the Rule 17 reserve of 10240 B and rounds up to KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19807651 | 19781632 | 19818496 |

## 2026-12-17 — #4391 raises the Bitunix family cap

The position TP/SL null-ID acknowledgement reconciliation (TEAL-808) links a
bounded serial read and position-protection matching into the Bitunix family.
At `58a628d3377aa33a90c324a19cc8962ba92667e5`, Rust SDK run 49957072649
[measured 2275676 B](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49957072649/job/153983676307).
The [replay measurement job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49957072649/job/153983676616)
reported the same size for web and Node. The local build of the review fixes at `b51e9f33d11871f03117576b5d40c7f126b90653`
measured 2290500 B for both targets using the pinned build, wasm-bindgen 0.2.129 and
Binaryen 132. Rule 17 adds 10240 B of reserve and rounds up to KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitunix | 2290500 (local review fixes) | 2271232 | 2300928 |
## 2026-12-17 — #4355 raises the combined cap again, for its review fixes

The review fixes on #4355 (TEAL-751) add to the same crate and binding: the Full-slot checks web's gate makes for an
add, the tighten's re-plan, the entry, leg and trader Full-stop ownership hooks (`noteOwnEntry`, `noteTraderFullStop`,
`restoreOwnAutoStops`), the algo start under a frozen side (`algoStart`) and the ownership deltas. Still the combined
build alone: no family cap moves. At head `6c008f22178cf7476db96e8036aa5f3eabc7d413`, the replay combined consumers
job ([run 50115321701, job 154524435163](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50115321701/job/154524435163))
measured 21589584 B, 27216 B above the cap. Rule 17 adds 10240 B of reserve and rounds up to the next KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 21589584 | 21562368 | 21600256 |

## 2026-12-17 — #4355 raises the combined cap

The CLI runs enforced risk and Auto SL from the `safe-cex-enforced-risk` crate (TEAL-751):
feature `enforced-risk`, on in the combined build's `default` only, adds the crate, its JSON
boundary (`enforcedRiskCall`) and the `AutoStopMaintainer` export. No venue family links it, so
no family cap moves, and the web, which loads family modules, does not download it. The
combined module is embedded by the CLI and the MCP server only. At head
`26978ce929b25acf82356da6f277ab144919d7d3`, the combined consumers job
([run 50081066016, job 154402816546](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50081066016/job/154402816546))
measured 21551607 B, 1695223 B above the cap (the replay combined consumers job, 154402816854,
measured the same). Rule 17 adds 10240 B of reserve and rounds up to the next KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 21551607 | 19856384 | 21562368 |

## 2026-12-17 — #4387 raises the combined cap

The closed trigger codes for Unknown writes (TEAL-808) link into the combined WASM module.
At head `dae6482feac86ff89999efce741a2e29ab74704d`, the replay combined consumers job
([run 49947336606, job 153951398031](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/49947336606/job/153951398031))
measured 19783936 B, 2304 B above the previous ceiling. Rule 17 adds 10240 B of
reserve and rounds up to the next KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19783936 | 19781632 | 19794944 |

## 2026-12-16 — #4356 raises the binance and combined caps

The Binance Spot subscribe refusal and its server-time failure text are scrubbed on every
target (TEALSTREET-NEXT-EFC), so wasm now links the engine's diagnostic text scrubber. At
#4356 head `bb803085`, Rust SDK run 49751094668 measures, with the JSON-aware `scrub`, the
binance family at 2731684 B (job 153263688975) and the combined module at 19784512 B (job
153263688164), both over their caps; every other family passes. This change calls the
plain-text `scrub_text` instead. CI's own build commands (`rust:build-wasm`, wasm-bindgen
0.2.129, binaryen 132) measure that switch locally at -11267 B for the binance family and
-13804 B combined, projecting 2720417 B and 19770708 B. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit that adds this entry; its CI
run is the confirming measurement.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2720417 projected (2731684 at `bb803085`, job 153263688975) | 2718720 | 2731008 |
| combined | 19770708 projected (19784512 at `bb803085`, job 153263688164) | 19753984 | 19781632 |

## 2026-12-14 — #4300 raises the bingx cap at fb9a52fd

The Tealstreet Demo venue (`paper`, TEAL-590) adds an `ExchangeName` arm with its generated
metadata and account-policy rows, which every family module links. At #4300 head `fb9a52fd`,
Rust SDK run 49174456863 measures the bingx family 68 B over its cap (job 151273146343, web and
Node identical); every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.
The raise is the commit that adds this entry.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2585668 (job 151273146343) | 2585600 | 2596864 |

## 2026-12-11 — master `439d4f19` over the combined cap

Master `439d4f19` measures the combined module over its cap (19723547 B, job 150095522819 in
Rust SDK run 48816796140), so every SDK PR inherits a red `WASM caps` check. No family check
fails. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB: 19734528 for master alone.

The cap is set to 19737600, Rule 17 for #4221's 19726493 B measured at its head `9e6bac2d`
(job 150130687976 in run 48826710472), which covers master with room for that open PR. #4221
measures and raises its own caps as it changes (TEALSTREET-NEXT-ESS).

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19723547 (master `439d4f19`) / 19726493 (#4221) | 19721216 | 19737600 |

## 2026-12-11 — #4215 raises the combined cap at 3ff4f9e7

Bitget Classic stop amend reads the stop's plan row when no execution price is recorded
(TEALSTREET-NEXT-F6M). At #4215 head `3ff4f9e7`, Rust SDK run 48781654956 measures the
combined module over its cap; the bitget family passes its own. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit that adds this entry.

Cause: Bitget's `Effect::ExecutionRead` plan-row read and its parsing of the pending-plan row.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19710187 (job 149972558458) | 19709952 | 19721216 |

## 2026-12-11 — #4200 raises caps at 11e7d57b

BingX bracket links across an engine restart (TEAL-501). At #4200 head `11e7d57b`, Rust SDK
run 48700989439 measures the modules below over their caps; every other family passes. Rule 17
gives ceil((measured + 10 KiB) / 1 KiB) KiB for each. The raise is the commit that adds this entry.

Cause: the engine's scoped restart record (`safe_cex_engine::restart_state`), BingX's restart
link export/restore and pruning (serde of `LinkState` from bytes), and the wasm
`exportRestartState`/`restoreRestartState` bindings.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19699496 (job 149701145525) | 19687424 | 19709952 |
| bingx | 2574874 (job 149701146004) | 2563072 | 2585600 |

## 2026-12-10 — Derive owner wallet from the Application ID

Derive takes its owner wallet from the Application ID and checks a supplied session key address
at startup (TEAL-229), merged onto the hosted-signing branch's caps. A local `rust:build-wasm
--venue derive` with pinned binaryen 132 measured 2157628 B (web and Node identical); rule 17
gives ceil((2157628 + 10 KiB) / 1 KiB) KiB = 2168832 B, 1024 B over the hosted-signing cap. The
combined cap rises by the same 1024 B to 19645440 B; it was not built locally. CI's sealed
measurement replaces either if it differs.

## 2026-12-10 — Derive hosted statement signing

Derive sign requests carry hosted-signing statements, and the Derive wallet build gains the
device-side statement signer (TEAL-229), merged onto master's caps after the history and beta
admission merge. A local `rust:build-wasm --venue derive` with pinned binaryen 132 measured
2160487 B (web and Node identical); rule 17 gives ceil((2160487 + 10 KiB) / 1 KiB) KiB = 2170880
B, 16384 B over master's cap. The combined engine was not built locally; its cap rises by the
same 16384 B to 19687424 B. The combined artifact carries no seal, and the `WASM caps` workflow
only raises caps, so a higher CI measurement raises a cap; a lower one leaves it.

## 2026-12-10 — Derive history and beta admission

Derive gains fills, order history and income reads, settled-only funding, refusal of
order-history filters, and Rust beta admission (TEAL-229), merged onto the trigger-order
branch's caps. A local `rust:build-wasm --venue derive` with pinned binaryen 132 measured
2143290 B (web and Node identical); rule 17 gives ceil((2143290 + 10 KiB) / 1 KiB) KiB = 2154496 B, 48128 B over the
trigger-order cap. The combined engine was not built locally: CI measured it at 19656961 B
before the last 3261 B of Derive growth, and rule 17 over 19656961 + 3261 B gives 19671040 B.
The combined artifact carries no seal, and the `WASM caps` workflow only raises caps, so a
higher CI measurement raises the combined cap; a lower one leaves it.

## 2026-12-10 — Derive trigger orders

Derive gains stop and take-profit trigger orders and the trigger-order read (TEAL-229), merged
onto the amend branch's caps. A local `rust:build-wasm --venue derive` with pinned binaryen 132
measured 2096008 B (web and Node identical); rule 17 gives ceil((2096008 + 10 KiB) / 1 KiB) KiB
= 2106368 B, 8192 B over the amend cap. The combined cap rises by the same 8192 B to 19608576 B;
it was not built locally. CI's sealed measurement replaces either if it differs.

## 2026-12-10 — Derive amend by replace

Derive gains amend by `private/replace` (TEAL-229), merged onto the trading branch's caps. A
local `rust:build-wasm --venue derive` with pinned binaryen 132 measured 2087074 B (web and Node
identical); rule 17 gives ceil((2087074 + 10 KiB) / 1 KiB) KiB = 2098176 B, 5120 B over the
trading cap. The combined cap rises by the same 5120 B to 19600384 B; it was not built locally.
CI's sealed measurement replaces either if it differs.

## 2026-12-10 — Derive trading on master's option safety

Derive trading merged with master's option safety (TEAL-229, TEAL-426). A local `rust:build-wasm
--venue derive` with pinned binaryen 132 measured 2081796 B on the merged tree (web and Node
identical); rule 17 gives ceil((2081796 + 10 KiB) / 1 KiB) KiB = 2093056 B, 1024 B over the
trading cap. The branch's combined increase, 73728 B over its old base of 19494912 B plus this
1024 B, applied to master's 19520512 B gives 19595264 B; it was not built locally. CI's sealed
measurement replaces either if it differs.

## 2026-12-10 — Derive trading: release-time pricing

Derive prices a queued order when it is released, decodes a placement reply's id apart from
its row, keeps live price bands over the startup ticker read and normalizes the owner wallet
(TEAL-229). A local `rust:build-wasm --venue derive` with pinned binaryen 132 measured
2081325 B (web and Node identical); rule 17 gives ceil((2081325 + 10 KiB) / 1 KiB) KiB =
2092032 B, 6144 B over the trading cap. The combined cap rises by the same 6144 B to
19568640 B; it was not built locally. CI's sealed measurement replaces either if it differs.

## 2026-12-09 — Derive perpetual trading

Derive gains order placement and cancellation, with the address-bound nonce setup
(TEAL-229). A local `rust:build-wasm --venue derive` with pinned binaryen 132 measured
2074727 B (web and Node identical); rule 17 gives ceil((2074727 + 10 KiB) / 1 KiB) KiB =
2085888 B. The combined engine measured 19538277 B locally with the same toolchain; rule 17
gives ceil((19538277 + 10 KiB) / 1 KiB) KiB = 19549184 B. CI's sealed measurement replaces
either if it differs. That combined cap was 67584 B over the private read's 19481600 B; on
master's merged base of 19494912 B the same increase gives 19562496 B.

## 2026-12-09 — Option safety in the option families (TEAL-426)

PR #4174 source `4196cfe65791351d1d34bbe1e360f4dc9bfd918d`, measured by
[Rust SDK run 48314696556](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/48314696556)
on the PR test merge `2a680af28bce9c8627f6145ed48f16d5fd521f1d`. Both combined consumer
jobs passed 53 capability tests before failing the prior byte ceiling. These are CI
measurements, not a combined artifact seal.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19426333 | 19421184 | 19437568 | **19437568** (+16384) | 11235 |

- Combined web/Node SHA256: `d00121aa77536771dc247d48678658a4990671b6b76397f93ec0803c1b98549d`.

The option refusals in chaser, TWAP and exec and the option close in nuke are behind the
algo crates' `options` feature, which only the binance and bybit wasm features and the
server enable, so every family cap is unchanged and blofin builds the master close path.
The combined module ships both option families and so carries that code. Building the algo
crates at opt-level "z" in the combined profile would remove ~367 KB but is a speed-policy
change and is not part of this raise. Both independent order-path CLEARs must cover it.
On master's merged base of 19494912 B (the Derive raise below) the same +16384 B gave
19511296 B, which CI's measurement on the merge replaces:

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19509703 | 19511296 | 19520512 | **19520512** (+9216) | 10809 |

Measured by [Rust SDK run 48477875239](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/48477875239)
(job 148918667165) on the PR test merge of `f7782425692cfe1a2723424144ca9d10f9624377` into
master `bac044c316e7ba7cbdfb247c861342041340e36f`; the merged PR adds 26096 B over that
master's 19483607 B.

## 2026-12-09 — Derive private account read

Derive gains session-key login, the subaccount snapshot and the private socket (TEAL-229).
A local `rust:build-wasm --venue derive` with pinned binaryen 132 measured 1927277 B (web and
Node identical); rule 17 gives ceil((1927277 + 10 KiB) / 1 KiB) KiB = 1938432 B. The combined
engine measured 19471004 B locally with the same toolchain; rule 17 gives
ceil((19471004 + 10 KiB) / 1 KiB) KiB = 19481600 B. CI's sealed measurement replaces either if
it differs. That cap was 73728 B over the public venue's 19407872 B; on master's merged base of
19421184 B (below) the same increase gives 19494912 B.

## 2026-12-09 — Derive family (new)

New family for the Derive public-data venue (TEAL-229). The first cap is a decision: a local
`rust:build-wasm --venue derive` with pinned binaryen 132 measured 1740820 B (web and Node
identical); rule 17 gives ceil((1740820 + 10 KiB) / 1 KiB) KiB = 1751040 B. CI's sealed
measurement replaces it if it differs, and later Derive PRs raise it as they add code.

The combined engine now includes the Derive feature. A local combined build with the same
toolchain measured 19397053 B against a cap of 19172352 B; rule 17 gives
ceil((19397053 + 10 KiB) / 1 KiB) KiB = 19407872 B. Merging master after #4161 raised the
base combined cap by 13312 B (19172352 to 19185664), so the Derive delta of 235520 B now sits
on that base: 19421184 B. CI's combined measurement replaces it if it differs.

## 2026-12-08 — Hyperliquid on-demand amend quotes (EWR/F3N)

PR #4151 source `c6cf9fd01e050ee741f93e0782c8bec619bd8e36`, measured by
[Rust SDK run 48029447552](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/48029447552).
The sealed family source is the PR test merge
`5b30628a47f4cf5be5bf6b924d8fa13bb8cbc712`, whose tree is identical to that PR head.
The family artifact validates against the measured inputs and run. Both combined
consumer jobs passed 52 capability tests before failing the prior byte ceiling;
their matching web/Node sizes and hashes below come from their budget logs.
The failed jobs did not upload a combined package. These are CI measurements,
not a combined artifact seal.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| hyperliquid | 2604676 | 2610176 | 2615296 | **2615296** (+5120) | 10620 |
| combined | 19161304 | 19158016 | 19172352 | **19172352** (+14336) | 11048 |

- Hyperliquid web/Node SHA256: `8699e091854b5a87a700e970711035b914038fc92a8ed4c9f0114b6bde5c5d26`.
- Combined web/Node SHA256: `be7abebb2d5fe840a535d5c60658c1cbe938de6c35d48cfd3091b61b33571888`.

The unchanged planWasmCaps/serializeWasmCaps functions calculate both floors
from these measurements with the existing 10 KiB reserve. The new per-amend
quote acquisition and owner/deadline controls account for the growth. No other
family floor, optimizer, profile, construction policy or safety check changes.
Fresh-head combined consumers must execute successfully, and both independent
order-path CLEARs must explicitly cover this growth.

## 2026-12-07 — BingX indexed supersession queries

Source `d8a96131ead0bce6f91eda6b27f2698e68bbc46d`, tree `bbf2d9612c99b5986018f023333d340f64236238`, includes master
`1b03603f13d70921c69eee74f71f2a5c496b24b5`. Fresh canonical local web/Node builds use Rust 1.99.0,
wasm-bindgen 0.2.129 and Binaryen 132, the unchanged build script/profiles,
required optimization with two -Oz passes, and empty Rust flag overrides.
Input fingerprint: `ce962d670dfe37b67ac5ccb60199af1a11730f1f42f3d8f28751aaafa5d6337f`.
These are retained local measurements, not CI seals.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bingx | 2551890 | 2563072 | 2563072 | 2563072 | 11182 |
| combined | 19147447 | 19158016 | 19158016 | 19158016 | 10569 |

- bingx web and Node SHA256: `cfce1c2cef40780214b1d097c3517c25f95ee78b1ec5bdbdc5371f20f3c5f679`.
- combined web and Node SHA256: `62524d393f11aed82c51c7e44b42d8ab051808c208d295adaf9a1b9e9e221b3a`.

The unchanged measureCombinedArtifact, planWasmCaps and serializeWasmCaps
functions regenerate caps while preserving every existing floor and the
10 KiB reserve. Native leg queries index predecessor membership once and
reuse chain key/destination sets for shared-ID checks, removing nested proof
scans during frame import without changing the refusal predicates. The
optimized full-capacity correctness case measured 5.41 s before and 0.62 s
after on the same native toolchain; these local observations are not CI
performance seals or thresholds. Other family caps, build profiles, optimizer
and generator remain unchanged.

## 2026-12-07 — BingX bounded proof retention on composed master

Source `7ec87eaa2593e0de51d8df1ea10981448b72d0c3`, tree `21b0a1d936ae68d63d0cf85ad83d455dc861b580`, includes master
`1b03603f13d70921c69eee74f71f2a5c496b24b5`. Canonical local web/Node builds use Rust 1.99.0,
wasm-bindgen 0.2.129 and Binaryen 132, the unchanged build script/profiles,
required optimization with two -Oz passes, and empty Rust flag overrides.
Input fingerprint: `4b31fd46eb0b8659e2c21601881f6099ab559da2eab0ea8664555807ed3b6616`.
These are retained local measurements, not CI seals.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bingx | 2551848 | 2558976 | 2563072 | **2563072** (+4096) | 11224 |
| combined | 19147018 | 19152896 | 19158016 | **19158016** (+5120) | 10998 |

- bingx web and Node SHA256: `9db4e178f7e5b2c88432e8f3ec5de856db486d76e0ec8528806cac75d022f9ca`.
- combined web and Node SHA256: `6fee49eb968bf73309cba67f4dfb225f87e6538840a4fa7d59f6225035b7d4e1`.

The unchanged measureCombinedArtifact, planWasmCaps and serializeWasmCaps
functions regenerate the caps after the master merge, preserving both parent
floors and the 10 KiB reserve. Resolved supersession chains compact only after
the complete native transition or imported union; proofs age with retained or
pending clients. Forks, cycles, shared identities and irreducible overflow
remain conservative. This avoids exhausting global pending capacity through
routine confirmed edits, including at the saturated single-edge boundary.
All other family caps, optimizer, profiles and generator remain unchanged.

## 2026-12-07 — BingX transported supersession and pending market scope

Source `3186da63e94a1d7b605904488fc276e69585024e`, tree `09d44475124e17b90c4800b9a3d4c4e99ad81374`, includes master
`a51d5a9331`. Canonical local web/Node builds use Rust 1.99.0,
wasm-bindgen 0.2.129 and Binaryen 132, the unchanged build script/profiles,
required optimization with two -Oz passes, and empty Rust flag overrides.
Input fingerprint: `2c1b990e16608a87ba84bfabadfc0e3e83baa891a6f790c6a0c485aec5c86d03`.
These are local measurements, not CI seals.

| module   | measured B | cap before | rule-17 target |             cap after | reserve B |
| -------- | ---------: | ---------: | -------------: | --------------------: | --------: |
| bingx    |    2548677 |    2540544 |        2558976 |  **2558976** (+18432) |     10299 |
| combined |   19142129 |   19140608 |       19152896 | **19152896** (+12288) |     10767 |

- bingx web and Node SHA256: `81c24f7e83f551b3f4b2f113a84ffdc276968d7890829b09c2a1cb5be07890d1`.
- combined web and Node SHA256: `a0102e913f69f1d8b9190c69efc31e8fb734d81ddedde7871f94adc5160b6b51`.

The unchanged measureCombinedArtifact, planWasmCaps and serializeWasmCaps
functions generated the caps from both retained modules. The 10 KiB reserve,
all other family floors, inventory, optimizer and generator remain unchanged.
Growth carries bounded supersession proofs, market-scoped pending placement
provenance and probe generations, conflict retention, and legacy-state decoding.

## 2026-12-07 — #4130 live cascade authority after the Lighter master merge

Source fix `f626131d4b3db8192b4cfb29313c4362fdb126ca` then plain-merged
master `6b44b2da202b1a2139fe465f61741036abb7afb5` (#4134 Lighter F1Q)
without conflicts at `e86021e3a35c6a3ca14898ec1aa61e00faaff40b`, tree
`10cb9c4ae0429525a9da2b1e677d70a02f77c55f`. Fresh canonical web and Node
builds on that actual composed tree measure BingX 2,529,898 bytes, SHA256
`e16384550c14b02f9b0f93063d22a29ec2b4647fe60ac1ecb2e8c3f5ef0561d7`,
and combined 19,130,056 bytes, SHA256
`59311b496ff86e5adb74284c3283f6079a563bf408eda3499665d91462dd72da`.
The input fingerprint is
`83e073ca819d2f663fbf4e2dc04f77bca6f1547717958fe77dd97f24266c55cb`.
These retained local canonical measurements are not CI seals.

The unchanged updater generates BingX 2,540,544 bytes (10,646 reserve),
and combined 19,140,608 bytes (10,552 reserve), each +1 KiB versus the
preceding proposal. Relative to current master this is +19 KiB BingX and
+23 KiB combined. AsterDEX 2,563,072 and Bitget 3,125,248 remain unchanged.
Both modules fit the preceding ceilings too; generation restores the normal
rounded 10 KiB reserve without manually merging or hand-editing cap numbers.

The shipped order-safety bytes preserve capacity-bound leg conflicts, resolve
confirmed pending IDs before admitting new ones, and retain authoritative
bracket client IDs after ordinary link-row aging without overriding explicit
unknown lineage. Live entry/leg authority is rechecked after cancellation and
read replies and at final HTTP release/re-sign before leg DELETE. A confirmed
status-restricted plain-order replacement retains its accepted result while
its later cancellation remains conservative about lost lineage. These bounded
fixes introduce no new transported identities or supersession protocol.

Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132, required optimization,
empty Rust flags, unchanged profiles and two canonical `-Oz` passes per
target were used, one Cargo process at `-j2`. The unchanged generator APIs
consume the retained modules and preserve master's other family caps.
Fresh dual exact-head CLEARs and successful family and both executed combined
gates remain required; prior-head reviews do not carry through these fixes.

## 2026-12-07 — #4130 complete imports and separated pending overflow

Final safety source `afe234b99097888a01827b4684aef052dc069b78`, tree
`cc28f8cc2b2356892f7b9c8b4be207d734e7615f`, retains the prior plain merge
of master `c90a63afd35ae964a02d33be1216935dc6fcf2e0`. Fresh canonical
web and Node builds measure BingX 2,528,363 bytes, SHA256
`05356b7fea60ddf2041ba1d69842c1d12653fa31c7ade5a96f985d57f23de36c`,
and combined 19,128,484 bytes, SHA256
`b2c7a8480e28a0977dde998fdcf4862bc6eade6b6b295649c1cb95494337c36a`.
The input fingerprint is
`68547d8a6e28a6fbefe049d008519154f751e2b6522ec8cd15f7aeb98e5639d6`.
These are retained local canonical measurements, not CI seals.

The unchanged updater measures these modules and generates BingX 2,539,520
bytes (11,157 reserve) and combined 19,139,584 bytes (11,100 reserve).
Both increase by 2 KiB versus the preceding proposal below, or +18 KiB BingX
and +22 KiB combined versus current master. AsterDEX 2,563,072 and Bitget
3,125,248 remain unchanged. Both measured modules also fit the preceding caps;
the generator restores the rounded 10 KiB reserve, without hand-editing caps.

The additional shipped order-safety code resolves pending only after the full
incoming placement set has merged, clears local pending only on genuinely new
unambiguous native confirmation, and distinguishes lineage loss from pending
overflow. Exact retained legs still cascade under lineage-only uncertainty;
explicit pending or pending overflow never permits a leg DELETE. Global lost
lineage remains conservative for aged restricted replacements with plain client
IDs, while the chosen entry cancellation still proceeds with its Applied result.
VENUE_STATE version 5 carries the overflow bit; versions 1–4 or missing evidence
remain pending unknown. No new identities or supersession were introduced.

The canonical scripts used Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132,
required optimization, empty Rust flags, unchanged profiles and two `-Oz`
passes per target, with one Cargo process at `-j2`. No optimizer, census,
inventory or allowance changed. Fresh dual exact-head CLEARs and executed
successful family and combined gates remain required before merge.

## 2026-12-07 — #4130 bounded uncertainty after the master-only budget split

The master-only reserve was split into #4135 and merged separately. This
BingX fix then plain-merged master `c90a63afd35ae964a02d33be1216935dc6fcf2e0`
at `800999c62808d60461dd1c0bb0562b33238078bb`, with first parent
`0f7c4c0b56f91d64dadf791dd1a11b4fac217961` and tree
`2e7fcdadd60fe4a95042b23263220d0e276648dd`. Both histories were preserved;
the unchanged generator reconciled both parent cap files before measurement.

Fresh canonical builds of that actual merged tree measured both BingX targets
at 2,527,060 bytes, SHA256
`e4bb3d9e29c5b694ba21f6e52df3015a21f1be942ea861178a2deff8490a6822`,
and both combined targets at 19,127,137 bytes, SHA256
`50bb245ce1db58ad6536aa8ce866d8bfc6d9904cd044ba2b77053eace0df74cb`.
The build-input fingerprint is
`bbe676965c12786647e1778457836d9b065cc80ef687108339dcaf27ab584747`.
These are local canonical measurements, not CI seals.

The unchanged updater's `measureCombinedArtifact`, `planWasmCaps` and
`serializeWasmCaps` generate BingX 2,537,472 bytes with 10,412 bytes reserve,
and combined 19,137,536 bytes with 10,399 bytes reserve. Relative to the new
master, this is +16 KiB BingX and +20 KiB combined. AsterDEX 2,563,072 and
Bitget 3,125,248 remain exactly master's values; the earlier proposals below
are historical, not additional increases in this revision.

The shipped safety code retains unknown lineage when bounded tables overflow
or age out, preserves sent unresolved legs after command retirement, captures
row-derived replacement identity before dispatch, and fences placements that
overlap a symbol probe. Both pending lists and native link lists remain bounded
to 768 rows, with sticky incomplete evidence instead of a false settled result.
Explicit leg supersession and market-scoped pending evidence remain fail-closed
follow-ups in TEAL-374; no leg DELETE is inferred from either missing proof.

The canonical scripts used Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132,
required optimization, empty Rust flags, unchanged profiles and two `-Oz`
passes per target, with one Cargo process at `-j2`. No optimizer, census,
inventory or allowance changed. Fresh dual exact-head CLEARs and executed
successful family and combined gates remain required before merge.

## 2026-12-07 — #4130 after the independent-write cleanup merge

The maintainer requested a plain merge of master after #4127 (TEAL-362)
landed its engine-owned independent cascade cleanup and Bitget reserve.
Merge `fb4a40714a5e7ff3ba33f7676c0e82ddae37c863` has parents
`8544f088e6166c5d6ce1ff23702cf138f9dcce92` and master
`15391641549df17240eb2093a4981a66abffc809`, tree
`e9d084763999a2c145fef52a5e10300dbb9bfa94`. Both cap-history entries were
preserved; the caps conflict was resolved by the unchanged generator's
`planWasmCaps` with both parent files, not by choosing numeric literals.
Master's Bitget cap remains 3,125,248 bytes.

Fresh canonical BingX, AsterDEX and combined builds ran on that actual merged
tree, with build-input fingerprint
`e96397de6e0c54114666edf3273ae62352a7e9a7cca3be4d0cdebf647ae53ed8`.
Both optimized targets measured identically in each build:

| module | measured B | SHA256 | generated cap B | reserve B |
| --- | ---: | --- | ---: | ---: |
| BingX | 2,525,239 | `057a1daa088c963c71704a69c1199e2b1109c0fb7fda1ac593b911b3e2a960d5` | 2,536,448 | 11,209 |
| AsterDEX | 2,552,186 | `a95c9e8fa6ee22c2fbdaea8f5442b38a1edf31723dd0ca3952a32a66170262a0` | 2,563,072 | 10,886 |
| combined | 19,119,611 | `72b1895e41f575989fabdebe3cbcaef706ac6107841602481a9eccd0a920eefe` | 19,130,368 | 10,757 |

These are local canonical measurements, not CI seals. The unchanged updater's
`measureCombinedArtifact`, `planWasmCaps` and `serializeWasmCaps` generated the
ceilings from the retained modules, keeping the 10 KiB rounded reserve and
never lowering a parent cap. Relative to master, this raises BingX by 15 KiB,
AsterDEX by 5 KiB and combined by 17 KiB. The bytes compose shipped BingX
TP/SL identity, racing-fill fences and retained protection evidence (#4130)
with independent sibling cleanup after failed leg cancellation (#4127),
Bybit protective-amend refusal (#4131) and AsterDEX V3 clock recovery (#4132).
Unknown writes are never retried.

Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132, required optimization,
empty Rust flags, unchanged profiles and the canonical two `-Oz` passes per
target were used, with one Cargo process at `-j2`. No runtime fix, optimizer
setting, census or inventory allowance was added during this merge. Fresh
exact-head independent CLEARs and executed successful family/combined gates
remain required; earlier-head CLEARs are not carried through the conflict.

## 2026-12-07 — #4130 repairs the composed AsterDEX family ceiling

Master's composition of #4132 V3 clock recovery with #4131 exceeded the
AsterDEX family ceiling by 383 bytes. The maintainer approved folding its
generated reserve into #4130, without changing runtime code or build flags.
PR run [47718954625](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47718954625),
artifact `16016703446` (`wasm-family-asterdex`), sealed source
`0e4940f2b0d1a0516b25a6b1b430d67df5dddaa0`, measured both optimized targets
at 2,542,975 bytes, SHA256
`029e95c1b20f3022b9304327f70d6281bdb570842a407cfc50296f03e83b18b0`.
That CI merge has the exact tree of PR head
`54aaeec67d15e13782ed02b24d1475b472f87a09`, including both earlier PRs;
its sealed build-input fingerprint is
`a4c12725b2edfab69a7a6abcbedee21fae9d8cbfa62be7c775c984f2bb2db4ce`.

The unchanged `update-wasm-caps.mjs` CLI validated the seal, source/run,
fingerprint, pinned tools and flags, then generated an AsterDEX cap of
2,553,856 bytes: `ceil((2,542,975 + 10,240) / 1024) * 1024`, an 11 KiB
increase from 2,542,592 with 10,881 bytes reserve. This restores room for
shipped V3 clock recovery and its composition with Bybit protective-amend
refusal, not a diagnostic or optimizer allowance.

The retained canonical combined modules were remeasured at 19,071,190 bytes,
SHA256 `1078fad7afd90e70d7de1c078c364bd671fdb2ae82e6c3d2eadb425b9b43f808`.
Replanning from them preserves the 19,082,240-byte combined cap and 11,050-byte
reserve. Every other family cap is unchanged by this addition. Fresh exact-head
independent CLEARs and executed successful family/combined gates remain required.

## 2026-12-06 — #4130 after the Bybit and AsterDEX merges

The final merge order is #4131, #4132, then #4130. The maintainer approved a
generated combined reserve measured with all three changes: shipped BingX TP/SL
identity, racing-fill cascade fences and protection-state retention (#4130),
Bybit protective-amend refusal (#4131), and AsterDEX V3 nonce/clock recovery
without replaying uncertain writes (#4132).

A canonical local build at the actual clean master merge
`148ca845fb28442d2a815d8975ba2d47e39f0b9e`, atop master
`fefebe10d9edbf7b5f242dba42b041ab6a972e54`, measured both optimized combined
targets at 19,071,190 bytes, SHA256
`1078fad7afd90e70d7de1c078c364bd671fdb2ae82e6c3d2eadb425b9b43f808`.
The measured tree is `ebd027b9c60400cec5897c278bcfa1ccb663e472`, build-input
fingerprint `a4c12725b2edfab69a7a6abcbedee21fae9d8cbfa62be7c775c984f2bb2db4ce`.
This is local canonical evidence, not a CI seal. The unchanged updater's
`measureCombinedArtifact`, `planWasmCaps` and `serializeWasmCaps` generated
19,082,240 bytes: `ceil((19,071,190 + 10,240) / 1024) * 1024`, restoring
11,050 bytes reserve. This adds 4 KiB to the earlier proposed combined cap,
17 KiB in total above master's 19,064,832-byte cap.

The same source's BingX family measures both targets at 2,518,498 bytes,
SHA256 `bf7cdb8f9d5731059aceb8026ad7a4a19b599908a357fa487782d3086e8f9a01`,
within the unchanged 2,523,136-byte family cap by 4,638 bytes. Rust 1.99.0,
wasm-bindgen 0.2.129, Binaryen 132, required optimization, empty Rust flags,
unchanged profiles and the canonical script's two `-Oz` passes were used for
both builds. No family cap, optimizer setting or inventory allowance changed
in this reserve commit. Final-head independent CLEARs and actually executed
successful family/combined CI gates remain required.

## 2026-12-06 — #4130/#4131 composed order-safety reserve

The maintainer approved restoring the combined reserve for shipped order-safety
bytes: BingX TP/SL identity (#4130) and Bybit protective-amend refusal (#4131).
A canonical local combined build measured optimized web and Node modules at
19,067,646 bytes, both SHA256
`9e740575eef5324ae2a3d11e1d74fc9ca5daff9b6a3eef31ab9a8efdf4aae965`.
This is a local composed measurement, not a CI-sealed artifact. Its source is
the clean automatic merge of #4130
`9af1d378ebf33907a1f4029261f3539901e5bf8b` and #4131
`d8dc063f5b6d1a115372c1a34d67f48499e67505`, over master
`0a03b62415e719c1ab299cf879adec537ca31bae`, with tree
`ed3e81a2147f8f264af3c9463a22df41d5827e69`. The temporary no-commit merge was
removed after retaining the measured packages; #4131's source and family-cap
change are not included in #4130.

The build ran `SAFE_CEX_WASM_OPT=required CARGO_BUILD_JOBS=2 bash
sdk-rs/harness/build.sh` with pinned Rust 1.99.0, wasm-bindgen 0.2.129 and
Binaryen 132 on PATH. Rust flags were empty, profiles unchanged, and the script's
two `-Oz` passes ran for each target. The unchanged updater's
`measureCombinedArtifact`, `planWasmCaps` and `serializeWasmCaps` generated
19,078,144 bytes from this measurement: `ceil((19,067,646 + 10,240) / 1024) *
1024`, a 13 KiB increase from 19,064,832 with 10,498 bytes reserve. Other family
ceilings are unchanged by this combined-cap commit.

The attempted bounded pair-comparison validator measured 19,065,112 bytes in
CI, 52 bytes larger than the original hash-set validator's 19,065,060 bytes;
that experiment was reverted before this composed build.

The initial plan had #4130 landing first, but #4131 landed first at master
`c80482b206b614d7344889b0078ea14990141da3`. A clean plain master merge into
#4130 produced `42316b72086007a775197327462f4c6b886feedd`, tree
`38909ecc86118065d79ccc0c532e937a44d6a226`, build-input fingerprint
`015ea88d784d45f1144bcf2337363e4bd5c0c25d2937c94126207ae4fc580bd4`.
The same canonical build was rerun on that actual merged head: both targets
again measured 19,067,646 bytes with the identical SHA256 above. Re-running
the unchanged generator API retained the 19,078,144-byte combined ceiling
and 10,498-byte reserve. This second measurement is also local, not a CI seal.
#4130 now lands second; no linear size-composition assumption was used.
Fresh exact-head independent CLEARs, both actually executed successful
combined-consumer jobs and final-head size checks remain merge gates.

## 2026-12-06 — #4130 BingX native bracket identity and protection certainty

CI [47709642399](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47709642399),
artifact `16012399647` (`wasm-family-bingx`), sealed merge source
`f6a333fab79c00ed91fa1758fed398aaacc960f4` for PR head
`35bdd31d57bc10357318c426054c6a724e2ca221`, measured optimized web and Node
modules at 2,512,272 bytes (Node SHA256
`d8a7e174bc48099d40bdbd16326133d3debb69782318b720a035a94509f263d6`).
`update-wasm-caps.mjs` validated the seal, source/run, pinned tools/flags and
unchanged build-input fingerprint, then generated a BingX cap of 2,523,136
bytes: measured size plus 10 KiB, rounded up to KiB, a 16 KiB cap increase
with 10,864 bytes reserve. Native entry/leg ID transport, pending-leg tracking
and conservative protection-evidence validation execute in the shipped order
path; removing or gating them would restore the EYJ/F06/DZG safety failures.
The combined ceiling remains 19,064,832 bytes; other families and build flags
are unchanged. New-head executed combined consumers and size checks remain
required before merge.
## 2026-12-07 — master-only composed safety reserve

The maintainer requested a budget-only unblock separate from the unmerged
BingX identity work in #4130. Fresh canonical builds used master itself,
`15391641549df17240eb2093a4981a66abffc809`, tree
`6e01387c09d8ab25add36e04dee3ee6695e3bb36`, input fingerprint
`5211f2170ddc1119a4f7cfb74270f0336115f98c9b802f9f045a6a81ce3dc55c`.
No #4130 code is included, and BingX's cap stays 2,521,088 bytes.

The earlier AsterDEX overrun measured 2,542,975 bytes before #4127 landed.
Current master, including #4131, #4132 and #4127, measures 2,552,186 bytes
for both AsterDEX targets, SHA256
`a95c9e8fa6ee22c2fbdaea8f5442b38a1edf31723dd0ca3952a32a66170262a0`.
Both combined modules measure 19,106,393 bytes, SHA256
`82da8ce7b02fc2b9bb82df7a54588321d5fecf9dbfa960c3120aab7347a5075e`.
Both already fit the newer master ceilings, but have less than 10 KiB reserve.

The unchanged updater's `measureCombinedArtifact`, `planWasmCaps` and
`serializeWasmCaps` generate AsterDEX 2,557,952 → 2,563,072 (+5 KiB),
leaving 10,886 bytes reserve, and combined 19,112,960 → 19,117,056 (+4 KiB),
leaving 10,663 bytes reserve. This restores the normal rounded 10 KiB reserve
for shipped AsterDEX V3 clock recovery (#4132), Bybit protective-amend refusal
(#4131) and engine-owned independent cleanup (#4127), without uncertain-write
replay. Other family caps, runtime code and inventories are unchanged.

These are local canonical measurements, not CI seals. Rust 1.99.0,
wasm-bindgen 0.2.129, Binaryen 132, required optimization, empty Rust flags,
unchanged profiles and the canonical two `-Oz` passes were used, with one
Cargo process at `-j2`. One independent CLEAR and successful new-head family
and combined gates remain required for this budget-only PR.

## 2026-12-04 — #4068 combined position completeness after master merge

CI [47377055117](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47377055117)
at `ddd57bcac33cc08b4ad86b47af6ee50efe0f9d50` measured the optimized combined
web and Node modules at 18,930,299 bytes (SHA256
`c1571085d688e9635573ca9faa51a3ffaa4a22cd39640df023ca9f7a4742b056`). Both
combined-consumer jobs passed all 52 tests before the byte ceiling failed.
The position completeness changes composed with master exceed the previous
18,892,800-byte combined ceiling. Restore the 10 KiB reserve, rounded up to KiB:
18,940,928 bytes. Family ceilings and build flags are unchanged.

## Cutover values (2026-11-19, master d68c0f8d2053)

- combined: 18087936
- default for an unlisted venue: 1343488
- apexomni: 2232320
- asterdex: 2396160
- backpack: 2204672
- binance: 2410496
- bingx: 2291712
- bitget: 2929664
- bitgetusdc: 2929664
- bitrue: 2040832
- bitunix: 2071552
- blofin: 2203648
- bybit: 2696192
- coinbase: 2478080
- cryptocom: 1946624
- grvt: 2171904
- hyperliquid: 2440192
- hyperliquidspot: 2440192
- kraken: 2423808
- krakenspot: 2423808
- kucoin: 1997824
- kucoinspot: 2680832
- lighter: 2354176
- lighter-robinhood: 2354176
- mexc: 2084864
- okx: 2192384
- orderly: 1914880
- paradex: 2442240
- phemex: 2253824
- polymarket: 1797120
- txflow: 2298880
- weex: 2161664
- woo: 2885632

## Combined and default venue ceilings

    Single-venue family bundles: 1.28125 MiB (RUST_WASM_FAMILIES.md), raised from
    1.25 MiB for FetchAccount decoding in every identity venue. The combined ceiling caps
    total package size; Sam raised the combined ceiling to 17 MiB on 2026-11-06 after #3140 measured 16,778,652 B.
    #3640 raised it to 17.25 MiB (coordinator call, recorded in the Sam decisions doc): the native store cutover
    moves the store sections and managed-order joins into Rust and deletes the TS store machinery; pinned
    optimized build measured 17,856,202 B (SHA256 ace1672aa095232b48e78e281067c3d2328c9b47da87178e384e9a14d429d6a6).

## Shared provenance (before the venue map)

    #2219 Base64Url/EvmHex signing on the #2208 tip: CI Bitget 1,482,166 rounded up to KiB (overseer ceiling 1448 KiB);
    #2224 serial call pacing: CI 1,482,920, +1 KiB under the 2 KiB shared-code rule.
    AsterDEX: managed sockets (#2212) measured 1,384,485 in CI, within the standing 5% venue
    allowance over the opt-s 1,330,120 cap; #2219 signing encodings: CI 1,385,845, then #2224 serial call
    pacing: CI 1,387,161, rounded up to the KiB.
    Bybit managed-socket adoption: overseer ruling (ddi2il) 2026-10-26, 1412 KiB, replacing the
    Plan-adoption allowance; it removes Bybit's legacy socket supervisor and inventory sites.
    #2219 shared signing encodings: CI 1,445,978, 1413 KiB by overseer ruling.
    Kraken composed CI: 1,399,905, then #2219 signing encodings 1,400,974, rounded up to KiB under the
    standing venue allowance.
    #2223 shared credential core: CI Bitget/USDC 1,481,804 and AsterDEX 1,385,869 rounded up to
    KiB, each a <=2 KiB shared-code raise pre-approved by the overseer while the combined holds.
    #2223 composed with #2219 on the #2245 tip: CI Bitget 1,482,944, AsterDEX 1,386,952 and Kraken
    1,402,082, each rounded up to the KiB as a <=2 KiB shared-code raise (standing ruling);
    the overseer confirmed Bitget 1449 KiB with a 1452 KiB ceiling.
    Kraken beta error custody CI: 1,404,713 bytes, rounded up under the standing
    5% venue allowance; unrelated venue overrides remain unchanged.
    #2223 on #2247: CI Kraken 1,405,315 rounded up to 1373 KiB, a <=2 KiB shared-code raise (pre-approved).
    #2223 on #2224/#2248: CI Bitget 1,483,869 (1450 KiB, within the 1452 KiB ceiling) and AsterDEX
    1,387,670 (1356 KiB), each a <=2 KiB shared-code raise.
    #2223 on the #2259 tip: CI Bybit 1,446,915 rounded up to 1414 KiB, a <=2 KiB shared-code raise.
    AsterDEX host address setup (#2233): CI 1,417,307, rounded up to 1385 KiB under the
    standing venue allowance; the larger of it and the incoming cap.
    Tip after #2223 plus #2233: CI AsterDEX 1,418,786-1,419,038 rounded up to 1386 KiB, a <=2 KiB shared-code raise.
    #2262 shared hosted-codec layout (Bitunix hosted signing): CI AsterDEX 1,419,317, rounded up
    to 1387 KiB, a <=2 KiB shared-code raise over 1385 KiB; the larger of it and the incoming cap.
    #2279 (engine uncertain-placement fence and re-ask): CI Bitget 1,485,945 (1452 KiB, at the
    ceiling), AsterDEX 1,420,478 (1388 KiB), Bybit 1,448,312 (1415 KiB) and Kraken 1,407,904
    (1375 KiB), each a <=2 KiB shared-code raise. CI on b666a1a9a54 (with the re-ask flag):
    Kraken 1,408,110, rounded up to 1376 KiB (overseer: push the CI number now).
    AsterDEX status-table classification (#2270) composed on the tip with the #2279 fence engine:
    1,423,639 measured locally, rounded up to 1391 KiB under the standing venue allowance.
    #2288 (engine fence without a lock scope, Phase B): CI Bitget 1,487,624 (1453 KiB; the
    overseer raised the P1 fence ceiling to 1456 KiB), Bybit 1,452,004 (1418 KiB), AsterDEX
    1,422,195 (1389 KiB) and Kraken 1,409,432 (1377 KiB), within the overseer's P1 fence ruling
    (at most +4 KiB over the pre-fence tip). Bybit fence opt-in (#2291): CI 1,452,035,
    rounded up to 1419 KiB. Engine settle-only condition wait (#2274): CI 40359589419 Bitget
    1,488,071, rounded up to 1454 KiB (shared engine growth, <=2 KiB pre-approval).
    #2309 run 40467597908, job 122069099302: CI Kraken/Spot 1,410,076 (+337 B ungated verdict surface).
    Rounded to 1,411,072 (+1 KiB) under the <=2 KiB shared-code rule.
    #2317 final HL/HLSpot: CI run 40506842978, job 122199595636 measures 1,418,513 B.
    ddi2il rule: ceil KiB + 2 KiB = 1388 KiB; required correction and breakdown in PR.
    One linked secp256k1/keccak implementation; dependency features and combined cap unchanged.
    #2334 hosted-signing feature split, run 40610920529 artifacts: Paradex 1,403,676 and HL/HLSpot
    1,363,789 B; each lowered to ceil KiB + 2 KiB (1373 and 1334 KiB).
    Cutover 10-29: HL/HLSpot raised to 1344 KiB (release run 40859840322 measured 1,366,837 B),
    leaving room for HL structured remote signing (#2362).
    #2356 European Options cutover: local optimized Binance family 1,448,609 B;
    #2368 links the advertised Options decoders: 1,460,760 B locally; ddi ruled
    ceil KiB + 2 KiB (1429 KiB). Split Options from the family after cutover.
    #2367 Paradex keyless remote signing (device descriptor parser, PublicKey setup,
    hosted-wallet): local optimized Paradex 1,482,511 B; ddi ruled ceil KiB + 4 KiB
    (1452 KiB) for local/CI drift, without waiting on CI. Split the device build later.
    Cutover 10-29: asterdex raised to 1403 KiB (release run 40863850081 measured 1,434,289 B).
    Frame-fed engine core (frameFed mode, ingest skeleton, VENUE_STATE): local optimized
    Bybit 1,455,883 B; ddi ruled ceil KiB + 2 KiB for the frame-fed work (1424 KiB).
    Bybit frame-fed (VENUE_STATE) with the merged ingest decoders: 1,468,570 B (1437 KiB).
    Hyperliquid frame-fed with the merged ingest decoders: 1,377,242 B (1347 KiB).
    Frame-fed ingest on master efe84b645c5 (every beta family measured locally): Binance
    1,484,450, Bitget 1,522,283, Bybit 1,479,891, AsterDEX 1,453,174, Kraken 1,448,429 and
    Paradex 1,515,321 B; ddi ruled ceil KiB + 2 KiB for frame-fed core growth.
    Binance frame-fed USD-M/COIN-M (limit-stop VENUE_STATE, source-leverage ingest) on the
    cap-sweep master: local optimized Binance 1,501,037 B; ceil KiB + 2 KiB (1468 KiB), frame-fed ruling.
    Binance spot and PM frame-fed (VENUE_STATE v2 routing): local 1,505,790 B, +4,753 B;
    ceil KiB + 2 KiB (1475 KiB), frame-fed ruling.
    LOCAL Rust algos (chaser, TWAP, exec) link into every family (Sam, option a):
    each cap is its CI wasm-family node size on master 3617d7fad63 (run 41052374903)
    plus 10 KiB, rounded up to a KiB.
    Tightest families at CI (abc18ecd30a) + 10 KiB, rounded up to KiB, before the exec store fix.
    #2650 Bitget flat leverage read: CI 2,140,041 B; ddi's rule, CI + 10 KiB, rounded up to a KiB.
    #2700 Phemex replacement condition wait: CI 1,931,732 B; ddi's rule, CI + 10 KiB, rounded up to a KiB.
    #2812 readPositions: CI run 41375427208; Sam's order, CI + 10 KiB, rounded up to a KiB, for every family over its cap.
    #2819 hosted Nuke fresh read: CI run 41378308674; ddi's fix-forward, CI + 10 KiB, rounded up to a KiB, for every family over its cap.
    11-02 nuke account cancel (#2831, #2852): CI run 41415587553 measured backpack 1,832,476, bitrue
    1,772,155, coinbase 1,773,663, grvt 1,739,939, kucoin 1,550,412, kucoinspot
    2,063,720, mexc 1,687,491, orderly 1,682,273, polymarket 1,560,737, txflow 1,790,189, woo 2,327,820 B.
    ddi2il ruling: each raised to CI size plus 10 KiB, rounded up to the KiB.
    CI run 41423920329: bitgetusdc 2,242,622, hyperliquidspot 2,037,311, krakenspot 2,065,964, lighter-robinhood
    1,938,379 B; each CI size plus 10 KiB, rounded up to the KiB, and its shared-family sibling to the same.
    CI run 41564406653 (master 473d18325b0): backpack 1,849,438 (run 41560014089), bitrue 1,787,754,
    coinbase 1,789,891, grvt 1,756,323, kucoin 1,566,571, kucoinspot 2,087,973,
    orderly 1,697,103, polymarket 1,576,543, txflow 1,806,532, weex 1,898,411, woo 2,354,045 B. ddi2il
    ruling: each raised to CI size plus 10 KiB, rounded up to the KiB.
    #2945 managed-socket data silence: CI run 41599669844 measured bingx 1,970,123 B; ddi2il ruling,
    CI size plus 10 KiB, rounded up to the KiB.
    #2958 shared broker-role setup: CI 41617609699 measured BloFin 1,923,215, Bybit 2,148,560,
    OKX 1,910,027 and Kraken 2,097,992 B; ddi2il approved CI + 10 KiB rounded up, including the Kraken sibling.
    #2961 KuCoin provider custody: CI 41611993463 measured 1,630,161 / 2,211,621 B.
    ddi2il approved each CI size plus 10 KiB, rounded up to the KiB, after shared-provider attribution.
    #2981 WOO account-read attribution: CI measured 2,365,883 B; ddi2il approved
    CI size plus 10 KiB, rounded up to the KiB.
    Batch #2989/#2994/#2995 on master 05275f74aec: CI run 41774217377 measured bingx 1,987,316,
    hyperliquid 2,066,112 and phemex 2,023,431 B; ddi2il ruling, CI size plus 10 KiB, rounded up to the KiB.
    Master CI run 41783084277: apexomni 1,959,768, asterdex 2,099,176, backpack 1,860,786,
    binance 2,157,319, bybit 2,163,030, coinbase 1,800,411, hyperliquid/spot 2,069,390 and weex 1,909,946 B.
    ddi2il ruling: CI size plus 10 KiB, rounded up to the KiB; shared-family siblings carry the same cap.
    Read-cover batch (#3010/#3016/#3005/#3007 engine plus venue covers) at SDK 3b9f6b0fe2b: cut run 41796230942
    measured binance 2,172,329, bingx 2,002,885, bitget 2,293,016, bitunix 1,826,666, blofin 1,939,942, bybit 2,177,290, cryptocom 1,704,291, hyperliquid 2,083,308, lighter 1,968,734, mexc 1,717,351, orderly 1,710,152, paradex 2,198,375 B;
    ddi2il ruling: CI size plus 10 KiB rounded up to the KiB, shared-family siblings set equal.
    #3020 OKX read covers: cut run 41797896337 at e7e0251a87d measured okx 1,924,239 B;
    ddi2il ruling: CI size plus 10 KiB rounded up to the KiB.
    Paradex at b716d928440: cut run 41798863064 measured paradex 2,211,804 B;
    ddi2il ruling: CI size plus 10 KiB rounded up to the KiB.
    #3023 page rule at 2495abee4f1: cut run 41799876396 measured kraken 2,111,267, kucoinspot 2,224,069,
    lighter 1,980,286 and woo 2,377,495 B; ddi2il ruling: CI size plus 10 KiB rounded up, siblings equal.
    #3027 single-pass aggregate decoding: CI run 41800378776 measured AsterDEX 2,110,514 and BingX 2,009,588 B.
    ddi2il ruling: CI size plus 10 KiB rounded up to the KiB; typed envelope/row staging removes repeated JSON scans.
    #3035 CI run 41810769240: bitrue 1,803,160 B; txflow 1,819,613 B.
    CI + 10 KiB rounded up; TxFlow retains #3031's cap from pre-refactor CI 1,819,696 B.
    #3019 KuCoin 400002 resync: CI run 41794279458 measured kucoin 1,657,796 and kucoinspot 2,237,656 B.
    ddi2il ruling: CI size plus 10 KiB, rounded up to the KiB. Shared engine queue, issuance and
    admission code is newly linked by KuCoin; Binance already carries this machinery.
    #3028 refresh ask (step 3) at 466b16cd11e: PR run 41804469904 measured
    apexomni 1,974,257, asterdex 2,113,727, backpack 1,876,304, binance 2,184,476, bingx 2,015,091,
    bitget 2,306,497, bitrue 1,810,954, blofin 1,952,470, bybit 2,189,590,
    coinbase 1,816,299, grvt 1,768,339, hyperliquid 2,095,474, kucoin 1,647,848, kucoinspot 2,235,996,
    okx 1,936,660, paradex 2,223,483, phemex 2,040,251, polymarket 1,587,809, txflow 1,827,125,
    weex 1,925,507, woo 2,388,474 B;
    ddi2il standing rule: CI size plus 10 KiB rounded up to the KiB, shared-family siblings equal.
    #3028 after merging #3039 at 9bf12da7671: PR run 41845929983 measured bitunix 1,838,517,
    cryptocom 1,716,657, kucoin 1,670,273, kucoinspot 2,253,260, lighter 1,991,579, mexc 1,729,817 B.
    #3018 protective amend at 824ff543b6d: CI run 41854021043 measured apexomni 1,972,043, backpack 1,874,324,
    binance 2,183,974, bybit 2,189,768, coinbase 1,813,226, grvt 1,770,412, phemex 2,038,226, polymarket
    1,590,031 and weex 1,923,438 B; ddi2il ruling: CI size plus 10 KiB rounded up to the KiB.
    #3018 after merging master 78bc1ae5a39: CI run 41870743418 at c9d4de158d5 measured bybit 2,201,340 and
    kraken 2,125,098 B; ddi2il ruling: CI size plus 10 KiB rounded up to the KiB, krakenspot equal to kraken.
    #3047 Phemex read covers at d8899b7a3e0: PR run 41868980693 measured phemex 2,054,401 and
    kraken 2,121,746 B; CI size plus 10 KiB rounded up to the KiB, krakenspot equal to kraken.
    #3018 after merging master d171fbb0e31: CI run 41893192741 at b94d76fa368 measured asterdex 2,125,918,
    bingx 2,026,253, mexc 1,743,880 and orderly 1,721,849 B; ddi2il ruling: CI size plus 10 KiB rounded up to the KiB.
    master b0d2122742d (#3018 + #3056) release cut: run 41901638294 measured binance 2,195,793 B;
    CI size plus 10 KiB rounded up to the KiB.
    #3073 run 41931095253 measured bitget and bitgetusdc 2,334,811 B.
    ddi2il ruling: CI size plus 10 KiB rounded up to the KiB; siblings equal.
    #3094 run 42062090938 measured bybit 2,214,254 B; CI size plus 10 KiB rounded up to the KiB.
    #3106 run 42097859473, job 127493304972: hyperliquid 2,108,435 B at 8d94727188a.
    CI size plus 10 KiB rounded up to the KiB; hyperliquidspot shares the family cap.
    #2314 Lighter managed sockets: job 127434185656 measured lighter 2,034,142 B;
    CI size plus 10 KiB rounded up to the KiB, lighter-robinhood equal to lighter.
    #3118 run 42112075305 measured asterdex 2,139,837 B; CI size plus 10 KiB, rounded up to the KiB.
    #3114 run 42104530272 measured hyperliquid 2,106,596 B: a single-venue family pays the outlined
    shared-ticker/orders-held calls without the combined dedup. CI size plus 10 KiB rounded up; siblings equal.
    #3122 run 42126229513 measured paradex 2,239,351 and blofin 1,979,025 B (guarded stop edits,
    put-back, BloFin native amends and read-backs). CI size plus 10 KiB, rounded up to the KiB.
    #3127 run 42140111861 measured kucoin 1,681,540 B (guarded futures stop edits and put-back).
    CI size plus 10 KiB, rounded up to the KiB.
    #3128 run 42146728975 measured apexomni 2,002,359 B: amends stream as serial Plans (cancel proof
    and put-back). CI size plus 10 KiB, rounded up to the KiB.
    #3130 run 42154583609 measured backpack 1,926,668 B: trigger amends stream as serial Plans
    (proof read and put-back). CI size plus 10 KiB, rounded up to the KiB.
    #3138 run 42166643605 measured bitrue 1,829,700 B: guarded stop edits, cancel-proof polling and
    put-back. CI size plus 10 KiB, rounded up to the KiB.
    #3199 run 42280800704, job 128112974377 at a527a7ccff0 measured okx 1,973,874 B.
    CI size plus 10 KiB rounded up to the KiB; all OKX variants share the okx family cap.
    #3202 run 42280173727 measured bitget 2,379,303 B; CI size plus 10 KiB rounded up
    to the KiB, bitgetusdc equal to bitget.
    #3198 + #3201 combined on master 6228bbef939 (#3206 CI merge-ref job) measured bitget
    2,364,891 B; CI size plus 10 KiB rounded up to the KiB, bitgetusdc equal to bitget.
    #3143 run 42181736999 measured hyperliquid 2,126,281 B: the public data watch, error-channel
    refusals and Control::Unwatched. CI size plus 10 KiB, rounded up to the KiB; siblings equal.
    #3152 run 42200843544, job 127838799471 measured bingx 2,063,923 B.
    CI size plus 10 KiB, rounded up to the KiB.
    #3149 run 42197163575 measured hyperliquid 2,143,008 B: activeAssetData scoping, the
    FetchLeverage read and subscription.count. CI size plus 10 KiB, rounded up; siblings equal.
    #3158 run 42215250423, job 127884302751 measured lighter 2,068,697 B.
    CI size plus 10 KiB, rounded up to the KiB; lighter-robinhood equal.
    #3170 on master (merge a5bd5e671b6), run 42318845632, jobs 128238566076 and 128238565994
    measured kucoin 1,791,027 B and kucoinspot 2,346,832 B.
    Independent family caps: CI size plus 10 KiB, rounded up to the KiB.
    #3168 run 42227488436, job 127925185663 measured bybit 2,246,685 B.
    Guarded Partial edits add serial Plans, terminal/lineage reads and one-shot put-back.
    ddi2il standing rule: CI + 10 KiB rounded up; all Bybit variants share this family cap.
    #3145 run 42218930349 job 127896386942 measured hyperliquid 2,153,944 B: trades as last for
    watched coins. CI size plus 10 KiB, rounded up to the KiB; siblings equal.
    #3150 final runtime, same-run comparison 42258955401: PR merge d820d0d012d vs
    exact master first-parent 0115ba8df07. Source head d04b192d1b1; URL/RPC tables removed.
    Only over-cap families receive measured CI bytes + 10 KiB, rounded up to a KiB; HL siblings equal.
    #3187 run 42251340763 measured binance 2,212,299 B: PM algo migration and cancel proof.
    CI size plus 10 KiB, rounded up; all Binance aliases use this single family cap.
    #3178 run 42239151280, job 127965614325: Hyperliquid 2,154,756 B at 81206ca3c02.
    CI size plus 10 KiB rounded up to the KiB; Hyperliquid Spot shares the cap.
    #3188 startup attribution, run 42260192686 at cda38ed52a9: CI + 10 KiB rounded up.
    Only measured over-cap families grow; shared siblings stay equal and larger incoming caps win.
    #3207 run 42279265759, job 128106963965 measured Bitget 2,390,477 B.
    CI size plus 10 KiB rounded up to KiB; BitgetUSDC shares the family cap.
    #3202 on #3207 (merge 62c3b59c872), run 42305638406, job 128195021443 measured Bitget
    2,409,448 B. CI size plus 10 KiB rounded up to the KiB; BitgetUSDC shares the family cap.
    #3219 drb public on master, source 58c9e8eb9: CI run 42352093025, job 128342498489
    measured web Coinbase at 1,924,268 B. CI + 10 KiB rounded up; Coinbase Spot shares the family cap.
    #3220 KuCoin hosted signing: run 42324881707, job 128258225940 measured 1,827,119 B.
    CI size plus 10 KiB rounded up to KiB; KuCoin Spot retains its existing cap.
    #3210 run 42320236420, job 128244910061 measured Bitget 2,422,853 B at 191de16bd7d.
    CI size plus 10 KiB rounded up to the KiB; BitgetUSDC shares the family cap.
    #3229 hosted Backpack: run 42352281022, job 128343086016 measured 1,994,139 B.
    Backpack keeps that CI size plus 10 KiB, rounded up to the KiB.
    #3229 after master merge: run 42392889181, job 128464301381 measured 2,000,456 B
    at CI merge ba85167cc7c. CI size plus 10 KiB, rounded up to the KiB.
    #3193 at ad4f1d6d5d9: seven CI measurements + 10 KiB, rounded up to KiB.
    Later master caps win per family; shared-family siblings remain equal.
    #3111 historical run 42096897919 measured HL siblings at 2,106,939 B; current larger caps retained.
    #3306 CI3 run 42490856791, merge 331730698740: Bitunix 1,905,582 B; OKX 2,035,284 B.
    CI bytes plus 10 KiB rounded up to KiB; never below either incoming parent cap.
    #3397 run 42552867793 at 2cfc2f3a0ce: Bybit 2,281,554; Coinbase 1,954,575;
    MEXC 1,873,137; Orderly 1,744,951 B. Preserve these CI + 10 KiB floors;
    newer master measurements and larger incoming caps remain authoritative.

    #3281 merge: max(d9b5310e7d1, 6c158931c59) for every parent cap.
    Current master dominates; retain both parents' measurement provenance
    and the #3281 measured-headroom regression (run 42422693183, 5025f1670c7).
      // #3302 merged source 207b88974ec: web/Node each 2,218,910 B, standard AsterDEX build.
      // CI run 42564749959, job 128989112359, merge 0bac20f54f5f: web/Node each 2,219,070 B.
      // Rule 17: measured bytes + 10 KiB, rounded up to KiB; larger parent floors retained.

    #3391 run 43040714236 at 86083b569b50: exact-head failing family sizes + 10 KiB, rounded up.
    Preserve larger existing caps; per-family byte measurements and job IDs are pinned in wasm-budget.test.mjs.
    #3397 fresh merged-tree measurements: Rust 1.99.0, wasm-bindgen 0.2.129,
    Binaryen 132, two -Oz passes via build.sh; all older provenance remains below.

    #3317 merge: max(45302e5486f, cba9c99c82a) per parent cap;
    retain each measurement's provenance, including the current CI WOO floor.
    #3317 merge with afccf1049cc: max(5f3c601be34, afccf1049cc) for each cap;
    both parents' measurement histories are retained below.
    #3499 merge f2a87132c777: fresh local optimized web/Node measurements.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz; bytes/hashes in wasm-budget.test.mjs.
    Current bytes + 10 KiB rounded up, retaining every larger parent floor.

## apexomni (cap 2232320)

    #3300 post-#3306: run 42557412385, job 128966462873, CI merge 291f65994cda.
    Optimized web/node measured 2,078,907 B; CI plus 10 KiB rounded up to KiB.
    #3300 merge c4d663622c01: local optimized web/node 2,092,748 B; measured + 10 KiB rounded up.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue apexomni, twice -Oz.
    #3302 run 43517974996, source 0375249bc56e, artifact 14081617722: web/Node/replay 2,093,078 B.
    Pinned Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz; measured + 10 KiB rounded up.
    Retain historical floors and cap+1 refusal; the former cap missed the reserve by 22 B.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093433805: web/Node/replay 2,094,662 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101309480: web/Node/replay 2,099,376 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636287, artifact14112672780; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,100,887 B; SHA256 77668ba3c8e46c6365627540656151f3d8a78531c2fef79cbf897c68ef040088.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_101_409 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue apexomni
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2220751 B.
    SHA256 dfb0fa2d787dc732c417206db14e03399e764d9e844e674edb00eab89a3a710e; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14426802575.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,221,403 B; SHA256 193bb6035b6b8ec007bc59426a3c8d041a9078544a141f942f71cfd9f1eaaa97.
    Parent cap 2,231,296 B left 9,893 B; coordinator: measured + 10 KiB, rounded up to KiB.

## asterdex (cap 2396160)

    #3448 merged head 9b737161757f: CI run 43061512265, artifact 13873588589.
    Optimized web/node 2,197,821 B + 10 KiB, rounded up to KiB.
    #3395 run 42561995598, merge c4b68c461e1f: CI web/node 2,187,368 B + 10 KiB, rounded up.
    #3302 merge 80d25442f36f: local optimized web/node 2,231,057 B; measured + 10 KiB rounded up.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue asterdex, twice -Oz.
    #3302 merge 359c4b3e3c4d: local optimized web/node 2,231,732 B; measured + 10 KiB rounded up.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue asterdex, twice -Oz.
    #3438 merged-head local build.sh --venue asterdex: web/node 2,197,178 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3425 run 43176700451/job 131043125663, CI source cca7b8337ad3:
    web/Node 2,208,996 B; current measured maximum + 10 KiB, rounded up.
    Shared engine valuation/native-size policy; retain unknown instead of a partial value.
    #3448 head 9a736b2a6bf1: run 43198030267/job 131114624468, artifact 13934600864.
    Optimized web/Node 2,211,230 B + 10 KiB, rounded up to KiB.
    #3302 run 43319605083, CI merge fb0f9b777241: optimized web/Node 2,245,672 B.
    Job 131537312211 / artifact 13990380922; current bytes + 10 KiB, rounded up.
    #3302 web/Node: reviewed 3df8707ddee4 measured 2,256,476 B; isolated a5b5284402c8 measured 2,247,295 B.
    build.sh --venue asterdex; Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz; +10 KiB, retain higher floor.
    Isolated WASM SHA256 b75f55fc133ad54919521fd09bd1274e4f6ddf54f9d761656b7d62a985830d36.
    #3397 run 43319466529/job 131536920564, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,211,866 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990660547; SHA-256 39ec0ebda4cdf700bf11a73ef9009b5c7ff7f92ecee38d62e2da36096c5a6a89.
    #3302 merge 1ccd7b26df0b: local optimized web/Node 2,257,016 B; +10 KiB rounded up.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz; retain larger parent floors.
    SHA256 c311efa0fd52b2350179a6aa4bed061d8289aa41ce830316ef1eb05b49c5a575.
    #3391 run 43204096369/job 131135453773, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,216,296 B; current measurement + 10 KiB, rounded up.
    #3391 run 43263509956/job 131345282843, artifact 13966760078; CI source 0fd07e1c89f8.
    Optimized web/Node 2,219,023 B + 10 KiB, rounded up; c7c32191002a + master 0c1b6dc17cd9.
    Rust 1.99.0 / wasm-bindgen 0.2.129 / Binaryen 132.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,221,326 B.
    build.sh --venue asterdex; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 merge aa2dc74ee433 + master aa78ef0a06b7: local optimized web/Node 2,231,055 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132, required two -Oz passes; +10 KiB rounded up.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14094386070: web/Node/replay 2,258,086 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101975996: web/Node/replay 2,263,190 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636260, artifact14112563027; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,264,745 B; SHA256 0dda31c9b2d4b80e09af5654ce3bb096647fd5c6a153037acda1564c7e90efb4.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_265_275 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue asterdex
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2385027 B.
    SHA256 e6a1adab7ecb17c1b16b0bb17851c5b82e835cb7a2d3e1995fc00fb8fa57986b; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## backpack (cap 2204672)

    #3438 merged-head local build.sh --venue backpack: web/node 2,036,671 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101806150: web/Node/replay 2,047,591 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636246, artifact14112672710; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,048,859 B; SHA256 2630ae63a9a7ef9d382ac49c264ff62e92a8d232df0a91e10533a2dd0242db60.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_049_388 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3566: only Backpack links the new admission decoder/capture by default; other families stay opt-in.
    Pinned build.sh --venue backpack: optimized local web/Node 2,082,554 B; CI43755040219/job132937508086 web2,076,180 B.
    max(measured) +10 KiB rounded up; retain the 2,060,288 B floor/provenance; two independent CLEARs required.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue backpack
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2193919 B.
    SHA256 ad6e6816230105ad7f2435df6b22dc5608606cc318103446fdb3463704792019; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## binance (cap 2410496)

    #3179 run 42250922133, job 128010105166 measured binance 2,207,171 B: COIN-M algo routing
    and the trailing put-back. CI size plus 10 KiB, rounded up to the KiB.
    #3179 on master 160884d020d (merge bd354d2e09e), run 42319187479, job 128239693319 measured
    binance 2,224,977 B. CI size plus 10 KiB rounded up to the KiB; all Binance aliases share the cap.
    #3438 merged-head local build.sh --venue binance: web/node 2,270,372 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101567436: web/Node/replay 2,278,309 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 lookup 11456fb4a3c2, CI 43579592827/job 132401623226, artifact 14107991476: 2,278,530 B.
    Optimized web/Node/replay maximum + 10 KiB rounded up; retain every historical floor.
    #3290 CI43591113196/job132437636240, artifact14112821349; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,279,707 B; SHA256 2336f164dfa6ad6f617a50ae7e14937aeaf4bed3efab735764fb771009c0e6cd.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue binance
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2399175 B.
    SHA256 f79444b14168342f3462fded8fe412578394a2c973459e30d492caabe42078eb; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14425857970.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,399,452 B; SHA256 1b0d30cbaca03f7b322134826f216aabd1173dc04c021febbb14213a6caf0146.
    Parent cap 2,409,472 B left 10,020 B; coordinator: measured + 10 KiB, rounded up to KiB.

## bingx (cap 2291712)

    #3438 merged-head local build.sh --venue bingx: web/node 2,130,988 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101497823: web/Node/replay 2,137,074 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3499 at 22149d1131cb, run 43550434029 job 132311748258 artifact 14095922408:
    optimized web/Node 2,135,090 B + 10 KiB, rounded up; retains #3438's 2,142,208 B floor.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132.
    #3290 merge 78d46f0574ef: CI 43569184535, family artifact 14104151569, web/Node/replay 2,142,207 B.
    Verified current module maximum + 10 KiB rounded up; retain both parents' provenance/floors.
    #3290 lookup 11456fb4a3c2, CI 43579592827/job 132401623277, artifact 14107034718: 2,142,427 B.
    Optimized web/Node/replay maximum + 10 KiB rounded up; retain every historical floor.
    #3501 merge 12b1102ecc65 + c3eaaf96d355: optimized local web/Node 2,157,930 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes; measured + 10 KiB.
    Round up to KiB and retain both parent floors; SHA256 pinned in the budget regression.
    #3273 second merge 73b97124a92d + 829f80ec68cb: optimized web/Node 2,159,071 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes; build.sh --venue bingx.
    Measured + 10 KiB rounded up; retain both parent floors and all CI evidence.
    #3273 third merge 47a277eb4a6b + b86a48664ac8: optimized web/Node 2,164,521 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes; build.sh --venue bingx.
    Measured + 10 KiB rounded up; retain both parent floors and all CI provenance.
    Shared command codecs: optimized web/Node 2,168,354 B, SHA aeab98147da32f70.
    Rust1.99/bindgen0.2.129/Binaryen132, canonical family build with two -Oz passes.
    Maximum + 10 KiB rounded to KiB; retain every historical floor.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue bingx
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2270745 B.
    SHA256 ef586380c8b6bd8e20a3e2987a26a4bcd870a6ba5b88f8b2f800540686c9b6cd; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after M46 merge: CI44319661954, artifact 14434571947.
    Built source de42fedbb4021e94d1162e4420b8583d0d20906a; exact tree of PR head d931514bb9750d82e2f538ed454b0d24edd0db5f.
    Optimized web/Node 2,280,540 B; SHA256 43b6deab11cf21d7566a4f257fc13e849d294d41b98e1a3e30e461c5205021e9.
    Parent cap 2,281,472 B left 932 B; measured +10 KiB rounded up, retaining every historical floor.

## bitget (cap 2929664)

    #3157 at ea21e32e001, CI run 42399005414, job 128482879551: 2,447,105 B.
    Standing CI + 10 KiB rounded up to KiB; Bitget siblings share the same module cap.
    #3426 run 43187677592, job 131079474589, artifact 13930235036, CI source b3c4cf6212e6.
    Verified web/Node 2,487,523 B + 10 KiB, rounded up to KiB; both siblings share this cap.
    #3438 merged-head local build.sh --venue bitget: web/node 2,486,531 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3317 engine/host throughput profile: local optimized web/node 2,754,487 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue bitget.
    #3317 master merge 20d61cbdf174: run 43517857744, family job 132204972157.
    Optimized web 2,769,255 B + 10 KiB, rounded up to KiB; both aliases share the module.
    #3646 d10ba2f3c500, CI44135644635 jobs134225245837/134225246062: web/Node 2,782,976 B.
    SHA256 26a96f1c6e97109a715a8c86a562f22619192492b97c5e75799d2c82c7be0b90.
    Coordinator-approved measured + 10 KiB, rounded up to KiB; family and replay share these caps.
    M44 head7bd8f25, CI44224839389/job134535952644/artifact14393041086: web/Node 2,784,464 B.
    SHA256 49aade25741062f3c2b963dcff1c3012fa565d52f67d1176971a638dfab1fe9a.
    Coordinator-approved fresh + 10 KiB rounded to KiB; retain prior floors and strict boundaries.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue bitget
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2918561 B.
    SHA256 6ef022237a7baafe51b3e464a41bbedd96dc3e1f45fcb96cde38caadfab8a53d; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## bitgetusdc (cap 2929664)

    Rule 5 / #3640: this alias shares bitget's measured native-store module and rule-17 ceiling.

## bitrue (cap 2040832)

    #3297 run 42556682443 at e5ae4d9a8db measured 1,895,658 B; +10 KiB rounded up.
    Keep the larger PR-parent cap when merging master; both measurement histories remain pinned.
    #3301 at 8628807c88b: CI run 42609133754, artifacts 13671350218 / 13670477262
    measured 1,898,429 B; +10 KiB rounded up to KiB.
    #3299 merged 2ca7125e8ab: local optimized web/node 1,901,720 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue bitrue.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded up.
    #3438 merged-head local build.sh --venue bitrue: web/node 1,908,695 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue bitrue
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2030087 B.
    SHA256 f3b2090b13b49cd15916715fb11eb187d2de992b9412bb9231c32fdc3462e9d5; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## bitunix (cap 2071552)

    #3395 run 42561995598, merge c4b68c461e1f: CI web 1,916,290 B + 10 KiB, rounded up.
    Nullable history output: local optimized web/node 1,927,088 B.
    SAFE_CEX_WASM_OPT=required build.sh --venue bitunix; Rust 1.99.0, bindgen 0.2.129, Binaryen 132.
    Current measured size + 10 KiB, rounded up to KiB (rule 17).
    #3425 run 43176700451/job 131043125555, CI source cca7b8337ad3:
    web/Node 1,942,038 B; current measured maximum + 10 KiB, rounded up.
    Shared native-size policy must retain unknown/conflicting quantity refusals.
    #3397 run 43319466529/job 131536920580, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,942,779 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13989557960; SHA-256 ba9bb52dc22748bca25fcb5242b9cec3dc23470a6f0f56783e6ab4047a07599e.
    #3438 run 43204071123, artifact 13937985101, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 1,942,715 B; measured + 10 KiB rounded up; shared aliases equal.
    #3391 run 42561525825 at ec49cdd8159: 1,920,841 B + 10 KiB, rounded up; retain PR-parent cap.
    #3391 run 43204096369/job 131135453920, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,949,515 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13994321229; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 1,950,059 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 1,952,459 B.
    build.sh --venue bitunix; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14061430806.
    Optimized web/Node/replay 1,953,128 B; module SHA256 5c895ebe6691538575c669258efdb3a1eee051116489d39d0a11e92045cdb211.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,904 B reserve; shares bitunix family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093428727: web/Node/replay 1,954,918 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue bitunix
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2059916 B.
    SHA256 e7cb693567ce7dc6770d0d0dde0e770202580fb660d45849bf917078b7f69369; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after the M47 master merge: CI44389135230, artifact 14467079162.
    Built source 42e792c614d768737151090feb06c4da4558855a; tree identical to PR head d123c9b38c4559ab38b5df8142981c7fdcc008b5.
    Optimized web/Node 2,060,309 B; SHA256 259d7f7c42217927e3b78aa3d5dbe73a58ea575a8eeb4614a66223eec463a07a.
    Parent cap 2,070,528 B left 10,219 B; measured +10 KiB rounded up, retaining every historical floor.

## blofin (cap 2203648)

    Nullable history output: local optimized web/node 2,070,435 B.
    SAFE_CEX_WASM_OPT=required build.sh --venue blofin; Rust 1.99.0, bindgen 0.2.129, Binaryen 132.
    Current measured size + 10 KiB, rounded up to KiB (rule 17).
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue blofin
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2192734 B.
    SHA256 01cdb77227b07f8f0959ef5c1cf4bf4983e1227fa49184a44f3d4a5a78f36c49; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## bybit (cap 2696192)

    #3395 run 42561995598, merge c4b68c461e1f: CI web/node 2,316,042 B + 10 KiB, rounded up.
    #3372 merge keeps max(PR 2,295,808, master 2,326,528); prior run 42484598496 measured 2,285,327 B.
    #3372 restage at merge 41d4292d6f3: build.sh --venue bybit, pinned Binaryen132, web/node 2,323,991 B.
    Current measured size + 10 KiB, rounded up to KiB; both parent provenance blocks retained.
    #3372 head 5858609a705: CI run 43052995465, job 130635861554, artifact 13869852410.
    CI merge cc0145a0f0ba (base d956d25f8b48): optimized web/node/replay each 2,331,744 B.
    Current CI size + 10 KiB, rounded up to KiB; historical provenance and tests retained.
    #3397 run 42571903722 attempt 2, job 129025076016: 2,316,667 B + 10 KiB rounded up.
    #3397 merge fcee82e27df: local optimized web/node 2,329,775 B.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue bybit.
    Current measured bytes + 10 KiB, rounded up; retain both parent floors.
    Nullable history output: local optimized web/node 2,329,857 B.
    SAFE_CEX_WASM_OPT=required build.sh --venue bybit; Rust 1.99.0, bindgen 0.2.129, Binaryen 132.
    Current measured size + 10 KiB, rounded up to KiB (rule 17).
    #3425 run 43176700451/job 131043125392, CI source cca7b8337ad3:
    web/Node 2,330,713 B; current measured maximum + 10 KiB, rounded up.
    Nullable valuation plus inverse quote-capacity refusals remain in this family.
    #3391 run 42553793906 at 20f13e05df1: 2,320,705 B + 10 KiB, rounded up; retain PR-parent cap.
    #3391 run 43204096369/job 131135453903, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,338,200 B; current measurement + 10 KiB, rounded up.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,341,308 B.
    build.sh --venue bybit; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3342 merged head 2b623dc76a03: local optimized web/node 2,351,685 B; +10 KiB, rounded up.
    build.sh --venue bybit; Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132, twice -Oz.
    #3342 fix round 091d0b980aef: local merged-head optimized web/node 2,354,730 B; +10 KiB rounded up.
    Same build.sh/toolchain above; SHA256 170c1e44400fd4b682818cdd37b01d7a322d11d6c3b9677f53b638b3165a1167.
    #3342 fix e1e8114b948c: optimized web/Node 2,355,973 B + 10 KiB, rounded up.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132 twice -Oz; both parent histories retained.
    #3372 head 48cb0d34c168: CI run 43328678379/job 131568212209, artifact 13995125309.
    CI merge cff6adaa9fc1 (base 908bedbe6f1a): optimized web/Node/replay 2,338,561 B.
    Current CI size + 10 KiB, rounded up; historical provenance/tests retained.
    #3372 reduced head 5429d69bb2c3: run 43341438240/job 131611062815, artifact 14000097059.
    CI merge fc362e3e5ebd: web/Node/replay 2,338,212 B; the same cap retains 10,844 B.
    #3472 source f6a275af12092d378f8812f5260b4a3a07b7b0ee: fresh optimized web/node 2,332,186 B.
    build.sh --venue bybit; Rust1.99, bindgen0.2.129, Binaryen132 twice-Oz.
    SHA256 2f99b9639875bdb29dfde985745ca9f91b1e3903dcbd3b9052e2a788548d6db2.
    Generated from wasm-budget-venue.json: ceil((max(web,node) + 10 KiB) / KiB).
    #3397 run 43364338606/job 131685537135, artifact 14009728045:
    source ba06b221f45f has head fa06619c7d21's tree; web/Node/replay 2,332,649 B.
    SHA-256 70cd348f758b71303b71e47a7231223bd06078e79b1e56e095dcca7a7f8d2aa2.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; required -Oz build.
    Current measured bytes + 10 KiB, rounded up; retain all larger parent floors.
    #3424 merge 2822bf8cd2cf: local optimized web/Node 2,332,681 B.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue bybit, twice -Oz.
    wasm-budget.mjs --venue bybit regenerated the report; measured +10 KiB rounded up.
    #3317 throughput profile at 0c8e04fe5a: optimized local web/node 2,483,240 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue bybit.
    #3317 run 43060399359, job 130665084604, artifact 13874660310:
    CI merge 2d1f87d77872 web/node 2,481,896 B; current CI size + 10 KiB, rounded up.
    #3317 merge 688531f4bfcb + master 159102c8a9a7: optimized local web/Node 2,479,523 B.
    build.sh --venue bybit; Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz.
    Fresh minimum is 2,490,368 B; retain the recorded CI floor of 2,492,416 B.
    #3372 merged head 41026bb9ab40: run 43381322258, artifact 14016926715.
    CI source 15801feeeb97 has the same tree; all web/Node/replay copies measure 2,338,820 B.
    SHA-256 106ff1f90f5866c2d654e8534b2eceba9f0be73e9b525e3b729614f1ea54079c.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; required -Oz build.
    Current measured bytes + 10 KiB, rounded up: 11,260 B reserve; prior provenance retained.
    #3391 head e5b6f01259b9, run 43454205848/job 131985087682, artifact 14051924992.
    CI source 81ae648f2f29 has the same tree; all web/Node/replay copies 2,346,773 B.
    Module SHA256 207116edb828e944a3ef5bc12e9e23bdccd4d3cdcbba1795c9b30b1d43a9d21a.
    Current CI bytes + 10 KiB, rounded up: 10,475 B reserve; parent histories retained.
    #3342 run 43452683819/job 131979457461, artifact wasm-family-bybit: web/Node/replay 2,360,107 B.
    CI source 0d075971b309 has e0b3a4b9f1f9's tree; pinned tools above; +10 KiB rounded up.
    SHA256 99f3fea9eac4f64b632943b980f506558dacd2a9b769a3717d27ca29b50848cd.
    #3317 merged 371118f7c19c: run 43461440513, family 132020005385 / replay 132020005877.
    CI source 433d752a7d43 has the identical tree; optimized web/Node 2,539,197 B.
    SHA-256 a2d0a3997752168f38b5eea6f5b90bf4389c68494e48efb31645fca60aa319a0.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132 twice -Oz; current CI + 10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14060117398.
    Optimized web/Node/replay 2,369,936 B; module SHA256 5bee4b33c2214384e3070aed758134fed412e2536dca4c0becfa76f258711486.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,864 B reserve; shares bybit family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14071675570; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 2,547,120 B; SHA256 9d1980d78eeb9ee0fd6441997f1fcf864fa3d71e6ae5fd5041549094b9de48a4.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (10,832 B reserve).
    Preserve both parent floors and all provenance above.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101452734: web/Node/replay 2,552,589 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636321, artifact14112214193; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,553,690 B; SHA256 0174ad6c8a3475d0b410e1405d6a5e9dc6beddd8ef15baa8dc3c8b0bceae3160.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43622387718, artifact14125280270: optimized web/Node 2,557,426 B.
    SHA256 bd2760d7eaa57e7ef051fa344dc7ff5cb7b23b4791bbd0a971b550087b0b6c41.
    Measured + 10 KiB rounded up; source/tree provenance and boundaries in wasm-budget.test.mjs.
    #3640 native store (sections 26-35, managed-order ownership) at 7b723d8837: pinned optimized
    web/Node 2,685,476 B; SHA256 aa3992642073916293af0ea4b6112ca418e9d37f326919da97a8a1d9bcc0fc11.
    Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz; measured + 10 KiB rounded up (rule 17).

## coinbase (cap 2478080)

    #3395 run 42561995598, merge c4b68c461e1f: CI web/node 1,967,433 B + 10 KiB, rounded up.
    #3397 run 42571903722 attempt 2, job 129025075890: 1,968,376 B + 10 KiB rounded up.
    #3301 at 7a2f4816ce4: CI run 42555202714, job 128959723881 measured 2,091,319 B.
    CI size plus 10 KiB, rounded up to the KiB; Coinbase Spot shares this family cap.
    #3301 merge 42063dd9a97: CI run 42605138812, job 129119693578, artifact 13666589511
    measured web/node 2,094,041 B; +10 KiB rounded up to KiB, shared with Coinbase Spot.
    #3301 at 8628807c88b: CI run 42609133754, artifacts 13671350218 / 13670477262
    measured 2,094,163 B; +10 KiB rounded up to KiB, shared with Coinbase Spot.
    #3397 merge fcee82e27df: local optimized web/node 2,105,215 B.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue coinbase.
    Current measured bytes + 10 KiB, rounded up; retain both parent floors.
    #3438 merged-head local build.sh --venue coinbase: web/node 2,103,909 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,112,360 B.
    build.sh --venue coinbase; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059882137.
    Optimized web/Node/replay 2,112,897 B; module SHA256 c6f6a2330c47317d7e406ef7961eaef84dc6c715fe14dc9c9ba1d1d0de12e336.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,879 B reserve; shares coinbase family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14094520418: web/Node/replay 2,114,517 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3225 parent: CI 42367168155/job 128387823292 measured 2,022,882 B.
    Its 2,033,664 B floor is retained by the larger current master cap.
    #3226 at 70534e760247, CI merge 32c729814fe1: run 43581762045/job 132408167613.
    Optimized web/Node 2,314,538 B; SHA256
    5c2d9ff5f7489b48ad64307a289aad14b80f40224689fac3bdc9999150b59bc1.
    Rust1.99.0, bindgen0.2.129, Binaryen132; build.sh --venue coinbase, two -Oz passes.
    DRB trading/provider session recipes and conservative recovery/linkage are newly linked.
    Current CI bytes + 10 KiB rounded up; retain all parent floors, shared with Spot.
    #3226 composed head 3527907c2249, CI merge 0e5d24c60dde: run 43588966237/job 132429829237.
    Artifact 14111067968: optimized web/Node/replay 2,314,622 B; SHA256
    53f76f2a10d4b82a0d6a50013050d152cb618e9f7d5c29b69df64ae56c56e496.
    Same pinned toolchain/two -Oz profile; +10 KiB still rounds to this cap (10,882 B reserve).
    #3226 fix c548d1eb3319 + master b86a48664: composed head89f7496f69aca.
    CI43598275562/job132457674114, source1108664e5141: optimized web/Node2,344,277 B.
    SHA256864e305c0b2edc517397404b064cf2255d429d2041d02cd679264201f2ac2d05.
    Rust1.99.0, bindgen0.2.129, Binaryen132; same required two-Oz profile.
    Bounded per-read stream reconciliation and dispatch-time edit intent add code.
    Current CI bytes +10 KiB rounded up; 10,923 B reserve, all older floors retained.
    #3225 private drb: CI 42367168155, job 128387823292, source 42ef057e1 measured 2,022,882 B.
    Its 2,033,664 B measured-plus-10-KiB floor is retained by the larger cap retained here.
    #3225 refresh e7e52c5d8381: local optimized web/Node 2,217,653 B; source tree after master c3eaaf96d355.
    Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz via build.sh --venue coinbase; +10 KiB rounded up.
    SHA256 65435bcf57fdb27fde70499f21fd2b0737157b730ec9693792cf08f9437f6c32; preserve all parent floors.
    #3225 F1 e475fa4f85a6: optimized web/Node 2,220,861 B; Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz.
    build.sh --venue coinbase; SHA256 6f7ba5ddba55ca7f7018005601257e0dc093d995b8e1b572c34566c66ca3e619.
    Current measured bytes + 10 KiB rounded up; preserve all parent floors.
    #3225 merge ee6f72edcfdc with master829f80ec68cb: optimized web/Node 2,222,017 B.
    build.sh --venue coinbase; Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz; measured + 10 KiB rounded up.
    SHA256 4251aa2f7169b389159e3af3c6126df4c9f0e0572fc4597a13634ecccabc1a48; retain all parent floors.
    #3226 + merged #3225: head7b87c02999ae, CI43603165570/job132472467519.
    Artifact14117401283: optimized web/Node/replay2,346,763 B; SHA256
    4c1200b004b8fb86924bacdc68a0199e67a9710fa7664aae3f330124f1ac9c67.
    Rust1.99.0, bindgen0.2.129, Binaryen132, required two -Oz passes.
    Master causal-order versions now remain attached to per-read stream overlays.
    Current CI bytes +10 KiB rounded up; 10,485 B reserve, every parent floor retained.
    #3226 review fixes b4bedc2279 + master b991dbd548; clean merge f0660fb9387f.
    CI43610609451/job132495348457, artifact14120177731, sourceb29eaa51e93a;
    identical CI/merged tree40bfb8ec80e2c13f9ae0229229e5e2fa4de6aab6.
    Optimized web/Node/replay2,348,687 B; SHA256
    9793c41c170e9ee0ce010699f0ba2d0e63a03f18aabdef2cfe293aff22a65f5d.
    Rust1.99.0, bindgen0.2.129, Binaryen132, required two -Oz passes.
    Read-scoped close/version guards retain causal floors across bounded cache eviction.
    Current CI bytes +10 KiB rounded up; 10,609 B reserve, every prior floor retained.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue coinbase
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2466856 B.
    SHA256 7693e6784c74e9eb700c549b79b84c44db4f066502a48f41b27414063ce28ecf; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## cryptocom (cap 1946624)

    #3438 merged-head local build.sh --venue cryptocom: web/node 1,803,468 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 run 43204096369/job 131135453931, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,810,902 B; current measurement + 10 KiB, rounded up.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 1,813,558 B.
    build.sh --venue cryptocom; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3397 run 43319466529/job 131536920523, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,804,182 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990122410; SHA-256 fb12f0bb7360254bb91749840faf977e1d5977880f179fd2933dfcf79de15443.
    #3397 run 43364338606/job 131685537173, artifact 14010191105:
    source ba06b221f45f has head fa06619c7d21's tree; web/Node/replay 1,804,494 B.
    SHA-256 7f1d8ee00cedbffb70fce530ff87ee0fd4ad2238bc36790e4098ebbdd9bf88f8.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; required -Oz build.
    Current measured bytes + 10 KiB, rounded up; retain all larger parent floors.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093603492: web/Node/replay 1,815,949 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue cryptocom
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 1935411 B.
    SHA256 e1246b54134ca1c1a5beb9469744a0a93fe0fdb66a4eb3ad218c463594e5ed0f; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## grvt (cap 2171904)

    #3129, CI run 42145552491: GRVT measured 1,806,590 B + 10 KiB, rounded up.
    #3227 hosted signing: CI run 42352873546, job 128345833529 measured 1,944,314 B.
    CI size plus 10 KiB, rounded up to the KiB.
    #3397 run 43319466529/job 131536920517, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,990,869 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13989269627; SHA-256 617f513988a40ee3f14be04338f455aee23972814425c6cadf00f87f30002f4b.
    #3438 merged-head local build.sh --venue grvt: web/node 1,988,047 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3438 run 43204071123, artifact 13936313617, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 1,990,569 B; measured + 10 KiB rounded up; shared aliases equal.
    #3317 run 43321890002/job 131545235862, artifact 13990169480; CI source e969a3bf1c92.
    Web/Node 1,991,790 B; current measured maximum + 10 KiB, rounded up to KiB.
    #3391 run 43204096369/job 131135453957, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,997,577 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13993179391; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 1,998,120 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,000,353 B.
    build.sh --venue grvt; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14061770193.
    Optimized web/Node/replay 2,000,978 B; module SHA256 532ef5dc288bab54bd2b8a764d23d0e10040ed7e782ecda1ba5900f099d7fdab.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,182 B reserve; shares grvt family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14071196267; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 2,002,550 B; SHA256 678fde6acd0301529c273e8e582affa5432b34dae8dd9ce40fce992bcc99ce90.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (10,634 B reserve).
    Preserve both parent floors and all provenance above.
    #3513 CI43629571410: 2_004_367 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    GRVT scalar admission source 53f1649d9f2e09d8777127ea28eb53b4d13e75b3.
    build.sh --venue grvt, Rust1.99.0/bindgen0.2.129/Binaryen132 twice -Oz.
    Optimized web/Node 2,043,354 B; SHA256 19b58267327bb19c7b508b01625e5b50423edd96e37efb96f8c30e3802f2c02b.
    Current measured size +10 KiB rounded up, preserving every historical floor.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue grvt
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2160946 B.
    SHA256 a2590f52a24aed1b433b5375c632ff011b98c3f61a648923ceb25a79684ec294; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## hyperliquid (cap 2440192)

    #3120 run 42241033166, job 127971867963: Hyperliquid 2,167,039 B at c5208b32b0f.
    CI size plus 10 KiB rounded up to the KiB; Hyperliquid Spot shares the cap.
    #3120 on master 160884d020d (merge be90b5c6891), run 42319184274, job 128239709172 measured
    Hyperliquid 2,184,857 B. CI size plus 10 KiB rounded up to the KiB; Hyperliquid Spot shares the cap.
    #3344 run 42479985723 at 51005ee6d89 measured 2,210,524 B; floor 2,221,056 B.
    #3306 run 42481130823 at merge 680966203b3 measured 2,220,716 B; floor 2,231,296 B.
    Keep the larger parent cap for both Hyperliquid aliases.
    #3344 restage 2cc05051503: optimized web/node 2,225,418 B + 10 KiB, rounded up.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue hyperliquid.
    Master 05241cd0f4 changes no Hyperliquid build inputs; keep both parent provenance blocks.
    Current CI run 42565604601, merge ec8633c44e98: web/node 2,225,586 B + 10 KiB, rounded up.
    #3302 run 42720697962, job 129514220728: CI 2,236,465 B; local merge 06aa3a745fcc web/node 2,238,386 B.
    build.sh --venue hyperliquid; Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132 twice -Oz.
    Larger current measurement + 10 KiB, rounded up; retain both parent floors.
    #3438 run 42745609629, family job 129597324393: web 2,236,724 B.
    Current CI measurement + 10 KiB, rounded up; shared with Hyperliquid Spot (rule 17).
    #3438 merged-head local build.sh --venue hyperliquid: web/node 2,238,027 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3429 merged head 1bb3f1352988: local optimized web/node 2,238,274 B; +10 KiB rounded up.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue hyperliquid.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; both aliases share the compiled family.
    #3438 merge cf112c51b87c + 3f94ec11a27f: optimized web/node 2,238,644 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3433 run 42742356027 at CI merge 972f1282ea16: web/node 2,236,421 B.
    Current measured size + 10 KiB, rounded up to KiB; both aliases share the family.
    #3433 branch 1547c3b2e287: optimized local web/node 2,237,725 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue hyperliquid.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB, rounded up.
    #3433 merge b57d4ab06df2 + master 4d399f716231: optimized local web/node 2,238,332 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue hyperliquid.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded up to KiB.
    #3317 at 5d04ddb28ab: run 42703052461, family job 129453575087, node artifact 13712976849.
    CI web/node 2,237,802 B; max + 10 KiB rounded up. CI merge 46c64a76e282 has the identical source tree.
    #3290 merge 86ea9140052b: CI run 43561789464, job 132347235888, artifact 14100742691: web/Node 2,266,210 B.
    Current optimized module size + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636304, artifact14112936192; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,267,769 B; SHA256 b13c7edfa378a4fd12266d66a4085d34aeb4e3cf43b1e2a25032c0137ed941e9.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_268_301 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    #3579 CI43782227341/jobs133022239190+133022239183, head b323ddf25c4a (checkout b5dc3b07feaf): web/Node 2,305,365 B.
    CI SHA256 fe93956d5b10bf917f6281f5dbee10b8f366c72a539dd4f29a984e0b251ab921; local 2,306,669 B, SHA256 6df619c9c1fb891e336cd42715164081e63a4d689f7f723e6d467a8d9e552075.
    Rust1.99/bindgen0.2.129/Binaryen132 twice -Oz; max(current CI, local) + 10 KiB rounded up, retaining historical floors.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue hyperliquid
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2428631 B.
    SHA256 aff893505edf698ccd1997148fa611524361b7437a58fd2810ff116d5bbdacdd; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after M46 merge: CI44319661954, artifact 14435086069.
    Built source de42fedbb4021e94d1162e4420b8583d0d20906a; exact tree of PR head d931514bb9750d82e2f538ed454b0d24edd0db5f.
    Optimized web/Node 2,428,978 B; SHA256 f242e0ade5f65c8cf9fd93bd0f211b02668d1f69f381221b1452a1d6fabf53ff.
    Parent cap 2,439,168 B left 10,190 B; measured +10 KiB rounded up, retaining every historical floor.
    #3669 run 44325589048, artifact 14437511989: optimized family 2,309,206 B.
    Coordinator-approved +10 KiB rounded up; preserve this and any larger parent floor.

## hyperliquidspot (cap 2440192)

    #3438 merged-head local build.sh --venue hyperliquid: web/node 2,238,027 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3438 merge cf112c51b87c + 3f94ec11a27f: optimized web/node 2,238,644 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3290 merge 86ea9140052b: CI run 43561789464, job 132347235976, web/Node 2,266,210 B.
    Current optimized module size + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636304, artifact14112936192; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,267,769 B; SHA256 b13c7edfa378a4fd12266d66a4085d34aeb4e3cf43b1e2a25032c0137ed941e9.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 shares the verified 2,268,301 B Hyperliquid module and its measured reserve floor.
    #3579 shares the current CI/local measurements and hashes immediately above.
    Both aliases retain the larger optimized measurement + 10 KiB rounded up.
    Rule 5 / #3640: this alias shares hyperliquid's measured native-store module and rule-17 ceiling.
    #3640 vetoable rule 17 after M46 merge: CI44319661954, artifact 14435086069.
    Built source de42fedbb4021e94d1162e4420b8583d0d20906a; exact tree of PR head d931514bb9750d82e2f538ed454b0d24edd0db5f.
    Optimized web/Node 2,428,978 B; SHA256 f242e0ade5f65c8cf9fd93bd0f211b02668d1f69f381221b1452a1d6fabf53ff.
    Parent cap 2,439,168 B left 10,190 B; measured +10 KiB rounded up, retaining every historical floor.
    #3669 shares the measured family and approved reserve immediately above.

## kraken (cap 2423808)

    #2351 run 42402512142, jobs 128493440380/128493440356: node/web 2,136,136 B.
    CI size plus 10 KiB rounded up to KiB; Kraken and Kraken Spot share the cap.
    #3304 restage run 42558782819 at CI merge a068e6cb0876a3699d46fa843b9310887bd055f4:
    family job 128970669128, replay jobs 128970669384/128970669374: node/web 2,228,472 B.
    Current CI size plus 10 KiB, rounded up to KiB; both aliases share the compiled family.
    #3304 refusal ordering at 0b7e6ccf60f3ac4c202ffb595a2b6185b1f5fb1e: web/node 2,234,008 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue kraken;
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132. Measured + 10 KiB rounded up to KiB.
    #3438 merged-head local build.sh --venue kraken: web/node 2,247,702 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3425 run 43176700451/job 131043125504, CI source cca7b8337ad3:
    web/Node 2,260,418 B; current measured maximum + 10 KiB, rounded up.
    Keep unavailable mark valuation and distinct PF/inverse quantity rules.
    #3391 run 43204096369/job 131135453763, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,267,706 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13992739463; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 2,268,250 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,270,539 B.
    build.sh --venue kraken; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3397 run 43319466529/job 131536920531, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,261,215 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990910307; SHA-256 5be5d66839f94eb26cb61fcb370e7eb08c7f1e1b03bcb779016c0043b2b59279.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059659521.
    Optimized web/Node/replay 2,272,619 B; module SHA256 2145a93ee6b3a3051988d7b20b949ca5d9b33b561a1221f051933febc95ad1a5.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,901 B reserve; shares kraken family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093868148: web/Node/replay 2,274,234 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101856260: web/Node/replay 2,275,348 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636292, artifact14112762396; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,276,461 B; SHA256 1b7414e8645ad6a26eb3f35af0bb79308f5ba29b391615303e7ec624bd8e45b8.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3530 CI43669178292/job132677533254 at 7c31d4ae7f57 (PR f04bd59c3bf2): web/Node 2,289,128 B.
    Rust1.99/bindgen0.2.129/Binaryen132 required -Oz; current maximum +10 KiB rounded up.
    Retain every historical floor; both family aliases retain 10,776 B reserve.
    #3643 CI44132069302/job134212792364, composition9fd6c31b5299 (PR36a0f89e + mastercd405204).
    Optimized web/Node 2,292,953 B; SHA256 ef43266ef637108ab003a62b16674079df413c8db0a6fe1c10edaa277281ef53.
    Coordinator approved 2026-11-18: measured +10 KiB rounded up; retain historical and shared-alias floors.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue kraken
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2412386 B.
    SHA256 73e7014a9a87236911d331855a7d009b13f52e295b6cde8a655da61556f3d2ea; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14427176717.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,412,637 B; SHA256 f30e01e9c371b3d226937806f76f3edb0e6dc5c9e3cc42ff500fd08fa0e1b804.
    Parent cap 2,422,784 B left 10,147 B; coordinator: measured + 10 KiB, rounded up to KiB.

## krakenspot (cap 2423808)

    #3438 merged-head local build.sh --venue kraken: web/node 2,247,702 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 run 43328298773, artifact 13992739463; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 2,268,250 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,270,539 B.
    build.sh --venue kraken; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059659521.
    Optimized web/Node/replay 2,272,619 B; module SHA256 2145a93ee6b3a3051988d7b20b949ca5d9b33b561a1221f051933febc95ad1a5.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,901 B reserve; shares kraken family.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101856260: web/Node/replay 2,275,348 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636292, artifact14112762396; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,276,461 B; SHA256 1b7414e8645ad6a26eb3f35af0bb79308f5ba29b391615303e7ec624bd8e45b8.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3530 same measured Kraken family: CI43669178292/job132677533254, web/Node 2,289,128 B.
    Current maximum +10 KiB rounded up; preserve historical floors and the shared-family cap.
    #3643 shares Kraken's measured artifact/provenance above; retain the same reserve and parent floors.
    Rule 5 / #3640: this alias shares kraken's measured native-store module and rule-17 ceiling.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14427176717.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,412,637 B; SHA256 f30e01e9c371b3d226937806f76f3edb0e6dc5c9e3cc42ff500fd08fa0e1b804.
    Parent cap 2,422,784 B left 10,147 B; coordinator: measured + 10 KiB, rounded up to KiB.

## kucoin (cap 1997824)

    #3438 merged-head local build.sh --venue kucoin: web/node 1,866,880 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue kucoin
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 1986956 B.
    SHA256 858ee1d21f1e443f4813e21b37db68130e799698537722b4cbd18f0402b266f5; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## kucoinspot (cap 2680832)

    #3397 run 43319466529/job 131536920530, source b9f5256efe4c (tree = merge 1663c1a885):
    web size refusal: 2,464,041 B; separate Node capsule has the same size.
    Node artifact 13990151877; SHA-256 738c1759de0129c349b8800cb1c77a52c27af034f578bb6dffa12e9366048674.
    Current measured bytes + 10 KiB, rounded up; retain parent floors.
    #3438 merged-head local build.sh --venue kucoinspot: web/node 2,461,646 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3438 run 43204071123, artifact 13936822120, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 2,462,504 B; measured + 10 KiB rounded up; shared aliases equal.
    #3317 run 43321890002/job 131545235949, artifact 13991900630; CI source e969a3bf1c92.
    Web/Node 2,463,737 B; current measured maximum + 10 KiB, rounded up to KiB.
    #3391 run 43204096369/job 131135454013, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,471,018 B; current measurement + 10 KiB, rounded up.
    #3372 head 5f32a22a8c6c: CI run 43303561061/job 131481481601, artifact 13983990723.
    CI merge c75a34b4bd34 (base dda0e1868f38): optimized web/Node 2,463,988 B.
    Current measured size + 10 KiB, rounded up; historical provenance/tests retained.
    That pre-reduction 2,475,008-byte cap is superseded: passive Plan element reports
    now link only for their Bybit adopter, removing 1,484 B from KuCoin Spot.
    Head 5429d69bb2c3: run 43341438240/job 131611062986, artifact 13999827413.
    CI merge fc362e3e5ebd (base 80a802868f09): web/Node/replay each 2,462,504 B.
    Current measured size + 10 KiB, rounded up: 10,456 B reserve, matching master.
    Master integration retains its larger 2,475,008 B parent floor; reduction history above remains historical.
    #3391 head a545cbe2fca0, CI run 43439489621, artifact 14044993539.
    Source 4f137fb49815 has the reviewed head tree; optimized web/Node/replay 2,472,600 B.
    Module SHA256 9e08084887ba174d928963d343c88859471fadb398544530632cfb95994810a6.
    Current measured size + 10 KiB, rounded up; historical floors and overflow controls retained.
    #3391 merged source df6f095bd740, incorporating master 353a3ab925b0: local web/Node 2,473,416 B.
    build.sh --venue kucoinspot; Rust1.99, bindgen0.2.129, Binaryen132, required two -Oz passes.
    Both module SHA256 ce57c8df54582f153ec305930df9fa87fcf763ee80bc9552a27059926cebd28f.
    Fresh measured size + 10 KiB, rounded up: 10,808 B reserve; all historical floors retained.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14061155780.
    Optimized web/Node/replay 2,475,797 B; module SHA256 d8d26d9cfb2ec34af49483b3670a419d02bcfe75c33b9d21bdeb213c0dafbc56.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,475 B reserve; shares kucoinspot family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14071220644; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 2,477,083 B; SHA256 498d7beb845e5568abfd9c028c93a0b657b3d3bff21e161c45e7f8c6ac649d8c.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (11,237 B reserve).
    Preserve both parent floors and all provenance above.
    #3513 CI43629571410: 2_478_273 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue kucoinspot
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2669219 B.
    SHA256 8d4260591c80f6697cc783fdb58a6327273da3d59d4364207ebe3f0168307bc4; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after the M47 master merge: CI44389135230, artifact 14468325467.
    Built source 42e792c614d768737151090feb06c4da4558855a; tree identical to PR head d123c9b38c4559ab38b5df8142981c7fdcc008b5.
    Optimized web/Node 2,669,596 B; SHA256 b34c4c82215750a4fc7031143cac366ed5d7cfc82399ddc96ab13deab4f520eb.
    Parent cap 2,679,808 B left 10,212 B; measured +10 KiB rounded up, retaining every historical floor.

## lighter (cap 2383872)

    #3438 merged-head local build.sh --venue lighter: web/node 2,133,346 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3425 run 43176700451/job 131043125518, CI source cca7b8337ad3:
    web/Node 2,146,773 B; current measured maximum + 10 KiB, rounded up.
    Shared engine valuation/native-size policy; no signing or admission expansion.
    #3397 run 43319466529/job 131536920467, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,147,689 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990221484; SHA-256 9a67744fac8df42080c232cc974f1c9bd15c16209c660ce4354992941100f919.
    #3438 run 43204071123, artifact 13936986915, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 2,147,387 B; measured + 10 KiB rounded up; shared aliases equal.
    #3391 run 43204096369/job 131135454148, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,154,475 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13994720808; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 2,155,019 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,158,209 B.
    build.sh --venue lighter; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3397 run 43364338606/job 131685537252, artifact 14010330544:
    source ba06b221f45f has head fa06619c7d21's tree; web/Node/replay 2,148,847 B.
    SHA-256 121b8a073e360e125207a6f776d9d6b682ae45a67c6f4df400474d8a27feec2e.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; required -Oz build.
    Current measured bytes + 10 KiB, rounded up; retain all larger parent floors.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14060640962.
    Optimized web/Node/replay 2,158,718 B; module SHA256 42f81f3ba0400a925bb311e98021045bf99ac78949badaba9017cdaf06e04376.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,138 B reserve; shares lighter family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14094201484: web/Node/replay 2,160,313 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101492956: web/Node/replay 2,166,230 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    Protective-reference preflight at d28424d3b6bf: local optimized web/Node 2,178,471 B.
    build.sh --venue lighter; Rust 1.99.0, bindgen 0.2.129, Binaryen 132 (two -Oz passes).
    Measured + 10 KiB rounded up; retain the 2,170,880 B parent floor and alias equality.
    #3501 CI run 43559467764/job 132340062664, artifact 14100190688 (bd10840552fe).
    Optimized web/Node/replay 2,179,692 B; Rust1.99, bindgen0.2.129, Binaryen132, two -Oz.
    Measured + 10 KiB rounded up; retain all parent floors and shared-family equality.
    #3501 merge 12b1102ecc65 + c3eaaf96d355: optimized local web/Node 2,178,874 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two -Oz; +10 KiB rounds to 2,189,312 B.
    Preserve the larger 2,190,336 B parent/CI floor, including both shared aliases.
    #3273 second merge: master 829f80ec68cb, run 43588166333, artifact 14111990891.
    Optimized web/Node/replay 2,181,366 B; pinned tools, two required -Oz passes.
    Measured + 10 KiB rounded up; retain both parent floors and all prior provenance.
    #3290 merge bbc40c3cd8ad, CI 43582722154/job 132414117890, artifact 14109099497: 2,185,562 B.
    Optimized web/Node/replay maximum + 10 KiB rounded up; retain both aliases and parent floors.
    #3290 CI43591113196/job132437636318, artifact14112777448; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,186,833 B; SHA256 325adefbb1e7b16e138d05c4d6aef82064041c526ee68156757eb5eafdc722f3.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_187_365 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    #3576 CI43806604286/job133099107519: 2,227,410 B with device join proof.
    Fresh size +10 KiB rounded up; retain floors and shared-alias equality.
    #3579 merged source873c3c199: build.sh --venue lighter; Rust1.99/bindgen0.2.129/Binaryen132 twice-Oz.
    Fresh web/Node 2,228,730 B; SHA256 abd2e36ac525defc7673fc51d3ca7170d7d3f784589016c821c95de511b6f8f9.
    Same module at master711dc03e942; measured +10 KiB rounded up, retaining both parent floors.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue lighter
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2342879 B.
    SHA256 6a182aacc16009af4c4bee6864a8bbd600a3b1c78abca6096f90973bc6ab8cd3; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14426338781.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,343,161 B; SHA256 62df49b7977246384829fa61c649af35886b647bd6b15dad6bfa4bd17500f63b.
    Parent cap 2,353,152 B left 9,991 B; coordinator: measured + 10 KiB, rounded up to KiB.
    #3713 AGT-45 placement proof + native limit modify: CI 44530015990, artifact 14532469032.
    Built source 7ec330bd9148 (PR merge of head d50751f63f); optimized web/Node 2,372,656 B.
    SHA256 d0b89d806bdeebf0a8530bc734e52c89e17b8ae0f439cbbbd126e5ef1537ed95; growth +29,495 B over 2,343,161 B.
    Rule 17: measured + 10 KiB, rounded up to KiB = 2,383,872 B; shared by lighter-robinhood.

## lighter-robinhood (cap 2383872)

    #3438 merged-head local build.sh --venue lighter: web/node 2,133,346 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3438 run 43204071123, artifact 13936986915, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 2,147,387 B; measured + 10 KiB rounded up; shared aliases equal.
    #3391 run 43328298773, artifact 13994720808; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 2,155,019 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,158,209 B.
    build.sh --venue lighter; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    Shared Lighter family: #3397 run 43364338606, artifact 14010330544 above.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14060640962.
    Optimized web/Node/replay 2,158,718 B; module SHA256 42f81f3ba0400a925bb311e98021045bf99ac78949badaba9017cdaf06e04376.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,138 B reserve; shares lighter family.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101492956: web/Node/replay 2,166,230 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    Protective-reference preflight at d28424d3b6bf: local optimized web/Node 2,178,471 B.
    build.sh --venue lighter; Rust 1.99.0, bindgen 0.2.129, Binaryen 132 (two -Oz passes).
    Measured + 10 KiB rounded up; retain the 2,170,880 B parent floor and alias equality.
    #3501 CI run 43559467764/job 132340062664, artifact 14100190688 (bd10840552fe).
    Optimized web/Node/replay 2,179,692 B; Rust1.99, bindgen0.2.129, Binaryen132, two -Oz.
    Measured + 10 KiB rounded up; retain all parent floors and shared-family equality.
    #3501 merge 12b1102ecc65 + c3eaaf96d355: optimized local web/Node 2,178,874 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two -Oz; +10 KiB rounds to 2,189,312 B.
    Preserve the larger 2,190,336 B parent/CI floor, including both shared aliases.
    #3273 second merge: master 829f80ec68cb, run 43588166333, artifact 14111990891.
    Optimized web/Node/replay 2,181,366 B; pinned tools, two required -Oz passes.
    Measured + 10 KiB rounded up; retain both parent floors and all prior provenance.
    Same Lighter artifact 14109099497 and measured maximum; keep the shared alias cap equal.
    #3290 CI43591113196/job132437636318, artifact14112777448; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,186,833 B; SHA256 325adefbb1e7b16e138d05c4d6aef82064041c526ee68156757eb5eafdc722f3.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 shares the verified 2,187,365 B Lighter module and its measured reserve floor.
    #3576: same measured Lighter family and 10 KiB reserve; no metadata activation.
    #3579 shares the freshly measured 2,228,730 B Lighter module and 10 KiB reserve.
    Rule 5 / #3640: this alias shares lighter's measured native-store module and rule-17 ceiling.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14426338781.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,343,161 B; SHA256 62df49b7977246384829fa61c649af35886b647bd6b15dad6bfa4bd17500f63b.
    Parent cap 2,353,152 B left 9,991 B; coordinator: measured + 10 KiB, rounded up to KiB.
    #3713 AGT-45 placement proof + native limit modify: CI 44530015990, artifact 14532469032.
    Built source 7ec330bd9148 (PR merge of head d50751f63f); optimized web/Node 2,372,656 B.
    SHA256 d0b89d806bdeebf0a8530bc734e52c89e17b8ae0f439cbbbd126e5ef1537ed95; growth +29,495 B over 2,343,161 B.
    Rule 17: measured + 10 KiB, rounded up to KiB = 2,383,872 B; shared by lighter-robinhood.

## mexc (cap 2084864)

    #3169, CI run 42228563954: MEXC measured 1,848,283 B + 10 KiB, rounded up.
    #3397 run 42571903722 attempt 2, job 129025075967: 1,888,209 B + 10 KiB rounded up.
    #3299 run 42437005422 at 94211a4edff: 1,893,996 B + 10 KiB, rounded up; larger parent cap retained.
    #3299 restage run 42558057739 at 5dec79811311, jobs 128968431838/128968431872:
    MEXC measured 1,914,033 B; current CI size + 10 KiB, rounded up to KiB (rule 17).
    #3299 merged 2ca7125e8ab: local optimized web/node 1,920,015 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue mexc.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded up.
    #3438 merged-head local build.sh --venue mexc: web/node 1,927,089 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3433 head 99eed37c13cc: fresh optimized web/node 1,927,409 B + 10 KiB, rounded up to KiB.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue mexc.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132 (two -Oz passes).
    #3397 merge fcee82e27df: local optimized web/node 1,927,721 B.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; build.sh --venue mexc.
    Current measured bytes + 10 KiB, rounded up, already fits the parent cap.
    #3438 merge 6ec2b44e3f95 + d956d25f8b48: optimized web/node 1,927,721 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3425 run 43176700451/job 131043125322, CI source cca7b8337ad3:
    web/Node 1,946,379 B; current measured maximum + 10 KiB, rounded up.
    Shared native sizing with current master broker behavior retained.
    #3397 run 43319466529/job 131536920527, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,947,286 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13988974079; SHA-256 77119ba064a842b5db5ef5dba4f819ea6affef465a8913949e4767e2dbf7e401.
    #3438 run 43204071123, artifact 13937850519, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 1,947,010 B; measured + 10 KiB rounded up; shared aliases equal.
    #3391 run 43204096369/job 131135454171, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,953,995 B; current measurement + 10 KiB, rounded up.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 1,956,731 B.
    build.sh --venue mexc; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059549866.
    Optimized web/Node/replay 1,957,413 B; module SHA256 81eb721cb195ebcb55161f365e41701cc269cea2e5270320bc424f8c7c667ca3.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,715 B reserve; shares mexc family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093863330: web/Node/replay 1,959,030 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3266 merge 2d0fdf629b84: local optimized web/Node 1,960,367 B, build.sh --venue mexc.
    Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz; measured + 10 KiB rounded up.
    Module SHA256 e8939820ec914ac233aafc4ef82692d2fda4478800a10f85a7597073810af27f; retain parent floors.
    Rule 5 / #3638: coordinator approved measured + 10 KiB rounded up; historical floors retained.
    Exact 06c5b32372b7; Rust SDK run 44220118208, artifact 14390662738; web/Node/replay 1,962,854 B.
    SHA256 8631ad5e6b56b169ab428fb5a897cbc35a57b0d3a3efa91027b0354cabd9ce52; 10,394 B reserve.
    Rule 17 / #3638: c2455ca0e799, run 44255752536, artifact 14406113023; optimized web/Node/replay 1,963,086 B.
    SHA256 b13413acd4d81fae3b088fb69ad69776d0ae0c513d657f49565f4399e2e67b0f; fresh measured + 10 KiB rounded up.
    Retain the approved 1,973,248 B floor and all historical provenance; new reserve 11,186 B.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue mexc
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2071600 B.
    SHA256 c15059b683588685e1ecabc96097db1178d9c094ea54175a7659b8c5d1527965; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after M46 merge: CI44319661954, artifact 14433734049.
    Built source de42fedbb4021e94d1162e4420b8583d0d20906a; exact tree of PR head d931514bb9750d82e2f538ed454b0d24edd0db5f.
    Optimized web/Node 2,074,423 B; SHA256 0c71123e5adb6b43bc1b70488dd43674e758935f6ab404826f5aa22419ba5bcf.
    Parent cap 2,082,816 B left 8,393 B; measured +10 KiB rounded up, retaining every historical floor.

## okx (cap 2192384)

    Nullable history output: local optimized web/node 2,052,533 B.
    SAFE_CEX_WASM_OPT=required build.sh --venue okx; Rust 1.99.0, bindgen 0.2.129, Binaryen 132.
    Current measured size + 10 KiB, rounded up to KiB (rule 17).
    #3513 CI43629571410: 2_058_368 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    #3647 coordinator-approved 2026-11-18: 80274d2 web/Node 2,066,659 B; b309848 trims to 2,063,838 B.
    Pinned Rust1.99/bindgen0.2.129/Binaryen132 twice-Oz; max(measured + 10 KiB, historical floor), rounded to KiB.
    Retain both measurement certificates in wasm-budget.test.mjs; remeasure future inputs before changing this cap.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue okx
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2179779 B.
    SHA256 e1f3bd28dee0fa45690fc91885e827f3358855b2e15edc43011e4a3a9a2081a9; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after M46 merge: CI44319661954, artifact 14435011270.
    Built source de42fedbb4021e94d1162e4420b8583d0d20906a; exact tree of PR head d931514bb9750d82e2f538ed454b0d24edd0db5f.
    Optimized web/Node 2,180,126 B; SHA256 c32226e5e573aebd0beca89567131ce7ce719369a730f7cfa0e5c763525a34fa.
    Parent cap 2,190,336 B left 10,210 B; measured +10 KiB rounded up, retaining every historical floor.
    #3640 vetoable rule 17 after the M47 master merge: CI44389135230, artifact 14467433385.
    Built source 42e792c614d768737151090feb06c4da4558855a; tree identical to PR head d123c9b38c4559ab38b5df8142981c7fdcc008b5.
    Optimized web/Node 2,181,378 B; SHA256 5754641f60a4094992f8fc052990303ebbfc4188421a7938655fe5ff3e4a504a.
    Parent cap 2,191,360 B left 9,982 B; measured +10 KiB rounded up, retaining every historical floor.

## orderly (cap 1914880)

    #3438 merged-head local build.sh --venue orderly: web/node 1,769,717 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 run 43204096369/job 131135454025, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,777,164 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13993673114; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 1,777,708 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 1,779,876 B.
    build.sh --venue orderly; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3397 run 43192535364/job 131096463465: prior web/Node 1,768,995 B (minimum 1,779,712 B).
    #3397 run 43319466529/job 131536920541, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,770,708 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990735425; SHA-256 eb72c086fa0ac4d0fd52405501d4344ba4fe31f48bd04db51ea79928ecf05628.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14061375404.
    Optimized web/Node/replay 1,780,766 B; module SHA256 a670e67122af53e4e4cc765eaaf2ea14f9345379c42bd1f837c51303b92c2415.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,234 B reserve; shares orderly family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14094391124: web/Node/replay 1,782,494 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3513 CI43629571410: 1_784_084 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue orderly
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 1903948 B.
    SHA256 88bef4319c6e2c2ae3379a5bfe72cc5da91f4ed567fcb3c82b883e3e5220bdb8; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## paradex (cap 2442240)

    #3191, CI run 42249705679: Paradex measured 2,249,779 B + 10 KiB, rounded up.
    #3397 run 43319466529/job 131536920493, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,297,964 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990157207; SHA-256 9722d37456ac324db76c00f50ae051735928f51d3f10a19e7e6762596ca9aaf0.
    #3438 merged-head local build.sh --venue paradex: web/node 2,301,551 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14060841092.
    Optimized web/Node/replay 2,308,139 B; module SHA256 a8ecfaa5b358c757518ba94c760da9ca3a6d01389f36cd63ff844f539067a063.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,221 B reserve; shares paradex family.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14094286290: web/Node/replay 2,309,926 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3273 second merge: master 829f80ec68cb, run 43588166333, artifact 14112065076.
    Optimized web/Node/replay 2,311,211 B; pinned tools, two required -Oz passes.
    Measured + 10 KiB rounded up; retain both parent floors and all prior provenance.
    #3290 CI43591113196/job132437636274, artifact14112204213; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,311,211 B; SHA256 5b06471f86a183e59e0f01177a20baad87ae96849c177b00ad7e07253f9ccfef.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue paradex
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2431053 B.
    SHA256 efcd0c03fed2fde15ab17a82b7c7fc98423561624a6183600a51a77986d03644; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## phemex (cap 2253824)

    #3245 at 46378cfab09, CI run 42367120442: 2,079,779 B + 10 KiB, rounded up to KiB.
    #3249 CI: web Phemex measured 2,079,916 B; CI size plus 10 KiB, rounded up to KiB.
    #3395 run 42561995598, merge c4b68c461e1f: CI web/node 2,104,206 B + 10 KiB, rounded up.
    #3438 merged-head local build.sh --venue phemex: web/node 2,118,601 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3429 run 42729630872 at a2be15368b4: CI web/node 2,125,299 B.
    Shared-helper fix: local web/node 2,127,824 B; Rust 1.99.0, bindgen 0.2.129, Binaryen 132.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue phemex; measured + 10 KiB, rounded up.
    #3438 merge cf112c51b87c + 3f94ec11a27f: optimized web/node 2,128,251 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3391 run 43204096369/job 131135454267, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,132,324 B; current measurement + 10 KiB, rounded up.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,135,165 B.
    build.sh --venue phemex; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3317 merge e25dc312bd2c, run 43545517625, artifact 14093848345: web/Node/replay 2,137,374 B.
    Measured + 10 KiB, rounded up to KiB; retain parent floors and shared-family aliases.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101582159: web/Node/replay 2,144,151 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3290 CI43591113196/job132437636344, artifact14112821350; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,144,862 B; SHA256 f8edfa4fc31b825f067684c1580a6ce69d152cb6d8461f18ca8fc11d78158155.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3513 CI43629571410: 2_145_381 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue phemex
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2242920 B.
    SHA256 ae359d4830fe1038d31920bc81946424bc4c1c2bd62644661ce4ff8eefae6362; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## polymarket (cap 1797120)

    #3397 run 43319466529/job 131536920519, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 1,652,282 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13990097423; SHA-256 fd43cf0b2b9090eb02a7a9e5220b4aeedf2d40088730a61187302221876e9a99.
    #3438 merged-head local build.sh --venue polymarket: web/node 1,647,100 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3438 run 43204071123, artifact 13937575821, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 1,651,961 B; measured + 10 KiB rounded up; shared aliases equal.
    #3317 run 43321890002/job 131545235900, artifact 13992140380; CI source e969a3bf1c92.
    Web/Node 1,653,005 B; current measured maximum + 10 KiB, rounded up to KiB.
    #3391 run 43204096369/job 131135454125, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 1,658,851 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13994907058; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 1,659,395 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 1,661,564 B.
    build.sh --venue polymarket; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059981907.
    Optimized web/Node/replay 1,662,490 B; module SHA256 b1ad6f8112f2b4bb4f0e4c2be82d9118e8f03da9b1d9807a3f218d19fba2f295.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,726 B reserve; shares polymarket family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14070537614; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 1,664,022 B; SHA256 c7c5a3503743c1d3efc30738948fe3cc7993217c44a8b58af597e2a5e2018f42.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (11,242 B reserve).
    Preserve both parent floors and all provenance above.
    #3266 merge 2d0fdf629b84: local optimized web/Node 1,665,253 B, build.sh --venue polymarket.
    Rust1.99, bindgen0.2.129, Binaryen132 twice -Oz; measured + 10 KiB rounded up.
    Module SHA256 3ce71a13dd298e47164f6f1389a2d17c19e93e29e5dfe04e2ec67c0b11545f9c; retain parent floors.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue polymarket
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 1786332 B.
    SHA256 b92937150ddece67d6026cc604c8ec945a0d521bbd21b1b7c3462e8c2d238e51; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## txflow (cap 2298880)

    #3277 TxFlow public-decode crate, CI run 42407352871: 1,896,742 B + 10 KiB, rounded up to KiB.
    #3314 CI run 42560319271, merge 449511022a8d, job 128975487404: web/node 2,121,120 B.
    Local build.sh --venue txflow (Binaryen 132): c5c8a213f6a5 2,121,037 B; e2da53cc9f26 2,120,966 B + 10 KiB, rounded up.
    #3438 merged-head local build.sh --venue txflow: web/node 1,928,662 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3273 run 43563376371, artifact 14101234552: web/Node/replay 1,929,688 B.
    Source d420622af083 has merge 18f33911d's tree; module SHA256 9837c6740453f75f8370a643a38e137dffcf7aed43a461c542a872fee706f23d.
    Measured + 10 KiB, rounded up to KiB; retain historical floors and overflow refusal.
    #3273 merge babeb9fb7769 + 4c199abd5d2b: optimized web/Node 1,944,289 B.
    build.sh --venue txflow; Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes.
    Measured + 10 KiB rounded up to KiB; retain both parent floors and historical evidence.
    #3290 merge 86ea9140052b: CI run 43561789464, job 132347235852, artifact 14100308868: web/Node 1,957,203 B.
    Current optimized module size + 10 KiB rounded up; all historical floors retained.
    #3314 merge 9bb43250830d: optimized web/Node 2,147,684 B; SHA256 51d351b7ae0e7fcd244447101618ed26006cbf57c276cc06d6f6b00f967a5bd1.
    build.sh --venue txflow; Rust1.99.0, bindgen0.2.129, Binaryen132 twice -Oz; +10 KiB rounded to KiB.
    #3314 refusal fix e959e2a7dc2e: optimized web/Node 2,147,758 B; SHA256 1cb8da3ed26c7486315d8020848de440ce8670fb25ea45fa0fa5e1145e9f88e5.
    Same pinned build.sh profile; measured +10 KiB still rounds to 2,158,592 B.
    #3314 review fix on 2c37c0e6af2d: optimized web/Node 2,148,376 B, same pinned build profile.
    SHA256 888bf4cf3f33ac17d1ea9ea36f8f465bc1a9311834ae8b7139aae3e31e9b68b5; +10 KiB rounded up.
    Shipping source blobs agent.rs 5f488114066a85edd346a794e65e21a9be24c73c, custody.rs c797973d96bff5488427d5f37e3899dc5c1f36fc.
    #3314 merge f19209120d28: optimized web/Node 2,148,377 B, same pinned profile; floor unchanged.
    SHA256 5fb03b431f7078b66798009c986ba6596c2318f53d9b9aad6b42ea30e6cbdec7.
    #3314 serial placement source 1c2a4f8232c4: optimized web/Node 2,149,614 B, same pinned profile.
    SHA256 1116e8b87828ad20a34dd72178a0341a745239e06da4d23430028f08f1facf50; +10 KiB rounded up.
    #3314 merge ebeb0b38c973: web/Node 2,149,614 B; standard pinned profile, floor unchanged.
    SHA256 3202ae232b063f33298378e52424c590ec9e6c5be1b7657738e4cf138b5512dd.
    #3273 second merge 73b97124a92d + 829f80ec68cb: optimized web/Node 2,151,457 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes; build.sh --venue txflow.
    Measured + 10 KiB rounded up; retain both parent floors and all CI evidence.
    #3290 CI43591113196/job132437636574, artifact14113250022; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,164,428 B; SHA256 822331413210853200886da6485268b8f5bc732c4b42d486bd6ef8de507a2d1c.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3273 CI run 43601014849/job 132465891849, artifact 14116513084: five copies 2,166,223 B.
    Source 7d78dc7dc091 has head c0afb09f78af's tree; module SHA256 pinned in the regression.
    Required-Oz artifact + 10 KiB rounded up to KiB; retain all historical floors.
    #3520 run43648572739/job132612114429, artifact14135771071: five copies 2,167,082 B.
    Source5de35a110cf1 equals head eecfabbc5d6e's tree; same required twice-Oz pinned profile.
    SHA256 4a3fd2ef9c8134095b97d1db4897701e5d0ee1aeb161cc86681a3e339a5b5f01; +10 KiB rounded up.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue txflow
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2287526 B.
    SHA256 3456d8fa9d7865e00bcfa4197c4084bd9a21b0cb4bf9eb51957c59f96ffc2c10; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14426828486.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,287,781 B; SHA256 46995b6b4097494d4e38c59b9878b702cdd8ba447bb82c458b1af8ab1f23b66c.
    Parent cap 2,297,856 B left 10,075 B; coordinator: measured + 10 KiB, rounded up to KiB.

## weex (cap 2161664)

    #3362 fresh merge f10ca13c112 + master 05241cd0f41: web/node 1,980,557 B.
    corepack yarn rust:build-wasm --venue weex; CI profiles, Binaryen132 twice-Oz; +10 KiB rounded up.
    #3302 run 42720697962, job 129514220621: CI 1,991,705 B; local merge 06aa3a745fcc web/node 1,993,745 B.
    build.sh --venue weex; Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132 twice -Oz.
    Larger current measurement + 10 KiB, rounded up; retain both parent floors.
    #3438 run 42745609629, family job 129597324422: web 1,991,983 B.
    Current CI measurement + 10 KiB, rounded up to KiB (rule 17).
    #3438 merged-head local build.sh --venue weex: web/node 1,993,495 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3429 merged head 1bb3f1352988: local optimized web/node 1,993,725 B; +10 KiB rounded up.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue weex.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; current measured headroom per rule 17.
    #3438 merge cf112c51b87c + 3f94ec11a27f: optimized web/node 1,994,023 B.
    Rust 1.99.0, bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded to KiB.
    #3433 run 42742356027 at CI merge 972f1282ea16: web/node 1,991,688 B.
    Current measured size + 10 KiB, rounded up to KiB.
    #3433 branch 1547c3b2e287: optimized local web/node 1,993,200 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue weex.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB, rounded up.
    #3429 merged head 1bb3f1352988: local optimized web/node 1,993,725 B; +10 KiB rounded up.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue weex.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; current measured headroom per rule 17.
    #3433 merge b57d4ab06df2 + master 4d399f716231: optimized local web/node 1,993,711 B.
    SAFE_CEX_WASM_OPT=required bash sdk-rs/harness/build.sh --venue weex.
    Rust 1.99.0, wasm-bindgen 0.2.129, Binaryen 132; measured + 10 KiB rounded up to KiB.
    #3425 run 43176700451/job 131043125397, CI source cca7b8337ad3:
    web/Node 2,010,529 B; current measured maximum + 10 KiB, rounded up.
    Shared engine valuation/native-size policy; no venue activation or codec change.
    #3391 run 43204096369/job 131135454191, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,018,048 B; current measurement + 10 KiB, rounded up.
    #3391 run 43328298773, artifact 13993473438; source 46852c576bd1 (ca7e7ea34bf6 tree).
    Optimized web 2,018,592 B + 10 KiB, rounded up to KiB.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,021,024 B.
    build.sh --venue weex; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3397 run 43319466529/job 131536920672, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,011,369 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13989832819; SHA-256 62047d7bb3937991ed92bf91642fd8b3b5cc722c48bd96a4350d5f4a87ee4c81.
    #3317 at 5d04ddb28ab: run 42703052461, family job 129453575116, node artifact 13712317711.
    CI web/node 1,993,124 B; max + 10 KiB rounded up. CI merge 46c64a76e282 has the identical source tree.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14060691371.
    Optimized web/Node/replay 2,021,455 B; module SHA256 01ce94a0481a27d6b9dc31ff20ce8d3caed9826d6035822faa8f2f892a34724f.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 11,185 B reserve; shares weex family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14070393067; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 2,023,034 B; SHA256 f3aa4b5ef0d6c67ac1a332e8438d7dc03c2370333b4747a3ab4834d4e260cf6d.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (10,630 B reserve).
    Preserve both parent floors and all provenance above.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101910992: web/Node/replay 2,028,911 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3314 composed f6830c3f2466: optimized web/Node 2,028,105 B; SHA256 6e0f61345400027da6944a6e1d5fe80b77e976c159062493e68d785c2c25d204.
    build.sh --venue weex; Rust1.99.0, bindgen0.2.129, Binaryen132 twice -Oz; +10 KiB rounded to KiB.
    #3314 merge f19209120d28: optimized web/Node 2,028,106 B, same pinned profile; floor unchanged.
    SHA256 e1b634371ee73283337879de3082d97b0d05ae33e5b6c09e0cf43c58631879f2.
    #3314 merge ebeb0b38c973: web/Node 2,028,106 B; standard pinned profile, floor unchanged.
    SHA256 4cdf8b75e6c090e1a7cab534f820769475f08a4812f10421d176d45f61423ee3.
    #3290 CI43591113196/job132437636367, artifact14112856212; source97507acf9371 (head738ee1289).
    Optimized web/Node 2,029,690 B; SHA256 21491682ad7c79e45e8d8c77384d231d1aff0b67897696d07b5cdaf5e1742960.
    Current maximum + 10 KiB rounded up; retain every larger historical floor.
    #3273 third merge 47a277eb4a6b + b86a48664ac8: optimized web/Node 2,033,603 B.
    Rust1.99, bindgen0.2.129, Binaryen132, two required -Oz passes; build.sh --venue weex.
    Measured + 10 KiB rounded up; retain both parent floors and all CI provenance.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue weex
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2150534 B.
    SHA256 90438d8fe568e089b91eb9ec9082a3d0b79e4bf71acf7ce3ebb79e2cc22d50f4; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.

## woo (cap 2885632)

    #3193 at 90750c898c2, CI job 128343606230: 2,417,950 B + 10 KiB, rounded up to KiB.
    #3221 hosted signing: CI run 42352558360 measured web/node at 2,568,219 B; + 10 KiB, rounded up to KiB.
    #3221 CI run 42393607294, artifact 13582294491: web/node 2,578,659 B + 10 KiB, rounded up to KiB.
    #3395 run 42561995598, merge c4b68c461e1f: CI web 2,631,851 B + 10 KiB, rounded up.
    #3442 CI run 42749390151, job 129609649777 at ded39a35466: web/node 2,654,237 B.
    Current CI size + 10 KiB, rounded up to KiB.
    #3397 run 43319466529/job 131536920584, source b9f5256efe4c (tree = merge 1663c1a885):
    web/Node 2,657,521 B; current measured bytes + 10 KiB, rounded up; retain parent floors.
    Artifact 13989742912; SHA-256 52bfe24e34c27248e12dc2b0d8b5cdc4de2b8c4b21603b7dbcdf9260c573afe7.
    #3438 run 43204071123, artifact 13937331538, source 0340fd57a506 (head 7464a40315bc tree).
    Verified web/Node 2,655,496 B; measured + 10 KiB rounded up; shared aliases equal.
    #3317 at 8e55e01469b: run 42622329629, job 129178042670, artifact 13676298877.
    CI WOO measured 2,636,672 B + 10 KiB, rounded up to KiB.
    #3317 merged with master 4afcd22d45: run 42777931067, job 129701225317, artifact 13744522959.
    CI merge 26181bafc6b6 (same tree as f6689ec9085): web/node 2,656,862 B + 10 KiB, rounded up to KiB.
    #3391 run 43204096369/job 131135454115, source d62f6d989c3a (3de5a492d792 tree).
    Optimized web/Node 2,664,064 B; current measurement + 10 KiB, rounded up.
    #3391 head 133b901dc12b (master b99d9867a1d8): local optimized web/Node 2,665,054 B.
    build.sh --venue woo; Rust 1.99.0, bindgen 0.2.129, Binaryen 132; +10 KiB rounded up.
    #3391 head a545cbe2fca0, CI run 43439489621, artifact 14045298425.
    Source 4f137fb49815 has the reviewed head tree; optimized web/Node/replay 2,666,111 B.
    Module SHA256 09297ace386e55b238f24ef0c1d3fdf2a266d10cc1e2822a76834a444c401de9.
    Current measured size + 10 KiB, rounded up; historical floors and overflow controls retained.
    #3391 merged source df6f095bd740, incorporating master 353a3ab925b0: local web/Node 2,667,111 B.
    build.sh --venue woo; Rust1.99, bindgen0.2.129, Binaryen132, required two -Oz passes.
    Both module SHA256 fa221b247c4c9d795922cf2a195d327c5bfc5b10ff5eac17f604268fb54ab1d8.
    Fresh measured size + 10 KiB, rounded up: 10,649 B reserve; all historical floors retained.
    #3391 CI run 43467762505, source c0867d1af0ee (1967f27d62ae tree), artifact 14059749363.
    Optimized web/Node/replay 2,669,297 B; module SHA256 06acfb1b57dfa76fca4988f3b703e3bc609791496dba1b884f56f66b726d7a44.
    Rust1.99, bindgen0.2.129, Binaryen132, required -Oz; current bytes + 10 KiB rounded up.
    Retain historical floors; 10,511 B reserve; shares woo family.
    #3317 merge 6a8318ff61c9: CI 43493007722, artifact 14070187529; source b07da9e11b0f has the same tree.
    Optimized web/Node/replay 2,671,977 B; SHA256 4a7b69619d603116b5786c53eb71642564416ffcee2e55a918fc5ff88d13e205.
    Rust1.99, bindgen0.2.129, Binaryen132, required twice -Oz; current bytes + 10 KiB rounded up (10,903 B reserve).
    Preserve both parent floors and all provenance above.
    #3290 CI 43563699705, source 8043e2bb11e5, artifact 14101841020: web/Node/replay 2,680,145 B.
    Verified optimized module maximum + 10 KiB rounded up; all historical floors retained.
    #3513 CI43629571410: 2_681_664 B +10 KiB rounded up; artifact/hash certificate in wasm-budget.test.mjs.
    Rule 5 / #3639: coordinator approved measured + 10 KiB rounded up; historical floors retained.
    Exact 85a85576995b; Rust SDK run 44220127210, artifact 14390881543; web/Node/replay 2,683,302 B.
    SHA256 38768e867378a4f467c599939c1f0e15177056929c57a057cabbf825d45817f8; 10,842 B reserve.
    Rule 5 / #3640: fresh native-store allocation/chaser fixes after M44 master 700dee33e3a9.
    SAFE_CEX_WASM_OPT=required corepack yarn rust:build-wasm --venue woo
    CI 44266062446 source 283acdd2f583259fa40113dc88f58b54adac610d; native inputs match c0113a933d.
    Rust1.99.0 / bindgen0.2.129 / Binaryen132, two -Oz passes; optimized web/Node 2873004 B.
    SHA256 6816124c90b7f4afdbbeabcadbf59a3e043f30aa9cfc9b2918b7b186a0428957; rule 17: measured +10 KiB, rounded up to KiB.
    Follow-up supersedes bb6590f792 measurement provenance; historical floors retained.
    #3640 vetoable rule 17 after master merge: CI 44302321301, artifact 14427037266.
    Built source 1fdd2db8279b2d4ab697720f2169cd0b6941a078; same tree as PR head 7e9d5723fad5e8820242a18b205c068dd8eb851f.
    Optimized web/Node 2,875,093 B; SHA256 45358e66399d0a26b69c0a4ca86d62cd023beaac12ca53986743d0f25177ca61.
    Parent cap 2,883,584 B left 8,491 B; coordinator: measured + 10 KiB, rounded up to KiB.

## Pre-cutover measurement notes from harness/CLAUDE.md

Exact source
06c5b32372b7, Rust SDK run 44220118208, artifact 14390662738 measures equal
optimized web/Node/replay modules at 1,962,854 bytes. The coordinator's Rule 5
floor is 1,973,248 bytes, retaining 10,394 bytes and every historical floor.

MEXC's object-envelope guard at c2455ca0e799 measures 1,963,086 bytes in run
44255752536, artifact 14406113023. Rule 17's measured + 10 KiB rounded-up floor
is 1,974,272 bytes, retaining 11,186 bytes and all earlier measured floors.

WASM venue caps retain both parents' measured floors. Fresh compositions must
retain at least 10 KiB above their optimized web/Node measurement, rounded up
to KiB; boundary tests retain inclusive cap and cap+1 refusal checks.

Bitget login clock recovery at d10ba2f3c500 measures web/Node 2,782,976 B in
CI44135644635 jobs134225245837/134225246062. The coordinator-approved cap
2,793,472 B retains 10,496 B reserve at that source for family/replay checks.
M44 source7bd8f25 measures 2,784,464 B in CI44224839389/job134535952644;
artifact14393041086 has identical web/Node hashes. The coordinator-approved
2,795,520 B cap retains 11,056 B reserve, all earlier floors and strict boundaries.

The #3314 serial-placement fix at 1c2a4f8232c4 measures optimized web/Node
2,149,614 bytes. Its 2,160,640-byte floor retains 11,026 bytes using the same
pinned profile and 10 KiB reserve rule; older measured floors remain retained.

Merge ebeb0b38c973 independently remeasures the same TxFlow and WEEX byte
counts (2,149,614 and 2,028,106), retaining both floors and the pinned profile.
The exact merged module hashes are recorded beside their budget entries.

#3640 includes native store projection and wire emission in every venue-family
artifact. Its final cap entries require optimized web/Node byte counts
and SHA-256 hashes from Rust 1.99.0, bindgen 0.2.129 and Binaryen 132 (two -Oz
passes), with at least 10 KiB reserve rounded up to KiB. Historical floors and
the combined ceiling remain unchanged. After M44, remeasure all families on the
merged tree and record new provenance in a follow-up commit; pre-M44 evidence
does not establish the merged composition.

#3640's final allocation/chaser sweep is CI44266062446 at source
`283acdd2f583259fa40113dc88f58b54adac610d`. All 27 exact family builds
completed with matching optimized web/Node bytes and hashes. Their native-input
fingerprint `399b3f8467a191b58ea8841ec5c9292b6533b2342ba6c1efbecdbfcc49a0a8f5`
matches branch `c0113a933d`; the complete synthetic merge tree is not asserted
identical. The follow-up refreshes bb6590f792 provenance after the native fixes.
Every non-Bybit cap is measured +10 KiB rounded to KiB, retaining historical floors.
Bybit measures 2,670,297 B at its fixed 2,696,192 B ceiling. The exact local
combined build at c0113a933d measures 17,866,681 B (paired web/Node SHA256
`0ed474e4613e860eea7c61babae81aff07fffd8aceb282e84de9282c58e87d8f`)
at its fixed 18,087,936 B ceiling. Final-head combined consumers must still run
and succeed in CI; local measurements do not grant that verdict.

#3640 post-master rule-17 reserve audit uses CI44302321301, built source
`1fdd2db8279b2d4ab697720f2169cd0b6941a078` (the exact tree of PR head
`7e9d5723fad5e8820242a18b205c068dd8eb851f`). All 27 sealed family artifacts
have matching optimized web/Node bytes and hashes, verified source/run/input
fingerprints, and pinned tools. The complete 49-name routing and 31-name explicit
budget census found shortfalls only for ApeX, Binance, Kraken, Lighter, TxFlow and
WOO; their vetoable cap refreshes use measured +10 KiB rounded up to KiB, never
lowering a prior cap, with shared budget aliases kept equal. The budget tests
retain every family measurement and module SHA256 and require exact caps,
10 KiB reserves, alias coverage, and cap/cap+1 boundaries. Combined measures
17,869,568 B (SHA256 `b7693720dffd5c3878c09ea239e9949532c43d110e4883080aa07b476ad482a3`),
leaving 218,368 B at the unchanged 18,087,936 B ceiling. No runtime inputs change.

#3640's vetoable M46 reserve refresh uses CI44319661954 after all 31 family
measurement jobs, including shared aliases, completed successfully. Built source
`de42fedbb4021e94d1162e4420b8583d0d20906a` has the exact tree of PR head
`d931514bb9750d82e2f538ed454b0d24edd0db5f`. All 27 sealed family artifacts
pass source/run/input fingerprints, pinned Rust1.99.0/bindgen0.2.129/Binaryen132
and optimized web/Node SHA256 checks. The complete 49-name routing and 31-entry
budget census found shortfalls only for BingX, Hyperliquid, MEXC and OKX.
Their caps use measured +10 KiB rounded up to KiB, never lowering a prior cap;
shared aliases follow their parent family. Per-family bytes and hashes are pinned
in wasm-budget.test.mjs; changed caps retain all provenance comments and floors.
Combined measures 17,876,808 B, SHA256
`12320b94f86e8c4561366588bc255edc0d1b438fdcd3c8989d9e22714cc44cee`,
leaving 211,128 B at its unchanged 18,087,936 B ceiling.
This budget-only composition changes no runtime inputs; required new-head CI
and combined consumers still have to run and succeed.

#3640's vetoable M48 reserve refresh, after merging master 04a2f14e5b at
`d123c9b38c4559ab38b5df8142981c7fdcc008b5`, uses CI44389135230. Its built
source `42e792c614d768737151090feb06c4da4558855a` (GitHub's merge ref) has the
identical tree. The 27-family census found shortfalls only for Bitunix
(10,219 B), KuCoin Spot (10,212 B) and OKX (9,982 B); each moves to measured
+10 KiB rounded up. The M46 census becomes a floor and the M48 census pins the
exact caps. Combined measures 18,087,936 − 206,989 B and stays at its ceiling.

## 2026-11-19 — #2301 branch ceiling migrated across AGT-23

The first manual master merge carried the branch's historical 2,130,944-byte
Bitunix ceiling into `wasm-caps.json`. Sam's explicit AGT-23/L1 ruling supersedes
that routine practice: PRs do not raise measurement-derived caps or add vetoable
rule-17 commits without an approved ceiling decision. Intermediate commit
`29804fae7b37beee9cfe604e6064deec2dc0eb30` restored `wasm-caps.json` byte-for-byte
to master, including its 2,071,552-byte Bitunix ceiling. That intermediate state
was superseded by the approved Bitunix decision recorded below.
These archived receipts set no current cap and convey no approval. The current
byte ceiling remains a PR gate; a reserve shortfall is advisory, and the master
measurement bot owns reserve restoration. The cutover floors remain unchanged.

Prior frozen source `415dc392d11267a86f23c175b54ba6e8536a889d`, PR run44445820068,
artifact14493561482 measures optimized web/Node/replay 2,119,780 bytes, SHA256
`e13e8e2e27327fe7c9e51d034f6c8ee8d315c906d331571a03af3226864c6baf`.
The superseded measured +10KiB proposal rounded to 2,130,944 bytes with
11,164 bytes reserve. These are historical receipts, not an attestation or cap
setting for the new merge head. New-head required CI/actually-run combined and
normal independent review remain required. Sam's current generated-cap and fast-mode policies supersede
old per-round census/release-batch/reviewer-count process notes.

Pre-cutover branch provenance comments, retained verbatim:

```text
  // #2301 managed-socket refresh, source b1ac2260570b: CI44266617073
  // family134673305255/replay134673305783 optimized web/Node 2,012,442 B.
  // SHA256 6dfd360519771817ea5e071168dca2a462a67654ec08592d134783345f9b524c.
  // Measured +10 KiB rounded up; retain all prior floors and strict cap boundaries.
  // Alias retention source08d18516706c, CI44275298247/job134703677883,
  // artifact14414113480: optimized web/Node/replay 2,014,499 B.
  // SHA256 90538a5261dd88c12a5381a6a1bb40fbfa0a6ebef06a9c1b3305cb6e9faf2434.
  // Measured +10 KiB rounded up, retaining the 2,023,424 B historical floor.
  // #2301 post-#3640 source69e878301580a8fe5ad4ce1907fb04cec066bcc5; identical-tree PR merge d4767ecfa103.
  // Same-run paired diagnostic44441640567/job135283789328, artifact14491204173.
  // Rust1.99.0 / bindgen0.2.129 / Binaryen132, required two -Oz passes.
  // Optimized web/Node 2,118,250 B, SHA256 6b5270d93a83bd84da5d5e6a5cfc0e5508c019633555a43c83a2240d5bfd1c55.
  // Rule17: measured +10 KiB rounded up, retaining every historical floor; 10,646 B reserve.
  // #2301 scoped review fix05427522bc0a: PR44444577344/job135294362778, artifact14492118639.
  // Built source0cd4327943df has identical tree; pinned tools/required two -Oz passes unchanged.
  // Optimized web/Node/replay 2,119,780 B, SHA256 e13e8e2e27327fe7c9e51d034f6c8ee8d315c906d331571a03af3226864c6baf.
  // Vetoable rule17 proposal: measured +10 KiB rounded up; retain prior2,128,896B floor, 11,164B reserve.
  // #2301 source fce94fa3c100, dispatch44370048905, artifact14458384002.
  // Optimized web/Node/replay 2,349,208 B; raw SHA256
  // 7dddff3650cdad9da9c36934ef16b076483ebf0de5241986c924b316aed627c3.
  // Measured +10 KiB rounded up; retain all parent floors, 11,112 B reserve.
  // #2301 source fce94fa3c100, dispatch44370048905, artifact14459236107.
  // Optimized web/Node/replay 2,309,110 B; raw SHA256
  // 3b68e23e7f5aad463d481be212ba6eb75e901fbb2ce307042b546cf3c8664add.
  // Measured +10 KiB rounded up; retain all parent floors, 10,250 B reserve.
  // Same fresh Hyperliquid family measurement and retained historical floors above.
```

## #3671 measured parent floor retained through the generated-cap migration

The plain master merge of parent `793ae174cdd811ece38c3309744d257d76c481ba`
with `655d5df09477074ad857b283b3f920188a4ef898` retains the larger Binance
parent floor, 2,412,544 B, in `wasm-caps.json`. This migrates an already measured
floor; it is not a new unmeasured cap raise. All other family and combined
ceilings match master. The old per-PR census tuples are retired in favor of
the generated mechanism tests, as AGT-23 requires. The following parent notes
are historical provenance, not a fresh merged-head artifact certificate.

Binance saturated-history paging #3671 at exact source `80e0a8fb9fa` was
measured in Rust SDK run `44344562850`, artifact `14444829191`. Optimized
web/Node/replay modules agree at 2,282,595 bytes (SHA256
`52beaef3ebde8cfaaf777516cb2c87f0235d34a243c077adfe173a9dd5ea8ae3`).
The family floor is 2,293,760 bytes: measured + 10 KiB rounded up,
retaining the prior 2,290,688-byte floor and 11,165 bytes of reserve.
The combined artifact `14447356528` measures 17,685,652 bytes, leaving
140,140 bytes under its unchanged cap. Pinned Rust1.99.0, bindgen0.2.129,
Binaryen132 and required -Oz settings are unchanged.

#3671's M49 composition at `6c9370d8ecdd0e082ecb8e8942077ac011101096`
uses its own PR CI `44441524748` and the tree-identical checkout
`7d23ca64972600ed7bd9df6e690116388190e4c5`. All 27 optimized family
artifacts retain pinned tools, source/run/input seals and matching web/Node/replay
hashes. Only Binance misses the 10 KiB reserve: job `135283817066`, artifact
`14491516834` measures 2,402,182 bytes, leaving 8,314 under the inherited cap.
Measured +10 KiB rounded up gives 2,412,544 bytes, retaining the 2,410,496-byte
parent floor and 10,362 bytes of reserve. The M48 census remains a floor;
the M49 census pins every current family cap, alias and cap/cap+1 refusal.
No runtime input or other family/combined ceiling changes. Final-head required
coverage and actual native/combined consumers remain independent gates.

The complete parent M49 measurement tuples below are archival data, not executable
per-PR cap tests or a measurement of this new merged head. Current mechanism,
alias mapping, inclusive ceilings and cap+1 refusal tests remain master
`wasm-budget.test.mjs`.

```js
// #3671 M49 rule17: own merged head6c9370d8ecdd0e082ecb8e8942077ac011101096, PR run44441524748.
// Built source7d23ca64972600ed7bd9df6e690116388190e4c5 has the identical tree117478ee4102eee550d563389ac1789a8949673a.
// All27 family ZIP digests, source/run/input seals, JS/package/module hashes and optimized web/Node/replay pairs verified.
// Rust1.99.0 / bindgen0.2.129 / Binaryen132 twice -Oz required; input fingerprint8ad5a8ed14c8eb46ad88ea2e22a3561612449c52d43f2a3da2682de44ef12c8e.
// Tuples: family, measured bytes, larger parent cap, module SHA256, all routed aliases, artifact ID, family build job ID.
const m49BinancePagingReserveMeasurements = [
  ['apexomni', 2_221_419, 2_232_320, 'ef17b39c836a3ec30ca7d3cfcd96fe324b8b4cc9b58d4a4277824a727294aa91', ['apexomni'], 14491840280, 135283816950],
  ['asterdex', 2_385_133, 2_396_160, '541bddd20f80d03653e79c1fadb200bdeec0698d00a909ac3b7b319c6b257958', ['asterdex'], 14490734648, 135283816919],
  ['backpack', 2_194_252, 2_204_672, '9e4b86a0f71fe0f213ee2db58a6796e3a678a06aac921a96b289d35f106eb91e', ['backpack'], 14490783565, 135283816973],
  ['binance', 2_402_182, 2_410_496, '4fc6206781d53b27a652363155d0410a0bc4d75b5a677efaf2fea609e64930df', ['binance', 'binanceinverse', 'binancepm', 'binanceoptions', 'binancespot'], 14491516834, 135283817066],
  ['bingx', 2_280_457, 2_291_712, '272f2ae883b996e884840be09f0d55fcdba756b49e1892112470ce4023d991c4', ['bingx', 'bingxspot'], 14491421851, 135283816882],
  ['bitget', 2_919_109, 2_929_664, '4b4a6a08d1dce0a40edd21b32cd59e59f59c4d4bbbec232f94b68ef09fac8ecb', ['bitget', 'bitgetinverse', 'bitgetusdc'], 14491636220, 135283816995],
  ['bitrue', 2_030_311, 2_040_832, '6a6f2007b2e78457d33e36db142b57c892282d3fb12157ec5a56548ca6f76314', ['bitrue'], 14491950221, 135283817037],
  ['bitunix', 2_060_309, 2_071_552, '259d7f7c42217927e3b78aa3d5dbe73a58ea575a8eeb4614a66223eec463a07a', ['bitunix'], 14490654575, 135283817028],
  ['blofin', 2_193_059, 2_203_648, 'b6858d2b82fc868e589b5e80455ddf4f443bb1b9ac9065f1b1a133d52aed6846', ['blofin'], 14490499088, 135283817081],
  ['bybit', 2_676_941, 2_696_192, 'e0131d879a3ab7055fd3415e898c95ab4c2ef88a83f19ce6e7e49165b9c00785', ['bybit', 'bybitdemo', 'bybitinverse', 'bybitspot', 'hyrotrader'], 14491576458, 135283817048],
  ['coinbase', 2_467_165, 2_478_080, '4bc75a578c84de8e311878e198cb9c03627cefc3d13d7acf80710f0001f59690', ['coinbase', 'coinbasespot'], 14491755350, 135283816931],
  ['cryptocom', 1_935_691, 1_946_624, '2179663ac7ec334f11dd737a18e3e6004a974ec9547a84a440648d4f9ec4588f', ['cryptocom'], 14491377094, 135283817017],
  ['grvt', 2_161_326, 2_171_904, 'ff82bd79aa884e7bd2c761ba5e1f7f6207c29060bb2885457fc5d0110f9d075d', ['grvt'], 14491164314, 135283817063],
  ['hyperliquid', 2_428_911, 2_440_192, '1cf92064c945d5addbe45b8d3e7d7e8a0938a4bdb841e95c4d1dbc7919caa818', ['hyperliquid', 'hyperliquidspot'], 14491995080, 135283817235],
  ['kraken', 2_412_529, 2_423_808, '6babfbee8410ed263527da399bb25c94dea98b834f030f7500881b2db1f59465', ['kraken', 'krakenspot'], 14490979592, 135283816985],
  ['kucoin', 1_987_327, 1_997_824, '312cfa5c38a46076c1a4c085456e7f261d46673e785090a2969e2672d52914bb', ['kucoin'], 14489904988, 135283816979],
  ['kucoinspot', 2_669_596, 2_680_832, 'b34c4c82215750a4fc7031143cac366ed5d7cfc82399ddc96ab13deab4f520eb', ['kucoinspot'], 14491750777, 135283817042],
  ['lighter', 2_343_190, 2_354_176, 'b45e012230d54875a5e7183a64e40a5ca1e9b4ca01579c9c34cd646e7391d442', ['lighter', 'lighter-robinhood'], 14491491797, 135283816994],
  ['mexc', 2_074_432, 2_084_864, '21fe260572fc9a6efa99f898a9bd380fb50ae6d17e203d1f01ff85bed6857a41', ['mexc'], 14490763823, 135283817350],
  ['okx', 2_181_378, 2_192_384, '5754641f60a4094992f8fc052990303ebbfc4188421a7938655fe5ff3e4a504a', ['okx', 'okxdemo', 'okxeu', 'okxeudemo'], 14490084851, 135283817354],
  ['orderly', 1_904_311, 1_914_880, '74922b4fcb3dee097143f7f22be5a868f654753972442f2ada6deeba087d8f4c', ['orderly', 'kodiakfi', 'mode', 'what', 'woofi'], 14490923437, 135283817209],
  ['paradex', 2_431_392, 2_442_240, 'ee4714b2e2bd71a89d24f139d5c2405af49238936542a8609f17e7535c52ad6d', ['paradex'], 14490874758, 135283817157],
  ['phemex', 2_243_042, 2_253_824, '95fd0cb08905951516047c40d41ab947b99b130a68f0d7e4b44fa47fe7a191bb', ['phemex'], 14490984403, 135283817390],
  ['polymarket', 1_786_673, 1_797_120, 'fbf879c883e9dfd8c8956c92ebdc0dfbcde371ea9e5d47f51d098b678a83a677', ['polymarket'], 14492040196, 135283817298],
  ['txflow', 2_287_899, 2_298_880, 'fb3f1df78c15cda35023c16db94dcdd78416e9800cfe41ddefff58924f7fcabc', ['txflow'], 14491790719, 135283817687],
  ['weex', 2_150_790, 2_161_664, 'b6007d2d6f23d3063812c2fef30a0a045605090c66abab1ffa052e28d9129c60', ['weex'], 14491323900, 135283817315],
  ['woo', 2_875_139, 2_885_632, '3fc66068aa915daa0fba4d680d20da7193ee570e7e56592799b4045c0e80af48', ['woo'], 14491129364, 135283817394],
];
```


## #3671 AGT-23 policy reconciliation (2026-11-19)

Merge `287f962369782b1b989df0e08847616d20048b38` carried the historical
2,412,544-byte Binance floor from its first parent. Sam's subsequent explicit
ruling supersedes that manual floor with AGT-23: PRs do not change active caps.
The ordinary follow-up restores current master
`655d5df09477074ad857b283b3f920188a4ef898`'s generated Binance cap of
2,410,496 bytes; all other caps, the generator and its tests remain unchanged.
The parent measurements and complete M49 tuples above remain historical evidence.

The merge's own Rust SDK run `44460589727`, artifact `14499782679`, measures
2,402,182 bytes, below the restored ceiling by 8,314 bytes. That reserve is an
advisory AGT-23 warning, not a reason for another per-PR cap raise. The generator
would compute 2,412,544 bytes for this measurement, but restoration belongs to
the master artifact bot after master measurement. These parent artifacts do not
replace fresh final-head gates or artifact provenance, and no memory or financial
guard changes.

## 2026-11-19 — #2301 Bitunix ceiling approved

Rule-17 decision (claude-psmp2r, agreeing with deaws): keep the Bitunix ceiling
at **2,130,944 bytes**. Approval receipt: [fxdo51's CLEAR 5971731822](https://github.com/Tealstreet/tealstreet-sdk/pull/2301#pullrequestreview-5971731822)
at `b402d387537b55d7844e677647f911e43ea929e0`. The authenticated 2,120,375-byte
module retains 10,569 bytes. This approved ceiling supersedes #2301's intermediate
restoration to 2,071,552 bytes; routine AGT-23 master-bot reserve restoration
remains unchanged.

## 2026-11-21 — #3747 running chaser/TWAP amendments raise 22 family caps

The shared chaser and TWAP amend operations link into every family. Rule-17
raise per `harness/CLAUDE.md` ("A PR that outgrows its cap raises it itself"),
generated with `update-wasm-caps.mjs` from PR run 44877378708 (sealed source
`ac4cbf6c027341737dbb3015f2de0167a3743513`, whose tree equals PR head
`6422af05212da96421e11781f89edbdaad2953cf`). The committed `wasm-caps.json` is
that script's output filtered to the 22 families whose measurement exceeded the
ceiling, each raised to measured + 10 KiB rounded up; the raw output also raised
the three reserve-only families below, which were reverted.
asterdex, orderly and txflow fit their caps with a reserve warning and are
left to the master reserve bot. combined, hyperliquid and polymarket are unchanged.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2241022 | 2234368 | 2251776 |
| backpack | 2214130 | 2207744 | 2225152 |
| binance | 2423107 | 2414592 | 2434048 |
| bingx | 2314445 | 2293760 | 2325504 |
| bitget | 2938763 | 2932736 | 2949120 |
| bitrue | 2048204 | 2042880 | 2059264 |
| bitunix | 2142261 | 2137088 | 2153472 |
| blofin | 2212773 | 2206720 | 2223104 |
| bybit | 2729743 | 2705408 | 2740224 |
| coinbase | 2487032 | 2481152 | 2497536 |
| cryptocom | 1955034 | 1948672 | 1966080 |
| grvt | 2180572 | 2173952 | 2191360 |
| kraken | 2431574 | 2425856 | 2442240 |
| kucoin | 2005273 | 1999872 | 2016256 |
| kucoinspot | 2703503 | 2682880 | 2714624 |
| lighter | 2401794 | 2387968 | 2412544 |
| mexc | 2098348 | 2087936 | 2109440 |
| okx | 2211201 | 2196480 | 2222080 |
| paradex | 2454672 | 2444288 | 2465792 |
| phemex | 2262919 | 2255872 | 2273280 |
| weex | 2170718 | 2163712 | 2181120 |
| woo | 2909489 | 2888704 | 2920448 |

## 2026-11-21 — #3726 notification composition raises 3 family caps

The engine composition helpers (with_detail, join_note, the closed guidance set)
link into every family. Rule-17 raise per `harness/CLAUDE.md`, generated with
`update-wasm-caps.mjs` from PR run 44892581584 (sealed source
`c237795ad9b2d868bda855fc19bfbf27a14fee4a`, whose tree equals PR head
`6cf734453e210c70117f3e483a980428cbc6b4ac`). The committed `wasm-caps.json` is
that output filtered to the families measured above their ceiling; the raw output
also raised 24 reserve-only families, which were reverted for the master bot.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| asterdex | 2398952 | 2397184 | 2409472 |
| bybit | 2741848 | 2740224 | 2752512 |
| orderly | 1917499 | 1916928 | 1928192 |

## 2026-11-22 — #3791 HIP-3 discovery retry raises the hyperliquid cap

AGT-168 retries a failed or malformed `perpDexs` read on the startup backoff and
refuses a candle read with `VenueUnavailable` when no catalogue read is outstanding
or scheduled. That adds a discovery-read counter, the dex-list merge and the
stalled-discovery refusal to the hyperliquid venue, 588 B over its ceiling. No
test-only code or debug string reaches the build; the growth is the retry logic
itself. Rule-17 raise per `harness/CLAUDE.md`, generated with `update-wasm-caps.mjs`
from PR run 45011224350 (sealed source `131875374544d677b749bb915a5afe3dee4d48e7`,
the merge of PR head `fc18ea3212b73b2afdaf139d2889f72b31aeb894` into master
`54dae466f2191fb006cc977b28df5744939fc140`).

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| hyperliquid | 2448972 | 2448384 | 2459648 |

## 2026-11-26 — #3813 TWAP slice minimum and refusal pause raise 3 family caps

AGT-286: a TWAP whose every slice was below the amount step started and refused,
and toasted, every slice (~870 refusals in 75 s). The fix adds a start admission
check (`validate::slice_minimum`) and a pause after five definite slice refusals
in a row, with the last reason. That code ships in every venue's wasm. The first
cut grew each family by about 2 KB and failed 25 budget checks. It was trimmed to
about 0.8 KB: one shared `amount_rules` market read, no float formatting, a static
admission reason that reuses the start chain's single format, and short notice
text. What remains is the check, the counter and the pause notice themselves. It
still exceeds the three families whose headroom on master was under 0.8 KB; every
other family passes under its current cap. Rule-17 raise per `harness/CLAUDE.md`,
generated with `update-wasm-caps.mjs` from PR run 45723942763 (sealed source
`ab83b2549a12a3ee0e0d6be7777b5a3d33a74308`, the merge of PR head
`1affeac7cae319175d6da91347385c1af9bcf915` into master
`e6b28a1f0dfc20554f66b64d386d13a2c7d7f6de`), filtered to the families measured
above their ceiling.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 2949761 | 2949120 | 2960384 |
| okx | 2222371 | 2222080 | 2233344 |
| phemex | 2273340 | 2273280 | 2284544 |

## 2026-11-26 — #3813 CodeRabbit fixes raise the backpack cap

The three review fixes on #3813 (`eb4c7763`) add about 130 B per family:
- admission now floors the slice to the step before comparing it with the minimum;
- a known partial failure that kept orders resets the refusal streak;
- a refused slice chaser passes its runtime reason to the pause notice.

backpack, the family with the least headroom (59 B at `25f6b1df`), now measures
70 B over its ceiling. Every other family passes under its current cap. Rule-17
raise per `harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run
45736242856 (sealed source `c1d825d22d6eba5bb3df4ddce7fcd74c69a889bb`, the merge
of PR head `eb4c7763b77b3856077e4ab9c27db8517f7d3384` into master
`506c3c3802f1dc6644b39a91472165a4cd76f41d`), filtered to backpack.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2225222 | 2225152 | 2236416 |

## 2026-11-26 — #3665 signed builder-fee exemptions raise the lighter cap

#3665 verifies Tealstreet-signed Lighter builder-fee exemptions with strict
Ed25519 (`safe_cex_crypto::ed25519::verify` in `venues/lighter/src/builder_exemption.rs`),
which links the curve arithmetic into the lighter family for the first time. The
module measures 19673 B over its ceiling and about 30 KB above master's last
reserved size. Rule-17 raise per `harness/CLAUDE.md`, generated with
`update-wasm-caps.mjs` from PR run 45827867019 (sealed source
`f7f6bc49b4ba4d9e1fa3e95641f66c3719832c72`, the merge of PR head
`d493637153d8d623a1425f01e53a301863438d05` into master
`4fb0eb81ac8eac8b43a92f540d407b554487593f`), filtered to lighter.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| lighter | 2432217 | 2412544 | 2443264 |

## 2026-11-27 — #3829 -4109 code-table row raises the binance cap

The -4109 `INACTIVE_ACCOUNT` → `Refused(AuthPermission)` row in the `BINANCE`
code table (`46047b16`) is the only Rust change on #3829. The binance family
measures 14 B over its ceiling (PR run 46056726747, job 140701414085, merge
`c1243de` of PR head `46047b160d5b12940a9e427b0ebe8aef0ba07bbd` into master
`cba454176ee269d2c52683e4a360c0b6dd3ad622`: "venue wasm 2434062 exceeds
2434048 bytes"). Rule-17 raise per `harness/CLAUDE.md`, at measured + 10 KiB
rounded up to a KiB.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2434062 | 2434048 | 2445312 |

## 2026-11-27 — #3832 read-timeout kind needs no further binance raise

#3832 makes `expire_http_timer` add `kind=timeout` to a read's `request.failed`
report when the venue attached none, so hosts handle an expired read as a
transient failure. Alone it measured 63 B over the old binance ceiling (PR run
46063758660: "venue wasm 2434111 exceeds 2434048 bytes", merge `c64a334a6f` of PR
head `e59edfd2fc` into master `cba454176e`) and raised binance to 2445312, the
same value #3829 already set above. Merging master keeps that single raise: both
changes add 77 B over the base, which leaves the family under 2445312 with about
11 KB of reserve. No cap changes here.

## 2026-11-28 — #3855 chaser lost-row cancels raise 16 family caps

AGT-392: a chase's lost row (no store row) is cancelled on its own, by symbol
only where the venue plans that, with each command bounded and its refusal kept
per command. A per-chase watch remembers orders seen finished until the
completion is out. The chaser ships in every venue's wasm, and each family grew
about 6.5 KB over master: apexomni went from 2251505 B at master `112dd3d2` to
2257966 B. Sixteen families now exceed their ceilings; the other eleven pass under
their current caps. Rule-17 raise per `harness/CLAUDE.md`, generated with
`update-wasm-caps.mjs` from PR run 46177722739 (sealed source
`2414c349bcefc50fec3e052786243abe2201cd56`, the merge of PR head
`ecad244d380ccc1a54da487c207a7b89989028eb` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`), filtered to the families measured
above their ceiling.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2257966 | 2251776 | 2269184 |
| bingx | 2332009 | 2325504 | 2342912 |
| bitrue | 2064472 | 2059264 | 2075648 |
| bitunix | 2159441 | 2153472 | 2169856 |
| blofin | 2229267 | 2223104 | 2240512 |
| bybit | 2758558 | 2752512 | 2768896 |
| cryptocom | 1966886 | 1966080 | 1977344 |
| grvt | 2196280 | 2191360 | 2206720 |
| kraken | 2442294 | 2442240 | 2453504 |
| kucoin | 2020669 | 2016256 | 2031616 |
| kucoinspot | 2721602 | 2714624 | 2732032 |
| mexc | 2110054 | 2109440 | 2120704 |
| paradex | 2470026 | 2465792 | 2481152 |
| txflow | 2305385 | 2300928 | 2316288 |
| weex | 2187237 | 2181120 | 2197504 |
| woo | 2927175 | 2920448 | 2937856 |

## 2026-11-28 — #3855 split lost-part cancel raises the coinbase cap

Review B on #3855 found an overfill: a fill-tracked venue's requote skipped a split
order's lost part. `2edbed03` now cancels that part on every venue, and lets a
refused lost part wait for the completion's fills read instead of resending. That
adds about 0.8 KB per family over `ecad244`. coinbase, which had 76 B of reserve
left after the raise above, now measures 731 B over its ceiling. Every other
family passes under its current cap. Rule-17 raise per `harness/CLAUDE.md`,
generated with `update-wasm-caps.mjs` from PR run 46179747894 (sealed source
`ef028f3abb86014c39595ec20c1ed264ad476436`, the merge of PR head
`2edbed037c71cbb176003f85c24210bd82070b2d` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`), filtered to coinbase.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| coinbase | 2498267 | 2497536 | 2508800 |

## 2026-11-28 — #3855 review fixes raise the asterdex, hyperliquid and polymarket caps

Both delta reviews on `b7ba38d2` (Review A F1/F2, Review B c) are fixed in
`ba8e9cc2` and `008d282a`:
- a refused lost part counts as finished only by the venue's own answer or by
  fills covering its row's size, which the chase now remembers;
- otherwise it is named as possibly open;
- a requote leaves alone a lost part its fills already cover.

That adds about 1 KB per family over `2edbed03`. asterdex, hyperliquid and
polymarket now measure over their ceilings. Every other family passes under its
current cap; binance, bitget and orderly keep under 1 KB of reserve. Rule-17 raise
per `harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run
46182360462 (sealed source `7d94ca0af22b5fbc02ad07b16eb853e62c933d68`, the merge
of PR head `008d282a49476e45d5946b60287ebb3da2ae6bdb` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`), filtered to the families measured
above their ceiling.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| asterdex | 2410318 | 2409472 | 2420736 |
| hyperliquid | 2460446 | 2459648 | 2470912 |
| polymarket | 1799694 | 1799168 | 1810432 |

## 2026-11-28 — #3855 refusal and fill-id fixes raise the orderly cap

Review B on `f7e231d1` is fixed in `708d2e56`:
- a refused order counts as ended only on a gone answer, full fills or a closed
  row;
- a fill event repeated under one fill id counts once.

That adds about 0.4 KB per family. orderly, which had 9 B of reserve left, now
measures 338 B over its ceiling. Every other family passes under its current
cap; binance and bitget keep under 1 KB of reserve. Rule-17 raise per
`harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run
46185413923 (sealed source `40fbd23720c92067ae73967fffabd08d8b18e689`, the merge
of PR head `708d2e5649b13e1c570d3931cdb4ea784a57c02a` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`), filtered to orderly.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| orderly | 1928530 | 1928192 | 1939456 |

## 2026-11-28 — #3855 placement-unit sizing raises the binance cap

Review A's A-F3 on `f7e231d1` is fixed in `e2330a2a`: a part's size comes only
from rows known to be in placement units, so a lot venue never sizes a part from
a base-unit row. That adds about 0.4 KB per family. binance, with 455 B of reserve
left, now measures 182 B over its ceiling. Every other family passes under its
current cap; bitget keeps 336 B of reserve. Rule-17 raise per `harness/CLAUDE.md`,
generated with `update-wasm-caps.mjs` from PR run 46187694777 (sealed source
`62c10e253af69f8b25a70d7649ba4783de88358a`, the merge of PR head
`e2330a2a0e844e5345bd12f06e946a1c28af0697` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`), filtered to binance.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2445494 | 2445312 | 2456576 |

## 2026-11-28 — #3850 TWAP limit-slice cleanup raises every family cap and the combined cap

A "Limit orders" TWAP left its unfilled slices resting after every end (stop,
finish, account disposal, nuke, restore). The fix ships in every venue's wasm:
the `CancelSlices` effect and its factory cancel with outcome reporting, the
persisted `limitSlices` (serde for the new slice row and the in-flight price),
the last-interval wait, and the user-facing text that names each resting slice
by side, size, price and id on a halt, refused restore or owner change. Every
family was measured above its ceiling. Rule-17 raise per `harness/CLAUDE.md`,
generated with `update-wasm-caps.mjs` from PR run 46141189328 (sealed source
`1237d15883933b717951f47b62f27a89a380ef27`, the merge of PR head
`43a13e75a76223ef98b2156f9298eb6f41f2e823` into master
`e634a269c97075990e69f7091ccba23d29833c9a`). The run's combined package was not
uploaded (its replay job was cancelled), so the combined cap is `nextWasmCap`
over the size its `combined consumers` job logged: `combined wasm 18092676
exceeds 18087936 bytes`.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2265471 | 2251776 | 2276352 |
| asterdex | 2415478 | 2409472 | 2425856 |
| backpack | 2239244 | 2236416 | 2249728 |
| binance | 2450230 | 2445312 | 2460672 |
| bingx | 2339437 | 2325504 | 2350080 |
| bitget | 2963684 | 2960384 | 2974720 |
| bitrue | 2071916 | 2059264 | 2082816 |
| bitunix | 2166935 | 2153472 | 2178048 |
| blofin | 2236710 | 2223104 | 2247680 |
| bybit | 2766070 | 2752512 | 2777088 |
| coinbase | 2504894 | 2497536 | 2515968 |
| cryptocom | 1974175 | 1966080 | 1984512 |
| grvt | 2203587 | 2191360 | 2213888 |
| hyperliquid | 2466068 | 2459648 | 2477056 |
| kraken | 2449746 | 2442240 | 2460672 |
| kucoin | 2028160 | 2016256 | 2038784 |
| kucoinspot | 2731247 | 2714624 | 2742272 |
| lighter | 2446404 | 2443264 | 2457600 |
| mexc | 2117474 | 2109440 | 2127872 |
| okx | 2236554 | 2233344 | 2247680 |
| orderly | 1933486 | 1928192 | 1944576 |
| paradex | 2477593 | 2465792 | 2488320 |
| phemex | 2287501 | 2284544 | 2297856 |
| polymarket | 1804934 | 1799168 | 1815552 |
| txflow | 2312861 | 2300928 | 2323456 |
| weex | 2194671 | 2181120 | 2205696 |
| woo | 2936683 | 2920448 | 2947072 |
| combined | 18092676 | 18087936 | 18103296 |

## 2026-11-28 — #3850 engine by-symbol cancel gate and shutdown cancel windows raise every family cap and the combined cap

Two further #3850 changes ship in every venue's wasm: the engine now refuses an
unanswered `CancelOrdersWithSymbols` NotSent before it takes an order lock
(`Venue::answers_cancel_with_symbols`, with per-venue overrides), and each TWAP
disposal or nuke bounds its slice cancels by its own shutdown window. Six
families and the combined package measured above their ceilings and every other
family sat within its 10 KiB reserve, so all are raised. Rule-17 raise per
`harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run
46189004522 (sealed source `dd3cbdc17ae8a1462b53078fc1785d02f82aff11`, the merge
of PR head `c7ef75e6bd2b45d6af20bdd0847dc95080419a55` into master
`71d871bf1bdb2533d7066cc68909ee8bd4ee8ac4`). The run's combined package was not
uploaded (its replay job failed on the same cap), so the combined cap is
`nextWasmCap` over the size its `combined consumers` job logged: `combined wasm
18111116 exceeds 18103296 bytes`.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2275900 | 2276352 | 2286592 |
| asterdex | 2426937 | 2425856 | 2438144 |
| backpack | 2249657 | 2249728 | 2259968 |
| binance | 2460314 | 2460672 | 2470912 |
| bingx | 2349803 | 2350080 | 2360320 |
| bitget | 2973447 | 2974720 | 2983936 |
| bitrue | 2082320 | 2082816 | 2093056 |
| bitunix | 2177316 | 2178048 | 2188288 |
| blofin | 2247030 | 2247680 | 2257920 |
| bybit | 2776201 | 2777088 | 2787328 |
| coinbase | 2515192 | 2515968 | 2526208 |
| cryptocom | 1984603 | 1984512 | 1995776 |
| grvt | 2213940 | 2213888 | 2225152 |
| hyperliquid | 2476191 | 2477056 | 2487296 |
| kraken | 2460187 | 2460672 | 2470912 |
| kucoin | 2038567 | 2038784 | 2049024 |
| kucoinspot | 2746890 | 2742272 | 2757632 |
| lighter | 2456776 | 2457600 | 2467840 |
| mexc | 2128329 | 2127872 | 2139136 |
| okx | 2246778 | 2247680 | 2257920 |
| orderly | 1943939 | 1944576 | 1954816 |
| paradex | 2487826 | 2488320 | 2498560 |
| phemex | 2297646 | 2297856 | 2308096 |
| polymarket | 1815271 | 1815552 | 1825792 |
| txflow | 2323123 | 2323456 | 2333696 |
| weex | 2205099 | 2205696 | 2215936 |
| woo | 2952590 | 2947072 | 2963456 |
| combined | 18111116 | 18103296 | 18121728 |

## 2026-11-28 — #3857 BingX limit-trigger refusal texts raise the bingx cap

#3857 splits BingX `amend`'s trigger refusal into two user-facing texts (a
limit trigger cannot be moved; a trigger's size cannot change), for
TEALSTREET-NEXT-EJ9. The bingx family measures 390 B over its ceiling (PR run
46181763459, job 141093078723, merge `ba8cfb0` of PR head
`f075309fb08dc3f0a55c6c0bc26358d04b145e55` into master
`112dd3d21a2bdaa35c3f3ee09d4704e3a3cff432`: "venue wasm 2325894 exceeds
2325504 bytes"). Rule-17 raise per `harness/CLAUDE.md`, at measured + 10 KiB
rounded up to a KiB, generated by `update-wasm-caps.mjs` from that run's sealed
`wasm-family-bingx` artifact.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2325894 | 2325504 | 2336768 |

## 2026-11-28 — #3855 merged with #3850 raises the bitget, kucoinspot and woo caps

The master merge into #3855 (`64713c62`, with master `99729b6f`, which carries
#3850's TWAP limit-slice cleanup and #3860) puts the chaser's lost-row cancels
and the TWAP's slice cleanup into one build. Their combined growth puts bitget,
kucoinspot and woo over the caps each PR raised alone; the bitgetusdc replay
measures the bitget family. Every other family passes under its current cap;
backpack keeps under 1 KB of reserve. Rule-17 raise per `harness/CLAUDE.md`,
generated with `update-wasm-caps.mjs` from PR run 46198815136 (sealed source
`5c91d8a39ac466e33c588f3e13af2af9fc4318ab`, the merge of PR head
`64713c62c081f83bfec0c2795a4de946c6236b63` into master
`99729b6fd13ad9276dae019baa8d80f4d5468ee7`), filtered to the families measured
above their ceiling.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 2984206 | 2983936 | 2995200 |
| kucoinspot | 2763400 | 2757632 | 2774016 |
| woo | 2969222 | 2963456 | 2979840 |

## 2026-11-28 — #3855 merged with #3850 raises the combined cap

The same merge also puts the combined package 5197 B over its ceiling (PR run
46200606787, job 141152197923, PR head
`5a0afe6fda195de933fea172b25af58a2dd8190d`: "combined wasm 18126925 exceeds
18121728 bytes", web and Node modules both 18126925 B, sha256 `bab867f3`). A
combined package over its cap is not retained as an artifact (the upload step
follows the budget check), so the measurement comes from that job's budget
report. Rule-17 raise per `harness/CLAUDE.md`, at measured + 10 KiB rounded up to
a KiB with `wasm-budget.mjs` `nextWasmCap`, the formula `update-wasm-caps.mjs`
applies.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18126925 | 18121728 | 18138112 |

## 2026-11-29 — #3859 lost-row cancels raise the bitget cap and the combined cap

#3859 (AGT-394) lets Binance, GRVT and Phemex cancel an order whose row a
snapshot dropped: the engine store keeps a bounded copy of each dropped open
row (`Store::lost_order`) and forgets it on any later news of the order, and
those three venues plan the cancel from it. The shared store code ships in
every venue's wasm. Only bitget (with its bitgetusdc alias) and the combined
package measured above their ceilings; every other family stays under its cap
with less than the 10 KiB reserve, which the master cap bot restores. Rule-17
raise per `harness/CLAUDE.md`, computed by `update-wasm-caps.mjs` from PR run
46201849133 (sealed source `86b4bbb1277ec81d9ae630e853e0462cba1358b9`, the
merge of PR head `503ebbbebf6cbcb17ca6218e0aed29ea5e8c0c60` into master
`99729b6fd13ad9276dae019baa8d80f4d5468ee7`), keeping only the over-cap
family. The run's combined package was not uploaded (its replay job failed on
the same cap), so the combined cap is `nextWasmCap` over the size its
`combined consumers` job (141156178368) logged: `combined wasm 18140701
exceeds 18121728 bytes`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 2984084 | 2983936 | 2995200 |
| combined | 18140701 | 18121728 | 18151424 |

## 2026-11-29 — #3877 minimum order-size refusal raises the woo cap and the combined cap

#3877 refuses, at engine command entry, an amend or a placement whose every
row is below its market's minimum (`engine/src/order_minimum.rs`). It also
adds the `Venue::display_name` and `Venue::order_minimum` hooks every venue
implements. The shared engine code ships in every venue's wasm. Only woo and
the combined package measured above their ceilings; every other family stays
under its cap with less than the 10 KiB reserve, which the master cap bot
restores. Rule-17 raise per `harness/CLAUDE.md`, computed by
`update-wasm-caps.mjs` from PR run 46243653940 (sealed source
`5362ee00124baf4b74c900584b5df28c9025266d`, the merge of PR head
`ed4c886fc9dd2916eca8fdff1d5580841e054485` into master
`f0b265e81846e6824e88671a944d6ab5e7163277`), keeping only the over-cap
family. The run's combined package was not uploaded (its replay job failed on
the same cap), so the combined cap is `nextWasmCap` over the size its
`combined consumers` job (141286327960) logged: `combined wasm 18181838
exceeds 18172928 bytes`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| woo | 2981323 | 2979840 | 2992128 |
| combined | 18181838 | 18172928 | 18192384 |

## 2026-11-29 — #3877 merged with master after #3871 raises the combined cap

The master merge `0046db5651a91fbc99556d356c945735c48eabd6` (master
`c4123577168e943ab6e2549a48368629de0a092c`, with #3871, #3843, #3880 and #3878)
adds the Binance futures `LOT_SIZE` minimum to #3877 and master's own growth.
Every family stays under its cap. The combined package measured above its
ceiling, so its cap is `nextWasmCap` over the size that PR run 46251061864's
`replay combined consumers` job (141309535909) logged for sealed merge
`e016e756a138f38ce99894a6fdb2028219fd62e8`: `combined wasm 18193247 exceeds
18192384 bytes`. The run uploaded no combined package.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18193247 | 18192384 | 18203648 |

## 2026-11-29 — #3877 merged with master after #3872 raises the apexomni, grvt, hyperliquid and combined caps

The master merge `1e42fe6b7f4100185a2280b780dc9157d5e68818` (master
`9c9f5a15249c836c6c391fb623d760f1247a2ac9`, with #3872) adds master's
`unknown_outcome_telemetry` hooks to #3877's `display_name`/`order_minimum`
venue hooks. apexomni, grvt, hyperliquid and the combined package measured above
their ceilings; every other family stays under its cap with less than the 10 KiB
reserve, which the master cap bot restores. Rule-17 raise per `harness/CLAUDE.md`,
computed by `update-wasm-caps.mjs` from PR run 46258528477 (sealed source
`e2fb0788fd5c1b75b543a3b49db36a8109e60384`), keeping only the over-cap families.
The run's combined package was not uploaded (its replay job failed on the same
cap), so the combined cap is `nextWasmCap` over the size its `combined consumers`
job (141333005576) logged: `combined wasm 18217056 exceeds 18214912 bytes`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2300996 | 2300928 | 2312192 |
| grvt | 2240232 | 2239488 | 2250752 |
| hyperliquid | 2502775 | 2501632 | 2513920 |
| combined | 18217056 | 18214912 | 18228224 |

## 2026-11-29 — #3877 merged with master after #3873 raises the backpack cap

The master merge `e52337bfa69a5074e8bac6cc07d78c485454c27c` (master
`adf4122f4690c4cb1b015de9da3b12cb620edc3d`, with #3873) adds master's Backpack `unknown_outcome_telemetry`
hook to #3877's `display_name` hook. Only backpack measured above its ceiling.
Every other family and the combined package stay under their caps; combined
measured 18222459 B against 18228224 B, a 5765 B reserve the master cap bot
restores. Rule-17 raise per `harness/CLAUDE.md`, computed by
`update-wasm-caps.mjs` from PR run 46263201746 (sealed source
`559bf8934ac9b15754a9f37fb1f00e4ec09062d2`), keeping only the over-cap family.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2275638 | 2275328 | 2286592 |

## 2026-11-29 — #3855 merged with #3859 and #3863 raises 24 family caps and the combined cap

The master merge into #3855 (`81ea15d1`) puts the chaser's lost-row cancels and
TWAP cleanup into one build with #3859's store-kept lost rows and, in the measured
PR merge, #3863's typed engine cancel reason. That shared engine growth puts every
family except bitget, kucoinspot and woo over its cap. Rule-17 raise per
`harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run 46212102308
(sealed source `9009325043e780a321181fc28f927b8c4e6e1573`, the merge of PR head
`81ea15d1ad51b2ffacb30dfac0e6cbffa0bd6642` into master
`421d3c391eea8bbbb1d85c9883f388aa208d0e40`), filtered to the families measured
above their ceiling. The run's combined package was not uploaded (its replay job
failed on the same cap), so the combined cap is `nextWasmCap` over the size its
`combined consumers` job (141188196600) logged: `combined wasm 18162514 exceeds
18151424 bytes`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2289683 | 2286592 | 2300928 |
| asterdex | 2445859 | 2438144 | 2456576 |
| backpack | 2264556 | 2259968 | 2275328 |
| binance | 2475713 | 2470912 | 2486272 |
| bingx | 2363499 | 2360320 | 2374656 |
| bitrue | 2096218 | 2093056 | 2107392 |
| bitunix | 2191621 | 2188288 | 2202624 |
| blofin | 2260802 | 2257920 | 2271232 |
| bybit | 2792132 | 2787328 | 2802688 |
| coinbase | 2530027 | 2526208 | 2540544 |
| cryptocom | 1996317 | 1995776 | 2007040 |
| grvt | 2228376 | 2225152 | 2239488 |
| hyperliquid | 2490856 | 2487296 | 2501632 |
| kraken | 2473229 | 2470912 | 2484224 |
| kucoin | 2050306 | 2049024 | 2061312 |
| lighter | 2468409 | 2467840 | 2479104 |
| mexc | 2143033 | 2139136 | 2153472 |
| okx | 2260117 | 2257920 | 2271232 |
| orderly | 1959055 | 1954816 | 1970176 |
| paradex | 2499679 | 2498560 | 2510848 |
| phemex | 2313671 | 2308096 | 2324480 |
| polymarket | 1827140 | 1825792 | 1838080 |
| txflow | 2334735 | 2333696 | 2345984 |
| weex | 2219863 | 2215936 | 2230272 |
| combined | 18162514 | 18151424 | 18172928 |

## 2026-11-29 — #3854 inverse unrealizedPnl units raise the bitget cap

#3854 (AGT-391) publishes inverse `unrealizedPnl` in USD with the coin amount
native; its shared engine/store growth takes the bitget family from 2994852 bytes
(master `02c8ff2352af`, Rust SDK run 46218813977, sealed `wasm-family-bitget`) to
2995737 bytes at its merge `92f3d8036de0` (run 46220317799), 537 bytes over the
cap. #3828 leaves it unchanged at master `16e06177b467`, where Rust SDK run
46221119946 fails `wasm family (bitget)` (job 141216117840) and both bitget replay
budgets: `venue wasm 2995737 exceeds 2995200 bytes`. A master family over its cap
uploads no artifact, so this rule-17 raise is `planWasmCaps` from
`update-wasm-caps.mjs` over that logged size; every other family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 2995737 | 2995200 | 3006464 |

## 2026-11-29 — #3867 chaser fill and refusal fixes raise the bitget cap

#3867 fixes two chaser order-path bugs (#3865, #3866):
- a split part seen finished at its placement answer has its fill applied
  before its row can drop;
- a refused stop cancel settles only on terminal evidence, with fills compared
  against the placement rounded to its placement-unit step (MEXC by contract).

bitget now measures 1333 B over its ceiling; every other family passes under
its current cap. Rule-17 raise per
`harness/CLAUDE.md`, generated with `update-wasm-caps.mjs` from PR run
46220459883 (sealed source `f571f5c9dc552649b8e4234c5afd466777136222`, the merge
of PR head `bb06332da6934a91949e3ff9f0c3caa3f8834350` into master
`92f3d8036de01b344c86b09a022c183e597f1723`), filtered to bitget.

| family | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 2996533 | 2995200 | 3007488 |

Merged after #3854's raise of the same family to 3006464 on master; the
larger of the two rule-17 targets, 3007488, is kept (caps are never lowered).

## 2026-11-29 — #3871 Unknown-outcome telemetry raises the combined cap

#3871 wires the engine-sealed Unknown telemetry hook into mexc, phemex, woo,
kraken (including Spot), coinbase and cryptocom. The combined package grows from
18162963 bytes (master `16e06177`/`f3a2add1`) to 18180719 bytes at PR head
`63bc73a22000`, where Rust SDK run 46242353202 fails `combined consumers` (job
141282190027): `combined wasm 18180719 exceeds 18172928 bytes`. A combined
package over its cap is not uploaded, so this rule-17 raise is `planWasmCaps`
from `update-wasm-caps.mjs` over that logged size; every family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18180719 | 18172928 | 18191360 |

## 2026-11-29 — #3871 merged with master raises the woo cap

After merging master `f0b265e8`, #3871's Rust SDK run 46244151038 (sealed source
`0d81b8706a10`, the merge of PR head `4c92309dd9c0` into that master) measures
the woo family at 2981005 bytes, over its 2979840-byte cap: `wasm family (woo)`
and `replay measurement (woo)` fail with `venue wasm 2981005 exceeds 2979840
bytes`. This rule-17 raise is generated by `update-wasm-caps.mjs` from that run's
sealed artifacts, filtered to the modules measured over their ceiling (only woo).
The same run measures the combined package at 18180719 bytes, which is unchanged
and within the 18191360-byte cap set above; that cap is already its rule-17
target. Every other family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| woo | 2981005 | 2979840 | 2992128 |

## 2026-11-29 — #3872 Unknown-outcome telemetry raises the combined cap

#3872 wires the engine-sealed Unknown telemetry hook into hyperliquid, lighter,
paradex, grvt and apexomni. The combined package grows from 18162963 bytes
(master `16e06177`/`f3a2add1`) to 18187484 bytes at PR head `ad675e53e0a1`, where
Rust SDK run 46237453302 fails `combined consumers` (job 141266879009):
`combined wasm 18187484 exceeds 18172928 bytes`. A combined package over its cap
is not uploaded, so this rule-17 raise is `planWasmCaps` from
`update-wasm-caps.mjs` over that logged size; every family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18187484 | 18172928 | 18198528 |

## 2026-11-29 — #3872 merged with master re-measures the combined cap

After merging master `f0b265e8`, #3872's Rust SDK run 46243940696 (sealed source
`730704f273ec`, the merge of PR head `68aebf9fbbf7` into that master) passes
`combined consumers` and uploads `replay-combined-package`, which measures
18188948 bytes, leaving 9580 bytes under the 18198528-byte cap set above. This
rule-17 raise is `planWasmCaps` from `update-wasm-caps.mjs` over that artifact's
size. No family measures over its ceiling in that run; every family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18188948 | 18198528 | 18199552 |

## 2026-11-29 — #3872 merged after #3871 raises the combined cap

With #3871 merged to master (`c4123577`), #3872's merge `cc095ebeb696` adds both
PRs' telemetry to one package. Rust SDK run 46250853911 at that head fails
`replay combined consumers` (job 141308927085): `combined wasm 18204574 exceeds
18199552 bytes`. A combined package over its cap is not uploaded, so this rule-17
raise is `planWasmCaps` from `update-wasm-caps.mjs` over that logged size; every
family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18204574 | 18199552 | 18214912 |

## 2026-11-29 — #3883 journal-only Unknown telemetry raises family and combined caps

#3883 adds the engine's journal-only `order.outcome_unknown` report. Merged with
master `adf4122f` (#3871, #3872 and #3873), its Rust SDK run 46263288647 (sealed
source `60bff49fc5e2`, the merge of PR head `9470c8536c08`, same tree) fails the
byte ceiling for backpack, grvt, hyperliquid (and so hyperliquidspot's replay)
and kucoinspot, and `combined consumers` (job 141348099223): `combined wasm
18233887 exceeds 18214912 bytes`. The family caps are `update-wasm-caps.mjs` over
that run's 27 `wasm-family-*` artifacts, which restores the 10 KiB reserve on
every measured family in one pass. A combined package over its cap is not
uploaded, so the combined raise is `planWasmCaps` over that logged size. No cap
is lowered; unmeasured families keep theirs.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 18233887 | 18214912 | 18244608 | **18244608** (+29696) | 10721 |
| apexomni | 2300638 | 2300928 | 2311168 | **2311168** (+10240) | 10530 |
| asterdex | 2454782 | 2456576 | 2465792 | **2465792** (+9216) | 11010 |
| backpack | 2275348 | 2275328 | 2286592 | **2286592** (+11264) | 11244 |
| binance | 2480752 | 2486272 | 2491392 | **2491392** (+5120) | 10640 |
| bingx | 2366334 | 2374656 | 2376704 | **2376704** (+2048) | 10370 |
| bitget | 3003570 | 3007488 | 3014656 | **3014656** (+7168) | 11086 |
| bitrue | 2101548 | 2107392 | 2112512 | **2112512** (+5120) | 10964 |
| bitunix | 2196758 | 2202624 | 2207744 | **2207744** (+5120) | 10986 |
| blofin | 2266041 | 2271232 | 2276352 | **2276352** (+5120) | 10311 |
| bybit | 2798544 | 2802688 | 2808832 | **2808832** (+6144) | 10288 |
| coinbase | 2539800 | 2540544 | 2550784 | **2550784** (+10240) | 10984 |
| cryptocom | 2004749 | 2007040 | 2015232 | **2015232** (+8192) | 10483 |
| grvt | 2239863 | 2239488 | 2250752 | **2250752** (+11264) | 10889 |
| hyperliquid | 2502302 | 2501632 | 2512896 | **2512896** (+11264) | 10594 |
| kraken | 2481746 | 2484224 | 2492416 | **2492416** (+8192) | 10670 |
| kucoin | 2055457 | 2061312 | 2066432 | **2066432** (+5120) | 10975 |
| kucoinspot | 2776304 | 2774016 | 2787328 | **2787328** (+13312) | 11024 |
| lighter | 2473726 | 2479104 | 2484224 | **2484224** (+5120) | 10498 |
| mexc | 2150740 | 2153472 | 2161664 | **2161664** (+8192) | 10924 |
| okx | 2266079 | 2271232 | 2276352 | **2276352** (+5120) | 10273 |
| orderly | 1964017 | 1970176 | 1974272 | **1974272** (+4096) | 10255 |
| paradex | 2509169 | 2510848 | 2520064 | **2520064** (+9216) | 10895 |
| phemex | 2319654 | 2324480 | 2330624 | **2330624** (+6144) | 10970 |
| polymarket | 1832650 | 1838080 | 1843200 | **1843200** (+5120) | 10550 |
| txflow | 2343138 | 2345984 | 2354176 | **2354176** (+8192) | 11038 |
| weex | 2224942 | 2230272 | 2235392 | **2235392** (+5120) | 10450 |
| woo | 2986569 | 2992128 | 2997248 | **2997248** (+5120) | 10679 |

## 2026-11-29 — #3883 merged after #3877 raises the combined cap

With #3877 merged to master (`625f59ca`), #3883's merge `68a563f10271` (sealed
source `f1c9c912c2eb`, same tree) adds both PRs' code to one package. Rust SDK run
46272856529 fails `combined consumers` (job 141377791500) and `replay combined
consumers` (job 141377791360): `combined wasm 18249067 exceeds 18244608 bytes`. A
combined package over its cap is not uploaded, so this rule-17 raise is
`planWasmCaps` from `update-wasm-caps.mjs` over that logged size. No family
measures over its ceiling in that run's 27 `wasm-family-*` artifacts; every
family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18249067 | 18244608 | 18259968 |

## 2026-11-30 — master `3a686309` restores the 10 KiB reserve on every family

The `WASM caps` bot measured master but pushed nothing: `bot/wasm-caps` (#3737)
already carried caps at least as high, on a master base it now conflicts with, so
all 27 family caps sat under the 10 KiB reserve and small PRs each needed their
own caps commit. This raise is `update-wasm-caps.mjs` (`planWasmCaps`) over Rust
SDK run 46282489347 at master `3a686309f1b9`: its 27 `wasm-family-*` artifacts and
`replay-combined-package`. Every cap covers #3737's. The combined cap keeps its
reserve and is unchanged; no cap is lowered.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 18249082 | 18259968 | 18259968 | 18259968 | 10886 |
| apexomni | 2304462 | 2312192 | 2315264 | **2315264** (+3072) | 10802 |
| asterdex | 2458687 | 2465792 | 2469888 | **2469888** (+4096) | 11201 |
| backpack | 2279189 | 2286592 | 2289664 | **2289664** (+3072) | 10475 |
| binance | 2485345 | 2491392 | 2496512 | **2496512** (+5120) | 11167 |
| bingx | 2370176 | 2376704 | 2380800 | **2380800** (+4096) | 10624 |
| bitget | 3008458 | 3014656 | 3018752 | **3018752** (+4096) | 10294 |
| bitrue | 2103820 | 2112512 | 2114560 | **2114560** (+2048) | 10740 |
| bitunix | 2199025 | 2207744 | 2209792 | **2209792** (+2048) | 10767 |
| blofin | 2268523 | 2276352 | 2279424 | **2279424** (+3072) | 10901 |
| bybit | 2801262 | 2808832 | 2811904 | **2811904** (+3072) | 10642 |
| coinbase | 2543768 | 2550784 | 2554880 | **2554880** (+4096) | 11112 |
| cryptocom | 2008669 | 2015232 | 2019328 | **2019328** (+4096) | 10659 |
| grvt | 2243789 | 2250752 | 2254848 | **2254848** (+4096) | 11059 |
| hyperliquid | 2506278 | 2513920 | 2516992 | **2516992** (+3072) | 10714 |
| kraken | 2485881 | 2492416 | 2496512 | **2496512** (+4096) | 10631 |
| kucoin | 2060396 | 2066432 | 2071552 | **2071552** (+5120) | 11156 |
| kucoinspot | 2780271 | 2787328 | 2791424 | **2791424** (+4096) | 11153 |
| lighter | 2477815 | 2484224 | 2488320 | **2488320** (+4096) | 10505 |
| mexc | 2154746 | 2161664 | 2165760 | **2165760** (+4096) | 11014 |
| okx | 2268583 | 2276352 | 2279424 | **2279424** (+3072) | 10841 |
| orderly | 1967824 | 1974272 | 1978368 | **1978368** (+4096) | 10544 |
| paradex | 2513020 | 2520064 | 2524160 | **2524160** (+4096) | 11140 |
| phemex | 2323478 | 2330624 | 2334720 | **2334720** (+4096) | 11242 |
| polymarket | 1836683 | 1843200 | 1847296 | **1847296** (+4096) | 10613 |
| txflow | 2347106 | 2354176 | 2358272 | **2358272** (+4096) | 11166 |
| weex | 2228777 | 2235392 | 2239488 | **2239488** (+4096) | 10711 |
| woo | 2990775 | 2997248 | 3001344 | **3001344** (+4096) | 10569 |

## 2026-11-30 — #3912 AsterDEX V3 native modify raises the combined cap

#3912 amends AsterDEX V3 limit orders with one native `PUT /fapi/v3/order`
instead of cancel-then-replace (Sentry TEALSTREET-NEXT-ENF). At PR head
`4496e411`, Rust SDK run 46403189874 fails `combined consumers` (job
141795470379): `combined wasm 18260575 exceeds 18259968 bytes`. Later commits
on the branch change tests and harness inputs only. A combined package over its
cap is not uploaded, so this rule-17 raise applies the `nextWasmCap` rule to
that logged size. Every family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18260575 | 18259968 | 18271232 |

## 2026-11-30 — #3921 Hyperliquid native modify raises the hyperliquid and combined caps

#3921 amends a passive Hyperliquid limit with one native `batchModify` instead of
cancel-then-replace (TEAL-33). At PR head `198c5438`, Rust SDK run 46494650631
fails `wasm family (hyperliquid)` (job 142117474039) and both Hyperliquid replay
measurements: `venue wasm 2519353 exceeds 2516992 bytes`. `combined consumers`
(job 142117473766) fails with `combined wasm 18275160 exceeds 18271232 bytes`.
The hyperliquid family itself grew, so its cap rises; every other family keeps
its cap. On a PR, an over-cap `wasm-family-*` artifact is still uploaded after a
byte-ceiling failure, while an over-cap combined package is not; this rule-17
raise applies the `nextWasmCap` rule to the logged sizes of both. The follow-up `992837bc` adds one
post-only refusal and is covered by the reserve.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| hyperliquid | 2519353 | 2516992 | 2530304 |
| combined | 18275160 | 18271232 | 18285568 |

## 2026-12-01 — #3914 Binance native modify raises the binance and combined caps

#3914 amends USD-M and COIN-M limit orders with one native `PUT /fapi/v1/order` /
`PUT /dapi/v1/order` instead of cancel-then-replace (TEAL-30), and maps every
documented modify refusal. At PR head `afd0bf5b`, Rust SDK run 46527936204 fails
`wasm family (binance)` (job 142234734022) and the five Binance replay measurements:
`venue wasm 2497281 exceeds 2496512 bytes` (web and Node modules both 2497281 B in
the retained PR artifact). `replay combined consumers` (job 142234734058) fails with
`combined wasm 18288944 exceeds 18285568 bytes`. The binance family itself grew, so
its cap rises; every other family keeps its cap. This rule-17 raise applies the
`nextWasmCap` rule to the logged sizes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2497281 | 2496512 | 2507776 |
| combined | 18288944 | 18285568 | 18299904 |

## 2026-12-01 — #3926 BingX cancelReplace reporting raises the combined cap

#3926 keeps a BingX swap limit that `cancelReplace` cancelled without a replacement
from being reported as moved (TEAL-32). After its master merge `a0063dd0`, Rust SDK
run 46604833949 fails `combined consumers` (job 142496112070) with
`combined wasm 18300251 exceeds 18299904 bytes`; the bingx family fits its cap.
Rule 17 gives ceil((18300251 + 10 KiB) / 1 KiB) KiB = 18311168.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18300251 | 18299904 | 18311168 |

## 2026-12-01 — #3923 Hyperliquid client-ID hold raises the combined cap

#3923 holds a Hyperliquid caller client ID from send until a terminal frame, a
proven refusal or the record's expiry (TEAL-48). At PR head `1843d613`, Rust SDK
run 46558650430 fails `replay combined consumers` (job 142341138735):
`combined wasm 18286479 exceeds 18285568 bytes`. `wasm family (hyperliquid)`
passed under its cap, so every family keeps its cap. An over-cap combined
package is not uploaded, so this rule-17 raise applies the `nextWasmCap` rule
to the logged size.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18286479 | 18285568 | 18296832 |

Merged with master after #3914, whose 18299904-byte combined cap already
exceeds this raise; the combined cap stays at master's value.

## 2026-12-01 — #3923 merged with master raises the combined cap

At #3923 head `b465fa8d` (master merged in, with #3906 also on master at run
time), Rust SDK run 46612104090 fails `replay combined consumers` (job
142520623189): `combined wasm 18306056 exceeds 18299904 bytes`. This rule-17
raise applies the `nextWasmCap` rule to that logged size. Every family keeps
its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18306056 | 18299904 | 18317312 |

Merged again with master after #3926, whose 18311168-byte combined cap is below
this raise; the combined cap stays at 18317312.

## 2026-12-01 — #3947 BingX price-band pre-check raises the combined cap

#3947 refuses a BingX limit outside the venue's price band before sending it
(TEAL-51). At head `898ca6b0` (master merged in, including #3923), Rust SDK run
46664535032 fails `combined consumers` (job 142703673892) and `replay combined
consumers` (job 142703673552) with `combined wasm 18325701 exceeds 18317312 bytes`;
no family cap is exceeded. Rule 17 gives ceil((18325701 + 10 KiB) / 1 KiB) KiB =
18336768.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18325701 | 18317312 | 18336768 |

## 2026-12-01 — #3947 BingX limit price band raises the bingx cap

#3947 refuses a BingX swap LIMIT price move outside the `tradingRules` band before
anything is cancelled (TEAL-51): a cached band, one-shot unsigned public reads and
a final-Claim re-check. At `9e05b1e5`, Rust SDK run 46655614197 fails
`wasm family (bingx)` (job 142671972129) and `replay measurement (bingx)` at
2390533 B over the 2383872 B cap. The release re-check added at `832ef6b9` measures
2392276 B locally (pinned build.sh, binaryen 132, web = node). Rule 17 gives
ceil((2392276 + 10 KiB) / 1 KiB) KiB = 2403328.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2392276 | 2383872 | 2403328 |

## 2026-12-01 — #3946 Binance PERCENT_PRICE pre-check, merged with master, raises the combined cap

At #3946's master merge `efa6ced4`, which carries master `bba52d25` with #3947 BingX,
#3952 BloFin and #3954 Phemex, Rust SDK run 46718918930 fails `replay combined
consumers` (job 142900013651) with `combined wasm 18358875 exceeds 18341888 bytes`;
no family cap is exceeded. Rule 17 gives ceil((18358875 + 10 KiB) / 1 KiB) KiB =
18369536.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18358875 | 18336768 | 18369536 |

## 2026-12-01 — rule-17 reserve restored for four families (folded from bot #3950)

The wasm-caps bot (#3950) measured these families on master `d92e9d7e`, Rust SDK
run 46703910070 (WASM caps run 46709914938), from the sealed family artifacts
(largest of web and Node module). Each module now sits within 10 KiB of its cap,
so rule 17 raises it to ceil((measured + 10 KiB) / 1 KiB) KiB. The bot PR could not
go green (each rebuild starts at attempt 2), so the raises land here and #3950
closes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| asterdex | 2467876 | 2478080 | 2479104 |
| bybit | 2804493 | 2812928 | 2814976 |
| hyperliquid | 2527795 | 2531328 | 2538496 |
| kucoin | 2063389 | 2073600 | 2074624 |

## 2026-12-01 — rule-17 reserve restored for phemex (from bot #3966)

#3954's Phemex native replace leaves the phemex family within 10 KiB of its cap.
The sealed `wasm-family-phemex` artifact measures 2332673 B on master `bba52d25`
(Rust SDK run 46718426425, which the wasm-caps bot used for #3966) and again on master
`6591e1fc` (run 46722124761). Rule 17 gives ceil((2332673 + 10 KiB) / 1 KiB) KiB =
2343936. #3966's other values are already met by master after #3961, so this raise
lands alone and #3966 closes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| phemex | 2332673 | 2336768 | 2343936 |

## 2026-12-01 — #3946 Binance PERCENT_PRICE pre-check raises the binance and combined caps

#3946 refuses a PM or Spot limit amend that would break PERCENT_PRICE before its cancel
(TEAL-30), including Spot's unsigned reference-price read. At PR head `11c0b55b`, Rust SDK
run 46657936583 fails `wasm family (binance)` (job 142680812785) with
`venue wasm 2515563 exceeds 2508800 bytes`, and `replay combined consumers`
(job 142680812971) with `combined wasm 18320336 exceeds 18311168 bytes`. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB for each; every other family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2515563 | 2508800 | 2526208 |
| combined | 18320336 | 18311168 | 18330624 |

Merged with master after #3923, whose 18317312-byte combined cap is below this
raise; the combined cap stays at 18330624 pending the merged tree's measurement.

## 2026-12-01 — #3946 merged with master raises the combined cap

At #3946 head `8ed51ce0` (master merged in at `ec87181c`, carrying #3923), Rust SDK run
46668712263 fails `replay combined consumers` (job 142718858732):
`combined wasm 18331316 exceeds 18330624 bytes`. `wasm family (binance)` passes under
its cap. Rule 17 gives ceil((18331316 + 10 KiB) / 1 KiB) KiB = 18341888; every family
keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18331316 | 18330624 | 18341888 |

## 2026-12-01 — #3959 MEXC limit amend band read raises the combined cap

#3959 reads MEXC's live limit-price band before an amend's cancel and refuses a
replacement past it (TEAL-29). At head `0d600772`, Rust SDK run 46727835848 fails
`combined consumers` (job 142932304978) and `replay combined consumers` (job
142932304847) with `combined wasm 18347729 exceeds 18336768 bytes`; no family cap
is exceeded. Rule 17 gives ceil((18347729 + 10 KiB) / 1 KiB) KiB = 18358272.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18347729 | 18336768 | 18358272 |

## 2026-12-01 — rule-17 reserve restored for coinbase (from bot #3973)

#3940's Coinbase drb label window leaves the coinbase family within 10 KiB of its
cap. The sealed `wasm-family-coinbase` artifact measures 2546659 B on master
`24777398` (Rust SDK run 46737318042, which the wasm-caps bot used for #3973).
Rule 17 gives ceil((2546659 + 10 KiB) / 1 KiB) KiB = 2556928. The bot PR cannot go
green (its rebuilds start at attempt 2), so the raise lands here. #3973's later
binance value is covered by #3946's 2526208.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| coinbase | 2546659 | 2554880 | 2556928 |

## 2026-12-01 — rule-17 reserve restored for combined and binance (from bot #3982)

#3946's Binance percent-price amend leaves the combined package and the binance
family within 10 KiB of their caps on master `4344f57f` (Rust SDK run
46754115786, which the wasm-caps bot used for #3982). The combined consumers job
measures 18362094 B, and the sealed `wasm-family-binance` artifact measures
2520520 B. Rule 17 gives ceil((18362094 + 10 KiB) / 1 KiB) KiB = 18372608 and
ceil((2520520 + 10 KiB) / 1 KiB) KiB = 2531328. The bot PR cannot go green, so
the raise lands here as the master baseline. Open PRs raise above it only by
their own growth.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18362094 | 18369536 | 18372608 |
| binance | 2520520 | 2526208 | 2531328 |

## 2026-12-01 — rule-17 reserve restored for combined and asterdex (from bot #3984)

#3972's AsterDEX liquidation order type grows the asterdex family and the
combined package on master `8557778a` (Rust SDK run 46756725008, which the
wasm-caps bot used for #3984). The combined consumers job measures 18363173 B,
and the sealed `wasm-family-asterdex` artifact measures 2469232 B. Rule 17 gives
ceil((18363173 + 10 KiB) / 1 KiB) KiB = 18373632 and
ceil((2469232 + 10 KiB) / 1 KiB) KiB = 2480128. Binance (2520520 B) and coinbase
(2546659 B) measure the same as before, so their caps stay put.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18363173 | 18372608 | 18373632 |
| asterdex | 2469232 | 2479104 | 2480128 |

## 2026-12-01 — #3953 raises the OKX family cap

At #3953 head `5d8c7068`, Rust SDK run 46719604556 fails `wasm family (okx)`
(job 142902550935) and `replay measurement (okx)` (job 142902551625):
`venue wasm 2289555 exceeds 2282496 bytes`. The growth is the TEAL-19
entry-cancel TP/SL cascade: bracket link sealing, entry and leg read-backs
and their diagnostics. This rule-17 raise applies `nextWasmCap` to that
logged size. Every other family and the combined cap keep theirs.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| okx | 2289555 | 2282496 | 2299904 |

## 2026-12-02 — #3953 raises the combined cap

At #3953 head `755df32a` (master `4344f57f` merged in at `919fa955`), Rust SDK run
46765131128 fails `combined consumers` (job 143064926550) and `replay combined
consumers` (job 143064926562) with `combined wasm 18391254 exceeds 18369536 bytes`;
`required coverage` fails only because of them, and no family cap is exceeded. The
growth is the TEAL-19 OKX entry-cancel TP/SL cascade and its fail-closed checks.
Rule 17 gives ceil((18391254 + 10 KiB) / 1 KiB) KiB = 18402304. To be re-checked
against #3974's 18373632 baseline if that lands first.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18391254 | 18369536 | 18402304 |

## 2026-12-02 — #3964 raises the BingX family and combined caps

At #3964 head `63bab11d` (master merged in; PR merge ref `76f62b9d`), Rust SDK run
46735942478 fails `wasm family (bingx)` (job 142961475574) and `replay measurement
(bingx)` (job 142961476673) with `venue wasm 2421637 exceeds 2403328 bytes`, and
`replay combined consumers` (job 142961474546) and `combined consumers` (job
142961474727) with `combined wasm 18383721 exceeds 18369536 bytes`. The growth is
the TEAL-179 BingX entry-cancel TP/SL cascade (bracket links, cascade reads and leg
cancels, and their diagnostics), plus #3953's OKX cascade carried by this stacked
branch. The bingx row comes from `update-wasm-caps.mjs` on the sealed
`wasm-family-bingx` artifact (web and Node both 2421637 B); the combined package was
not uploaded, so its row applies `nextWasmCap` to the logged size. Every other
family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2421637 | 2403328 | 2432000 |
| combined | 18383721 | 18369536 | 18394112 |

## 2026-12-02 — #3964 carried onto #3953 raises the combined cap

At #3964 head `b28e69bf` (#3953 `b6705f99` merged in at `3a3738b6`), Rust SDK run
46773608512 fails `combined consumers` (job 143094342772) and `replay combined
consumers` (job 143094342831) with `combined wasm 18427386 exceeds 18402304 bytes`;
`required coverage` fails only because of them, and the bingx and okx family jobs
pass. The growth is the TEAL-179 BingX cascade on top of #3953's OKX cascade, whose
own raise set 18402304. Rule 17 gives ceil((18427386 + 10 KiB) / 1 KiB) KiB =
18438144. To be re-checked against the baseline once #3974 and #3953 land.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18427386 | 18402304 | 18438144 |

## 2026-12-02 — rule-17 reserve restored for combined and mexc (from bot #3995)

#3959's MEXC limit-amend band read grows the mexc family and the combined package
on master `be391772` (Rust SDK run 46773897715, which the wasm-caps bot used for
#3995). The combined consumers job (143094955021) measures 18364636 B, and the
sealed `wasm-family-mexc` artifact measures 2162211 B. Rule 17 gives
ceil((18364636 + 10 KiB) / 1 KiB) KiB = 18375680 and
ceil((2162211 + 10 KiB) / 1 KiB) KiB = 2172928.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18364636 | 18373632 | 18375680 |
| mexc | 2162211 | 2165760 | 2172928 |

## 2026-12-02 — rule-17 reserve restored across 16 families and combined (from bot #4000)

#3931's engine ORDER_GONE classification and #3986's exec catalog grow most families by about 1 KiB on
master `b17061be` (Rust SDK run 46782681793, which the wasm-caps bot used for #4000). The combined
consumers job (143125368630) measures 18367082 B; each family is the largest sealed
`safe_cex_wasm_bg.wasm` in its `wasm-family-<venue>` artifact. Rule 17 gives the caps below.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| apexomni | 2307393 | 2317312 | 2318336 |
| binance | 2521183 | 2531328 | 2532352 |
| bitget | 3014007 | 3023872 | 3024896 |
| bitrue | 2104870 | 2114560 | 2115584 |
| bitunix | 2200017 | 2209792 | 2210816 |
| blofin | 2273321 | 2283520 | 2284544 |
| bybit | 2805152 | 2814976 | 2816000 |
| coinbase | 2547117 | 2556928 | 2557952 |
| grvt | 2247896 | 2257920 | 2258944 |
| hyperliquid | 2528432 | 2538496 | 2539520 |
| kucoinspot | 2781322 | 2791424 | 2792448 |
| lighter | 2479323 | 2489344 | 2490368 |
| mexc | 2162781 | 2172928 | 2173952 |
| okx | 2272895 | 2282496 | 2283520 |
| paradex | 2516084 | 2526208 | 2527232 |
| txflow | 2348057 | 2358272 | 2359296 |
| combined | 18367082 | 18375680 | 18377728 |

## 2026-12-02 — #3994 raises the WOO family and combined caps

At #3994 head `d724c841` (master `4ac77af6` merged in), Rust SDK run 46793578289 fails
`wasm family (woo)` (job 143162566809) and `replay measurement (woo)` (job 143162567840)
with `venue wasm 3033281 exceeds 3005440 bytes`, and `combined consumers` (job
143162566761) and `replay combined consumers` (job 143162566811) with `combined wasm
18427489 exceeds 18402304 bytes`. The growth is the TEAL-182 WOO entry-cancel TP/SL
cascade only: against master `4ac77af6` (run 46793377692) the woo family grows from
2994726 B (+38555 B) and combined from 18395187 B (job 143161953734, +32302 B). This
rule-17 raise applies `nextWasmCap` to those logged sizes; every other family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| woo | 3033281 | 3005440 | 3044352 |
| combined | 18427489 | 18402304 | 18438144 |

## 2026-12-02 — #3994, after #3964 merged, re-raises the combined cap

#3964 and #3994 each raised combined to 18438144 from their own measurements. At #3994
head `6f76f877` (master `95fb7352` merged in, caps taken as max of both sides), Rust SDK
run 46804620474 fails `replay combined consumers` (job 143199932607) with `combined wasm
18463849 exceeds 18438144 bytes`; `wasm family (woo)` passes under 3044352. Master
`95fb7352` measures combined 18431757 B (run 46803693886, job 143196917779), so the
growth still remaining over master is this PR's own +32092 B. Rule 17 applies
`nextWasmCap` to the logged size; no family cap changes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18463849 | 18438144 | 18475008 |

## 2026-12-02 — #4007 raises the OKX family and combined caps (TEAL-185)

At #4007 head `ab312dfc` (TEAL-185), Rust SDK run 46797325275 fails `wasm family
(okx)` (job 143175211414) and `replay measurement (okx)` (job 143175212723) with
`venue wasm 2302606 exceeds 2299904 bytes`, and `replay combined consumers` (job
143175211471) with `combined wasm 18404095 exceeds 18402304 bytes`. The growth is
the OKX split-entry TP/SL cascade: lot-indexed bracket links, sibling-lot read-backs
and the unlinked-lot marker. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| okx | 2302606 | 2299904 | 2313216 |
| combined | 18404095 | 18402304 | 18414592 |

## 2026-12-02 — #4007 after master raises the combined cap again

At #4007 head `a91a9f61` (master merged in, carrying #3964's 18438144), Rust SDK run
46805996466 fails `combined consumers` (job 143204943166) and `replay combined
consumers` (job 143204943125) with `combined wasm 18440288 exceeds 18438144 bytes`;
`wasm family (okx)` passes under its TEAL-185 cap. The remaining growth is the
TEAL-185 OKX split-entry cascade on top of master's BingX cascade. Rule 17 gives
ceil((18440288 + 10 KiB) / 1 KiB) KiB = 18451456.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18440288 | 18438144 | 18451456 |

## 2026-12-02 — #4017 raises the combined cap (TEAL-209)

At #4017 head `50d83767` (merge ref `9537100d` with master), Rust SDK run 46866621360
fails `combined consumers` (job 143411020337) and `replay combined consumers` (job
143411020036) with `combined wasm 18475325 exceeds 18475008 bytes`. Master `f9c5d784`
alone measures 18472676 (run 46865394601, job 143406131099), so this PR's own growth
is 2649 B: the `POST_ONLY_REFUSED` reason mapped across nine venues. Rule 17 gives
ceil((18475325 + 10 KiB) / 1 KiB) KiB = 18486272.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18475325 | 18475008 | 18486272 |

## 2026-12-02 — #4021 raises the combined cap (TEAL-216)

At #4021 head `e5b93510`, Rust SDK run 46869195748 fails `replay combined consumers`
(job 143419893687) with `combined wasm 18478712 exceeds 18475008 bytes`. Master
`f9c5d784` alone measures 18472676 (run 46865394601, job 143406131099), so this PR's
own growth is 6036 B: the BloFin proven-amend row update and its amend fence. Rule 17
gives ceil((18478712 + 10 KiB) / 1 KiB) KiB = 18489344.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18478712 | 18475008 | 18489344 |

## 2026-12-02 — #4008 raises the BingX family cap

At #4008 head `25ffda463` (PR merge ref), Rust SDK run 46798660100 fails `wasm
family (bingx)` (job 143179795238) and `replay measurement (bingx)`: the sealed
`wasm-family-bingx` artifact measures 2435745 B (web and Node), over 2432000. #3964's
own head `195423c41` measures 2426767 B in run 46796060854, so this PR's growth is
8978 B: TEAL-196's open-orders read for entries with no known client ID (the probe,
its row reader and its notes). The seal binds the merge ref's tree, so
`update-wasm-caps.mjs` refuses HEAD; the row applies `nextWasmCap` to the sealed
size. Every other cap is unchanged.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2435745 | 2432000 | 2446336 |

## 2026-12-02 — #4008 raises the combined cap

At #4008 head `47af04c01` (PR merge ref), Rust SDK run 46799644375 fails `combined
consumers` (job 143183523435) and `replay combined consumers` (job 143183523290) with
`combined wasm 18440887 exceeds 18438144 bytes`. #3964's own head measures 18430656 B,
so this PR adds 10231 B: TEAL-196's open-orders read for entries with no known client
ID. The combined package carries no seal, so the row applies `nextWasmCap` to the
logged size. Every other cap is unchanged.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18440887 | 18438144 | 18451456 |

## 2026-12-02 — #4008 after master raises the combined cap

At #4008 head `0f82120b` (master `f9c5d784` merged in), Rust SDK run 46865434741 fails
`combined consumers` (job 143406271581) with `combined wasm 18481787 exceeds
18475008 bytes`. Master `f9c5d784` alone measures 18472676 (run 46865394601, job
143406131099), so this PR's own growth is 9111 B: the BingX entry-cancel read-back
for entries without a known client ID. Rule 17 gives
ceil((18481787 + 10 KiB) / 1 KiB) KiB = 18492416.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18481787 | 18475008 | 18492416 |

## 2026-12-02 — rule-17 reserve restored for five families and combined (bot #4014, folded to master 00a46feb)

Rust SDK run 46899043198 at `99a7c81e` measured blofin 2279908, kraken 2487556,
hyperliquid 2529491, woo 3034264 and okx 2307717 B, each short of the 10 KiB reserve.
Master `00a46feb` (#4008 merged) then measured combined 18494919 B in run 46900713205
(replay combined consumers, over its 18492416 cap). Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| blofin | 2279908 | 2284544 | 2290688 |
| kraken | 2487556 | 2497536 | 2498560 |
| hyperliquid | 2529491 | 2539520 | 2540544 |
| woo | 3034264 | 3044352 | 3045376 |
| okx | 2307717 | 2313216 | 2318336 |
| combined | 18494919 | 18492416 | 18505728 |

## 2026-12-01 — #3981 raises the Backpack family cap

At #3981 head `dc3206bc`, Rust SDK run 46764178662 fails `wasm family (backpack)`
(job 143061358574) and `replay measurement (backpack)` (job 143061359212) with
`venue wasm 2312798 exceeds 2290688 bytes`. The growth is the TEAL-180
entry-cancel TP/SL cascade: bracket links, the entry and leg read-backs, lenient
reply rows and their diagnostics. Rule 17 gives ceil((2312798 + 10 KiB) / 1 KiB)
KiB = 2323456; every other family keeps its cap.

The same run's `replay combined consumers` (job 143061357812) measured 18415614
bytes against 18369536. That figure includes #3953's OKX growth, which #3953 raises
itself, so the combined cap is not raised here: it is sized from a CI run after
#3953 and #3974 land and master is merged, counting only #3981's growth.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2312798 | 2290688 | 2323456 |

## 2026-12-03 — #3981 raises the combined cap

At #3981 head `d21c4a62` (master `15785d7f` merged), Rust SDK run 47024055051
fails `combined consumers` (job 143973461173) and `replay combined consumers`
(job 143973461203) with `combined wasm 18530573 exceeds 18505728 bytes`. #3953
and #3974 have landed, so the growth is #3981's TEAL-180 Backpack cascade alone.
Rule 17 gives ceil((18530573 + 10 KiB) / 1 KiB) KiB = 18541568; every family
keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18530573 | 18505728 | 18541568 |

## 2026-12-03 — master combined cap restored at `dc565d7b`

Master `dc565d7b` (#4035 merged) fails `combined consumers` (job 144042550454) and
`replay combined consumers` (job 144042550536) in Rust SDK run 47044800175 with
`combined wasm 18545990 exceeds 18541568 bytes`, so no beta wasm release exists for it.
The growth comes from the PRs merged since the last passing master. Rule 17 gives
ceil((18545990 + 10 KiB) / 1 KiB) KiB = 18556928; every family keeps its cap. Open PRs
carrying their own combined raise merge master and re-measure against this value.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18545990 | 18541568 | 18556928 |

## 2026-12-03 — #4039 raises the WOO family cap

At #4039 head `2f5650a8`, Rust SDK run 47064902903 fails `wasm family (woo)` (job
144110453585) and `replay measurement (woo)` (job 144110454239) with
`venue wasm 3045393 exceeds 3045376 bytes`. The growth is TEAL-249's trailing-stop
fresh read and edit (`GET` then `PUT /v3/algo/order/{id}`). Combined consumers pass, so
combined keeps its cap. Rule 17 gives ceil((3045393 + 10 KiB) / 1 KiB) KiB = 3056640.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| woo | 3045393 | 3045376 | 3056640 |

## 2026-12-03 — #4073 restores the master combined cap at `242fd0f1`

Merged PRs each fit the previous headroom but together exceed it. Master Rust SDK runs fail
`combined consumers` from `82c320e8` (18565686) through `e3a99c86` (job 144358567971,
18571234). Without the combined package, the WASM caps and beta wasm release runs cannot
download `replay-combined-package`. #4054 then merged with its own cap (18573312). At #4073
head `87b90574` (master `242fd0f1` plus this PR), `combined consumers` measures 18577572
(job 144383728629), and every venue family passes. Rule 17 gives
ceil((18577572 + 10 KiB) / 1 KiB) KiB = 18588672.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18577572 | 18573312 | 18588672 |

## 2026-12-03 — #4070 raises the combined cap

At #4070 head `c8bd563a` (merged onto master `78f64546`), Rust SDK run 47124519704
fails `combined consumers` (job 144318676329) and `replay combined consumers` (job
144318676188) with `combined wasm 18581797 exceeds 18562048 bytes`. Master `78f64546`
alone measures 18561815 in its own run 47123560729 (jobs 144314861647 and
144314861587), so all 19982 B of growth is #4070's TEAL-302 lost-order copy
retention in `engine/src/store.rs`; master contributes none. Every family job passes
and keeps its cap. Rule 17 gives ceil((18581797 + 10 KiB) / 1 KiB) KiB = 18592768.

Re-measured at head `0e52d75a` merged onto master `df48f8ce`: 18590862 B against
master's own 18570866 (run 47132091147, job 144345416335), so #4070 grows combined
by 19996 B.

Re-measured at head `57e02a2b` (TEAL-307 added) merged onto master `242fd0f1`: Rust SDK
run 47152602047, `combined consumers` job 144419031036 measures 18597881 B. Master
`242fd0f1` alone measures 18577572 (run 47141914967, job 144380581108), and master
`3890c746` (#4073, caps only) measures the same 18577572 (run 47159112079, `replay
combined consumers` job 144442453875), so #4070 grows combined by 20309 B. #4073 set
master's combined to 18588672; rule 17 on that base gives
ceil((18577572 + 20309 + 10 KiB) / 1 KiB) KiB = 18608128.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18597881 (18577572 + 20309) | 18588672 | 18608128 |

## 2026-12-03 — #4042 raises the Phemex and combined caps at ad9f4993

The Phemex replace-ack census (TEAL-275) adds bounded re-reads and frame-fed amend
tracking. At #4042 head `ad9f4993`, the Phemex family measures 2347801 and
`combined consumers` measures 18592417 (job 144506039136). Rule 17 gives

## 2026-12-03 — #4082 raises the combined cap at 83f82f9e

The Bitget/BloFin lone-leg cancel fix adds preset-leg clears to the Bitget module. At #4082
head `83f82f9e`, `replay combined consumers` measures 18589192 (job 144506651967) and every
venue family passes. Rule 17 gives ceil((18589192 + 10 KiB) / 1 KiB) KiB = 18599936.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18589192 | 18588672 | 18599936 |

## 2026-12-03 — #4082 raises the Bitget and combined caps at 05effdae

After merging master `7c304680` (#4070 and #4078), #4082 head `05effdae` measures the Bitget
family at 3031209 (`wasm family (bitget)` job 144535016870; bitgetusdc shares the module) and
`replay combined consumers` at 18608536 (job 144535016787). Rule 17 gives

## 2026-12-03 — #4071 raises every family cap and combined at 3b22f97c

TEAL-303 adds per-command pinned rows for UI-only cancels to the shared engine store, so every
venue module grows. At #4071 head `3b22f97c` (master `b43a67b4` merged in), Rust SDK run
47194092118 measures each `wasm family` job and `replay combined consumers` below. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| phemex | 2347801 | 2343936 | 2358272 |
| combined | 18592417 | 18588672 | 18603008 |

## 2026-12-03 — #4042 raises the combined cap at 69544ac6

After merging master `7c304680` (#4070 and #4078), #4042 head `69544ac6` measures
`replay combined consumers` at 18613252 (job 144538209930); the Phemex family passes its
2358272 cap. Rule 17 gives ceil((18613252 + 10 KiB) / 1 KiB) KiB = 18624512.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18613252 | 18608128 | 18624512 |

| bitget | 3031209 | 3024896 | 3042304 |
| combined | 18608536 | 18608128 | 18619392 |

## 2026-12-03 — #4082 raises the combined cap at 495362c8

After merging master `9e458bbf` (#4042), #4082 head `495362c8` measures `replay combined consumers` at
18627041 (job 144584396242); every venue family passes. Rule 17 gives
ceil((18627041 + 10 KiB) / 1 KiB) KiB = 18637824.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18627041 | 18624512 | 18637824 |

## 2026-12-03 — #4084 raises the combined cap at 7e86ddba

TEAL-239 adds Backpack's limit-amend price-band check. After merging master `9e458bbf`, #4084 head `7e86ddba`
measures `replay combined consumers` at 18626113 (job 144588840621); every venue family passes. Rule 17 gives
ceil((18626113 + 10 KiB) / 1 KiB) KiB = 18636800.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18626113 | 18624512 | 18636800 |

| combined | 18664597 (job 144568594989) | 18608128 | 18675712 |
| apexomni | 2332787 (job 144568595538) | 2318336 | 2343936 |
| asterdex | 2496332 (job 144568595487) | 2480128 | 2506752 |
| backpack | 2344442 (job 144568595662) | 2329600 | 2355200 |
| binance | 2553260 (job 144568595484) | 2532352 | 2564096 |
| bingx | 2470476 (job 144568595471) | 2446336 | 2481152 |
| bitget | 3058568 (job 144568595929) | 3024896 | 3068928 |
| bitrue | 2131627 (job 144568595820) | 2115584 | 2142208 |
| bitunix | 2225444 (job 144568595519) | 2210816 | 2236416 |
| blofin | 2319542 (job 144568595544) | 2297856 | 2330624 |
| bybit | 2850939 (job 144568595610) | 2818048 | 2862080 |
| coinbase | 2563835 (job 144568595566) | 2557952 | 2574336 |
| cryptocom | 2038143 (job 144568595507) | 2021376 | 2049024 |
| grvt | 2281449 (job 144568595560) | 2265088 | 2291712 |
| hyperliquid | 2556364 (job 144568595569) | 2541568 | 2567168 |
| kraken | 2514290 (job 144568595558) | 2498560 | 2525184 |
| kucoin | 2099442 (job 144568595576) | 2082816 | 2110464 |
| kucoinspot | 2820167 (job 144568595552) | 2792448 | 2831360 |
| lighter | 2507405 (job 144568595782) | 2490368 | 2518016 |
| mexc | 2188326 (job 144568595608) | 2173952 | 2199552 |
| okx | 2337147 (job 144568595871) | 2319360 | 2348032 |
| orderly | 1995165 (job 144568595813) | 1979392 | 2006016 |
| paradex | 2544265 (job 144568595808) | 2527232 | 2554880 |
| phemex | 2359775 (job 144568596058) | 2343936 | 2370560 |
| polymarket | 1868864 (job 144568595953) | 1848320 | 1880064 |
| txflow | 2375347 (job 144568595884) | 2359296 | 2385920 |
| weex | 2259558 (job 144568595726) | 2241536 | 2270208 |
| woo | 3082927 (job 144568595874) | 3056640 | 3093504 |

## 2026-12-03 — #4071 raises the Phemex and combined caps at 8ea2f4ba

After the preempt, pin-retirement and Lighter cancel-id fixes and the master merge of `9a328ade` (#4042, #4072),
#4071 head `8ea2f4ba` measures the Phemex family at 2375731 (job 144614934557) and `replay combined consumers`
at 18692625 (job 144614932893); the other 26 families pass. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| phemex | 2375731 | 2370560 | 2386944 |
| combined | 18692625 | 18675712 | 18703360 |

## 2026-12-04 — #4085 raises the Bybit cap at 4a208824

TEAL-312 adds the native Partial-stop amend path to Bybit. At #4085 head `4a208824` the Bybit family measures
2818738 (job 144664826963); combined (18635551) and every other family pass. Rule 17 gives
ceil((2818738 + 10 KiB) / 1 KiB) KiB = 2829312.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bybit | 2818738 | 2818048 | 2829312 |

## 2026-12-04 — #4024 raises caps at 6fe4f287

TEAL-219 (#4024) At #4024 head `6fe4f287`, Rust SDK run 47261925388 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18709389 (job 144803745585) | 18703360 | 18719744 |

## 2026-12-01 — #3882 venue order minimum on the algo store raises the asterdex cap

#3882 lends each venue's `order_minimum` to the TWAP start gate through
`Engine::order_minimum`. At PR head `1613c9371fa`, Rust SDK run 46531840127 fails
`wasm family (asterdex)` (job 142248562878) and the asterdex replay measurement:
`venue wasm 2470720 exceeds 2469888 bytes`. `combined consumers` passes, and every
other family fits. Rule 17 gives ceil((2470720 + 10 KiB) / 1 KiB) KiB = 2481152.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| asterdex | 2470720 | 2469888 | 2481152 |

## 2026-12-04 — #3882 raises caps at 3d3db067

order-minimum follow-ups (#3882) At #3882 head `3d3db067`, Rust SDK run 47260883655 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18704163 (job 144800271378) | 18703360 | 18714624 |
| bitget | 3070909 (job 144800272211) | 3068928 | 3081216 |

## 2026-12-04 — #3882 raises caps at ab35c768

order-minimum-follow-ups (#3882) At #3882 head `ab35c768`, Rust SDK run 47280186136 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18720252 (job 144864258546) | 18719744 | 18731008 |
| lighter | 2519299 (job 144864259192) | 2518016 | 2530304 |

## 2026-12-03 — #3809 raises the Hyperliquid family cap

At #3809 head `b2f20691`, Rust SDK run 47042754561 fails `wasm family (hyperliquid)`
(job 144035656687) with `web hyperliquid: venue wasm 2550706 exceeds 2540544 bytes`.
The growth is TEAL-238's batched placement: row-attributed planned executions in the
engine and the Hyperliquid batch path. Rule 17 gives ceil((2550706 + 10 KiB) / 1 KiB)
KiB = 2561024; every other family keeps its cap. The combined cap is sized separately
once its job measures this head.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| hyperliquid | 2550706 | 2540544 | 2561024 |

## 2026-12-03 — #3809 raises the BloFin, KuCoin and combined caps

At #3809 head `37dee8cd` (master `dc565d7b` merged), Rust SDK run 47046119886 fails
`wasm family (blofin)` (job 144047087864, `web blofin: venue wasm 2291383 exceeds
2290688 bytes`), `wasm family (kucoin)` (job 144047087804, `web kucoin: venue wasm
2076593 exceeds 2074624 bytes`) and `combined consumers` (job 144047087268, `combined
wasm 18567557 exceeds 18541568 bytes`). The growth is TEAL-238's shared engine
authority (row-attributed planned executions) plus the Hyperliquid batch path; the
two families had the least reserve. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB)
KiB for each; every other family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| blofin | 2291383 | 2290688 | 2301952 |
| kucoin | 2076593 | 2074624 | 2086912 |
| combined | 18567557 | 18541568 | 18578432 |

## 2026-12-04 — #3809 raises five family caps and combined at f07d9a82

TEAL-238 batches queued Hyperliquid placement commands through shared engine row-execution code, so
several venue modules grow. At #3809 head `f07d9a82` (master `a2bf5190` merged in), Rust SDK run 47252522440
measures the families below over their caps and `replay combined consumers` at 18655358; the other 22
families pass. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18655358 (job 144772257221) | 18637824 | 18666496 |
| backpack | 2332548 (job 144772257944) | 2329600 | 2342912 |
| bingx | 2450832 (job 144772257973) | 2446336 | 2461696 |
| bitunix | 2213146 (job 144772257865) | 2210816 | 2224128 |
| bybit | 2824258 (job 144772257811) | 2818048 | 2835456 |
| kucoinspot | 2792522 (job 144772257962) | 2792448 | 2803712 |

## 2026-12-04 — #3809 raises caps at c7b58dcc

After merging master `73a091de` (#4071 raised every family), TEAL-238's Hyperliquid batching growth stacks on top. At #3809 head `c7b58dcc`, Rust SDK run 47255732366 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18722532 (job 144783345538) | 18703360 | 18733056 |
| bitget | 3075109 (job 144783346404) | 3068928 | 3086336 |
| hyperliquid | 2578347 (job 144783346462) | 2567168 | 2588672 |

## 2026-12-04 — #3809 raises caps at abbafffc

AGT-145 (#3809) At #3809 head `abbafffc`, Rust SDK run 47280389332 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18738601 (job 144864967538) | 18733056 | 18749440 |
| lighter | 2520712 (job 144864968340) | 2518016 | 2531328 |

## 2026-12-04 — #3809 raises caps at 4015e3e2

AGT-145 (#3809) At #3809 head `4015e3e2`, Rust SDK run 47287290055 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2356837 (job 144887830758) | 2355200 | 2367488 |
| bitunix | 2237685 (job 144887830791) | 2236416 | 2248704 |
| bybit | 2863455 (job 144887830784) | 2862080 | 2874368 |

## 2026-12-04 — #3809 raises caps at 97716d78

Hyperliquid burst batching. At #3809 head `97716d78`, Rust SDK run 47290438188 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
Raised in commit `71e24316`.

Growth against master `07fe166d` (#3809's base; master run 47290141569 measures blofin 2325298 B and
kucoinspot 2821334 B): blofin +6036 B, kucoinspot +10799 B. Cause: #3809's cross-command batching code
in `sdk-rs/engine` (shared row execution), which every venue family links. Master already sat under the
10 KiB reserve for both (5326 B and 10026 B left), so the growth crossed the byte ceiling.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| blofin | 2331334 (job 144898295293) | 2330624 | 2341888 |
| kucoinspot | 2832133 (job 144898295271) | 2831360 | 2842624 |

## 2026-12-01 — #3869 Binance, BingX and Bitget Unknown telemetry raises the combined cap

#3869 wires the engine-sealed Unknown telemetry hook into Binance, BingX and Bitget.
At PR head `a75d9778a4d`, Rust SDK run 46532734249 fails `replay combined consumers`
(job 142251516990): `combined wasm 18286298 exceeds 18285568 bytes`. Every family
fits. Rule 17 gives ceil((18286298 + 10 KiB) / 1 KiB) KiB = 18296832.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18286298 | 18285568 | 18296832 |

## 2026-12-04 — #3869 raises caps at 3332a814

unknown-outcome telemetry (#3869) At #3869 head `3332a814`, Rust SDK run 47264683201 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18710558 (job 144812967548) | 18703360 | 18721792 |
| bitget | 3071119 (job 144812967612) | 3068928 | 3082240 |

## 2026-12-04 — #3869 raises caps at f3dab01a

unknown-telemetry (#3869) At #3869 head `f3dab01a`, Rust SDK run 47280449860 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18726137 (job 144865108748) | 18721792 | 18737152 |

## 2026-12-04 — #3869 raises caps at 662786f9

Unknown telemetry for binance, bingx and bitget, after the master merge of e2979bc4. At #3869 head `662786f9`, Rust SDK run 47303703716 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): bingx +3518 B (master 2480622 B), combined +9571 B (master 18745975 B).
Cause: #3869's Unknown-outcome telemetry in `sdk-rs/venues/binance`, `bingx` and `bitget`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18755546 (job 144942017180) | 18749440 | 18765824 |
| bingx | 2484140 (job 144942017396) | 2481152 | 2494464 |

## 2026-12-04 — #4090 typed expected-refusal causes

These initial BingX, OKX and combined caps were set by commit
`739f49447cca0cfc113e220d08f87ec256c002fe`.

At #4090 head `e00e1ae90dc2d61d72deea271dad8f2628f52cbc`, Rust SDK run
[47311875437](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47311875437)
builds GitHub merge ref `6909be6a404ec4dbc96dcb46715abb2545ff3512` over master
`e2979bc4aeda6503a91aa0fdc3828a1b712b2b84`. Typed refusal classification,
structured notices and propagation add 583 B to BingX, 1329 B to OKX and 3679 B
to combined versus that master's run 47303447397. The old caps had 530 B, 482 B
and 3465 B left, so each crosses its ceiling.

The family artifacts were downloaded and their seals, source/run, module hashes
and current input fingerprints validated by `update-wasm-caps.mjs`. Combined
consumers passed 52 tests before the byte-cap gate reported the matching web and
Node measurement below (SHA-256 `b64c688989d2e4c8354ac2775bcc3361974fe90fa18b4d4ed56217abb833e5a5`).
Rule 17 restores the 10 KiB reserve, rounded up to KiB; no code/profile changes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2481205 (job 144969977488) | 2481152 | 2492416 |
| okx | 2348879 (job 144969977854) | 2348032 | 2359296 |
| combined | 18749654 (job 144969976725) | 18749440 | 18760704 |

## 2026-12-04 — #4090 measured caps after merging master

The cap-setting commit is the direct child of merge
`fd3a0a7e23c1f43ca849bad96e7e557e587e2fb3` with subject
`chore(wasm): set merged TEAL-208 caps from CI`; it adds this entry and sets
the changed caps below. OKX retains its cap from `739f49447cca0cfc113e220d08f87ec256c002fe`;
the merged measurement gives the same target. Both #3869 and #4090 history entries remain.

Rust SDK run [47316728942](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47316728942)
measures the merged source through CI merge ref
`57225daf771cdaac87e9e0c18764260367e40129`. Downloaded family artifacts pass
seal, run, source fingerprint and module hash validation. Web and Node sizes
are equal for these modules. Each target is exactly
`ceil((measured + 10240) / 1024) * 1024`, without taking the branch maximum.
The combined package is from the same CI run; both modules have SHA-256
`b3c05762407ac4c6d7eec4f1751f939d2e68d5adf82b577ee6b2b67e5e225b5f`.

Against master `de45f62cbc470f8b91fecdc5219a7a78119d4940` artifacts from run
47316187277, growth is BingX +576 B (2484140 B), Bitget +1515 B (3085651 B),
OKX +1329 B (2347550 B), and combined +3668 B (18755546 B). It comes from
the typed refusal classifiers and structured notice metadata; build profiles
are unchanged. All family jobs completed; Bitget alone exceeded its ceiling.

| module | measured B | cap at merge | measured cap B |
| --- | ---: | ---: | ---: |
| bingx | 2484716 (job 144986761521) | 2494464 | 2495488 |
| bitget | 3087166 (job 144986761681) | 3086336 | 3097600 |
| okx | 2348879 (job 144986761582) | 2359296 | 2359296 |
| combined | 18759214 (job 144986760066) | 18765824 | 18769920 |

## 2026-12-04 — #4087 raises caps at 94f2bfb7

TEAL-292 (#4087) At #4087 head `94f2bfb7`, Rust SDK run 47287678253 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 3069296 (job 144889117168) | 3068928 | 3080192 |

## 2026-12-04 — #4087 raises caps at 0a92be89

Bitget lost-row cancel, after the master merge of e2979bc4. At #4087 head `0a92be89`, Rust SDK run 47304514237 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): bitget +8471 B (master 3081976 B), combined +8258 B (master 18745975 B).
Cause: #4087's lost-row cancel and UTA preset routing in `sdk-rs/venues/bitget`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18754233 (job 144945020016) | 18749440 | 18764800 |
| bitget | 3090447 (job 144945020081) | 3086336 | 3101696 |

## 2026-12-01 — #3870 OKX, KuCoin, BloFin, WEEX and Bitunix Unknown telemetry raises the combined cap

#3870 wires the engine-sealed Unknown telemetry hook into OKX, KuCoin, BloFin, WEEX
and Bitunix. At PR head `39a396e09f4`, Rust SDK run 46534735399 fails `combined
consumers` (job 142258414723) and `replay combined consumers`: `combined wasm
18292574 exceeds 18285568 bytes`. Every family fits. Rule 17 gives
ceil((18292574 + 10 KiB) / 1 KiB) KiB = 18302976.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18292574 | 18285568 | 18302976 |

## 2026-12-04 — #3870 raises caps at 47ab3a31

unknown-outcome telemetry (#3870) At #3870 head `47ab3a31`, Rust SDK run 47267295700 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18714657 (job 144821658902) | 18703360 | 18725888 |

## 2026-12-04 — #3870 raises caps at 2b166877

unknown-outcome telemetry (#3870) At #3870 head `2b166877`, Rust SDK run 47280941843 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18730332 (job 144867059651) | 18725888 | 18741248 |

## 2026-12-04 — #3870 raises caps at a3742ac5

Engine-sealed Unknown telemetry for okx, kucoin, blofin, weex and bitunix. At #3870 head `a3742ac5`, Rust SDK run 47292428004 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
Raised in commit `a7383c42`.

Growth against master `07fe166d` (#3870's base; master run 47290141569 measures bitunix 2234762 B):
bitunix +2225 B. Cause: #3870's Unknown-outcome telemetry in `sdk-rs/engine` and `sdk-rs/venues/bitunix`.
Master already sat 1654 B under the cap, short of the 10 KiB reserve, so the growth crossed the byte ceiling.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitunix | 2236987 (job 144904697261) | 2236416 | 2247680 |

## 2026-12-04 — #3870 raises caps at b597ef66

Unknown telemetry for okx, kucoin, blofin, weex and bitunix, after the master merge of e2979bc4. At #3870 head `b597ef66`, Rust SDK run 47303730061 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): combined +13670 B (master 18745975 B), kucoin +5938 B (master 2107121 B), okx +2017 B (master 2347550 B).
Cause: #3870's Unknown-outcome telemetry in `sdk-rs/engine` and the okx, kucoin, blofin, weex and bitunix venue crates.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18759645 (job 144942146807) | 18749440 | 18769920 |
| kucoin | 2113059 (job 144942147435) | 2110464 | 2123776 |
| okx | 2349567 (job 144942147522) | 2348032 | 2360320 |

## 2026-12-04 — #3870 raises caps at 265383af

Unknown telemetry for okx, kucoin, blofin, weex and bitunix, after the master merge of 36d445df. At #3870 head `265383af`, Rust SDK run 47339676264 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.
Growth against master `36d445df` (this PR's base; master run 47338901885, job 145062083287 measures combined 18759203 B): combined +13718 B.
Cause: #3870's Unknown-outcome telemetry in `sdk-rs/engine` and five venue crates, in the combined package.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18772921 (job 145064978646) | 18769920 | 18783232 |

## 2026-12-03 — #4068 raises the combined cap for positions completeness

At #4068 head `81903765` (merged with master `3890c746`), `combined consumers` measures
18626379 (job 144468878865) against the branch's provisional 18628608, which leaves less
than the 10 KiB reserve. The growth is TEAL-294's completeness proof: the STATUS bit,
the per-venue census grants, and the positions/STATUS framing on every split route. Rule 17
gives ceil((18626379 + 10 KiB) / 1 KiB) KiB = 18636800.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18626379 | 18588672 | 18636800 |

## 2026-12-03 — #4068 raises the Bitget, Bybit and combined caps at 0bb2a730

After merging master `7c304680` (#4070 and #4078), #4068 head `0bb2a730` measures the Bitget
family at 3031130 (`wasm family (bitget)` job 144534998387; bitgetusdc shares the module),
the Bybit family at 2820330 (job 144534998525), and `replay combined consumers` at 18649335
(job 144534996863). Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitget | 3031130 | 3024896 | 3042304 |
| bybit | 2820330 | 2818048 | 2831360 |
| combined | 18649335 | 18636800 | 18660352 |

## 2026-12-03 — #4068 raises the Bitunix and combined caps at f6870bcc

After merging master `9e458bbf` (#4042 and #4062), #4068 head `f6870bcc` measures the Bitunix family at
2213031 (job 144584678811) and `replay combined consumers` at 18667839 (job 144584676383); every other
family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bitunix | 2213031 | 2210816 | 2224128 |
| combined | 18667839 | 18660352 | 18678784 |

## 2026-12-03 — #4068 raises the BloFin cap at ccdefdbc

After merging master `c107f21c` (#4082 grew BloFin), #4068 head `ccdefdbc` measures the BloFin family at
2298152 (job 144628767458); combined and every other family pass. Rule 17 gives
ceil((2298152 + 10 KiB) / 1 KiB) KiB = 2309120.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| blofin | 2298152 | 2297856 | 2309120 |

## 2026-12-03 — #4068 raises the Backpack and combined caps at b1661750

After merging master `9d787e6e` (#4084 grew Backpack), #4068 head `b1661750` measures the Backpack family at
2332103 (job 144657420886) and `replay combined consumers` at 18682407 (job 144657420065); the other 26 families
pass. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2332103 | 2329600 | 2342912 |
| combined | 18682407 | 18678784 | 18693120 |

## 2026-12-04 — #4068 raises caps at def532b3

After merging master `73a091de` (#4071 raised every family), TEAL-294's positions-completeness growth stacks on top. At #4068 head `def532b3`, Rust SDK run 47255747925 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18749518 (job 144783070008) | 18703360 | 18760704 |
| bitget | 3075084 (job 144783070518) | 3068928 | 3086336 |

## 2026-12-04 — #4068 raises caps at 113a11ea

TEAL-294 (#4068) At #4068 head `113a11ea`, Rust SDK run 47280407787 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18765617 (job 144865025807) | 18760704 | 18776064 |
| lighter | 2520948 (job 144865026588) | 2518016 | 2531328 |

## 2026-12-04 — #4068 raises caps at c518193b

Positions completeness. At #4068 head `c518193b`, Rust SDK run 47290361484 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
Raised in commit `e88b3de9`.

Growth against master `07fe166d` (#4068's base; master run 47290141569 measures backpack 2354129 B and
bitunix 2234762 B): backpack +3716 B, bitunix +4320 B. Cause: #4068's position-completeness reporting in
`sdk-rs/engine`, `sdk-rs/safe-cex-types` and each venue crate, including `sdk-rs/venues/backpack` and
`sdk-rs/venues/bitunix`. Master already sat under the 10 KiB reserve for both (1071 B and 1654 B left), so
the growth crossed the byte ceiling.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| backpack | 2357845 (job 144897712638) | 2355200 | 2368512 |
| bitunix | 2239082 (job 144897712875) | 2236416 | 2249728 |

## 2026-12-04 — #4068 raises caps at 8caa02ad

Positions completeness, after the master merge of e2979bc4. At #4068 head `8caa02ad`, Rust SDK run 47303740980 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): apexomni +3311 B (master 2340705 B), asterdex +1912 B (master 2505309 B), bingx +3580 B (master 2480622 B), bitget +7264 B (master 3081976 B), combined +48627 B (master 18745975 B), okx +4842 B (master 2347550 B), phemex +3598 B (master 2384906 B).
Cause: #4068's position-completeness reporting in `sdk-rs/engine`, `sdk-rs/safe-cex-types` and every venue crate.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18794602 (job 144942564513) | 18776064 | 18805760 |
| apexomni | 2344016 (job 144942565423) | 2343936 | 2355200 |
| asterdex | 2507221 (job 144942565332) | 2506752 | 2518016 |
| bingx | 2484202 (job 144942565287) | 2481152 | 2494464 |
| bitget | 3089240 (job 144942565294) | 3086336 | 3099648 |
| okx | 2352392 (job 144942565606) | 2348032 | 2363392 |
| phemex | 2388504 (job 144942565730) | 2386944 | 2399232 |

## 2026-12-04 — #4068 raises caps at dfe0ec22

Positions completeness census (TEAL-294). At #4068 head `dfe0ec22`, Rust SDK run 47352768376 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Run 47352768376 measured #4068 merged into master `90443ddf` (the CI merge ref; same sizes and caps as `82f5cbac`).
Growth against master `90443ddf` (master run 47352744421): bitget +7285 B (master 3095650 B), bitrue +1636 B (master 2140769 B), combined +48545 B (master 18767474 B), kucoin +3047 B (master 2107652 B). Combined cap before is this PR's earlier raise (master 18769920); family caps before are master's.
Cause: #4068's clean-census position completeness in shared position code and the bitget, bitrue and kucoin venues.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18816019 (job 145110315572) | 18805760 | 18827264 |
| bitget | 3102935 (job 145110316927) | 3101696 | 3113984 |
| bitrue | 2142405 (job 145110317179) | 2142208 | 2153472 |
| kucoin | 2110699 (job 145110317147) | 2110464 | 2121728 |

## 2026-12-04 — #4068 raises caps at e7e55437

Positions completeness census (TEAL-294), after master 962715d6. At #4068 head `e7e55437`, Rust SDK run 47360656127 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `962715d6` (CI's merged master; master run 47360167352): combined +48580 B (master 18781166 B).
Cause: #4068's clean-census position completeness in shared position code and the bitget, bitrue and kucoin venues.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18829746 (job 145139358533) | 18827264 | 18840576 |

## 2026-12-03 — #3962 raises the Binance family cap

At #3962 head `0e968d43`, Rust SDK run 47023385496 fails `wasm family (binance)`
(job 143971078044) and the five Binance `replay measurement` rows with
`venue wasm 2547226 exceeds 2532352 bytes`. The growth is the TEAL-178
entry-cancel TP/SL cascade: bracket links, the entry and leg read-backs, the leg
cancels and their diagnostics. Rule 17 gives ceil((2547226 + 10 KiB) / 1 KiB)
KiB = 2557952; every other family keeps its cap.

The same run's `replay combined consumers` (job 143971077674) measured 18520390
bytes against 18492416. The combined cap is not raised here; it is handed to the
SDK shepherd. Against master's 18505728 it needs ceil((18520390 + 10 KiB) / 1 KiB)
KiB = 18531328.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2547226 | 2532352 | 2557952 |

## 2026-12-03 — #3962 raises the combined cap

At #3962 merge head `8158a739` (master `779fdafb`, after #3981 and #4026), Rust SDK
run 47036384713 fails `combined consumers` (job 144014438421) and `replay combined
consumers` (job 144014438491) with `combined wasm 18553747 exceeds 18541568 bytes`.
The growth over master is #3962's TEAL-178 Binance entry-cancel cascade. Rule 17
gives ceil((18553747 + 10 KiB) / 1 KiB) KiB = 18564096; every family keeps its cap.
#4028 landed after that run, and this commit's CI run re-measures with it.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18553747 | 18541568 | 18564096 |

## 2026-12-03 — #3962 raises the combined cap again after its BLOCK fix

At #3962 head `c47bdfaa` (the TEAL-178 BLOCK fix `3b91df7d` plus master `dc565d7b`
merged in, carrying #4028 and #4035), Rust SDK run 47045436668 fails `replay
combined consumers` (job 144044714927) with `combined wasm 18573973 exceeds 18564096
bytes`. `wasm family (binance)` stays within 2557952. Rule 17 gives
ceil((18573973 + 10 KiB) / 1 KiB) KiB = 18584576; every family keeps its cap.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18573973 | 18564096 | 18584576 |

## 2026-12-04 — #3962 raises caps at ea287a44

TEAL-178 (#3962) At #3962 head `ea287a44`, Rust SDK run 47280916873 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18817049 (job 144866772574) | 18719744 | 18828288 |
| binance | 2648411 (job 144866773026) | 2564096 | 2659328 |

## 2026-12-04 — #3962 raises caps at 744e2174

Binance entry-cancel cascade, after the master merge of e2979bc4. At #3962 head `744e2174`, Rust SDK run 47303674327 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): combined +100185 B (master 18745975 B).
Cause: #3962's entry-cancel TP/SL cascade in `sdk-rs/venues/binance` (and the asterdex `OpenOrder` initializer), in the combined package.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18846160 (job 144942074152) | 18828288 | 18856960 |

## 2026-12-04 — #3962 raises caps at bea0d616

Binance entry-cancel cascade (TEAL-178). At #3962 head `bea0d616`, Rust SDK run 47352814947 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `90443ddf` (CI's merged master; master run 47352744421): combined +100048 B (master 18767474 B).
Cause: #3962's Binance entry-cancel TP/SL cascade in `sdk-rs/venues/binance`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18867522 (job 145110375844) | 18856960 | 18878464 |

## 2026-12-04 — #3962 raises caps at 18028f64

Binance entry-cancel cascade (TEAL-178), after master 962715d6. At #3962 head `18028f64`, Rust SDK run 47361385745 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `962715d6` (CI's merged master; master run 47360167352): combined +100588 B (master 18781166 B).
Cause: #3962's Binance entry-cancel TP/SL cascade in `sdk-rs/venues/binance`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18881754 (job 145142034224) | 18878464 | 18892800 |

## 2026-12-03 — #3989 raises the GRVT family and combined caps

At #3989 head `0ad84a5a` (master `00a46feb` merged in), Rust SDK run 47022687233 fails
`wasm family (grvt)` (job 143968724987) with `venue wasm 2265281 exceeds 2258944
bytes`, and `combined consumers` (job 143968724952) with `combined wasm 18511233
exceeds 18492416 bytes`. Master `00a46feb` alone measures grvt 2247896 B (sealed
`wasm-family-grvt`, run 46900713205) and combined 18494919 B, so this PR's own growth
is 17385 B in the family and 16314 B combined: TEAL-183's GRVT entry-cancel TP/SL
cascade. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| grvt | 2265281 | 2258944 | 2276352 |
| combined | 18511233 | 18505728 | 18522112 |

## 2026-12-04 — #3989 raises caps at 0caded60

TEAL-183 GRVT entry-cancel cascade (#3989) At #3989 head `0caded60`, Rust SDK run 47270597449 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18747378 (job 144832686776) | 18703360 | 18757632 |
| grvt | 2326359 (job 144832686777) | 2291712 | 2336768 |

## 2026-12-04 — #3989 raises caps at a8b760ee

TEAL-183 (#3989) At #3989 head `a8b760ee`, Rust SDK run 47286746876 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18767833 (job 144886157748) | 18757632 | 18778112 |

## 2026-12-04 — #3989 raises caps at 0b4648ae

GRVT entry-cancel cascade (round 14). At #3989 head `0b4648ae`, Rust SDK run 47329175892 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `de45f62c` (this PR's base; master run 47316187277): grvt +57133 B (master 2284448 B). Master's combined (job 144984512431) measures 18755546 B: combined +57023 B.
Cause: #3989's entry-cancel TP/SL cascade and fill-evidence retention in `sdk-rs/venues/grvt`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18812569 (job 145028977529) | 18778112 | 18823168 |
| grvt | 2341581 (job 145028978174) | 2336768 | 2352128 |

## 2026-12-04 — #3989 raises caps at cfcc05b5

GRVT entry-cancel cascade (TEAL-183). At #3989 head `cfcc05b5`, Rust SDK run 47353295937 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Run 47353295937 measured #3989 merged into master `90443ddf` (the CI merge ref; same sizes and caps as `82f5cbac`).
Growth against master `90443ddf` (master run 47352744421): combined +61410 B (master 18767474 B). Cap before is this PR's earlier raise; master's cap is 18769920.
Cause: #3989's GRVT entry-cancel cascade in `sdk-rs/venues/grvt`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18828884 (job 145112457552) | 18823168 | 18839552 |

## 2026-12-04 — #3989 raises caps at 6d52f550

GRVT entry-cancel cascade (TEAL-183), after master 962715d6. At #3989 head `6d52f550`, Rust SDK run 47360637688 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `962715d6` (CI's merged master; master run 47360167352): combined +61444 B (master 18781166 B).
Cause: #3989's GRVT entry-cancel cascade in `sdk-rs/venues/grvt`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18842610 (job 145140376867) | 18839552 | 18852864 |

## 2026-12-04 — #3989 raises caps at e695e106

GRVT entry-cancel cascade (TEAL-183), after master 57636bd4. At #3989 head `e695e106`, Rust SDK run 47374956847 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `57636bd4` (CI's merged master; master run 47374568588): combined +61303 B (master 18881754 B).
Cause: #3989's GRVT entry-cancel cascade in `sdk-rs/venues/grvt`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18943057 (job 145188454226) | 18892800 | 18954240 |

## 2026-12-04 — #4068 position completeness composed with GRVT cascade

CI [47391210550](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47391210550/job/145248325173)
at `6e73ed7ca0355135867e78b149739c011e6b95e7` measured optimized combined web
and Node modules at 18,992,919 bytes (SHA256
`b23f05cf91c025b336308b4625f58ad454c4eaae87e4f3ca15984dd2d23e9804`).
The replay combined-consumer job passed all 52 tests before its byte ceiling
failed. Position completeness composed with master's GRVT entry-cancel cascade
exceeds the retained parent maximum of 18,954,240 bytes by 38,679 bytes.
Rule 17 restores the 10 KiB reserve, rounded up to KiB: 19,003,392 bytes,
leaving 10,473 bytes above this measurement. Family ceilings and build flags
remain unchanged.
## 2026-12-03 — #3983 raises the AsterDEX family and combined caps

At #3983 head `8df99792` (master `00a46feb` merged in), Rust SDK run 47022538340 fails
`wasm family (asterdex)` (job 143968231269) with `venue wasm 2490655 exceeds 2480128
bytes`, and `combined consumers` (job 143968231214) with `combined wasm 18509508
exceeds 18492416 bytes`. Master `00a46feb` alone measures asterdex 2469766 B (sealed
`wasm-family-asterdex`, run 46900713205) and combined 18494919 B, so this PR's own
growth is 20889 B in the family and 14589 B combined: TEAL-181's AsterDEX entry-cancel
TP/SL cascade. The job's combined ceiling was 18492416 B; merging master's bot #4014 restore
(`9788c222`) then raised it to 18505728 B, the cap before this raise. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| asterdex | 2490655 | 2480128 | 2501632 |
| combined | 18509508 | 18505728 | 18520064 |

## 2026-12-04 — #3983 raises the combined cap at fbee299e

TEAL-181 adds the AsterDEX entry-cancel TP/SL cascade. After merging master `a2bf5190`, #3983 head `fbee299e`
measures `replay combined consumers` at 18648344 (job 144767673005); every venue family passes. Rule 17 gives
ceil((18648344 + 10 KiB) / 1 KiB) KiB = 18659328.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18648344 | 18637824 | 18659328 |

## 2026-12-04 — #3983 raises caps at cb65e3ac

After merging master `73a091de` (#4071 raised every family), TEAL-181's AsterDEX cascade growth stacks on top. At #3983 head `cb65e3ac`, Rust SDK run 47255723978 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18715491 (job 144783298494) | 18703360 | 18725888 |
| asterdex | 2518091 (job 144783298493) | 2506752 | 2529280 |

## 2026-12-04 — #3983 raises caps at 3cbc5047

TEAL-181 (#3983) At #3983 head `3cbc5047`, Rust SDK run 47280283208 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18735670 (job 144864537805) | 18725888 | 18746368 |

## 2026-12-04 — #3983 raises caps at 9edcaa4a

AsterDEX entry-cancel cascade, after the master merge of e2979bc4. At #3983 head `9edcaa4a`, Rust SDK run 47303687393 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `e2979bc4` (this PR's base; master run 47303447397): asterdex +26152 B (master 2505309 B), combined +18741 B (master 18745975 B).
Cause: #3983's entry-cancel TP/SL cascade in `sdk-rs/venues/asterdex` (asterdex family and the combined package).

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18764716 (job 144942067304) | 18749440 | 18775040 |
| asterdex | 2531461 (job 144942068323) | 2529280 | 2542592 |

## 2026-12-04 — #3983 raises caps at ff30aae6

AsterDEX entry-cancel cascade, after the master merge of 36d445df. At #3983 head `ff30aae6`, Rust SDK run 47339279986 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.
Growth against master `36d445df` (this PR's base; master run 47338901885, job 145062083287 measures combined 18759203 B): combined +18790 B.
Cause: #3983's entry-cancel TP/SL cascade in `sdk-rs/venues/asterdex`, in the combined package.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18777993 (job 145063447305) | 18775040 | 18788352 |

## 2026-12-04 — #3983 raises caps at 1b4f02c2

AsterDEX entry-cancel cascade, after master 962715d6. At #3983 head `1b4f02c2`, Rust SDK run 47360680240 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `962715d6` (CI's merged master; master run 47360167352): combined +18713 B (master 18781166 B).
Cause: #3983's AsterDEX entry-cancel TP/SL cascade in `sdk-rs/venues/asterdex`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18799879 (job 145138118291) | 18788352 | 18810880 |

## 2026-12-04 — #3983 raises caps at f89d3c2c

AsterDEX entry-cancel cascade (TEAL-181) final, after master aeb9a994. At #3983 head `f89d3c2c`, Rust SDK run 47390982435 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `aeb9a994` (CI's merged master; master run 47390681594): combined +21343 B (master 18943057 B).
Cause: #3983's AsterDEX entry-cancel TP/SL cascade in `sdk-rs/venues/asterdex`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18964400 (job 145245513307) | 18954240 | 18974720 |

## 2026-12-04 — #4068 position completeness composed with Aster cascade

CI [47402124427](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47402124427/job/145284140680)
at `ad3d737eac5acb47fd9ccc52d6ebc50b43463e09` measured optimized combined web
and Node modules at 19,014,244 bytes (SHA256
`f9a7eaa0322b7d862037285eeee492e68cc8c13cad75a5e02c0e285253e78a60`).
All 52 combined-consumer tests passed before the byte ceiling failed.
Completeness composed with master's AsterDEX cascade adds 21,325 bytes over
the previous 18,992,919-byte GRVT composition and exceeds the retained
19,003,392-byte ceiling by 10,852 bytes. Rule 17 restores the 10 KiB reserve,
rounded up to KiB: 19,024,896 bytes, leaving 10,652 bytes above this measurement.
Family ceilings and build flags remain unchanged.

## 2026-12-04 — #4089 raises caps at ad61fdaf

OKX/Bybit retire refused public topics (round 4). At #4089 head `ad61fdaf`, Rust SDK run 47354503818 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Run 47354503818 measured #4089 merged into master `90443ddf` (the CI merge ref); head `0b6d6b01` merges that master, so the trees match.
Growth against master `90443ddf` (master run 47352744421): combined +5600 B (master 18767474 B). Cap before is master's.
Cause: #4089's topic-retirement code in `sdk-rs/venues/okx` and `sdk-rs/venues/bybit`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18773074 (job 145116882228) | 18769920 | 18784256 |

## 2026-12-04 — #4089 raises caps at 139ac089

OKX/Bybit retire refused public topics, after master 962715d6. At #4089 head `139ac089`, Rust SDK run 47360610173 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `962715d6` (CI's merged master; master run 47360167352): combined +5587 B (master 18781166 B).
Cause: #4089's topic-retirement code in `sdk-rs/venues/okx` and `sdk-rs/venues/bybit`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 18786753 (job 145138819687) | 18784256 | 18797568 |

## 2026-12-05 — SDK #4110 Bitget protection preservation (TEAL-357/EWR)

At head `74af6e9a9077e964a7b3c3758604ee2bca8bfa41`, Rust SDK run
[47543437947, combined consumers job 145747144109](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47543437947/job/145747144109)
measures optimized web and Node modules at 19,026,594 bytes (SHA256
`3fce08eec83db5114b6e2a511f0bf363054661e3ab56446308f5cf0d51e71b21`).
Bitget's native Classic preset preservation and early replacement-child reconciliation,
plus UTA WS protection decoding, exceed the 19,024,896-byte ceiling by 1,698 bytes.
A local `inline(never)` experiment on the reconciliation helper gave no measurable
shrink: both it and the unchanged local control produced 19,028,059-byte modules,
1,465 bytes above CI. The experiment was discarded. Raise only combined by 12 KiB to
19,037,184 bytes: ceil((19,026,594 + 10 KiB) / KiB) KiB, leaving 10,590 bytes.
Rust behavior, family ceilings, build flags and the 10 KiB reserve target are unchanged.

## 2026-12-05 — #4113 EZ4 native amend reconciliation

The Binance reconciliation path now shares the native modify-response decoder.
This removes its duplicate serde visitor and saves 1,581 bytes against the
2,663,812-byte family at `aec2dbaffe4f727bd1955f1593581e2d67a8798f`
(Rust SDK run 47546665086, sealed source `88117aa74c550564e46bbf32bc41c636a3c616f9`).
The local post-shrink web and Node modules both measure 2,662,231 bytes using
pinned Rust 1.99.0, wasm-bindgen 0.2.129 and Binaryen 132 with the unchanged
`build.sh --venue binance` profiles and two `-Oz` passes per module.

`planWasmCaps` generates 2,672,640 bytes from that measurement, restoring the
10 KiB reserve rounded up to KiB: +13 KiB over 2,659,328, with 10,409 bytes
remaining. The Binance family package, isolation and alias conformance pass.
Other family caps, the combined cap and build flags remain unchanged.

## 2026-12-05 — #4122 EZJ confirmed-amend admission fence (EZ4)

At runtime head `29f8c3f92ec895c2d8f9708c3f2e7efc7adf9811`, canonical Rust SDK
run 47572565383 (sealed source `6b879a36a613e2f6c2c61a4e0b8b9a10c7059cbb`)
measures Binance at 2,676,834 bytes, 4,194 over the 2,672,640 ceiling. Compact
command/epoch proof attribution is enabled only by Binance; all 27 family
artifacts pass the generator's seal validation. A cold-pointer shrink added
105 bytes against a same-environment local control and was discarded.

`planWasmCaps` raises only Binance to 2,688,000 (+15 KiB), the minimum whole-KiB
ceiling with the existing 10 KiB reserve: 11,166 bytes remain. No other family
cap changes. The same CI run's web/Node combined modules are 19,038,339 bytes
(SHA256 `889b0158c1fccf14c223e9703320ab13f72de0cb7c0e8e01f4e79ae73ae2cc9e`),
under the unchanged 19,053,568 cap by 15,229 bytes. Profiles, optimizer passes
and the budget mechanism remain unchanged.

## 2026-12-06 — #4112 Backpack protection-preservation fix

The exact-head replay measurement at `eac92b99c3dbfbfbfb8d46daeb1422c9d4682dbd`
reports the optimized Backpack module at 2,370,804 bytes, 2,292 bytes above its
2,368,512-byte cap. A direct-field decoder shrink attempt increased the optimized
module size and was discarded. Restore the 10 KiB reserve, rounded to KiB:
2,381,824 bytes (+13 KiB). Only the Backpack ceiling changes; build flags and
budget mechanism stay unchanged.

## 2026-12-06 — #4114 preserves Hyperliquid order protection

Canonical optimized local web and Node artifacts for runtime head `408e7b03052`
measure 2,589,746 bytes each (SHA-256
`777bb1531ae0943e01cbc35f706a1ba03f785e6619d79eee3fb0b23d38e065c3`).
Sparse WS reduce-only preservation and fail-closed native child/grouping guards
exceed the prior cap by 1,074 bytes. A typed-child decoder shrink increased size
and was discarded. The existing updater's measured-size-plus-10-KiB policy rounds
the cap to 2,600,960 (+12 KiB), leaving 11,214 bytes reserve. Build flags and the
budget mechanism are unchanged; CI still supplies required fresh-head evidence.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| hyperliquid | 2589746 | 2588672 | 2600960 |

## 2026-12-06 — #4115 preserves BingX linked order protection

Canonical optimized local web and Node artifacts for runtime head `750f1efd9eb`
each measure 2,496,355 bytes (SHA-256
`d1bb7b47c1ca3298aaff974611345ac05aa355b22d2432ce003257263f0d6712`).
Native parent aliases, unknown/positive protection evidence and frame-fed write
fences exceed the previous cap by 867 bytes. Removing redundant native-payload
cloning saved 491 bytes and is included in the runtime fix. The existing updater
rounds measured size plus its 10 KiB reserve to 2,506,752 (+11 KiB), leaving
10,397 bytes reserve. Build flags and the budget mechanism are unchanged;
required fresh-head CI remains independent evidence.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bingx | 2496355 | 2495488 | 2506752 |

## 2026-12-06 — coordinated protection-preservation batch combined cap

The coordinator authorized one +16 KiB combined raise for the 2026-12-05
protection-preservation batch: #4113 EZ4, #4114 Hyperliquid and #4115 BingX.
It is applied in #4114 because that PR now lands first; #4115's identical
ceiling becomes a no-op when master is merged, with one history entry for
this coordinated raise.

At #4114 merged runtime head `b604f1c3206378b346e88bf01623651045605643`,
canonical optimized local web/Node combined modules both measure 19,038,424
bytes (SHA256 `34f3f46b1b9f934beef341356906f5db6f4b31f461967cfd7d5b369b7e1afcd3`),
1,240 bytes over the inherited 19,037,184 ceiling. The generator merges the
coordinator's explicit 19,053,568 floor, leaving 15,144 bytes over this
measurement and room for the batch's subsequent composition. The measured
rule-17 target is 19,049,472; the full raise is a coordinated batch ceiling.

The earlier #4115 runtime `ccca1dc1f7a66394d6813593a8421a7bf1da3a0a`
measured 19,038,019 bytes with identical optimized web/Node modules (SHA256
`1b990db13a1342d459316aa52eeec91047b936ddcf395d864cb759f630ce2d19`),
835 bytes over the inherited cap. This same floor covers that composition.
Family caps, profiles, flags, the reserve target and budget mechanism are
unchanged. Fresh combined-consumer CI remains required.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19038424 | 19037184 | 19053568 |

## 2026-12-06 — #4127 engine-owned independent cascade cleanup (TEAL-362)

All 27 family artifacts from canonical Rust SDK run
[47644732743](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47644732743)
pass the generator's seal validation at merge source
`c951fe32f33d152ac6cae4487e2c9426abe2dde2`. Its build-input fingerprint matches
runtime head `6d303db001a1393a35f4d7b975e4ce1f9fd7bec0` exactly. The canonical
local combined web and Node modules at that runtime head each measure
19,089,616 bytes (SHA256
`a4c9b76f275b024a7b7c12b71337ad8cf1949fd99b7235094e357d534287f80e`).

Before raising any ceiling, shared admission was factored into CoreCx and optional
expiry/failure adapters were gated by venue. The five-venue prototype shrank from
19,116,968 to 19,073,132 bytes before adding the bounded GRVT/WOO native queues.
The completed seven-venue implementation exceeds the inherited combined ceiling
by 36,048 bytes. `planWasmCaps` generates only the necessary over-cap family and
combined increases below, restoring the existing 10 KiB reserve rounded to KiB.
Under-cap family ceilings, build flags, optimizer passes and construction
membership remain unchanged. The final plain-cancel test receives formatting only
after these source-bound measurements; runtime code is unchanged.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| asterdex | 2546883 | 2542592 | 2557952 | **2557952** (+15360) | 11069 |
| bingx | 2509942 | 2506752 | 2521088 | **2521088** (+14336) | 11146 |
| bitunix | 2249968 | 2249728 | 2260992 | **2260992** (+11264) | 11024 |
| bybit | 2875889 | 2874368 | 2886656 | **2886656** (+12288) | 10767 |
| grvt | 2363666 | 2352128 | 2374656 | **2374656** (+22528) | 10990 |
| lighter | 2532680 | 2531328 | 2543616 | **2543616** (+12288) | 10936 |
| mexc | 2200849 | 2199552 | 2211840 | **2211840** (+12288) | 10991 |
| okx | 2367544 | 2363392 | 2378752 | **2378752** (+15360) | 11208 |
| txflow | 2387492 | 2385920 | 2398208 | **2398208** (+12288) | 10716 |
| weex | 2271357 | 2270208 | 2282496 | **2282496** (+12288) | 11139 |
| woo | 3103219 | 3093504 | 3113984 | **3113984** (+20480) | 10765 |
| combined | 19089616 | 19053568 | 19100672 | **19100672** (+47104) | 11056 |

## 2026-12-06 — #4128 terminal relay route classification and reconnect

CI [47666762142](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47666762142)
for PR head `4389f302666ec2f1b9238f3e73406f9b51ba86fd` sealed its merge-ref
source `3641424bc0e6da9feba96649d79b1fcc3a2714eb`. The shared typed refusal
and explicit reconnect boundary grow five families past their current ceilings
by 42–683 bytes. `update-wasm-caps.mjs` validated that run's sealed artifacts
and the byte-identical build-input fingerprint of the PR head, then restored
the existing 10 KiB reserve, rounded up to KiB. The combined cap and build flags
are unchanged. Independent exact-head CLEARs must name this cap growth.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| grvt | 2352595 | 2352128 | 2363392 | **2363392** (+11264) | 10797 |
| lighter | 2531500 | 2531328 | 2542592 | **2542592** (+11264) | 11092 |
| mexc | 2199680 | 2199552 | 2210816 | **2210816** (+11264) | 11136 |
| txflow | 2386603 | 2385920 | 2397184 | **2397184** (+11264) | 10581 |
| weex | 2270250 | 2270208 | 2281472 | **2281472** (+11264) | 11222 |

## 2026-12-06 — #4128 combined route lifecycle reserve

CI [47669902575 / combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47669902575/job/146147177081)
for PR head `372aeaabc66df7f9df00fd667c0c6ac36501576e` passed all 52 combined
capability conformance tests, then measured both optimized web and Node modules
at 19,054,196 bytes (SHA256
`18df534a147e06575994890d4062e56347229ae1e19339ce07010e2a0c7ceab7`).
The typed refusal, reconnect and startup-readiness changes exceed the combined
ceiling by 628 bytes. The size gate stops before artifact upload; the same-run
budget log supplies both measurements and hashes. `planWasmCaps` restores the
documented 10 KiB reserve, rounded up to KiB, in this separate cap commit.
Family caps and build flags are unchanged. New exact-head CLEARs must name this
combined cap growth as well as the earlier five-family increases.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19054196 | 19053568 | 19064832 | **19064832** (+11264) | 10636 |

## 2026-12-06 — #4127 bounded cleanup after the master merge

Canonical Rust SDK run [47705875692](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47705875692)
sealed the Crypto.com, Kraken and Paradex family artifacts at merge-ref source
`2cad9134cc671448cfa3c9efff4226707715b1f7`. The measured input fingerprint
`a589c18bf8ee68f2b58a38e096a2b8c4047fe821ff44c08a1d874d7a53842ff1`
matches runtime head `340063e1f24dfe563ad2f3e56396285f1fa4c056` exactly.
`update-wasm-caps.mjs` validated each seal and Node module hash, measured the
larger optimized web/Node module, and restored the existing 10 KiB reserve
rounded up to KiB. These families exceed their inherited ceilings by 869,
1,268 and 140 bytes respectively. Unmeasured family and combined caps, build
flags and optimizer settings are unchanged. New exact-head CLEARs must name
this measured cap growth. Follow-up TxFlow, Bybit and Bitget fixture changes
only handle the new action variant and change no runtime source.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| cryptocom | 2049893 | 2049024 | 2060288 | **2060288** (+11264) | 10395 |
| kraken | 2526452 | 2525184 | 2537472 | **2537472** (+12288) | 11020 |
| paradex | 2555020 | 2554880 | 2566144 | **2566144** (+11264) | 11124 |

## 2026-12-06 — #4127 final cleanup lifecycle combined reserve

Canonical Rust SDK run [47711688444 / combined consumers](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47711688444/job/146279241155)
for head `7c22d84ec26e626cd894961b0a012f55e220263a` checked out merge-ref
`df75f0dffaddd7c7b6adb7304f96bc1c85d18d2a` and passed all 52 combined
capability conformance tests. Both optimized web and Node modules measured
19,102,687 bytes (SHA256
`5062890e74dfbc9ca9456e1bcd4e2b1e440f7a20459e3610b9e6b7c1b171e5a9`),
exceeding the inherited combined ceiling by 2,015 bytes. The size gate stops
before combined artifact upload; its same-run budget log supplies both module
measurements and hashes. The run's Binance family seal independently validates
the merge-ref source and build-input fingerprint
`edc6a0887a2abae77cd8c3e97908b52a7348aa27c73f2f4b2b6cc34f86b0abe6`
against the clean PR head. `planWasmCaps` restores the documented 10 KiB reserve,
rounded up to KiB, in this separate cap commit. Family caps, build flags and
optimizer settings are unchanged. Fresh exact-head CLEARs must name this
combined growth as well as the retained earlier increases; new-head CI must
execute and pass the complete combined-consumer job.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19102687 | 19100672 | 19112960 | **19112960** (+12288) | 10273 |

## 2026-12-06 — #4131 expected protective-amend refusal classification

CI [47708985771](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47708985771)
for PR head `ae1c835c6c80f53fc0a60566a0305aedd65a1fe1` sealed its merge-ref
source `2c75cdbdd313e6128e257991dd0f1491a95e0a0c`. Artifact `16012008437`
measures optimized Bybit web and Node modules at 2,874,456 bytes (SHA256
`60d0a1a70e99257b305daccac8a090c2cf67dbadb183ea0161b83c3b45440a5e`),
88 bytes above the family ceiling. These inputs retain the typed protective
refusal through Bybit planning and strip warning eligibility after effects or
uncertainty; no order, position or trigger guard is weakened to save bytes.

`update-wasm-caps.mjs` validated the artifact seal, source/run, pinned tools and
flags, and the byte-identical build-input fingerprint at the PR head. It raises
only Bybit to 2,885,632 bytes, the minimum whole-KiB ceiling with the existing
10 KiB reserve, leaving 11,176 bytes. The same run's combined artifact
`16012779570` measures web and Node at 19,055,315 bytes (SHA256
`94db2fdf21c37fcfd1dc5bc41d161b3f1c132daa71b6c0d56a83364ff0425839`),
9,517 below the unchanged 19,064,832 combined cap. Other family caps, profiles,
optimizer flags and the budget mechanism are unchanged. Fresh exact-head
Codex and Opus CLEARs must name this family cap growth; successful combined
consumers at the new head remain required.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bybit | 2874456 | 2874368 | 2885632 | **2885632** (+11264) | 11176 |

## 2026-12-06 — #4127 Bitget reserve after protective-refusal merge

Canonical Rust SDK run [47714674190](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47714674190)
sealed Bitget family artifact `16015270560` at merge-ref source
`797d65a4e4ed5e50dab71e71bab78346fd6dc4c2`. Its build-input fingerprint
`bb245f6e1b621aa9d6432631fdbb52e33173c0d9f184288791823f927bb824c6`
matches clean runtime head `1e63f3768422b5db1838c2a0050e6caa81a6cc8b`.
Both optimized web and Node modules measure 3,114,299 bytes (SHA256
`c02ccf6fa480f835415b76be93cc44d0c0934591aad2f994c1a205fb5a14be4a`),
315 bytes above the inherited family ceiling. The same overrun stops the
Bitget USDC replay before measurement. `update-wasm-caps.mjs` validates the
artifact seal, source/run identity, pinned tools and flags, and module hashes,
then restores the existing 10 KiB reserve rounded up to KiB. This separate
cap commit changes no other ceiling, runtime code or optimizer setting.
Fresh exact-head CLEARs must name this growth alongside the retained earlier
increases; all new-head Rust checks and executed combined consumers remain required.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bitget | 3114299 | 3113984 | 3125248 | **3125248** (+11264) | 10949 |

## 2026-12-07 — #4140 guarded-amend WASM reserve

Canonical Rust SDK run [47756207904](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47756207904)
sealed family artifacts `16032830735` (Hyperliquid) and `16032019340` (TXFlow)
at merge-ref source `4353e8287d181a417cfe7da523360b82bd31b3c7`, whose parents
are master `eb3c255495d1767d797723d38ca40b13126eb601` and runtime head
`cc2f00016de5932f952bc3b747891309c2031c5b`. The sealed build-input fingerprint
`dfb008a715b82795606f0c2fe0a54d339d4b91ad23b455f48c1272fa0789db2a`
matches that runtime head. Combined artifact `16032781462` belongs to the same run.

The unchanged `update-wasm-caps.mjs` validates family source/run, fingerprints,
pinned tools, flags and seals, and checks each family's Node module against its
seal. It reads the web and combined modules without checking their hashes against
a seal; the combined artifact has no seal and is bound only to the same run.
It generates the minimum whole-KiB caps with the existing 10 KiB reserve.
Independent comparison confirms web and Node sizes/hashes agree for each module:
Hyperliquid `c3dcd55252b4af7dcd97db9385cb8c86bdc3bf0d5b8d622707f9762f1def0b2e`,
TXFlow `4e209f1b17c354c740275ced8fdb8e05dbd328eeefae438d1ed383f063d375fb`,
combined `b495fa0759d36e7c4882e19d8268f589e5515493ad107c2e9d985a7775edcdde`.
Other family ceilings, profiles, optimizer flags and budget policy are unchanged.
Fresh independent exact-head CLEARs must name all three generated raises;
new-head CI, including executed combined consumers, remains required.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19131594 | 19140608 | 19142656 | **19142656** (+2048) | 11062 |
| hyperliquid | 2598999 | 2600960 | 2610176 | **2610176** (+9216) | 11177 |
| txflow | 2390242 | 2398208 | 2401280 | **2401280** (+3072) | 11038 |

## 2026-12-07 — #4146 typed request-refusal WASM reserve

Canonical Rust SDK run [47805347954](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/47805347954)
sealed Coinbase artifact `16054295893` at merge-ref source
`6e72de6be28b7065f9fa3b12858818bfca2c3635`, whose parents are master
`eb55d8df956732f7879a37b6a92344c8d0da1ba0` and runtime head
`1c9a43888e7d023c2a6114d377c3471199ee56f8`. Its build-input fingerprint
`d80dba6a9c2d25f9e14a232d4115edbb1291042d00b1429ad9eaaca3a6a2f0ef`
matches that runtime head. Both failing Coinbase checks reported the same
2,577,345-byte module, 3,009 bytes above the previous cap.

The unchanged `update-wasm-caps.mjs` validates the sealed source/run,
fingerprint, pinned tools and flags, and the Node module against its seal.
Independent SHA-256 comparison confirms identical web and Node modules:
`5b47ec8d163dd9d6e19c85bb81254f71b951b243445d9ea5979885f239103269`.
The generated cap retains the existing 10 KiB reserve; all other caps,
profiles, optimizer flags and budget policy stay unchanged. Fresh independent
exact-head CLEARs must name this growth; new-head CI, including executed
combined consumers and WASM families, remains required.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| coinbase | 2577345 | 2574336 | 2587648 | **2587648** (+13312) | 10303 |

## 2026-12-04 — #4093 raises caps at 3733194e

BloFin accepted-amend re-read, after master efb58f48. At #4093 head `3733194e`, Rust SDK run 48156834685 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `efb58f48` (CI's merged master; master run 48074365862): blofin +606 B (master 2341306 B).
Cause: #4093's BloFin amend read-back retry in `sdk-rs/venues/blofin`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| blofin | 2341912 (job 147799423668) | 2341888 | 2353152 |

## 2026-12-09 — #4161 raises caps at b0c6ca62

At #4161 head `b0c6ca62`, Rust SDK run 48237157134 measures the modules below over
their caps; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB for each.
The raise is the commit that adds this entry.

Growth against master `1ee03f55` (CI's merged master; master run 48233171921): bybit +9659 B (master 2884229 B), combined +5226 B (master 19169325 B).
Cause: TEAL-422 option chain/index/settlementPrice terms plus the merged TEAL-423 option record.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19174551 (job 148075856969) | 19172352 | 19185664 |
| bybit | 2893888 (job 148075858145) | 2891776 | 2905088 |

## 2026-12-09 — #4172 raises caps at d11b0baa

At #4172 head `d11b0baa`, Rust SDK run 48282016601 measures the module below over
its cap; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.
The raise is the commit that adds this entry.

Growth against base `8a35c16a` (local `build.sh --venue binance`, binaryen 132): binance +4751 B (2697153 B to 2701904 B).
Cause: TEAL-424 option chain rows as tickers (`Ticker.option`, greek convention, rho) in `sdk-rs/venues/binance` and the engine's shared option-chain module.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| binance | 2700433 (job 148227738883) | 2697216 | 2711552 |

## 2026-12-09 — #4173 raises the bybit cap at f5bb1442

At #4173 head `f5bb1442`, Rust SDK run 48303756942 measures bybit over its cap; binance and
combined pass. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit
that adds this entry.

Growth against the merge-base `c188459c`, both built locally on strix with the pinned toolchain:
bybit +11991 B (2895468 → 2907459 B; local builds run about 1.4 KB above CI).
Cause: TEAL-425 option listing refresh (option-only background walk, in-place merge, expired
options kept inactive, refresh schedule).

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bybit | 2906091 (job 148303618710) | 2905088 | 2916352 |

## 2026-12-10 — #4173 raises the combined cap at 2a254f02

After merging master (#4172, TEAL-424) into #4173, Rust SDK run 48460013174 at head `2a254f02`
measures combined over its cap; every family passes, bybit included under its #4173 cap.
Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit that adds this entry.
Cause: TEAL-425 option listing refresh (engine `option_listing`, Bybit option-only walk) on top of
TEAL-424's option tickers.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19421996 (job 148858391961) | 19421184 | 19432448 |

Merging master later brought #4160's combined cap of 19494912 B, above this raise; the merge
keeps the higher cap.

## 2026-12-10 — #4173 raises the combined cap at 377d6a87

At #4173 head `377d6a87` (a plain merge of master `70806e12`), Rust SDK run 48510355588
measures combined over master's cap; every family passes. Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit that adds this entry.
Cause: TEAL-425 option listing refresh (engine `option_listing`, Bybit option-only walk) on top
of master's combined module. This supersedes the two earlier #4173 combined notes above.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19599786 (job 149027605243) | 19595264 | 19610624 |

## 2026-12-11 — #4208 raises caps at 6d03d8bf

At #4208 head `6d03d8bf`, Rust SDK run 48734464648 measures the module below over
its cap; every other family passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.
The raise is the commit that adds this entry.

Cause: TEALSTREET-NEXT-F5Z's frame-fed `frontendOpenOrders` entry-link read
(`Request::AmendLinks`, `Job::entry_link`) in `sdk-rs/venues/hyperliquid`.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| hyperliquid | 2616868 (job 149812052393) | 2615296 | 2627584 |

At head `5272298d`, Rust SDK run 48763594800 measures the combined module over its cap
by the same change; it is raised by the same rule.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19710414 (job 149910379968) | 19709952 | 19721216 |

## 2026-12-11 — #4210 raises caps at 8e8772b8

At #4210 head `8e8772b8`, Rust SDK run 48745001487 measures the module below over
its cap; every other family's size passes. Rule 17 gives ceil((measured + 10 KiB) / 1 KiB) KiB.
The raise is the commit that adds this entry.

Growth: lighter 2580379 B against its 2545664 B cap (+34715 B over the cap).
Cause: TEAL-515 Lighter ECDSA API keys. The lighter venue now enables `safe-cex-crypto/secp256k1`, linking the k256 signing arm (`Secp256k1Digest`) that the lighter family did not carry before.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| lighter | 2580379 (job 149847136881) | 2545664 | 2590720 |

## 2026-12-12 — #4173 raises the combined cap at 732f74d2

After the current master merge and TEAL-425 review fixes, Rust SDK run 48969977820
at source `732f74d218b2ec72445eb17e7efccf5c4d061191` measures combined above the
19,737,600-byte cap. Jobs 150618946327 and 150618946351 independently build equal
optimized web/Node modules: 19,743,061 bytes, SHA-256
`0598dc54c6858bc59c737e689c30a89386f751db675ad4d182c37bff9b113e40`.
Both jobs execute all 53 combined consumer tests successfully before the size failure;
every family size job passes. The branch's own later commits changed tests only, but
later master merges and review fixes change Rust runtime code, so this measurement covers
`732f74d2` alone; each later head is gated by its own CI size jobs.

Cause: TEAL-425 option-catalogue append/expiry and refresh recovery on top of the
current master composition. The cap is computed through `planWasmCaps` using the
two CI log measurements: ceil((measured + 10 KiB) / 1 KiB) KiB. The failed budget
steps precede combined artifact upload, so no combined package is available to
the artifact-directory updater for this run. No build profiles or family caps change.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| combined | 19743061 | 19737600 | 19753984 | 10923 |

## 2026-12-12 — TEAL-528 preserves Bybit position-stop lifetime

Linux measurements on sam-strix use the CI Rust 1.99.0, wasm-bindgen 0.2.129,
Binaryen 132 and the unchanged family build profiles. The baseline is
`8bee3329a7f30365482e90454860e9697c28bd83`; the compact representation is
`f1c1444379d1185ba0533dcdab63ad464920cec2`. Web and Node sizes are identical.
The final representation retains that compact Rust code. These four caps use
the measured final size plus 512 B, rounded up to the required whole KiB;
all other caps and the configured reserve policy are unchanged.

| family | baseline B | compact / final B | cap before | cap after |
| --- | ---: | ---: | ---: | ---: |
| bitget | 3129009 | 3126316 | 3125248 | 3127296 |
| bybit | 2907950 | 2905196 | 2905088 | 2906112 |
| cryptocom | 2064086 | 2061784 | 2061312 | 2062336 |
| grvt | 2384708 | 2382182 | 2381824 | 2382848 |

<!-- TEAL-528 bitget: final 3126316 B, measured delta +1068 B over the former cap; cap 3127296 B. -->
<!-- TEAL-528 bybit: final 2905196 B, measured delta +108 B over the former cap; cap 2906112 B. -->
<!-- TEAL-528 cryptocom: final 2061784 B, measured delta +472 B over the former cap; cap 2062336 B. -->
<!-- TEAL-528 grvt: final 2382182 B, measured delta +358 B over the former cap; cap 2382848 B. -->

## 2026-12-12 — option ticker interest on current master (TEAL-429, #4175)

At source `478949fb7ff34c3ac174ccb665f79e1d7174d550`, the canonical Bybit
family build on Linux with Rust 1.99.0, wasm-bindgen 0.2.129 and Binaryen 132
measures 2,909,334 B for both web and Node (identical SHA-256
`0f79f797e5cd16526a662181e1ea334141c387f4d32d53a3a98454ba3a18a17b`).
The unchanged build profile adds automatic held/working option selection and
Bybit option-interest synchronization. This exceeds the prior cap by 3,222 B.
The updater rule gives ceil((2,909,334 + 10,240) / 1,024) * 1,024 = 2,920,448 B,
leaving 11,114 B reserve. This separate cap commit changes no build profile.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bybit | 2909334 | 2906112 | 2920448 |

## 2026-12-12 — combined option-interest measurement (TEAL-429, #4175)

The same production source as `478949fb7ff34c3ac174ccb665f79e1d7174d550`
(cap-only head `7ddedbfc0a038dc520c7572956aeb3d35cfe3cd5`) measures
19,738,075 B for both optimized web and Node modules on Linux with Rust 1.99.0,
wasm-bindgen 0.2.129 and Binaryen 132; both SHA-256 values are
`5e3e0ec4a2a27c40ddc44857c8a757f435a8d53102bea5757eaaa75f1855b108`.
This is 475 B over the prior 19,737,600 B ceiling. The unchanged canonical
build profile includes the shared option-interest helper and Bybit integration.
The updater applies the configured 10 KiB reserve and KiB rounding in this
separate cap commit; no other ceiling or profile changes.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| combined | 19738075 | 19737600 | 19748864 |

## 2026-12-14 — #4173 raises the bybit cap at d34eddbb

Merging master (TEAL-429's option ticker interest, #4175) into #4173 kept the higher cap on each
line: master's bybit 2920448 B and #4173's combined 19753984 B. Neither covers both changes
together. At #4173 head `d34eddbb`, Rust SDK run 49177570013 measures bybit over its cap
(`web bybit: venue wasm 2920898 exceeds 2920448 bytes`). Rule 17 gives
ceil((measured + 10 KiB) / 1 KiB) KiB. The raise is the commit that adds this entry.
Cause: TEAL-425 option listing refresh (option-only walk, in-place merge, expired options kept
inactive, refresh schedule) on top of TEAL-429's option-interest synchronization.

| module | measured B | cap before | cap after |
| --- | ---: | ---: | ---: |
| bybit | 2920898 (job 151283147796) | 2920448 | 2931712 |

## 2026-12-16 — Bybit private-auth classification and telemetry (#4357)

At source `d0b6a520ab902d234a9cf2f940feadbc66a5813a`, Rust SDK run
49757163960 jobs 153284044853 and 153284045035 independently measured
optimized web and Node combined modules at 19,754,270 B, both SHA-256
`c1a0bdb608542e627d830247e9c2630570ad2e9c530dbd57c5f15fa86f2f6091`.
The consumer assertions pass; the size is 286 B over the former ceiling.
The build includes Bybit private-auth refusal classification and its closed
telemetry field. Applying the generated Rule 17 calculation restores the
10 KiB reserve with KiB rounding; profiles and family caps are unchanged.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19754270 | 19753984 | 19765248 | **19765248** (+11264) | 10978 |

## 2026-12-17 — TEAL-81 causal orders read tokens (#4386)

Rust SDK run 49940891664, job 153929596457, sealed the Hyperliquid family
at merge source `06306f1b3dbd80016371a7e1cf8525febdb9804d` for PR head
`20d53a35cd5e1ceda49ddd3fbcfa31da3a59dbb0`. The web and Node packages
both measure 2,635,882 B and have SHA-256
`f0feb9083a6750388c858eba29ddc311d72f7e09366778c48254cd1f49a22715`.
The family includes causal refresh-token handling and ORDERS cover encoding.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| hyperliquid | 2635882 | 2632704 | 2647040 | 2647040 | 11158 |

## 2026-12-17 — TEAL-81 orders refresh scope tracking (#4386)

Rust SDK run 49942907029 sealed the Bybit family at merge source
`f201f64353049071316a8a8fd2424a23bba7ae27` for PR head
`598bd854a0a8b2bff69725f0dbff03283bfa6bbe`. Both the family job
153936362958 and replay measurement job 153936363556 hit the same ceiling.
The web and Node artifacts both measure 2,932,371 B and have SHA-256
`3dfe9302513b530aeeff510a56babb77497f088138100c6d700c45152d976744`.
This build includes the refresh scope accounting for disjoint pending asks.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bybit | 2932371 | 2931712 | 2942976 | 2942976 | 10605 |

## 2026-12-17 — TEAL-81 scoped causal orders proofs (#4386)

Rust SDK run 49947163691 sealed these six families at merge source
`f1214ed9f5b9d24efe6b036de772ec5d1596acc1` (PR head
`56975b1b31e1873a13df0fddcbdd5cfd2a3524fd`, master
`b1cf49bcec283f4dbe76ea85e268ea2114065a31`). The build includes scoped
causal token proofs and the updated refresh scheduler. Rule 17 restores the
10 KiB reserve with KiB rounding.

- bingx job 153950688967, matching web and Node SHA-256 `595d51731f61935d3662ed51fc5ff48cfe178ad841f1008b0134d176f00deb91`.
- bitget job 153950689016, matching web and Node SHA-256 `a60c59c09c469399b4a4aa2b6bba1103596df3991925075d4d3a3c19dbca6c5e`.
- blofin job 153950689010, matching web and Node SHA-256 `54e931b8eefbfb212c5d87c1b114c55b01e7a522a5191dc51a7a5fc0de0e57c1`.
- okx job 153950689190, matching web and Node SHA-256 `b3b5aece93583c3ab5a52ec5de1b25bd16211c3c1a6e4c5d024e91fdef92ea37`.
- paradex job 153950689251, matching web and Node SHA-256 `c54d9785b1ddc67a6f1c0cce9452f45153b96b8b6cc83407dd05d4c1caf07751`.
- phemex job 153950689083, matching web and Node SHA-256 `8ecf1d313f3a49097e7496bf34916d4c7f7331e3de20900c6b0749ae9645ed95`.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| bingx | 2598090 | 2596864 | 2609152 | **2609152** (+12288) | 11062 |
| bitget | 3137893 | 3136512 | 3148800 | **3148800** (+12288) | 10907 |
| blofin | 2365131 | 2361344 | 2375680 | **2375680** (+14336) | 10549 |
| okx | 2393039 | 2388992 | 2403328 | **2403328** (+14336) | 10289 |
| paradex | 2577586 | 2577408 | 2588672 | **2588672** (+11264) | 11086 |
| phemex | 2413473 | 2412544 | 2423808 | **2423808** (+11264) | 10335 |

## 2026-12-17 — TEAL-81 combined causal orders proofs (#4386)

Rust SDK run 49948559891 measured the combined module independently in
jobs 153955260088 and 153955260067 at merge source
`462013e3729412cfc42a4979912d448aecc94ee2` for PR head `e2c34a8959`.
Both jobs measured 19,802,640 B for web and Node, all with SHA-256
`7fe10da41c49c0ad492a98088b09ae85835bbf8b4965284b5d4ac4b0ecdc438a`.
The build includes causal orders refresh handling in the combined engine.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19802640 | 19781632 | 19813376 | 19813376 | 10736 |

## 2026-12-17 — TEAL-81 refresh compatibility and recovery hardening (#4386)

Rust SDK run 49950979813 measured these family overruns at merge source
`aa5932b5b24e876d91a38cc6bc1549aa26f10444` (PR head `16dabb8ebc`,
master `608601a13d`). Rule 17 restores the 10 KiB reserve with KiB rounding.

- binance check 153963667223, matching web and Node SHA-256 `65fa1ff9acba5813ab4c4184a68c49efe3eacd166ce6600cf0e3a35526a03ccc`.
- coinbase check 153963667466, matching web and Node SHA-256 `a15d7afebe155db53f6350728949781be5a439ea54b3e3ff8003446a5e4b8978`.
- kucoinspot check 153963668113, matching web and Node SHA-256 `7ea66c9bdc1ae215e5331e9715af12c53f047aa44e56d014ba737ae878cdfa03`.
- txflow check 153963667527, matching web and Node SHA-256 `2d213b61b5c52af45142bc46ba937646a1865ead05df0ad476ff2026531587c1`.
- woo check 153963667607, matching web and Node SHA-256 `2785af66f58106b4f23256a83f657aa4c396bae2c8a7199933f7be9ff2f8adca`.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| binance | 2732613 | 2731008 | 2743296 | **2743296** (+12288) | 10683 |
| coinbase | 2598449 | 2597888 | 2609152 | **2609152** (+11264) | 10703 |
| kucoinspot | 2857987 | 2856960 | 2869248 | **2869248** (+12288) | 11261 |
| txflow | 2411537 | 2409472 | 2422784 | **2422784** (+13312) | 11247 |
| woo | 3127727 | 3126272 | 3138560 | **3138560** (+12288) | 10833 |

## 2026-12-17 — TEAL-81 combined replay budget (#4386)

Rust SDK run 49959554336, combined jobs 153992132616 and 153992132720, measured
19,815,864 B for web and Node at PR head `47e318fd10`. The sealed SHA-256
was `21b48599c2b41b9876dda17470386220b104d38b6800d377e1ea11170904b5f2`.
The artifact exceeded the existing cap by 2,488 B. Rule 17 restores the
10 KiB reserve with KiB rounding.

| module | measured B | cap before | rule-17 target | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: | ---: |
| combined | 19815864 | 19813376 | 19826688 | 19826688 | 10824 |

## 2026-12-17 — TEAL-81 merged-tree family measurements (#4386)

Rust SDK run 49969116960 measured the modules at PR head `e1a231d1ad`.
The downloaded web and Node artifacts matched byte-for-byte for each family.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | job | measured B | cap before | cap after | reserve B | web and Node SHA-256 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| bitunix | 154023403773 | 2272446 | 2271232 | 2283520 | 11074 | `05fde171698d8439e06223fa420ecabb87603ec906be9ce05ad4d719140ad289` |
| mexc | 154023404183 | 2223624 | 2223104 | 2234368 | 10744 | `a2fd02e7d4b97f6d347efb67868d5f515770ec7f6004aef5c66eea59b6778634` |
| asterdex | 154023403827 | 2572569 | 2572288 | 2583552 | 10983 | `c44c93c990d0228e0e0ed18292fea58565de07ebbd4fb91daab411cab28f413a` |
| kraken | 154023404276 | 2544654 | 2543616 | 2555904 | 11250 | `82f81e399c4986cab2a738ad724b1ddaec48b67d9ca361511c3c9134d1f3792e` |
| kucoin | 154023404386 | 2142000 | 2141184 | 2152448 | 10448 | `818078eefbd4ccb70b1302087b2b497593b9922c2e57d214c2d08a3e1799ff13` |
| bitrue | 154023403878 | 2167237 | 2166784 | 2178048 | 10811 | `86d21d7d5701652f190198eb346e2a8813b4a8fa972b0022abc9ea89daf62be1` |
| cryptocom | 154023403876 | 2071804 | 2071552 | 2082816 | 11012 | `a3bdfd7dc41274ac066fca2d65dbe48e78508f06fbe56b49129826baa9c37beb` |

## 2026-12-17 — TEAL-81 Bitget retry-scope measurement (#4386)

Rust SDK run 49971450211 at PR head `3a19500ab8` measured 3,149,291 B
in family job 154031356629 and replay jobs 154031357183 and 154031357029.
Both replay jobs report matching web and Node SHA-256
`cf257a382ba30aca98d335f94e2d1df2e76a7d6e0d4408cc5c30745f3d0b29db`.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| bitget | 3149291 | 3148800 | 3160064 | 10773 |

## 2026-12-17 — TEAL-81 combined retry-scope measurement (#4386)

Rust SDK run 49971450211, combined jobs 154031355491 and 154031355413, measured
19,845,902 B for web and Node at PR head `3a19500ab8`, both with SHA-256
`421b6a0292fe3804685926fe39491f4e4a77e3d823901927b06bce4c368d82ab`.
Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| combined | 19845902 | 19826688 | 19856384 | 10482 |

## 2026-12-17 — TEAL-81 Backpack, WEEX, and ApexOmni measurements (#4386)

Rust SDK run 49973625189 measured the following families at PR head
`1152832529`. Family and replay measurements agree. The replay web and Node
hashes match. Rule 17 restores the 10 KiB reserve with KiB rounding.

| module | family / replay jobs | measured B | cap before | cap after | reserve B | web and Node SHA-256 |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| backpack | 154038626118 / 154038626661 | 2400415 | 2399232 | 2411520 | 11105 | `da98615f36b9be275125cf31b19e44d90c3c0feb5e9b3d4f1aa973ed53943e50` |
| weex | 154038626374 / 154038626704 | 2288545 | 2287616 | 2298880 | 10335 | `89fc5542788aed026f0f56e9e5440edae905eaa422eb9290ca38ca8f692a33f8` |
| apexomni | 154038626184 / 154038626668 | 2370685 | 2369536 | 2381824 | 11139 | `4c5d4cdf36707fd8916ec20eecff50ce36878daf8a082e4a3c19544973896eec` |

## 2026-12-17 — TEAL-81 Bybit and Hyperliquid cooldown measurements (#4386)

Rust SDK run 49984442374 measured these families at PR head `ae348ce700`.
Family and replay sizes agree, and replay web and Node hashes match.
Hyperliquid Spot reuses the same family binary. Rule 17 restores the 10 KiB
reserve with KiB rounding.

| module | family / replay jobs | measured B | cap before | cap after | reserve B | web and Node SHA-256 |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| bybit | 154074092342 / 154074092538 | 2944058 | 2942976 | 2955264 | 11206 | `f05577e463d660d3c4ff625d68e18a2dcb42507270055f58516f2eb7dd979dd1` |
| hyperliquid | 154074092419 / 154074092688 / 154074092602 | 2647243 | 2647040 | 2658304 | 11061 | `5eb9e3d16ebabb03970e83fb9bf4f69eb04be3e67cba1691f9bb987a9942035b` |

## 2026-12-17 — TEAL-798 background issuance host hook (#4407)

Rust SDK run 50108228850, derive job 154499279560, measured optimized web
and Node modules at PR head `3a0e79e7dcf99aa5fd4633e0f19cf424be4e43f7`
(CI merge `916d9cc428c208138ca25d7264fc013f33db0da7`). The shared WASM
host hook adds the background-issuance callback/export to family packages.
The sealed artifacts 17141956370 (derive) and 17142221088 (orderly,
job 154499279352) passed `update-wasm-caps.mjs` validation
against the measured build inputs, run and source; Rule 17 restores the
10 KiB reserve with KiB rounding. Growth requires independent CLEARs.

| module | measured B | cap before | cap after | reserve B | web and Node SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| derive | 2178004 | 2177024 | 2188288 | 10284 | `07ee7864ad0763df0f8da45e91fe6b5bef3f20b4b2e349765ef759b2225b3701` |
| orderly | 2024388 | 2023424 | 2034688 | 10300 | `0dee65e5df86af31a735dfc62ccee3bce4ae7e0e443a63536b205b73bf1d8ab6` |

Replay measurement jobs 154499280443 (derive) and 154499280454 (orderly)
reported the same module sizes and hashes, failing on the same byte ceilings.

## 2026-12-18 — TEAL-755 BloFin mark default and reported sources (#4420)

Rust SDK run 50231284955 at PR head `beffec27b621fe50cb255635f6473084cc56643a`
measured the BloFin family web module at 2,376,314 B (SHA-256
`2488c50022c277a7a832c4f31a749b580a846fbf13db374eb87d26bd1b5788bf`) in the
[family job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50231284955/job/154922390953)
and the
[replay measurement job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50231284955/job/154922391263),
634 B over its 2,375,680 B cap. The growth is the stop-loss mark default and the
reported tp/sl trigger types published by `map_orders`. Rule 17 adds the
10,240 B reserve and rounds up to a KiB.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| BloFin | 2376314 | 2375680 | 2386944 | 10630 |

## 2026-12-18 — TEAL-868 BloFin protective cancel fencing and chunk put-backs (#4432)

Rust SDK run 50296606851 at PR head `f8ca924a9cf676189629044af9f7f12a130d5eb8`
measured the BloFin family web and Node modules at 2,387,889 B (SHA-256
`cbdbdc739f47209d0d90a62f130f5d2c99b515dcbfd0f6a787b1e01a15f33cce`) in the
[family job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50296606851/job/155141058749)
and the
[replay measurement job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50296606851/job/155141061000),
945 B over its 2,386,944 B cap. The growth is the kept-leg release check
(`KeptProtection`), the per-chunk put-back ordering (`add_cancels_and_restores`) and
the multi-opposite merge refusal. Rule 17 adds the 10,240 B reserve and rounds up to
a KiB.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| BloFin | 2387889 | 2386944 | 2398208 | 10319 |

## 2026-12-18 — TEAL-868 combined cap after merging master (#4432)

Rust SDK run 50306872299 at PR head `5d47461b99f0f46ff4df1ff2c6cd0cdbc4c8175b`
(the TEAL-868 BloFin fencing merged with master `c00327e7`) measured the combined web and
Node modules at 19,893,210 B (SHA-256
`bf640cc89365512a60ce80e40ae8b552b018cb59908a08a65b7327231fb37dc8`) in the
[replay combined consumers job](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/50306872299/job/155175924978),
2,010 B over its 19,891,200 B cap. The growth is the BloFin kept-leg release check,
per-chunk put-back ordering and split-merge refusal, which the BloFin family entry above
already covers. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| combined | 19893210 | 19891200 | 19903488 | 10278 |

## 2026-12-18 — TEAL-868 owed put-backs on an early stop (#4432)

Commit `2e2ab52bd1` (TEAL-868 Codex r5 and Claude r5 fixes) measured locally with the
pinned binaryen 132 `wasm-opt` and `sdk-rs/harness/build.sh`. The BloFin family web and
Node modules measured 2,404,055 B (SHA-256
`c0f6253df03e2fdc1bd10783b0ee013108e3403d558474bb32fd460c65784970`), 5,847 B over its
2,398,208 B cap. The combined web and Node modules measured 19,903,971 B (SHA-256
`dc1dd37641808a28d1b8bddfc9a5b7ddf3ed6ffb131b2b1766579c8430ddac43`), 483 B over its
19,903,488 B cap. The same local build of the previous head `c2f5636455` measured
2,394,847 B and 19,895,834 B, so the growth is 9,208 B and 8,137 B. It comes from
master-order chunk interleaving, split-prefix withholding, the withheld-symbol journal note
and the put-backs still sent when the command stops early. Rule 17 adds the 10,240 B
reserve and rounds up to a KiB. The PR's CI family and combined jobs give the
authoritative measurement.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| BloFin | 2404055 | 2398208 | 2414592 | 10537 |
| combined | 19903971 | 19903488 | 19914752 | 10781 |

## 2026-12-19 — TEAL-892 skipped put-backs after a refused cancel row (#4437)

Commit `7f2b71bdb4` measured by its own CI (`Rust / replay combined consumers`, run
50462004502, job 155704158241): the combined web and Node modules are 19,917,452 B, 2,700 B
over the 19,914,752 B cap. Master `c5c059a607` measured 19,914,654 B in run 50432275291, 98 B
under that cap, so this PR's growth is 2,798 B. It comes from tagging each put-back with its
kept leg, dropping it when the cancel row is refused, and settling and naming the dropped
write. BloFin measured 2,409,766 B (master 2,407,044 B), under its 2,414,592 B cap, so its cap
is unchanged. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.

| module | measured B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| combined | 19917452 | 19914752 | 19928064 | 10612 |

## 2026-12-19 — TEAL-922 break-even replacement after a failed cancel (#4444)

Commit `c1ea017179` measured by its own CI family artifacts (run 50497859345) against master
`71b006e917` (run 50493942330). Every family grows by 2,919 to 4,792 B, most by about 3,490 B.
The growth is in the shared exec crate: the record of an unconfirmed cancel, the message naming
the old stops still open, the combined outcome of two failures, and the pre-cancel preparation
check. Nine families had less reserve left than that. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. Families still under their caps are unchanged.

| module | master B | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| bingx | 2606313 | 2609811 | 2609152 | 2620416 | 10605 | `53d753100df6c477003ec33fdf1bfaccc8290a7ae7af22327cf17719d7f267ac` |
| bitunix | 2320410 | 2323906 | 2321408 | 2334720 | 10814 | `caf9a78981c6631b11d19c14c8394659cd98cfe008b06ea6690095bebb4fd5de` |
| grvt | 2392907 | 2396392 | 2393088 | 2407424 | 11032 | `df44b52a981a3aecf31afa029c20135ae324271b9a930cef4ffa670d5114a709` |
| kucoinspot | 2866386 | 2871178 | 2869248 | 2881536 | 10358 | `a368dc1b5126ad75d60237155b3824d90261b33071ccc704b2fe98b104803969` |
| okx | 2401628 | 2405112 | 2403328 | 2415616 | 10504 | `10fe8343ff315221b208b43f3a0c872bfd22d0b8614c170062eb7a2cf32a80ae` |
| paradex | 2585521 | 2589023 | 2588672 | 2599936 | 10913 | `332a79046f264be51fb7d16fac6e00232318962301f9e271972b1f58d5cc0cec` |
| phemex | 2423695 | 2427101 | 2423808 | 2438144 | 11043 | `7f2ae7bb8c97317563cecf39d43e76e6826e2f07bca827594afd11b485a94d74` |
| polymarket | 1896289 | 1899775 | 1896448 | 1910784 | 11009 | `69dc1b8ab55e41379a50601aed642682a279ee07c0cc33046bc4429be75ac86a` |
| woo | 3136221 | 3140975 | 3138560 | 3151872 | 10897 | `a58b19966559736d8024a43e3de1a840de8d6262823c0acc0740281f5b42dcf0` |

The review follow-up adds the unknown-outcome wording and keeps the venue details of a failed
call. Bitget and Coinbase had 669 B and 755 B left at `c1ea017179`, too little for it, so they are
raised from the same measurements.

| module | master B | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| bitget | 3156019 | 3159395 | 3160064 | 3170304 | 10909 | `4a03a171091a37a57b32d997f2edc81f60a54aa0613e588032eec5258f6b95c2` |
| coinbase | 2604907 | 2608397 | 2609152 | 2619392 | 10995 | `f9c05f28d373eb8480e7a0ed6c06abc2acddbd60457d824c1667610e4b7cf494` |

## 2026-12-19 — TEAL-929 break-even waits out the order fence (#4445)

Commit `4ce1a774c8` measured by its own CI family artifacts (run 50506249999). The growth is
the replacement stop's retry loop in the shared exec crate and the `ORDER_FENCED` cause.
Families over their cap, or with under 1 KiB left for the review follow-up, are raised. Rule 17
adds the 10,240 B reserve and rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| asterdex | 2583375 | 2583552 | 2593792 | 10417 | `d28a156652ca992e1c7bf1e30125ada3e3fa0808d41a5a9175e0701d531ff485` |
| binance | 2743894 | 2743296 | 2754560 | 10666 | `fffed4efa7e4ae323be57248ae90ce97c8327b807dbe570e1976ea0b49b14c1c` |
| bitrue | 2177739 | 2178048 | 2188288 | 10549 | `485c66b70fbee7993b9d431fac841fb1d859e845f9cccb795c03d7a0c3619f5f` |
| blofin | 2416162 | 2414592 | 2426880 | 10718 | `5abb9ff6930aae403c8675947918f074059f02ae492f15a615fbffad2e1199f8` |
| bybit | 2956296 | 2955264 | 2967552 | 11256 | `2359474f0aeb375d61eda23bc06e25176572243032847644c9a11ccb0a113213` |
| kucoin | 2151923 | 2152448 | 2162688 | 10765 | `3f16e8939253fc523eb022e22fe4037cfffb78d58c8056be80e4923bf3e1b23d` |
| mexc | 2234117 | 2234368 | 2244608 | 10491 | `60c80551644b4a511e2d12b9baa715c0040652afd552fc49e1b48510916a2b14` |
| txflow | 2423782 | 2422784 | 2434048 | 10266 | `05e65e316d63ed50b79a6ef4fc8071be541d060328ee6bdb744c32ee95e1f268` |

## 2026-12-20 — TEAL-933 order lists marked stale across a stream gap (#4447)

Commit `c09f0f5828` measured by its own CI family artifacts and combined job (run 50551291153,
job 155981444136). The growth is the shared engine's gap tracking: which sockets carry orders, and
which parts of the account were listed since. Two later commits add a few conditions and a Bybit
re-read. Modules over their cap, or with under 1 KiB left for those, are raised. Rule 17 adds the
10,240 B reserve and rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| apexomni | 2381118 | 2381824 | 2392064 | 10946 | `74e04344ead68c7ccc1828bb851c666c184d55b92302d0a0e224fed184d8f2a6` |
| backpack | 2410906 | 2411520 | 2421760 | 10854 | `8f1e8c4832842df00fc9269f877db99ca848c5a6a8c61f4426e64d3f910d88b2` |
| cryptocom | 2082908 | 2082816 | 2094080 | 11172 | `c433cdb846269c8e0c66eefc6c4137f035894471985c43d9f82e7a0b794f0aae` |
| hyperliquid | 2658293 | 2658304 | 2668544 | 10251 | `1b9bd941362c9df62f770de7b0393ea1fddbf5ddc8c3d0f451394d9aa658b3d6` |
| kraken | 2556064 | 2555904 | 2567168 | 11104 | `5aee21521462f2bd2eaaa796e5aa15677d4757f78eb1dbef90d927ad98a99e7a` |
| lighter | 2591950 | 2592768 | 2603008 | 11058 | `a8d95bee35f664ddf24563784e951af6d19eba76459508049e352e3f523eea6e` |
| weex | 2298285 | 2298880 | 2309120 | 10835 | `e26393ecf0554e8b60cc96abf53f14e63cc5f82384b6e9eff47a62582e693731` |
| combined | 19931946 | 19928064 | 19942400 | 10454 | `37b17bda1bffc2008db32e778f0e08eb39eeb0c734898bd81bec19e8d6beb8ef` |

## 2026-12-20 — TEAL-939 whole-position stops on BloFin, Bitunix and WOO (#4451)

Commit `b8b966ee07` measured by its own CI combined job (run 50615899768, job 156183024353), 274 B over
the cap. TEAL-933 left 10,454 B under it when it was measured. Rule 17 adds the 10,240 B reserve and rounds
up to a KiB. The WOO commit that follows is small and uses that reserve. Families are unchanged: woo,
bitunix and blofin have 5,615 B, 6,097 B and 9,264 B left.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 19942674 | 19942400 | 19953664 | 10990 | `77d1f2e1a4fffd3f4903952fe103234e924b6fbbe06353be9c04812ec930d900` |

## 2026-12-22 — TEAL-930 order outcomes after the command deadline (#4477)

Commit `a7c33702532`, built by CI as merge `f88ba37f4332`, measured by its own CI family artifacts
(run 51055635684). BloFin, Derive and Orderly are 1,502 B, 1,369 B and 1,656 B larger than on master.
The growth is attributed to the nuke cleanup port plumbing every family links (`Chase::cleanup_port`,
`ChaserBook::stop_for_nuke_with_port`, and TWAP's `stop_for_nuke_with_port`/`terminate_all_with_port`/
`ShutdownWindow.port`, which `native/nuke.rs` now calls in wasm too), the `Pending::success_message`
refactor and, for Orderly only, the new `Pending::Trade` arm in `on_sign_error`; it was not measured
separately. The deadline-report code itself is native-only (`cfg(not(target_arch = "wasm32"))`). The later commits change only the native host. Rule 17 adds the
10,240 B reserve and rounds up to a KiB. Other families passed their caps and are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| blofin | 2427870 | 2426880 | 2438144 | 10274 | `864256ad307a92d877a728d441fda49f22b0d96f28db0b8f2683be893d99c3c3` |
| derive | 2188676 | 2188288 | 2199552 | 10876 | `00af2a22b2a0ffe8bf9af1e076ed3ccb63e983271a67f0e3c972c102a8c647ea` |
| orderly | 2036123 | 2034688 | 2046976 | 10853 | `cefd1951424cf199a03054e3a2607858fb9cf160f365ba1475fbe7a79a8bdf9c` |

## 2026-12-22 — TEAL-1006 causal open-orders read on ApeX Omni, AsterDEX and Binance options (#4515)

Commit `fc6c6f5e648`, built by CI as merge `b66b538`, measured by its own CI family artifacts (run
51217036400). ApeX Omni is 7,824 B and AsterDEX 10,614 B over its cap; both now commit their orders
reads through the shared read covers. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other
families passed their caps and are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| apexomni | 2399888 | 2392064 | 2410496 | 10608 | `fb25d0449d0f608c6125be6bc2f75ba7c1266c30d5d26c77aa38fe4b38be2876` |
| asterdex | 2604406 | 2593792 | 2615296 | 10890 | `a5197d775827cdfcc9ceb4c7ae08438d56b466aa686f6915cfa29463785e0013` |

## 2026-12-22 — TEAL-756 OKX Spot and OKX Demo Spot (#4361)

Commit `c704c15308` measured by its own CI family artifacts (run 51078200838; okx job 157718126841,
orderly job 157718126966). The okx growth is the cash Spot catalogue, balances, orders and history that
both new venues share. Orderly passes a cap that was nearly full; this PR changes only shared registry
and metadata code there. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families fit
their caps, and so does the combined module: 19,891,716 B at `1987610124` (run 51074353480).

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| okx | 2427189 | 2415616 | 2438144 | 10955 | `614aa630992e38ad4702118fcedd3e6867025663b4ee6e06d5dc4454cf53cdb8` |
| orderly | 2034861 | 2034688 | 2045952 | 11091 | `547877b2c012fa5806664134ef29cf3277da4a5493a54c77f1f48e818088d418` |

Merged with #4477, whose Orderly cap of 2,046,976 B is higher and is the one kept.

## 2026-12-23 — TEAL-756 Bybit after merging master (#4361)

Commit `1d3ffedc04`, built by CI as merge `5b69d85` with master `95ec9b3005`, measured by its own CI family
artifact (run 51273296171; bybit job 158384012587). Bybit is 201 B over its cap. Master alone measured
2,967,359 B, 193 B under it; this PR adds 394 B. It changes no Bybit code, only the shared venue lists every
family links (registry, metadata, symbols, chaser and enforced risk); the growth was not split between them.
Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families passed their caps and are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bybit | 2967753 | 2967552 | 2978816 | 11063 | `7c53e28f129337d3f4e72a06fdd7ab020ec116714071edb0846916ef12ba7c19` |

## 2026-12-23 — TEAL-1006 causal open-orders read on Crypto.com and Backpack (#4520)

Commit `03d897217d1`, built by CI as merge `34254e6`, measured by its own CI family artifacts
(run 51228050639). Backpack is 8,126 B and Crypto.com 7,422 B over its cap; both now commit their orders
reads through the shared read covers. They grew 16,269 B and 15,911 B, close to what WEEX (17,240 B) and
Bitrue (15,159 B) measured in run 51222360337, so most of it is attributed to the engine's shared cover
code, which each family links on its first use; it was not measured separately. Trimming came first: it
took 501 B off Backpack. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families passed
their caps and are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| backpack | 2429886 | 2421760 | 2440192 | 10306 | `879bb08eb86b3c70900a9bbdce24b4ca1e27cde6049af4e4ae96865608e60faa` |
| cryptocom | 2101502 | 2094080 | 2112512 | 11010 | `661675ddf98faf9a7b6c2f03f2f84696b39e48919db3d5a8c162480f3936906e` |

## 2026-12-23 — TEAL-1006 causal open-orders read on Derive and Bitrue (#4522)

Commit `b4da715612a`, built by CI as merge `9534f5b`, measured by its own CI family artifacts
(run 51230750659). Derive is 39,422 B and Bitrue 13,016 B over its cap; both now commit their orders reads
through the shared read covers. Against run 51217036400, Derive grew 50,285 B and Bitrue 15,159 B. Derive
is larger because it now builds with the engine's `order-locks` feature, which the causal read needs and
it did not have; that share is attributed, not measured separately. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. Other families passed their caps and are unchanged.

This corrects the #4520 entry above, which attributes most of that growth to shared engine code. Comparing
function sizes before and after shows at least 5,873 B of added functions common to Backpack, Crypto.com,
WEEX and Bitrue; the builds carry no names, so the rest is not split between engine and venue code.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| derive | 2238974 | 2199552 | 2249728 | 10754 | `e14e72d80b876e8779d9d8cbe0608b302d7da24f9e67c48982bb73748ac393d2` |
| bitrue | 2201304 | 2188288 | 2211840 | 10536 | `5a1987cd9d2cddcaa932f3e0fbeb26b5bdc6bcf462b88c555faa696e647be5d8` |

## 2026-12-23 — TEAL-1006 Derive read order and rate-limit wait (#4522)

Commit `b841d492a3b`, measured by its own CI family artifact (run 51281263311). Derive was 2262809 B at
`a9a8fec7ed9` (run 51275488371), 13,081 B over its cap. Sharing the trading reply type instead of adding a
second one brought it to 2241681 B, 2,707 B above `8de7143608a` (run 51240993343). That is under the old
cap, but leaves less than the reserve. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other
families are unchanged.

The CI drop is 21,128 B; the same change measured 4,115 B on macOS, where this code links to 2260594 B. A
local build is therefore no guide to this family's cap.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| derive | 2241681 | 2249728 | 2252800 | 11119 | `4dd4a5f941f3ce07717fef308722f2c6e2208c685243c151b50239c27e3f0f97` |

## 2026-12-22 — TEAL-935 order freshness after a reconnect (#4482)

Head `9ccc5481c6`, measured by its own CI family artifacts (run 51026690374, merge ref `1a6ce1cb11`, whose tree
equals the head's). The growth is the shared engine's freshness generation and unreadable-order notices, the
nuke's cancel-by-id fallback, and the OKX and Phemex coverage holds. Modules over their cap, or with under
1 KiB left, are raised. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families are unchanged
and the master bot restores their reserves; combined keeps 53,580 B.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| blofin | 2429191 | 2426880 | 2440192 | 11001 | `cf929fc2783e0babc69fcb7eaeb498df7523f8ebbe934ad513e657cad1691b1c` |
| derive | 2190081 | 2188288 | 2200576 | 10495 | `f845ba0a20266906b7c259f9011b03211c7fd8c9361d6b5292f4b9896fea8062` |
| kucoinspot | 2881644 | 2881536 | 2892800 | 11156 | `5060994757696e19eba69f3b799b905ccfa8c3a525421ca7efbab8654fcb7dcd` |
| okx | 2418587 | 2415616 | 2428928 | 10341 | `e45af4f4d4dbbf3a9267e14a5fa6598b81e1f37541a66b32d2d32c2595e65bd5` |
| orderly | 2037212 | 2034688 | 2048000 | 10788 | `ab7822f6ceb5826f264f358b715decf7056127905007fbcfdd9e776c601b0a50` |
| phemex | 2442689 | 2438144 | 2453504 | 10815 | `24b10a88e33022532f0c68827b7f4a745d06255e2774c5e37b0af60a21e594a4` |
| woo | 3151315 | 3151872 | 3162112 | 10797 | `10361f01444dd4e4914ec4d35a277aed30484fefc9c5baee4d740d3d029f7e38` |

## 2026-12-23 — TEAL-935 bitrue after the master merges (#4482)

Head `1d2e717301`, measured by its own CI family artifacts (run 51232923616, merge ref `4aa92105ab`). Bitrue
measures 2,189,164 B (web and Node), 876 B over its 2,188,288 B cap: it passes on master, so the growth is this
PR's shared engine and resident changes. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Every other
family in the same run fits its cap; the master bot restores their reserves.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitrue | 2189164 | 2188288 | 2199552 | 10388 | `2a828ee4626f58d0af6d76681505b434282c478e2505ac477dee592c7e3850a3` |

## 2026-12-23 — TEAL-935 bitget after the TEAL-1034 master merge (#4482)

Head `79a11dc264`, measured by its own CI family artifacts (run 51254380229, merge ref `301a6679d8`). Bitget
measures 3,170,317 B (web and Node), 13 B over its 3,170,304 B cap; master at `424b233866` measures 3,167,144 B,
so the growth is this PR's shared engine and resident changes on top of master's. Rule 17 adds the 10,240 B
reserve and rounds up to a KiB. Every other family keeps its cap.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3170317 | 3170304 | 3181568 | 11251 | `494c0b23423c6e5c04706675bdeb2b1488b7f17782520d653e60993829eddb63` |

## 2026-12-24 — TEAL-935 okx and paradex after the #4583/#4585 master merge (#4482)

Head `790daa8359`, measured by its own CI family artifacts (run 51505165940, merge ref `235767eca7`). Both
modules are this PR's engine and resident growth on top of master's limits; rule 17 adds the 10,240 B
reserve and rounds up to a KiB. Every other family fits master's limits; combined is unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| okx | 2430918 | 2423808 | 2441216 | 10298 | `8584a72ee3e58ea65edc032a87b28e1caaf26f80fd14798ad0598c424578231a` |
| paradex | 2607390 | 2607104 | 2618368 | 10978 | `097912a8d5c9dd3231f7a50789203d3ffc8fab0298fc25ec5d914d4c0ac3cef4` |

## 2026-12-24 — TEAL-935 phemex after taking master's caps (#4482)

Head `33a02eba59`, measured by its own CI family artifacts (run 51506676966, merge ref `49c187e3c4`). Phemex
measures 2,453,460 B (web and Node), 4,052 B over master's 2,449,408 B cap, from this PR's Phemex coverage
holds and shared engine growth. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Every other family
in that run fits its cap; combined is unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| phemex | 2453460 | 2449408 | 2463744 | 10284 | `c97249267f418fdbe671fc99a5ced49e44d61700eccd3baa2078dd285f440990` |
## 2026-12-23 — Paradex device join proof (#3583)

Commit `aadd1c77f` links the `hosted-join-proof` device recipe into the Paradex family, as GRVT, Lighter,
Hyperliquid and Backpack already do. Measured by CI at `7eff31594c4`: Rust SDK run 51527591625, job
159246882697 (`Rust / wasm family (paradex)`); the web, Node and replay outputs are identical. Rule 17 adds
the 10,240 B reserve and rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| paradex | 2641155 | 2607104 | 2652160 | 11005 | `b4b20844188a1142648159db440e3161dcb50667e0c334186ed8096ec498ab63` |

## 2026-12-24 — Bybit ticker interest with algo store reads (#4507)

Bybit streams only the tickers a host names and reads a price again before an algo uses an old one
(TEAL-943). Merged with the incremental algo store reads (TEAL-1021, #4513) it is 727 B over its cap.
Measured by CI at `3764c6c6f4`: Rust SDK run 51589927113, job 159453630058 (`Rust / wasm family (bybit)`);
the web, Node and replay outputs are identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.
Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bybit | 3033815 | 3033088 | 3044352 | 10537 | `b0a32747cd99289f211b404690c4df859ac5c5c18a77aed70694a34ab5475a5e` |

## 2026-12-24 — Hyperliquid edits of partly filled orders (#4655)

A limit edit now reads what is left of the order before sizing it, and cuts the new order for a fill that
lands during the edit (TEAL-1185). That puts the family 6,046 B over its cap. Measured by CI at
`719907d7528` merged into `b2f2826cf05`: Rust SDK run 51620671163, job 159556597085
(`Rust / wasm family (hyperliquid)`); the web, Node and replay outputs are identical. Rule 17 adds the
10,240 B reserve and rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| hyperliquid | 2691998 | 2685952 | 2702336 | 10338 | `f70254eab5de11de5df9b9c65f823af0291ec72b814bbcdceb008fd85728e52a` |

## 2026-12-24 — TEAL-1158 Bitget kept-size read-back (#4628)

Commit `8438863a959` reads a stop back after an edit of both its price and size. Measured by CI in Rust SDK run
51592636803, job 159462476484 (`Rust / wasm family (bitget)`), 2,251 B over the cap; the web, Node and replay
outputs are identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3188939 | 3186688 | 3200000 | 11061 | `c34fcd6c235d5b6f49b74f8913070e796d9ea67cc62ac37120b2c775a8cf7761` |

## 2026-12-24 — Bitget after #4507, #4639 and the rest of #4628

Measured by CI on head `355b9dbfbbe` merged with master `6b6237106ff`, in Rust SDK run 51620194085, job 159555322456
(`Rust / wasm family (bitget)`), 3,357 B over the cap; the web, Node and both replay jobs give the same size. Rule 17
adds the 10,240 B reserve and rounds up to a KiB. Other families are unchanged.

This raise includes, from master `e0567c26253` at 3,178,415 B:

| change | growth B |
| --- | ---: |
| #4507 (Bybit ticker interest; shared code), merged | +2029 |
| #4639 (cancel the rest when one named order has to stay), merged | +4155 |
| #4628 (read a stop back after an edit of its price and size, and accept wrapped lists) | +18758 |

#4556, merged since, adds nothing. #4615, #4649 and #4652 are not included; their own CI shows +27 B, +47 B and
+13,152 B, so #4652 needs its own raise on top of this one.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3203357 | 3200000 | 3214336 | 10979 | `83f1f85455fbbb67b896a01903d353f1a32d4e8330e475d23607412f7e43029c` |

## 2026-12-24 — Bitget ticker interest (#4620)

Bitget streams only the tickers a host names and reads the other rows in bulk (TEAL-943). With #4628 merged in
it is 30,153 B over its cap. Measured by CI at `96b2777ae72`: Rust SDK run 51654510183, job 159669457893
(`Rust / wasm family (bitget)`); the replay outputs are identical. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. #4652 is not included. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3244489 | 3214336 | 3255296 | 10807 | `1c8e36f7988915e3697ca803650b8269c8873dc48381723c0a71b75cada22f81` |

## 2026-12-24 — Bitget whole-position stops (#4652)

A full stop on a unified account is sent as Bitget's whole-position type and keeps the other leg (TEAL-1189).
With #4628 merged in it is 2,092 B over its cap. Measured by CI at `9528021a88d`: Rust SDK run 51655665386,
job 159673094164 (`Rust / wasm family (bitget)`); the replay outputs are identical. Rule 17 adds the 10,240 B
reserve and rounds up to a KiB. #4620 is not included. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3216428 | 3214336 | 3227648 | 11220 | `f2da58da65c2de3a2f9da4eaf94427c3ddc02b4a03afc8cc10bd80452b8fe2fe` |

## 2026-12-24 — Exchange cancel events (#4659)

The engine describes an order the exchange ended by itself, and Bitget raises it (TEAL-1190). The shared
code takes four families over their caps, by 1,937 B (BloFin) to 8,659 B (Bitget).
Measured by CI at `3db4f01c7f`: Rust SDK run 51629605623, `Rust / wasm family` jobs 159586184876 (`bitget`), 159586185229 (`blofin`), 159586185335 (`kucoinspot`), 159586185100 (`woo`).
The web, Node and replay outputs are identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.
Other families and the combined cap are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3195347 | 3186688 | 3206144 | 10797 | `873bf55117cb281648e49d941f49dbc42778a95ae6aa1da588f23e67d057a525` |
| blofin | 2450321 | 2448384 | 2460672 | 10351 | `bad5ad306e267cc8c80984c5acaa0e996741e1d329654ff27f37125e3d0879c9` |
| kucoinspot | 2905107 | 2900992 | 2916352 | 11245 | `60f5562cb38db5e79316e824928fe23ecec573609b319ddbc689ba119a951d14` |
| woo | 3174756 | 3170304 | 3185664 | 10908 | `00f1b2d75f54e9b5ef5c94d212debcb58ebb6fc5828324fe561da4db28d9a88b` |

## 2026-12-24 — Exchange cancel events merged with master (#4659)

With master `824de05676` merged into #4659 (TEAL-1190), three families are over their caps: Bitget by 45 B,
Coinbase by 219 B and Bitunix by 2,012 B.
Measured by CI at `aa218db02d`: Rust SDK run 51659444463, `Rust / wasm family` jobs 159685653540 (`bitget`), 159685653626 (`bitunix`), 159685653607 (`coinbase`).
The web, Node and replay outputs are identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.
Other families and the combined cap are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3214381 | 3214336 | 3225600 | 11219 | `77b022a3c74e59ddf3aa159bc1ec01b709f86f8edd4b829708a8ba20c55fb274` |
| bitunix | 2362332 | 2360320 | 2372608 | 10276 | `1fa836f9388eca632d07e86daa3473d5bfeb5b3eba5f7be5a3bad4c8939219bb` |
| coinbase | 2634971 | 2634752 | 2646016 | 11045 | `e78a32e571cc9612b6ca0574b85eb1df67c4e1ab665423779abdc505459e9f8e` |

## 2026-12-24 — Bitget ticker interest merged with master (#4620)

With #4659's exchange cancel events merged in, Bitget is 235 B over the cap this PR set. Measured by CI at
`dd2705603c`: Rust SDK run 51673225689, job 159731268206 (`Rust / wasm family (bitget)`); the replay outputs are
identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. #4652 is not included.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3255531 | 3255296 | 3266560 | 11029 | `6b5bd76a6c81a8b5ec35d275a08763974793b873fc5e9241cf2c969ac069551e` |

The combined module is 6,966 B over its cap in the same run (job 159731267496, `Rust / replay combined consumers`);
job 159731267444 measures the same bytes.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 20085558 | 20078592 | 20096000 | 10442 | `cbbb6b0f175001f82dd6f8e75d54bf542b6091a9cae7a09848beabfa87dff077` |

## 2026-12-24 — Bitget whole-position stops merged with master (#4652)

With #4659's exchange cancel events merged in, Bitget is 2,681 B over the cap this PR set. Measured by CI at
`ff898741a0`: Rust SDK run 51672983290, job 159730823996 (`Rust / wasm family (bitget)`); the replay outputs are
identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. #4620 is not included.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3230329 | 3227648 | 3240960 | 10631 | `94b0481c22050112cb0cf3fd6151f3f524d15985080c6c1c38fb1146830d3798` |

## 2026-12-24 — Combined cap with whole-position stops and newer master (#4652)

With the master commits that landed after the last measurement, the combined build is 257 B over the cap this PR
set. Measured by CI at `c2ebd4cc23`: Rust SDK run 51675338264, jobs 159738659256 (`Rust / combined consumers`) and
159738659261 (`Rust / replay combined consumers`); all outputs are identical. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. #4620 is not included.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 20098305 | 20098048 | 20109312 | 11007 | `78be08d27867d576dad87121dd63c7ef4a2ea07bd92437bcd028f917ed82b8aa` |

## 2026-12-24 — hosted break-even keeps the old stop (#4651)

`be` waits for the exchange to list the new stop before the old one goes (TEAL-1179), which adds about 6 KB
to each family built with EXEC. WOO is 501 B and KuCoin Spot 126 B over the cap. Phemex fits with 2431 B
left and is raised too, because more Phemex changes are coming. Measured by CI at `21a482027d`, merged with
master `e0567c2625`, in the `Rust / wasm family` jobs linked below. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| kucoinspot | [2901118](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51617873195/job/159547161021) | 2900992 | 2912256 | 11138 | `c228609b7526a28b54c4b5f65f8bd07bde24aa373afb66e958b0034fe50819e9` |
| phemex | [2446977](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51617873195/job/159547160997) | 2449408 | 2457600 | 10623 | `bda5210aa7c06e472091de3cc92cbd21a2a1f66ea87700ce237924c296efdc71` |
| woo | [3170805](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51617873195/job/159547161330) | 3170304 | 3181568 | 10763 | `afe00dd36fd6bfcc4b4886c46c3f2849460883b901f99642d6c59fed5e583971` |

## 2026-12-24 — hosted break-even after #4507 (#4651)

Merged with master `b1d5029370`, which includes #4507, Bitget is 3637 B, BloFin 2679 B and KuCoin 80 B over
the cap. The other ten families still fit but have under 1 KiB left; master alone leaves each of them over
3 KB, and `be` (TEAL-1179) takes the rest. Measured by CI at `97d37a6467` in the `Rust / wasm family` jobs
linked below. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Bitget takes 3214336, the cap #4628
also sets for its own growth, so the two PRs agree. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| asterdex | [2623766](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686242) | 2624512 | 2634752 | 10986 | `ce50f56efa45f664274c313f9865e1565962a29d3278a7b5e1f852cd52f08ad8` |
| backpack | [2448697](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686293) | 2449408 | 2459648 | 10951 | `100a1fe5adee48a537ef7049862fa75f34b1b7d36746fdb61895edc6f2e3f81f` |
| binance | [2766984](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686277) | 2767872 | 2778112 | 11128 | `314e22f638b5d6d5f3d0a8fc6274ebdc6035a55382f03d4e48d841439f3dcc19` |
| bingx | [2635010](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686291) | 2635776 | 2646016 | 11006 | `71403b4d604974cc2b70c5dd52d53a6c1e9b4440635baacbcf1ef1fbec8f4942` |
| bitget | [3190325](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686222) | 3186688 | 3214336 | 24011 | `356f40a90760e19623a265319a06bdb9710e54d4b976c0aa83feeab3bcf78745` |
| bitunix | [2350621](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686332) | 2351104 | 2361344 | 10723 | `9f6f3f60f711fd7178fb06f5edd316be98fbce9855f5de5572b81227853427f0` |
| blofin | [2451063](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686305) | 2448384 | 2461696 | 10633 | `af00f9bd31d6273803e69b440165c6e49e05066a364572021ec3ae3e258434d1` |
| coinbase | [2634713](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686228) | 2634752 | 2644992 | 10279 | `90f16f59c87057f339b09ad261c2a4fe25fe88f57b567f83a223aa0ff23d5685` |
| grvt | [2421825](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686317) | 2422784 | 2433024 | 11199 | `c527d1bcf21ec2c9d1abdea0887339ef969317a67952628d11ab8595978dea33` |
| kraken | [2576702](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686431) | 2577408 | 2587648 | 10946 | `dd6f31fa9d11c3e9e288b4cc37a2e0c6786adbb03f8b99564fed47becc0dc630` |
| kucoin | [2177104](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686389) | 2177024 | 2188288 | 11184 | `c46095c7519a09aa47c28c7d9952edf6bddf0e1bfb77823030e3874eae7282c9` |
| lighter | [2614877](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686370) | 2615296 | 2625536 | 10659 | `ed8a95a2e2fc8fecde3e955b30f651f2c84a3a332441029927d7cfe54518c36b` |
| okx | [2430277](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51627632808/job/159579686452) | 2430976 | 2441216 | 10939 | `d940b43c3d3b52552f5dd58dd8cee523711242ce41da39ef76e64017463c7af2` |

Merged with master `5efe90cc2d`: Bitunix keeps 2361344 above, the higher of this cap and the 2360320 from
#4567, and Hyperliquid takes the cap from #4655.

## 2026-12-24 — WEEX for hosted break-even (#4651)

Merged with master `e0d52f1952`, WEEX is 36 B over the cap; the other 27 families fit. Measured by CI at
`c902cb973f` in the `Rust / wasm family (weex)` job linked below. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. Other families are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| weex | [2320420](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51654515271/job/159669623438) | 2320384 | 2331648 | 11228 | `835f20538e9b66cc6d41f5d77218d799b26a0526f0dd2bf17da9ae6b923fe20f` |

## 2026-12-24 — #4651 merged with master

Master's #4659 raised Bitget, Bitunix, BloFin, Coinbase, KuCoin Spot and WOO on its own measurements. This merge
takes the higher of master's cap and #4651's cap for each family: #4651's for BloFin, master's for the other five.
Families only one side changed keep that side's cap. CI on this merge measures the combined sizes; a family that
comes out over its cap is raised under rule 17.

## 2026-12-24 — ten families and the combined module for hosted break-even (#4651)

Merged with master `b33f0ae1e6`, ten families and the combined module are over their caps. Master alone was
already over on the combined module, at 20082958 B, since #4659; #4651 adds 7315 B to it. Measured by CI at
`f2cbf20a2b` in the jobs linked below. The two master merges after it change no wasm input. "Cap before" is
master's cap. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. The other 18 families fit and are
unchanged. CI kept no combined module, so that row has no hash.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| apexomni | [2425271](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859350) | 2419712 | 2436096 | 10825 | `a3c3be42f1f787ba886490b42d7263dc70920e5d29d4c09894225de5158d6128` |
| bitrue | [2226316](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859310) | 2221056 | 2237440 | 11124 | `22b32350b574fb5576e0c81ea907c946c52e53449f9b305d165a0e79a3401bca` |
| bybit | [3048803](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859345) | 3044352 | 3059712 | 10909 | `c817399612664de7fba2cb23b37cdf3e54022ece241fcec1e31b3b7c2ade0878` |
| cryptocom | [2126853](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859655) | 2121728 | 2138112 | 11259 | `a69b5a571eb37287c860076a0f6777fbfafa338c61a23e8a40f66ac33c06b760` |
| derive | [2265216](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859530) | 2259968 | 2276352 | 11136 | `f0cb006f8c4d802937bc7c08dbe1d03735d1f5d7dd66b730ff04ff504e0ca66f` |
| hyperliquid | [2708190](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859483) | 2702336 | 2718720 | 10530 | `5560ed07f95f1fd8d9fe6061bb50925d95aeb3b2b89b9c449b551410045b29c6` |
| mexc | [2263537](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859823) | 2257920 | 2274304 | 10767 | `945401fe0854924899c5525cd5e7629cb8f51534f4123098c15099d03e8fd8e7` |
| orderly | [2060994](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859552) | 2056192 | 2071552 | 10558 | `fa07716d2b4c449c6e2ad237378593e4fc2c433ca1ba1556ca6dfe3d3c402d74` |
| polymarket | [1930888](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859563) | 1926144 | 1941504 | 10616 | `3f068abb335a4a2bcc99000784961e6824af9cf488eb3f6d19dfad289c237478` |
| txflow | [2450103](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859536) | 2447360 | 2460672 | 10569 | `c298d32316fcb5e661051b39cac67a710f2687ec522122247c8d57489d52f831` |
| combined | [20090273](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51673943845/job/159733859116) | 20078592 | 20101120 | 10847 | n/a |

## 2026-12-24 — TEAL-1166 Bitunix part-filled entries (#4636)

Measured by CI on head `29111941a9a` merged with master `824de056763`, in Rust SDK run 51661486765, job 159692363265
(`Rust / wasm family (bitunix)`), 2,420 B over the cap; the web, Node and replay outputs are identical. Master alone
measures 2,357,157 B, so #4636 adds 5,583 B. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Other families
are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitunix | 2362740 | 2360320 | 2373632 | 10892 | `86db7200e70d0ce4104d694504604880b21e853e04509e0fcba39f2e56e8b4d2` |

## 2026-12-24 — #4636 merged with master

Master's #4659 raised the Bitunix cap to 2,372,608 B on its own measurement. This merge keeps #4636's higher cap,
2,373,632 B. Master measures 2,362,332 B and #4636 adds about 5,583 B, so the two together should come to about
2,367,915 B, under the cap. CI on this merge measures the real number. Other families take master's caps.

## 2026-12-24 — combined cap for #4636 after its master merge

With master `b33f0ae1e6` merged in at `263dcdd842`, the combined module is 3,523 B over its cap. Rust SDK run job
159732582623 (`Rust / combined consumers`) measures 20,082,115 B; job 159732582700 measures the same bytes. Rule 17 adds
the 10,240 B reserve and rounds up to a KiB. The per-family caps are unchanged.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 20082115 | 20078592 | 20092928 | 10813 | `867b639ef13aad7eb389e7a36c9ff946f922dcda334cf334edbde7d4c1fc88dc` |

## 2026-12-27 — #4683 raises the combined ceiling for `positionsStale` (TEAL-1099)

Tracking when each family's positions list was asked for, and listing again after a stream gap, adds
12137 B to the combined module: 20097763 B on
[master](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51992333518/job/160753998848), which left
3357 B, to the size below at `9e1a37963f`. That is 8780 B over. Rule 17 adds the 10240 B reserve and rounds
up to a KiB. Every family fits its own cap, and those are unchanged. CI kept no combined module, so the row has no hash.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | [20109900](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51994837103/job/160762058439) | 20101120 | 20120576 | 10676 | n/a |

Master then took #4682 (20104162 B, cap 20114432). The cap here stays at the value above, which the two changes
together should fit by about 4 KB; the caps bot restores the full reserve after the merge.

Master then took #4652 (20133932 B, cap 20145152), and the merge keeps master's higher cap. The two together come to
about 20146069 B by these measurements, some 0.9 KB over it, so the cap waits for CI's measurement of the merge.

## 2026-12-26 — Combined cap for whole-position stops on current master (#4652)

With #4651 and the other commits master gained since the last measurement, the combined build is 3,509 B over the cap
this PR set. Measured by CI at `3fe2416b87`: Rust SDK run 51993041195, job 160756348942 (`Rust / replay combined
consumers`); the web and node outputs are identical. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Every
family is under its cap. #4620 is not included.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 20112821 | 20109312 | 20123648 | 10827 | `dacf94e6d5544acfa7b44ab3d35083d7e00cc904c134d135cf42d5e6c7e48dd1` |

## 2026-12-26 — Paradex for the cancel-during-replacement fix (#4542)

At `16f3ecf7` the Paradex family measures 2660490 B, 138 B over its 2660352 B cap; `e8865887` (cancel the order
that replaces or puts back a stop cancelled meanwhile) adds the code. Rule 17 adds the 10,240 B reserve and rounds
up to a KiB. Combined consumers passed at the same head, so the combined cap is unchanged. The family job keeps
no hash.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| paradex | [2660490](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/52001036129/job/160781809385) | 2660352 | 2671616 | 11126 | n/a |

## 2026-12-27 — Bitget ticker interest on top of whole-position stops (#4620)

First build with both #4620 and #4652: 28,771 B over the cap. Measured by CI at `2e7aa5d2d26`: Rust SDK run
52045164474, job 160924297106 (`Rust / wasm family (bitget)`). Master with #4652 alone measures 3,254,025 B
(run 52044618095, job 160921815802), so #4620 adds 41,306 B, about what it added before #4652 (41,132 B).
The family now turns on `ticker-interest`, which compiles the shared engine and algo code Bybit already uses, plus
Bitget's own reads. The combined build already had that shared code: it grows 3,284 B to 20,140,391 B, under its
unchanged cap. Rule 17 adds the 10,240 B reserve and rounds up to a KiB.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| bitget | 3295331 | 3266560 | 3306496 | 11165 | `d9598f44b9a7c4244223743bfa91907515fbcfac2a6b331610dbab28b4122488` |

CI measured `a11a3c0bf2` (this PR on master `fdfb5b6041` and later) at a combined module of 22765952 B, over the merged cap
22749184. Rule 17 on that size: combined 22749184 -> 22776832. No family cap changes.

## 2026-12-26 — five families and the combined module after #4482's master merge

Merged with master `ebec329525` (#4482 head `c8f9808275`), five families and the combined module are over
their caps. Measured by CI at merge ref `c3a60a6ce0` in run 51996558738, in the jobs linked below; web and
Node modules are byte-identical for each family. The later merge of master `10cb16068c` and #4482's
server-only commits change no wasm input. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. The
other families fit and are unchanged. CI kept no combined module, so that row has no hash.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| okx | [2454578](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767276405) | 2441216 | 2465792 | 11214 | `e17b8f0735038e39175150814a86e2e5c13652530aa34d04141aca765e2bb3ff` |
| phemex | [2470400](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767276221) | 2463744 | 2481152 | 10752 | `bd536c7b00be77532fa8849efe293c2db80c4aea71891d68a1609a93339cdc13` |
| kucoinspot | [2917319](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767276461) | 2916352 | 2927616 | 10297 | `fd09118cc2b32ec68587b174dc44ac4a7b5e511a97ce473ea13447fa3355d6d1` |
| paradex | [2660631](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767276350) | 2660352 | 2671616 | 10985 | `ec991d2c1d276ad9f2d2e11f7f10822fb266a9e4af092cfb4f4991fcd67278a5` |
| woo | [3186693](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767276359) | 3185664 | 3197952 | 11259 | `fa8bf1c8cb342c1f29350a970f15702737caf568c1bfafefd81c4c3b8f2406cf` |
| combined | [20126391](https://github.com/Tealstreet/tealstreet-sdk/actions/runs/51996558738/job/160767275519) | 20101120 | 20136960 | 10569 | n/a |

## 2026-12-27 — TEAL-756 OKX Spot after merging master (#4361)

Merge commit `0cefe58f59`, built locally with the pinned toolchain, wasm-bindgen 0.2.129 and Binaryen 132
(`build.sh --venue okx`). Master `fce64a645a` measured 2,437,090 B in its own CI, so OKX Spot adds about 19 KB:
the cash catalogue, balances, orders and history both new venues share. Rule 17 adds the 10,240 B reserve and
rounds up to a KiB. Other families keep master's caps.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| okx | 2456029 | 2441216 | 2466816 | 10787 | `7b2a38590cdcb72dae33fedaeeb72689f3f63f8e61633d83f11d69c558cdd6bf` |

The combined module at `44869d48e1` (merged with master `84a2b43de5`), measured by CI run 52035308630, job
160891902970, is 3,501 B over its cap. Master alone measured 20,105,694 B; OKX Spot adds 12,239 B.

| module | measured B | cap before | cap after | reserve B | SHA-256 |
| --- | ---: | ---: | ---: | ---: | --- |
| combined | 20117933 | 20114432 | 20128768 | 10835 | `ab248115fe5ea4de90eb0496a6c22fed4b77d877b718274fee84221a473530bd` |

Merged with master `4024647703` (#4683 and #4620), the combined module no longer fits 20,159,488 B. CI measured this
branch at `a21c04a95a` at 20,152,736 B, 14,656 B over master `5a1c6c6fb3` (20,138,080 B). #4683's merge measured
20,141,552 B and #4620 adds 3,284 B. The size below is their sum, not a measurement of the merge.

| module | expected B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| combined | 20159492 | 20159488 | 20170752 | 11260 |

## 2026-12-27 — TEAL-756 OKX Spot after merging #4482 (#4361)

#4482 (order freshness) and OKX Spot both grow the okx family, so the higher of the two caps, 2,466,816 B, does not hold
the merge. CI measured okx at 2,437,628 B without either (#4766 head `5d472df26a`), 2,455,212 B with #4482
(`69175eb3b8`) and 2,458,549 B with OKX Spot (`50281d2e15`), all on master `1df925b6`. The size below is their sum, not
a measurement of the merge. Rule 17 adds the 10,240 B reserve and rounds up to a KiB. Every other family fits master's cap.

Combined is master's 20,278,272 B plus this PR's own raise of 22,528 B. The expected size, summed the same way, is
20,274,242 B.

| module | expected B | cap before | cap after | reserve B |
| --- | ---: | ---: | ---: | ---: |
| okx | 2476133 | 2465792 | 2487296 | 11163 |
| combined | 20274242 | 20278272 | 20300800 | 26558 |
