use super::*;
use std::sync::atomic::AtomicUsize;

const USER: &str = "fs:one:0123456789abcdef0123456789abcdef";

fn at(digit: char) -> String {
    format!("0x{}", digit.to_string().repeat(40))
}

fn init(key: &str, signer: &str, vault: Option<&str>) -> InitPayload {
    InitPayload {
        account_name: "a".into(),
        exchange_name: "hyperliquid".into(),
        key: key.into(),
        hyperliquid_signer_address: Some(signer.into()),
        vault: vault.map(Into::into),
        ..Default::default()
    }
}

fn agent(user: char) -> Role {
    Role::Agent { user: at(user) }
}

fn sub_account(master: char) -> Role {
    Role::SubAccount { master: at(master) }
}

/// Answers from `roles`, counting reads; an address outside it gets no answer.
fn roles(known: &[(char, Role)]) -> (RoleRead, Arc<AtomicUsize>) {
    let known: HashMap<_, _> = known
        .iter()
        .map(|(digit, role)| (at(*digit), role.clone()))
        .collect();
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let read: RoleRead = Arc::new(move |address| {
        counted.fetch_add(1, Ordering::Relaxed);
        let role = known.get(&address).cloned();
        Box::pin(async move { role })
    });
    (read, reads)
}

async fn finding(init: &InitPayload, known: &[(char, Role)]) -> Finding {
    let claim = Claim::of(USER, init, false).unwrap();
    claim.check(&roles(known).0).await
}

#[tokio::test]
async fn an_address_is_confirmed_only_when_the_signing_key_belongs_to_it() {
    let confirmed = |digit| Finding::Confirmed(at(digit));
    let known = [('b', agent('a')), ('a', Role::User), ('c', Role::User)];
    // The wallet's own address, the API wallet's address, and the wallet signing for itself.
    assert_eq!(
        finding(&init(&at('a'), &at('b'), None), &known).await,
        confirmed('a')
    );
    assert_eq!(
        finding(&init(&at('b'), &at('b'), None), &known).await,
        confirmed('a')
    );
    assert_eq!(
        finding(&init(&at('a'), &at('a'), None), &known).await,
        confirmed('a')
    );
    // The usual shape: the API wallet as `key`, the main account as `applicationId`.
    let main = |digit| InitPayload {
        application_id: Some(at(digit)),
        ..init(&at('b'), &at('b'), None)
    };
    assert_eq!(finding(&main('a'), &known).await, confirmed('a'));
    // An address the signing key does not belong to.
    assert_eq!(finding(&main('c'), &known).await, Finding::NotTheirs);
    assert_eq!(
        finding(&init(&at('c'), &at('b'), None), &known).await,
        Finding::NotTheirs
    );
    assert_eq!(
        finding(&init(&at('a'), &at('b'), Some(&at('c'))), &known).await,
        Finding::NotTheirs
    );
}

#[tokio::test]
async fn a_sub_account_is_confirmed_through_its_master_and_a_vault_never_is() {
    let known = [
        ('b', agent('a')),
        ('d', sub_account('a')),
        ('e', sub_account('c')),
        ('f', Role::Vault),
    ];
    let with = |vault: char| init(&at('a'), &at('b'), Some(&at(vault)));
    assert_eq!(
        finding(&with('d'), &known).await,
        Finding::Confirmed(at('d'))
    );
    assert_eq!(finding(&with('e'), &known).await, Finding::NotTheirs);
    assert_eq!(finding(&with('f'), &known).await, Finding::NotTheirs);
    // Named as the key, a sub-account is read and traded as its master.
    assert_eq!(
        finding(&init(&at('d'), &at('b'), None), &known).await,
        Finding::Confirmed(at('a'))
    );
}

#[tokio::test]
async fn no_answer_or_an_unapproved_key_is_asked_again() {
    let account = init(&at('a'), &at('b'), None);
    assert_eq!(finding(&account, &[]).await, Finding::Unanswered);
    assert_eq!(
        finding(&account, &[('b', Role::Missing)]).await,
        Finding::Unanswered
    );
}

#[test]
fn only_private_mainnet_hyperliquid_accounts_of_partner_sessions_are_checked() {
    let account = init(&at('A')[2..], &at('b'), Some(""));
    let claim = Claim::of(USER, &account, false).unwrap();
    assert_eq!((claim.account, claim.vault), (at('a'), None));
    assert!(Claim::of("auth0|someone", &account, false).is_none());
    assert!(Claim::of(USER, &account, true).is_none());
    let changed = |change: fn(&mut InitPayload)| {
        let mut account = account.clone();
        change(&mut account);
        Claim::of(USER, &account, false)
    };
    assert!(changed(|init| init.testnet = Some(true)).is_none());
    assert!(changed(|init| init.exchange_name = "bybit".into()).is_none());
    assert!(changed(|init| init.hyperliquid_signer_address = None).is_none());
    assert!(changed(|init| init.key = "not-an-address".into()).is_none());
    assert!(changed(|init| init.exchange_name = "hyperliquidspot".into()).is_some());
}

