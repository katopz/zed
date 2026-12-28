#[test]
fn a_spawn_failure_wakes_its_owner_like_a_decision() {
    use super::{NoticeKind, notice_mode};
    // sprint!463 T3: a dead booking needs a rebook — the notice wakes
    // (urgent) whatever the booking configured, like the decide window.
    for configured in [
        MailMode::Urgent,
        MailMode::Steering,
        MailMode::Fyi,
        MailMode::Queued,
    ] {
        assert_eq!(
            notice_mode(NoticeKind::SpawnFailure, configured),
            MailMode::Urgent
        );
    }
}

#[test]
fn the_spawn_failure_class_names_the_backslash_mangle() {
    // sprint!463 T3: the 01a25edd signature is recognizable at SUBMIT
    // time — what the booking wrote. The post-mangle remnant (the
    // transport already ate the backslashes) is honestly invisible:
    // the MAIL is the fix there, the class hint is best-effort.
    let backslash = char::from_u32(92).unwrap();
    let pre_mangle = format!("C:{backslash}Users{backslash}katop{backslash}i727_rebook.cmd");
    assert!(
        super::spawn_failure_reason(&["bash".into(), pre_mangle]).is_some(),
        "a real Windows path names the mangle class"
    );
    // The recorded post-mangle shape from the incident record.
    assert!(
        super::spawn_failure_reason(&["bash".into(), "C:Userskatopi727_rebook.cmd".into()])
            .is_none(),
        "the stripped remnant carries no backslash to detect"
    );
    assert!(super::spawn_failure_reason(&["bash".into(), "/e/git/i727.sh".into()]).is_none());
    assert!(super::spawn_failure_reason(&["true".into()]).is_none());
}

/// Issue 1284: the executor's spawn-failure log used to carry the bare io
/// error only — `could not start: No such file or directory (os error 2)` —
/// never naming the program it tried to run. The tail now names the program
/// and the not-found class, so a rig-side path drift is diagnosable from
/// the FAILED mail's log alone.
#[cfg(unix)]
#[test]
fn a_spawn_failure_log_names_the_program_and_the_not_found_class() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let mut spec = ex_job("01i1284000000000000000000000001", 0.0);
    spec.argv = vec!["/definitely/not/here-claude".into(), "--resume".into()];
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    write_json(&running.join(format!("{}.starting", spec.id)), &spec).unwrap();
    room.execute_job(&spec.id).unwrap();
    let log = fs::read_to_string(
        dir.path()
            .join("jobs/logs")
            .join(format!("{}.log", spec.id)),
    )
    .unwrap();
    assert!(
        log.contains("could not start `/definitely/not/here-claude`"),
        "the log names the program: {log}"
    );
    assert!(
        log.contains("# class: program not found"),
        "the log carries the not-found class: {log}"
    );
}

#[test]
fn notify_targets_split_the_comma_form_and_drop_garbage_loudly() {
    // The loud half of a dropped target is the eprintln on the runner's
    // stderr; this test pins the parse half (split, trim, drop, keep).
    let mut spec = job("01ntg000000000000000000000000001", Lane::Shared, 1.0);
    spec.notify = Some("zed-a@amo, zed-b@amo ,zed-c@bmo".into());
    let targets = spec.notify_targets();
    assert_eq!(targets.len(), 3, "three well-formed targets");
    assert_eq!(targets[0].name, "zed-a");
    assert_eq!(targets[0].rig.as_deref(), Some("amo"));
    assert_eq!(targets[2].rig.as_deref(), Some("bmo"));
    spec.notify = Some("zed-a@amo".into());
    assert_eq!(spec.notify_targets().len(), 1, "single stays single");
    spec.notify = None;
    assert!(spec.notify_targets().is_empty());
    // An unparseable element is dropped and LOUD about it (T2's second
    // remedy — never a silent collapse).
    spec.notify = Some("zed-a@amo,not an address".into());
    assert_eq!(
        spec.notify_targets().len(),
        1,
        "the garbage element is dropped, the good one stays"
    );
}

#[test]
fn job_mail_fans_out_to_every_listed_target() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    // Real bookings' targets have routed mail before (the inbox dir is
    // the registry): pre-create both, or deliver's dead-inbox fallback
    // (issue 061) would reroute the copies to the catch-all.
    for name in ["zed-fan1", "zed-fan2", "zed-fan3", "zed-booker"] {
        fs::create_dir_all(room.inbox(name)).unwrap();
    }
    let mut spec = job("01fan000000000000000000000000001", Lane::Shared, 1.0);
    spec.notify = Some("zed-fan1@amo,zed-fan2@amo".into());
    // Terminal kind so the mode is the configured one; the fan-out must
    // not care.
    room.job_mail_kind(super::NoticeKind::Terminal, &spec, "job 01fan DONE".into());
    for name in ["zed-fan1", "zed-fan2"] {
        let inbox = room.peek(&[name.to_string()]);
        assert_eq!(inbox.len(), 1, "{name} holds exactly one copy");
        assert!(
            inbox[0].body.contains("notify 1 of 2") || inbox[0].body.contains("notify 2 of 2"),
            "the copy names its fan-out position: {}",
            inbox[0].body
        );
    }
    // The two copies are distinct envelopes (distinct ids, not one shared).
    let a = room.peek(&["zed-fan1".to_string()]).remove(0);
    let b = room.peek(&["zed-fan2".to_string()]).remove(0);
    assert_ne!(a.id, b.id, "each target holds its own envelope");
    // A single-target booking stays byte-identical to the pre-463 shape:
    // no fan-out position line.
    let mut single = job("01fan000000000000000000000000002", Lane::Shared, 1.0);
    single.notify = Some("zed-fan3@amo".into());
    room.job_mail_kind(
        super::NoticeKind::Terminal,
        &single,
        "job 01fan DONE".into(),
    );
    let only = room.peek(&["zed-fan3".to_string()]);
    assert_eq!(only.len(), 1);
    assert!(
        !only[0].body.contains("notify 1 of 1"),
        "a one-target booking carries no fan-out suffix: {}",
        only[0].body
    );
}

#[test]
fn a_cancelled_record_names_its_canceller() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    let done = dir.path().join("jobs/done");
    fs::create_dir_all(&running).unwrap();
    let mut spec = job("01cac000000000000000000000000001", Lane::Exclusive, 0.0);
    fs::create_dir_all(room.inbox("zed-cac")).unwrap();
    spec.notify = Some("zed-cac@amo".into());
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: std::process::id(),
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    let path = running.join(format!("{}.json", spec.id));
    write_json(&path, &record).unwrap();
    // The actor sidecar exactly what `cancel_job_with_actor` writes.
    let actor = super::CancelActor {
        name: "zed-canceller@bmo".into(),
        how: "cli".into(),
        at: Some(now()),
    };
    room.stamp_cancel_actor(&running, &spec.id, &actor);
    room.finish(record, "cancelled", None, &path);
    let done_record: JobRecord = read_json(&done.join(format!("{}.json", spec.id))).unwrap();
    let recorded = done_record
        .cancel_actor
        .as_ref()
        .expect("a cancelled record carries its actor");
    assert_eq!(recorded.name, "zed-canceller@bmo");
    assert_eq!(recorded.how, "cli");
    // The end mail names the canceller too (the fleet reads mail, not JSON).
    let mail = room.peek(&["zed-cac".to_string()]);
    assert_eq!(mail.len(), 1);
    assert!(
        mail[0]
            .body
            .contains("CANCELLED BY: zed-canceller@bmo (cli)"),
        "{}",
        mail[0].body
    );
    // The sidecar is consumed with the record — a stale row must never
    // attribute a later job.
    assert!(!running.join(format!("{}.cancel.actor", spec.id)).exists());
}

#[test]
fn an_actorless_cancel_marker_is_named_not_invented() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let spec = job("01cax000000000000000000000000001", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: std::process::id(),
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    let path = running.join(format!("{}.json", spec.id));
    write_json(&path, &record).unwrap();
    // A marker with NO sidecar: the hand-written / pre-463 class. The
    // record must say so, never attribute a phantom lane.
    fs::write(running.join(format!("{}.cancel", spec.id)), "").unwrap();
    room.finish(record, "cancelled", None, &path);
    let done_record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    let actor = done_record.cancel_actor.as_ref().unwrap();
    assert_eq!(actor.name, "unknown");
    assert!(
        actor.how.contains("no actor row"),
        "the fallback names the class: {}",
        actor.how
    );
}

#[test]
fn cancel_job_stamps_the_actor_beside_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let spec = job("01cas000000000000000000000000001", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: std::process::id(),
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    write_json(&running.join(format!("{}.json", spec.id)), &record).unwrap();
    let actor = super::CancelActor {
        name: "zed-caller@amo".into(),
        how: "cli".into(),
        at: Some(now()),
    };
    let verdict = room
        .cancel_job_with_actor(&spec.id, Some(actor))
        .expect("a running job cancels");
    assert!(verdict.contains("zed-caller@amo"), "{verdict}");
    let sidecar: super::CancelActor = read_json(&running.join(format!("{}.cancel.actor", spec.id)))
        .expect("the actor sidecar exists beside the marker");
    assert_eq!(sidecar.name, "zed-caller@amo");
    assert_eq!(sidecar.how, "cli");
}

#[test]
fn a_spawn_failure_notice_reaches_the_booking_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    // The inbox dir is the registry — a real booking target has routed
    // mail before (else deliver's dead-inbox fallback reroutes).
    fs::create_dir_all(room.inbox("zed-booker")).unwrap();
    let mut spec = job("01spf000000000000000000000000001", Lane::Shared, 1.0);
    spec.notify = Some("zed-booker@amo".into());
    room.notify_spawn_failure(&spec, "could not queue: rig unreachable");
    let mail = room.peek(&["zed-booker".to_string()]);
    assert_eq!(mail.len(), 1, "the booking side is told");
    assert!(mail[0].body.contains("NEVER QUEUED"), "{}", mail[0].body);
    // The backslash class names itself in the same notice.
    let mut mangled = job("01spf000000000000000000000000002", Lane::Shared, 1.0);
    mangled.notify = Some("zed-booker@amo".into());
    let backslash = char::from_u32(92).unwrap();
    mangled.argv = vec![
        "bash".into(),
        format!("C:{backslash}Userskatopi727_rebook.cmd"),
    ];
    room.notify_spawn_failure(&mangled, "could not queue: refused");
    let mail = room.peek(&["zed-booker".to_string()]);
    assert_eq!(mail.len(), 2);
    assert!(
        mail.iter().any(|m| m.body.contains("backslash path")),
        "the mangle class is named: {:?}",
        mail.iter().map(|m| &m.body).collect::<Vec<_>>()
    );
}

#[test]
fn progress_notices_never_wake_terminal_keeps_configured_mode() {
    use super::{NoticeKind, notice_mode};
    for configured in [MailMode::Urgent, MailMode::Steering, MailMode::Fyi] {
        assert_eq!(notice_mode(NoticeKind::Progress, configured), MailMode::Fyi);
        assert_eq!(notice_mode(NoticeKind::Terminal, configured), configured);
    }
}

#[test]
fn the_decide_window_poison_wakes_its_owner() {
    use super::{NoticeKind, notice_mode};
    // sprint!346 T5: the FIRST POISON arms a ten-minute keep-or-rerun
    // window; an FYI delivery never wakes an idle owner, so attempt-36's
    // boss read the mail after the window had closed. Every configured
    // mode maps the decision point to urgent (preempt, the owner's mail
    // verdict on modes).
    for configured in [
        MailMode::Urgent,
        MailMode::Steering,
        MailMode::Fyi,
        MailMode::Queued,
    ] {
        assert_eq!(
            notice_mode(NoticeKind::Decision, configured),
            MailMode::Urgent
        );
    }
}

use super::*;
use crate::verify::{Baseline, BaselineNumber};

/// The no-tenant-configureation baseline for `admit` (issue 088): what
/// every call passed before quotas existed.
const NO_QUOTAS: crate::tenant::TenantQuotas = BTreeMap::new();

pub(super) fn job(id: &str, lane: Lane, cores: f64) -> JobSpec {
    JobSpec {
        id: id.into(),
        lane,
        title: id.into(),
        argv: vec!["true".into()],
        payload_declared: Vec::new(),
        cwd: None,
        needs: Needs {
            cores,
            mem_gb: 1.0,
            ..Needs::default()
        },
        key: None,
        notify: None,
        notify_mode: MailMode::Queued,
        timeout_secs: None,
        worktree: None,
        mirror: None,
        verify: None,
        result_path: None,
        est_secs: None,
        urgent: false,
        base_est_secs: None,
        movable: false,
        moved_from: None,
        tenant: None,
        load_invariant: false,
        isolated: None,
        gpu_serial: false,
        no_cap: false,
        env: Default::default(),
        submitted_at: now(),
    }
}

/// Issue 139 helper: a load-invariant exclusive (the lending seat).
pub(super) fn li_job(id: &str, cores: f64) -> JobSpec {
    let mut spec = job(id, Lane::Exclusive, cores);
    spec.load_invariant = true;
    spec
}

#[test]
fn i139_reserve_scales_per_rig_and_never_exceeds_five() {
    assert_eq!(super::exclusive_reserve(30.0), 5.0);
    assert!((super::exclusive_reserve(16.0) - 3.2).abs() < 1e-9);
    assert!((super::exclusive_reserve(12.0) - 2.4).abs() < 1e-9);
    assert!((super::exclusive_reserve(6.0) - 1.2).abs() < 1e-9);
    assert_eq!(super::exclusive_reserve(2.0), 0.4);
}

#[test]
fn i139_shared_never_takes_the_reserve_but_an_exclusive_consumes_it() {
    // Lane free: 30 cores, 25 packed — the 6th five-core ask cannot start
    // (seat cap 5 would stop it first; this pins the fits() side).
    let box30 = capacity(30.0, 0.0);
    let mut reserved = Needs::default();
    for id in ["s1", "s2", "s3", "s4", "s5"] {
        let s = job(id, Lane::Shared, 5.0);
        assert!(
            super::fits(&s.needs, &box30, &reserved, false),
            "{id} fits in the shared pool"
        );
        reserved.cores += 5.0;
    }
    let s6 = job("s6", Lane::Shared, 5.0);
    assert!(
        !super::fits(&s6.needs, &box30, &reserved, false),
        "the reserve is closed to Shared"
    );
    // The exclusive lane held: the reserve releases (no double-count) —
    // 25 cores of shared beside a 5-core LI exclusive on the same box.
    let box_li = capacity(30.0, 0.0);
    let mut li_reserved = Needs {
        cores: 5.0,
        ..Needs::default()
    };
    for id in ["s1", "s2", "s3", "s4", "s5"] {
        let s = job(id, Lane::Shared, 5.0);
        assert!(
            super::fits(&s.needs, &box_li, &li_reserved, true),
            "{id} fits beside the LI exclusive"
        );
        li_reserved.cores += 5.0;
    }
    assert!(
        !super::fits(&s6.needs, &box_li, &li_reserved, true),
        "25 lent cores is the ceiling — never 30"
    );
}

#[test]
fn i139_li_exclusive_lends_and_shared_flows_beside_it() {
    // An LI exclusive runs; two shared jobs queue: BOTH start (lending).
    let running = [li_job("li", 5.0)];
    let queue = [job("a", Lane::Shared, 5.0), job("b", Lane::Shared, 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a", "b"],
        "lending: shared flows beside a load-invariant exclusive"
    );
}

#[test]
fn i139_plain_exclusive_still_drains_everything() {
    let running = [job("x0", Lane::Exclusive, 5.0)];
    let queue = [job("a", Lane::Shared, 5.0)];
    assert!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "the timing contract is verbatim: a plain exclusive drains the box"
    );
}

// ── Owner decree 2026-12-17: utilization is the default ─────────────
//
// The amo panel ran ONE plain exclusive (sprint520, 5c) on a 30-core box
// with 6 queued jobs and load 5.5/30 for its whole 2h30m cell, then the
// queued plain exclusives (1h cleanup, 4h bench) would have re-frozen it —
// one 5-core job at a time for ~8h, 25 cores idle. The owner's policy:
// exclusives take a seat (~5c), shared fills the rest, and ONLY an
// explicitly `--isolated` booking gets the full-drain timing contract.
// `isolated` is the old plain-exclusive semantics; absent = lending.

/// Fixture: the old "plain" exclusive record — pre-flip (`isolated: None`).
/// Its meaning is POSITIONAL: running it decodes isolated (grandfathered
/// silence), queued it decodes lending (the owner's flip).
fn ex_job(id: &str, cores: f64) -> JobSpec {
    job(id, Lane::Exclusive, cores)
}

/// Fixture: a post-flip LENDING exclusive booking (`rig run --exclusive`,
/// no --isolated): the record writes `Some(false)` explicitly.
fn lend_job(id: &str, cores: f64) -> JobSpec {
    let mut spec = job(id, Lane::Exclusive, cores);
    spec.isolated = Some(false);
    spec
}

/// Fixture: an explicitly isolated exclusive (the verbatim timing
/// contract: full drain, empty-box start, never thread-capped).
fn isolated_job(id: &str, cores: f64) -> JobSpec {
    let mut spec = job(id, Lane::Exclusive, cores);
    spec.isolated = Some(true);
    spec
}

