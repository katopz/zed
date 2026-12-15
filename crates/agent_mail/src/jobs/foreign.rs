//! Issue 110: a foreign poisoner's DRIVER, not just its instance. Sprint!326
//! T5 names the remote source of a poisoner and auto-cancels; a loop that
//! re-fires from the same source every few minutes still cost three
//! cross-session mails to stop. Here: the staged-source tripwire (an
//! interpreter running a file staged under a temp dir — source on a bin-only
//! rig), and a per-source fire ledger that escalates to the SOURCE rig once
//! one source fires [`ESCALATE_AT_FIRES`] times inside [`FIRE_WINDOW_SECS`].

use super::Poison;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Fires from one source inside the window that make a loop, not a mistake.
pub const ESCALATE_AT_FIRES: usize = 3;
/// The window fires are counted in; also the re-escalation cooldown.
pub const FIRE_WINDOW_SECS: u64 = 60 * 60;

/// Interpreters whose first file argument is the program actually run.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "bash", "sh", "zsh", "perl", "ruby", "deno", "bun", "uv",
];
/// Where a staged script lives when it was copied in rather than installed.
const STAGING_PREFIXES: &[&str] = &["/tmp/", "/private/tmp/", "/var/folders/", "/dev/shm/"];

/// `Some(note)` when `command` is an interpreter running a script staged
/// under a temp dir — source code on the rig, which bin-only rigs never
/// carry (the incident: `python3 /tmp/gguf_scan.py` on bmo).
pub fn staged_source(command: &str) -> Option<String> {
    let mut words = command.split_whitespace();
    let program = words.next()?;
    let interpreter = program.rsplit('/').next().unwrap_or(program);
    let known = INTERPRETERS.iter().any(|name| {
        interpreter == *name
            || interpreter
                .strip_prefix(name)
                .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
    });
    if !known {
        return None;
    }
    let script = words.find(|word| {
        STAGING_PREFIXES
            .iter()
            .any(|prefix| word.starts_with(prefix))
    })?;
    Some(format!(
        "STAGED SOURCE: {interpreter} runs {script} (source staged on a bin-only rig)"
    ))
}

/// One fire: a distinct poisoner process from a named source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fire {
    pub at: String,
    pub pid: u32,
    /// sprint!509 — the poisoner's full command line at contender-snapshot
    /// time, so a ledger replay names the process (the 12-14 rsync kill was
    /// attributed to a BOX IP because the mails rotated the only record
    /// carrying args; `Poison.command` dies with the mail, `Fire.command`
    /// survives in the persisted ledger). `None` = the poisoner died before
    /// the snapshot or its command line read empty (the pre-509 records).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceFires {
    pub fires: Vec<Fire>,
    #[serde(default)]
    pub escalated_at: Option<String>,
}

/// Per-source fire ledger, keyed by the poisoner's `source` (`from <ip>`).
/// Persisted beside the job queue; distinct sources never pool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FireLedger(pub BTreeMap<String, SourceFires>);

impl FireLedger {
    /// Records every sourced poisoner in `fresh` (one fire per pid), drops
    /// fires older than the window, and returns the sources that just crossed
    /// [`ESCALATE_AT_FIRES`] and were not escalated inside the window — each
    /// is marked escalated at `now`.
    pub fn record(&mut self, fresh: &[Poison], now: &str) -> Vec<String> {
        for poison in fresh {
            let Some(source) = poison.source.as_deref() else {
                continue;
            };
            let entry = self.0.entry(source.to_string()).or_default();
            if !entry.fires.iter().any(|fire| fire.pid == poison.pid) {
                entry.fires.push(Fire {
                    at: poison.at.clone(),
                    pid: poison.pid,
                    command: poison.command.clone(),
                });
            }
        }
        let mut due = Vec::new();
        for (source, entry) in &mut self.0 {
            entry
                .fires
                .retain(|fire| super::elapsed_secs(&fire.at, now) < FIRE_WINDOW_SECS);
            let cooled = entry
                .escalated_at
                .as_deref()
                .is_none_or(|at| super::elapsed_secs(at, now) >= FIRE_WINDOW_SECS);
            if entry.fires.len() >= ESCALATE_AT_FIRES && cooled {
                entry.escalated_at = Some(now.to_string());
                due.push(source.clone());
            }
        }
        self.0.retain(|_, entry| {
            !entry.fires.is_empty()
                || entry
                    .escalated_at
                    .as_deref()
                    .is_some_and(|at| super::elapsed_secs(at, now) < FIRE_WINDOW_SECS)
        });
        due
    }
}

/// The rig a `from <ip>` source names: the rig whose ssh route targets that
/// host. `None` when no configured route matches (a bridge address, a
/// foreign box) — the caller falls back to the orchestrator.
pub fn source_rig(rigs: &crate::Rigs, source: &str) -> Option<String> {
    let ip = source.strip_prefix("from ")?.trim();
    rigs.rigs.iter().find_map(|(name, rig)| {
        rig.ssh
            .iter()
            .any(|route| {
                let host = route.target().rsplit('@').next().unwrap_or_default();
                host.split(':').next() == Some(ip)
            })
            .then(|| name.clone())
    })
}

