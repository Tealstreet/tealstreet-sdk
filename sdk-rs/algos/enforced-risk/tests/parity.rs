//! Enforced-risk parity: the TypeScript policy is the oracle. `parity/oracle.ts` draws every family's
//! cases from a fixed seed and prints what TS answers; each case runs through the crate here and any
//! divergence fails. Nothing is written to disk and no expected value is checked in.
//! `parity!` splits the families over tests, so each stays well under CI's 120 s per-test cap, and
//! `every_family_is_compared` and `the_oracle_draws_every_family` fail for a family no test compares.

mod parity {
    pub mod diff;
    pub mod floor;
    pub mod legacy;
}

use parity::diff::diff;
use parity::legacy::{is_legacy_family, legacy_auto_stop_case};
use safe_cex_enforced_risk::js::wire::Wire;
use safe_cex_enforced_risk::js::{FAMILIES, call};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// One line of the oracle. The case stays the text the oracle wrote, which is what a wasm host hands over.
#[derive(serde::Deserialize)]
struct Case<'a> {
    family: String,
    id: u64,
    #[serde(borrow)]
    input: &'a RawValue,
    #[serde(borrow)]
    output: &'a RawValue,
}

/// Each case through `call`, the function the wasm export runs: `None` for a family the crate does
/// not know, else its answer or why it could not read the case.
fn run(family: &str, input: &str) -> Option<Result<Wire, String>> {
    let answer = if is_legacy_family(family) {
        let input = Wire::parse(input).expect("oracle input");
        call(family, &legacy_auto_stop_case(&input).to_text())
    } else {
        call(family, input)
    };
    let answer = Wire::parse(&answer).expect("call answers wire JSON");
    match (answer.opt("ok"), answer.opt("error")) {
        (Some(output), _) => Some(Ok(output.clone())),
        (None, Some(error)) if error.str().is_ok_and(|e| e.starts_with("unknown op ")) => None,
        (None, Some(error)) => Some(Err(error.str().unwrap_or_default().to_string())),
        (None, None) => Some(Err("call answered neither ok nor error".into())),
    }
}

const MAX_REPORTED_PER_FAMILY: usize = 5;

const FLOOR_FAMILY: &str = "autoStopOpeningFloor";

/// The families `ENFORCED_RISK_PARITY_ONLY` asks for; empty for all of them.
fn asked_for() -> Vec<String> {
    let only = std::env::var("ENFORCED_RISK_PARITY_ONLY").unwrap_or_default();
    only.split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Compares every case the oracle draws for `families`, but for those `ENFORCED_RISK_PARITY_ONLY` leaves out.
fn compare(families: &[&str]) {
    let only = asked_for();
    let families: Vec<&str> = families
        .iter()
        .copied()
        .filter(|name| only.is_empty() || only.iter().any(|asked| asked == name))
        .collect();
    if !families.is_empty() {
        check_oracle(
            &families,
            &[("ENFORCED_RISK_PARITY_ONLY", &families.join(","))],
        );
    }
}

/// Runs the oracle under `env` and compares every case it prints; it must print one for each of `families`.
fn check_oracle(families: &[&str], env: &[(&str, &str)]) {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut oracle = Command::new("node")
        .args([
            "--import",
            "tsx",
            "sdk-rs/algos/enforced-risk/parity/oracle.ts",
        ])
        .current_dir(&repo)
        .env_remove("ENFORCED_RISK_PARITY_ONLY")
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("node runs the TypeScript oracle (yarn install at the repo root first)");
    let stdout = oracle.stdout.take().expect("oracle stdout");
    // drained beside stdout so a chatty oracle never blocks on a full pipe; shown only if it fails
    let mut stderr = oracle.stderr.take().expect("oracle stderr");
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stderr, &mut text).ok();
        text
    });

    let mut cases: BTreeMap<String, usize> = BTreeMap::new();
    let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut floor_shapes: BTreeSet<&str> = BTreeSet::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("oracle line");
        let Case {
            family,
            id,
            input,
            output,
        } = serde_json::from_str(&line).expect("oracle JSON");
        let expected = &Wire::parse(output.get()).expect("oracle output");
        *cases.entry(family.clone()).or_default() += 1;
        if family == FLOOR_FAMILY {
            let input = Wire::parse(input.get()).expect("oracle input");
            floor_shapes.extend(parity::floor::floor_shapes(&family, &input, expected));
        }
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&family, input.get())));
        let found = match outcome {
            Ok(None) => {
                if !unknown.contains(&family) {
                    unknown.push(family.clone());
                }
                continue;
            }
            Ok(Some(Ok(actual))) => diff(expected, &actual, "output"),
            Ok(Some(Err(error))) => Some(format!("unreadable: {error}")),
            Err(panic) => Some(format!("panicked: {}", panic_text(&panic))),
        };
        if let Some(found) = found {
            let list = failures.entry(family.clone()).or_default();
            list.push(if list.len() < MAX_REPORTED_PER_FAMILY {
                format!("{family}#{id}: {found}\n  input: {input}")
            } else {
                String::new()
            });
        }
    }
    let status = oracle.wait().expect("oracle exit");
    let errors = errors.join().unwrap_or_default();
    let tail: String = errors
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        status.success(),
        "the TypeScript oracle failed: {status}\n{tail}"
    );

    let total: usize = cases.values().sum();
    eprintln!(
        "enforced-risk parity: {total} cases across {} families",
        cases.len()
    );
    for (family, count) in &cases {
        let failed = failures.get(family).map_or(0, Vec::len);
        eprintln!("  {family}: {count} cases, {failed} divergent");
    }
    assert!(
        unknown.is_empty(),
        "families the oracle prints but Rust does not run: {unknown:?}"
    );
    // a family that stops producing cases, or one only Rust knows, would otherwise pass unseen
    let silent: Vec<&&str> = families
        .iter()
        .filter(|name| !cases.contains_key(**name))
        .collect();
    assert!(
        silent.is_empty(),
        "families Rust runs but the oracle printed no case for: {silent:?}"
    );
    assert!(total > 0, "the oracle printed no cases");
    // A generator change that stops reaching the binding floor would otherwise compare nothing there.
    // Held at the default seed and scale, where every shape is known to be drawn.
    let default_draw = ["ENFORCED_RISK_PARITY_SEED", "ENFORCED_RISK_PARITY_SCALE"]
        .iter()
        .all(|name| std::env::var_os(name).is_none() && env.iter().all(|(set, _)| set != name));
    if default_draw && cases.contains_key(FLOOR_FAMILY) {
        let missing: Vec<&&str> = parity::floor::FLOOR_SHAPES
            .iter()
            .filter(|shape| !floor_shapes.contains(*shape))
            .collect();
        assert!(
            missing.is_empty(),
            "autoStopOpeningFloor drew no case of {missing:?}"
        );
    }
    if !failures.is_empty() {
        let report: Vec<String> = failures
            .values()
            .flatten()
            .filter(|line| !line.is_empty())
            .cloned()
            .collect();
        panic!(
            "{} divergent cases:\n{}",
            failures.values().map(Vec::len).sum::<usize>(),
            report.join("\n")
        );
    }
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
        .unwrap_or_else(|| "non-text panic".to_string())
}