#[test]
fn utilization_a_non_isolated_exclusive_lends_the_box() {
    // The sprint520 shape, post-flip: a lending exclusive runs at its 5c
    // seat; the shared queue must FILL the idle cores beside it.
    let running = [lend_job("x0", 5.0)];
    let queue = [job("a", Lane::Shared, 5.0), job("b", Lane::Shared, 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a", "b"],
        "a lending exclusive lends: shared fills the idle cores"
    );
}

#[test]
fn utilization_grandfathered_running_plain_exclusive_keeps_silence() {
    // A RUNNING pre-flip record (isolated: None, not LI) is grandfathered
    // isolated: the silence it booked at submit survives the binary swap.
    // Queued work waits; nothing starts beside it.
    let running = [ex_job("x0", 5.0)];
    let queue = [job("a", Lane::Shared, 5.0)];
    assert!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "a pre-flip running exclusive keeps its booked silence"
    );
    // A legacy LI record keeps lending too (it booked lending at submit).
    let running = [li_job("li0", 5.0)];
    assert_eq!(
        admit(
            &[job("a", Lane::Shared, 5.0)],
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a"],
        "a legacy LI running seat keeps lending"
    );
}

#[test]
fn utilization_a_queued_pre_flip_exclusive_arms_no_drain() {
    // The owner's flip applied to already-queued records: a QUEUED pre-flip
    // exclusive (isolated: None) decodes lending — it starts WITH the
    // shared queue on an idle box (no drain, no freeze) and holds the lane
    // against the next exclusive.
    let queue = [
        ex_job("x1", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
        est(job("short", Lane::Shared, 5.0), 600),
    ];
    assert_eq!(
        admit(&queue, &[], &capacity(30.0, 0.0), true, true, &NO_QUOTAS),
        vec!["x1", "long", "short"],
        "a queued pre-flip exclusive arms no drain: the box fills beside it"
    );
    // Exclusive seats (owner 2026-12-17): lending exclusives co-start up to
    // the seat cap in one walk; the seat count includes this walk's starts.
    let queue = [
        ex_job("x1", 5.0),
        ex_job("x2", 5.0),
        ex_job("x3", 5.0),
        ex_job("x4", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
    ];
    assert_eq!(
        admit(&queue, &[], &capacity(30.0, 0.0), true, true, &NO_QUOTAS),
        vec!["x1", "x2", "x3", "long"],
        "three lending exclusives admit per walk; the fourth waits; shared keeps flowing"
    );
}

#[test]
fn utilization_an_isolated_exclusive_keeps_the_full_drain() {
    // The explicit opt-out: the old verbatim timing contract, byte for
    // byte — freeze while running, empty-box start, drain behind.
    let running = [isolated_job("x0", 5.0)];
    let queue = [job("a", Lane::Shared, 5.0)];
    assert!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "an isolated exclusive freezes the box while it runs"
    );
    let queue = [
        isolated_job("x1", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
        est(job("short", Lane::Shared, 5.0), 600),
    ];
    // The isolated exclusive starts on a quiet EMPTY box (its contract).
    assert_eq!(
        admit(&queue, &[], &capacity(30.0, 0.0), true, true, &NO_QUOTAS),
        vec!["x1"],
        "an isolated queued exclusive takes the quiet empty box; everything behind waits"
    );
    // With the lane held, it cannot start: the drain holds long Shared
    // behind it, the short backfill wave stays armed.
    let running = [li_job("li", 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["short"],
        "an isolated queued exclusive drains long shared behind it"
    );
}

#[test]
fn utilization_load_invariant_remains_a_lending_alias() {
    // Compat: an old --load-invariant record decodes lending, same as the
    // new explicit Some(false) default.
    let running = [li_job("li", 5.0)];
    let queue = [job("a", Lane::Shared, 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a"]
    );
}

#[test]
fn utilization_lending_exclusives_fill_their_seats() {
    // The amo panel shape (owner 2026-12-17): one lending exclusive running
    // must not hold the next — lending seats lend to each other — up to the
    // per-rig exclusive seat cap, while shared fills beside them.
    let running = [lend_job("x0", 5.0)];
    let queue = [
        ex_job("x1", 5.0),
        ex_job("x2", 5.0),
        job("a", Lane::Shared, 5.0),
        job("b", Lane::Shared, 5.0),
    ];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["x1", "x2", "a", "b"],
        "two more lending seats fill (3 total) and shared fills the rest"
    );
    // At the cap the next lending exclusive waits; shared still flows.
    let running = [
        lend_job("x0", 5.0),
        lend_job("x1", 5.0),
        lend_job("x2", 5.0),
    ];
    let queue = [ex_job("x3", 5.0), job("a", Lane::Shared, 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a"],
        "the fourth lending exclusive waits for a seat; shared still flows"
    );
    // A rig configured to one seat keeps the old concurrency-1 lane.
    let mut policy = AdmitPolicy::default();
    policy.max_exclusive_seats = 1;
    let running = [lend_job("x0", 5.0)];
    let queue = [ex_job("x1", 5.0), job("a", Lane::Shared, 5.0)];
    assert_eq!(
        admit_with(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS,
            &policy,
        ),
        vec!["a"],
    );
    // An isolated exclusive is never a lending seat: it still needs the
    // empty box, and while it runs nothing starts.
    let running = [isolated_job("iso", 5.0)];
    assert!(
        admit(
            &[ex_job("x1", 5.0)],
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty()
    );
}

#[test]
fn drain_horizon_backfills_jobs_that_finish_before_the_running_set() {
    // The amo panel 2026-12-17: an urgent 1h shared job just started, an
    // isolated 8m exclusive heads the queue, a 15m shared job sat queued
    // behind it with 25 idle cores. The 15m job finishes before the
    // urgent one does, so it cannot delay the isolated start: it backfills.
    let running = [est(job("urgent", Lane::Shared, 5.0), 3600)];
    let queue = [
        est(isolated_job("iso", 4.0), 480),
        est(job("short", Lane::Shared, 5.0), 900),
        est(job("long", Lane::Shared, 5.0), 7200),
        job("unestimated", Lane::Shared, 5.0),
        est(ex_job("lend", 5.0), 1800),
        est(ex_job("lend_long", 5.0), 9000),
    ];
    let mut policy = AdmitPolicy::default();
    policy.drain_horizon_secs = drain_horizon([(Some(3600), 0)]);
    assert_eq!(policy.drain_horizon_secs, Some(3600));
    assert_eq!(
        admit_with(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS,
            &policy,
        ),
        vec!["short", "lend"],
        "only declared estimates inside the horizon backfill; long and un-estimated hold"
    );
    // Late in the running job's life the horizon shrinks: the 15m job no
    // longer fits inside the remaining 10 minutes.
    policy.drain_horizon_secs = drain_horizon([(Some(3600), 3000)]);
    assert!(
        admit_with(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS,
            &policy,
        )
        .is_empty()
    );
    // An over-estimate running job ends at an unknown time, not now: it
    // keeps the overrun floor so short backfills still flow (amo
    // 2026-12-18: one overrun 45 s job froze 14 queued jobs).
    assert_eq!(
        drain_horizon([(Some(600), 900)]),
        Some(DRAIN_OVERRUN_HORIZON_SECS)
    );
    assert_eq!(drain_horizon([(Some(600), 0), (None, 0)]), Some(3600));
    assert_eq!(drain_horizon(std::iter::empty()), None);
}

/// The queued→running transition the round-2 verdict caught: a queued
/// pre-flip exclusive (`isolated: None`) is ADMITTED as lending, but its
/// running record must be STAMPED `Some(false)` at `execute_job` —
/// otherwise `lends_running` grandfathers the `None` as isolated and the
/// box re-freezes behind the very job the scheduler just admitted
/// co-tenants beside.
#[cfg(unix)]
#[test]
fn utilization_starting_job_stamps_isolation_false_on_a_pre_flip_spec() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut spec = ex_job("01sta000000000000000000000000001", 0.0);
    spec.argv = vec!["true".into()];
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    write_json(&running.join(format!("{}.starting", spec.id)), &spec).unwrap();
    room.execute_job(&spec.id).unwrap();
    let record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(
        record.spec.isolated,
        Some(false),
        "the queued pre-flip exclusive starts as a STAMPED lending seat"
    );
    // With the stamp landed, admit lends beside the now-running record —
    // the round-2 failure mode (re-freeze) is gone.
    assert_eq!(
        admit(
            &[job("a", Lane::Shared, 5.0)],
            std::slice::from_ref(&record.spec),
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["a"],
        "shared admits beside the stamped lending seat"
    );
    // And an ISOLATED booking keeps its contract through the transition:
    // the stamp never overwrites an explicit value.
    let mut iso = isolated_job("01sta000000000000000000000000002", 0.0);
    iso.argv = vec!["true".into()];
    write_json(&running.join(format!("{}.starting", iso.id)), &iso).unwrap();
    room.execute_job(&iso.id).unwrap();
    let iso_record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", iso.id)),
    )
    .unwrap();
    assert_eq!(iso_record.spec.isolated, Some(true));
    assert!(
        admit(
            &[job("b", Lane::Shared, 5.0)],
            std::slice::from_ref(&iso_record.spec),
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "an isolated booking still freezes the box while it runs"
    );
}

#[test]
fn i139_li_starts_into_the_reserve_beside_shared_and_waits_when_beyond() {
    // Shared packed to 25 of 30; a 5-core LI exclusive starts (the reserve
    // is its to consume); a 10-core one waits (only 5 free).
    let running = [
        job("s1", Lane::Shared, 5.0),
        job("s2", Lane::Shared, 5.0),
        job("s3", Lane::Shared, 5.0),
        job("s4", Lane::Shared, 5.0),
        job("s5", Lane::Shared, 5.0),
    ];
    let queue = [li_job("li5", 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["li5"],
        "the LI seat starts into the reserve without a drain"
    );
    let queue = [li_job("li10", 10.0)];
    assert!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "an ask beyond the free slice waits for a shared job to finish"
    );
}

#[test]
fn i139_plain_head_stops_long_shared_and_keeps_short_backfill() {
    // Lane held by an LI exclusive; an ISOLATED exclusive heads the queue:
    // long shared stops, short estimated shared still flows (the T7(c)
    // backfill wave is kept — round-3 amendment), nothing is killed.
    let running = [li_job("li", 5.0)];
    let queue = [
        isolated_job("x", 5.0), // isolated head
        est(job("long", Lane::Shared, 5.0), 7200),
        est(job("short", Lane::Shared, 5.0), 600),
    ];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["short"],
        "drain: long stops, short backfill flows"
    );
}

#[test]
fn i139_li_queued_keeps_lending_flowing() {
    // Lane held by an LI exclusive; the queued head is ALSO LI: it takes a
    // free exclusive seat, no drain — the long shared job behind it starts (round-3: the old `break`
    // stalled lending behind a waiting seat).
    let running = [li_job("li1", 5.0)];
    let queue = [
        li_job("li2", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
    ];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["li2", "long"],
        "an LI queue head takes a free exclusive seat and does not trigger the drain"
    );
}

#[test]
fn i139_shared_ahead_of_a_queued_exclusive_still_starts() {
    // Post-flip: the queued pre-flip exclusive decodes LENDING, so the box
    // fills — the shared job ahead starts AND the exclusive admits beside
    // it (it held the lane only against the NEXT exclusive).
    let queue = [job("s", Lane::Shared, 5.0), job("x", Lane::Exclusive, 5.0)];
    assert_eq!(
        admit(&queue, &[], &capacity(30.0, 0.0), true, true, &NO_QUOTAS),
        vec!["s", "x"],
        "no drain: the shared job starts and the lending exclusive fills beside it"
    );
}

#[test]
fn i139_drain_arms_at_the_next_admissible_plain_exclusive() {
    // Post-flip this pins the ISOLATED drain: the queued isolated exclusive
    // (Some(true)) holds long Shared behind it; a short one backfills. The
    // pre-flip plain shape (isolated: None) now decodes lending when queued
    // — see `utilization_a_queued_pre_flip_exclusive_arms_no_drain`.
    let running = [li_job("li", 5.0)];
    let queue = [
        est(job("ahead", Lane::Shared, 5.0), 7200),
        isolated_job("x", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
        est(job("short", Lane::Shared, 5.0), 600),
    ];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["ahead", "short"],
        "drain holds only the long Shared behind the isolated exclusive"
    );
    // An LI exclusive in the same position arms no drain.
    let queue = [
        li_job("li2", 5.0),
        est(job("long", Lane::Shared, 5.0), 7200),
    ];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["li2", "long"]
    );
}

#[test]
fn i139_drain_reason_names_the_isolated_exclusive_and_held_count() {
    let mut li = line("li", "Exclusive", Some(600));
    li.load_invariant = true;
    let mut iso = line("01xyz000", "Exclusive", Some(600));
    iso.isolated = Some(true);
    let queue = [
        li,
        iso,
        line("long", "Shared", Some(7200)),
        line("unest", "Shared", None),
        line("short", "Shared", Some(600)),
    ];
    let reason = super::drain_reason(&queue, 2, true).unwrap();
    assert!(
        reason.contains("isolated exclusive 01xyz000") || reason.contains("01xyz000"),
        "{reason}"
    );
    assert!(reason.contains("2 running job(s)"), "{reason}");
    assert!(reason.contains("2 long Shared job(s)"), "{reason}");
    assert!(
        super::drain_reason(&queue, 0, true).is_none(),
        "nothing runs"
    );
    assert!(
        super::drain_reason(&queue[..1], 1, true).is_none(),
        "an LI exclusive arms no drain"
    );
}

#[test]
fn i139_seat_reclass_round_trip_and_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut spec = job("q-seat", Lane::Shared, 5.0);
    spec.submitted_at = "2026-12-15T01:00:00+00:00".into();
    let path = room.jobs_dir("queue").join("q-seat.json");
    write_json(&path, &spec).unwrap();
    let read = || -> JobSpec { read_json(&path).unwrap() };
    let seats = |seats: SeatReclass| room.set_job("q-seat", None, None, &seats);

    let verdict = seats(SeatReclass {
        cores: Some(1.0),
        mem_gb: Some(4.0),
        ..SeatReclass::default()
    })
    .unwrap();
    assert!(verdict.contains("Shared 1c"), "{verdict}");
    assert_eq!((read().needs.cores, read().needs.mem_gb), (1.0, 4.0));

    // Wrong-lane declarations refuse and leave the spec untouched.
    let before = read();
    assert!(
        seats(SeatReclass {
            load_invariant: Some(true),
            ..SeatReclass::default()
        })
        .is_err()
    );
    assert!(
        seats(SeatReclass {
            gpu_serial: Some(true),
            ..SeatReclass::default()
        })
        .is_err(),
        "gpu-serial needs an explicit --gpu-mem ask"
    );
    assert!(
        seats(SeatReclass {
            cores: Some(100_000.0),
            ..SeatReclass::default()
        })
        .is_err(),
        "a reclass past the reserve refuses like the submit does"
    );
    assert_eq!(read().needs.cores, before.needs.cores);
    assert_eq!(read().load_invariant, before.load_invariant);

    // Lane move to Exclusive + LI, then back to Shared drops the LI flag.
    seats(SeatReclass {
        lane: Some(Lane::Exclusive),
        load_invariant: Some(true),
        ..SeatReclass::default()
    })
    .unwrap();
    assert_eq!(
        (read().lane, read().load_invariant),
        (Lane::Exclusive, true)
    );
    seats(SeatReclass {
        lane: Some(Lane::Shared),
        ..SeatReclass::default()
    })
    .unwrap();
    assert_eq!((read().lane, read().load_invariant), (Lane::Shared, false));
    assert!(seats(SeatReclass::default()).is_err(), "nothing to set");
}

#[test]
fn i139_remote_set_wire_forwards_only_the_set_seat_flags() {
    // An estimate-only `rig set` adds nothing a pre-139 target cannot parse.
    assert!(SeatReclass::default().flags().is_empty());
    assert!(SeatReclass::default().is_empty());
    let full = SeatReclass {
        cores: Some(3.0),
        mem_gb: Some(2.5),
        lane: Some(Lane::Exclusive),
        load_invariant: Some(true),
        isolated: Some(true),
        gpu_serial: Some(true),
    };
    assert_eq!(
        full.flags(),
        [
            "--cores",
            "3",
            "--mem",
            "2.5",
            "--exclusive",
            "--load-invariant",
            "--isolated",
            "--gpu-serial"
        ]
    );
    let shared = SeatReclass {
        lane: Some(Lane::Shared),
        ..SeatReclass::default()
    };
    assert_eq!(shared.flags(), ["--shared"]);
}

#[test]
fn i139_misclassification_hint_fires_only_for_idle_seat_holders() {
    use super::{MISCLASSIFICATION_AFTER, misclassification_hint};
    let hour = MISCLASSIFICATION_AFTER;
    let young = hour - Duration::from_secs(1);
    let exclusive = job("01excl00", Lane::Exclusive, 5.0);
    let hint = misclassification_hint(&exclusive, hour, Some(10.0)).unwrap();
    assert!(hint.contains("01excl00"), "{hint}");
    assert!(hint.contains("--load-invariant"), "{hint}");
    assert!(
        hint.contains("CPU-only"),
        "the GPU blind spot is disclosed: {hint}"
    );
    assert!(misclassification_hint(&exclusive, young, Some(10.0)).is_none());
    assert!(misclassification_hint(&exclusive, hour, Some(80.0)).is_none());
    assert!(
        misclassification_hint(&exclusive, hour, None).is_none(),
        "no samples, no judgement"
    );
    let li = li_job("01li0000", 5.0);
    let hint = misclassification_hint(&li, hour, Some(10.0)).unwrap();
    assert!(hint.contains("book --shared"), "{hint}");
    let mut gpu = job("01gpu000", Lane::Shared, 5.0);
    gpu.gpu_serial = true;
    let hint = misclassification_hint(&gpu, hour, Some(10.0)).unwrap();
    assert!(hint.contains("--gpu-serial"), "{hint}");
    let shared = job("01shr000", Lane::Shared, 5.0);
    assert!(
        misclassification_hint(&shared, hour, Some(1.0)).is_none(),
        "plain Shared holds no seat to mis-classify"
    );
}

#[test]
fn i139_gpu_serial_serializes_while_shared_flows() {
    let mut g1 = job("g1", Lane::Shared, 5.0);
    g1.gpu_serial = true;
    g1.needs.gpu_mem_gb = 16.0;
    let mut g2 = job("g2", Lane::Shared, 5.0);
    g2.gpu_serial = true;
    g2.needs.gpu_mem_gb = 16.0;
    let mut plain = capacity(30.0, 0.0);
    plain.gpu_free_gb = Some(64.0);
    let running = [g1];
    let queue = [g2.clone(), job("s", Lane::Shared, 5.0)];
    assert_eq!(
        admit(&queue, &running, &plain, true, true, &NO_QUOTAS),
        vec!["s"],
        "exactly one gpu-serial seat at a time; shared CPU flows beside it"
    );
    let queue = [g2];
    assert_eq!(
        admit(&queue, &running, &plain, true, true, &NO_QUOTAS).is_empty(),
        true,
        "the second gpu-serial job waits"
    );
}

#[test]
fn i139_seat_cap_bounds_the_shared_pool() {
    let queue = [
        job("a", Lane::Shared, 5.0),
        job("b", Lane::Shared, 5.0),
        job("c", Lane::Shared, 5.0),
    ];
    let mut policy = AdmitPolicy::default();
    policy.max_shared_seats = 2;
    let started = admit_with(
        &queue,
        &[],
        &capacity(30.0, 0.0),
        true,
        true,
        &NO_QUOTAS,
        &policy,
    );
    assert_eq!(started.len(), 2, "the third five-core ask waits for a seat");
}

#[test]
fn i139_thread_caps_lane_scoped_and_submitter_vars_win() {
    use super::thread_caps_for;
    // Shared: capped.
    let shared = job("s", Lane::Shared, 5.0);
    let caps = thread_caps_for(&shared).expect("shared is capped");
    assert_eq!(caps.get("RAYON_NUM_THREADS").map(String::as_str), Some("5"));
    assert_eq!(caps.get("MAKEFLAGS").map(String::as_str), Some("-j5"));
    assert!(
        caps.contains_key("VECLIB_MAXIMUM_THREADS"),
        "accelerate is covered"
    );
    // ISOLATED exclusive: NEVER capped (the timing cell keeps its defaults,
    // verbatim — including the old no-caps behavior).
    let mut iso = job("x", Lane::Exclusive, 5.0);
    iso.isolated = Some(true);
    assert!(thread_caps_for(&iso).is_none());
    // A PRE-FLIP record (isolated: None) at spawn time is a LENDING seat —
    // capped (it co-tenants under the flipped default, so the cap is the
    // poison-prevention).
    let preflip = job("x0", Lane::Exclusive, 5.0);
    assert!(thread_caps_for(&preflip).is_some());
    // Explicit lending exclusive: capped (it co-tenants, so the cap is the
    // point).
    assert!(thread_caps_for(&lend_job("lx", 5.0)).is_some());
    // Legacy LI exclusive: capped (unchanged).
    assert!(thread_caps_for(&li_job("li", 5.0)).is_some());
    // Opt-out.
    let mut off = job("s2", Lane::Shared, 5.0);
    off.no_cap = true;
    assert!(thread_caps_for(&off).is_none());
    // Submitter-set vars win.
    let mut own = job("s3", Lane::Shared, 5.0);
    own.env.insert("RAYON_NUM_THREADS".into(), "2".into());
    let caps = thread_caps_for(&own).expect("the other vars still inject");
    assert!(
        !caps.contains_key("RAYON_NUM_THREADS"),
        "a submitter-set var is never overridden"
    );
    // Fractional ask floors to a whole thread count.
    let mut frac = job("s4", Lane::Shared, 2.5);
    frac.needs.cores = 2.5;
    let caps = thread_caps_for(&frac).expect("fractional asks still cap");
    assert_eq!(caps.get("CARGO_BUILD_JOBS").map(String::as_str), Some("2"));
}

#[test]
fn i139_servability_refuses_an_ask_beyond_the_reserve() {
    use super::reserve_servability_refusal;
    // 30-core rig, reserve 5: 26 cores can never pack → refuse.
    assert!(reserve_servability_refusal(30, 26.0, Lane::Shared, false).is_some());
    // 25 fits exactly.
    assert!(reserve_servability_refusal(30, 25.0, Lane::Shared, false).is_none());
    // A plain exclusive is exempt (seat math does not bind it).
    assert!(reserve_servability_refusal(30, 26.0, Lane::Exclusive, false).is_none());
    // An LI exclusive IS seat-bound.
    assert!(reserve_servability_refusal(30, 26.0, Lane::Exclusive, true).is_some());
    // Small rig: the reserve scales down (2-core rig keeps 0.4).
    assert!(reserve_servability_refusal(2, 1.6, Lane::Shared, false).is_none());
    assert!(reserve_servability_refusal(2, 2.0, Lane::Shared, false).is_some());
}

#[test]
fn i139_old_specs_still_decode() {
    // The serde-default law: a spec JSON written before issue 139 decodes
    // with the new fields false — the plain-exclusive reading.
    let old = r#"{
        "id": "01old", "lane": "exclusive", "title": "t", "argv": ["true"],
        "submitted_at": "2026-12-15T00:00:00+00:00"
    }"#;
    let spec: JobSpec = serde_json::from_str(old).expect("old spec decodes");
    assert!(!spec.load_invariant);
    assert!(!spec.gpu_serial);
    assert!(!spec.no_cap);
}

fn capacity(cores: f64, load: f64) -> Capacity {
    Capacity {
        cores,
        load1: Some(load),
        mem_free_gb: Some(64.0),
        gpu_free_gb: None,
    }
}

#[test]
fn shared_jobs_admit_by_resources_and_backfill() {
    let queue = [
        job("a", Lane::Shared, 8.0),
        job("b", Lane::Shared, 20.0),
        job("c", Lane::Shared, 2.0),
    ];
    // 16 cores, load 2, the issue-139 reserve (min(5, 20%) = 3.2): a (8)
    // fits (8 <= 16 - 3.2 - 2), b (20) cannot, c (2) fits (2 <= 2.8).
    assert_eq!(
        admit(&queue, &[], &capacity(16.0, 2.0), false, true, &NO_QUOTAS),
        vec!["a", "c"]
    );
    // Declared reservations count even before the load shows them: r(9)
    // leaves 16 - 3.2 - 9 = 3.8 packable — the big ask refuses, the small
    // one starts.
    let running = [job("r", Lane::Shared, 9.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(16.0, 0.0),
            false,
            true,
            &NO_QUOTAS
        ),
        vec!["c"]
    );
}

#[test]
fn exclusive_waits_for_an_empty_quiet_cooled_rig_and_blocks_the_line() {
    // The ISOLATED contract (the verbatim old plain-exclusive rule). The
    // lending default is pinned separately in the utilization_* tests.
    let queue = [isolated_job("x", 1.0), job("s", Lane::Shared, 1.0)];
    let idle = capacity(16.0, 0.0);
    assert_eq!(admit(&queue, &[], &idle, true, true, &NO_QUOTAS), vec!["x"]);
    assert!(
        admit(&queue, &[], &idle, false, true, &NO_QUOTAS).is_empty(),
        "not quiet: nothing starts, not even the shared job behind it"
    );
    assert!(
        admit(&queue, &[], &idle, true, false, &NO_QUOTAS).is_empty(),
        "still cooling down"
    );
    let running = [job("r", Lane::Shared, 1.0)];
    assert!(
        admit(&queue, &running, &idle, true, true, &NO_QUOTAS).is_empty(),
        "waits for running jobs to drain"
    );
    // A shared job AHEAD of the isolated one may still start.
    let queue = [job("s", Lane::Shared, 1.0), isolated_job("x", 1.0)];
    assert_eq!(admit(&queue, &[], &idle, true, true, &NO_QUOTAS), vec!["s"]);
    // While an ISOLATED exclusive job runs, nothing else does.
    let running = [isolated_job("x0", 1.0)];
    assert!(
        admit(
            &[job("s", Lane::Shared, 1.0)],
            &running,
            &idle,
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty()
    );
}

#[test]
fn gpu_free_falls_back_to_unified_memory_on_macos() {
    let nvidia = [crate::rig::Gpu {
        name: "RTX".into(),
        util_pct: 0.0,
        mem_used_gb: 4.0,
        mem_total_gb: 24.0,
    }];
    // Discrete GPU wins over the unified-memory number.
    assert_eq!(
        crate::rig::gpu_free_from(&nvidia, true, Some(77.0)),
        Some(20.0)
    );
    // macOS with no discrete GPU: free RAM IS free GPU (issue 079).
    assert_eq!(crate::rig::gpu_free_from(&[], true, Some(77.0)), Some(77.0));
    assert_eq!(crate::rig::gpu_free_from(&[], true, None), None);
    // Not macOS, no discrete GPU: None (the silent-wait class the
    // enqueue refusal covers).
    assert_eq!(crate::rig::gpu_free_from(&[], false, Some(77.0)), None);
    assert_eq!(
        crate::rig::gpu_free_from(&nvidia, false, Some(77.0)),
        Some(20.0)
    );
}

#[test]
fn gpu_ask_against_an_incapable_rig_refuses_at_enqueue() {
    // The measured incident: `--gpu-mem 12` queued 5 h on a quiet rig.
    assert!(ensure_gpu_ask_servable(12.0, false).is_err());
    // Capable rigs (macOS unified memory, nvidia-smi) accept it.
    assert!(ensure_gpu_ask_servable(12.0, true).is_ok());
    // No ask: never refused, capable or not.
    assert!(ensure_gpu_ask_servable(0.0, false).is_ok());
    let error = format!("{}", ensure_gpu_ask_servable(12.0, false).unwrap_err());
    assert!(error.contains("--gpu-mem"), "{error}");
}

#[test]
fn blocking_axis_names_cores_memory_then_gpu() {
    let mut gpu_job = job("g", Lane::Shared, 1.0);
    gpu_job.needs.gpu_mem_gb = 10.0;
    gpu_job.needs.mem_gb = 4.0;
    // GPU ask vs None reads gpu-memory only when cores/memory pass.
    assert_eq!(
        blocking_axis(
            &gpu_job.needs,
            &capacity(16.0, 0.0),
            &Needs::default(),
            false
        ),
        Some("gpu-memory")
    );
    // Cores blocks first.
    assert_eq!(
        blocking_axis(
            &gpu_job.needs,
            &capacity(16.0, 16.0),
            &Needs::default(),
            false
        ),
        Some("cores")
    );
    // Memory blocks before GPU.
    let mut tight = capacity(16.0, 0.0);
    tight.mem_free_gb = Some(2.0);
    assert_eq!(
        blocking_axis(&gpu_job.needs, &tight, &Needs::default(), false),
        Some("memory")
    );
    // Everything passing: no axis.
    let mut fine = capacity(16.0, 0.0);
    fine.gpu_free_gb = Some(20.0);
    assert_eq!(
        blocking_axis(&gpu_job.needs, &fine, &Needs::default(), false),
        None
    );
    // Reserved GPU on the running set narrows the free band.
    let reserved = Needs {
        gpu_mem_gb: 15.0,
        ..Needs::default()
    };
    assert_eq!(
        blocking_axis(&gpu_job.needs, &fine, &reserved, false),
        Some("gpu-memory")
    );
}

#[test]
fn gpu_jobs_need_free_gpu_memory() {
    let mut gpu_job = job("g", Lane::Shared, 1.0);
    gpu_job.needs.gpu_mem_gb = 10.0;
    let mut capacity = capacity(16.0, 0.0);
    assert!(
        !fits(&gpu_job.needs, &capacity, &Needs::default(), false),
        "no GPU"
    );
    capacity.gpu_free_gb = Some(20.0);
    assert!(fits(&gpu_job.needs, &capacity, &Needs::default(), false));
    let reserved = Needs {
        gpu_mem_gb: 15.0,
        ..Needs::default()
    };
    assert!(!fits(&gpu_job.needs, &capacity, &reserved, false));
}

#[test]
fn durations_parse() {
    assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
    assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
    assert_eq!(parse_duration("1d2h").unwrap(), Duration::from_secs(93_600));
    assert!(parse_duration("5").is_err());
    assert!(parse_duration("5w").is_err());
    assert!(parse_duration("1h30").is_err());
    assert!(parse_duration("1hm").is_err());
}

#[test]
fn secs_format_round_trips_through_parse_duration() {
    for secs in [
        45,
        60,
        1_800,
        3_600,
        5_400,
        7_200,
        15_600,
        86_400,
        93_661,
        3 * TIER_DAYS_SECS,
    ] {
        assert_eq!(parse_duration(&format_secs(secs)).unwrap().as_secs(), secs);
    }
    assert_eq!(format_secs(45), "45s");
    assert_eq!(format_secs(1_800), "30m");
    assert_eq!(format_secs(7_200), "2h");
    assert_eq!(format_secs(5_400), "1h30m");
    assert_eq!(format_secs(15_600), "4h20m");
    assert_eq!(format_secs(93_661), "1d2h1m1s");
    assert_eq!(format_secs(3 * TIER_DAYS_SECS), "3d");
}

#[test]
fn tiers_map_from_estimates() {
    assert_eq!(job_tier(None), JobTier::Hours);
    assert_eq!(job_tier(Some(0)), JobTier::Minutes);
    assert_eq!(job_tier(Some(59)), JobTier::Minutes);
    assert_eq!(job_tier(Some(60)), JobTier::Hours);
    assert_eq!(job_tier(Some(86_399)), JobTier::Hours);
    assert_eq!(job_tier(Some(86_400)), JobTier::Days);
}

#[test]
fn queue_sorts_urgent_first_then_tier_then_shortest() {
    let estimated = |id: &str, lane: Lane, est_secs: u64, submitted_at: &str| {
        let mut job = job(id, lane, 1.0);
        job.est_secs = Some(est_secs);
        job.submitted_at = submitted_at.into();
        job
    };
    let mut queue = vec![
        estimated("old-days", Lane::Exclusive, 3 * TIER_DAYS_SECS, "t1"),
        estimated("probe", Lane::Exclusive, 45, "t2"),
        estimated("canary", Lane::Exclusive, 30 * 60, "t3"),
        job("unknown", Lane::Shared, 1.0),
        estimated("sweep", Lane::Shared, 15 * 60, "t5"),
    ];
    queue[3].submitted_at = "t4".into();
    sort_queue(&mut queue);
    let ids: Vec<&str> = queue.iter().map(|job| job.id.as_str()).collect();
    // Minutes tier first, then the hour tier shortest-first (an
    // un-estimated job counts as a 1 h placeholder), days last — even
    // though the days job was submitted first.
    assert_eq!(ids, ["probe", "sweep", "canary", "unknown", "old-days"]);
}

#[test]
fn urgent_jobs_jump_every_tier_and_stay_fifo() {
    let mut queue = vec![
        {
            let mut job = job("days", Lane::Exclusive, 1.0);
            job.est_secs = Some(5 * TIER_DAYS_SECS);
            job.submitted_at = "t1".into();
            job
        },
        {
            let mut job = job("probe", Lane::Exclusive, 1.0);
            job.est_secs = Some(10);
            job.submitted_at = "t2".into();
            job
        },
        {
            let mut job = job("u1", Lane::Exclusive, 1.0);
            job.urgent = true;
            job.submitted_at = "t3".into();
            job
        },
        {
            let mut job = job("u2", Lane::Shared, 1.0);
            job.urgent = true;
            job.est_secs = Some(1);
            job.submitted_at = "t4".into();
            job
        },
    ];
    sort_queue(&mut queue);
    let ids: Vec<&str> = queue.iter().map(|job| job.id.as_str()).collect();
    // Urgents run FIFO by submission (u2's tiny estimate is ignored —
    // the human approval already ranked them); everything else keeps
    // the tier order behind them.
    assert_eq!(ids, ["u1", "u2", "probe", "days"]);
}

#[test]
fn set_job_est_retiers_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut early = job("q-early", Lane::Exclusive, 1.0);
    early.est_secs = Some(30 * 60);
    early.submitted_at = "2026-11-12T01:00:00+00:00".into();
    let mut late = job("q-late", Lane::Shared, 1.0);
    late.est_secs = Some(6 * 3600);
    late.submitted_at = "2026-11-12T02:00:00+00:00".into();
    for spec in [&early, &late] {
        write_json(
            &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
            spec,
        )
        .unwrap();
    }
    // A 45 s estimate plus the urgent jump puts the hour-old last job
    // first — without touching its id, key, or notify.
    let verdict = room.set_job_est("q-late", Some(45), Some(true)).unwrap();
    assert!(verdict.contains("#1 of 2"), "{verdict}");
    let spec: JobSpec = read_json(&room.jobs_dir("queue").join("q-late.json")).unwrap();
    assert_eq!(spec.est_secs, Some(45));
    assert!(spec.urgent);
    assert_eq!(spec.submitted_at, "2026-11-12T02:00:00+00:00");
    // Unknown id and no-op set are refused.
    assert!(room.set_job_est("nope", Some(45), None).is_err());
    assert!(room.set_job_est("q-late", None, None).is_err());
}

#[test]
fn job_lines_decode_from_pre_structured_probes() {
    // Probes from older builds carry only `id` and `text`.
    let line: JobLine =
        serde_json::from_str(r#"{"id":"j1","text":"j1e80 Exclusive 5 min · bench · for a@m3"}"#)
            .unwrap();
    assert_eq!(line.title, None);
    assert_eq!(line.lane, None);
    assert_eq!(line.position, None);
    assert_eq!(line.minutes, None);
    assert_eq!(line.notify, None);
    assert_eq!(line.poisoned, 0);
    // Newer probes carry the structured fields alongside `text`.
    let line: JobLine = serde_json::from_str(
        r#"{"id":"j1","text":"j1e80 Exclusive 5 min · bench · for a@m3",
            "title":"bench","lane":"Exclusive","minutes":5,
            "notify":"a@m3","poisoned":2}"#,
    )
    .unwrap();
    assert_eq!(line.title.as_deref(), Some("bench"));
    assert_eq!(line.lane.as_deref(), Some("Exclusive"));
    assert_eq!(line.minutes, Some(5));
    assert_eq!(line.notify.as_deref(), Some("a@m3"));
    assert_eq!(line.poisoned, 2);
}

#[test]
fn job_keys_dedupe_and_subscribe() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let first = KeyClaim {
        key: "bench:riir-ai@abc:prefill".into(),
        rig: "bmo".into(),
        id: "j1".into(),
        notify: Some("a@m3".into()),
        tenant: None,
    };
    assert_eq!(room.claim_key(&first).unwrap(), KeyOutcome::Claimed);
    let second = KeyClaim {
        rig: "4090".into(),
        id: "j2".into(),
        notify: Some("b@amo".into()),
        ..first.clone()
    };
    assert_eq!(
        room.claim_key(&second).unwrap(),
        KeyOutcome::Duplicate {
            rig: "bmo".into(),
            id: "j1".into()
        }
    );
    let record: KeyRecord = read_json(
        &dir.path()
            .join("jobs/keys")
            .join(format!("{}.json", key_file_name(&first.key))),
    )
    .unwrap();
    assert_eq!(record.subscribers, vec!["b@amo".to_string()]);
    room.release_key(&first.key, "done").unwrap();
    assert_eq!(
        room.claim_key(&second).unwrap(),
        KeyOutcome::Claimed,
        "released keys are free again"
    );
}

/// Issue 096 A(ii): `JobSpec.env` reaches the child process — the relaunch
/// sets the hook no-wait flag this way instead of an `env` argv prefix that
/// Windows lacks.
#[cfg(unix)]
#[test]
fn a_job_spec_env_reaches_the_child_process() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut spec = job("01job000000000000000000000000096", Lane::Shared, 0.0);
    spec.argv = vec!["echo env-is-$AGENT_MAIL_TEST_ENV".into()];
    spec.env
        .insert("AGENT_MAIL_TEST_ENV".into(), "carried".into());
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    write_json(&running.join(format!("{}.starting", spec.id)), &spec).unwrap();
    room.execute_job(&spec.id).unwrap();
    assert!(
        room.job_log(&spec.id, 5)
            .unwrap()
            .contains("env-is-carried")
    );
}