/// One poisoner as the POISON and escalation mails name it: name, pid,
/// source, the captured ancestry, and the staged-source flag.
pub fn describe(poison: &Poison) -> String {
    let mut parts = vec![format!("pid {}", poison.pid)];
    parts.extend(poison.source.clone());
    parts.extend(poison.ancestry.as_ref().map(|chain| format!("via {chain}")));
    parts.extend(poison.command.as_deref().and_then(staged_source));
    format!("{} ({})", poison.name, parts.join(", "))
}

/// Records `fresh` in the ledger at `ledger_path` and returns one
/// `(target rig, stop demand)` per source that just crossed the threshold.
/// The target is the rig the source names, else the orchestrator, else this
/// rig. Unsourced batches never touch the file.
pub fn stop_demands(
    ledger_path: &std::path::Path,
    rigs: &crate::Rigs,
    fresh: &[Poison],
    victim: &str,
    now: &str,
) -> Vec<(String, String)> {
    if fresh.iter().all(|poison| poison.source.is_none()) {
        return Vec::new();
    }
    let mut ledger: FireLedger = super::read_json(ledger_path).unwrap_or_default();
    let due = ledger.record(fresh, now);
    if let Err(error) = super::write_json(ledger_path, &ledger) {
        eprintln!("[jobs] foreign fire ledger not saved: {error:#}");
    }
    due.into_iter()
        .filter_map(|source| {
            let fires = ledger.0.get(&source)?;
            let target = source_rig(rigs, &source)
                .or_else(|| rigs.orchestrator.clone())
                .unwrap_or_else(|| rigs.self_rig.clone());
            Some((target, escalation_body(victim, &source, fires, fresh)))
        })
        .collect()
}

