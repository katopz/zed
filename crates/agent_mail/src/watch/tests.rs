use super::*;
use crate::rig::{Agent, Contender, RepoHead};

fn probe(rig: &str) -> RigProbe {
    RigProbe {
        rig: rig.into(),
        os: "macos".into(),
        at: String::new(),
        cores: 8,
        load1: None,
        mem_total_gb: None,
        mem_free_gb: None,
        disk_free_gb: None,
        power: None,
        cpu_speed_limit: None,
        gpus: Vec::new(),
        agents: Vec::new(),
        contenders: Vec::new(),
        blind: None,
        quiet: true,
        not_quiet_because: Vec::new(),
        outbox: Vec::new(),
        unclaimable_mail: 0,
        live_agent: Some(true),
        repos: Vec::new(),
        watch_last_tick: None,
        owner_mail: 0,
        running: Vec::new(),
        queued: Vec::new(),
        starvation: None,
        tenants: Vec::new(),
        via: None,
        boss: None,
    }
}

fn rigs() -> crate::Rigs {
    serde_json::from_str(
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},"m3":{"ssh":[],"accepts_jobs":false}}}"#,
    )
    .unwrap()
}

fn heavy(command: &str) -> Contender {
    Contender {
        pid: 1,
        name: "cargo".into(),
        cpu_pct: 90.0,
        rss_gb: 1.0,
        arm: "name".into(),
        command: Some(command.into()),
        cwd: None,
        vm_infra: false,
        parent: None,
        source: None,
        ancestry: None,
        lstart_epoch: None,
    }
}

#[test]
fn sync_is_due_only_on_free_unix_job_rigs_past_the_interval() {
    let with_running = |rig: &str, title: &str, lane: &str| {
        let mut busy = probe(rig);
        let mut line = queued_line("r", 1);
        line.title = Some(title.into());
        line.lane = Some(lane.into());
        busy.running.push(line);
        busy
    };
    let mut windows = probe("4090");
    windows.os = "windows".into();
    let rigs: crate::Rigs = serde_json::from_str(
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},
            "m3":{"ssh":[],"accepts_jobs":false},"4090":{"ssh":[]},"gated":{"ssh":[]},
            "bench":{"ssh":[]},"syncing":{"ssh":[]}}}"#,
    )
    .unwrap();
    let results: Vec<(String, Result<RigProbe>, Duration)> = vec![
        ("amo".into(), Ok(probe("amo")), Duration::ZERO),
        ("bmo".into(), Ok(probe("bmo")), Duration::ZERO),
        ("m3".into(), Ok(probe("m3")), Duration::ZERO),
        ("4090".into(), Ok(windows), Duration::ZERO),
        (
            "gated".into(),
            Ok(with_running("gated", "i1278 gate+LAND", "Shared")),
            Duration::ZERO,
        ),
        (
            "bench".into(),
            Ok(with_running("bench", "cell", "Exclusive")),
            Duration::ZERO,
        ),
        (
            "syncing".into(),
            Ok(with_running(
                "syncing",
                crate::sync::SYNC_JOB_TITLE,
                "Shared",
            )),
            Duration::ZERO,
        ),
        (
            "down".into(),
            Err(anyhow::anyhow!("offline")),
            Duration::ZERO,
        ),
    ];
    let now = 100 * 60 * 1000;
    let mut last = BTreeMap::new();
    assert_eq!(
        sync_due_rigs(&results, &rigs, &last, now, false),
        vec!["amo".to_string(), "bmo".to_string()]
    );

    last.insert("amo".to_string(), now - 15 * 60 * 1000);
    last.insert("bmo".to_string(), now - 5 * 60 * 1000);
    assert!(sync_due_rigs(&results, &rigs, &last, now, false).is_empty());
    assert_eq!(
        sync_due_rigs(&results, &rigs, &last, now, true),
        vec!["amo".to_string()],
        "a drift incident shortens the interval, but never below the drift floor"
    );

    let mut runner_rigs = rigs.clone();
    if let Some(bmo) = runner_rigs.rigs.get_mut("bmo") {
        bmo.role = Some("runner".into());
    }
    assert_eq!(
        branch_check_rig(&results, &runner_rigs).as_deref(),
        Some("bmo")
    );
    assert_eq!(branch_check_rig(&results, &rigs).as_deref(), Some("amo"));

    let spec = sync_job_spec(&rigs, "bmo");
    assert_eq!(spec.argv, ["agent-mail", "rig", "sync"]);
    assert_eq!(spec.lane, crate::jobs::Lane::Shared);
    assert!(!spec.movable, "a sync job is about its own rig's clones");
}

#[test]
fn last_paragraph_reads_the_final_assistant_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let lines = [
        r#"{"type":"user","message":{"content":"hi"}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Old answer."}]}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Intro paragraph that is long enough to stand on its own as context for the reader here.\n\n## Summary\nDone: shipped 9df6737acf; next is P1."}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
    ];
    fs::write(&path, lines.join("\n")).unwrap();
    let paragraph = last_paragraph(&path).unwrap();
    assert!(paragraph.ends_with("next is P1."), "{paragraph}");
    // The last paragraph alone is under the minimum, so one more is kept.
    assert!(paragraph.starts_with("Intro paragraph"), "{paragraph}");
}

#[test]
fn paragraphs_are_capped_on_a_char_boundary() {
    let long = "—".repeat(PARAGRAPH_MAX_CHARS + 50);
    let capped = tail_paragraphs(&long);
    assert_eq!(capped.chars().count(), PARAGRAPH_MAX_CHARS + 1);
}

#[test]
fn transcript_path_maps_cwd_like_claude() {
    assert_eq!(
        transcript_path(Path::new("/h/.claude"), "/Users/kat/git/zed", "abc"),
        PathBuf::from("/h/.claude/projects/-Users-kat-git-zed/abc.jsonl")
    );
}

#[test]
fn normalizes_commands_across_homes() {
    assert_eq!(
        normalize_command(
            "/Users/katopz/.rustup/toolchains/x/bin/cargo test -p a /Users/katopz/git/r"
        ),
        normalize_command(
            "C:\\Users\\katop\\.rustup\\toolchains\\x\\bin\\cargo.exe test -p a C:\\Users\\katop\\git\\r"
        )
    );
}

#[test]
fn deliver_boss_groups_incidents_into_one_mail_per_target() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    room.write_live_entry("zed-aaaa", "idle", "thread", crate::census::Provider::Glm);
    let rigs =
        serde_json::from_str::<crate::Rigs>(r#"{"self":"amo","rigs":{"amo":{"ssh":[]}}}"#).unwrap();
    let amo = serde_json::from_str::<RigProbe>(
        r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true}"#,
    )
    .unwrap();
    let results = vec![("amo".to_string(), Ok(amo), Duration::ZERO)];
    let incidents = vec![
        Incident {
            fingerprint: "boss:queue:katgpt-rs".into(),
            detail: "queue detail".into(),
            min_ticks: 6,
            reset_key: None,
        },
        Incident {
            fingerprint: "boss:unread-mail".into(),
            detail: "mail detail".into(),
            min_ticks: 3,
            reset_key: None,
        },
    ];

    let delivered = deliver_boss(&room, &rigs, &results, &incidents);
    assert_eq!(
        delivered,
        vec!["amo".to_string()],
        "one combined mail to one target, not one per incident"
    );
    let mail = room.peek(&["zed-aaaa".to_string()]);
    assert_eq!(mail.len(), 1);
    assert!(mail[0].body.contains("queue detail"));
    assert!(mail[0].body.contains("mail detail"));
    assert_eq!(mail[0].from, "orchestrator@amo");
}

#[test]
fn a_lane_reply_to_a_boss_wake_never_re_fires_the_drain() {
    // The loop the round-3 exclusion once prevented: the drain wake
    // renders with a reply instruction, the woken lane answers its
    // waker, and the answer must not age into the next drain incident.
    // The wake is sent from the excluded orchestrator sink, so the
    // reply lands where `stale_mail` never looks, and a drained boss
    // inbox stays drained.
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    room.write_live_entry("zed-lane", "idle", "thread", crate::census::Provider::Glm);

    // The backlog: a work order addressed to the boss, past grace.
    let order = room
        .compose(
            &Address::parse("boss@amo").unwrap(),
            "zed-tide@m3",
            "sprint!028 landed, review requested".into(),
            None,
        )
        .unwrap();
    room.send(&order).unwrap();
    let exclude: BTreeSet<String> = WatchConfig::default()
        .boss_exclude_inboxes
        .into_iter()
        .collect();
    let live = BTreeSet::from(["zed-lane".to_string()]);
    let scan_at = chrono::Utc::now() + chrono::Duration::hours(2);
    let stale = crate::boss::stale_mail(
        &room,
        scan_at,
        crate::boss::MAIL_GRACE,
        &live,
        &exclude,
        None,
    );
    assert!(
        stale.iter().any(|mail| mail.inbox == "boss"),
        "the work order ages into a drain incident"
    );

    // The drain wake fires and resolves to the live lane's inbox.
    let rigs =
        serde_json::from_str::<crate::Rigs>(r#"{"self":"amo","rigs":{"amo":{"ssh":[]}}}"#).unwrap();
    let amo = serde_json::from_str::<RigProbe>(
        r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true}"#,
    )
    .unwrap();
    let incidents = vec![Incident {
        fingerprint: "boss:unread-mail".into(),
        detail: "boss holds pending mail".into(),
        min_ticks: 3,
        reset_key: None,
    }];
    assert_eq!(
        deliver_boss(
            &room,
            &rigs,
            &[("amo".to_string(), Ok(amo), Duration::ZERO)],
            &incidents
        ),
        vec!["amo".to_string()]
    );
    let wake = room.peek(&["zed-lane".to_string()]);
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0].from, "orchestrator@amo");

    // The drain consumes the backlog (what `recv --as boss` does), and
    // the lane answers its waker.
    room.claim(&["boss".to_string()]).unwrap();
    let reply = room
        .compose(
            &Address::parse("orchestrator@amo").unwrap(),
            "zed-lane",
            "run 18: drained, nothing actionable".into(),
            Some(wake[0].id.clone()),
        )
        .unwrap();
    room.send(&reply).unwrap();

    // Converged: the consumed boss inbox and the sink-bound reply must
    // not produce another unread-mail incident.
    let stale = crate::boss::stale_mail(
        &room,
        scan_at,
        crate::boss::MAIL_GRACE,
        &live,
        &exclude,
        None,
    );
    assert!(
        stale.iter().all(|mail| mail.inbox != "boss"),
        "consumed mail must not re-fire the drain"
    );
    assert!(
        stale.iter().all(|mail| mail.inbox != "orchestrator"),
        "a reply to a boss wake dies in the excluded sink, never re-firing the drain"
    );
}