#[cfg(unix)]
#[test]
fn queue_runs_a_job_end_to_end_with_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut spec = job("01job000000000000000000000000001", Lane::Shared, 0.0);
    spec.argv = vec!["echo hello-from-job".into()];
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
    write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
    // Run the executor in-process instead of detached.
    fs::rename(
        queue.join(format!("{}.json", spec.id)),
        dir.path()
            .join("jobs/running")
            .join(format!("{}.starting", spec.id)),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    room.execute_job(&spec.id).unwrap();
    let record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(record.outcome.as_deref(), Some("done"));
    assert_eq!(record.exit_code, Some(0));
    assert!(
        room.job_log(&spec.id, 5)
            .unwrap()
            .contains("hello-from-job")
    );
    // Issue 093: every job log discloses where the child ran, before any
    // script output — a contract violation reads in seconds, not source.
    let log = room.job_log(&spec.id, 5).unwrap();
    assert!(log.contains("# cwd: "), "log missing the cwd line: {log}");
    assert!(
        !log.contains("# worktree:"),
        "plain job must not claim a worktree: {log}"
    );
}

#[allow(clippy::disallowed_methods)]
#[test]
fn a_missing_log_names_the_phantom_when_no_record_exists_and_purged_when_it_does() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let phantom = "01job0000-0000-7000-8000-000000000101";
    // No record anywhere: the registry knows nothing — the answer must name
    // the phantom class (sprint!474), never suggest a purged log.
    let error = room.job_log(phantom, 5).unwrap_err().to_string();
    assert!(error.contains("PHANTOM"), "{error}");
    assert!(!error.contains("purged"), "{error}");
    // A done record with a purged log IS the purged case — the hint stays.
    let done = "01job0000-0000-7000-8000-000000000102";
    let done_dir = dir.path().join("jobs/done");
    fs::create_dir_all(&done_dir).unwrap();
    fs::write(done_dir.join(format!("{done}.json")), b"{}" as &[u8]).unwrap();
    let error = room.job_log(done, 5).unwrap_err().to_string();
    assert!(!error.contains("PHANTOM"), "{error}");
    assert!(error.contains("purged"), "{error}");
}

#[allow(clippy::disallowed_methods)]
pub(super) fn git(repo: &std::path::Path, args: &[&str]) -> String {
    let output = crate::command("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@test")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@test")
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn enqueue_refuses_a_structurally_bad_mirror_but_not_a_large_one() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    // Duplicate siblings: refused at the queue door, never admitted.
    let mut spec = job("01dup000000000000000000000000001", Lane::Shared, 0.0);
    spec.worktree = Some("app@a".into());
    spec.mirror = Some("lib@b,lib@c".into());
    let error = room.enqueue_job(&spec).expect_err("duplicate siblings");
    assert!(
        format!("{error:#}").contains("duplicate mirror sibling lib"),
        "{error:#}"
    );
    assert!(
        !room
            .jobs_dir("queue")
            .join(format!("{}.json", spec.id))
            .exists()
    );
    // The cap is a submit-side decision (--allow-big-mirror is not on the
    // wire): nine siblings are admitted here, refused only in `rig run`.
    let nine: Vec<String> = (0..9).map(|index| format!("s{index}@sha")).collect();
    let mut big = job("01big000000000000000000000000001", Lane::Shared, 0.0);
    big.worktree = Some("app@a".into());
    big.mirror = Some(nine.join(","));
    // The queue file is written before the scheduler runs; on this embedded
    // test host only the START is refused, which says nothing about the
    // mirror. A mirror refusal here would name the cap.
    if let Err(error) = room.enqueue_job(&big) {
        let message = format!("{error:#}");
        assert!(
            !message.contains("mirror") && !message.contains("cap"),
            "the cap must not be re-applied at the queue door: {message}"
        );
    }
    assert!(
        room.jobs_dir("queue")
            .join(format!("{}.json", big.id))
            .exists(),
        "a large mirror is queued; the cap is submit-side"
    );
}

// ── Issue 095: the mirror set joins the key identity ──

#[test]
fn the_mirror_set_joins_the_key_identity_through_the_referee() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let mut first = job("01ka00000000000000000000000000001", Lane::Shared, 0.0);
    first.key = Some("bench".into());
    first.worktree = Some("app@a".into());
    first.mirror = Some("lib@b,render@d".into());
    // Same --key, one sibling sha different: another run, never a shared one.
    let mut second = first.clone();
    second.id = "01kb00000000000000000000000000001".into();
    second.mirror = Some("lib@c,render@d".into());
    // Same set, reverse order: the SAME run (a mirror is a set).
    let mut third = first.clone();
    third.id = "01kc00000000000000000000000000001".into();
    third.mirror = Some("render@d,lib@b".into());
    let key = first.referee_key().expect("a keyed job");
    let claim = |spec: &JobSpec| KeyClaim {
        key: spec.referee_key().expect("a keyed job"),
        rig: "amo".into(),
        id: spec.id.clone(),
        notify: None,
        tenant: None,
    };
    assert_eq!(room.claim_key(&claim(&first)).unwrap(), KeyOutcome::Claimed);
    assert_eq!(
        room.claim_key(&claim(&second)).unwrap(),
        KeyOutcome::Claimed,
        "same --key, different mirror: two runs"
    );
    assert_eq!(
        room.claim_key(&claim(&third)).unwrap(),
        KeyOutcome::Duplicate {
            rig: "amo".into(),
            id: first.id.clone()
        }
    );
    // The user's key is untouched on the spec — mail still says `bench`.
    assert_eq!(first.key.as_deref(), Some("bench"));
    assert!(key.starts_with("bench|mirror:"));
}

