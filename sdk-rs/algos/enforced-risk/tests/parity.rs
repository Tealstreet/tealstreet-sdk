//! Enforced-risk parity: the TypeScript policy is the oracle. `parity/oracle.ts` draws every family's
//! cases from a fixed seed and prints what TS answers; each case runs through the crate here and any
//! divergence fails. Nothing is written to disk and no expected value is checked in.

mod parity {
    pub mod diff;
    pub mod floor;
    pub mod legacy;
}

use parity::diff::diff;
use parity::legacy::legacy_auto_stop_case;
use safe_cex_enforced_risk::js::wire::Wire;
use safe_cex_enforced_risk::js::{FAMILIES, call};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Each case through `call`, the function the wasm export runs: `None` for a family the crate does
/// not know, else its answer or why it could not read the case.
fn run(family: &str, input: &Wire) -> Option<Result<Wire, String>> {
    let input = legacy_auto_stop_case(family, input);
    let answer = Wire::parse(&call(family, &input.to_text())).expect("call answers wire JSON");
    match (answer.opt("ok"), answer.opt("error")) {
        (Some(output), _) => Some(Ok(output.clone())),
        (None, Some(error)) if error.str().is_ok_and(|e| e.starts_with("unknown op ")) => None,
        (None, Some(error)) => Some(Err(error.str().unwrap_or_default().to_string())),
        (None, None) => Some(Err("call answered neither ok nor error".into())),
    }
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
        let case = Wire::parse(&line).expect("oracle JSON");
        let family = case.get("family").str().expect("family").to_string();
        let id = case.get("id").num().expect("id");
        let input = case.get("input");
        let expected = case.get("output");
        *cases.entry(family.clone()).or_default() += 1;
        floor_shapes.extend(parity::floor::floor_shapes(&family, input, expected));
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&family, input)));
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
                format!("{family}#{id}: {found}\n  input: {}", input.to_text())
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
    let silent: Vec<&str> = FAMILIES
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
    // A generator change that stops reaching the binding floor would otherwise compare nothing there.
    // Held at the default seed and scale, where every shape is known to be drawn.
    let default_draw = ["ENFORCED_RISK_PARITY_SEED", "ENFORCED_RISK_PARITY_SCALE"]
        .iter()
        .all(|name| std::env::var_os(name).is_none());
    if default_draw && cases.contains_key("autoStopOpeningFloor") {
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
