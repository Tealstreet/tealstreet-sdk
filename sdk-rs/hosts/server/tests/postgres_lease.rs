//! Who may send for one user, with the real SQL on a real Postgres. Each box is a process of
//! its own that can be frozen or killed, and reaches the database through a relay that can be
//! cut or slowed. Every send is written down with the time from a clock all of them share.
//! Needs Postgres 16's `initdb`, `pg_ctl` and `psql` (`PG_BIN`, or where Debian puts them).
#![cfg(unix)]
use safe_cex_exchange_server::{
    postgres_lease::{Database, Lease, Placement, keep},
    steady_clock,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WINDOW: Duration = Duration::from_millis(2_500);
const MARGIN: Duration = Duration::from_millis(500);
const RENEW_EVERY: Duration = Duration::from_millis(200);
const USER: &str = "user";

/// The child: keeps its box's lease, asks for the user all the time, and sends for them
/// whenever it may. `ignored`, so that only a parent runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "one box of the tests below"]
async fn one_box() {
    let Ok(name) = std::env::var("LEASE_TEST_BOX") else {
        return;
    };
    let login = std::env::var("LEASE_TEST_LOGIN").unwrap();
    let mut sends = std::fs::OpenOptions::new()
        .append(true)
        .open(std::env::var("LEASE_TEST_SENDS").unwrap())
        .unwrap();
    let database = Database::parse(&login, None, &name).unwrap();
    let lease = Arc::new(Lease::default());
    let placed = Arc::new(AtomicU64::new(0));
    tokio::spawn(keep(database.clone(), lease.clone(), RENEW_EVERY));
    tokio::spawn({
        let (lease, placed) = (lease.clone(), placed.clone());
        async move {
            let mut session = None;
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let Some(epoch) = lease.epoch().filter(|epoch| *epoch != placed.load(SeqCst))
                else {
                    continue;
                };
                if session.is_none() {
                    session = database.connect().await.ok();
                }
                let Some(open) = &session else { continue };
                match open.place(epoch, USER).await {
                    Ok(Placement::Here) => placed.store(epoch, SeqCst),
                    Ok(_) => {}
                    Err(_) => session = None,
                }
            }
        }
    });
    loop {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let at = steady_clock::now();
        let epoch = placed.load(SeqCst);
        if epoch > 0 && lease.acting(epoch) {
            use std::io::Write;
            let line = format!("{name} {epoch} {}\n", at.as_micros());
            sends.write_all(line.as_bytes()).unwrap();
        }
    }
}

fn postgres(tool: &str) -> Command {
    let named = std::env::var_os("PG_BIN").map(PathBuf::from);
    let debian = (16..=18).map(|version| format!("/usr/lib/postgresql/{version}/bin").into());
    let brewed = ["/opt/homebrew/opt/postgresql@16/bin".into()];
    let directory = named
        .into_iter()
        .chain(debian)
        .chain(brewed)
        .find(|directory: &PathBuf| directory.join(tool).exists())
        .expect("Postgres 16 is installed, or PG_BIN names its programs");
    let mut command = Command::new(directory.join(tool));
    command.env("LC_ALL", "C").stdout(Stdio::null());
    command
}

fn run(command: &mut Command) {
    let done = command.stderr(Stdio::piped()).output().unwrap();
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{command:?}: {said}");
}

/// Below the range that outgoing connections take theirs from, or one of them could hold the
/// port while the server is down.
async fn free_port() -> u16 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let step = u64::from(std::process::id()) * 16 + NEXT.fetch_add(1, SeqCst);
        let port = 20_000 + u16::try_from(step % 10_000).unwrap();
        if TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
    }
}

struct Cluster {
    directory: PathBuf,
    port: u16,
}