macro_rules! parity {
    ($($test:ident: $($family:literal),+;)*) => {
        $(#[test]
        fn $test() {
            compare(&[$($family),+]);
        })*

        /// Every family a test above compares.
        const COMPARED: &[&str] = &[$($($family),+),*];
    };
}

// Heavy families have a test to themselves; the cheap ones share one, since each test starts its own oracle.
parity! {
    leaves_match: "numbers", "walkLossDirection", "nativePositionSize", "riskCurrency", "settings",
        "attachedLegs", "venues", "autoStopRefusal";
    risk_decisions_match: "isWorkingOpeningOrder", "classifyExposure", "decideEnforcedRisk", "enforceOpeningRisk",
        "readEnforcedRiskBudget", "readEnforcedRiskVenueFloor", "unknownBracketMessage", "beyondUnknownMessage";
    max_loss_stops_match: "maxLossStopPrice", "maxLossStopPriceEdge";
    auto_stops_match: "autoStopPrice", "autoStopBook", "autoStopPriceFloor";
    auto_stop_openings_match: "autoStopOpening";
    auto_stop_opening_floors_match: "autoStopOpeningFloor";
    amends_match: "decideEntryStopAmend", "decideOpeningAmend";
    stop_edits_match: "decideStopEdit", "decideStopCloser", "decideStopLimitCross", "decideStopSmaller";
    partials_beside_a_full_stop_match: "partialBesideFull";
    reservations_match: "reservationSequence", "withReservations", "reserveRestingEntries", "restingSendId";
    cli_gates_match: "gateCliAlgoStart", "gateCliOrder";
}

/// A family in no `parity!` test, in two of them, or asked for by a name nothing knows.
#[test]
fn every_family_is_compared() {
    let mut compared = COMPARED.to_vec();
    compared.sort_unstable();
    let mut known: Vec<&str> = FAMILIES
        .iter()
        .flat_map(|list| list.iter().copied())
        .collect();
    known.sort_unstable();
    assert_eq!(
        compared, known,
        "each family belongs to exactly one parity! test"
    );
    let strangers: Vec<String> = asked_for()
        .into_iter()
        .filter(|name| !known.contains(&name.as_str()))
        .collect();
    assert!(
        strangers.is_empty(),
        "ENFORCED_RISK_PARITY_ONLY names no such family: {strangers:?}"
    );
}

/// The oracle alone, one case a family: one it draws that Rust does not run fails, though no test asks for it.
#[test]
fn the_oracle_draws_every_family() {
    check_oracle(COMPARED, &[("ENFORCED_RISK_PARITY_SCALE", "0")]);
}
