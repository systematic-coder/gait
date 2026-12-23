//! Replay of scrubbed real session logs (recorded on the lane machine, every free-text value
//! replaced by a placeholder; ids, order and numbers kept). Each log is folded whole and prefix by
//! prefix: the fold must never fail or panic, and the transcript shape must match the committed
//! `<log>.shape` file (`UPDATE_SNAPSHOTS=1` rewrites them).
use gait_state::session::log::read_events;
use gait_state::session::retrace::{active_agent, active_mutations, messages, AgentState};
use std::path::PathBuf;

fn logs_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("tests/fixtures/logs")
}

fn shape(events: &[gait_state::gait::log::v1::Event]) -> String {
    let msgs = messages(events).expect("the fold accepts a recorded log");
    let mut out = format!("events {}\nmessages {}\n", events.len(), msgs.len());
    for m in &msgs {
        let d = format!("{m:?}");
        out.push_str(d.split(|c: char| !c.is_alphanumeric()).next().unwrap_or(""));
        out.push('\n');
    }
    let agent = active_agent(events, AgentState::default());
    out.push_str(&format!("tools {}\n", agent.tools.len()));
    out.push_str(&format!("mutations {}\n", active_mutations(events).len()));
    out
}

#[test]
fn every_recorded_log_folds_to_its_committed_shape() {
    let update = std::env::var_os("UPDATE_SNAPSHOTS").is_some();
    let mut seen = 0;
    for entry in std::fs::read_dir(logs_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        seen += 1;
        let events = read_events(&path).expect("the log reads");
        let got = shape(&events);
        let want_path = path.with_extension("shape");
        if update {
            std::fs::write(&want_path, &got).unwrap();
        } else {
            let want = std::fs::read_to_string(&want_path)
                .unwrap_or_else(|_| panic!("missing {}", want_path.display()));
            assert_eq!(got, want, "{}", path.display());
        }
    }
    assert!(seen >= 8, "the recorded logs are present");
}

#[test]
fn folding_any_prefix_of_a_recorded_log_does_not_fail() {
    for entry in std::fs::read_dir(logs_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let events = read_events(&path).unwrap();
        for n in 0..=events.len() {
            let prefix = &events[..n];
            messages(prefix).unwrap_or_else(|e| panic!("{} prefix {n}: {e:?}", path.display()));
            let _ = active_agent(prefix, AgentState::default());
            let _ = active_mutations(prefix);
        }
    }
}
