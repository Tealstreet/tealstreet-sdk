//! Coin-margined (inverse) markets: one contract is one dollar, and both of BloFin's 24h volumes
//! count contracts. Shapes: docs.blofin.com and the public endpoints, 2 January 2027; values made up.
mod trusted;
use safe_cex_engine::model::Interval;
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::wire::{section, sections};
use safe_cex_engine::{
    Action, Command, Engine, Event, Notice, Query, RequestId, Response, SocketId,
};
use safe_cex_venue_blofin::{Blofin, Options};

const LINEAR: &str = r#"{"instId":"BTC-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"USDT","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"}"#;
const INVERSE: &str = r#"{"instId":"BTC-USD","instType":"SWAP","contractType":"inverse","baseCurrency":"BTC","quoteCurrency":"USD","settleCurrency":"BTC","state":"live","contractValue":"1","minSize":"1","lotSize":"1","tickSize":"0.1","maxLimitSize":"20000","maxMarketSize":"3000","maxLeverage":"100"}"#;
const TICKERS: &str = r#"[{"instId":"BTC-USDT","last":"50000","open24h":"40000","bidPrice":"49999","askPrice":"50001","volCurrency24h":"2","vol24h":"2000"},{"instId":"BTC-USD","last":"50000","open24h":"40000","bidPrice":"49999","askPrice":"50001","volCurrency24h":"25000","vol24h":"25000"}]"#;