#[test]
fn a_plain_keyed_job_keeps_its_key_verbatim_and_still_releases_it() {
    // The regression this pins: folding the mirror into the referee key
    // once made a NON-mirror job's key resolve to None, so finish/cancel
    // silently stopped releasing it and a resubmit read DUPLICATE for
    // two days.
    let (_dir, room) = rehome_room();
    let mut spec = job("01plk000000000000000000000000001", Lane::Shared, 0.0);
    spec.key = Some("bench-plain".into());
    spec.worktree = Some("app@a".into());
    assert_eq!(spec.referee_key().as_deref(), Some("bench-plain"));
    let mut bare = spec.clone();
    bare.worktree = None;
    assert_eq!(bare.referee_key().as_deref(), Some("bench-plain"));
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    write_json(
        &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
        &spec,
    )
    .unwrap();
    let key = spec.referee_key().unwrap();
    room.claim_key(&KeyClaim {
        key: key.clone(),
        rig: "bmo".into(),
        id: spec.id.clone(),
        notify: None,
        tenant: None,
    })
    .unwrap();
    // Cancelling the queued job frees the key again.
    room.cancel_job(&spec.id).unwrap();
    assert!(
        !room
            .jobs_dir("keys")
            .join(format!("{}.json", key_file_name(&key)))
            .exists(),
        "a plain keyed job releases its key on cancel"
    );
}

// ── Issue 095: surfaces ──

#[test]
fn unset_mirror_records_serialize_byte_identically_and_a_mirror_survives_the_wire() {
    let plain = job("01byi000000000000000000000000001", Lane::Shared, 1.0);
    let bytes = String::from_utf8(serde_json::to_vec(&plain).unwrap()).unwrap();
    assert!(!bytes.contains("mirror"), "{bytes}");
    // A spec written before mirrors existed still decodes.
    let decoded: JobSpec = serde_json::from_str(
        r#"{"id":"x","lane":"shared","title":"t","argv":["true"],"notify_mode":"queued","submitted_at":"t"}"#,
    )
    .unwrap();
    assert_eq!(decoded.mirror, None);
    // A mirrored spec round-trips through `rig enqueue`'s payload.
    let mut mirrored = plain.clone();
    mirrored.worktree = Some("app@a".into());
    mirrored.mirror = Some("lib@b,render@c".into());
    let wire = encode_spec(&mirrored).unwrap();
    let back: JobSpec = decode(&wire).unwrap();
    assert_eq!(back.mirror.as_deref(), Some("lib@b,render@c"));
    assert_eq!(back.worktree.as_deref(), Some("app@a"));
    // The 087 layout is pinned separately and untouched: no mirror, no
    // root, and the serialized form carries no mirror key at all.
    assert_eq!(plain.mirror, None);
}

#[test]
fn rig_status_lines_carry_the_mirror_sibling_count() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let queued_dir = dir.path().join("jobs/queue");
    fs::create_dir_all(&queued_dir).unwrap();
    let mut mirrored = job("01sta000000000000000000000000001", Lane::Shared, 1.0);
    mirrored.title = "gate".into();
    mirrored.worktree = Some("app@a".into());
    mirrored.mirror = Some("lib@b,render@c".into());
    write_json(&queued_dir.join(format!("{}.json", mirrored.id)), &mirrored).unwrap();
    let mut single = job("01stb000000000000000000000000001", Lane::Shared, 1.0);
    single.title = "one".into();
    single.mirror = Some("lib@b".into());
    write_json(&queued_dir.join(format!("{}.json", single.id)), &single).unwrap();
    let mut plain = job("01stp000000000000000000000000001", Lane::Shared, 1.0);
    plain.title = "plain".into();
    write_json(&queued_dir.join(format!("{}.json", plain.id)), &plain).unwrap();

    let summary = room.job_summary();
    // Position is the queue's business (tier, then submission); the
    // mirror column is what this pins. The queue head may carry a live
    // `· BLOCKED: <axis>` suffix (issue 079: render_capacity reads the
    // REAL machine load) — strip it before matching, or this test only
    // passes on a quiet box.
    let line = |id: &str| {
        let text = summary
            .queued
            .iter()
            .find(|line| line.id == id)
            .expect("queued line")
            .text
            .clone();
        match text.split_once(" · BLOCKED: ") {
            Some((head, _)) => head.to_string(),
            None => text,
        }
    };
    assert!(
        line(&mirrored.id)
            .ends_with("Shared 1c · hours · est - · gate, mirror: 2 siblings · for -"),
        "{}",
        line(&mirrored.id)
    );
    assert!(
        line(&single.id).ends_with("Shared 1c · hours · est - · one, mirror: 1 sibling · for -"),
        "{}",
        line(&single.id)
    );
    // A plain job's line is byte-identical to the old format.
    assert!(
        line(&plain.id).ends_with("Shared 1c · hours · est - · plain · for -"),
        "{}",
        line(&plain.id)
    );
    assert!(!line(&plain.id).contains("mirror"), "{}", line(&plain.id));
    assert_eq!(mirror_column(None), "");
    assert_eq!(mirror_column(Some("a@b")), ", mirror: 1 sibling");
    assert_eq!(mirror_column(Some("a@b,c@d")), ", mirror: 2 siblings");
}

#[test]
fn the_queue_door_refuses_the_dead_cd_too() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut spec = job("01cdd000000000000000000000000001", Lane::Shared, 1.0);
    spec.worktree = Some("app@abc".into());
    spec.argv = vec!["cd app && cargo test".into()];
    let error = room
        .enqueue_job(&spec)
        .expect_err("refused at the queue door");
    let message = format!("{error:#}");
    assert!(message.contains("cwd is the worktree root"), "{message}");
    assert!(
        !room
            .jobs_dir("queue")
            .join(format!("{}.json", spec.id))
            .exists(),
        "never admitted"
    );
    // The same command under a mirror is what a mirror is for.
    spec.mirror = Some("lib@b".into());
    if let Err(error) = room.enqueue_job(&spec) {
        assert!(
            !format!("{error:#}").contains("cwd is the worktree root"),
            "a mirrored job must not trip this check: {error:#}"
        );
    }
}

fn baseline() -> Baseline {
    Baseline {
        plan: "031".into(),
        commit: "abc1234".into(),
        numbers: BTreeMap::from([
            (
                "wall_ms".into(),
                BaselineNumber {
                    value: 100.0,
                    lower_is_better: true,
                },
            ),
            (
                "tok_per_s".into(),
                BaselineNumber {
                    value: 1000.0,
                    lower_is_better: false,
                },
            ),
        ]),
        noise_floor: 0.05,
        source: ".benchmarks/031/baseline.json".into(),
        arm: None,
    }
}

#[test]
fn verify_verdicts_follow_the_noise_floor_and_metric_directions() {
    // Both metrics gain 10% in their better direction → verified.
    let measured = BTreeMap::from([("wall_ms".into(), 90.0), ("tok_per_s".into(), 1100.0)]);
    assert_eq!(
        verify_against_baseline(&measured, &baseline()).verdict,
        "verified"
    );
    // wall_ms regressed 10% (110 > 100) while tok_per_s gained →
    // refuted: a gain on one metric never buys a regression on another.
    let measured = BTreeMap::from([("wall_ms".into(), 110.0), ("tok_per_s".into(), 1100.0)]);
    assert_eq!(
        verify_against_baseline(&measured, &baseline()).verdict,
        "refuted"
    );
    // Inside the 5% noise floor on both → inconclusive.
    let measured = BTreeMap::from([("wall_ms".into(), 97.0), ("tok_per_s".into(), 1030.0)]);
    assert_eq!(
        verify_against_baseline(&measured, &baseline()).verdict,
        "inconclusive"
    );
    // Both directions regress past the floor → refuted.
    let measured = BTreeMap::from([("wall_ms".into(), 120.0), ("tok_per_s".into(), 800.0)]);
    assert_eq!(
        verify_against_baseline(&measured, &baseline()).verdict,
        "refuted"
    );
    // An undeclared metric is ignored; a declared-but-unmeasured one
    // marks the row `incomplete` (the claim is only as good as its full
    // cell — never countable as verified).
    let measured = BTreeMap::from([("wall_ms".into(), 90.0), ("extra".into(), 1.0)]);
    let outcome = verify_against_baseline(&measured, &baseline());
    assert_eq!(outcome.verdict, "incomplete", "tok_per_s missing");
    assert!(outcome.metrics.contains_key("wall_ms"));
    assert!(!outcome.metrics.contains_key("extra"));
}

#[test]
fn result_files_parse_and_starve_missing_cells() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("results.json");
    std::fs::write(&path, r#"{"wall_ms": 87.5, "tok_per_s": 1042.0}"#).unwrap();
    let numbers = read_result_file(&Some(dir.path().to_path_buf()), "results.json");
    assert_eq!(numbers.as_ref().unwrap()["wall_ms"], 87.5);
    assert_eq!(numbers.as_ref().unwrap()["tok_per_s"], 1042.0);
    // Missing or malformed cells read as None → the run is `no-result`.
    assert!(read_result_file(&Some(dir.path().to_path_buf()), "absent.json").is_none());
    std::fs::write(&path, "not json").unwrap();
    assert!(read_result_file(&Some(dir.path().to_path_buf()), "results.json").is_none());
}

#[test]
fn pick_rig_never_lands_a_verify_run_on_the_producing_rig() {
    let rigs = crate::Rigs {
        self_rig: "amo".into(),
        orchestrator: None,
        rigs: BTreeMap::from([
            ("amo".into(), crate::Rig::default()),
            ("bmo".into(), crate::Rig::default()),
        ]),
    };
    let probe = |quiet: bool| {
        serde_json::from_str::<rig::RigProbe>(&format!(
            r#"{{"rig":"amo","os":"macos","at":"","cores":8,"load1":0.0,
                "quiet":{quiet},"agents":[],"contenders":[],"running":[],"queued":[]}}"#
        ))
        .unwrap()
    };
    let results = vec![
        ("amo".to_string(), Ok(probe(true)), Duration::ZERO),
        ("bmo".to_string(), Ok(probe(false)), Duration::ZERO),
    ];
    // Without exclusion the quiet producing rig wins; with it, the only
    // other rig takes the job even though it is not quiet (verified by
    // being the only candidate left).
    assert_eq!(
        pick_rig(&results, &rigs, &Needs::default(), Lane::Exclusive, &[]).unwrap(),
        "amo"
    );
    assert_eq!(
        pick_rig(
            &results,
            &rigs,
            &Needs::default(),
            Lane::Exclusive,
            &["amo".to_string()]
        )
        .unwrap(),
        "bmo"
    );
    // Excluding every candidate refuses the run outright.
    assert!(
        pick_rig(
            &results,
            &rigs,
            &Needs::default(),
            Lane::Exclusive,
            &["amo".to_string(), "bmo".to_string()]
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn verify_run_computes_ratios_and_writes_the_referee_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let cell = dir.path().join("cell");
    fs::create_dir_all(&cell).unwrap();
    // The measured cell: writes its result file, one metric 10% better,
    // one metric not declared in the results (blocked verified).
    std::fs::write(
        cell.join("measure.sh"),
        "echo '{\"wall_ms\": 90.0}' > results.json",
    )
    .unwrap();
    let mut spec = job("01job000000000000000000000000002", Lane::Exclusive, 0.0);
    spec.argv = vec!["sh measure.sh".into()];
    spec.cwd = Some(cell.display().to_string());
    spec.result_path = Some("results.json".into());
    spec.verify = Some(VerifySpec {
        origin_job: "01job_origin".into(),
        produced_on: "amo".into(),
        manifest_blake3: blake3::hash(b"manifest").to_string(),
        baseline: baseline(),
    });
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
    write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
    fs::rename(
        queue.join(format!("{}.json", spec.id)),
        dir.path()
            .join("jobs/running")
            .join(format!("{}.starting", spec.id)),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    room.execute_job(&spec.id).unwrap();
    let record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    // wall_ms measured 90 vs 100 (10% better, past the 5% floor), but
    // tok_per_s never arrived → the row is `incomplete`, not countable.
    let outcome = record.verify_outcome.expect("verify outcome recorded");
    assert_eq!(outcome.verdict, "incomplete");
    assert_eq!(outcome.produced_on, "amo");
    assert_eq!(outcome.verified_on, "bmo");
    assert_eq!(record.measured.as_ref().unwrap()["wall_ms"], 90.0);
    // Provenance is complete here: rustc exists on this dev box.
    assert!(record.environment.as_ref().unwrap().complete());
    // The referee ledger row landed, parseable, with the verdict.
    let ledger = std::fs::read_to_string(dir.path().join("jobs/verify_ledger.jsonl")).unwrap();
    let row: VerifyLedgerRow = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert_eq!(row.verified_on, "bmo");
    assert_eq!(row.produced_on, "amo");
    assert_eq!(row.verdict, "incomplete");
    assert_eq!(row.outcome, "done");
    assert_eq!(row.plan.as_deref(), Some("031"));
}

#[cfg(unix)]
#[test]
fn a_verify_run_without_its_result_file_is_no_result() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    let mut spec = job("01job000000000000000000000000003", Lane::Exclusive, 0.0);
    spec.argv = vec!["true".into()];
    spec.result_path = Some("results.json".into());
    spec.verify = Some(VerifySpec {
        origin_job: "01job_origin".into(),
        produced_on: "amo".into(),
        manifest_blake3: blake3::hash(b"manifest").to_string(),
        baseline: baseline(),
    });
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
    write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
    fs::rename(
        queue.join(format!("{}.json", spec.id)),
        dir.path()
            .join("jobs/running")
            .join(format!("{}.starting", spec.id)),
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
    room.execute_job(&spec.id).unwrap();
    let record: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(
        record.outcome.as_deref(),
        Some("no-result"),
        "a clean exit without the measured cell does not count"
    );
    assert!(record.verify_outcome.is_none());
}

// Helpers of the unix-gated stranded-claim tests only; Windows test
// builds never call them (issue 084 T1's posture).
#[cfg(unix)]
fn stranded_claim(dir: &tempfile::TempDir, room: &Mailroom, id: &str) -> std::path::PathBuf {
    room.init("amo").unwrap();
    let spec = job(id, Lane::Shared, 0.0);
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
    write_json(&queue.join(format!("{id}.json")), &spec).unwrap();
    let starting = dir
        .path()
        .join("jobs/running")
        .join(format!("{id}.starting"));
    fs::rename(queue.join(format!("{id}.json")), &starting).unwrap();
    starting
}

#[cfg(unix)]
fn backdate(path: &std::path::Path, secs: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(
            std::time::SystemTime::now()
                .checked_sub(Duration::from_secs(secs))
                .unwrap(),
        )
        .unwrap();
}

fn contender(pid: u32, name: &str, vm_infra: bool) -> crate::rig::Contender {
    contender_lstart(pid, name, vm_infra, None)
}

fn contender_lstart(
    pid: u32,
    name: &str,
    vm_infra: bool,
    lstart_epoch: Option<i64>,
) -> crate::rig::Contender {
    crate::rig::Contender {
        pid,
        name: name.into(),
        cpu_pct: 100.0,
        rss_gb: 1.0,
        arm: "name".into(),
        command: None,
        cwd: None,
        vm_infra,
        parent: None,
        source: None,
        ancestry: None,
        lstart_epoch,
    }
}

fn contention_with(rows: &[crate::rig::Contender]) -> Contention {
    Contention {
        contenders: rows.to_vec(),
        blind: None,
        power: None,
        cpu_speed_limit: None,
        not_quiet_because: Vec::new(),
        mem_total_gb: None,
        mem_free_gb: None,
        disk_free_gb: None,
    }
}

#[test]
fn a_vm_declaring_job_exemptes_vms_born_after_start_and_shares_preexisting_ones() {
    // sprint!054 semantics: born-after-start is decided by the lstart
    // correlation (the job's own-window), not by absence from the
    // start-pid snapshot - the pid snapshot alone cannot tell the job's
    // own VM from a foreign one that merely appeared later.
    let rows = vec![
        contender_lstart(
            10,
            "com.apple.Virtualization.VirtualMachine",
            true,
            Some(1_000_000_060), // born 60 s into the job's own window
        ),
        contender_lstart(
            11,
            "qemu-system-x86_64",
            true,
            Some(999_999_000), // predates the window entirely
        ),
        contender(12, "cargo", false), // never exempt
    ];
    let contention = contention_with(&rows);
    let known: Vec<Poison> = Vec::new();
    let policy = VmPolicy {
        start_pids: [11u32].into_iter().collect(),
        own_window: Some((1_000_000_000, 1_000_000_120)),
    };
    let probe = probe_poison(&contention, &known, Some(&policy));
    assert!(
        probe.poison.iter().all(|p| p.pid == 12),
        "a foreign build still poisons"
    );
    assert!(
        probe.vm_exempt.iter().all(|p| p.pid == 10),
        "the job's own VM is exempt"
    );
    assert!(
        probe.vm_shared.iter().all(|p| p.pid == 11),
        "a preexisting VM is shared"
    );
}

#[test]
fn without_the_vm_policy_every_contender_poisons_as_before() {
    let rows = vec![
        contender(10, "com.apple.Virtualization.VirtualMachine", true),
        contender(12, "cargo", false),
    ];
    let probe = probe_poison(&contention_with(&rows), &[], None);
    let mut pids: Vec<u32> = probe.poison.iter().map(|p| p.pid).collect();
    pids.sort();
    assert_eq!(pids, vec![10, 12]);
    assert!(probe.vm_exempt.is_empty() && probe.vm_shared.is_empty());
}

// ── sprint!326 T6: the lone-syspolicyd blip arm ──

fn poison(pid: u32, name: &str, at: &str) -> Poison {
    Poison {
        at: at.into(),
        pid,
        name: name.into(),
        command: None,
        source: None,
        ancestry: None,
    }
}

#[test]
fn a_lone_syspolicyd_blip_is_watched_never_poison() {
    let mut blips = Vec::new();
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")],
        &mut blips,
        "2026-12-04T00:00:10Z",
    );
    assert!(fresh.is_empty(), "the blip does not poison");
    assert_eq!(new_blips.len(), 1, "it goes to the watch bucket");
    assert!(promoted.is_empty() && gone.is_empty());
}

#[test]
fn a_blip_that_vanishes_is_tolerated_evidence_never_poison() {
    let mut blips = vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")];
    // Gone by the next probe (any age — a blip is a blip).
    let (fresh, new_blips, promoted, gone) =
        split_poison_blips(vec![], &mut blips, "2026-12-04T00:00:25Z");
    assert!(fresh.is_empty() && new_blips.is_empty() && promoted.is_empty());
    assert_eq!(gone.len(), 1, "recorded as tolerated");
    assert!(blips.is_empty(), "the watch bucket drains");
}

#[test]
fn a_blip_that_persists_past_the_grace_promotes_to_poison() {
    let mut blips = vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")];
    // Still live, past the 60 s grace: real contention now.
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")],
        &mut blips,
        "2026-12-04T00:01:30Z",
    );
    assert_eq!(fresh.len(), 1, "it poisons");
    assert_eq!(promoted.len(), 1, "and leaves the watch bucket");
    assert!(new_blips.is_empty() && gone.is_empty());
    assert!(blips.is_empty());
}

#[test]
fn a_young_watched_blip_stays_watched_and_two_syspolicyd_poison_now() {
    // Young (under the grace) and still live: keep watching, not poison.
    let mut blips = vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")];
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![poison(7, "syspolicyd", "2026-12-04T00:00:00Z")],
        &mut blips,
        "2026-12-04T00:00:30Z",
    );
    assert!(fresh.is_empty() && promoted.is_empty() && gone.is_empty() && new_blips.is_empty());
    assert_eq!(blips.len(), 1);
    // A second syspolicyd row while one is watched: x2 = real contention —
    // both poison now, the young watched one included.
    let (fresh, _new, promoted, gone) = split_poison_blips(
        vec![
            poison(7, "syspolicyd", "2026-12-04T00:00:00Z"),
            poison(8, "syspolicyd", "2026-12-04T00:01:00Z"),
        ],
        &mut blips,
        "2026-12-04T00:01:00Z",
    );
    assert_eq!(fresh.len(), 2, "x2 poisons everything");
    assert_eq!(promoted.len(), 1, "the watched one promotes");
    assert!(gone.is_empty());
}