/// The stop demand mailed to the source rig's free agent.
pub fn escalation_body(
    victim: &str,
    source: &str,
    fires: &SourceFires,
    latest: &[Poison],
) -> String {
    let stamps = fires
        .fires
        .iter()
        .map(|fire| format!("{} pid {}", fire.at, fire.pid))
        .collect::<Vec<_>>()
        .join("; ");
    let named = latest
        .iter()
        .filter(|poison| poison.source.as_deref() == Some(source))
        .map(describe)
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "STOP DEMAND (issue 110): {} processes {source} poisoned exclusive jobs on {victim} \
         within {} min ({stamps}). Latest: {named}. Each fire cancels the exclusive holder's \
         run. Find the session re-firing this from your box (look for an ssh client to {victim}), \
         stop the loop, and queue the work with `agent-mail rig run {victim} --shared …` instead \
         of bare ssh.",
        fires.fires.len(),
        FIRE_WINDOW_SECS / 60,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fire(pid: u32, at: &str, source: Option<&str>) -> Poison {
        Poison {
            at: at.into(),
            pid,
            name: "python3".into(),
            command: Some("python3 /tmp/gguf_scan.py 12".into()),
            source: source.map(str::to_string),
            ancestry: Some("sshd(10) > zsh(11) > python3(12)".into()),
        }
    }

    #[test]
    fn three_fires_from_one_source_escalate_once_and_sources_never_pool() {
        let mut ledger = FireLedger::default();
        let amo = Some("from 192.168.10.1");
        let other = Some("from 100.85.179.44");
        assert!(
            ledger
                .record(
                    &[fire(1, "2026-12-09T00:50:00Z", amo)],
                    "2026-12-09T00:50:00Z"
                )
                .is_empty()
        );
        assert!(
            ledger
                .record(
                    &[
                        fire(2, "2026-12-09T00:51:00Z", amo),
                        fire(9, "2026-12-09T00:51:00Z", other)
                    ],
                    "2026-12-09T00:51:00Z"
                )
                .is_empty()
        );
        // The same pid seen again is the same fire.
        assert!(
            ledger
                .record(
                    &[fire(2, "2026-12-09T00:52:00Z", amo)],
                    "2026-12-09T00:52:00Z"
                )
                .is_empty()
        );
        assert_eq!(
            ledger.record(
                &[
                    fire(3, "2026-12-09T00:54:00Z", amo),
                    fire(8, "2026-12-09T00:54:00Z", other)
                ],
                "2026-12-09T00:54:00Z"
            ),
            ["from 192.168.10.1"],
            "two fires from another source never pool into the first's count"
        );
        assert!(
            ledger
                .record(
                    &[fire(4, "2026-12-09T00:56:00Z", amo)],
                    "2026-12-09T00:56:00Z"
                )
                .is_empty(),
            "escalated once per window"
        );
        // Unsourced (local) poisoners never count.
        assert!(
            ledger
                .record(
                    &[fire(5, "2026-12-09T00:57:00Z", None)],
                    "2026-12-09T00:57:00Z"
                )
                .is_empty()
        );
        // Past the window the old fires age out and the cooldown lifts.
        assert!(ledger.record(&[], "2026-12-09T02:00:00Z").is_empty());
        assert!(
            ledger.0.is_empty(),
            "an aged-out ledger forgets: {ledger:?}"
        );
    }

    #[test]
    fn the_third_fire_across_probes_yields_one_stop_demand_to_the_source_rig() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("foreign_fires.json");
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"bmo","orchestrator":"amo","rigs":{"amo":{"ssh":["katopz@192.168.10.1"]},"bmo":{"ssh":[]}}}"#,
        )
        .unwrap();
        let amo = Some("from 192.168.10.1");
        let stranger = Some("from 203.0.113.9");
        // Each probe is a separate call (a separate executor tick): the
        // ledger file carries the count between them.
        for (pid, at) in [(1, "2026-12-09T00:50:00Z"), (2, "2026-12-09T00:51:00Z")] {
            assert!(stop_demands(&ledger, &rigs, &[fire(pid, at, amo)], "bmo", at).is_empty());
        }
        assert!(
            stop_demands(
                &ledger,
                &rigs,
                &[fire(7, "2026-12-09T00:52:00Z", None)],
                "bmo",
                "2026-12-09T00:52:00Z"
            )
            .is_empty()
        );
        let demands = stop_demands(
            &ledger,
            &rigs,
            &[fire(3, "2026-12-09T00:54:00Z", amo)],
            "bmo",
            "2026-12-09T00:54:00Z",
        );
        assert_eq!(demands.len(), 1);
        assert_eq!(demands[0].0, "amo");
        assert!(demands[0].1.contains("STOP DEMAND"), "{}", demands[0].1);
        assert!(
            demands[0]
                .1
                .contains("via sshd(10) > zsh(11) > python3(12)")
        );
        assert!(demands[0].1.contains("STAGED SOURCE"));
        // An unresolvable source escalates to the orchestrator.
        for (pid, at) in [(20, "2026-12-09T00:55:00Z"), (21, "2026-12-09T00:56:00Z")] {
            assert!(stop_demands(&ledger, &rigs, &[fire(pid, at, stranger)], "bmo", at).is_empty());
        }
        let demands = stop_demands(
            &ledger,
            &rigs,
            &[fire(22, "2026-12-09T00:57:00Z", stranger)],
            "bmo",
            "2026-12-09T00:57:00Z",
        );
        assert_eq!(
            demands
                .iter()
                .map(|(target, _)| target.as_str())
                .collect::<Vec<_>>(),
            ["amo"]
        );
    }

    #[test]
    fn staged_source_flags_interpreters_running_temp_files_only() {
        assert!(staged_source("python3 /tmp/gguf_scan.py 12 13").is_some());
        assert!(staged_source("/opt/homebrew/bin/python3.12 -u /private/tmp/x.py").is_some());
        assert!(staged_source("bash /var/folders/ab/T/run.sh").is_some());
        assert_eq!(staged_source("python3 /Users/k/git/riir-ai/scan.py"), None);
        assert_eq!(
            staged_source("/tmp/riir-vessel verify"),
            None,
            "a staged BINARY is allowed"
        );
        assert_eq!(staged_source("cargo build --target-dir /tmp/t"), None);
        assert_eq!(staged_source("pythonista /tmp/x.py"), None);
    }

    #[test]
    fn a_source_resolves_to_the_rig_whose_route_targets_it() {
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"bmo","rigs":{"amo":{"ssh":["katopz@100.111.186.76"]},
                "bmo":{"ssh":[{"target":"katopz@192.168.10.2","jump":"katopz@100.111.186.76"}]}}}"#,
        )
        .unwrap();
        assert_eq!(
            source_rig(&rigs, "from 100.111.186.76").as_deref(),
            Some("amo")
        );
        assert_eq!(
            source_rig(&rigs, "from 192.168.10.2").as_deref(),
            Some("bmo")
        );
        assert_eq!(source_rig(&rigs, "from 192.168.10.1"), None);
        assert_eq!(source_rig(&rigs, "local"), None);
    }

    #[test]
    fn a_described_poisoner_carries_source_ancestry_and_the_staged_flag() {
        let text = describe(&fire(12, "x", Some("from 192.168.10.1")));
        assert!(text.starts_with("python3 (pid 12, from 192.168.10.1, via sshd(10) > zsh(11) > python3(12), STAGED SOURCE"), "{text}");
    }

    /// sprint!509 — the fire ledger carries the poisoner's command line so a
    /// ledger replay names the process (the 12-14 rsync kill was attributed
    /// to a box IP because the mails rotated the only args-carrying record).
    #[test]
    fn a_fire_persists_the_poisoner_command_line() {
        let mut ledger = FireLedger::default();
        ledger.record(
            &[fire(
                71608,
                "2026-12-14T15:17:45Z",
                Some("from 100.111.186.76"),
            )],
            "2026-12-14T15:17:45Z",
        );
        let entry = &ledger.0["from 100.111.186.76"];
        assert_eq!(entry.fires.len(), 1);
        assert_eq!(entry.fires[0].pid, 71608);
        assert_eq!(
            entry.fires[0].command.as_deref(),
            Some("python3 /tmp/gguf_scan.py 12")
        );
    }
}
