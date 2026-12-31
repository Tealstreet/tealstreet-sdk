//! TEAL-824: a hidden COSIGNED tab. The worker keeps the socket heard while the
//! frozen page answers no sign-req, so every read used to wait out 15 s there.
use super::*;
use safe_cex_engine::signing::Context;

fn work(options: &Value, method: &str) -> SignRequest {
    let (credential, signing, _) = refs(options);
    SignRequest {
        context: Context {
            venue: "bybit".into(),
            method: method.into(),
            host: "api.bybit.com".into(),
            path: "/v5/position/list".into(),
        },
        ..request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing,
                payload: vec![
                    bytes("1700000000000"),
                    PayloadPart::Credential { key: credential },
                    bytes("5000"),
                    bytes("category=linear"),
                ],
            }],
            SignReceipt {
                stamp_ms: Some(1_700_000_000_000.),
                ..Default::default()
            },
        )
    }
}

fn sent(frames: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut ids = Vec::new();
    while let Ok(frame) = frames.try_recv() {
        let frame: Value = serde_json::from_str(&frame).unwrap();
        ids.push(frame["d"]["id"].as_str().unwrap().to_owned());
    }
    ids
}

async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_browser_is_asked_one_read_at_a_time_and_every_write() {
    let (to_browser, mut frames) = mpsc::unbounded_channel::<String>();
    let link = SignerLink::new(1, Arc::new(move |frame| to_browser.send(frame).is_ok()));
    let (account, options) = account(link.clone(), "bybit", json!({ "key": "AK" }));
    let sign = |method: &str| tokio::spawn(account.provider.sign(work(&options, method)));

    // The page stops signing; its worker keeps the socket heard.
    let first = sign("GET");
    settle().await;
    assert_eq!(sent(&mut frames).len(), 1);
    link.heard(1);
    tokio::time::advance(SIGN_TIMEOUT).await;
    assert_eq!(
        first.await.unwrap().map(|_| ()).unwrap_err().to_string(),
        "Signing timed out before dispatch"
    );

    // The next safety reconcile reads three things at once: one is asked.
    let started = tokio::time::Instant::now();
    let reads = [sign("GET"), sign("GET"), sign("GET")];
    settle().await;
    assert_eq!(
        sent(&mut frames).len(),
        1,
        "one read waits on a silent page"
    );
    link.heard(1);
    // A write is never held back: it is asked like any other time.
    let write = sign("POST");
    settle().await;
    assert_eq!(sent(&mut frames).len(), 1, "the write is asked");
    tokio::time::advance(SIGN_TIMEOUT).await;
    let mut errors = Vec::new();
    for read in reads {
        errors.push(read.await.unwrap().map(|_| ()).unwrap_err().to_string());
    }
    errors.sort();
    assert_eq!(
        errors,
        [
            "Signing provider is unavailable",
            "Signing provider is unavailable",
            "Signing timed out before dispatch",
        ],
        "held reads fail NotSent at their own deadline, never sent"
    );
    assert_eq!(started.elapsed(), SIGN_TIMEOUT);
    assert!(write.await.unwrap().is_err());
    assert!(
        sent(&mut frames).is_empty(),
        "nothing sent after a deadline"
    );

    // The page wakes: its answer to the one asked read releases the rest at once.
    let reads = [sign("GET"), sign("GET")];
    settle().await;
    let asked = sent(&mut frames);
    assert_eq!(asked.len(), 1);
    assert!(link.resolve(
        1,
        json!({ "id": asked[0], "wsAuthSignature": "07".repeat(32) })
    ));
    settle().await;
    let released = sent(&mut frames);
    assert_eq!(
        released.len(),
        1,
        "the held read goes out once the page answers"
    );
    assert!(link.resolve(
        1,
        json!({ "id": released[0], "wsAuthSignature": "07".repeat(32) })
    ));
    for read in reads {
        assert!(read.await.unwrap().is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_or_a_new_socket_ends_the_silence() {
    let (to_browser, mut frames) = mpsc::unbounded_channel::<String>();
    let link = SignerLink::new(1, Arc::new(move |frame| to_browser.send(frame).is_ok()));
    let (account, options) = account(link.clone(), "bybit", json!({ "key": "AK" }));
    let sign = || tokio::spawn(account.provider.sign(work(&options, "GET")));
    let go_silent = async |frames: &mut mpsc::UnboundedReceiver<String>| {
        let read = sign();
        settle().await;
        let asked = sent(frames);
        link.heard(link.socket());
        tokio::time::advance(SIGN_TIMEOUT).await;
        assert!(read.await.unwrap().is_err());
        asked[0].clone()
    };

    // An answer that arrives after its deadline still shows the page is running.
    let late = go_silent(&mut frames).await;
    assert!(!link.resolve(1, json!({ "id": late, "wsAuthSignature": "00" })));
    let _reads = [sign(), sign()];
    settle().await;
    assert_eq!(sent(&mut frames).len(), 2, "both asked after a late answer");
    tokio::time::advance(SIGN_TIMEOUT).await;

    // A resumed or rejoined socket is a fresh browser.
    go_silent(&mut frames).await;
    let (to_new, mut new_frames) = mpsc::unbounded_channel::<String>();
    link.attach(2, Arc::new(move |frame| to_new.send(frame).is_ok()));
    let _reads = [sign(), sign()];
    settle().await;
    assert_eq!(
        sent(&mut new_frames).len(),
        2,
        "both asked on the new socket"
    );
}