#[test]
fn a_claim_changing_the_work_set_does_not_skip_the_cooldown() {
    // The woken agent's own first `**Claimed:**` lease changes the
    // queue's reset_key within seconds of the wake: the cooldown must
    // still hold, or the boss re-wakes every tick (double-drive).
    let now = 1_000_000;
    let hour = 60 * 60 * 1000;
    let mut entry = IncidentState::default();
    let queue = |count: usize| Incident {
        fingerprint: "boss:queue:katgpt-rs".into(),
        detail: format!("{count} actionable item(s)"),
        min_ticks: 6,
        reset_key: Some(format!("{count}:a.md")),
    };

    // Six ticks cross min_ticks, then the wake fires and arms cooldown.
    for _ in 0..5 {
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wait
        );
    }
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Wake
    );

    // The agent claims item a.md right after: set shrinks to 1 —
    // within the cooldown, so no re-wake despite the changed key.
    entry.reset_key = Some("1:a.md".into());
    entry.rounds = 0;
    assert_eq!(
        gate_round(&mut entry, &queue(1), now + 60_000, hour),
        RoundGate::Wait,
        "a claim inside the cooldown must not re-wake"
    );

    // Shrunk further mid-cooldown: still held.
    entry.reset_key = Some("1:b.md".into());
    assert_eq!(
        gate_round(&mut entry, &queue(1), now + 120_000, hour),
        RoundGate::Wait
    );

    // The queue GROWS by a new issue after 20+ min: early re-fire.
    entry.reset_key = Some("1:a.md".into());
    assert_eq!(
        gate_round(&mut entry, &queue(2), now + 21 * 60_000, hour),
        RoundGate::Wake,
        "a regrown queue re-fires after the regrow window"
    );

    // Boss re-fires are bounded (issue 064): an unchanged work set wakes
    // at most BOSS_REWAKE_CAP times (each after a growing cooldown), then
    // escalates one report to the owner, then stays quiet until the set
    // changes.
    let mut entry = IncidentState::default();
    entry.ticks = 6;
    entry.last_woke_ms = now - BOSS_COOLDOWN_MS;
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Wake,
        "first re-wake after the base cooldown"
    );
    entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 2;
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Wake,
        "second re-wake after the 2× cooldown"
    );
    entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 3;
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Wake,
        "third re-wake after the 3× cooldown"
    );
    entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 4;
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Escalate,
        "past the cap the owner gets a report, not another agent wake"
    );
    entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 5;
    assert_eq!(
        gate_round(&mut entry, &queue(2), now, hour),
        RoundGate::Wait,
        "after the cap report the incident stays quiet"
    );
    // A changed work set restarts the cycle.
    assert_eq!(
        gate_round(&mut entry, &queue(3), now, hour),
        RoundGate::Wake,
        "the work set changing resets the cap"
    );

    // Ordinary incidents still escalate after their rounds: three wakes,
    // then the fourth round escalates, then silence.
    let ordinary = Incident {
        fingerprint: "stalled:amo:zed-x".into(),
        detail: "stalled".into(),
        min_ticks: 1,
        reset_key: None,
    };
    let mut entry = IncidentState::default();
    for _ in 0..ESCALATE_AFTER_ROUNDS {
        assert_eq!(gate_round(&mut entry, &ordinary, now, 0), RoundGate::Wake);
    }
    assert_eq!(
        gate_round(&mut entry, &ordinary, now, 0),
        RoundGate::Escalate
    );
    entry.last_woke_ms = now - 10 * hour;
    assert_eq!(gate_round(&mut entry, &ordinary, now, 0), RoundGate::Wait);
}

