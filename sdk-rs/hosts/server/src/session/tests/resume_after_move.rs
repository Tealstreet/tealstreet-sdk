use super::*;

/// A client dials a new socket, gives up on it after it had already taken the session, and
/// resumes from the id it still knows. Nothing is left there, so its same `init` must rejoin
/// the running account, whether or not the abandoned socket has closed yet.
#[tokio::test(start_paused = true)]
async fn a_client_back_from_an_abandoned_move_rejoins_its_running_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for closed_first in [true, false] {
                let registry = crate::accounts::tests::registry();
                let (account, first, _sent) = chasing_session(&registry).await;
                // The fixture holds the account as socket 7 too.
                registry.release(&account, 7, crate::accounts::Disposal::PageDisposed);
                let (from, proof) = (first.resume_id.clone(), first.resume_proof.clone());
                first.close();
                let resume = async || {
                    let (mut session, mut sent) = user_session(registry.clone(), "u");
                    session.identity.resume_from = Some(from.clone());
                    assert_eq!(session.open().await, None);
                    session.present_resume_proof(&proof).await;
                    let told: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
                    (session, sent, told)
                };
                let resumed = |told: &[String], expected: bool| {
                    told.iter()
                        .filter_map(|frame| serde_json::from_str::<Value>(frame).ok())
                        .any(|frame| frame["t"] == "session" && frame["d"]["resumed"] == expected)
                };

                let (abandoned, _abandoned_sent, told) = resume().await;
                assert!(resumed(&told, true), "the new socket took it: {told:?}");
                let still_open = if closed_first {
                    abandoned.close();
                    None
                } else {
                    Some(abandoned)
                };

                let (mut back, _back_sent, told) = resume().await;
                assert!(resumed(&told, false), "nothing is left there: {told:?}");
                assert!(back.joined.is_empty());
                back.init(acct_init()).await.unwrap();
                assert!(Arc::ptr_eq(&back.joined["acct"].account, &account));
                if let Some(abandoned) = still_open {
                    abandoned.close();
                }

                // Past every parked session's grace.
                tokio::time::sleep(std::time::Duration::from_secs(180)).await;
                assert!(registry.holds(&account, back.socket));
                assert_eq!(registry.account_count(), 1, "never a second account");
                assert_eq!(registry.running_algos(), (1, 0), "its chase still runs");
                back.close();
            }
        })
        .await;
}
