//! TEAL-1098: a page removed an account while its socket was down.
use super::*;

struct Page {
    registry: Arc<Registry>,
    account: Arc<Account>,
    link: Arc<safe_cex_remote_signer::SignerLink>,
    other_device: Arc<Mutex<Vec<String>>>,
}

async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
}

const PROOF: &str = "proof-r1";

/// One account running algos under socket 7, whose session parked as `r1`.
async fn parked(other_device: bool) -> Page {
    let registry = crate::accounts::tests::registry();
    let init = InitPayload {
        account_name: "acct".into(),
        exchange_name: "bybitinverse".into(),
        key: "k".into(),
        ..InitPayload::default()
    };
    let link = safe_cex_remote_signer::SignerLink::new(7, Arc::new(|_| true));
    let account = crate::accounts::tests::held_account_running_algos(
        link.clone(),
        init.fingerprint(),
        Some(&init),
    );
    crate::accounts::tests::register(&registry, &account);
    settle().await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    if other_device {
        let record = sent.clone();
        crate::accounts::tests::hold_live(
            &account,
            9,
            Arc::new(move |frame| {
                record.lock().unwrap().push(frame);
                true
            }),
        );
    }
    registry.park("r1".into(), "u", vec![(account.clone(), 7)]);
    registry.bind_resume_proof("r1", PROOF);
    Page {
        registry,
        account,
        link,
        other_device: sent,
    }
}

async fn connect(
    registry: &Arc<Registry>,
    user: &str,
    from: &str,
    proof: &str,
) -> (Session, crate::out::Receiver) {
    let (out, sent, _) = Out::channel(64);
    let identity = Identity {
        user: Some(user.into()),
        chat_handle: None,
        token: Some(("t".into(), u64::MAX)),
        resume_from: Some(from.into()),
        resumable: true,
        builder_fee_policy: Default::default(),
        blofin_broker_id: None,
    };
    let metrics = Arc::new(Metrics::default());
    let mut session = Session::new(registry.clone(), metrics, identity, out);
    session.open().await;
    session.present_resume_proof(proof).await;
    (session, sent)
}

/// Whether the server took the dispose, rather than refusing an account it does not know.
async fn dispose(session: &mut Session, sent: &mut crate::out::Receiver) -> bool {
    while sent.try_recv().is_ok() {}
    session
        .handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    let mut taken = true;
    while let Ok(frame) = sent.try_recv() {
        taken &= !frame.contains("not-admitted");
    }
    taken
}

fn assert_removed(page: &Page, kept_by_other_device: bool) {
    let Page {
        registry, account, ..
    } = page;
    assert_eq!(
        account.handle.disposal_cause().is_none(),
        kept_by_other_device
    );
    assert_eq!(
        registry.held("u", "acct", 9).is_some(),
        kept_by_other_device
    );
}

#[tokio::test(start_paused = true)]
async fn a_resumed_page_stops_what_it_removed_unless_another_device_holds_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for other_device in [false, true] {
                let page = parked(other_device).await;
                let (mut session, mut sent) = connect(&page.registry, "u", "r1", PROOF).await;
                assert!(session.joined.contains_key("acct"), "resumed");
                assert_eq!(page.link.socket(), session.socket);
                let asked = super::signing_diagnostics::signing(page.link.clone());
                settle().await;
                page.other_device.lock().unwrap().clear();
                assert!(dispose(&mut session, &mut sent).await);
                settle().await;
                assert!(!session.joined.contains_key("acct"));
                assert_removed(&page, other_device);
                if other_device {
                    assert_eq!(crate::accounts::tests::signing(&page.account), Some(9));
                    let frames = page.other_device.lock().unwrap().clone();
                    assert!(
                        frames.iter().any(|frame| frame.contains("sign-req")),
                        "the pending request moves to the device that stays: {frames:?}"
                    );
                }
                asked.abort();
            }
        })
        .await;
}

/// The page's second socket resumed the session and dropped before the page learned its new
/// id, so the third presents the old one. The server may not have seen that drop yet.
#[tokio::test(start_paused = true)]
async fn a_removal_reaches_a_session_that_a_dropped_socket_already_resumed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for (drop_seen, other_device) in
                [(true, false), (true, true), (false, false), (false, true)]
            {
                let page = parked(other_device).await;
                let (second, _second_sent) = connect(&page.registry, "u", "r1", PROOF).await;
                assert!(second.joined.contains_key("acct"), "resumed");
                let mut second = Some(second);
                if drop_seen {
                    second.take().unwrap().close();
                }
                let (mut third, mut sent) = connect(&page.registry, "u", "r1", PROOF).await;
                assert!(
                    third.joined.is_empty(),
                    "a used resume id takes nothing back"
                );
                assert!(dispose(&mut third, &mut sent).await);
                // At once: a re-added account's init may be the next frame.
                assert_removed(&page, other_device);
                if let Some(second) = second {
                    second.close();
                }
                settle().await;
                assert!(
                    !page.account.has_parked_holders(),
                    "the late close must not park it again"
                );
                assert_removed(&page, other_device);
                assert!(
                    !dispose(&mut third, &mut sent).await,
                    "nothing is left to release"
                );
            }
        })
        .await;
}

/// The first socket's drop goes unseen for longer than a resume waits for it to park.
#[tokio::test(start_paused = true)]
async fn a_removal_reaches_a_session_the_resume_could_not_take_over() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let page = parked(false).await;
            let (first, _first_sent) = connect(&page.registry, "u", "r1", PROOF).await;
            let (id, proof) = (first.resume_id.clone(), first.resume_proof.clone());
            let (mut second, mut sent) = connect(&page.registry, "u", &id, &proof).await;
            assert!(second.joined.is_empty(), "the first never parked");
            assert!(dispose(&mut second, &mut sent).await);
            assert_removed(&page, false);
            first.close();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_removal_never_reaches_another_users_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let page = parked(false).await;
            let (mut stranger, mut sent) = connect(&page.registry, "other", "r1", PROOF).await;
            assert!(!dispose(&mut stranger, &mut sent).await);
            let (_owner, _owner_sent) = connect(&page.registry, "u", "r1", PROOF).await;
            assert!(!dispose(&mut stranger, &mut sent).await);
            assert!(page.account.handle.disposal_cause().is_none());
        })
        .await;
}

/// The resume id alone removes nothing, whether its session is parked, resumed or still open.
#[tokio::test(start_paused = true)]
async fn a_removal_needs_the_proof_of_the_session_it_names() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let page = parked(false).await;
            let (mut unproven, mut sent) = connect(&page.registry, "u", "r1", "wrong").await;
            assert!(!dispose(&mut unproven, &mut sent).await, "parked");
            let (owner, _owner_sent) = connect(&page.registry, "u", "r1", PROOF).await;
            assert!(owner.joined.contains_key("acct"), "still there to resume");
            assert!(!dispose(&mut unproven, &mut sent).await, "resumed");
            let (mut late, mut late_sent) =
                connect(&page.registry, "u", &owner.resume_id, "wrong").await;
            assert!(!dispose(&mut late, &mut late_sent).await, "still open");
            assert!(page.account.handle.disposal_cause().is_none());
            assert!(page.registry.holds(&page.account, owner.socket));
        })
        .await;
}