#[test]
fn detects_duplicates_drift_stalls_and_no_job_rigs() {
    let mut amo = probe("amo");
    amo.contenders
        .push(heavy("/Users/katopz/bin/cargo test -p seal-view"));
    amo.repos.push(RepoHead {
        name: "katgpt-rs".into(),
        branch: "develop".into(),
        head: "aaaa".into(),
    });
    amo.agents.push(Agent {
        name: "katgpt-rs-30".into(),
        title: None,
        status: "idle".into(),
        cwd: "/Users/katopz/git/katgpt-rs".into(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Done; nothing left.".into()),
        last_commit_age_secs: Some(9 * 60 * 60),
        wake_scheduled: false,
        auto_prompt: false,
    });
    amo.agents.push(Agent {
        name: "chained".into(),
        title: None,
        status: "idle".into(),
        cwd: String::new(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Done; nothing left.".into()),
        last_commit_age_secs: None,
        wake_scheduled: false,
        auto_prompt: true,
    });
    amo.agents.push(Agent {
        name: "asks".into(),
        title: None,
        status: "idle".into(),
        cwd: String::new(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Should I proceed?".into()),
        last_commit_age_secs: None,
        wake_scheduled: false,
        auto_prompt: false,
    });
    let mut bmo = probe("bmo");
    bmo.contenders
        .push(heavy("/Users/katopz/bin/cargo test -p seal-view"));
    bmo.repos.push(RepoHead {
        name: "katgpt-rs".into(),
        branch: "develop".into(),
        head: "bbbb".into(),
    });
    let mut m3 = probe("m3");
    m3.contenders.push(heavy("/tmp/flashmemory_decode_gate"));
    let results = vec![
        ("amo".to_string(), Ok(amo), Duration::ZERO),
        ("bmo".to_string(), Ok(bmo), Duration::ZERO),
        ("m3".to_string(), Ok(m3), Duration::ZERO),
    ];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    let fingerprints: Vec<&str> = incidents
        .iter()
        .map(|incident| incident.fingerprint.as_str())
        .collect();
    assert!(
        fingerprints.contains(&"duplicate:cargo test -p seal-view"),
        "{fingerprints:?}"
    );
    assert!(fingerprints.contains(&"drift"));
    assert!(fingerprints.contains(&"stalled:amo:katgpt-rs-30"));
    assert!(
        !fingerprints.iter().any(|f| f.contains("asks")),
        "agents asking the owner are left alone"
    );
    assert!(fingerprints.contains(&"no-jobs-rig-busy:m3"));
    let drift = incidents
        .iter()
        .find(|incident| incident.fingerprint.starts_with("drift"))
        .unwrap();
    assert_eq!(drift.min_ticks, DRIFT_TICKS);
}

#[test]
fn a_fresh_commit_refuses_the_stalled_nudge_sprint471() {
    // sprint!471 (the Tsuki 2026-12-11 false nudge): the lane landed its
    // recording commit minutes before the nudge fired on a stale snapshot.
    // A commit younger than the idle window reads ACTIVE — the stalled rule
    // refuses; an old commit (or no git repo at all) nudges as before.
    let mut amo = probe("amo");
    amo.agents.push(Agent {
        name: "just-landed".into(),
        title: None,
        status: "idle".into(),
        cwd: "/Users/katopz/git/katgpt-rs".into(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Done; nothing left.".into()),
        last_commit_age_secs: Some(3 * 60),
        wake_scheduled: false,
        auto_prompt: false,
    });
    amo.agents.push(Agent {
        name: "landed-while-ago".into(),
        title: None,
        status: "idle".into(),
        cwd: "/Users/katopz/git/katgpt-rs".into(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Done; nothing left.".into()),
        last_commit_age_secs: Some(2 * 60 * 60),
        wake_scheduled: false,
        auto_prompt: false,
    });
    amo.agents.push(Agent {
        name: "no-repo".into(),
        title: None,
        status: "idle".into(),
        cwd: String::new(),
        idle_minutes: Some(25.0),
        last_paragraph: Some("Done; nothing left.".into()),
        last_commit_age_secs: None,
        wake_scheduled: false,
        auto_prompt: false,
    });
    let results = vec![("amo".to_string(), Ok(amo), Duration::ZERO)];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    let fingerprints: Vec<&str> = incidents
        .iter()
        .map(|incident| incident.fingerprint.as_str())
        .collect();
    assert!(
        !fingerprints.contains(&"stalled:amo:just-landed"),
        "a seconds-old commit is active work: {fingerprints:?}"
    );
    assert!(
        fingerprints.contains(&"stalled:amo:landed-while-ago"),
        "an hours-old commit still nudges: {fingerprints:?}"
    );
    assert!(
        fingerprints.contains(&"stalled:amo:no-repo"),
        "no git repo keeps the incumbent shape: {fingerprints:?}"
    );
}

#[test]
fn no_jobs_rig_ignores_editor_hot_contenders() {
    // The owner's interactive editor on a no-jobs rig is never queue-worthy
    // work, however hot it runs.
    let mut editor = heavy("/Applications/Zed Dev.app/Contents/MacOS/zed");
    editor.name = "zed".into();
    editor.arm = "editor-hot".into();
    let mut m3 = probe("m3");
    m3.contenders.push(editor);
    let results = vec![("m3".to_string(), Ok(m3), Duration::ZERO)];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    assert!(
        !incidents
            .iter()
            .any(|incident| incident.fingerprint == "no-jobs-rig-busy:m3"),
        "{incidents:?}"
    );
}

#[test]
fn no_jobs_rig_still_flags_queue_worthy_work_beside_editor_hot() {
    let mut editor = heavy("/Applications/Zed Dev.app/Contents/MacOS/zed");
    editor.name = "zed".into();
    editor.arm = "editor-hot".into();
    let mut m3 = probe("m3");
    m3.contenders.push(editor);
    m3.contenders.push(heavy("/tmp/flashmemory_decode_gate"));
    let results = vec![("m3".to_string(), Ok(m3), Duration::ZERO)];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    let busy = incidents
        .iter()
        .find(|incident| incident.fingerprint == "no-jobs-rig-busy:m3")
        .unwrap();
    assert!(busy.detail.contains("flashmemory_decode_gate"), "{busy:?}");
    assert!(!busy.detail.contains("Zed Dev"), "{busy:?}");
}

#[test]
fn editor_hot_is_not_duplicated_work() {
    // The owner running their editor on two rigs is normal, not duplicated
    // fleet work.
    let mut editor = heavy("/Applications/Zed Dev.app/Contents/MacOS/zed");
    editor.name = "zed".into();
    editor.arm = "editor-hot".into();
    let mut m3 = probe("m3");
    m3.contenders.push(editor.clone());
    let mut bmo = probe("bmo");
    bmo.contenders.push(editor);
    let results = vec![
        ("m3".to_string(), Ok(m3), Duration::ZERO),
        ("bmo".to_string(), Ok(bmo), Duration::ZERO),
    ];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    assert!(
        !incidents
            .iter()
            .any(|incident| incident.fingerprint.starts_with("duplicate:")),
        "{incidents:?}"
    );
}

#[test]
fn owner_waiting_wording_is_not_a_stall() {
    assert!(waits_on_owner("Should I proceed?"));
    assert!(waits_on_owner(
        "- `.plans/046`: done, one deferred item waiting on you."
    ));
    assert!(waits_on_owner("Plan 037: GUI test awaiting you."));
    assert!(!waits_on_owner("Done: shipped c911487602; next is P1."));
    assert!(waits_on_owner("<stop>"));
    assert!(waits_on_owner(
        "Ack, already stood down (4th identical idle ping). Holds no work, won't claim 730."
    ));
    assert!(waits_on_owner("Standing down until the owner queues more."));
    assert!(waits_on_owner(
        "Marked this inbox idle-by-design so the 20-min idle nudge stops re-firing."
    ));
    assert!(waits_on_owner("Watchdog asked me to STAND DOWN; done."));
    assert!(!waits_on_owner(
        "Stood up a new bench; sweeping the queue now."
    ));
}

#[test]
fn offline_m3_is_normal_but_offline_runner_is_not() {
    let results = vec![
        (
            "m3".to_string(),
            Err(anyhow::anyhow!("offline")),
            Duration::ZERO,
        ),
        (
            "bmo".to_string(),
            Err(anyhow::anyhow!("offline")),
            Duration::ZERO,
        ),
    ];
    let incidents = detect(&results, &rigs(), &[], 600_000);
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].fingerprint, "offline:bmo");
}

#[test]
fn handoff_carries_the_previous_threads_last_paragraph() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("m3").unwrap();
    let transcript = dir.path().join("old.jsonl");
    fs::write(
        &transcript,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Summary: P0 shipped in 9df6737acf, next P1 queue; plan 047 in flight."}]}}"#,
    )
    .unwrap();
    room.save_last_paragraph("old-session", "/w/zed", &transcript);
    let previous = room.previous_paragraph("new-session", "/w/zed").unwrap();
    assert_eq!(previous.session, "old-session");
    assert!(previous.paragraph.contains("9df6737acf"));
    assert!(room.previous_paragraph("new-session", "/w/other").is_none());
    assert!(room.previous_paragraph("old-session", "/w/zed").is_none());
}

#[test]
fn only_a_new_thread_sends_a_handoff_event() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("rigs.json"),
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]}}}"#,
    )
    .unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let transcript = dir.path().join("neighbour.jsonl");
    fs::write(
        &transcript,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Suggested next actions: the holder lands 551, then I check all three commits on develop."}]}}"#,
    )
    .unwrap();
    room.save_last_paragraph("neighbour", "/w/zed", &transcript);
    let events = || {
        fs::read_dir(dir.path().join("inbox").join(WATCH_INBOX).join("new"))
            .map_or(0, |entries| entries.count())
    };

    for source in ["compact", "resume"] {
        room.send_handoff_event("mine", "/w/zed", Some(source.into()));
        assert_eq!(events(), 0, "{source} continues the same thread");
    }
    room.send_handoff_event("mine", "/w/zed", Some("startup".into()));
    assert_eq!(events(), 1);
    room.send_handoff_event("mine", "/w/zed", None);
    assert_eq!(events(), 2);
}

#[test]
fn backlog_uses_the_newest_lease_even_when_renewals_are_reordered() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-17T04:30:00Z")
        .unwrap()
        .to_utc();
    let candidate =
        |claims: &str| open_item(&format!("**Status:** OPEN\n{claims}\n- [ ] work"), now);
    let base = "**Claimed:** old, 1797200000, expires 2026-12-15T04:30:00Z";
    let renewal = "**Claim renewal 2 (handoff, 03:30Z):** new, 1797400000, expires 2026-12-18T04:30:00Z — note";
    let shortened = "**Claim renewal:** new, 1797450000, expires 2026-12-17T03:30Z";
    assert_eq!(candidate(&format!("{renewal}\n{base}")), None);
    assert_eq!(candidate(&format!("{base}\n{renewal}")), None);
    assert_eq!(
        candidate(&format!("{shortened}\n{renewal}\n{base}")).as_deref(),
        Some("work"),
        "the newest epoch wins even if its expiry is earlier, including the grace boundary"
    );
    for at in ["2026-12-17T03:31Z", "2026-12-17T05:31+02:00"] {
        assert_eq!(
            candidate(&format!("**Claimed:** worker, 1797400000, expires {at}")),
            None
        );
    }
    assert_eq!(
        candidate(&format!("Example {renewal}")).as_deref(),
        Some("work")
    );
}