#[test]
fn a_blip_with_an_unusable_stamp_promotes_fail_safe() {
    let mut blips = vec![poison(7, "syspolicyd", "not-a-stamp")];
    let (fresh, _new, promoted, gone) = split_poison_blips(
        vec![poison(7, "syspolicyd", "not-a-stamp")],
        &mut blips,
        "2026-12-04T00:00:10Z",
    );
    assert_eq!(
        fresh.len(),
        1,
        "an unusable stamp can never hide in the bucket"
    );
    assert_eq!(promoted.len(), 1);
    assert!(gone.is_empty());
}

#[test]
fn a_foreign_cargo_never_hides_behind_the_blip_arm() {
    let mut blips = Vec::new();
    let (fresh, new_blips, _promoted, _gone) = split_poison_blips(
        vec![
            poison(7, "syspolicyd", "2026-12-04T00:00:00Z"),
            poison(9, "cargo", "2026-12-04T00:00:00Z"),
        ],
        &mut blips,
        "2026-12-04T00:00:10Z",
    );
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].name, "cargo", "the non-blip poisons as before");
    assert_eq!(new_blips.len(), 1, "the lone syspolicyd is still watched");
}

// ── sprint!346 T5: the housekeeping-daemon CLASS (syspolicyd + Spotlight) ──

#[test]
fn the_spotlight_indexer_class_is_watched_like_syspolicyd() {
    // attempt-36's poisoner: a lone mds_stores over the preflight cargo-clean
    // churn, ×1 sample, clean ten minutes later. Class rule: watched, and
    // gone-by-next-probe reads as tolerated evidence, never poison.
    let mut blips = Vec::new();
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![poison(856, "mds_stores", "2026-12-05T22:06:00Z")],
        &mut blips,
        "2026-12-05T22:06:15Z",
    );
    assert!(fresh.is_empty(), "a lone Spotlight indexer does not poison");
    assert_eq!(new_blips.len(), 1);
    assert!(promoted.is_empty() && gone.is_empty());
    // The caller owns the bucket (record.poison_blips.extend(new_blips)).
    blips.extend(new_blips);
    let (fresh, new_blips, promoted, gone) =
        split_poison_blips(vec![], &mut blips, "2026-12-05T22:06:30Z");
    assert!(fresh.is_empty() && new_blips.is_empty() && promoted.is_empty());
    assert_eq!(gone.len(), 1, "the vanished indexer is tolerated evidence");
    assert!(blips.is_empty());
}

#[test]
fn a_housekeeping_storm_of_two_different_daemons_stays_watched() {
    // sprint!346 T5: one cargo-clean churn can wake syspolicyd AND the
    // Spotlight indexer together — still environmental. The lone law is per
    // NAME, not per probe.
    let mut blips = Vec::new();
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![
            poison(7, "syspolicyd", "2026-12-05T22:06:00Z"),
            poison(856, "mds_stores", "2026-12-05T22:06:00Z"),
        ],
        &mut blips,
        "2026-12-05T22:06:15Z",
    );
    assert!(
        fresh.is_empty(),
        "two different class daemons do not poison"
    );
    assert_eq!(new_blips.len(), 2, "both are watched");
    assert!(promoted.is_empty() && gone.is_empty());
}

#[test]
fn two_simultaneous_mds_stores_are_real_contention() {
    let mut blips = Vec::new();
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![
            poison(856, "mds_stores", "2026-12-05T22:06:00Z"),
            poison(900, "mds_stores", "2026-12-05T22:06:00Z"),
        ],
        &mut blips,
        "2026-12-05T22:06:15Z",
    );
    assert_eq!(fresh.len(), 2, "x2 of one indexer name = real contention");
    assert!(new_blips.is_empty() && promoted.is_empty() && gone.is_empty());
}

#[test]
fn a_lone_mds_stores_persisting_past_the_grace_promotes() {
    let mut blips = vec![poison(856, "mds_stores", "2026-12-05T22:06:00Z")];
    let (fresh, new_blips, promoted, gone) = split_poison_blips(
        vec![poison(856, "mds_stores", "2026-12-05T22:06:00Z")],
        &mut blips,
        "2026-12-05T22:07:10Z",
    );
    assert_eq!(fresh.len(), 1, "a persistent indexer is still poison");
    assert_eq!(promoted.len(), 1);
    assert!(new_blips.is_empty() && gone.is_empty());
    assert!(blips.is_empty());
}

#[test]
fn a_lone_mds_alongside_a_real_poisoner_poisons_the_poisoner_only() {
    // The class arm never widens: a foreign name poisons on sight, the
    // lone class daemon beside it is still watched.
    let mut blips = Vec::new();
    let (fresh, new_blips, _promoted, _gone) = split_poison_blips(
        vec![
            poison(856, "mds", "2026-12-05T22:06:00Z"),
            poison(9, "cargo", "2026-12-05T22:06:00Z"),
        ],
        &mut blips,
        "2026-12-05T22:06:15Z",
    );
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].name, "cargo", "the foreign name poisons as before");
    assert_eq!(new_blips.len(), 1, "the lone mds is still watched");
}

// ── sprint!326 T5: the poison decide-window policy ──

#[test]
fn poison_policy_names_foreign_decide_and_observe() {
    let mut foreign = poison(9, "cargo", "2026-12-04T00:00:00Z");
    foreign.source = Some("from 100.85.179.44".into());
    let (policy, note) = poison_policy(&[foreign.clone()], true);
    assert_eq!(policy, "foreign-poison");
    assert!(note.contains("auto-cancel now"), "{note}");
    // Local-only poison with a notify target: the decide window.
    let (policy, note) = poison_policy(&[poison(9, "cargo", "x")], true);
    assert_eq!(policy, "decide-window");
    assert!(note.contains("rig keep"), "{note}");
    // No notify target: observe — today's semantics.
    let (policy, _note) = poison_policy(&[poison(9, "cargo", "x")], false);
    assert_eq!(policy, "observe");
    // MIXED fresh (one foreign, one local) is NOT verified foreign — the
    // safe arm is the window, not the immediate cancel.
    let (policy, _note) = poison_policy(&[foreign, poison(9, "cargo", "x")], true);
    assert_eq!(policy, "decide-window");
}

#[test]
fn the_decide_window_expires_only_for_a_notified_unkept_run() {
    let now = "2026-12-04T00:11:00Z";
    let first = "2026-12-04T00:01:00Z";
    // 10 min after the first poison: expired.
    assert!(poison_decide_window_expired(Some(first), false, Some("a@m3"), now).is_some());
    // Kept: never expires.
    assert!(poison_decide_window_expired(Some(first), true, Some("a@m3"), now).is_none());
    // Nobody notified: the window is not armed at all.
    assert!(poison_decide_window_expired(Some(first), false, None, now).is_none());
    // Inside the window: not yet.
    assert!(
        poison_decide_window_expired(Some(first), false, Some("a@m3"), "2026-12-04T00:09:00Z")
            .is_none()
    );
    // No first sight: nothing to expire.
    assert!(poison_decide_window_expired(None, false, Some("a@m3"), now).is_none());
}

#[test]
fn keep_job_answers_the_window_and_refuses_a_queued_job() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    // Nothing at all: refuses.
    assert!(room.keep_job("01kpn000000000000000000000000001").is_err());
    // Queued: refuses loudly — a queued job has no window to keep.
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let spec = job("01kpn000000000000000000000000001", Lane::Exclusive, 1.0);
    write_json(
        &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
        &spec,
    )
    .unwrap();
    let error = room.keep_job(&spec.id).expect_err("queued must refuse");
    assert!(format!("{error:#}").contains("no running job"), "{error:#}");
    // Running: the keep file lands.
    fs::create_dir_all(room.jobs_dir("running")).unwrap();
    write_json(
        &room.jobs_dir("running").join(format!("{}.json", spec.id)),
        &spec,
    )
    .unwrap();
    let answer = room.keep_job(&spec.id).unwrap();
    assert!(answer.contains("will not auto-cancel"), "{answer}");
    assert!(
        room.jobs_dir("running")
            .join(format!("{}.keep", spec.id))
            .exists()
    );
    // The short-id form resolves like cancel does.
    let answer = room.keep_job("0000000000000001").unwrap();
    assert!(answer.contains("kept"), "{answer}");
}

#[test]
fn resolve_job_id_accepts_full_ids_verbatim_and_refuses_unknown_short_ones() {
    let root = std::env::temp_dir().join(format!("am060_{}", std::process::id()));
    fs::create_dir_all(root.join("queue")).unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    let full = "01a1de08-70f6-7ef3-ac4e-8fd4e9ef47b7";
    fs::write(root.join("queue").join(format!("{full}.json")), "{}").unwrap();
    // Full id passes through verbatim.
    assert_eq!(resolve_job_id(&root, full).unwrap(), full);
    // The short id the status panel renders resolves to it.
    assert_eq!(resolve_job_id(&root, "e9ef47b7").unwrap(), full);
    // An unknown short id refuses, naming the resolution set - never a
    // false "no such job" about a full id that was never tried.
    let error = format!("{}", resolve_job_id(&root, "deadbeef").unwrap_err());
    assert!(
        error.contains("deadbeef") && error.contains("full uuid"),
        "{error}"
    );
    // Ambiguity refuses with both candidates named.
    let second = "01a1de08-70f6-7ef3-ac4e-5f5ce9ef47b7";
    fs::write(root.join("logs").join(format!("{second}.log")), "").unwrap();
    let error = format!("{}", resolve_job_id(&root, "e9ef47b7").unwrap_err());
    assert!(error.contains("2 jobs"), "{error}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_vm_born_after_start_without_a_vm_cap_classifies_own_by_lstart_not_poison() {
    // sprint!054 exact victim shape: no `vm` cap declared, the job's own
    // Docker Desktop VM appears AFTER the quiet pre-window and stamped
    // POISONED x6. The every-exclusive policy's own-window classifies it.
    let rows = vec![
        contender_lstart(
            8326,
            "com.apple.Virtualization.VirtualMachine",
            true,
            Some(1_000_000_003), // lstart 3 s after the job start
        ),
        contender(9, "p633_p21.py", true), // a real foreign process, no vm class
    ];
    let probe = probe_poison(
        &contention_with(&rows),
        &[],
        Some(&VmPolicy {
            start_pids: Default::default(),
            own_window: Some((1_000_000_000, 1_000_000_120)),
        }),
    );
    assert_eq!(
        probe.vm_exempt.len(),
        1,
        "the job's own VM is own-vm, never POISONED"
    );
    assert_eq!(probe.vm_exempt[0].pid, 8326);
    assert_eq!(
        probe.poison.len(),
        1,
        "the real foreign process still poisons"
    );
    assert_eq!(probe.poison[0].pid, 9);
}

#[test]
fn a_pre_existing_vm_with_lstart_before_the_window_stays_shared() {
    let rows = vec![contender_lstart(
        100,
        "com.apple.Virtualization.VirtualMachine",
        true,
        Some(999_999_500), // started BEFORE the job
    )];
    let probe = probe_poison(
        &contention_with(&rows),
        &[],
        Some(&VmPolicy {
            start_pids: Default::default(),
            own_window: Some((1_000_000_000, 1_000_000_120)),
        }),
    );
    assert_eq!(
        probe.poison.len(),
        1,
        "a pre-existing VM stays poison (the issue's bullet 2)"
    );
    assert!(probe.vm_shared.is_empty() && probe.vm_exempt.is_empty());
}

#[test]
fn an_unfetched_lstart_poisons_fail_closed() {
    // The detector's real job stands: no correlation evidence = no
    // own-vm claim.
    let rows = vec![contender(
        200,
        "com.apple.Virtualization.VirtualMachine",
        true,
    )];
    let probe = probe_poison(
        &contention_with(&rows),
        &[],
        Some(&VmPolicy {
            start_pids: Default::default(),
            own_window: Some((1_000_000_000, 1_000_000_120)),
        }),
    );
    assert_eq!(probe.poison.len(), 1, "uncorrelatable vm poisons");
    assert!(probe.vm_exempt.is_empty());
}

#[test]
fn exempted_vms_are_recorded_never_laundered_and_deduped_by_pid() {
    let rows = vec![contender_lstart(
        10,
        "com.apple.Virtualization.VirtualMachine",
        true,
        Some(5_000_000_000), // inside the job's own window
    )];
    let probe = probe_poison(
        &contention_with(&rows),
        &[],
        Some(&VmPolicy {
            start_pids: Default::default(),
            own_window: Some((5_000_000_000, 5_000_000_120)),
        }),
    );
    assert_eq!(probe.vm_exempt.len(), 1);
    assert_eq!(
        probe.vm_exempt[0].name,
        "com.apple.Virtualization.VirtualMachine"
    );
    assert_eq!(
        probe.vm_exempt[0].command, None,
        "the full record is kept: name, pid, at"
    );
    // Dedup: the same pid never double-records across probes.
    let known = &probe.vm_exempt;
    let probe2 = probe_poison(
        &contention_with(&rows),
        known,
        Some(&VmPolicy {
            start_pids: Default::default(),
            own_window: None,
        }),
    );
    assert!(
        probe2.vm_exempt.is_empty(),
        "pid-dedup suppresses the repeat"
    );
}

#[test]
fn rig_caps_strip_the_job_side_vm_declaration() {
    let needs = Needs {
        cores: 1.0,
        mem_gb: 1.0,
        gpu_mem_gb: 0.0,
        caps: vec!["vm".into(), "cuda".into()],
    };
    assert_eq!(needs.rig_caps(), vec!["cuda"]);
    let plain = Needs::default();
    assert!(plain.rig_caps().is_empty());
}

#[test]
fn holder_alive_matches_executor_command_lines_only() {
    let lines = vec![
        "/Applications/Zed Dev.app/Contents/MacOS/zed rig exec 01aaa".to_string(),
        "/Users/k/.cargo/bin/agent-mail rig exec 01bbb".to_string(),
        "grep rig exec 01aaa somewhere".to_string(),
        "cargo test --lib".to_string(),
    ];
    assert!(holder_alive(&lines, "01aaa"));
    assert!(holder_alive(&lines, "01bbb"));
    assert!(
        !holder_alive(&lines, "01ccc"),
        "an unclaimed id has no holder"
    );
    assert!(!holder_alive(&[], "01aaa"));
}

/// sprint!087 F1: an exclusive job claimed (`.starting`) but not yet
/// recorded already holds the rig — the shared job queued behind it is
/// not admitted inside the claim window. Pre-087 the scheduler counted
/// only `*.json` records, so `admit` saw an empty rig and tried to start
/// the shared job (here: an Err, since tests cannot spawn executors).
#[cfg(unix)]
#[test]
fn a_claimed_exclusive_job_reserves_the_rig_before_its_record_lands() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&running).unwrap();
    fs::create_dir_all(&queue).unwrap();
    let exclusive = job("01exc000000000000000000000000001", Lane::Exclusive, 0.0);
    write_json(
        &running.join(format!("{}.starting", exclusive.id)),
        &exclusive,
    )
    .unwrap();
    let shared = job("01shr000000000000000000000000001", Lane::Shared, 0.0);
    write_json(&queue.join(format!("{}.json", shared.id)), &shared).unwrap();
    let started = room.schedule_jobs_inner(false, true).unwrap();
    assert!(
        started.is_empty(),
        "nothing starts beside a claimed exclusive job"
    );
    assert!(queue.join(format!("{}.json", shared.id)).exists());
    // The pure half: the claim counts as a running exclusive job.
    let claims = starting_claims(&running);
    assert_eq!(claims.len(), 1);
    assert!(
        admit(
            std::slice::from_ref(&shared),
            &claims,
            &capacity(16.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty()
    );
    // A claim whose record already landed is not counted twice.
    fs::write(running.join(format!("{}.json", exclusive.id)), "{}").unwrap();
    assert!(starting_claims(&running).is_empty());
}

/// sprint!087 F1: an executor that died while its child's process group
/// still runs no longer frees the rig — the record stays running until
/// the group is gone, then reaps as `executor-died`.
#[cfg(unix)]
#[test]
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn an_orphaned_job_group_holds_the_reservation_until_it_exits() {
    use std::os::unix::process::CommandExt as _;
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let mut dead = Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    let mut orphan = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let spec = job("01orp000000000000000000000000001", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: dead_pid,
        child_pid: Some(orphan.id()),
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    let path = running.join(format!("{}.json", spec.id));
    write_json(&path, &record).unwrap();
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(path.exists(), "the live orphan group keeps the job running");
    orphan.kill().unwrap();
    orphan.wait().unwrap();
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(!path.exists(), "a gone group reaps");
    let done: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(done.outcome.as_deref(), Some("executor-died"));
}

/// Issue 084 T4: the Windows twin of the unix group-hold test. With a
/// real `process_alive` a dead executor's still-running child holds the
/// reservation, and its exit reaps the job `executor-died`.
#[cfg(windows)]
#[test]
#[allow(clippy::disallowed_methods)]
fn an_orphaned_job_child_holds_the_reservation_until_it_exits() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let mut dead = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    drop(dead);
    wait_until_reads_dead(dead_pid);
    let mut orphan = Command::new("ping")
        .args(["-n", "31", "127.0.0.1"])
        .spawn()
        .unwrap();
    let spec = job("01orp000000000000000000000000002", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: dead_pid,
        child_pid: Some(orphan.id()),
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    let path = running.join(format!("{}.json", spec.id));
    write_json(&path, &record).unwrap();
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(path.exists(), "the live orphan child keeps the job running");
    orphan.kill().unwrap();
    orphan.wait().unwrap();
    drop(orphan);
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(!path.exists(), "a gone child reaps");
    let done: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(done.outcome.as_deref(), Some("executor-died"));
}

/// Issue 084 T4: the 1a6a9194 repro, fixture-sized - a dead executor's
/// cancel marker is consumed by the reaper sweep even with no live child
/// to serve it, and the record finishes `cancelled`, not `executor-died`.
#[cfg(windows)]
#[test]
#[allow(clippy::disallowed_methods)]
fn a_dead_executor_cancel_marker_is_served_by_the_reap_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let mut dead = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    drop(dead);
    wait_until_reads_dead(dead_pid);
    let spec = job("01can000000000000000000000000003", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: dead_pid,
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    let path = running.join(format!("{}.json", spec.id));
    write_json(&path, &record).unwrap();
    let cancel = running.join(format!("{}.cancel", spec.id));
    fs::write(&cancel, "").unwrap();
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(!path.exists(), "a dead executor reaps");
    assert!(!cancel.exists(), "the cancel marker is consumed");
    let done: JobRecord = read_json(
        &dir.path()
            .join("jobs/done")
            .join(format!("{}.json", spec.id)),
    )
    .unwrap();
    assert_eq!(done.outcome.as_deref(), Some("cancelled"));
}

/// An exited pid can linger in the kernel's process table while handles
/// are still closing; the reservation-hold direction is alive, so the
/// tests poll briefly for the dead read instead of asserting instantly.
#[cfg(windows)]
fn wait_until_reads_dead(pid: u32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut alive = crate::process_alive(pid);
    while alive && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        alive = crate::process_alive(pid);
    }
    assert!(!alive, "pid {pid} still read alive 5s after exit");
}

fn poison_at(at: &str, pid: u32) -> Poison {
    Poison {
        at: at.into(),
        pid,
        name: "rustc".into(),
        command: None,
        source: None,
        ancestry: None,
    }
}

/// sprint!087 F2: the status tag and end window carry the last sighting
/// and the clean tail instead of a bare sticky count.
#[test]
fn poison_label_carries_last_sighting_and_clean_tail() {
    assert_eq!(poison_tag(0, None, "2026-11-20T14:00:00Z", None), "");
    assert_eq!(
        poison_tag(
            6,
            Some("2026-11-20T13:40:00Z"),
            "2026-11-20T14:27:30Z",
            None
        ),
        " · POISONED ×6, last 13:40Z, clean 47 min since"
    );
    assert_eq!(
        poison_tag(
            2,
            Some("2026-11-20T13:40:00Z"),
            "2026-11-20T13:40:20Z",
            None
        ),
        " · POISONED ×2, last 13:40Z (live)"
    );
    let poisoned = [
        poison_at("2026-11-20T12:05:00Z", 1),
        poison_at("2026-11-20T12:30:00Z", 2),
    ];
    // Pre-087 records carry no last_seen: the newest first-sight stamp.
    assert_eq!(
        poison_last_seen(&poisoned, None),
        Some("2026-11-20T12:30:00Z")
    );
    // A recorded poisoner seen later moves the sighting forward.
    assert_eq!(
        poison_last_seen(&poisoned, Some("2026-11-20T13:00:00Z")),
        Some("2026-11-20T13:00:00Z")
    );
    let window = poison_window(
        &poisoned,
        Some("2026-11-20T13:00:00Z"),
        "2026-11-21T07:00:00Z",
    );
    assert!(window.contains("×2 first 2026-11-20T12:05:00Z"), "{window}");
    assert!(
        window.contains("last seen 2026-11-20T13:00:00Z"),
        "{window}"
    );
    assert!(window.contains("clean for the final 1080 min"), "{window}");
    let tainted = poison_window(
        &poisoned,
        Some("2026-11-21T07:00:00Z"),
        "2026-11-21T07:00:00Z",
    );
    assert!(
        tainted.contains("poisoned to the end of the run"),
        "{tainted}"
    );
    assert_eq!(poison_window(&[], None, "2026-11-21T07:00:00Z"), "");
}

/// sprint!087 F2: a recorded poisoner still in the contention keeps the
/// sighting live even though pid dedup hides it from the fresh list.
#[test]
fn a_recorded_poisoner_still_running_keeps_the_run_poisoned() {
    let row = |pid: u32| crate::rig::Contender {
        pid,
        name: "rustc".into(),
        cpu_pct: 100.0,
        rss_gb: 1.0,
        arm: "name".into(),
        command: None,
        cwd: None,
        vm_infra: false,
        parent: None,
        source: None,
        ancestry: None,
        lstart_epoch: None,
    };
    let contention = contention_with(&[row(7)]);
    let known = [poison_at("2026-11-20T12:05:00Z", 7)];
    assert!(still_poisoning(&contention, &known));
    assert!(probe_poison(&contention, &known, None).poison.is_empty());
    assert!(!still_poisoning(&contention_with(&[row(8)]), &known));
}

#[cfg(unix)]
#[test]
fn a_stranded_starting_claim_past_the_grace_window_is_requeued() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let starting = stranded_claim(&dir, &room, "01str000000000000000000000000001");
    backdate(&starting, 300);
    // Age-only recovery: past the grace window the claim is requeued
    // even if some live process's argv claims to hold it.
    let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
    assert_eq!(recovered, 1);
    assert!(!starting.exists());
    let spec: JobSpec = read_json(
        &dir.path()
            .join("jobs/queue")
            .join("01str000000000000000000000000001.json"),
    )
    .unwrap();
    assert_eq!(spec.title, "01str000000000000000000000000001");
}

