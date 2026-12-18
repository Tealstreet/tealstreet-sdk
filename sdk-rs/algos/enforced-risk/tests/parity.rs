//! Enforced-risk parity: the TypeScript policy is the oracle. `parity/oracle.ts` draws every family's
//! cases from a fixed seed and prints what TS answers; each case runs through the crate here and any
//! divergence fails. Nothing is written to disk and no expected value is checked in.

mod parity {
    pub mod book;
    pub mod cli;
    pub mod core;
    pub mod leaf;
    pub mod reservations;
    pub mod wire;
}

use parity::wire::{Wire, diff};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Families the oracle prints and this suite runs. A family missing from either side fails.
fn run(family: &str, input: &Wire) -> Option<Wire> {
    parity::leaf::run(family, input)
        .or_else(|| parity::core::run(family, input))
        .or_else(|| parity::reservations::run(family, input))
        .or_else(|| parity::cli::run(family, input))
}

const RUST_FAMILIES: [&[&str]; 4] = [
    parity::leaf::FAMILIES,
    parity::core::FAMILIES,
    parity::reservations::FAMILIES,
    parity::cli::FAMILIES,
];

const MAX_REPORTED_PER_FAMILY: usize = 5;

/// Members some expected output of a family must carry, so a draw that stops reaching the case they
/// prove fails instead of passing on easier cases: a cap the add floor set (TEAL-828).
const MUST_REACH: &[(&str, &str)] = &[("autoStopOpeningAtFloor", "minStopDistancePct")];

#[test]
fn enforced_risk_matches_the_typescript_oracle() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut oracle = Command::new("node")
        .args([
            "--import",
            "tsx",
            "sdk-rs/algos/enforced-risk/parity/oracle.ts",
        ])
        .current_dir(&repo)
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
    let mut reached: BTreeMap<&str, usize> = BTreeMap::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("oracle line");
        let case = Wire::from_json(serde_json::from_str(&line).expect("oracle JSON"));
        let family = case.get("family").str().to_string();
        let id = case.get("id").num();
        let input = case.get("input");
        let expected = case.get("output");
        *cases.entry(family.clone()).or_default() += 1;
        for (name, member) in MUST_REACH {
            if family == *name && expected.opt(member).is_some() {
                *reached.entry(*member).or_default() += 1;
            }
        }
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&family, input)));
        let found = match outcome {
            Ok(None) => {
                if !unknown.contains(&family) {
                    unknown.push(family.clone());
                }
                continue;
            }
            Ok(Some(actual)) => diff(expected, &actual, "output"),
            Err(panic) => Some(format!("panicked: {}", panic_text(&panic))),
        };
        if let Some(found) = found {
            let list = failures.entry(family.clone()).or_default();
            list.push(if list.len() < MAX_REPORTED_PER_FAMILY {
                format!("{family}#{id}: {found}\n  input: {}", input.to_json())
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
    let only = std::env::var("ENFORCED_RISK_PARITY_ONLY").unwrap_or_default();
    let only: Vec<&str> = only.split(',').filter(|name| !name.is_empty()).collect();
    let silent: Vec<&str> = RUST_FAMILIES
        .iter()
        .flat_map(|families| families.iter().copied())
        .filter(|name| only.is_empty() || only.contains(name))
        .filter(|name| !cases.contains_key(*name))
        .collect();
    assert!(
        silent.is_empty(),
        "families Rust runs but the oracle printed no case for: {silent:?}"
    );
    assert!(total > 0, "the oracle printed no cases");
    let unreached: Vec<&str> = MUST_REACH
        .iter()
        .filter(|(name, member)| cases.contains_key(*name) && !reached.contains_key(member))
        .map(|(name, _)| *name)
        .collect();
    assert!(
        unreached.is_empty(),
        "families whose cases never reached what they exist to prove: {unreached:?}"
    );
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