#[test]
fn backlog_skips_done_and_claimed_items() {
    let now = chrono::Utc::now();
    let future = (now + chrono::Duration::hours(5)).to_rfc3339();
    let past = (now - chrono::Duration::hours(5)).to_rfc3339();
    assert_eq!(
        open_item(
            "# P\nStatus: IN PROGRESS\n- [x] a\n- [-] b\n- [ ] c next\n",
            now
        )
        .as_deref(),
        Some("c next")
    );
    assert_eq!(
        open_item("# P\nStatus: DONE — 9df\n- [ ] stale\n", now),
        None
    );
    assert_eq!(
        open_item(
            &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {future}\n- [ ] x\n"),
            now
        ),
        None,
        "a live lease hides the item"
    );
    assert_eq!(
        open_item(
            &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {past}\n- [ ] x\n"),
            now
        )
        .as_deref(),
        Some("x"),
        "an expired lease does not"
    );
    // Issue 123: a parked/intel/deferred record is not boss work; a prose
    // "deferred" after OPEN stays actionable.
    for parked in [
        "Status: PARKED (T0 refused) — x",
        "**Status:** INTEL — reference-design evidence",
        "Status: DEFERRED on plan 494",
        "**Status:** DONE — 9df",
        "**Status:** LANDED — the first full green",
        // Issue 128: hard external waits — a 4090 window, an owner GO, a
        // wired consumer. TRIGGER-GATED tokenizes as TRIGGER + GATED.
        "Status: BLOCKED — needs a 4090 window",
        "**Status:** TRIGGER-GATED — DORMANT until a consumer is wired",
        "Status: Owner-gated DEFERRED",
    ] {
        assert_eq!(
            open_item(&format!("# P\n{parked}\n- [ ] later\n"), now),
            None,
            "{parked}"
        );
    }
    assert_eq!(
        open_item("# P\n**Status:** OPEN — T1 CLOSED\n- [ ] t2\n", now).as_deref(),
        Some("t2"),
        "an OPEN lead beats a later finished word"
    );
    assert_eq!(
        open_item(
            "# P\nStatus: OPEN — T3 waits on the dark 4090\n- [ ] t4\n",
            now
        )
        .as_deref(),
        Some("t4"),
        "an OPEN lead beats a later blocked word (i128)"
    );
    assert_eq!(
        open_item(
            "# P\nStatus: OPEN — deferred design lane\n- [ ] todo\n",
            now
        )
        .as_deref(),
        Some("todo")
    );
    // Issue 064: LANDED finishes only as the first status token; a prose
    // mention in an open status never does.
    assert_eq!(
        open_item("# P\nStatus: LANDED — 9df\n- [ ] stale\n", now),
        None,
        "LANDED as the status token finishes the file"
    );
    assert_eq!(
        open_item("# P\nStatus: **LANDED** — this commit\n- [ ] stale\n", now),
        None,
        "markdown markers around the token do not hide it"
    );
    // Issue 136: the fleet's plan header stack — title, blank, Date/Research/
    // Source lines, then Status on line 7 — sits past the old take(4) window,
    // so a BLOCKED lead read as "no status" and the file counted as claimable.
    assert_eq!(
        open_item(
            "# Plan N — Title\n\n**Date:** 2026-09-29\n**Research:** R\n**Source paper:** S\n**Target:** T\n**Status:** BLOCKED — needs GPU training\n- [ ] t1\n",
            now
        ),
        None,
        "status on line 7 of the header stack is still the status line"
    );
    assert_eq!(
        open_item(
            "# Plan M\n\n**Date:** D\n**Research:** R\n**Source:** S\n**Status:** Active — Phase 1 LANDED\n- [ ] t1\n",
            now
        )
        .as_deref(),
        Some("t1"),
        "an Active-led plan in the same window stays claimable"
    );
    assert_eq!(
        open_item("# P\nStatus: OPEN — R1 landed: x\n- [ ] todo\n", now).as_deref(),
        Some("todo"),
        "prose `landed` in an open status does not finish it"
    );
    // Issue 064: an open status with NO `- [ ]` checkbox anywhere is not
    // finished — the status line itself surfaces as the item.
    assert_eq!(
        open_item(
            "# P\nStatus: OPEN — design direction, no work queued\n",
            now
        )
        .as_deref(),
        Some("Status: OPEN — design direction, no work queued"),
        "a checkbox-less OPEN file is surfaced, never finished"
    );
    assert_eq!(
        open_item(
            "# P\nStatus: OPEN\nsome prose\n- [x] only closed boxes\n",
            now
        )
        .as_deref(),
        Some("Status: OPEN"),
        "closed boxes do not finish an OPEN file"
    );
    assert_eq!(
        open_item("# P\n\nsome prose without any status\n- [x] a\n", now),
        None,
        "no status line at all stays unlisted"
    );
    // Issue 123 reverses the old "PARKED is surfaced, the boss triages it"
    // contract: the triage cost a GLM turn per item per tick to re-read
    // "DEFER stands". A parked status hides the file, checkbox or not.
    assert_eq!(
        open_item("# P\nStatus: PARKED — owner-gated\n- [ ] x\n", now),
        None,
        "a parked status hides its checkboxes too"
    );

    // The claim grace: a lease expired inside the last hour still hides
    // the item (renewal-push / push-first race window).
    let just_expired = (now - chrono::Duration::minutes(30)).to_rfc3339();
    assert_eq!(
        open_item(
            &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {just_expired}\n- [ ] x\n"),
            now
        ),
        None,
        "a just-expired lease is inside the claim grace"
    );
    // Issue 137: closure history no longer voids a CURRENT claim — the
    // one-claim-line law replaces the claim line at renewal while closure
    // rows accumulate above it.
    assert_eq!(
        open_item(
            &format!(
                "# P\nStatus: open\n**Lease closed:** old, 1, was expires 2020-01-01T00:00:00+00:00\n**Claimed:** s, 2, expires {future}\n- [ ] x\n"
            ),
            now
        ),
        None,
        "closure rows + a current live lease hide the item"
    );
    assert_eq!(
        open_item(
            &format!(
                "# P\nStatus: open\n**Lease closed:** old, 1, was expires 2020-01-01T00:00:00+00:00\n**Claimed:** s, 2, expires {past}\n- [ ] x\n"
            ),
            now
        )
        .as_deref(),
        Some("x"),
        "closure rows + an expired claim line still read claimable-but-stopped"
    );

    let dir = tempfile::tempdir().unwrap();
    let plans = dir.path().join("riir-ai/.plans");
    fs::create_dir_all(&plans).unwrap();
    fs::write(
        plans.join("001_a.md"),
        "# A\nStatus: open\n- [ ] do the thing\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("other/.plans")).unwrap();
    fs::write(
        dir.path().join("other/.plans/001.md"),
        "Status: open\n- [ ] untracked repo\n",
    )
    .unwrap();
    let items = backlog(&[dir.path().to_path_buf()], now);
    assert_eq!(
        items,
        vec!["riir-ai/.plans/001_a.md: do the thing".to_string()]
    );
}

#[test]
fn tick_is_free_until_the_interval_elapses() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    room.set_watch_interval(10).unwrap();
    let state = WatchState {
        last_tick_ms: chrono::Utc::now().timestamp_millis(),
        ..WatchState::default()
    };
    fs::create_dir_all(dir.path().join("watch")).unwrap();
    fs::write(
        dir.path().join("watch/state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let report = tick(&room, false).unwrap();
    assert!(
        !report.ran,
        "no event and interval not elapsed: no probe, no tokens"
    );
}

#[test]
fn a_stood_down_tick_still_delivers_parked_mail() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut rigs = room.rigs().unwrap();
    rigs.rigs.insert(
        "m3".into(),
        crate::Rig {
            ssh: vec![crate::SshRoute::Direct("nobody@127.0.0.1".into())],
            bin: Some("/nonexistent/agent-mail".into()),
            ..crate::Rig::default()
        },
    );
    fs::write(
        dir.path().join("rigs.json"),
        serde_json::to_string(&rigs).unwrap(),
    )
    .unwrap();
    // The lane is off here and the only other rig is unreachable: no leader.
    fs::write(dir.path().join("watch.json"), r#"{"boss":false}"#).unwrap();
    let to = Address::parse("zed-bb@m3").unwrap();
    let envelope = room.compose(&to, "jobs", "done".into(), None).unwrap();
    assert!(room.send(&envelope).unwrap().queued.is_some());
    let parked_dir = dir.path().join("outbox/m3");
    let parked = crate::outbox_files(&parked_dir).remove(0).2;
    fs::rename(
        &parked,
        parked_dir.join(format!("1_0_{}.json", envelope.id)),
    )
    .unwrap();

    let report = tick(&room, true).unwrap();

    assert!(report.ran);
    assert_eq!(report.leader, None);
    let (_, attempts, _) = crate::outbox_files(&parked_dir).remove(0);
    assert_eq!(attempts, 1, "the tick tried to deliver it");
    let state: WatchState =
        serde_json::from_slice(&fs::read(dir.path().join("watch/state.json")).unwrap()).unwrap();
    assert_eq!(state.ticks, 1, "the heartbeat is still recorded");
}

#[test]
fn mail_no_agent_can_claim_is_an_incident_answered_from_another_rig() {
    let agentless = |results: &[(String, Result<RigProbe>, Duration)]| {
        detect(results, &rigs(), &[], 600_000)
            .into_iter()
            .filter(|incident| incident.fingerprint.starts_with("agentless:"))
            .collect::<Vec<_>>()
    };
    let online = |probe: RigProbe| (probe.rig.clone(), Ok(probe), Duration::ZERO);
    let staffed = || RigProbe {
        agents: vec![Agent {
            name: "katgpt-rs-1".into(),
            title: None,
            status: "busy".into(),
            cwd: String::new(),
            idle_minutes: None,
            last_paragraph: None,
            last_commit_age_secs: None,
            wake_scheduled: false,
            auto_prompt: false,
        }],
        ..probe("amo")
    };

    assert!(
        agentless(&[online(staffed()), online(probe("bmo"))]).is_empty(),
        "a rig with no agents and nothing waiting is a normal runner"
    );

    let owing = |rig: &str| RigProbe {
        unclaimable_mail: 45,
        ..probe(rig)
    };
    let incidents = agentless(&[online(staffed()), online(owing("bmo")), online(owing("m3"))]);
    assert_eq!(incidents.len(), 1, "m3 takes no jobs");
    let incident = &incidents[0];
    assert_eq!(incident.fingerprint, "agentless:bmo");
    assert_eq!(incident.min_ticks, 3);
    assert!(incident.detail.contains("ask one agent on amo to"));

    let mut entry = IncidentState::default();
    let gates: Vec<RoundGate> = (0..3)
        .map(|_| gate_round(&mut entry, incident, 1_000_000_000, 0))
        .collect();
    assert_eq!(gates, [RoundGate::Wait, RoundGate::Wait, RoundGate::Wake]);
}

#[test]
fn the_probe_counts_dispatches_only_while_no_agent_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let inbox = dir.path().join("inbox/_any/new");
    fs::create_dir_all(&inbox).unwrap();
    let to = Address::parse("zed-bb@bmo").unwrap();
    let envelope = room.compose(&to, "jobs", "work".into(), None).unwrap();
    fs::write(
        inbox.join(format!("{}.json", envelope.id)),
        serde_json::to_vec(&envelope).unwrap(),
    )
    .unwrap();
    assert_eq!(crate::rig::unclaimable_mail(&room, &[]), 1);
    let agent = Agent {
        name: "katgpt-rs-1".into(),
        title: None,
        status: "idle".into(),
        cwd: String::new(),
        idle_minutes: None,
        last_paragraph: None,
        last_commit_age_secs: None,
        wake_scheduled: false,
        auto_prompt: false,
    };
    assert_eq!(crate::rig::unclaimable_mail(&room, &[agent]), 0);
}

// ── Issue 091: the boss section's data ───────────────────────────

const MINUTE_MS: i64 = 60_000;

fn action(kind: ActionKind, target: &str) -> BossAction {
    BossAction {
        at_ms: 0,
        kind,
        target: target.into(),
        incidents: Vec::new(),
    }
}

fn entry(ticks: u32, rounds: u32, last_woke_ms: i64) -> IncidentState {
    IncidentState {
        ticks,
        rounds,
        last_woke_ms,
        min_ticks: 1,
        ..IncidentState::default()
    }
}

#[test]
fn a_state_file_from_before_the_boss_section_still_decodes() {
    // Byte-for-byte the shape `rig watch` wrote before issue 091: no tick
    // counter, no action feed, no snapshot, no per-incident min_ticks.
    let old = r#"{
  "last_tick_ms": 1796118783130,
  "incidents": {
"boss:queue:riir-ai": {
  "first_seen_ms": 1796118783130,
  "ticks": 371,
  "rounds": 4,
  "last_woke_ms": 1796141712652,
  "detail": "riir-ai holds 12 actionable item(s)",
  "reset_key": "12:614_dflash2_spec_lane_m5_ultra.md,1263_league_retarget_bonsai25_repin_rebout.md"
},
"drift": {
  "first_seen_ms": 1793685479712,
  "ticks": 4871,
  "rounds": 4,
  "last_woke_ms": 1793694031875,
  "detail": "12 repo checkout(s) differ across rigs"
}
  },
  "last_sync_ms": {"amo": 1796278649128},
  "last_branch_check_ms": 1796217668724
}"#;
    let state: WatchState = serde_json::from_str(old).unwrap();
    assert_eq!(state.ticks, 0, "no counter was kept: starts at zero");
    assert!(state.actions.is_empty());
    assert!(state.snapshot.is_none());
    assert_eq!(state.leader, None, "pre-election state elects nobody");
    assert_eq!(state.incidents["boss:queue:riir-ai"].min_ticks, 0);
    assert_eq!(state.incidents["drift"].min_ticks, 0);
    assert_eq!(state.incidents["boss:queue:riir-ai"].rounds, 4);

    // A pre-091 file still reads as a live watchdog: its heartbeat is the
    // tick timestamp, never the counter it never had.
    let now = chrono::DateTime::from_timestamp_millis(1796118783130 + 5 * MINUTE_MS).unwrap();
    let status = boss_status(&WatchConfig::default(), Some(&state), now);
    assert_eq!(status.heartbeat, Heartbeat::Alive { age_min: 5 });
    assert_eq!(status.ticks, 0);
    assert!(status.actions.is_empty());
    assert!(status.snapshot.is_none());
    assert_eq!(status.incidents.len(), 2);
    assert_eq!(status.incidents[0].fingerprint, "boss:queue:riir-ai");
    assert_eq!(status.incidents[0].open_work_items, Some(12));
    assert_eq!(
        status.incidents[1].open_work_items, None,
        "drift has no work set"
    );
}