#[cfg(unix)]
#[test]
fn a_fresh_starting_claim_is_left_for_its_executor() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let starting = stranded_claim(&dir, &room, "01frs000000000000000000000000001");
    // No backdate: the grace window covers spawn latency.
    let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
    assert_eq!(recovered, 0);
    assert!(starting.exists(), "the executor may still consume it");
}

#[cfg(unix)]
#[test]
fn an_unreadable_starting_marker_is_removed_as_debris() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let starting = stranded_claim(&dir, &room, "01jnk000000000000000000000000001");
    fs::write(&starting, "not json").unwrap();
    backdate(&starting, 300);
    let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
    assert_eq!(recovered, 1);
    assert!(!starting.exists());
    assert!(
        !dir.path()
            .join("jobs/queue")
            .join("01jnk000000000000000000000000001.json")
            .exists(),
        "debris never re-enters the queue"
    );
}

#[cfg(unix)]
#[test]
fn cancelling_a_stranded_claim_removes_it_and_releases_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    // Key release rides the orchestrator route; make this rig its own
    // orchestrator so the release runs locally in the test.
    let rigs_path = room.home().join("rigs.json");
    let mut rigs: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&rigs_path).unwrap()).unwrap();
    rigs["orchestrator"] = serde_json::Value::String("amo".into());
    fs::write(&rigs_path, serde_json::to_string(&rigs).unwrap() + "\n").unwrap();
    let mut spec = job("01stc000000000000000000000000001", Lane::Shared, 0.0);
    spec.key = Some("bench:x@abc:cell".into());
    let queue = dir.path().join("jobs/queue");
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
    write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
    let starting = dir
        .path()
        .join("jobs/running")
        .join(format!("{}.starting", spec.id));
    fs::rename(queue.join(format!("{}.json", spec.id)), &starting).unwrap();
    // Key claimed at submit; the stranded cancel must hand it back.
    let claim = KeyClaim {
        key: spec.key.clone().unwrap(),
        rig: "amo".into(),
        id: spec.id.clone(),
        notify: None,
        tenant: None,
    };
    room.claim_key(&claim).unwrap();
    let verdict = room.cancel_job(&spec.id).unwrap();
    assert!(verdict.contains("stranded"), "{verdict}");
    assert!(!starting.exists());
    // The key is free again.
    let reclaim = KeyClaim {
        key: "bench:x@abc:cell".into(),
        rig: "amo".into(),
        id: "other".into(),
        notify: None,
        tenant: None,
    };
    assert_eq!(room.claim_key(&reclaim).unwrap(), KeyOutcome::Claimed);
}
#[test]
fn guard_is_pure_and_testable() {
    let flag: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let err = require_standalone_in(&flag).unwrap_err();
    assert!(err.to_string().contains("embedded host"));
    flag.set(()).ok();
    require_standalone_in(&flag).unwrap();
}

#[test]
fn reap_only_sweep_never_takes_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().join("mailroom"));
    let queue = room.jobs_dir("queue");
    fs::create_dir_all(&queue).unwrap();
    // a job that WOULD fit: the starting sweep must leave it queued
    let spec = r#"{"id":"i040reap","rig":"amo","os":"macos","at":"","cores":1,"quiet":true}"#;
    fs::write(queue.join("i040reap.json"), spec).unwrap();
    room.schedule_jobs_inner(false, false).unwrap();
    assert!(
        queue.join("i040reap.json").exists(),
        "reap-only must not consume the queue"
    );
    assert!(!room.jobs_dir("running").join("i040reap.starting").exists());
}

#[test]
fn probe_sweep_outcomes_are_posture_pinned() {
    use crate::rig::{ProbeSweep, probe_sweep};
    assert_eq!(probe_sweep(true), ProbeSweep::Schedule);
    assert_eq!(probe_sweep(false), ProbeSweep::ReapOnly);
}

// ── Issue 085: the move ─────────────────────────────────

pub(super) fn rehome_room() -> (tempfile::TempDir, Mailroom) {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    // This rig is its own referee, so key moves run local in tests.
    let rigs_path = dir.path().join("rigs.json");
    fs::write(
        &rigs_path,
        r#"{"self":"bmo","orchestrator":"bmo","rigs":{"bmo":{"ssh":[]},"amo":{"ssh":[]}}}"#,
    )
    .unwrap();
    (dir, room)
}

#[test]
fn a_moved_job_leaves_the_source_queue_and_lands_on_the_target() {
    let (_dir, room) = rehome_room();
    let (target_dir, target_room) = rehome_room();
    let _ = &target_dir;
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut spec = job("rehome-me", Lane::Shared, 1.0);
    spec.movable = true;
    spec.key = Some("bench-77".into());
    spec.notify = Some("sub@amo".into());
    spec.est_secs = Some(600);
    write_json(&room.jobs_dir("queue").join("rehome-me.json"), &spec).unwrap();
    // The key referee holds the job at bmo.
    room.claim_key(&KeyClaim {
        key: "bench-77".into(),
        rig: "bmo".into(),
        id: "rehome-me".into(),
        notify: spec.notify.clone(),
        tenant: None,
    })
    .unwrap();
    // The target side "enqueue": write the spec into the second home's
    // queue, exactly what the remote `rig enqueue` would do there.
    fs::create_dir_all(target_room.jobs_dir("queue")).unwrap();
    let verdict = room
        .rehome("rehome-me", &spec, "bmo", "amo", |spec| {
            write_json(
                &target_room
                    .jobs_dir("queue")
                    .join(format!("{}.json", spec.id)),
                spec,
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert!(verdict.contains("bmo -> amo"), "{verdict}");
    assert!(!room.jobs_dir("queue").join("rehome-me.json").exists());
    assert!(!room.jobs_dir("queue").join("rehome-me.moving").exists());
    let moved: JobSpec = read_json(&target_room.jobs_dir("queue").join("rehome-me.json")).unwrap();
    assert_eq!(moved.id, "rehome-me");
    assert_eq!(moved.key.as_deref(), Some("bench-77"));
    assert_eq!(moved.notify.as_deref(), Some("sub@amo"));
    assert_eq!(moved.est_secs, Some(600));
    assert!(moved.movable);
    // The referee record follows: a same-key resubmit learns the new rig.
    let record: KeyRecord = read_json(
        &room
            .jobs_dir("keys")
            .join(format!("{}.json", key_file_name("bench-77"))),
    )
    .unwrap();
    assert_eq!(record.rig, "amo");
}

#[test]
fn a_failed_target_enqueue_restores_the_source_queue() {
    let (_dir, room) = rehome_room();
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let spec = job("stays-here", Lane::Shared, 1.0);
    write_json(&room.jobs_dir("queue").join("stays-here.json"), &spec).unwrap();
    let error = room
        .rehome("stays-here", &spec, "bmo", "amo", |_| {
            Err(anyhow::anyhow!("target unreachable"))
        })
        .unwrap_err();
    assert!(error.to_string().contains("stays in the bmo queue"));
    // Byte-identical: the spec is back under its own name, no debris.
    let restored: JobSpec = read_json(&room.jobs_dir("queue").join("stays-here.json")).unwrap();
    assert_eq!(restored.id, "stays-here");
    assert!(!room.jobs_dir("queue").join("stays-here.moving").exists());
}

#[test]
fn move_refusals_leave_the_queue_untouched() {
    let (_dir, room) = rehome_room();
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut exclusive = job("excl", Lane::Exclusive, 1.0);
    exclusive.verify = None;
    write_json(&room.jobs_dir("queue").join("excl.json"), &exclusive).unwrap();
    let mut verifier = job("ver", Lane::Shared, 1.0);
    verifier.verify = Some(VerifySpec {
        origin_job: "orig".into(),
        produced_on: "bmo".into(),
        manifest_blake3: blake3::hash(b"manifest").to_string(),
        baseline: baseline(),
    });
    write_json(&room.jobs_dir("queue").join("ver.json"), &verifier).unwrap();

    // Exclusive and verify refuse without --force-exclusive.
    assert!(room.move_job_local("excl", "amo", false).is_err());
    assert!(room.move_job_local("ver", "amo", false).is_err());
    assert!(room.jobs_dir("queue").join("excl.json").exists());
    assert!(room.jobs_dir("queue").join("ver.json").exists());
    // Same-rig target refuses.
    assert!(room.move_job_local("excl", "bmo", true).is_err());
    // Unknown job refuses.
    assert!(room.move_job_local("nope", "amo", false).is_err());
    // The queue still holds exactly the two specs.
    assert_eq!(json_files(&room.jobs_dir("queue")).len(), 2);
}

#[test]
fn move_key_refuses_a_foreign_id() {
    let (_dir, room) = rehome_room();
    room.claim_key(&KeyClaim {
        key: "k1".into(),
        rig: "bmo".into(),
        id: "job-1".into(),
        notify: None,
        tenant: None,
    })
    .unwrap();
    room.move_key("k1", "job-1", "amo").unwrap();
    assert!(room.move_key("k1", "job-2", "amo").is_err());
}

#[test]
fn movable_defaults_follow_the_submitter_shape() {
    let clean = vec!["cargo".to_string(), "test".to_string()];
    let homey = vec!["/Users/katopz/git/x/run.sh".to_string()];
    let scratchy = vec!["bash".to_string(), "/tmp/p095/run.sh".to_string()];
    // auto + Shared + clean paths: movable.
    assert!(default_movable(
        true,
        Lane::Shared,
        &clean,
        None,
        None,
        false
    ));
    // A named rig, Shared, clean paths: movable.
    assert!(default_movable(
        false,
        Lane::Shared,
        &clean,
        None,
        None,
        false
    ));
    // Exclusive named: pinned (a moved benchmark measures a different box).
    assert!(!default_movable(
        false,
        Lane::Exclusive,
        &clean,
        None,
        None,
        false
    ));
    // Rig-specific paths pin: a home path, a per-rig scratch dir.
    assert!(!default_movable(
        true,
        Lane::Shared,
        &homey,
        None,
        None,
        false
    ));
    assert!(!default_movable(
        true,
        Lane::Shared,
        &scratchy,
        None,
        None,
        false
    ));
    // A rig-specific cwd pins too.
    assert!(!default_movable(
        true,
        Lane::Shared,
        &clean,
        Some("/tmp/p095"),
        None,
        false
    ));
    // Verify runs always pin (the cell answers for its producing rig).
    assert!(!default_movable(
        true,
        Lane::Shared,
        &clean,
        None,
        None,
        true
    ));
}

// ── Issue 088: tenancy ──────────────────────────────────────

fn tenant_job(id: &str, tenant: &str, submitted_at: &str, est_secs: u64) -> JobSpec {
    let mut spec = job(id, Lane::Shared, 1.0);
    spec.tenant = Some(tenant.into());
    spec.submitted_at = submitted_at.into();
    spec.est_secs = Some(est_secs);
    spec
}

fn estimated_job(id: &str, lane: Lane, est_secs: u64, submitted_at: &str) -> JobSpec {
    let mut spec = job(id, lane, 1.0);
    spec.est_secs = Some(est_secs);
    spec.submitted_at = submitted_at.into();
    spec
}

fn quotas(rows: &[(&str, Option<usize>, Option<usize>)]) -> crate::tenant::TenantQuotas {
    rows.iter()
        .map(|(tenant, max_running, max_queued)| {
            (
                (*tenant).to_string(),
                crate::tenant::TenantQuota {
                    max_running: *max_running,
                    max_queued: *max_queued,
                },
            )
        })
        .collect()
}

fn ids(jobs: &[JobSpec]) -> Vec<&str> {
    jobs.iter().map(|job| job.id.as_str()).collect()
}

/// The pre-088 `sort_queue`, verbatim: what a build without tenancy
/// produces. A tenant-less queue must match it exactly.
fn incumbent_order(queue: &mut [JobSpec]) {
    queue.sort_by(|left, right| {
        let key = |job: &JobSpec| {
            let rank = match job.urgent {
                true => 0,
                false => 1 + job_tier(job.est_secs) as u8,
            };
            let est = match job.urgent {
                true => 0,
                false => job.est_secs.unwrap_or(EST_PLACEHOLDER_SECS),
            };
            (rank, est, job.submitted_at.clone())
        };
        key(left)
            .cmp(&key(right))
            .then_with(|| left.id.cmp(&right.id))
    });
}

fn key_claim(key: &str, id: &str, tenant: Option<&str>) -> KeyClaim {
    KeyClaim {
        key: key.into(),
        rig: "bmo".into(),
        id: id.into(),
        notify: Some(format!("{id}@m3")),
        tenant: tenant.map(str::to_string),
    }
}

// ── quotas ──

#[test]
fn a_tenant_at_its_running_cap_waits_even_when_it_fits() {
    // 16 cores, each job asks 1: everything fits on resources alone.
    let room = capacity(16.0, 0.0);
    let quota = quotas(&[("partner-a", Some(1), None)]);
    let queue = [
        tenant_job("a1", "partner-a", "t1", 3600),
        tenant_job("a2", "partner-a", "t2", 3600),
        tenant_job("b1", "partner-b", "t3", 3600),
    ];
    // a1 takes the single slot; a2 WAITS though it fits; b1 backfills.
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["a1", "b1"]
    );
    // With a1 already running, the next partner-a job still waits.
    let running = [tenant_job("a0", "partner-a", "t0", 3600)];
    assert_eq!(
        admit(&queue, &running, &room, false, true, &quota),
        vec!["b1"]
    );
}

#[test]
fn a_running_cap_is_released_when_the_tenants_job_ends() {
    let room = capacity(16.0, 0.0);
    let quota = quotas(&[("partner-a", Some(1), None)]);
    let queue = [
        tenant_job("a2", "partner-a", "t2", 3600),
        tenant_job("b1", "partner-b", "t3", 3600),
    ];
    let running = [tenant_job("a1", "partner-a", "t1", 3600)];
    // a1 runs: a2 is at the cap and waits.
    assert_eq!(
        admit(&queue, &running, &room, false, true, &quota),
        vec!["b1"]
    );
    // a1 ended (running is empty): the cap is free and a2 starts.
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["a2", "b1"]
    );
}

#[test]
fn jobs_admitted_in_the_same_pass_count_against_the_running_cap() {
    let room = capacity(16.0, 0.0);
    let quota = quotas(&[("partner-a", Some(2), None)]);
    let queue = [
        tenant_job("a1", "partner-a", "t1", 3600),
        tenant_job("a2", "partner-a", "t2", 3600),
        tenant_job("a3", "partner-a", "t3", 3600),
        tenant_job("a4", "partner-a", "t4", 3600),
    ];
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["a1", "a2"],
        "a tenant at 0 running cannot start its whole queue in one sweep"
    );
}

#[test]
fn a_tenant_cannot_park_more_than_its_queued_share_ahead_of_others() {
    let room = capacity(16.0, 0.0);
    let quota = quotas(&[("partner-a", None, Some(2))]);
    let queue = [
        tenant_job("a1", "partner-a", "t1", 3600),
        tenant_job("a2", "partner-a", "t2", 3600),
        tenant_job("a3", "partner-a", "t3", 3600),
        tenant_job("a4", "partner-a", "t4", 3600),
        tenant_job("b1", "partner-b", "t5", 3600),
    ];
    // a1 and a2 hold the share; a3/a4 wait beyond it; b1 still runs.
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["a1", "a2", "b1"]
    );
    // A waiting job occupies its share slot too: with a0 running under a
    // running cap of 1, a1 fills share slot 0, a2 slot 1, and a3 is past
    // the share — only partner-b's job starts.
    let both = quotas(&[("partner-a", Some(1), Some(2))]);
    let running = [tenant_job("a0", "partner-a", "t0", 3600)];
    let queue = [
        tenant_job("a1", "partner-a", "t1", 3600),
        tenant_job("a2", "partner-a", "t2", 3600),
        tenant_job("a3", "partner-a", "t3", 3600),
        tenant_job("b1", "partner-b", "t4", 3600),
    ];
    assert_eq!(
        admit(&queue, &running, &room, false, true, &both),
        vec!["b1"]
    );
}

#[test]
fn unset_tenant_jobs_are_never_quota_limited_and_exclusive_stays_agnostic() {
    let room = capacity(16.0, 0.0);
    // Rows that would lock the tenant out entirely if they applied.
    let quota = quotas(&[("partner-a", Some(0), Some(0))]);
    let queue = [job("p1", Lane::Shared, 1.0), job("p2", Lane::Shared, 1.0)];
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["p1", "p2"],
        "first-party traffic ignores every quota row"
    );
    // A tenant with no row is unlimited.
    let queue = [
        tenant_job("c1", "partner-c", "t1", 3600),
        tenant_job("c2", "partner-c", "t2", 3600),
    ];
    assert_eq!(
        admit(&queue, &[], &room, false, true, &quota),
        vec!["c1", "c2"]
    );
    // An Exclusive job is never quota-gated, and (post-flip) it LENDS: the
    // tenant-b shared job behind it starts beside it instead of waiting.
    let mut exclusive = tenant_job("ax", "partner-a", "t1", 3600);
    exclusive.lane = Lane::Exclusive;
    let queue = [exclusive, tenant_job("b1", "partner-b", "t2", 3600)];
    assert_eq!(
        admit(&queue, &[], &room, true, true, &quota),
        vec!["ax", "b1"],
        "quotas never gate an exclusive; lending fills the box beside it"
    );
}

// ── fairness ──

