use super::*;

fn update(json: &str) -> PublicFeedUpdate {
    serde_json::from_str(json).unwrap()
}
fn price(symbol: &str, last: f64) -> PublicFeedUpdate {
    update(&format!(
        r#"{{"tickers":[{{"symbol":"{symbol}","last":{last}}}]}}"#
    ))
}
fn prices(reader: &mut Reader) -> Vec<(String, f64)> {
    let rows = reader.take().map(|taken| taken.update.tickers);
    let rows = rows.into_iter().flatten();
    let mut rows: Vec<_> = rows.map(|row| (row.symbol, row.last.unwrap())).collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}
fn of(symbol: &str, last: f64) -> (String, f64) {
    (symbol.to_owned(), last)
}

#[tokio::test(start_paused = true)]
async fn a_slow_reader_skips_to_the_newest_and_holds_up_nobody() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let (mut quick, mut slow) = (board.reader(), board.reader());
    for last in 1..=1_000 {
        source.publish(price("A", f64::from(last)));
        assert_eq!(prices(&mut quick), [of("A", f64::from(last))]);
    }
    source.publish(price("B", 7.));
    assert_eq!(prices(&mut slow), [of("A", 1_000.), of("B", 7.)]);
    assert_eq!(prices(&mut quick), [of("B", 7.)], "only what is new");
    assert!(slow.take().is_none(), "nothing since");
    let mut late = board.reader();
    assert_eq!(prices(&mut late), [of("A", 1_000.), of("B", 7.)]);
}

#[tokio::test(start_paused = true)]
async fn a_source_that_ends_takes_its_data_with_it_and_a_new_one_starts_whole() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let mut reader = board.reader();
    source.publish(price("A", 1.));
    assert!(reader.take().unwrap().update.ended, "the first source");
    // However it ends: a panic unwinds through the same drop.
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _source = source;
        panic!("the source crashed");
    }));
    assert!(crashed.is_err());
    let taken = reader.take().unwrap();
    assert!(taken.update.ended && taken.update.tickers.is_empty() && !taken.alive);
    assert!(reader.take().is_none(), "told once");

    let (old, new) = (board.publisher(), board.publisher());
    old.publish(price("A", 2.));
    new.publish(price("B", 3.));
    let taken = reader.take().unwrap();
    assert!(taken.update.ended && taken.alive);
    assert_eq!(taken.update.tickers.len(), 1, "an old source is not heard");
    drop(old);
    assert!(reader.take().is_none(), "nor does its end matter");
}

/// A stuck source says nothing, not even that it ended.
#[tokio::test(start_paused = true)]
async fn a_stuck_source_gives_no_sign_of_life_and_nothing_more_is_read_from_it() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let mut reader = board.reader();
    source.publish(price("A", 1.));
    assert!(reader.take().unwrap().alive);
    source.publish(PublicFeedUpdate::default());
    let beat = reader.take().unwrap();
    assert!(beat.alive && beat.update == PublicFeedUpdate::default());
    reader.read_again();
    let again = reader.take().unwrap();
    assert!(
        !again.alive,
        "reading again is no sign of life of the source"
    );
    assert_eq!(again.update.tickers.len(), 1);
    tokio::time::advance(SILENT).await;
    reader.read_again();
    assert!(reader.take().is_none());
    source.publish(PublicFeedUpdate::default());
    assert_eq!(prices(&mut reader), [of("A", 1.)], "whole again");
}

#[tokio::test(start_paused = true)]
async fn books_and_candles_reach_those_who_need_them_and_go_with_the_last() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let (mut a, mut b) = (board.reader(), board.reader());
    a.want_book("A", true);
    b.want_book("A", true);
    b.want_candles("A", Interval::M1, true);
    a.name(BTreeSet::from(["OPTION".to_owned()]));
    let wanted = board.wanted();
    assert_eq!(wanted.named, BTreeSet::from(["OPTION".to_owned()]));
    assert_eq!(wanted.books, BTreeSet::from(["A".to_owned()]));
    assert_eq!(wanted.candles.len(), 1);
    let bring = r#"{"books":[{"symbol":"A","bids":[[1,1]],"asks":[]},{"symbol":"B","bids":[],"asks":[]}],
        "candles":[{"symbol":"A","interval":"1m","timestamp":1,"open":1,"high":1,"low":1,"close":1,"volume":1}]}"#;
    source.publish(update(bring));
    let (to_a, to_b) = (a.take().unwrap().update, b.take().unwrap().update);
    assert_eq!((to_a.books.len(), to_a.candles.len()), (1, 0));
    assert_eq!((to_b.books.len(), to_b.candles.len()), (1, 1));
    // One that comes later finds the book there.
    let mut c = board.reader();
    c.want_book("A", true);
    assert_eq!(c.take().unwrap().update.books.len(), 1);
    source.publish(update(r#"{"endedBooks":["A"]}"#));
    assert_eq!(a.take().unwrap().update.ended_books, ["A"]);
    a.want_book("A", false);
    a.name(BTreeSet::new());
    drop((b, c));
    assert_eq!((board.wanted(), board.readers()), (Topics::default(), 1));
    // Opened again later, it starts with what the source brings then.
    source.publish(update(bring));
    source.forget_book("A");
    source.forget_candles("A", Interval::M1);
    a.want_book("A", true);
    a.want_candles("A", Interval::M1, true);
    let again = a.take().unwrap().update;
    assert!(again.books.is_empty() && again.candles.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_account_that_needs_few_prices_reads_only_those_and_all_again_later() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let mut reader = board.reader();
    source.publish(price("A", 1.));
    source.publish(price("B", 1.));
    assert_eq!(prices(&mut reader).len(), 2);
    let dropped = reader.want_prices(Some(HashSet::from(["A".to_owned()])));
    assert_eq!(dropped, ["B"]);
    reader.take();
    source.publish(price("B", 2.));
    assert_eq!(prices(&mut reader), []);
    source.publish(price("A", 2.));
    assert_eq!(prices(&mut reader), [of("A", 2.)]);
    assert!(reader.want_prices(None).is_empty());
    assert_eq!(prices(&mut reader), [of("A", 2.), of("B", 2.)]);
}

/// Two connections never tick in step: only what differs while both stand still is a difference.
#[tokio::test(start_paused = true)]
async fn a_shadow_counts_a_difference_only_once_it_lasts() {
    let board = Arc::new(Board::default());
    let source = board.publisher();
    let (mut reader, mut shadow) = (board.reader(), Shadow::default());
    let mut own = Store::default();
    let row = |last| safe_cex_engine::model::Ticker {
        id: "A".into(),
        symbol: "A".into(),
        last,
        ..Default::default()
    };
    own.set_tickers(vec![row(1.)]);
    let mut look = |last: f64, mine: f64| {
        source.publish(price("A", last));
        own.update_ticker("A", |ticker| ticker.last = mine);
        shadow.look(&mut reader, &own);
        let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
        let tally = board.tally();
        (count(&tally.compared), count(&tally.different))
    };
    assert_eq!(look(1., 1.), (1, 0));
    assert_eq!(look(2., 1.), (2, 0), "the board was quicker");
    assert_eq!(look(3., 2.), (3, 0), "both move");
    assert_eq!(look(3., 2.), (4, 1), "both stand still");
    assert_eq!(look(3., 3.), (5, 1));
}