#[test]
fn heartbeat_is_stale_past_three_intervals_and_never_ran_without_a_tick() {
    let config = WatchConfig::default();
    let at = |age_min: i64| {
        let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        let state = WatchState {
            last_tick_ms: now.timestamp_millis() - age_min * MINUTE_MS,
            ticks: 7,
            ..WatchState::default()
        };
        boss_status(&config, Some(&state), now).heartbeat
    };
    assert_eq!(at(0), Heartbeat::Alive { age_min: 0 });
    assert_eq!(at(30), Heartbeat::Alive { age_min: 30 });
    assert_eq!(
        at(31),
        Heartbeat::Stale { age_min: 31 },
        "the same edge `rig status` calls STALE"
    );
    assert_eq!(at(26 * 60), Heartbeat::Stale { age_min: 1560 });

    let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
    assert_eq!(
        boss_status(&config, None, now).heartbeat,
        Heartbeat::NeverRan,
        "no readable state file"
    );
    assert_eq!(
        boss_status(&config, Some(&WatchState::default()), now).heartbeat,
        Heartbeat::NeverRan,
        "a state file that never recorded a tick"
    );

    // The threshold follows the configured interval.
    let hourly = WatchConfig {
        interval_minutes: 60,
        ..WatchConfig::default()
    };
    let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
    let state = WatchState {
        last_tick_ms: now.timestamp_millis() - 150 * MINUTE_MS,
        ..WatchState::default()
    };
    assert_eq!(
        boss_status(&hourly, Some(&state), now).heartbeat,
        Heartbeat::Alive { age_min: 150 }
    );
}

#[test]
fn boss_status_reports_the_lane_switch_and_its_queue() {
    let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
    let queue = IncidentState {
        first_seen_ms: now.timestamp_millis() - 20 * MINUTE_MS,
        ticks: 2,
        min_ticks: 6,
        reset_key: Some("3:a.md,b.md,c.md".into()),
        detail: "riir-ai holds 3 actionable item(s)".into(),
        ..IncidentState::default()
    };
    let mut state = WatchState {
        last_tick_ms: now.timestamp_millis() - 4 * MINUTE_MS,
        ticks: 512,
        leader: Some("amo".into()),
        snapshot: Some(WorkSnapshot {
            open_work: BTreeMap::from([
                ("riir-ai".to_string(), 3),
                ("riir-train".to_string(), 177),
            ]),
            stale_mail_inboxes: 2,
            stale_mail_messages: 9,
            thread_ends: 1,
            continuation_census: None,
            continuation_lanes: None,
        }),
        ..WatchState::default()
    };
    state
        .incidents
        .insert("drift".into(), entry(4871, 4, now.timestamp_millis()));
    state.incidents.insert("boss:queue:riir-ai".into(), queue);
    state.record_actions(vec![
        action(ActionKind::Sync, "bmo"),
        action(ActionKind::Wake, "4090"),
    ]);

    let status = boss_status(&WatchConfig::default(), Some(&state), now);
    assert!(
        status.enabled,
        "on by default: the owner's watch.json has no boss key"
    );
    assert_eq!(status.ticks, 512);
    assert_eq!(status.leader.as_deref(), Some("amo"), "the last election");
    assert_eq!(
        status.snapshot.as_ref().map(WorkSnapshot::open_work_total),
        Some(180)
    );
    let kinds: Vec<ActionKind> = status.actions.iter().map(|action| action.kind).collect();
    assert_eq!(
        kinds,
        vec![ActionKind::Wake, ActionKind::Sync],
        "newest first"
    );

    // Boss-lane incidents lead, each group oldest first (the state map
    // orders by fingerprint, which puts `drift` under `boss:`).
    let fingerprints: Vec<&str> = status
        .incidents
        .iter()
        .map(|incident| incident.fingerprint.as_str())
        .collect();
    assert_eq!(fingerprints, vec!["boss:queue:riir-ai", "drift"]);
    let tracked = &status.incidents[0];
    assert_eq!(tracked.ticks, 2);
    assert_eq!(tracked.rounds, 0);
    assert_eq!(tracked.open_work_items, Some(3));
    assert_eq!(
        tracked.next,
        NextAction::Wait {
            reason: WaitReason::BuildingEvidence {
                ticks: 2,
                needed: 6
            }
        }
    );

    let off = boss_status(
        &WatchConfig {
            boss: false,
            ..WatchConfig::default()
        },
        Some(&state),
        now,
    );
    assert!(!off.enabled);

    let beat = BossBeat::from_status(&status);
    assert_eq!(beat.ticks, 512);
    assert_eq!(
        beat.snapshot.as_ref().map(WorkSnapshot::open_work_total),
        Some(180)
    );
    let json = serde_json::to_value(&beat).unwrap();
    assert_eq!(json["heartbeat"]["alive"]["age_min"], 4);
    assert_eq!(json["snapshot"]["stale_mail_inboxes"], 2);
    assert_eq!(json["leader"], "amo", "the beat carries who it elected");

    // A rig that has not elected yet (pre-election state) omits the field
    // entirely, so an old binary reading a new beat and the reverse agree.
    let mut unelected = state;
    unelected.leader = None;
    let beat = BossBeat::from_status(&boss_status(&WatchConfig::default(), Some(&unelected), now));
    let json = serde_json::to_value(&beat).unwrap();
    assert!(json.get("leader").is_none(), "{}", json.to_string());
}

#[test]
fn next_action_previews_every_gate_state() {
    let now = 1_800_000_000_000_i64;
    let cooldown = 30 * MINUTE_MS;
    let boss = "boss:queue:riir-ai";
    let ordinary = "stalled:bmo:zed-x";

    // Evidence: boss queue incidents need six ticks, and five have run —
    // the next tick is the sixth, so it wakes; after four it is still
    // building evidence.
    let queue_entry = |ticks: u32| IncidentState {
        ticks,
        min_ticks: 6,
        ..IncidentState::default()
    };
    assert_eq!(
        preview_round(boss, &queue_entry(5), now, cooldown),
        NextAction::Wake { in_min: 0 },
        "the preview counts the tick it describes"
    );
    assert_eq!(
        preview_round(boss, &queue_entry(4), now, cooldown),
        NextAction::Wait {
            reason: WaitReason::BuildingEvidence {
                ticks: 4,
                needed: 6
            }
        }
    );

    // Due, never woken: the next tick wakes.
    let due = entry(6, 0, 0);
    assert_eq!(
        preview_round(boss, &due, now, cooldown),
        NextAction::Wake { in_min: 0 }
    );

    // Woken 25 min ago: the boss's first cooldown is an hour, so 35 min
    // remain — rounded up, never shown as due a moment too early.
    let cooling = entry(9, 1, now - 25 * MINUTE_MS);
    assert_eq!(
        preview_round(boss, &cooling, now, cooldown),
        NextAction::Wake { in_min: 35 }
    );
    // An ordinary incident's cooldown is the configured 30 min.
    let ordinary_cooling = entry(9, 1, now - 29 * MINUTE_MS - 59_000);
    assert_eq!(
        preview_round(ordinary, &ordinary_cooling, now, cooldown),
        NextAction::Wake { in_min: 1 }
    );

    // The boss cooldown grows with the round: round 3 waits 3 hours.
    let third = entry(20, 3, now - 2 * 60 * MINUTE_MS);
    assert_eq!(
        preview_round(boss, &third, now, cooldown),
        NextAction::Escalate { in_min: 60 },
        "the fire after the third wake is the cap report"
    );

    // Past the cap report: quiet until the work set changes.
    assert_eq!(
        preview_round(boss, &entry(40, 4, now - 9 * 60 * MINUTE_MS), now, cooldown),
        NextAction::Wait {
            reason: WaitReason::Capped
        }
    );
    assert_eq!(
        preview_round(
            ordinary,
            &entry(40, 4, now - 9 * 60 * MINUTE_MS),
            now,
            cooldown
        ),
        NextAction::Wait {
            reason: WaitReason::Capped
        },
        "an ordinary incident goes silent after its escalation"
    );

    // An ordinary incident's fourth round escalates.
    let last = entry(40, 3, now - 60 * MINUTE_MS);
    assert_eq!(
        preview_round(ordinary, &last, now, cooldown),
        NextAction::Escalate { in_min: 0 }
    );

    // A pre-091 entry has no min_ticks on record: its evidence is
    // already in (it has been through the gate), so only rounds gate it.
    let mut legacy = entry(1, 0, 0);
    legacy.min_ticks = 0;
    assert_eq!(
        preview_round(boss, &legacy, now, cooldown),
        NextAction::Wake { in_min: 0 }
    );
}