#[test]
fn fairness_boosts_the_longest_waiting_tenant_inside_a_tier_and_stays_deterministic() {
    // Hours tier for all three. partner-a floods with SHORT estimates
    // after partner-b's long job was already waiting.
    let mut queue = vec![
        tenant_job("a4", "partner-a", "t6", 600),
        tenant_job("a5", "partner-a", "t7", 600),
        tenant_job("b1", "partner-b", "t4", 7200),
    ];
    sort_queue(&mut queue);
    // PRE-REGISTERED CELL 1 — the boost: b1 (waiting since t4) outranks the
    // whole partner-a stream even though a4/a5 estimate shorter.
    assert_eq!(ids(&queue), ["b1", "a4", "a5"]);
    // The incumbent order would put the shorter estimates first and starve
    // b1 behind the stream — the monotony issue 088 names.
    let mut incumbent = queue.clone();
    incumbent_order(&mut incumbent);
    assert_eq!(ids(&incumbent), ["a4", "a5", "b1"]);
    // PRE-REGISTERED CELL 2 — determinism: any input permutation of the
    // same queue state yields the same order.
    for permutation in [[2usize, 0, 1], [1, 2, 0], [2, 1, 0]] {
        let mut shuffled: Vec<JobSpec> = permutation
            .iter()
            .map(|index| queue[*index].clone())
            .collect();
        sort_queue(&mut shuffled);
        assert_eq!(ids(&shuffled), ["b1", "a4", "a5"], "{permutation:?}");
    }
}

#[test]
fn two_tenants_interleave_under_one_tier_as_each_slot_frees() {
    // Two slots on the rig, each job takes one (2.5 cores so the
    // issue-139 reserve — min(5, 20%) = 0.5 — still leaves two 1-core
    // seats). a submitted everything first; b's job must not wait for a's
    // whole stream to drain once b has become the longest waiter.
    let room = capacity(2.5, 0.0);
    let a = |id: &str, at: &str| tenant_job(id, "partner-a", at, 7200);
    let b = |id: &str, at: &str| tenant_job(id, "partner-b", at, 7200);
    let mut state = vec![
        a("a1", "t1"),
        a("a2", "t2"),
        a("a3", "t3"),
        b("b1", "t4"),
        a("a4", "t5"),
    ];
    sort_queue(&mut state);
    assert_eq!(
        ids(&state),
        ["a1", "a2", "a3", "a4", "b1"],
        "a's stream ranks first while it holds the oldest waiting job"
    );
    let started = admit(&state, &[], &room, false, true, &NO_QUOTAS);
    assert_eq!(
        started,
        ["a1", "a2"],
        "two slots, both to the longest waiter"
    );
    // a1 ends: a still holds the oldest queued job (t2 is running, t3 is
    // queued), so a3 takes the free slot.
    let mut running = vec![a("a2", "t2")];
    state.retain(|job| !["a1", "a2"].contains(&job.id.as_str()));
    sort_queue(&mut state);
    assert_eq!(
        admit(&state, &running, &room, false, true, &NO_QUOTAS),
        vec!["a3"]
    );
    // a2 and a3 ended: a's oldest queued is now t5 and b's is t4 — b has
    // waited longest, so b1 takes the free slot ahead of a4.
    running.clear();
    state.retain(|job| job.id != "a3");
    sort_queue(&mut state);
    assert_eq!(
        ids(&state),
        ["b1", "a4"],
        "the boost follows the live queue state"
    );
    assert_eq!(
        admit(&state, &running, &room, false, true, &NO_QUOTAS),
        vec!["b1", "a4"]
    );
}

#[test]
fn urgent_jobs_stay_fifo_whatever_the_tenant_and_ties_pin_on_the_tenant_name() {
    let mut u1 = tenant_job("u1", "partner-zeta", "t3", 999);
    u1.urgent = true;
    let mut u2 = tenant_job("u2", "partner-alpha", "t4", 1);
    u2.urgent = true;
    let mut queue = vec![
        tenant_job("b-old", "partner-b", "t1", 7200),
        u2,
        tenant_job("a-old", "partner-a", "t2", 7200),
        u1,
        tenant_job("plain", "partner-c", "t0", 7200),
    ];
    sort_queue(&mut queue);
    // Urgents first, FIFO among themselves (human-ranked, no fairness
    // rank): u1 (t3) before u2 (t4) although alpha < zeta by name and u2's
    // estimate is tiny. Behind them the tier ranks by waiting age.
    assert_eq!(ids(&queue), ["u1", "u2", "plain", "b-old", "a-old"]);
    // Equal oldest timestamps pin the rank on the tenant name.
    let mut tied = vec![
        tenant_job("z1", "partner-zeta", "t1", 7200),
        tenant_job("a1", "partner-alpha", "t1", 7200),
    ];
    sort_queue(&mut tied);
    assert_eq!(ids(&tied), ["a1", "z1"]);
}

#[test]
fn fairness_stays_inside_its_tier() {
    // partner-b waited longest, but its job is in the days tier: the
    // minutes-tier job of the flooding tenant still runs first.
    let mut queue = vec![
        tenant_job("b-days", "partner-b", "t1", 3 * TIER_DAYS_SECS),
        tenant_job("a-min", "partner-a", "t9", 45),
    ];
    sort_queue(&mut queue);
    assert_eq!(ids(&queue), ["a-min", "b-days"]);
}

// ── byte identity ──

#[test]
fn unset_tenant_sort_and_admit_are_byte_identical() {
    // A mixed first-party queue: the fairness rank must tie everywhere.
    let mut queue = vec![
        job("unknown", Lane::Shared, 1.0),
        estimated_job("days", Lane::Exclusive, 3 * TIER_DAYS_SECS, "t1"),
        estimated_job("probe", Lane::Exclusive, 45, "t2"),
        estimated_job("sweep", Lane::Shared, 900, "t5"),
        estimated_job("canary", Lane::Exclusive, 1800, "t3"),
    ];
    queue[0].submitted_at = "t4".into();
    let mut expected = queue.clone();
    incumbent_order(&mut expected);
    let mut actual = queue.clone();
    sort_queue(&mut actual);
    assert_eq!(ids(&actual), ids(&expected));
    assert_eq!(
        ids(&actual),
        ["probe", "sweep", "canary", "unknown", "days"]
    );
    // Rotation-invariant: the order is a pure function of queue state.
    let mut rotated = queue.clone();
    rotated.rotate_left(2);
    sort_queue(&mut rotated);
    assert_eq!(ids(&rotated), ids(&actual));
    // Admit: quota rows exist for other tenants, first-party jobs ignore
    // them — the decision equals the no-quota decision.
    let quota = quotas(&[("partner-a", Some(0), Some(0))]);
    let capacity = capacity(16.0, 0.0);
    let running = [estimated_job("r", Lane::Shared, 4, "t0")];
    assert_eq!(
        admit(&queue, &running, &capacity, false, true, &quota),
        admit(&queue, &running, &capacity, false, true, &NO_QUOTAS)
    );
    assert_eq!(
        admit(&queue, &[], &capacity, true, true, &quota),
        admit(&queue, &[], &capacity, true, true, &NO_QUOTAS),
        "an exclusive head still blocks the line under quotas"
    );
}

#[test]
fn unset_tenant_records_serialize_byte_identically() {
    let spec = job("spec-1", Lane::Shared, 1.0);
    let bytes = String::from_utf8(serde_json::to_vec(&spec).unwrap()).unwrap();
    assert!(!bytes.contains("tenant"), "{bytes}");
    let line = JobLine {
        id: "line-1".into(),
        text: "t".into(),
        ..JobLine::default()
    };
    let bytes = String::from_utf8(serde_json::to_vec(&line).unwrap()).unwrap();
    assert!(!bytes.contains("tenant"), "{bytes}");
    let bytes = serde_json::to_string(&key_claim("k", "j", None)).unwrap();
    assert_eq!(bytes, r#"{"key":"k","rig":"bmo","id":"j","notify":"j@m3"}"#);
    assert_eq!(
        serde_json::to_string(&KeyOutcome::Claimed).unwrap(),
        r#"{"verdict":"claimed"}"#
    );
    assert_eq!(
        serde_json::to_string(&KeyOutcome::Duplicate {
            rig: "bmo".into(),
            id: "j".into()
        })
        .unwrap(),
        r#"{"verdict":"duplicate","rig":"bmo","id":"j"}"#
    );
}

// ── the referee ──

#[test]
fn referee_same_tenant_joins_and_cross_tenant_joins_refuse_typed() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    assert_eq!(
        room.claim_key(&key_claim("bench", "j1", Some("partner-a")))
            .unwrap(),
        KeyOutcome::Claimed
    );
    // Same tenant: joins exactly as before — a Duplicate that subscribes.
    assert_eq!(
        room.claim_key(&key_claim("bench", "j2", Some("partner-a")))
            .unwrap(),
        KeyOutcome::Duplicate {
            rig: "bmo".into(),
            id: "j1".into()
        }
    );
    // Cross-tenant: a typed refusal naming both tenants, and the record
    // is untouched — no subscriber added, owner unchanged, no fork.
    let refusal = room
        .claim_key(&key_claim("bench", "j3", Some("partner-b")))
        .unwrap();
    assert_eq!(
        refusal,
        KeyOutcome::CrossTenant {
            owner: Some("partner-a".into()),
            claimant: "partner-b".into()
        }
    );
    let record: KeyRecord = read_json(
        &dir.path()
            .join("jobs/keys")
            .join(format!("{}.json", key_file_name("bench"))),
    )
    .unwrap();
    assert_eq!(record.tenant.as_deref(), Some("partner-a"));
    assert_eq!(
        record.subscribers,
        vec!["j2@m3".to_string()],
        "the foreign claimant was never subscribed"
    );
    // The refusal survives the SSH hop as JSON (a lost verdict would read
    // as "orchestrator unreachable" and the job would queue anyway).
    assert_eq!(
        serde_json::to_string(&refusal).unwrap(),
        r#"{"verdict":"cross_tenant","owner":"partner-a","claimant":"partner-b"}"#
    );
    let wire = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&refusal).unwrap());
    assert_eq!(decode::<KeyOutcome>(&wire).unwrap(), refusal);
}

#[test]
fn unset_tenant_joins_keep_todays_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    // (None, None): today's behavior — a Duplicate that subscribes.
    assert_eq!(
        room.claim_key(&key_claim("plain", "j1", None)).unwrap(),
        KeyOutcome::Claimed
    );
    assert_eq!(
        room.claim_key(&key_claim("plain", "j2", None)).unwrap(),
        KeyOutcome::Duplicate {
            rig: "bmo".into(),
            id: "j1".into()
        }
    );
    // The record is byte-identical to a pre-tenancy one: no tenant key.
    let bytes = fs::read(
        dir.path()
            .join("jobs/keys")
            .join(format!("{}.json", key_file_name("plain"))),
    )
    .unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("tenant"));
    // (Some owner, None claimant): first-party joins any key, as before.
    assert_eq!(
        room.claim_key(&key_claim("owned", "k1", Some("partner-a")))
            .unwrap(),
        KeyOutcome::Claimed
    );
    assert_eq!(
        room.claim_key(&key_claim("owned", "k9", None)).unwrap(),
        KeyOutcome::Duplicate {
            rig: "bmo".into(),
            id: "k1".into()
        }
    );
}

#[test]
fn a_tenant_cannot_join_a_first_party_key() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    room.claim_key(&key_claim("first-party", "j1", None))
        .unwrap();
    // The owner side is None: the refusal still names both sides.
    assert_eq!(
        room.claim_key(&key_claim("first-party", "j2", Some("partner-b")))
            .unwrap(),
        KeyOutcome::CrossTenant {
            owner: None,
            claimant: "partner-b".into()
        }
    );
    assert_eq!(
        serde_json::to_string(&KeyOutcome::CrossTenant {
            owner: None,
            claimant: "partner-b".into()
        })
        .unwrap(),
        r#"{"verdict":"cross_tenant","owner":null,"claimant":"partner-b"}"#
    );
}

// ── surfaces ──

#[test]
fn rig_status_lines_and_the_census_carry_the_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    let running_dir = dir.path().join("jobs/running");
    let queued_dir = dir.path().join("jobs/queue");
    let done_dir = dir.path().join("jobs/done");
    for dir in [&running_dir, &queued_dir, &done_dir] {
        fs::create_dir_all(dir).unwrap();
    }
    let mut running = tenant_job(
        "01run00000000000000000000000000001",
        "partner-a",
        "t0",
        3600,
    );
    running.title = "zedia build".into();
    write_json(
        &running_dir.join(format!("{}.json", running.id)),
        &JobRecord {
            spec: running,
            executor_pid: std::process::id(),
            child_pid: None,
            co_tenants_peak: None,
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            cancel_actor: None,
            poison_last_seen: None,
            poison_first_at: None,
            decide_kept: false,
            poison_blips: Vec::new(),
            poison_tolerated: Vec::new(),
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            misclassification_hint: None,
            environment: None,
            measured: None,
            verify_outcome: None,
            launcher: None,
        },
    )
    .unwrap();
    let mut queued = tenant_job(
        "01qud00000000000000000000000000001",
        "partner-b",
        &backdated_rfc3339(7_200),
        600,
    );
    queued.title = "partner probe".into();
    write_json(&queued_dir.join(format!("{}.json", queued.id)), &queued).unwrap();
    let plain = job("01pln00000000000000000000000000001", Lane::Shared, 1.0);
    write_json(&queued_dir.join(format!("{}.json", plain.id)), &plain).unwrap();

    let summary = room.job_summary();
    let run = &summary.running[0];
    assert_eq!(run.tenant.as_deref(), Some("partner-a"));
    assert!(
        run.text.contains(" · tenant partner-a · zedia build"),
        "{}",
        run.text
    );
    // The first-party queued line is byte-identical to the old format.
    let first_party = summary
        .queued
        .iter()
        .find(|line| line.id == plain.id)
        .unwrap();
    assert_eq!(first_party.tenant, None);
    assert_eq!(
        first_party.text,
        format!(
            "#2 {} Shared 1c · hours · est - · {} · for -",
            short(&plain.id),
            plain.title
        )
    );
    let partner = summary
        .queued
        .iter()
        .find(|line| line.id == queued.id)
        .unwrap();
    assert_eq!(partner.tenant.as_deref(), Some("partner-b"));
    assert!(
        partner.text.starts_with(&format!(
            "#1 {} Shared 1c · tenant partner-b · hours · est 10m · partner probe",
            short(&queued.id)
        )),
        "{}",
        partner.text
    );
    // The census: one row per tenant, waited-vs-ran.
    let rows = &summary.tenants;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].tenant.as_str(), rows[0].running, rows[0].queued),
        ("partner-a", 1, 0)
    );
    assert_eq!(rows[0].oldest_waited_secs, None);
    assert_eq!(
        (rows[1].tenant.as_str(), rows[1].running, rows[1].queued),
        ("partner-b", 0, 1)
    );
    let waited = rows[1].oldest_waited_secs.unwrap();
    assert!((7_190..=7_210).contains(&waited), "oldest wait {waited}");
}