impl Cluster {
    async fn start() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "box-lease-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, SeqCst)
        );
        let directory = std::env::temp_dir().join(name);
        std::fs::create_dir(&directory).unwrap();
        let port = free_port().await;
        let cluster = Self { directory, port };
        run(postgres("initdb")
            .args(["-A", "trust", "-U", "postgres", "-N", "-D"])
            .arg(cluster.data()));
        cluster.serve();
        cluster.sql(&[
            "-1",
            "-f",
            concat!(env!("CARGO_MANIFEST_DIR"), "/sql/hosting.sql"),
        ]);
        cluster.sql(&[
            "-1",
            "-f",
            concat!(env!("CARGO_MANIFEST_DIR"), "/sql/hosting.sql"),
        ]);
        for (name, value) in [("lease_window", WINDOW), ("takeover_margin", MARGIN)] {
            cluster.sql(&[
                "-c",
                &format!(
                    "CREATE OR REPLACE FUNCTION hosting.{name}() RETURNS interval LANGUAGE sql
                     IMMUTABLE AS $$ SELECT interval '{} milliseconds' $$",
                    value.as_millis()
                ),
            ]);
        }
        std::fs::write(cluster.sends_file(), "").unwrap();
        cluster
    }

    fn data(&self) -> PathBuf {
        self.directory.join("data")
    }
    fn sends_file(&self) -> PathBuf {
        self.directory.join("sends")
    }

    fn serve(&self) {
        self.serve_with("");
    }

    fn serve_with(&self, more: &str) {
        let options = format!(
            "-p {} -c listen_addresses=127.0.0.1 -c unix_socket_directories='' -c fsync=off {more}",
            self.port
        );
        run(postgres("pg_ctl")
            .args(["start", "-w", "-o", &options, "-l"])
            .arg(self.directory.join("log"))
            .arg("-D")
            .arg(self.data()));
    }

    fn stop(&self) {
        run(postgres("pg_ctl")
            .args(["stop", "-w", "-m", "immediate", "-D"])
            .arg(self.data()));
    }

    fn psql(&self, role: &str, arguments: &[&str]) -> Command {
        let mut psql = postgres("psql");
        psql.args([
            "-X",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
            "-h",
            "127.0.0.1",
            "-d",
            "postgres",
        ])
        .args(["-U", role, "-p", &self.port.to_string()])
        .args(arguments);
        psql
    }

    fn sql(&self, arguments: &[&str]) {
        run(&mut self.psql("postgres", arguments));
    }

    /// Every send so far: box, epoch, time.
    fn sends(&self) -> Vec<(String, u64, Duration)> {
        let text = std::fs::read_to_string(self.sends_file()).unwrap();
        // The last line may still be being written.
        let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
        let mut sends: Vec<_> = whole
            .lines()
            .map(|line| {
                let [name, epoch, at] = line.split(' ').collect::<Vec<_>>()[..] else {
                    panic!("malformed send {line:?}");
                };
                let at = Duration::from_micros(at.parse().unwrap());
                (name.to_owned(), epoch.parse().unwrap(), at)
            })
            .collect();
        sends.sort_by_key(|send| send.2);
        sends
    }

    /// The boxes in the order they sent, one entry for each turn. Two boxes that act for the
    /// user at once show up as many turns.
    fn turns(&self) -> Vec<String> {
        let mut turns: Vec<String> = self.sends().into_iter().map(|send| send.0).collect();
        turns.dedup();
        turns
    }

    fn count_since(&self, name: &str, since: Duration) -> usize {
        let sends = self.sends();
        let counted = sends
            .iter()
            .filter(|send| send.0 == name && send.2 >= since);
        counted.count()
    }

    /// Waits until `name` has sent for the user after `since`.
    async fn sending(&self, name: &str, since: Duration) {
        for _ in 0..400 {
            if self.count_since(name, since) > 3 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let log = std::fs::read_to_string(self.directory.join("log")).unwrap_or_default();
        panic!("box {name} never sent; turns {:?}\n{log}", self.turns());
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = postgres("pg_ctl")
            .args(["stop", "-m", "immediate", "-D"])
            .arg(self.data())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// What the road to the database does to an answer: a delay, or `CUT`: nothing gets through
/// either way and nobody is told, as when a network goes away.
const CUT: u64 = u64::MAX;
/// Each new connection is closed at once.
const REFUSED: u64 = u64::MAX - 1;

struct Box_ {
    name: &'static str,
    road: Arc<AtomicU64>,
    port: u16,
    sends: PathBuf,
    process: Child,
}

impl Box_ {
    async fn start(name: &'static str, cluster: &Cluster) -> Self {
        let road = Arc::new(AtomicU64::new(0));
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = relay.local_addr().unwrap().port();
        let (conditions, database) = (road.clone(), cluster.port);
        tokio::spawn(async move {
            while let Ok((client, _)) = relay.accept().await {
                tokio::spawn(carry(client, database, conditions.clone()));
            }
        });
        let sends = cluster.sends_file();
        let process = Self::launch(name, port, &sends);
        Self {
            name,
            road,
            port,
            sends,
            process,
        }
    }

    fn launch(name: &str, port: u16, sends: &Path) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "one_box", "--ignored", "--nocapture"])
            .env("LEASE_TEST_BOX", name)
            .env(
                "LEASE_TEST_LOGIN",
                format!("postgres://exchange_box@127.0.0.1:{port}/postgres"),
            )
            .env("LEASE_TEST_SENDS", sends)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn signal(&self, signal: libc::c_int) {
        let process = libc::pid_t::try_from(self.process.id()).unwrap();
        // SAFETY: a plain signal to our own child, which has not been waited for yet.
        assert_eq!(unsafe { libc::kill(process, signal) }, 0);
    }

    fn restart(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
        self.process = Self::launch(self.name, self.port, &self.sends);
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

async fn carry(client: TcpStream, database: u16, road: Arc<AtomicU64>) {
    if road.load(SeqCst) == REFUSED {
        return;
    }
    let Ok(server) = TcpStream::connect(("127.0.0.1", database)).await else {
        return;
    };
    let (from_client, to_client) = client.into_split();
    let (from_server, to_server) = server.into_split();
    tokio::select! {
        () = pass(from_client, to_server, &road, false) => {}
        () = pass(from_server, to_client, &road, true) => {}
    }
}

async fn pass(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    road: &AtomicU64,
    answers: bool,
) {
    let mut bytes = [0; 16_384];
    loop {
        let Ok(read @ 1..) = from.read(&mut bytes).await else {
            return;
        };
        match road.load(SeqCst) {
            CUT => std::future::pending().await,
            delay if answers => tokio::time::sleep(Duration::from_millis(delay)).await,
            _ => {}
        }
        if to.write_all(&bytes[..read]).await.is_err() {
            return;
        }
    }
}

/// Box 01 has the user; box 02 asks for them all the time.
async fn two_boxes() -> (Cluster, Box_, Box_) {
    let cluster = Cluster::start().await;
    let first = Box_::start("01", &cluster).await;
    cluster.sending("01", Duration::ZERO).await;
    let second = Box_::start("02", &cluster).await;
    // Long enough for 02 to be allowed a takeover.
    tokio::time::sleep(WINDOW * 2).await;
    assert_eq!(cluster.turns(), ["01"]);
    (cluster, first, second)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_gone_for_less_than_the_window_interrupts_nobody() {
    let (cluster, _first, _second) = two_boxes().await;
    let gone = steady_clock::now();
    cluster.stop();
    cluster.serve();
    let back = steady_clock::now();
    assert!(
        back - gone < WINDOW - RENEW_EVERY * 2,
        "the outage itself was short"
    );
    tokio::time::sleep(WINDOW * 2).await;
    let times: Vec<_> = cluster.sends().iter().map(|send| send.2).collect();
    let longest = times
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .max()
        .unwrap();
    assert!(longest < WINDOW * 3 / 4, "sending stopped for {longest:?}");
    assert_eq!(cluster.turns(), ["01"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_gone_for_longer_pauses_everyone_and_moves_nobody() {
    let (cluster, first, _second) = two_boxes().await;
    let gone = steady_clock::now();
    cluster.stop();
    tokio::time::sleep(WINDOW * 3).await;
    let back = steady_clock::now();
    assert_eq!(
        cluster.count_since("01", gone + WINDOW),
        0,
        "it paused in time"
    );
    // The other box is back first, and finds this one's lease run out.
    first.road.store(REFUSED, SeqCst);
    cluster.serve();
    tokio::time::sleep(WINDOW / 2).await;
    first.road.store(0, SeqCst);
    cluster.sending("01", back).await;
    tokio::time::sleep(WINDOW * 2).await;
    assert_eq!(cluster.turns(), ["01"], "the other box took nobody");
    let epochs: std::collections::HashSet<_> = cluster.sends().iter().map(|send| send.1).collect();
    assert_eq!(epochs.len(), 1, "it went on under the same epoch");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_box_cut_off_stops_before_the_other_takes_over_and_never_comes_back_for_them() {
    let (cluster, first, _second) = two_boxes().await;
    let cut = steady_clock::now();
    first.road.store(CUT, SeqCst);
    cluster.sending("02", cut).await;
    first.road.store(0, SeqCst);
    // Time enough for 01 to reconnect, learn that it was fenced and ask for the user again.
    tokio::time::sleep(WINDOW * 3).await;
    assert_eq!(cluster.turns(), ["01", "02"]);
    let sends = cluster.sends();
    let last = sends.iter().rfind(|send| send.0 == "01").unwrap().2;
    let next = sends.iter().find(|send| send.0 == "02").unwrap().2;
    assert!(next - last >= MARGIN, "only {:?} between them", next - last);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_box_frozen_past_its_lease_sends_nothing_when_it_wakes() {
    let (cluster, first, _second) = two_boxes().await;
    first.signal(libc::SIGSTOP);
    let frozen = steady_clock::now();
    cluster.sending("02", frozen).await;
    first.signal(libc::SIGCONT);
    tokio::time::sleep(WINDOW * 3).await;
    assert_eq!(cluster.turns(), ["01", "02"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_answer_shortens_the_lease_and_one_later_than_the_window_gives_none() {
    let (cluster, first, _second) = two_boxes().await;
    let slowed = steady_clock::now();
    first.road.store(1_800, SeqCst);
    tokio::time::sleep(WINDOW * 4).await;
    assert_eq!(
        cluster.turns(),
        ["01"],
        "the database still hears from it in time"
    );
    let sends = cluster.sends();
    let times: Vec<_> = sends
        .iter()
        .map(|send| send.2)
        .filter(|at| *at >= slowed)
        .collect();
    let longest = times
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .max()
        .unwrap();
    assert!(longest > MARGIN, "it paused between answers");
    // Later than the window, sooner than the client gives up.
    first.road.store(2_750, SeqCst);
    let later = steady_clock::now();
    tokio::time::sleep(WINDOW * 5).await;
    assert_eq!(cluster.count_since("01", later + WINDOW * 2), 0);
    // The database may or may not have seen its lease run out in between.
    let turns = cluster.turns();
    assert!(turns == ["01"] || turns == ["01", "02"], "{turns:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_box_has_a_new_epoch_and_no_user_of_the_old_one() {
    let (cluster, mut first, second) = two_boxes().await;
    drop(second);
    let before = cluster.sends().last().unwrap().1;
    first.restart();
    let restarted = steady_clock::now();
    cluster.sending("01", restarted).await;
    let after = cluster.sends().last().unwrap().1;
    assert!(after > before, "epoch {before} then {after}");

    // With another box asking, either may get the user, but only one does.
    let _second = Box_::start("02", &cluster).await;
    tokio::time::sleep(WINDOW * 2).await;
    first.restart();
    tokio::time::sleep(WINDOW * 3).await;
    let turns = cluster.turns();
    assert!(turns.len() <= 2, "{turns:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_boxes_login_can_run_its_functions_and_nothing_else() {
    let cluster = Cluster::start().await;
    cluster.sql(&["-c", "CREATE ROLE anon LOGIN"]);
    let boot = "'00000000-0000-4000-8000-000000000000'";
    let start = format!("SELECT * FROM hosting.start_box('01', {boot})");
    let allowed = |role: &str, statement: &str| {
        let done = cluster.psql(role, &["-c", statement]).output().unwrap();
        done.status.success()
    };
    assert!(allowed("exchange_box", &start));
    assert!(!allowed("anon", &start));
    for refused in [
        "SELECT * FROM hosting.box_lease",
        "SELECT * FROM hosting.user_residency",
        "UPDATE hosting.box_lease SET epoch = 9",
        "DELETE FROM hosting.user_residency",
        "CREATE TABLE hosting.mine ()",
    ] {
        assert!(!allowed("exchange_box", refused), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_server_our_own_authority_signed_for_this_address_is_trusted() {
    let cluster = Cluster::start().await;
    let file = |name: &str| cluster.directory.join(name).to_str().unwrap().to_owned();
    let openssl = |arguments: &[&str]| run(Command::new("openssl").args(arguments));
    for authority in ["ours", "other"] {
        let (key, certificate) = (file(&format!("{authority}.key")), file(authority));
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "2",
            "-subj",
            &format!("/CN={authority}"),
            "-keyout",
            &key,
            "-out",
            &certificate,
        ]);
    }
    let (key, request) = (file("server.key"), file("request"));
    openssl(&[
        "req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=db", "-keyout", &key, "-out",
        &request,
    ]);
    let connect = async |authority: &str| {
        let login = format!(
            "postgres://exchange_box@127.0.0.1:{}/postgres",
            cluster.port
        );
        let database = Database::parse(&login, Some(&file(authority)), "01").unwrap();
        database.connect().await
    };
    assert!(connect("ours").await.is_err(), "a server without TLS");
    for (address, trusted) in [("127.0.0.1", true), ("192.0.2.1", false)] {
        std::fs::write(file("names"), format!("subjectAltName=IP:{address}")).unwrap();
        openssl(&[
            "x509",
            "-req",
            "-days",
            "2",
            "-in",
            &request,
            "-CA",
            &file("ours"),
            "-CAkey",
            &file("ours.key"),
            "-set_serial",
            "1",
            "-extfile",
            &file("names"),
            "-out",
            &file("server"),
        ]);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        cluster.stop();
        cluster.serve_with(&format!(
            "-c ssl=on -c ssl_cert_file={} -c ssl_key_file={key}",
            file("server")
        ));
        assert_eq!(
            connect("ours").await.is_ok(),
            trusted,
            "signed for {address}"
        );
        assert!(connect("other").await.is_err(), "another authority");
    }
    let lease = Lease::default();
    assert!(connect("missing").await.is_err() && !lease.acting(1));
}