#[test]
fn the_preview_never_disagrees_with_the_gate_that_fires() {
    // Every persisted shape the section can show, run through the real
    // gate on the tick the preview describes (same work set, same
    // min_ticks), then again at the minute the preview names.
    let cooldown = 30 * MINUTE_MS;
    let now = 1_800_000_000_000_i64;
    let mut checked = 0;
    for fingerprint in [
        "boss:queue:riir-ai",
        "boss:unread-mail",
        "stalled:bmo:zed-x",
    ] {
        for boss in [true, false] {
            let fingerprint = match boss {
                true => fingerprint.to_string(),
                false => format!("x:{fingerprint}"),
            };
            for rounds in 0..=5_u32 {
                for woke in [
                    None,
                    Some(5),
                    Some(29),
                    Some(31),
                    Some(59),
                    Some(61),
                    Some(125),
                    Some(181),
                ] {
                    let last_woke_ms = woke.map_or(0, |minutes| now - minutes * MINUTE_MS);
                    for (ticks, min_ticks) in [(1, 6), (6, 6), (7, 6), (1, 1)] {
                        let mut persisted = entry(ticks, rounds, last_woke_ms);
                        persisted.min_ticks = min_ticks;
                        let incident = Incident {
                            fingerprint: fingerprint.clone(),
                            detail: String::new(),
                            min_ticks,
                            reset_key: Some("3:a.md".into()),
                        };
                        persisted.reset_key = incident.reset_key.clone();
                        let preview = preview_round(&fingerprint, &persisted, now, cooldown);

                        let fired_at =
                            |at: i64| gate_round(&mut persisted.clone(), &incident, at, cooldown);
                        match preview {
                            NextAction::Wait { .. } => assert_eq!(
                                fired_at(now),
                                RoundGate::Wait,
                                "{fingerprint} ticks={ticks} rounds={rounds} woke={woke:?}"
                            ),
                            NextAction::Wake { in_min } => {
                                if in_min == 0 {
                                    assert_eq!(fired_at(now), RoundGate::Wake, "{fingerprint}");
                                } else {
                                    assert_eq!(fired_at(now), RoundGate::Wait, "{fingerprint}");
                                    assert_eq!(
                                        fired_at(now + in_min * MINUTE_MS),
                                        RoundGate::Wake,
                                        "{fingerprint}: due in {in_min} min"
                                    );
                                }
                            }
                            NextAction::Escalate { in_min } => {
                                if in_min == 0 {
                                    assert_eq!(fired_at(now), RoundGate::Escalate, "{fingerprint}");
                                } else {
                                    assert_eq!(fired_at(now), RoundGate::Wait, "{fingerprint}");
                                    assert_eq!(
                                        fired_at(now + in_min * MINUTE_MS),
                                        RoundGate::Escalate,
                                        "{fingerprint}: due in {in_min} min"
                                    );
                                }
                            }
                        }
                        checked += 1;
                    }
                }
            }
        }
    }
    assert_eq!(checked, 3 * 2 * 6 * 8 * 4, "the grid ran whole");
}

#[test]
fn actions_are_kept_newest_last_and_the_state_file_replaces_in_one_step() {
    let mut state = WatchState::default();
    assert!(!state.record_actions(Vec::new()), "nothing to record");
    let mut all = Vec::new();
    for index in 0..(ACTIONS_KEPT + 7) {
        all.push(BossAction {
            at_ms: index as i64,
            kind: ActionKind::Wake,
            target: format!("rig-{index}"),
            incidents: vec![format!("boss:queue:r{index}")],
        });
    }
    assert!(state.record_actions(all[..3].to_vec()));
    assert!(state.record_actions(all[3..].to_vec()));
    assert_eq!(state.actions.len(), ACTIONS_KEPT);
    // 57 were recorded: the first 7 fell off, 7..=56 remain.
    assert_eq!(state.actions.front().map(|action| action.at_ms), Some(7));
    assert_eq!(state.actions.back().map(|action| action.at_ms), Some(56));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    write_state(&path, &state).unwrap();
    let back: WatchState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(back.actions, state.actions, "the feed round-trips");
    assert!(
        !path.with_extension("tmp").exists(),
        "no staging file is left behind"
    );

    // A replaced file never shows a reader a torn write.
    state.last_tick_ms = 42;
    write_state(&path, &state).unwrap();
    let back: WatchState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(back.last_tick_ms, 42);
}

#[test]
fn fingerprints_are_shortened_on_segment_boundaries() {
    assert_eq!(
        short_fingerprint("idle-rig:4090:01a23bce-3824-76d2-a5f7-98d961202c53"),
        "idle-rig:4090:61202c53"
    );
    assert_eq!(
        short_fingerprint("boss:queue:riir-ai"),
        "boss:queue:riir-ai"
    );
    assert_eq!(short_fingerprint("drift"), "drift");
    assert_eq!(
        short_fingerprint("stalled:amo:katgpt-rs-c8"),
        "stalled:amo:katgpt-rs-c8",
        "a short tail is kept whole"
    );
    // A multi-byte tail keeps its last 8 characters, never its last 8
    // bytes: the cut lands on a segment boundary or a char boundary.
    let wide = format!("x:{}", "é".repeat(30));
    assert_eq!(short_fingerprint(&wide), format!("x:{}", "é".repeat(8)));
    let wide_head = format!("{}:job", "日".repeat(40));
    assert_eq!(
        short_fingerprint(&wide_head),
        wide_head,
        "only the tail is shortened"
    );
    assert_eq!(
        BossAction {
            at_ms: 0,
            kind: ActionKind::Wake,
            target: "bmo".into(),
            incidents: vec!["boss:queue:riir-ai".into()],
        }
        .title(),
        "woke bmo"
    );
    assert_eq!(
        BossAction {
            at_ms: 0,
            kind: ActionKind::Escalate,
            target: "owner".into(),
            incidents: vec!["drift".into()],
        }
        .title(),
        "escalated to owner"
    );
}

fn beat(enabled: bool, heartbeat: Heartbeat) -> RigProbe {
    let mut probe = probe("amo");
    probe.boss = Some(BossBeat {
        enabled,
        interval_minutes: 10,
        heartbeat,
        ticks: 3,
        snapshot: None,
        leader: None,
    });
    probe
}

#[test]
fn plan_status_note_reads_the_named_file_s_status_line() {
    // Issue 161: the digest quoted a dead reviewer's verdict while plan 662
    // was CLOSED — the Status annotation is what lets the orchestrator see
    // closure without a repo walk.
    let dir = tempfile::tempdir().unwrap();
    let plans = dir.path().join("riir-refine/.plans");
    let issues = dir.path().join("riir-refine/.issues");
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&issues).unwrap();
    fs::write(
        plans.join("662_bench061.md"),
        "# 662 — bench061\n\n**Date:** 2026-12-29\n**Status:** CLOSED — R4b PASS d1755474\n- [x] done\n",
    )
    .unwrap();
    fs::write(
        issues.join("663_nag.md"),
        "# 663\nStatus: OPEN — one item\n- [ ] later\n",
    )
    .unwrap();
    let roots = vec![dir.path().to_path_buf()];

    let note = plan_status_note(
        "The round 2 verdict stands: REVISE, with three script edits required before R4 is \
         queued for plan 662.",
        &roots,
    )
    .expect("a numbered plan mention resolves to the file's Status");
    assert!(note.contains("Status: CLOSED"), "{note}");
    assert!(note.contains("riir-refine 662_bench061.md"), "{note}");

    // Path-shaped mentions resolve too.
    let note = plan_status_note(
        "landed 663_nag.md in riir-refine; next is .plans/664_followup.md",
        &roots,
    )
    .expect("a path mention resolves to the .issues file");
    assert!(note.contains("Status: OPEN"), "{note}");

    // No mention, no annotation — the common case stays free of file reads.
    assert_eq!(plan_status_note("Done: shipped 9df6737acf; next is P1.", &roots), None);
    // A mention with no matching file annotates nothing.
    assert_eq!(
        plan_status_note("plan 999 does not exist anywhere", &roots),
        None,
        "a wrong number is not evidence"
    );
}