fn backdated_rfc3339(secs_ago: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds(secs_ago))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[test]
fn a_moved_job_carries_its_tenant_and_the_referee_record_follows() {
    let (_dir, room) = rehome_room();
    let (_target_dir, target_room) = rehome_room();
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut spec = job("rehome-tenant", Lane::Shared, 1.0);
    spec.tenant = Some("partner-a".into());
    spec.movable = true;
    spec.key = Some("bench-88".into());
    write_json(&room.jobs_dir("queue").join("rehome-tenant.json"), &spec).unwrap();
    room.claim_key(&KeyClaim {
        key: "bench-88".into(),
        rig: "bmo".into(),
        id: "rehome-tenant".into(),
        notify: None,
        tenant: spec.tenant.clone(),
    })
    .unwrap();
    fs::create_dir_all(target_room.jobs_dir("queue")).unwrap();
    let verdict = room
        .rehome("rehome-tenant", &spec, "bmo", "amo", |spec| {
            write_json(
                &target_room
                    .jobs_dir("queue")
                    .join(format!("{}.json", spec.id)),
                spec,
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
    assert!(verdict.contains("tenant partner-a"), "{verdict}");
    let moved: JobSpec =
        read_json(&target_room.jobs_dir("queue").join("rehome-tenant.json")).unwrap();
    assert_eq!(moved.tenant.as_deref(), Some("partner-a"));
    // The referee record kept the owner tenant through the re-point.
    let record: KeyRecord = read_json(
        &room
            .jobs_dir("keys")
            .join(format!("{}.json", key_file_name("bench-88"))),
    )
    .unwrap();
    assert_eq!(
        (record.rig.as_str(), record.tenant.as_deref()),
        ("amo", Some("partner-a"))
    );
}

#[cfg(unix)]
#[test]
fn lifecycle_mail_carries_the_tenant_and_first_party_mail_is_unchanged() {
    for (tenant, id) in [
        (Some("partner-a"), "01tnr000000000000000000000000001"),
        (None, "01pln000000000000000000000000002"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let mut spec = job(id, Lane::Shared, 0.0);
        spec.tenant = tenant.map(str::to_string);
        spec.notify = Some("sub".into());
        spec.argv = vec!["true".into()];
        let running = dir.path().join("jobs/running");
        fs::create_dir_all(&running).unwrap();
        write_json(&running.join(format!("{id}.starting")), &spec).unwrap();
        fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
        // A real addressee's inbox exists before its first job mail (issue
        // 061 reroutes a never-seen inbox to jobs-archive).
        let inbox = dir.path().join("inbox/sub");
        for sub in ["tmp", "new", "cur", "later"] {
            fs::create_dir_all(inbox.join(sub)).unwrap();
        }
        room.execute_job(id).unwrap();
        let bodies = fs::read_dir(inbox.join("new"))
            .unwrap()
            .flatten()
            .filter_map(|entry| read_json::<crate::Envelope>(&entry.path()))
            .map(|envelope: crate::Envelope| envelope.body)
            .collect::<Vec<_>>();
        let joined = bodies.join("\n");
        match tenant {
            Some(tenant) => {
                assert!(
                    joined.contains(&format!("STARTED on bmo (Shared lane), tenant {tenant}:")),
                    "{joined}"
                );
                assert!(
                    joined.contains(&format!("DONE on bmo (exit 0), tenant {tenant}:")),
                    "{joined}"
                );
            }
            None => {
                assert!(
                    joined.contains("STARTED on bmo (Shared lane): "),
                    "{joined}"
                );
                assert!(joined.contains("DONE on bmo (exit 0): "), "{joined}");
                assert!(!joined.contains("tenant"), "{joined}");
            }
        }
    }
}

#[test]
fn a_malformed_tenant_refuses_at_enqueue_and_never_queues() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("bmo").unwrap();
    for junk in ["", "partner a", "partner/a", "-lead", ".dot"] {
        let mut spec = job("bad-tenant", Lane::Shared, 1.0);
        spec.tenant = Some(junk.into());
        let error = room.enqueue_job(&spec).expect_err(junk);
        assert!(
            error.to_string().contains("--tenant"),
            "{junk:?}: {error:#}"
        );
    }
    let queue = room.jobs_dir("queue");
    assert!(
        !queue.exists() || json_files(&queue).is_empty(),
        "a refused spec never reaches the queue"
    );
}

// ── sprint!326 T10: exclusive-without-notify is refused at the queue door ──

#[test]
fn an_exclusive_job_without_notify_is_refused_at_the_queue_door() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let mut spec = job("01xnn000000000000000000000000001", Lane::Exclusive, 1.0);
    assert!(spec.notify.is_none());
    let error = room
        .enqueue_job(&spec)
        .expect_err("exclusive without notify must refuse");
    let message = format!("{error:#}");
    assert!(message.contains("--notify name@rig"), "{message}");
    assert!(message.contains("sprint!326 T10"), "{message}");
    assert!(
        !room
            .jobs_dir("queue")
            .join(format!("{}.json", spec.id))
            .exists(),
        "a refused spec never reaches the queue"
    );
    // The same spec WITH a notify target passes the door. The schedule step
    // itself refuses to spawn a kicker from a test binary (embedded host,
    // issue 040) — tolerated; the spec must be IN the queue.
    spec.notify = Some("watch-23@amo".into());
    if let Err(error) = room.enqueue_job(&spec) {
        assert!(
            !format!("{error:#}").contains("no notify"),
            "a notified exclusive job must pass the T10 door: {error:#}"
        );
    }
    assert!(
        room.jobs_dir("queue")
            .join(format!("{}.json", spec.id))
            .exists()
    );
}

#[test]
fn shared_jobs_and_verify_runs_keep_passing_without_notify() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    // Shared without notify: warned upstream, not refused — the owner's
    // fire-and-forget sweeps stay legal. (The schedule step's embedded-host
    // refusal is tolerated; the queue file is what this pins.)
    let shared = job("01xns000000000000000000000000001", Lane::Shared, 1.0);
    if let Err(error) = room.enqueue_job(&shared) {
        assert!(
            !format!("{error:#}").contains("no notify"),
            "a shared job must pass the T10 door: {error:#}"
        );
    }
    assert!(
        room.jobs_dir("queue")
            .join(format!("{}.json", shared.id))
            .exists()
    );
    // A verify run is forced exclusive by its manifest but its measured
    // cell lands in the orchestrator's ledger — recoverable without mail.
    let mut verify = job("01xnv000000000000000000000000001", Lane::Exclusive, 1.0);
    verify.verify = Some(VerifySpec {
        origin_job: "01xnvorigin".into(),
        produced_on: "bmo".into(),
        manifest_blake3: "a".repeat(64),
        baseline: Baseline {
            plan: "000".into(),
            commit: "deadbeef".into(),
            numbers: BTreeMap::new(),
            noise_floor: 0.0,
            source: "test".into(),
            arm: None,
        },
    });
    room.enqueue_job(&verify).unwrap_or_else(|error| {
        assert!(
            !format!("{error:#}").contains("no notify"),
            "a verify run must pass the T10 door: {error:#}"
        );
    });
    assert!(
        room.jobs_dir("queue")
            .join(format!("{}.json", verify.id))
            .exists()
    );
}

// ── sprint!326 T7: the dispatcher tune ──

fn est(mut spec: JobSpec, secs: u64) -> JobSpec {
    spec.est_secs = Some(secs);
    spec
}

fn line(id: &str, lane: &str, est_secs: Option<u64>) -> JobLine {
    JobLine {
        id: id.into(),
        text: format!("{id} {lane}"),
        title: Some(id.into()),
        lane: Some(lane.into()),
        position: None,
        minutes: None,
        notify: None,
        poisoned: 0,
        poison_last_seen: None,
        est_secs,
        urgent: false,
        base_est_secs: None,
        needs_cores: Some(1.0),
        needs_caps: Vec::new(),
        movable: false,
        tenant: None,
        load_invariant: false,
        isolated: None,
        gpu_serial: false,
    }
}

#[test]
fn starvation_reason_names_the_head_and_the_starved_count() {
    // The sprint!346 shape, post-flip: nothing running, box not quiet, an
    // ISOLATED exclusive heads the queue (it arms the drain), and the long
    // shared jobs behind it cannot start until the box drains.
    let mut head = line("0199a7a8", "Exclusive", Some(1800));
    head.isolated = Some(true);
    let queue = [
        head,
        line("28ab88f2", "Shared", Some(2700)),
        line("3b6cf037", "Shared", None),
        line("4d7d105c", "Shared", Some(BACKFILL_MAX_EST_SECS)),
    ];
    let reason = starvation_reason(&queue, 0, false).unwrap();
    assert!(reason.contains("3 queued job(s)"), "{reason}");
    assert!(reason.contains("head 0199a7a8 Exclusive"), "{reason}");
    // A quiet box, or any managed job running, is not starvation.
    assert!(starvation_reason(&queue, 0, true).is_none());
    assert!(starvation_reason(&queue, 1, false).is_none());
    // A queue the backfill wave can fully serve never reads as starved.
    let short = [
        line("5e8e1a2b", "Shared", Some(BACKFILL_MAX_EST_SECS)),
        line("6f9f2b3c", "Shared", Some(60)),
    ];
    assert!(starvation_reason(&short, 0, false).is_none());
    // An empty queue has no head to name.
    assert!(starvation_reason(&[], 0, false).is_none());
    // A LENDING head (pre-flip or explicit) arms no drain: the long shared
    // jobs behind it are servable (fits), so no starvation — even though
    // the exclusive itself waits on quiet.
    let lending_head = [
        line("7aabbccd", "Exclusive", Some(1800)),
        line("8ddeeff0", "Shared", Some(7200)),
    ];
    assert!(
        starvation_reason(&lending_head, 0, false).is_none(),
        "a lending exclusive starves nothing: shared flows beside it"
    );
}

fn submitted_ago(mut spec: JobSpec, now: chrono::DateTime<chrono::Utc>, secs: i64) -> JobSpec {
    spec.submitted_at =
        (now - chrono::Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    spec
}

#[test]
fn t7c_short_estimated_shared_jobs_backfill_one_wave_past_a_contention_blocked_exclusive() {
    let queue = [
        est(isolated_job("x", 1.0), 4 * 3600),
        est(job("short", Lane::Shared, 2.0), 20 * 60),
        job("unestimated", Lane::Shared, 2.0),
        est(job("long", Lane::Shared, 2.0), 2 * 3600),
        est(isolated_job("x2", 1.0), 10 * 60),
        est(job("short2", Lane::Shared, 2.0), BACKFILL_MAX_EST_SECS),
    ];
    let idle = capacity(16.0, 1.0);
    let blocked = AdmitPolicy {
        contention_blocked: true,
        now: None,
        ..AdmitPolicy::default()
    };
    assert_eq!(
        admit_with(&queue, &[], &idle, false, true, &NO_QUOTAS, &blocked),
        vec!["short", "short2"],
        "only DECLARED short estimates pass the head; a second exclusive never starts"
    );
    // One wave: once anything managed runs, the head's old rule holds again.
    let running = [est(job("short", Lane::Shared, 2.0), 20 * 60)];
    assert!(
        admit_with(
            &queue[..4],
            &running,
            &idle,
            false,
            true,
            &NO_QUOTAS,
            &blocked
        )
        .is_empty()
    );
    // Cooling down after an exclusive: no backfill (the head is next).
    assert!(admit_with(&queue, &[], &idle, false, false, &NO_QUOTAS, &blocked).is_empty());
    // Without the signal (the default policy) the pre-T7 rule: nothing starts.
    assert!(admit(&queue, &[], &idle, false, true, &NO_QUOTAS).is_empty());
    // A quiet rig starts the head itself, never a backfill.
    assert_eq!(
        admit_with(&queue, &[], &idle, true, true, &NO_QUOTAS, &blocked),
        vec!["x"]
    );
}

#[test]
fn t7a_a_longer_tier_exclusive_yields_to_a_shorter_tier_job_waiting_on_capacity_within_its_estimate()
 {
    let now = chrono::Utc::now();
    // The 4090 shape: a 30 m (hours tier) job that does not fit yet, a 34 h
    // (days tier) exclusive behind it.
    let mut waiting = est(job("p485", Lane::Shared, 1.0), 30 * 60);
    waiting.needs.gpu_mem_gb = 20.0;
    let queue = |waited: i64| {
        [
            submitted_ago(waiting.clone(), now, waited),
            est(job("i1254", Lane::Exclusive, 1.0), 34 * 3600),
        ]
    };
    let mut idle = capacity(16.0, 0.0);
    idle.gpu_free_gb = Some(4.0);
    let policy = AdmitPolicy {
        contention_blocked: false,
        now: Some(now),
        ..AdmitPolicy::default()
    };
    assert!(
        admit_with(&queue(5 * 60), &[], &idle, true, true, &NO_QUOTAS, &policy).is_empty(),
        "inside its estimate the shorter-tier job holds the days-tier head"
    );
    assert_eq!(
        admit_with(&queue(31 * 60), &[], &idle, true, true, &NO_QUOTAS, &policy),
        vec!["i1254"],
        "past its estimate the hold lapses — a never-fitting job cannot deadlock the head"
    );
    // Same tier never holds (FIFO-by-estimate inside a tier is sort_queue's job).
    let same_tier = [
        submitted_ago(waiting.clone(), now, 60),
        est(job("x", Lane::Exclusive, 1.0), 2 * 3600),
    ];
    assert_eq!(
        admit_with(&same_tier, &[], &idle, true, true, &NO_QUOTAS, &policy),
        vec!["x"]
    );
    // An urgent head is never held; an unreadable stamp never holds.
    let mut urgent = queue(60);
    urgent[1].urgent = true;
    assert_eq!(
        admit_with(&urgent, &[], &idle, true, true, &NO_QUOTAS, &policy),
        vec!["i1254"]
    );
    let mut garbled = queue(60);
    garbled[0].submitted_at = "not a time".into();
    assert_eq!(
        admit_with(&garbled, &[], &idle, true, true, &NO_QUOTAS, &policy),
        vec!["i1254"]
    );
    // The default policy keeps the pre-T7 order.
    assert_eq!(
        admit(&queue(60), &[], &idle, true, true, &NO_QUOTAS),
        vec!["i1254"]
    );
}

#[test]
fn t7b_a_kicker_pid_without_a_heartbeat_is_stale_even_when_the_pid_is_live() {
    let fresh = Some(Duration::from_secs(25));
    let old = Some(KICKER_STALE);
    assert_eq!(kicker_state(None, fresh), KickerState::Absent);
    assert_eq!(kicker_state(Some(true), fresh), KickerState::Live);
    assert_eq!(kicker_state(Some(true), None), KickerState::Live);
    assert!(matches!(
        kicker_state(Some(false), fresh),
        KickerState::Stale(_)
    ));
    assert!(
        matches!(kicker_state(Some(true), old), KickerState::Stale(_)),
        "a reused/hung pid past the heartbeat window must be replaced"
    );
}

#[test]
fn exec_trigger_window_is_the_thirty_minute_start_net() {
    use super::exec_end_boundary;
    // The window is the START safety net only — never the run's bound
    // (deleting an expired registration leaves a live instance running,
    // measured 2026-12-09). Thirty minutes bounds the finished job's
    // registration; the PT72H ExecutionTimeLimit governs the instance.
    assert_eq!(exec_end_boundary(), chrono::Duration::minutes(30));
}

// ── Issue 144: the low-priority demote preserves the honest estimate ──

#[test]
fn i144_demote_preserves_the_base_estimate_and_restore_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    fs::create_dir_all(room.jobs_dir("queue")).unwrap();
    let mut spec = job("q-dem", Lane::Exclusive, 5.0);
    spec.est_secs = Some(4 * 3600);
    spec.submitted_at = "2026-12-17T01:00:00+00:00".into();
    let path = room.jobs_dir("queue").join("q-dem.json");
    write_json(&path, &spec).unwrap();
    let read = || -> JobSpec { read_json(&path).unwrap() };

    // The boss demote: est rewritten to the 24h days-tier target. The
    // honest 4h must survive in base_est_secs (the est-loss fix).
    room.set_job(
        "q-dem",
        Some(crate::jobs::TIER_DAYS_SECS),
        None,
        &SeatReclass::default(),
    )
    .unwrap();
    let demoted = read();
    assert_eq!(demoted.est_secs, Some(crate::jobs::TIER_DAYS_SECS));
    assert_eq!(
        demoted.base_est_secs,
        Some(4 * 3600),
        "the honest estimate survives the demote"
    );

    // A second re-tier keeps the EARLIEST base (no chains of lost bases).
    room.set_job(
        "q-dem",
        Some(crate::jobs::TIER_DAYS_SECS + 3600),
        None,
        &SeatReclass::default(),
    )
    .unwrap();
    assert_eq!(read().base_est_secs, Some(4 * 3600));

    // The de-jam restore (rig set --est back to the honest value) clears
    // the demote marker.
    room.set_job("q-dem", Some(4 * 3600), None, &SeatReclass::default())
        .unwrap();
    let restored = read();
    assert_eq!(restored.est_secs, Some(4 * 3600));
    assert_eq!(
        restored.base_est_secs, None,
        "a restore below the days boundary clears the marker"
    );

    // A plain re-tier below the boundary never created a marker in the
    // first place.
    room.set_job("q-dem", Some(1800), None, &SeatReclass::default())
        .unwrap();
    assert_eq!(read().base_est_secs, None);
}

// ── sprint!548 ───────────────────────────────────────────────────────

#[test]
fn utilization_an_isolated_exclusive_waits_behind_a_running_shared() {
    // sprint!548 T1's literal fixture, post-flip vocabulary: the ISOLATED
    // exclusive is the only seat that waits for the Shared lane to empty.
    // A running shared job holds the box, so the queued isolated head —
    // and everything behind it — waits for the shared job's end notice.
    let running = [job("s1", Lane::Shared, 5.0)];
    let queue = [isolated_job("x1", 5.0), job("a", Lane::Shared, 5.0)];
    assert!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        )
        .is_empty(),
        "an isolated queued exclusive behind a running shared waits; nothing starts"
    );
    // The lending default deliberately does NOT wait (owner decree
    // 2026-12-17): it starts into the reserve beside the shared job and
    // the shared queue keeps flowing.
    let queue = [lend_job("x1", 5.0), job("a", Lane::Shared, 5.0)];
    assert_eq!(
        admit(
            &queue,
            &running,
            &capacity(30.0, 0.0),
            true,
            true,
            &NO_QUOTAS
        ),
        vec!["x1", "a"],
        "a lending exclusive starts beside the running shared"
    );
}

#[test]
fn cancel_as_overrides_an_unbound_identity() {
    // sprint!548 T2 — a console lane has no bound identity: without the
    // override the actor would read the bare `unknown`. `--as` names the
    // caller, and the name rides the same inbox@rig shape a bound
    // identity gets.
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let running = dir.path().join("jobs/running");
    fs::create_dir_all(&running).unwrap();
    let spec = job("01ca5000000000000000000000000001", Lane::Exclusive, 0.0);
    let record = JobRecord {
        spec: spec.clone(),
        executor_pid: std::process::id(),
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: None,
        outcome: None,
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: None,
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    write_json(&running.join(format!("{}.json", spec.id)), &record).unwrap();
    let verdict = room
        .cancel_job_as(&spec.id, Some("lane7"))
        .expect("an --as cancel lands");
    assert!(verdict.contains("lane7@amo"), "{verdict}");
    let sidecar: super::CancelActor = read_json(&running.join(format!("{}.cancel.actor", spec.id)))
        .expect("the actor sidecar exists beside the marker");
    assert_eq!(sidecar.name, "lane7@amo");
    assert_eq!(sidecar.how, "cli");
}

#[test]
fn cancel_as_refuses_an_invalid_inbox_name() {
    // The override rides the inbox-name guard: a junk --as is refused at
    // the CLI seam, never recorded as a mangled actor name.
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let error = room
        .cancel_job_as("01ca5000000000000000000000000002", Some("bad name!"))
        .expect_err("an invalid --as name is refused");
    assert!(error.to_string().contains("invalid name"), "{error}");
}

#[test]
fn rig_log_names_the_canceller_when_the_record_carries_one() {
    // sprint!548 T2 — the attribution is readable from `rig log`, not only
    // from the end mail. Silent when no record or no actor: the trailer
    // never invents an attribution.
    let dir = tempfile::tempdir().unwrap();
    let room = Mailroom::new(dir.path().to_path_buf());
    room.init("amo").unwrap();
    let done = dir.path().join("jobs/done");
    fs::create_dir_all(&done).unwrap();
    fs::create_dir_all(room.jobs_dir("logs")).unwrap();
    let spec = job("01ca5000000000000000000000000003", Lane::Exclusive, 0.0);
    fs::write(
        room.jobs_dir("logs").join(format!("{}.log", spec.id)),
        "step 1\nstep 2\n",
    )
    .unwrap();
    let mut record = JobRecord {
        spec: spec.clone(),
        executor_pid: std::process::id(),
        child_pid: None,
        co_tenants_peak: None,
        started_at: now(),
        ended_at: Some(now()),
        outcome: Some("cancelled".into()),
        exit_code: None,
        poisoned: Vec::new(),
        cancel_actor: Some(super::CancelActor {
            name: "zed-canceller@bmo".into(),
            how: "cli".into(),
            at: Some(now()),
        }),
        poison_last_seen: None,
        poison_first_at: None,
        decide_kept: false,
        poison_blips: Vec::new(),
        poison_tolerated: Vec::new(),
        vm_exempt: Vec::new(),
        vm_shared: Vec::new(),
        misclassification_hint: None,
        environment: None,
        measured: None,
        verify_outcome: None,
        launcher: None,
    };
    write_json(&done.join(format!("{}.json", spec.id)), &record).unwrap();
    let log = room.job_log(&spec.id, 40).unwrap();
    assert!(log.contains("step 2"), "{log}");
    assert!(
        log.contains("CANCELLED BY: zed-canceller@bmo (cli)"),
        "{log}"
    );
    // No actor -> no trailer, never an invented one.
    record.cancel_actor = None;
    write_json(&done.join(format!("{}.json", spec.id)), &record).unwrap();
    let plain = room.job_log(&spec.id, 40).unwrap();
    assert!(!plain.contains("CANCELLED BY"), "{plain}");
}

/// amo 2026-12-18: one unmanaged 1-core process (plan494_t4ab_cell) kept
/// the box "not quiet"; every lending exclusive refused and an isolated
/// head drained the managed queue it could never start behind, so 14 jobs
/// sat queued at load 3.6/30.
#[test]
fn foreign_contention_never_idles_lending_seats_or_drains_for_a_blocked_isolated_head() {
    let now = chrono::Utc::now();
    let running = [est(job("over", Lane::Shared, 1.0), 45)];
    let queue = [
        est(lend_job("lend_short", 2.0), 55),
        submitted_ago(est(isolated_job("iso", 4.0), 720), now, 600),
        est(job("shared", Lane::Shared, 5.0), 32 * 60),
        est(lend_job("lend_long", 12.0), 5400),
    ];
    let policy = AdmitPolicy {
        now: Some(now),
        drain_horizon_secs: drain_horizon([(Some(45), 240)]),
        ..AdmitPolicy::default()
    };
    let room = capacity(30.0, 1.0);
    assert_eq!(
        admit_with(&queue, &running, &room, false, true, &NO_QUOTAS, &policy),
        vec!["lend_short", "shared", "lend_long"],
        "foreign load is capacity, not a veto: lending seats and the queue flow"
    );
    // Quiet box: the drain is real, so the long Shared job behind the
    // isolated head holds (lending seats keep their pre-existing lane rule).
    assert_eq!(
        admit_with(&queue, &running, &room, true, true, &NO_QUOTAS, &policy),
        vec!["lend_short", "lend_long"],
    );
    // Past the grace the drain arms even under foreign churn (no starvation).
    let aged = [
        submitted_ago(
            est(isolated_job("iso", 4.0), 720),
            now,
            ISOLATED_FOREIGN_GRACE_SECS as i64 + 60,
        ),
        est(job("shared", Lane::Shared, 5.0), 32 * 60),
    ];
    assert!(admit_with(&aged, &running, &room, false, true, &NO_QUOTAS, &policy).is_empty());
    // The lending ask still has to fit the cores the foreign load leaves.
    let busy = capacity(30.0, 29.0);
    assert!(
        admit_with(&queue[..1], &[], &busy, false, true, &NO_QUOTAS, &policy).is_empty(),
        "29 of 30 cores busy: a 2-core lending seat waits"
    );
}

#[test]
fn drain_reason_says_the_queue_flows_while_foreign_contention_blocks_the_isolated_head() {
    let queue = [JobLine {
        id: "7821e228-0000".into(),
        lane: Some("Exclusive".into()),
        isolated: Some(true),
        ..JobLine::default()
    }];
    let reason = super::drain_reason(&queue, 1, false).unwrap();
    assert!(reason.contains("foreign contenders"), "{reason}");
}

#[test]
fn the_memory_guard_stops_the_job_that_panicked_bmo_and_honours_a_declared_need() {
    assert!(76.1 > memory_kill_limit_gb(0.0, 96.0));
    assert_eq!(memory_kill_limit_gb(24.0, 96.0), 72.0);
    assert_eq!(memory_kill_limit_gb(80.0, 96.0), 80.0);
    assert!(memory_kill_limit_gb(500.0, 96.0) < 96.0 - MEM_HEADROOM_GB);
}

#[cfg(unix)]
#[test]
fn tree_rss_counts_the_tree_it_is_asked_about() {
    let own = rig::tree_rss_gb(std::process::id()).unwrap();
    assert!(own > 0.0 && own < rig::memory_total_gb().unwrap(), "{own}");
}
