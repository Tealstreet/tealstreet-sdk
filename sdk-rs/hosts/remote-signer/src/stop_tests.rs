//! After a page releases an account, its link signs only the algos' stop cancels.
use super::*;
use crate::link::{Failure, STOP_CANCEL};
use std::sync::Mutex;
use std::time::Duration;

const WINDOW: Duration = Duration::from_secs(10);

type Frames = Arc<Mutex<Vec<String>>>;

fn page() -> (Arc<SignerLink>, Outbox, Frames) {
    let sent = Frames::default();
    let record = sent.clone();
    let out: Outbox = Arc::new(move |frame| {
        record.lock().unwrap().push(frame);
        true
    });
    (SignerLink::new(1, out.clone()), out, sent)
}

fn ask(
    link: &Arc<SignerLink>,
    id: &'static str,
    stop_cancel: bool,
) -> tokio::task::JoinHandle<Result<Value, Failure>> {
    let link = link.clone();
    tokio::spawn(STOP_CANCEL.scope(stop_cancel, async move {
        link.round_trip(id, &json!({ "id": id })).await
    }))
}

fn answer(id: &str) -> Value {
    json!({ "id": id, "wsAuthSignature": "00" })
}

#[tokio::test(start_paused = true)]
async fn the_released_page_signs_a_stop_cancel_and_nothing_else() {
    let (link, out, sent) = page();
    let (order, cancel) = (ask(&link, "order", false), ask(&link, "cancel", true));
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().unwrap().len(), 2);
    assert!(link.begin_stop(1, out, WINDOW));
    // The cancel already asked for goes again, marked for the page.
    assert_eq!(
        sent.lock().unwrap()[2],
        r#"{"t":"sign-req","d":{"stopCancel":true,"id":"cancel"}}"#
    );
    // An order or amend already asked for ends unsigned, and its late answer counts for nothing.
    assert_eq!(order.await.unwrap(), Err(Failure::Aborted));
    assert!(!link.resolve(1, answer("order")));
    assert_eq!(
        ask(&link, "late-order", false).await.unwrap(),
        Err(Failure::Suspended)
    );
    assert_eq!(
        sent.lock().unwrap().len(),
        3,
        "a refused request is never sent"
    );
    assert!(!link.resolve(2, answer("cancel")), "another socket");
    assert!(link.resolve(1, answer("cancel")));
    assert!(cancel.await.unwrap().is_ok());
    let next = ask(&link, "next-cancel", true);
    tokio::task::yield_now().await;
    assert!(sent.lock().unwrap()[3].contains(r#""stopCancel":true"#));
    assert!(link.resolve(1, answer("next-cancel")));
    assert!(next.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn the_window_ends_with_the_stop_or_after_ten_seconds() {
    for finished in [true, false] {
        let (link, out, sent) = page();
        assert!(!link.stop_open());
        assert!(link.begin_stop(1, out, WINDOW));
        assert!(link.stop_open());
        let _cancel = ask(&link, "cancel", true);
        tokio::task::yield_now().await;
        if finished {
            link.mark_unavailable();
        } else {
            tokio::time::advance(WINDOW).await;
        }
        assert!(!link.stop_open());
        assert!(!link.resolve(1, answer("cancel")), "finished={finished}");
        assert!(ask(&link, "after", true).await.unwrap().is_err());
        assert_eq!(sent.lock().unwrap().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_signing_socket_opens_the_window_and_no_other_socket_takes_it_over() {
    let (link, out, sent) = page();
    assert!(!link.begin_stop(2, out.clone(), WINDOW));
    assert!(link.begin_stop(1, out.clone(), WINDOW));
    link.attach(2, out);
    assert_eq!(link.socket(), 1);
    let _cancel = ask(&link, "cancel", true);
    tokio::task::yield_now().await;
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert!(!link.resolve(2, answer("cancel")));
}

#[tokio::test(start_paused = true)]
async fn the_provider_reads_the_marker_from_the_commands_guards() {
    use safe_cex_engine::SigningLease;
    use safe_cex_engine::signing::{Algorithm, Operation, PayloadPart, SignRequest};
    let (link, out, sent) = page();
    let account = remote_account(
        link.clone(),
        "bybit",
        Some("acct".into()),
        &json!({ "key": "AK" }).to_string(),
    )
    .unwrap();
    let options: Value = serde_json::from_str(&account.options_json).unwrap();
    let identities: safe_cex_engine::signing::Identities =
        serde_json::from_value(options["signing"].clone()).unwrap();
    let identity = identities.primary.unwrap();
    let work = || SignRequest {
        receipt: Default::default(),
        operations: vec![Operation::Sign {
            algorithm: Algorithm::HmacSha256,
            key: identity.signing_ref().unwrap().clone(),
            payload: vec![PayloadPart::Bytes {
                bytes: b"{}".to_vec(),
            }],
        }],
        context: Default::default(),
    };
    assert!(link.begin_stop(1, out, WINDOW));
    let other = SigningLease::new(vec![Box::new(())]);
    assert!(account.provider.sign(work()).await.is_err());
    assert!(account.provider.sign_under(work(), &other).await.is_err());
    assert!(sent.lock().unwrap().is_empty());
    let cancel = SigningLease::new(vec![Box::new(StopCancel)]);
    let signing = tokio::spawn(account.provider.sign_under(work(), &cancel));
    tokio::task::yield_now().await;
    let frame: Value = serde_json::from_str(&sent.lock().unwrap()[0]).unwrap();
    assert!(link.resolve(
        1,
        json!({ "id": frame["d"]["id"], "wsAuthSignature": "07".repeat(32) })
    ));
    assert!(signing.await.unwrap().is_ok());
}
