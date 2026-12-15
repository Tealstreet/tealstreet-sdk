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

const MAX_REPORTED_PER_FAMILY: usize = 5;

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
        .stderr(Stdio::null())
        .spawn()
        .expect("node runs the TypeScript oracle (yarn install at the repo root first)");
    let stdout = oracle.stdout.take().expect("oracle stdout");

    let mut cases: BTreeMap<String, usize> = BTreeMap::new();
    let mut failures: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unknown: Vec<String> = Vec::new();
    for line in BufReader::new(stdout).lines() {
        let line = line.expect("oracle line");
        let case = Wire::from_json(serde_json::from_str(&line).expect("oracle JSON"));
        let family = case.get("family").str().to_string();
        let id = case.get("id").num();
        let input = case.get("input");
        let expected = case.get("output");
        *cases.entry(family.clone()).or_default() += 1;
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
    assert!(status.success(), "the TypeScript oracle failed: {status}");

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
    assert!(total > 0, "the oracle printed no cases");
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