#[test]
fn role_answers_are_read_strictly() {
    let user = at('A');
    let read = |body: String| parse_role(body.as_bytes());
    assert_eq!(read(r#"{"role":"user"}"#.into()), Some(Role::User));
    assert_eq!(read(r#"{"role":"vault"}"#.into()), Some(Role::Vault));
    assert_eq!(read(r#"{"role":"missing"}"#.into()), Some(Role::Missing));
    assert_eq!(
        read(format!(r#"{{"role":"agent","data":{{"user":"{user}"}}}}"#)),
        Some(agent('a'))
    );
    assert_eq!(
        read(format!(
            r#"{{"role":"subAccount","data":{{"master":"{user}"}}}}"#
        )),
        Some(sub_account('a'))
    );
    for bad in [
        r#"{"role":"agent"}"#,
        r#"{"role":"agent","data":{"user":"0x12"}}"#,
        r#"{"role":"other"}"#,
        "null",
        "<html>",
    ] {
        assert_eq!(read(bad.into()), None, "{bad}");
    }
}

#[tokio::test(start_paused = true)]
async fn role_reads_go_one_at_a_time_and_spaced() {
    let (read, reads) = roles(&[('a', Role::User)]);
    let read = spaced(read);
    let started = Instant::now();
    let all = futures_util::future::join_all((0..3).map(|_| read(at('a')))).await;
    assert!(all.iter().all(|role| *role == Some(Role::User)));
    assert_eq!(reads.load(Ordering::Relaxed), 3);
    assert_eq!(started.elapsed(), READ_SPACING * 2);
}

fn registry() -> Arc<Registry> {
    Arc::new(Registry::new(
        EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    ))
}

async fn until(partners: &PartnerAccounts, user: &str) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let open = partners.open(user);
            if !open.is_empty() {
                return open;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the address was never reported")
}

#[tokio::test]
async fn a_loaded_account_is_reported_to_its_own_user_until_a_minute_after_it_closes() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let registry = registry();
            let (read, reads) = roles(&[('b', agent('a')), ('a', Role::User)]);
            let partners = PartnerAccounts::new(read);
            let init = init(&at('a'), &at('b'), None);
            let account = testing::trading_account(&registry, USER, &init);
            partners.watch(&account, &init);
            assert_eq!(until(&partners, USER).await, [at('a')]);
            assert!(partners.open("fs:two:0").is_empty());

            // Perp and spot on one address are one row, and the second needs no new read.
            let asked = reads.load(Ordering::Relaxed);
            let spot = InitPayload {
                exchange_name: "hyperliquidspot".into(),
                ..init.clone()
            };
            let second = testing::trading_account(&registry, USER, &spot);
            partners.watch(&second, &spot);
            tokio::time::timeout(Duration::from_secs(10), async {
                while partners.book.lock().unwrap().open.len() < 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the second account was never kept");
            assert_eq!(partners.open(USER), [at('a')]);
            assert_eq!(reads.load(Ordering::Relaxed), asked);

            account.handle.dispose();
            second.handle.dispose();
            assert_eq!(partners.open(USER), [at('a')], "still reported once closed");
            tokio::time::pause();
            tokio::time::advance(REPORT_AFTER_CLOSE + Duration::from_secs(1)).await;
            assert!(partners.open(USER).is_empty());
            assert!(partners.book.lock().unwrap().open.is_empty());
        })
        .await;
}

#[tokio::test]
async fn an_unconfirmed_account_is_never_reported_and_a_refused_one_is_asked_once() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let registry = registry();
            let (read, reads) = roles(&[('b', agent('a')), ('c', Role::User)]);
            let partners = PartnerAccounts::new(read);
            let init = init(&at('c'), &at('b'), None);
            let account = testing::trading_account(&registry, USER, &init);
            partners.watch(&account, &init);
            tokio::time::timeout(Duration::from_secs(10), async {
                while reads.load(Ordering::Relaxed) < 2 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the account was never checked");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(partners.open(USER).is_empty());
            assert_eq!(reads.load(Ordering::Relaxed), 2);
        })
        .await;
}

#[test]
fn a_reply_is_bounded_sorted_and_without_duplicates() {
    let partners = PartnerAccounts::default();
    for digit in "fedcba98765fedcba98765".chars() {
        partners.report_for_test(USER, &at(digit));
    }
    let expected: Vec<_> = "56789abc".chars().map(at).collect();
    assert_eq!(partners.open(USER), expected);
}