#[test]
fn the_stalled_row_carries_the_named_plan_s_live_status() {
    // Issue 161 end-to-end: a dead session's verdict paragraph naming plan
    // 662 gets the file's real Status appended to the incident detail, so
    // the digest (and the orchestrator that reads it) sees the closure.
    let mut amo = probe("amo");
    amo.agents.push(Agent {
        name: "Bench 061 clippy capture mirror fix".into(),
        title: Some("Bench 061 clippy capture mirror fix".into()),
        status: "idle".into(),
        cwd: "/Users/katopz/git/zed".into(),
        idle_minutes: Some(40.0),
        last_paragraph: Some(
            "The round 2 verdict stands: REVISE, with three script edits required before R4 is \
             queued for plan 662."
                .into(),
        ),
        last_commit_age_secs: Some(3 * 60 * 60),
        wake_scheduled: false,
        auto_prompt: false,
    });
    let results = vec![("amo".to_string(), Ok(amo), Duration::ZERO)];
    let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
    let stalled = incidents
        .iter()
        .find(|incident| incident.fingerprint.starts_with("stalled:amo:Bench 061"))
        .expect("the dead reviewer reads as stalled");
    assert!(
        stalled.detail.contains("last said:"),
        "the verbatim quote stays: {}",
        stalled.detail
    );
    assert!(
        stalled.detail.to_lowercase().contains("status: closed"),
        "the named plan's live Status rides on the row: {}",
        stalled.detail
    );
    assert!(
        stalled.detail.contains("riir-refine"),
        "the note names its repo (plan numbers are per-repo): {}",
        stalled.detail
    );
}

#[test]
fn the_election_picks_the_designated_rig_then_runners_then_jobs_then_laptops() {
    let beat = |enabled, heartbeat| BossBeat {
        enabled,
        interval_minutes: 10,
        heartbeat,
        ticks: 3,
        snapshot: None,
        leader: None,
    };
    let rigs: crate::Rigs = serde_json::from_str(
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[],"role":"runner"},
            "4090":{"ssh":[]},"m3":{"ssh":[],"accepts_jobs":false}}}"#,
    )
    .unwrap();
    let (amo, bmo, r4090, m3) = (
        beat(true, Heartbeat::Alive { age_min: 3 }),
        beat(true, Heartbeat::Alive { age_min: 3 }),
        beat(true, Heartbeat::Alive { age_min: 3 }),
        beat(true, Heartbeat::Alive { age_min: 3 }),
    );
    assert_eq!(
        elect_leader(
            [
                ("amo", Some(&amo)),
                ("bmo", Some(&bmo)),
                ("4090", Some(&r4090)),
                ("m3", Some(&m3))
            ],
            &rigs
        ),
        Some("amo".to_string()),
        "the designated orchestrator leads when its watchdog is alive"
    );

    let stale = beat(true, Heartbeat::Stale { age_min: 47 });
    assert_eq!(
        elect_leader(
            [
                ("amo", Some(&stale)),
                ("bmo", Some(&bmo)),
                ("4090", Some(&r4090)),
                ("m3", Some(&m3))
            ],
            &rigs
        ),
        Some("bmo".to_string()),
        "the runner rig is the first failover"
    );

    let off = beat(false, Heartbeat::Alive { age_min: 1 });
    assert_eq!(
        elect_leader(
            [
                ("amo", Some(&stale)),
                ("bmo", Some(&off)),
                ("4090", Some(&r4090)),
                ("m3", Some(&m3))
            ],
            &rigs
        ),
        Some("4090".to_string()),
        "a plain job rig outranks a no-jobs laptop"
    );

    assert_eq!(
        elect_leader(
            [
                ("amo", Some(&stale)),
                ("bmo", Some(&off)),
                ("4090", Some(&off)),
                ("m3", Some(&m3))
            ],
            &rigs
        ),
        Some("m3".to_string()),
        "the travelling laptop leads only when nothing else is alive"
    );

    assert_eq!(
        elect_leader([("amo", Some(&stale)), ("bmo", Some(&off))], &rigs),
        None,
        "every boss off or dead: the lane is intentionally down"
    );

    let fresh = beat(true, Heartbeat::NeverRan);
    assert_eq!(
        elect_leader([("amo", Some(&fresh))], &rigs),
        None,
        "a watchdog that never ticked cannot vouch for itself"
    );
}

#[test]
fn a_beat_from_a_pre_election_agent_mail_decodes_without_a_leader() {
    let old: BossBeat = serde_json::from_str(
        r#"{"enabled":true,"interval_minutes":10,"heartbeat":{"alive":{"age_min":2}},"ticks":3,"snapshot":null}"#,
    )
    .unwrap();
    assert_eq!(old.leader, None, "the field is absent, not null");
    let leading = BossBeat {
        leader: Some("amo".into()),
        ..old
    };
    let json = serde_json::to_value(&leading).unwrap();
    assert_eq!(json["leader"], "amo");
    let back: BossBeat = serde_json::from_value(json).unwrap();
    assert_eq!(back, leading);
}

#[test]
fn a_peer_ticks_for_a_dead_orchestrator_watchdog_and_never_for_its_own() {
    let watching: crate::Rigs = serde_json::from_str(
        r#"{"self":"bmo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#,
    )
    .unwrap();
    let heartbeat = |probe: RigProbe| {
        detect(
            &[("amo".to_string(), Ok(probe), Duration::ZERO)],
            &watching,
            &[],
            10 * 60_000,
        )
        .into_iter()
        .find(|incident| incident.fingerprint == "boss:heartbeat:amo")
    };
    let dead = heartbeat(beat(true, Heartbeat::Stale { age_min: 47 }))
        .expect("a stale watchdog is an incident");
    assert_eq!(dead.min_ticks, 2);
    assert!(
        dead.detail.contains("STALE: last tick 47 min ago"),
        "{}",
        dead.detail
    );
    assert!(
        dead.detail.contains("launchctl"),
        "the remedy is in the detail"
    );
    let never = heartbeat(beat(true, Heartbeat::NeverRan)).unwrap();
    assert!(never.detail.contains("has ever run"), "{}", never.detail);

    assert!(
        heartbeat(beat(true, Heartbeat::Alive { age_min: 4 })).is_none(),
        "a ticking watchdog is not an incident"
    );
    assert!(
        heartbeat(beat(false, Heartbeat::Stale { age_min: 47 })).is_none(),
        "a rig with the boss lane switched off is not expected to tick"
    );
    assert!(
        heartbeat(probe("amo")).is_none(),
        "an agent-mail too old to report a beat cannot be judged"
    );

    // A rig never reports itself: it is ticking, so its watchdog is alive
    // by construction, and the panel shows its own heartbeat instead.
    let own: crate::Rigs =
        serde_json::from_str(r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]}}}"#)
            .unwrap();
    let stale = beat(true, Heartbeat::Stale { age_min: 47 });
    let incidents = detect(
        &[("amo".to_string(), Ok(stale), Duration::ZERO)],
        &own,
        &[],
        10 * 60_000,
    );
    assert!(
        incidents
            .iter()
            .all(|incident| !incident.fingerprint.starts_with("boss:heartbeat"))
    );

    // `boss` is on by default on every rig, so only the designated
    // orchestrator's heartbeat counts: bmo never running the watchdog is
    // not a death.
    let undesignated: crate::Rigs =
        serde_json::from_str(r#"{"self":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#)
            .unwrap();
    let incidents = detect(
        &[(
            "bmo".to_string(),
            Ok(beat(true, Heartbeat::NeverRan)),
            Duration::ZERO,
        )],
        &undesignated,
        &[],
        10 * 60_000,
    );
    assert!(
        incidents
            .iter()
            .all(|incident| !incident.fingerprint.starts_with("boss:heartbeat")),
        "{incidents:?}"
    );
}

#[test]
fn a_runner_whose_watchdog_stopped_is_reported_but_a_laptop_is_not() {
    let rigs: crate::Rigs = serde_json::from_str(
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},"m3":{"ssh":[],"accepts_jobs":false}}}"#,
    )
    .unwrap();
    let reported = |rig: &str, enabled: bool, heartbeat: Heartbeat| {
        detect(
            &[(
                rig.to_string(),
                Ok(beat(enabled, heartbeat)),
                Duration::ZERO,
            )],
            &rigs,
            &[],
            10 * 60_000,
        )
        .iter()
        .any(|incident| incident.fingerprint == format!("boss:heartbeat:{rig}"))
    };
    assert!(reported("bmo", true, Heartbeat::Stale { age_min: 75 }));
    assert!(!reported("bmo", true, Heartbeat::Alive { age_min: 4 }));
    assert!(!reported("bmo", true, Heartbeat::NeverRan));
    assert!(!reported("bmo", false, Heartbeat::Stale { age_min: 75 }));
    assert!(!reported("m3", true, Heartbeat::Stale { age_min: 75 }));
}

#[test]
fn a_probe_from_an_older_agent_mail_still_decodes_without_a_boss_beat() {
    let old = serde_json::from_str::<RigProbe>(
        r#"{"rig":"bmo","os":"macos","at":"","cores":8,"quiet":true}"#,
    )
    .unwrap();
    assert!(old.boss.is_none(), "the field is absent, not null");
    let json = serde_json::to_value(beat(true, Heartbeat::Alive { age_min: 2 })).unwrap();
    assert!(json.get("boss").is_some(), "a new probe carries its beat");
    let back: RigProbe = serde_json::from_value(json).unwrap();
    assert_eq!(
        back.boss.map(|boss| boss.heartbeat),
        Some(Heartbeat::Alive { age_min: 2 })
    );
}

// ── Issue 085: the idle-rig incident ────────────────────────────

fn queued_line(id: &str, position: usize) -> crate::jobs::JobLine {
    crate::jobs::JobLine {
        id: id.into(),
        text: format!("#{position} {id}"),
        title: Some(format!("job {id}")),
        lane: Some("Shared".into()),
        position: Some(position),
        minutes: None,
        notify: Some("sub@amo".into()),
        poisoned: 0,
        poison_last_seen: None,
        est_secs: Some(3600),
        urgent: false,
        base_est_secs: None,
        needs_cores: Some(1.0),
        needs_caps: Vec::new(),
        movable: true,
        tenant: None,
        load_invariant: false,
        isolated: None,
        gpu_serial: false,
    }
}