fn requests(actions: &[Action]) -> Vec<(RequestId, String)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(request) => Some((request.id, request.url.clone())),
            _ => None,
        })
        .collect()
}
fn reply(engine: &mut Engine<Blofin>, request: RequestId, data: &str) {
    let body = format!(r#"{{"code":"0","msg":"success","data":{data}}}"#);
    let response = Response {
        status: 200,
        headers: "",
        body: &body,
    };
    engine.handle(0.0, Event::HttpResponse { request, response });
}
/// Answers the instruments with both markets, then the tickers.
fn started(coin_margined: bool) -> (Engine<Blofin>, SocketId) {
    let mut engine = trusted::trusted_engine(Options {
        public_data_only: true,
        coin_margined,
        ..Options::default()
    });
    engine.start(0.0);
    let instruments = requests(&prepared_actions(&mut engine, 0.0));
    reply(
        &mut engine,
        instruments[0].0,
        &format!("[{LINEAR},{INVERSE}]"),
    );
    let actions = prepared_actions(&mut engine, 0.0);
    let socket = actions
        .iter()
        .find_map(|action| match action {
            Action::WsConnect { socket, .. } => Some(*socket),
            _ => None,
        })
        .unwrap();
    let tickers = requests(&actions);
    reply(&mut engine, tickers[0].0, TICKERS);
    engine.handle(0.0, Event::WsOpened { socket });
    engine.drain_actions().for_each(drop);
    (engine, socket)
}
fn answer(engine: &mut Engine<Blofin>, command: Command, data: &str) -> (String, String) {
    engine.handle(1.0, Event::Command(command));
    let sent = requests(&prepared_actions(engine, 1.0));
    reply(engine, sent[0].0, data);
    let result = engine.drain_actions().find_map(|action| match action {
        Action::Notice(Notice::CommandDone { result, .. }) => Some(result),
        _ => None,
    });
    (sent[0].1.clone(), result.unwrap())
}

#[test]
fn coin_margined_markets_stay_hidden_unless_switched_on() {
    let (engine, _) = started(Options::default().coin_margined);
    let symbols: Vec<_> = engine.store().markets().iter().map(|m| &m.symbol).collect();
    assert_eq!(symbols, ["BTCUSDT"]);
    assert!(engine.store().ticker("BTCUSD").is_none());
}

#[test]
fn a_coin_margined_market_is_inverse_and_a_contract_is_one_dollar() {
    let (engine, _) = started(true);
    let market = engine.store().market("BTCUSD").unwrap();
    assert_eq!(market.id, "BTC-USD");
    assert_eq!((&*market.base, &*market.quote), ("BTC", "USD"));
    assert_eq!(market.is_inverse, Some(true));
    assert_eq!(market.contract_size, Some(1.0));
    assert_eq!(market.precision.amount, 1.0);
    assert_eq!(market.limits.amount.min, 1.0);
    assert_eq!(market.limits.amount.max, 3_000.0);
    assert_eq!(engine.store().market("BTCUSDT").unwrap().is_inverse, None);
}

#[test]
fn volume_is_coins_and_quote_volume_dollars_from_the_seed_and_the_stream() {
    let (mut engine, socket) = started(true);
    let volumes = |engine: &Engine<Blofin>, symbol: &str| {
        let ticker = engine.store().ticker(symbol).unwrap();
        (ticker.volume, ticker.quote_volume)
    };
    assert_eq!(volumes(&engine, "BTCUSD"), (0.5, 25_000.0));
    assert_eq!(volumes(&engine, "BTCUSDT"), (2.0, 100_000.0));
    for (last, coins) in [("40000", 0.75), ("0", 0.0), ("", 0.0)] {
        let text = format!(
            r#"{{"arg":{{"channel":"tickers","instId":"BTC-USD"}},"data":[{{"instId":"BTC-USD","last":"{last}","open24h":"40000","volCurrency24h":"30000","vol24h":"30000"}}]}}"#
        );
        engine.handle(
            1.0,
            Event::WsMessage {
                socket,
                text: &text,
            },
        );
        assert_eq!(
            volumes(&engine, "BTCUSD"),
            (coins, 30_000.0),
            "last {last:?}"
        );
    }
}

/// The last volume column is dollars on a linear market and coins on a coin-margined one.
#[test]
fn candle_volume_is_in_dollars_on_both_kinds_of_market() {
    let (mut engine, socket) = started(true);
    for (symbol, row, dollars) in [
        (
            "BTCUSDT",
            r#"["1798909200000","1","2","1","2","300","0.3","15000","1"]"#,
            15_000.0,
        ),
        (
            "BTCUSD",
            r#"["1798909200000","1","2","1","2","9000","9000","0.18","1"]"#,
            9_000.0,
        ),
    ] {
        let command = Command::FetchCandles {
            command: 7,
            symbol: symbol.into(),
            interval: Interval::H1,
            limit: Some(1),
            from_ms: None,
            to_ms: None,
        };
        let (_, result) = answer(&mut engine, command, &format!("[{row}]"));
        let rows: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(rows[0]["volume"], dollars, "{symbol}");
    }
    engine.handle(
        2.0,
        Event::Command(Command::SubscribeCandles {
            symbol: "BTCUSD".into(),
            interval: Interval::H1,
        }),
    );
    engine.drain_actions().for_each(drop);
    let text = r#"{"arg":{"channel":"candle1H","instId":"BTC-USD"},"data":[["1798912800000","1","2","1","2","8000","8000","0.16","0"]]}"#;
    engine.handle(3.0, Event::WsMessage { socket, text });
    let frame = engine.take_frame(3.0).unwrap();
    let (_, body) = sections(frame)
        .find(|(kind, _)| *kind == section::CANDLES)
        .unwrap();
    // One row: its count, key and padding, then six numbers with the volume last.
    let volume = f64::from_le_bytes(body[body.len() - 8..].try_into().unwrap());
    assert_eq!(volume, 8_000.0);
}

#[test]
fn a_public_trade_is_sized_in_coins() {
    let (mut engine, _) = started(true);
    let command = Command::Query {
        command: 8,
        query: Query::PublicTrades {
            symbol: "BTCUSD".into(),
            limit: Some(1),
        },
    };
    let (_, result) = answer(
        &mut engine,
        command,
        r#"[{"tradeId":"5","instId":"BTC-USD","price":"50000","size":"100","side":"sell","ts":"1798915564520"}]"#,
    );
    let rows: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(rows[0]["qty"], 0.002);
    assert_eq!(rows[0]["quoteQty"], 100.0);
}