#[test]
fn an_idle_rig_queues_a_fitting_shared_job_as_one_incident() {
    let rigs = rigs();
    let mut busy = probe("bmo");
    busy.running.push(crate::jobs::JobLine {
        id: "running-1".into(),
        text: "running".into(),
        title: Some("the 932 guard".into()),
        lane: Some("Exclusive".into()),
        position: None,
        minutes: Some(40),
        notify: None,
        poisoned: 0,
        poison_last_seen: None,
        est_secs: Some(8 * 3600),
        urgent: false,
        base_est_secs: None,
        needs_cores: Some(1.0),
        needs_caps: Vec::new(),
        movable: false,
        tenant: None,
        isolated: None,
        load_invariant: false,
        gpu_serial: false,
    });
    busy.queued.push(queued_line("job-a", 1));
    let mut quiet = probe("amo");
    quiet.quiet = true;
    let results = vec![
        ("bmo".to_string(), Ok(busy), Duration::ZERO),
        ("amo".to_string(), Ok(quiet), Duration::ZERO),
    ];
    let incidents = detect(&results, &rigs, &[], 10 * 60_000);
    let idle: Vec<&Incident> = incidents
        .iter()
        .filter(|incident| incident.fingerprint.starts_with("idle-rig:"))
        .collect();
    assert_eq!(idle.len(), 1, "one incident for one fitting job");
    assert_eq!(idle[0].fingerprint, "idle-rig:amo:job-a");
    assert!(idle[0].detail.contains("agent-mail rig move bmo job-a amo"));
    assert!(idle[0].detail.contains("movable"));
}

/// Issue 148: a rig whose only running job is the watchdog's own `rig sync`
/// (and whose only not-quiet reason is that seat) is still idle; any other
/// running job, or a second not-quiet reason, is not.
#[test]
fn a_housekeeping_sync_seat_does_not_blind_the_idle_rule() {
    let rigs = rigs();
    let mut sync = queued_line("sync-1", 0);
    sync.title = Some(crate::sync::SYNC_JOB_TITLE.into());
    sync.position = None;
    let cases = [
        (vec![sync.clone()], vec!["1 managed job(s) running"], 1),
        (
            vec![sync.clone()],
            vec!["1 contender(s)", "1 managed job(s) running"],
            0,
        ),
        (
            vec![sync, queued_line("work", 0)],
            vec!["2 managed job(s) running"],
            0,
        ),
    ];
    for (running, reasons, want) in cases {
        let mut busy = probe("bmo");
        busy.running.push(crate::jobs::JobLine {
            title: Some("the 932 guard".into()),
            lane: Some("Exclusive".into()),
            position: None,
            est_secs: Some(8 * 3600),
            ..queued_line("running-1", 0)
        });
        busy.queued.push(queued_line("job-a", 1));
        let mut idle = probe("amo");
        idle.running = running.clone();
        idle.not_quiet_because = reasons.iter().map(|r| r.to_string()).collect();
        idle.quiet = false;
        let results = vec![
            ("bmo".to_string(), Ok(busy), Duration::ZERO),
            ("amo".to_string(), Ok(idle), Duration::ZERO),
        ];
        let fired = detect(&results, &rigs, &[], 10 * 60_000)
            .iter()
            .filter(|incident| incident.fingerprint.starts_with("idle-rig:amo:"))
            .count();
        assert_eq!(
            fired,
            want,
            "running {} / reasons {reasons:?}",
            running.len()
        );
    }
}

#[test]
fn the_auto_move_is_issued_on_the_rig_that_owns_the_job() {
    let mut busy = probe("bmo");
    busy.queued.push(queued_line("job-a", 1));
    let mut pinned = queued_line("job-p", 2);
    pinned.movable = false;
    busy.queued.push(pinned);
    let results = vec![
        ("amo".to_string(), Ok(probe("amo")), Duration::ZERO),
        ("bmo".to_string(), Ok(busy), Duration::ZERO),
    ];
    let mut issued = Vec::new();
    let outcome = try_auto_move("idle-rig:amo:job-a", &results, |rig, id, action| {
        issued.push((rig.to_string(), id.to_string(), action));
        Ok("moved".into())
    });
    assert_eq!(
        outcome.map(|outcome| outcome.unwrap()).as_deref(),
        Some("moved")
    );
    assert_eq!(
        issued,
        [(
            "bmo".to_string(),
            "job-a".to_string(),
            crate::jobs::JobAction::Move {
                target: "amo".into(),
                force: false
            }
        )],
        "move-local runs on the busy rig whose queue holds the job, targeting the quiet one"
    );
    for fingerprint in ["idle-rig:amo:job-p", "idle-rig:amo:gone", "stalled:x"] {
        assert!(
            try_auto_move(fingerprint, &results, |_, _, _| unreachable!()).is_none(),
            "{fingerprint}: pinned, missing and foreign incidents never move"
        );
    }
}

#[test]
fn an_idle_rig_of_another_os_fits_only_jobs_with_declared_caps() {
    let rigs: crate::Rigs = serde_json::from_str(
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"4090":{"ssh":[],"caps":["cuda"]}}}"#,
    )
    .unwrap();
    let mut busy = probe("amo");
    busy.queued.push(queued_line("mac-shell", 1));
    busy.queued.push({
        let mut line = queued_line("cuda-job", 2);
        line.needs_caps = vec!["cuda".into()];
        line
    });
    busy.running.push(queued_line("running-1", 0));
    busy.running[0].est_secs = Some(8 * 3600);
    let mut windows = probe("4090");
    windows.os = "windows".into();
    let results = vec![
        ("amo".to_string(), Ok(busy), Duration::ZERO),
        ("4090".to_string(), Ok(windows), Duration::ZERO),
    ];
    let idle: Vec<String> = detect(&results, &rigs, &[], 10 * 60_000)
        .into_iter()
        .map(|incident| incident.fingerprint)
        .filter(|fingerprint| fingerprint.starts_with("idle-rig:"))
        .collect();
    assert_eq!(idle, ["idle-rig:4090:cuda-job"]);
}

#[test]
fn an_idle_rig_never_fires_without_a_fit_or_below_the_wait() {
    let rigs = rigs();
    let mut busy = probe("bmo");
    let mut fitting = queued_line("job-a", 1);
    fitting.est_secs = Some(10 * 60); // 10 min ahead — below the threshold
    busy.queued.push(fitting);
    let mut busy2 = probe("m3"); // m3 takes no jobs; but a busy NON-jobs rig is fine
    let mut pinned = queued_line("job-p", 1);
    pinned.movable = false;
    pinned.needs_caps = vec!["cuda".into()]; // amo lacks cuda
    busy2.queued.push(pinned);
    busy2.queued.push({
        let mut line = queued_line("job-q", 2);
        line.lane = Some("Exclusive".into());
        line
    });
    let results = vec![
        ("bmo".to_string(), Ok(busy), Duration::ZERO),
        ("m3".to_string(), Ok(busy2), Duration::ZERO),
        ("amo".to_string(), Ok(probe("amo")), Duration::ZERO),
    ];
    let incidents = detect(&results, &rigs, &[], 10 * 60_000);
    assert!(
        incidents
            .iter()
            .all(|incident| !incident.fingerprint.starts_with("idle-rig:")),
        "below-threshold, cap-mismatched, and exclusive jobs never fire: {incidents:?}"
    );
}

#[test]
fn pinned_jobs_fire_once_per_pair_and_movable_ones_each() {
    let rigs = rigs();
    let mut busy = probe("bmo");
    busy.running.push(crate::jobs::JobLine {
        id: "running-1".into(),
        text: "running".into(),
        title: Some("the long exclusive".into()),
        lane: Some("Exclusive".into()),
        position: None,
        minutes: Some(40),
        notify: None,
        poisoned: 0,
        poison_last_seen: None,
        est_secs: Some(8 * 3600),
        urgent: false,
        base_est_secs: None,
        needs_cores: Some(1.0),
        needs_caps: Vec::new(),
        movable: false,
        tenant: None,
        isolated: None,
        load_invariant: false,
        gpu_serial: false,
    });
    let mut pinned_a = queued_line("pin-a", 1);
    pinned_a.movable = false;
    let mut pinned_b = queued_line("pin-b", 2);
    pinned_b.movable = false;
    busy.queued.extend([pinned_a, pinned_b]);
    let results = vec![
        ("bmo".to_string(), Ok(busy), Duration::ZERO),
        ("amo".to_string(), Ok(probe("amo")), Duration::ZERO),
    ];
    let incidents = detect(&results, &rigs, &[], 10 * 60_000);
    let idle: Vec<&str> = incidents
        .iter()
        .filter(|incident| incident.fingerprint.starts_with("idle-rig:"))
        .map(|incident| incident.fingerprint.as_str())
        .collect();
    assert_eq!(
        idle,
        vec!["idle-rig:amo:pin-a"],
        "both pinned jobs sit behind an 8h estimate; only the earliest says it"
    );
}

#[test]
fn a_tick_lock_whose_holder_died_is_reclaimed_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tick.lock");
    std::fs::write(&path, "4242").unwrap();
    let held = TickLock::acquire_with(&path, |_| true).err().unwrap();
    assert_eq!(held.pid, Some(4242));
    assert!(held.to_string().starts_with("lock held by pid 4242"));

    let lock = TickLock::acquire_with(&path, |pid| pid != 4242).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        std::process::id().to_string()
    );
    drop(lock);
    assert!(!path.exists());

    // A pid-less lock (an older build's) still waits out the mtime bound.
    std::fs::write(&path, "").unwrap();
    assert_eq!(
        TickLock::acquire_with(&path, |_| false).err().unwrap().pid,
        None
    );
}
