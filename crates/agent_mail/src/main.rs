use agent_mail::{Address, Mailroom, decode_payload, render, render_listing};
use anyhow::{Context as _, Result, bail};
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

const USAGE: &str = "\
agent-mail — message coding agents on other machines (and this one) over SSH

USAGE:
  agent-mail send [<name@rig | *@rig | all@rig> | --to ADDR] [--from NAME] [--reply-to ID]
                       [--at WHEN] [--mode urgent|steering|fyi|queued] [--no-witness] [--via-boss] [--provider P]
                       [MESSAGE...]
                       a body pairing a commit sha with remote-state words (origin, pushed,
                       erased, ...) gets a witness footer: each sha checked against the
                       cwd's git checkout (local refs, no network) or marked UNVERIFIED
                       (sprint!438); --no-witness skips it
                       MESSAGE defaults to stdin; everything after a bare `--` is message
                       text (so bodies may start with `-`); `*@rig` = first free agent
                       there (ONE agent); its receipt names the taker's provider and wake
                       path, or says `parked in _any: no-wakeable-candidate` when no live
                       agent could take it (the first claimant does); --via-boss sends
                       such mail to the boss inbox instead; --provider codex|claude|glm
                       restricts `*@rig` to live agents of that provider;
                       `all@rig` = broadcast, every agent on that rig gets a copy — refused
                       with the default mode (see below): broadcasts must say `fyi` (no wake)
                       or `urgent`/`steering` (wakes everyone) explicitly.
                       --at schedules it (30m, 8h, 2d, 23:45, or RFC 3339): it lands, and
                       wakes the recipient, only then. Send to yourself for a timed wake-up
                       instead of a sleep loop.
                       --mode (default queued): urgent interrupts a mid-turn recipient's
                       running turn and delivers now; steering and queued both end its turn
                       at the next message boundary and deliver then (a busy park until the
                       natural end read as a swallow — issue 105).
                       fyi never wakes an idle recipient: it is parked and read at its next
                       natural turn boundary — the right mode for broadcast FYIs. Cost note:
                       on a busy rig each ACTIVE agent still spends one boundary turn per
                       fyi batch; idle ones pay nothing.
                       The receipt names the `*@rig` agent that actually took the mail.
  agent-mail recv [--as NAME]...   claim and print your mail (also the rig-wide `*` box)
  agent-mail peek [--as NAME]...   print pending mail without claiming it
  agent-mail scheduled [--as NAME]... [--cancel ID | --dead-letter ID]
                                   print your scheduled (not yet due) mail; --cancel removes
                                   one (full id or its last 8+ chars); --dead-letter retires
                                   a claimed-unconfirmed wake you already handled, so it is
                                   not redelivered (kept in the inbox's dead/)
  agent-mail whoami                your address (Claude session name, or $AGENT_MAIL_NAME)
  agent-mail register [--release] <name>  give this Claude session a stable extra inbox
                                   (`zed@rig`); refused while a live session holds it,
                                   lapses when this session's process exits
  agent-mail forward <from> <to>   repoint local inbox <from> (and its pending mail) at <to>,
                                   for a lane whose live session its continuation links missed
  agent-mail rigs                  list rigs and time an SSH round trip to each
  agent-mail init <rig>            name this rig in ~/.agent-mail/rigs.json
  agent-mail claude-hook [--wait]  Claude Code hook (PostToolUse/UserPromptSubmit; --wait for async Stop)
  agent-mail top [SECS]            terminal UI: rigs, jobs, live job log, mail (read-only)
  agent-mail rig status [RIG...] [--json] [--watch [SECS]]
                                   what every rig is busy with: heavy processes (riir-ai's
                                   contender rules), agents, cpu%/load, memory, disk, power,
                                   GPU, job counts, `not quiet:` reasons (unmanaged heavy
                                   work — the benchmark-cleanliness signal), and the
                                   starvation line (jobs above the 30m backfill cap while
                                   the box is not quiet, issue 100)
  agent-mail rig run <RIG|auto> [--shared|--exclusive] [--key K] [--title T] [--cores N]
                                   [--mem GB] [--gpu-mem GB] [--load-invariant] [--gpu-serial]
                                   [--no-cap]
                [--mem GB] [--gpu-mem GB] [--needs cuda,metal] [--timeout 2h]
                [--est 30m] [--urgent] [--worktree repo@sha] [--mirror lib@sha2,...]
                [--allow-big-mirror] [--cwd DIR]
                [--notify name@rig[,name@rig...]] [--notify-mode M] [--verify-manifest FILE]
                [--movable|--pin] [--tenant NAME] -- <command>
                                   queue a job: shared jobs run when resources fit, an
                                   exclusive one waits for a quiet empty rig; mail on
                                   start/poison/end (pass --notify — without it nobody
                                   is mailed; comma-separate several name@rig targets,
                                   every one is mailed, sprint!463 T2); same --key
                                   twice = one run (amo referees).
                                   --est is the proposer's wall-clock estimate: the queue
                                   runs in tiers (minutes < hours < days), shortest first
                                   inside a tier — always estimate. --urgent jumps every
                                   tier (FIFO among urgents) and demands the human-approved
                                   `[urgent]` prefix in the title.
                                   --movable/--pin (issue 085): whether the watchdog may
                                   re-home this QUEUED job to an idle rig that fits. Default:
                                   movable for `auto` submits and Shared jobs with no rig-
                                   specific path in the command; pinned otherwise. Pinned
                                   jobs still get the idle-rig mail; they just never move
                                   themselves.
                                   --verify-manifest pins the manifest's command + repo@sha,
                                   forces exclusive, refuses the producing rig, reads the
                                   result file it names, and posts a ratio-to-baseline row
                                   to the orchestrator's verify ledger (issue 055)
                                   --worktree repo@sha: cwd is the worktree ROOT (the repo
                                   tree itself) — do not `cd <repo>`; `--cwd DIR` joins inside
                                   it; CARGO_TARGET_DIR is preset to <worktree>.target (an
                                   in-script export overrides). The worktree sits beside the
                                   source repo so `../<sibling>` path deps resolve to the real
                                   sibling checkouts; single-repo scope — only the named repo
                                   is worktree-added (issues 087/093)
                                   --mirror lib@sha2,render@sha3 (issue 095; needs --worktree; repeated
                                   flags append, sprint!430): pin
                                   the siblings too. The primary AND each sibling are worktree-
                                   added under ONE per-job root as <root>/<repo>, so `../lib`
                                   resolves to the MIRRORED lib, never a live checkout. This
                                   changes the cwd: it is the ROOT — `cd <repo>` from it works
                                   (the shape gate scripts know); `--cwd DIR` joins under the
                                   changes the cwd: it is the ROOT — `cd <repo>` from it works (the shape gate scripts know); `--cwd DIR` joins under
                                   the root. CARGO_TARGET_DIR is the primary's <worktree>.target;
                                   each worktree has its own, listed space-separated as
                                   repo=<dir> in AGENT_MAIL_MIRROR_TARGETS (root in
                                   AGENT_MAIL_MIRROR_ROOT). Every repo@sha is probed on the
                                   target at submit — one bounded probe, against the rig's
                                   configured `git_root` (rigs.json, default `$HOME/git`) — and
                                   an unresolvable one refuses naming it. A path dep in the primary's Cargo.toml
                                   that leaves the mirror, or names an undeclared sibling, fails
                                   the job at start. The mirror set joins the --key identity.
                                   Refused: duplicate siblings, the primary listed as a sibling,
                                   more than 8 siblings without --allow-big-mirror (each is a
                                   checkout-sized clone — mind the disk, and say so in --est).
                                   --tenant NAME (issue 088): who the job runs for. Unset = your
                                   own first-party traffic (no quota, no fairness rank, no join
                                   restriction). A tenant job is accounted per rig against that
                                   rig's `tenant_quotas` rows in rigs.json (max_running Shared
                                   jobs, max_queued share), ranks in the queue by how long its
                                   tenant has waited, shows on `rig status`, and may join a
                                   `--key` run its own tenant owns — never another tenant's.
  agent-mail rig reconcile [RIG] [--grace 15m]
                                   sprint!474 phantom-booking sweep: every awaited
                                   job (a booking an inbox here still waits on) older
                                   than the grace window with NO queue/running record
                                   on its target rig is named and its awaiting inbox
                                   mailed a loud warning — a start mail can never
                                   arrive for a booking the rig never registered.
                                   Booking lanes run this on their first wake.
  agent-mail rig cancel <RIG> <ID> [--as NAME] | rig keep <RIG> <ID> | rig log <RIG> <ID> [LINES]
                                   keep answers a POISON mail's decide window: the runner
                                   never auto-cancels the run (sprint!326 T5); cancel re-runs.
                                   --as names the caller's inbox on a console lane (sprint!548 T2):
                                   the cancel record carries NAME@<self rig>, never `unknown`.
  agent-mail rig set <RIG> <ID> [--est 30m] [--urgent|--deurgent]
                                   [--cores N] [--mem GB] [--shared|--exclusive]
                                   [--load-invariant] [--gpu-serial]
                                   re-tier or re-class a QUEUED job in place: new order or
                                   new seat ask without a cancel — id, key, and notifies
                                   all survive. This is how the orchestrator rearranges a
                                   jammed queue (issue 139: --load-invariant on an
                                   exclusive keeps the seat + poison defense but drops
                                   the quiet requirement; --gpu-serial needs --gpu-mem).
  agent-mail rig sync [--dry-run] [--root PATH]
                                   fast-forward this rig's ~/git clones (issue 086); dirty,
                                   unpushed and live-checkout clones are only reported. The
                                   watchdog queues it on every job rig every 30 min.
  agent-mail rig branch-check [--root PATH] [--idle-hours N] [--no-test] [--no-mail]
                                   test-rebase every parked origin branch (unmerged, idle
                                   > N h, default 24) onto origin/develop in a throwaway
                                   detached worktree + check/test its touched crates; mails
                                   CLEAN+GREEN / CLEAN+RED / CONFLICT to the orchestrator.
                                   Never pushes; no branch ref moves. Watchdog: daily.
  agent-mail rig move <RIG> <ID> <TARGET|auto> [--force-exclusive]
                                   re-home a QUEUED job to another rig (issue 085): id, key,
                                   notify, est, and title all survive; the key's referee
                                   follows; running and Exclusive jobs refuse (--force-
                                   exclusive overrides the latter; a moved benchmark measures
                                   a different box). `auto` picks the best fitting rig via
                                   the same fit check `rig run auto` uses; every refusal
                                   leaves the source queue untouched.
  agent-mail rig watch [--once|--force]   orchestrator watchdog tick (zero tokens unless an
                                   incident is new); --install writes the launchd job,
                                   --interval MIN sets the tick interval (default 10)
  agent-mail flush                 retry mail parked for unreachable rigs now
  agent-mail deliver <payload>     receiving side of a remote send (run over SSH)
  agent-mail version

State: $AGENT_MAIL_HOME (default ~/.agent-mail). Rigs: ~/.agent-mail/rigs.json.";

fn main() {
    // Before subcommand dispatch: `rig exec`/`rig kick` executors count as
    // standalone too (issue 040).
    agent_mail::jobs::mark_standalone_process();
    match run(std::env::args().skip(1).collect()) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("agent-mail: {error:#}");
            std::process::exit(1);
        }
    }
}

/// The inboxes `--cancel`/`--dead-letter` may touch: every named inbox
/// minus the implicit `_any`, plus `_any` when the operator named it
/// explicitly (directly or as the `*@<rig>` park spelling). The shared
/// park is nobody's own, so a bare cancel never reaches it — but the
/// parked broadcast litter has no other CLI exit (katgpt-rs issue 1284
/// row 7), which is why an explicit `_any` opts in.
fn maintenance_inboxes(names: &[String], explicit_any: bool) -> Vec<String> {
    let mut own: Vec<String> = names
        .iter()
        .filter(|name| name.as_str() != agent_mail::ANY_NAME)
        .cloned()
        .collect();
    if explicit_any && !own.iter().any(|name| name.as_str() == agent_mail::ANY_NAME) {
        own.push(agent_mail::ANY_NAME.to_string());
    }
    own
}

fn run(args: Vec<String>) -> Result<i32> {
    let room = Mailroom::from_env()?;
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("send") => send(&room, args.collect()),
        Some(command @ ("recv" | "peek" | "scheduled")) => {
            let mut names = vec![agent_mail::ANY_NAME.to_string()];
            let mut explicit = Vec::new();
            let mut cancel = None;
            let mut dead_letter = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--as" => explicit.push(args.next().context("--as needs a name")?),
                    "--cancel" if command == "scheduled" => {
                        cancel = Some(args.next().context("--cancel needs a mail id")?)
                    }
                    "--dead-letter" if command == "scheduled" => {
                        dead_letter = Some(args.next().context("--dead-letter needs a mail id")?)
                    }
                    other => bail!("unexpected argument {other:?}\n\n{USAGE}"),
                }
            }
            let self_name = match explicit.is_empty() {
                true => Some(room.whoami()?),
                false => None,
            };
            names.extend(self_name.iter().cloned());
            if let (Some(name), Ok(session_id)) =
                (&self_name, std::env::var("CLAUDE_CODE_SESSION_ID"))
            {
                for alias in room.session_aliases(&session_id, Some(name)) {
                    if !names.contains(&alias) {
                        names.push(alias);
                    }
                }
            }
            let mut explicit_any = false;
            for name in explicit {
                // Issue 1284 row 7: a `*@<rig>` spelling names the shared
                // `_any` park (that is where unclaimable broadcast mail
                // lives), and naming `_any` explicitly is what lets the
                // maintenance verbs below reach it.
                let resolved = agent_mail::resolve_reader_name(&name)?;
                if resolved == agent_mail::ANY_NAME {
                    explicit_any = true;
                }
                names.push(resolved.to_string());
            }
            // `_any` is in the default set and can be named again explicitly
            // (directly or as `*@<rig>`); `--as <own name>` duplicates the
            // self name. Every read below walks the list per inbox, so a
            // repeated name would print or claim its rows twice.
            let mut seen = std::collections::HashSet::new();
            names.retain(|name| seen.insert(name.clone()));
            let reader = self_name.clone().or_else(|| {
                names
                    .iter()
                    .find(|name| name.as_str() != agent_mail::ANY_NAME)
                    .cloned()
            });
            if cancel.is_some() && dead_letter.is_some() {
                bail!("--cancel and --dead-letter are separate acts; give one");
            }
            if let Some(id) = cancel.as_ref().or(dead_letter.as_ref()) {
                // The shared `_any` inbox is nobody's own, so a bare cancel
                // never reaches it — but an EXPLICITLY named `_any` (direct
                // or as the `*@<rig>` park spelling) is the one CLI exit the
                // parked broadcast litter has (katgpt-rs issue 1284 row 7).
                let own = maintenance_inboxes(&names, explicit_any);
                let (rows, state, verb) = match cancel.is_some() {
                    true => (room.cancel_scheduled(&own, id)?, "scheduled", "cancelled"),
                    false => (
                        room.dead_letter_claimed(&own, id)?,
                        "claimed-unconfirmed",
                        "dead-lettered",
                    ),
                };
                if rows.is_empty() {
                    bail!("no {state} mail matching {id:?} in {}", own.join(", "));
                }
                for envelope in rows {
                    println!(
                        "{verb} {} (due {})",
                        envelope.id,
                        envelope.deliver_at.as_deref().unwrap_or("?")
                    );
                }
                return Ok(0);
            }
            let mut mail = match command {
                "recv" => room.claim(&names)?,
                "scheduled" => room.scheduled(&names),
                _ => room.peek(&names),
            };
            if let Some(reader) = &reader {
                match command {
                    "recv" => mail.extend(room.take_broadcasts(reader)),
                    "peek" => mail.extend(room.peek_broadcasts(reader)),
                    _ => {}
                }
            }
            if command == "scheduled" {
                // Issue 1284: the delivery-ack view. Armed rows render as
                // mail; claimed-unconfirmed and dead-lettered wakes print as
                // labeled state rows — a claimed wake the renderer never
                // touched is the silent-vanish class, and it must be
                // greppable here, not just on disk.
                let states = room.scheduled_states(&names);
                for envelope in &states.claimed {
                    println!(
                        "claimed-unconfirmed {} due {} (a claimer holds it; no delivery ack)",
                        envelope.id,
                        envelope.deliver_at.as_deref().unwrap_or("?")
                    );
                }
                for envelope in &states.dead {
                    println!(
                        "dead-lettered {} due {} (recoverable in the inbox's dead/)",
                        envelope.id,
                        envelope.deliver_at.as_deref().unwrap_or("?")
                    );
                }
                for envelope in &states.delivered_late {
                    println!(
                        "delivered-late {} served {}h past its due (a late wake may carry                          superseded work; re-derive the premise from source before acting)",
                        envelope.id,
                        envelope.delivered_late_secs.unwrap_or(0) / 3600
                    );
                }
            }
            match mail.is_empty() {
                true => println!("no mail"),
                false if command == "recv" => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(render(&mail, self_name.as_deref()).as_bytes())?;
                    stdout.flush()?;
                    room.ack_read_wakes(&names, &mail);
                }
                false => print!("{}", render_listing(&mail, self_name.as_deref())),
            }
            Ok(0)
        }
        Some("register") => {
            let (release, name) = match (args.next(), args.next()) {
                (Some(flag), Some(name)) if flag == "--release" => (true, name),
                (Some(name), None) if !name.starts_with('-') => (false, name),
                _ => bail!("usage: agent-mail register [--release] <name>"),
            };
            let registration = room.registration_for_current_session(&name)?;
            let rig = room.rigs()?.self_rig;
            if release {
                room.release(&name, &registration.session_id)?;
                println!("released {name}@{rig}");
            } else {
                room.register(&registration)?;
                println!(
                    "registered {name}@{rig} -> {} (lapses when pid {} exits)",
                    registration.owner, registration.pid
                );
            }
            Ok(0)
        }
        Some("forward") => {
            let (Some(from), Some(to), None) = (args.next(), args.next(), args.next()) else {
                bail!("usage: agent-mail forward <from> <to>");
            };
            let moved = room.set_forward(&from, &to)?;
            println!(
                "{from} now forwards to {} ({moved} pending row(s) moved)",
                room.forward_target(&from)
            );
            Ok(0)
        }
        Some("whoami") => {
            println!("{}@{}", room.whoami()?, room.rigs()?.self_rig);
            Ok(0)
        }
        Some("rigs") => {
            println!("self: {}", room.rigs()?.self_rig);
            for (rig, target, outcome) in room.ping_rigs()? {
                match outcome {
                    Ok(elapsed) => println!("{rig:<8} {target:<32} ok {} ms", elapsed.as_millis()),
                    Err(error) => println!("{rig:<8} {target:<32} FAIL {error:#}"),
                }
            }
            Ok(0)
        }
        Some("init") => {
            let rig = args.next().context("init needs this rig's name")?;
            println!("wrote {}", room.init(&rig)?.display());
            Ok(0)
        }
        Some("claude-hook") => {
            let wait = match args.next().as_deref() {
                None => false,
                Some("--wait") => true,
                Some(other) => bail!("unexpected argument {other:?}"),
            };
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let outcome = room.claude_hook(&input, wait)?;
            if let Some(stdout) = outcome.stdout {
                println!("{stdout}");
            }
            if let Some(stderr) = outcome.stderr {
                eprintln!("{stderr}");
            }
            Ok(outcome.exit_code)
        }
        Some("deliver") => {
            let envelope = decode_payload(&args.next().context("deliver needs a payload")?)?;
            // The resolved-to line goes BEFORE the `delivered` marker: the
            // sender's ssh reader returns the pre-marker lines (issue 046).
            if let Some(resolution) = room.deliver(&envelope)? {
                for line in resolution.wire_lines() {
                    println!("{line}");
                }
            }
            println!("delivered {}", envelope.id);
            Ok(0)
        }
        Some("top") => {
            let every: u64 = args.next().and_then(|n| n.parse().ok()).unwrap_or(15);
            #[cfg(feature = "tui")]
            agent_mail::tui::run(&room, std::time::Duration::from_secs(every.max(5)))?;
            #[cfg(not(feature = "tui"))]
            bail!("built without the `tui` feature; use `agent-mail rig status --watch {every}`");
            Ok(0)
        }
        Some("rig") => match args.next().as_deref() {
            Some("probe") => {
                let probe = agent_mail::rig::cached_probe(&room);
                println!("{}", serde_json::to_string(&probe)?);
                println!("{}", agent_mail::rig::PROBE_END);
                Ok(0)
            }
            Some("status") => {
                let mut json = false;
                let mut watch: Option<u64> = None;
                let mut only = Vec::new();
                let mut args = args.peekable();
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--json" => json = true,
                        "--watch" => {
                            watch = Some(
                                args.next_if(|next| next.parse::<u64>().is_ok())
                                    .and_then(|next| next.parse().ok())
                                    .unwrap_or(15),
                            )
                        }
                        "all" => {}
                        rig => only.push(rig.to_string()),
                    }
                }
                if let Some(every) = watch {
                    // Plain redraw loop for terminals where `top` is too much.
                    loop {
                        let results = agent_mail::rig::status(&room, &only)?;
                        let mail = room.mailbox_summary(5);
                        print!("\x1b[2J\x1b[H");
                        println!(
                            "agent-mail rig status · {} · every {every} s (Ctrl-C to stop)\n",
                            chrono::Local::now().format("%H:%M:%S")
                        );
                        print!("{}", agent_mail::rig::render(&results, &room.rigs()?));
                        println!("\nmail on {}:", room.rigs()?.self_rig);
                        for inbox in &mail.inboxes {
                            println!(
                                "  {:<20} {} new, {} scheduled",
                                inbox.name, inbox.pending, inbox.scheduled
                            );
                        }
                        for envelope in mail.broadcasts.iter().take(3) {
                            println!(
                                "  broadcast {} {}: {}",
                                envelope.sent_at.get(11..16).unwrap_or(""),
                                envelope.from,
                                envelope.body.lines().next().unwrap_or("")
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_secs(every.max(5)));
                    }
                }
                room.flush_outbox();
                let results = agent_mail::rig::status(&room, &only)?;
                match json {
                    true => {
                        let rows: Vec<serde_json::Value> = results
                            .iter()
                            .map(|(rig, outcome, elapsed)| match outcome {
                                Ok(probe) => serde_json::json!({
                                    "rig": rig, "online": true,
                                    "elapsed_ms": elapsed.as_millis(), "probe": probe,
                                }),
                                Err(error) => serde_json::json!({
                                    "rig": rig, "online": false,
                                    "elapsed_ms": elapsed.as_millis(), "error": format!("{error:#}"),
                                }),
                            })
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&rows)?);
                    }
                    false => print!("{}", agent_mail::rig::render(&results, &room.rigs()?)),
                }
                Ok(0)
            }
            Some("run") => rig_run(&room, args.collect()),
            Some("enqueue") => {
                let spec: agent_mail::jobs::JobSpec =
                    agent_mail::jobs::decode(&args.next().context("enqueue needs a payload")?)?;
                // Issue 079: a GPU ask a rig can never serve is refused loud
                // here (the rig's own view, remote submissions included), not
                // queued into a silent forever-wait.
                agent_mail::jobs::ensure_gpu_ask_servable(
                    spec.needs.gpu_mem_gb,
                    agent_mail::rig::gpu_capable(),
                )?;
                room.enqueue_job(&spec)?;
                println!("queued {}", spec.id);
                Ok(0)
            }
            Some("kick") => {
                room.kick_until_drained()?;
                Ok(0)
            }
            Some("reconcile") => rig_reconcile(&room, args.collect()),
            Some("verify-ledger") => {
                let row: agent_mail::verify::VerifyLedgerRow = agent_mail::jobs::decode(
                    &args.next().context("verify-ledger needs a payload")?,
                )?;
                room.append_verify_ledger(&row)?;
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("exec") => {
                room.execute_job(&args.next().context("exec needs a job id")?)?;
                Ok(0)
            }
            Some(command @ ("keep" | "log")) => {
                let target = args.next().context("which rig?")?;
                let id = args.next().context("which job id?")?;
                let lines: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(40);
                let action = match command {
                    "keep" => agent_mail::jobs::JobAction::Keep,
                    _ => agent_mail::jobs::JobAction::Log(lines),
                };
                println!("{}", room.job_on_rig(&target, &id, action)?);
                Ok(0)
            }
            Some("cancel") => {
                let target = args.next().context("which rig?")?;
                let id = args.next().context("which job id?")?;
                // sprint!548 T2 — `--as NAME` names the caller's inbox on a
                // console lane (no AGENT_MAIL_NAME): the actor records
                // NAME@<self rig> instead of the bare `unknown`.
                let mut as_name = None;
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--as" => {
                            let name = args.next().context("--as needs an inbox name")?;
                            agent_mail::validate_name(&name)?;
                            as_name = Some(name);
                        }
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                let action = agent_mail::jobs::JobAction::Cancel { as_name };
                println!("{}", room.job_on_rig(&target, &id, action)?);
                Ok(0)
            }
            Some("set") => {
                let target = args.next().context("which rig?")?;
                let id = args.next().context("which job id?")?;
                // Seat flags forward only when set (`SeatReclass::flags`):
                // a pre-139 target refuses them loud, never drops them.
                let flags = parse_set_flags(&mut args)?;
                let action = agent_mail::jobs::JobAction::Set {
                    est_secs: flags.est_secs,
                    urgent: flags.urgent,
                    seats: flags.seats,
                };
                println!("{}", room.job_on_rig(&target, &id, action)?);
                Ok(0)
            }
            Some("move") => {
                let target = args.next().context("which rig holds the job?")?;
                let id = args.next().context("which job id?")?;
                let destination = args.next().context("move where? (<TARGET|auto>)")?;
                let mut force = false;
                for arg in args.by_ref() {
                    match arg.as_str() {
                        "--force-exclusive" => force = true,
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                let action = agent_mail::jobs::JobAction::Move {
                    target: destination.into_boxed_str(),
                    force,
                };
                println!("{}", room.job_on_rig(&target, &id, action)?);
                Ok(0)
            }
            Some("move-local") => {
                let id = args.next().context("job id")?;
                let destination = args.next().context("move where? (<TARGET|auto>)")?;
                let mut force = false;
                for arg in args.by_ref() {
                    match arg.as_str() {
                        "--force-exclusive" => force = true,
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                println!("{}", room.move_job_local(&id, &destination, force)?);
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("key-move") => {
                let (key, id, new_rig): (String, String, String) =
                    agent_mail::jobs::decode(&args.next().context("key-move needs a payload")?)?;
                room.move_key(&key, &id, &new_rig)?;
                println!("moved");
                Ok(0)
            }
            Some("set-local") => {
                let id = args.next().context("job id")?;
                let flags = parse_set_flags(&mut args)?;
                println!(
                    "{}",
                    room.set_job(&id, flags.est_secs, flags.urgent, &flags.seats)?
                );
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("cancel-local") => {
                let id = args.next().context("job id")?;
                // sprint!463 T1: `--actor name@rig` is the cross-rig
                // caller's identity, forwarded by `job_on_rig` — the target
                // rig's own whoami cannot see who typed the cancel. An old
                // caller without the flag still cancels: the actor falls
                // back to this process's identity (or `unknown`).
                let mut actor = None;
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--actor" => {
                            let name = args.next().context("--actor needs name@rig")?;
                            actor = Some(agent_mail::jobs::CancelActor {
                                name,
                                how: "cli".into(),
                                at: Some(chrono::Utc::now().to_rfc3339()),
                            });
                        }
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                println!("{}", room.cancel_job_with_actor(&id, actor)?);
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("keep-local") => {
                println!("{}", room.keep_job(&args.next().context("job id")?)?);
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("log-local") => {
                let id = args.next().context("job id")?;
                let lines: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(40);
                println!("{}", room.job_log(&id, lines)?);
                println!("{END_MARKER}");
                Ok(0)
            }
            Some("key-claim") => {
                let claim: agent_mail::jobs::KeyClaim =
                    agent_mail::jobs::decode(&args.next().context("key-claim needs a payload")?)?;
                println!("{}", serde_json::to_string(&room.claim_key(&claim)?)?);
                println!("{}", agent_mail::jobs::KEY_VERDICT_END);
                Ok(0)
            }
            Some("key-release") => {
                let (key, summary): (String, String) =
                    agent_mail::jobs::decode(&args.next().context("key-release needs a payload")?)?;
                room.release_key(&key, &summary)?;
                println!("released");
                Ok(0)
            }
            Some("branch-check") => {
                let mut root: Option<PathBuf> = None;
                let mut idle = agent_mail::branch_upkeep::DEFAULT_IDLE;
                let (mut run_checks, mut mail) = (true, true);
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--root" => root = Some(args.next().context("--root needs a path")?.into()),
                        "--idle-hours" => {
                            let hours: u64 = args
                                .next()
                                .context("--idle-hours needs a number")?
                                .parse()
                                .context("--idle-hours needs a number")?;
                            idle = std::time::Duration::from_secs(hours * 3600);
                        }
                        "--no-test" => run_checks = false,
                        "--no-mail" => mail = false,
                        other => bail!(
                            "unexpected argument {other:?}; usage: rig branch-check [--root PATH] [--idle-hours N] [--no-test] [--no-mail]"
                        ),
                    }
                }
                let root = match root {
                    Some(root) => root,
                    None => Path::new(&std::env::var("HOME").context("HOME unset")?).join("git"),
                };
                let state = agent_mail::branch_upkeep::state_dir(&room);
                let cache = agent_mail::branch_upkeep::load_cache(&state);
                let reports = agent_mail::branch_upkeep::check_workspace(
                    &root, &state, idle, run_checks, &cache,
                )?;
                agent_mail::branch_upkeep::save(&state, &reports)?;
                let table = agent_mail::branch_upkeep::report(&reports);
                println!("{table}");
                if mail && !reports.is_empty() {
                    let rigs = room.rigs()?;
                    let orchestrator = rigs.orchestrator.clone().unwrap_or(rigs.self_rig.clone());
                    let to = Address::parse(&format!(
                        "{}@{orchestrator}",
                        agent_mail::watch::ORCHESTRATOR_INBOX
                    ))?;
                    let body = format!(
                        "Branch upkeep (issue 086 B) from {}: route each parked branch — CLEAN+GREEN: mail \
                         its owner lane \"rebases clean and green, land it\" (owner lease dead → offer it to \
                         a free agent); CONFLICT/RED: mail the owner the files while the drift is small; \
                         dead > 7 d with no owner → propose `archive/<branch>` tag + remote delete in your \
                         escalation, never silently. Never push a rebased branch.\n\n{}",
                        rigs.self_rig,
                        &table[..table.floor_char_boundary(12_000)]
                    );
                    room.send(&room.compose(&to, "branch-check", body, None)?)?;
                }
                Ok(0)
            }
            Some("sync") => {
                let mut dry_run = false;
                let mut root: Option<PathBuf> = None;
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--dry-run" => dry_run = true,
                        "--root" => root = Some(args.next().context("--root needs a path")?.into()),
                        other => bail!(
                            "unexpected argument {other:?}; usage: rig sync [--dry-run] [--root PATH]"
                        ),
                    }
                }
                let root = match root {
                    Some(root) => root,
                    None => Path::new(&std::env::var("HOME").context("HOME unset")?).join("git"),
                };
                // sprint!509: an Exclusive window on THIS rig holds the clones
                // (a gate or an exclusive cell reads siblings as-is) — defer
                // the whole cycle, logged, never silent. The watchdog's
                // next tick re-queues the sync once the window closes.
                if !dry_run {
                    match agent_mail::sync::window_verdict(&room) {
                        agent_mail::sync::WindowVerdict::Held(title) => {
                            println!(
                                "DEFERRED — an Exclusive job holds this rig's window: {title}"
                            );
                            println!(
                                "(sprint!509: the sync never moves clones under an exclusive run; the watchdog re-queues after it closes)"
                            );
                            return Ok(0);
                        }
                        agent_mail::sync::WindowVerdict::Clear => {}
                    }
                }
                let outcomes = agent_mail::sync::sync_workspace_with(&root, dry_run, |o| {
                    eprintln!("· {} {} {}", o.name, o.verdict.label(), o.detail);
                })?;
                println!("{}", agent_mail::sync::report(&outcomes));
                Ok(0)
            }
            Some("watch") => {
                let mut force = false;
                for arg in args.by_ref() {
                    match arg.as_str() {
                        "--once" => {}
                        "--force" => force = true,
                        "--install" => {
                            let path = agent_mail::watch::install_launchd(&room)?;
                            println!(
                                "wrote {}\nload it with: launchctl bootstrap gui/$(id -u) {path}\n\
                                 (nobody logged in at the screen: launchctl bootstrap user/$(id -u) {path})",
                                path.display(),
                                path = path.display()
                            );
                            return Ok(0);
                        }
                        "--interval" => {
                            let minutes: u64 = args
                                .next()
                                .context("--interval needs minutes")?
                                .parse()
                                .context("--interval needs whole minutes")?;
                            println!("wrote {}", room.set_watch_interval(minutes)?.display());
                            return Ok(0);
                        }
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                let report = agent_mail::watch::tick(&room, force)?;
                if report.ran {
                    let self_rig = room.rigs().ok().map(|rigs| rigs.self_rig);
                    match report.leader.as_deref() {
                        // The lane elsewhere (issue 151): this watchdog only
                        // kept its heartbeat fresh; say so where a human can
                        // see why it is not acting.
                        Some(leader) if self_rig.as_deref() != Some(leader) => println!(
                            "{} stood down: the boss lane runs on {leader}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M")
                        ),
                        None => println!(
                            "{} stood down: no rig runs the boss lane (every boss is switched off or dead)",
                            chrono::Local::now().format("%Y-%m-%d %H:%M")
                        ),
                        _ => println!(
                            "{} tick: {} event(s), {} incident(s), {} sent to the orchestrator, {} escalated, {} moved, {} rig sync(s) queued",
                            chrono::Local::now().format("%Y-%m-%d %H:%M"),
                            report.events,
                            report.incidents,
                            report.woke,
                            report.escalated,
                            report.moved,
                            report.synced
                        ),
                    }
                }
                Ok(0)
            }
            Some("zed-wake") => {
                let mut once = false;
                let mut install = false;
                for arg in args.by_ref() {
                    match arg.as_str() {
                        "--once" => once = true,
                        "--install" => install = true,
                        other => bail!("unexpected argument {other:?}"),
                    }
                }
                let _ = once; // --once is the invocation shape; a tick runs either way
                if install {
                    #[cfg(target_os = "macos")]
                    {
                        let path = agent_mail::zed_wake::install_launchd(&room)?;
                        println!(
                            "wrote {}\nload it with: launchctl bootstrap gui/$(id -u) {}",
                            path.display(),
                            path.display()
                        );
                        return Ok(0);
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        agent_mail::zed_wake::install_windows_driver()?;
                        println!(
                            "armed the agent-mail-zed-wake driver: one tick per minute. To also \
                             LAUNCH Zed on unclaimed mail, set the user env var {} to a \
                             space-separated argv, e.g. `setx {} \"cmd /c start ...zed.exe\"` \
                             (issue 072: without it the driver still promotes due mail)",
                            agent_mail::zed_wake::WAKE_COMMAND_ENV,
                            agent_mail::zed_wake::WAKE_COMMAND_ENV
                        );
                        return Ok(0);
                    }
                }
                if let Err(error) = agent_mail::zed_wake::roll_log(&room) {
                    eprintln!("zed-wake: {error:#}");
                }
                let report = agent_mail::zed_wake::tick(&room, chrono::Utc::now())?;
                if let Some(relaunch) = &report.relaunch {
                    for launched in &relaunch.launched {
                        println!(
                            "zed-wake: relaunch of dead session {} for wake {}: {:?} (job {})",
                            launched.session_id,
                            launched.mail_id,
                            launched.outcome,
                            launched.job_id
                        );
                    }
                    for incident in &relaunch.incidents {
                        println!("zed-wake: relaunch incident: {}", incident.detail);
                    }
                }
                if report.woke {
                    println!(
                        "zed-wake: launched Zed for {}",
                        report.candidates.join(", ")
                    );
                } else if report.candidates.is_empty() {
                    println!("zed-wake: nothing waiting");
                } else {
                    println!(
                        "zed-wake: {} waiting (cooldown or a live Zed)",
                        report.candidates.join(", ")
                    );
                }
                Ok(0)
            }
            _ => bail!(
                "usage: agent-mail rig status [RIG...|all] [--json] | rig watch [--once|--force|--install|--interval MIN] | rig zed-wake [--once|--install]"
            ),
        },
        Some("flush") => {
            let report = room.flush_outbox();
            println!(
                "outbox: {} delivered, {} still waiting",
                report.delivered, report.pending
            );
            for (rig, count, oldest) in room.outbox_status() {
                println!(
                    "  {rig}: {count} waiting (oldest sent {})",
                    oldest.unwrap_or_default()
                );
            }
            Ok(0)
        }
        Some("version") => {
            // The commit stamp decides "is this bin current" fleet-wide; a
            // build outside a git tree (or a tarball) ships an empty stamp.
            match option_env!("AGENT_MAIL_BUILD_COMMIT") {
                Some(commit) if !commit.is_empty() => {
                    println!("agent-mail {} ({commit})", env!("CARGO_PKG_VERSION"));
                }
                _ => println!("agent-mail {}", env!("CARGO_PKG_VERSION")),
            }
            Ok(0)
        }
        _ => {
            println!("{USAGE}");
            Ok(0)
        }
    }
}

use agent_mail::jobs::END_MARKER;

/// Shared flag parser for `rig set` and `rig set-local`: `--est DURATION`,
/// `--urgent`/`--deurgent`, and the issue-139 seat reclass flags
/// (`--cores/--mem/--shared/--exclusive/--load-invariant/--gpu-serial`), at
/// least one of them. Both lanes carry the seat flags; the cross-rig wire
/// forwards a seat flag only when it is set, so an estimate-only `rig set`
/// still reaches a pre-139 target unchanged.
#[derive(Default)]
struct SetFlags {
    est_secs: Option<u64>,
    urgent: Option<bool>,
    seats: agent_mail::jobs::SeatReclass,
}

fn parse_set_flags(args: &mut std::vec::IntoIter<String>) -> Result<SetFlags> {
    let mut flags = SetFlags::default();
    let mut any = false;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().with_context(|| format!("{name} needs a value"));
        any = true;
        match arg.as_str() {
            "--est" => {
                flags.est_secs = Some(agent_mail::jobs::parse_duration(&value("--est")?)?.as_secs())
            }
            "--urgent" => flags.urgent = Some(true),
            "--deurgent" => flags.urgent = Some(false),
            "--cores" => {
                flags.seats.cores = Some(
                    value("--cores")?
                        .parse()
                        .context("--cores needs a number")?,
                )
            }
            "--mem" => {
                flags.seats.mem_gb = Some(value("--mem")?.parse().context("--mem needs GB")?)
            }
            "--shared" => flags.seats.lane = Some(agent_mail::jobs::Lane::Shared),
            "--exclusive" => flags.seats.lane = Some(agent_mail::jobs::Lane::Exclusive),
            "--load-invariant" => flags.seats.load_invariant = Some(true),
            "--isolated" => flags.seats.isolated = Some(true),
            "--gpu-serial" => flags.seats.gpu_serial = Some(true),
            other => bail!("unexpected argument {other:?}"),
        }
    }
    anyhow::ensure!(any, "nothing to set");
    Ok(flags)
}

/// `--urgent` is the only queue jumper and a human approves each one: the
/// mechanical gate is the `[urgent]` title prefix (owner decree 2026-11-12).
fn ensure_urgent_title(urgent: bool, title: &str) -> Result<()> {
    match urgent && !title.starts_with("[urgent]") {
        true => bail!(
            "--urgent needs the human-approved `[urgent]` prefix in the title: pass \
             --title \"[urgent] …\". Urgent is the only queue jumper, and a human \
             approves each one (owner decree 2026-11-12)"
        ),
        false => Ok(()),
    }
}

/// sprint!474 — the phantom-booking sweep. Every awaited job (a booking an
/// inbox on this rig still waits on, recorded by `rig run --notify`) older
/// than the grace window whose id has NO queue/running record on its target
/// rig is a stall in the making: the start mail can never arrive and every
/// lease/wake armed against the id watches nothing. The sweep names each one
/// on stdout and mails the awaiting inbox a loud warning, so the booking
/// lane's first wake sees the phantom instead of silence. One-shot per
/// invocation — it never re-fires on its own, so it cannot spam.
fn rig_reconcile(room: &Mailroom, args: Vec<String>) -> Result<i32> {
    const DEFAULT_GRACE_SECS: u64 = 15 * 60;
    let mut grace_secs = DEFAULT_GRACE_SECS;
    let mut only: Option<String> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--grace" => {
                grace_secs = agent_mail::jobs::parse_duration(
                    &args.next().context("--grace needs a duration")?,
                )?
                .as_secs();
            }
            other => {
                if only.is_some() {
                    bail!(
                        "unexpected argument {other:?}; usage: rig reconcile [RIG] [--grace 15m]"
                    );
                }
                only = Some(other.to_string());
            }
        }
    }
    let now = chrono::Utc::now();
    let rows = agent_mail::awaited_jobs::pending_with_inboxes(room.home(), now);
    let grace = chrono::Duration::seconds(grace_secs.max(1) as i64);
    // One probe per target rig, not per job: the queue/running ids of a
    // single probe cover every registration a live job can have there (a
    // settled job would no longer sit in the awaited registry).
    let mut probe_targets: Vec<String> = rows
        .iter()
        .filter(|(_, job)| {
            only.as_ref().is_none_or(|only| job.rig == *only) && now - job.submitted_at >= grace
        })
        .map(|(_, job)| job.rig.clone())
        .collect();
    probe_targets.sort();
    probe_targets.dedup();
    let mut registered_on: std::collections::HashMap<String, Vec<String>> = Default::default();
    for rig_name in &probe_targets {
        let results = agent_mail::rig::status(room, std::slice::from_ref(rig_name))?;
        match results.into_iter().next() {
            Some((_, Ok(probe), _)) => {
                let ids = probe
                    .running
                    .iter()
                    .chain(&probe.queued)
                    .map(|line| line.id.clone())
                    .collect();
                registered_on.insert(rig_name.clone(), ids);
            }
            Some((_, Err(error), _)) => {
                eprintln!(
                    "reconcile: rig {rig_name} unreachable ({error:#}) — its bookings are unchecked this pass"
                );
            }
            None => {}
        }
    }
    let mut checked = 0usize;
    let mut phantoms = 0usize;
    for (inbox, job) in rows {
        if let Some(only) = &only
            && job.rig != *only
        {
            continue;
        }
        if now - job.submitted_at < grace {
            continue;
        }
        let Some(ids) = registered_on.get(&job.rig) else {
            continue;
        };
        checked += 1;
        // Full id equality first; ends-with on the short form keeps an older
        // target build whose probe lines carry short ids from false-firing.
        let short = job
            .id
            .get(job.id.len().saturating_sub(8)..)
            .unwrap_or(&job.id);
        let registered = ids.iter().any(|id| id == &job.id || id.ends_with(short));
        if registered {
            continue;
        }
        phantoms += 1;
        let age = (now - job.submitted_at).num_minutes().max(0);
        let body = format!(
            "PHANTOM BOOKING? (sprint!474 reconcile) job {job_id} ({title}) booked on {rig} {age}m ago has no queue or running record there. Its start mail can never arrive and anything watching the id watches nothing. Re-check with `agent-mail rig status {rig}`; re-book if the rig never took it. This booking was awaited by inbox {inbox}.",
            job_id = job.id,
            title = job.title,
            rig = job.rig,
            inbox = inbox,
        );
        match room
            .compose(&Address::parse(&inbox)?, "reconcile", body, None)
            .and_then(|envelope| room.send(&envelope))
        {
            Ok(_) => println!(
                "PHANTOM? job {} ({} on {}, booked {}m ago) has no record on its rig — warning mailed to {}",
                short, job.title, job.rig, age, inbox
            ),
            Err(error) => eprintln!(
                "reconcile: warning mail for job {} to {inbox} failed: {error:#}",
                short
            ),
        }
    }
    println!(
        "reconcile: {checked} awaited booking(s) past the grace window checked, {phantoms} phantom(s) named"
    );
    Ok(0)
}

fn rig_run(room: &Mailroom, args: Vec<String>) -> Result<i32> {
    use agent_mail::jobs::{JobSpec, KeyClaim, KeyOutcome, Lane, Needs};
    let mut args = args.into_iter();
    let target = args.next().context("rig run needs a rig name or `auto`")?;
    let mut lane = Lane::Shared;
    // Issue 139: the owner's seat law — every booking declares 5 cores by
    // default (the old 1.0 ask reserved a seat the box could not see).
    // Grandfather: queued specs keep their recorded needs (serde).
    let mut needs = Needs {
        cores: 5.0,
        mem_gb: 1.0,
        ..Needs::default()
    };
    let mut load_invariant = false;
    let mut isolated = false;
    let mut gpu_serial = false;
    let mut no_cap = false;
    let (mut key, mut title, mut cwd, mut notify, mut timeout, mut worktree) =
        (None, None, None, None, None, None);
    // Issue 095: `--mirror lib@sha2,...` pins the primary's siblings too.
    let (mut mirror, mut allow_big_mirror) = (None, false);
    let mut notify_mode = agent_mail::MailMode::Queued;
    let mut argv = Vec::new();
    let mut payload_declared = Vec::new();
    let mut verify = None;
    let mut result_path = None;
    let (mut est_secs, mut urgent) = (None, false);
    // Issue 085: explicit --movable/--pin wins; None = the default_movable
    // heuristic decides after the target/lane/paths are known.
    let mut movable: Option<bool> = None;
    let mut tenant: Option<String> = None;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--shared" => lane = Lane::Shared,
            "--exclusive" => lane = Lane::Exclusive,
            "--tenant" => {
                tenant = Some(agent_mail::tenant::validate(&value("--tenant")?)?.to_string())
            }
            "--key" => key = Some(value("--key")?),
            "--title" => title = Some(value("--title")?),
            "--cwd" => cwd = Some(value("--cwd")?),
            "--notify" => notify = Some(value("--notify")?),
            "--notify-mode" => {
                notify_mode = agent_mail::MailMode::parse(&value("--notify-mode")?)?;
            }
            "--worktree" => worktree = Some(value("--worktree")?),
            "--mirror" => {
                // sprint!430: repeated flags APPEND comma-joined - the old
                // keep-last assignment silently dropped every mirror spec
                // but the last (three failed bmo jobs in one lane).
                let value = value("--mirror")?;
                mirror = Some(match mirror {
                    Some(prev) => format!("{prev},{value}"),
                    None => value,
                });
            }
            "--allow-big-mirror" => allow_big_mirror = true,
            "--timeout" => {
                timeout = Some(agent_mail::jobs::parse_duration(&value("--timeout")?)?.as_secs())
            }
            "--est" => {
                est_secs = Some(agent_mail::jobs::parse_duration(&value("--est")?)?.as_secs())
            }
            "--urgent" => urgent = true,
            "--movable" => movable = Some(true),
            "--pin" => movable = Some(false),
            "--payload" => payload_declared.push(value("--payload")?),
            "--verify-manifest" => {
                let bytes = std::fs::read(value("--verify-manifest")?)
                    .context("reading the verify manifest")?;
                let manifest: agent_mail::verify::VerifyManifest =
                    serde_json::from_slice(&bytes).context("parsing the verify manifest")?;
                let manifest = manifest.validated().context("invalid verify manifest")?;
                // A measured re-run must hold a quiet rig alone, and the
                // manifest pins the exact command, commit, and cell path.
                lane = Lane::Exclusive;
                worktree = Some(format!("{}@{}", manifest.repo, manifest.sha));
                cwd = manifest.cwd.clone();
                result_path = manifest.result_path.clone();
                if title.is_none() {
                    title = Some(format!(
                        "verify {} from {} (plan {})",
                        &manifest.origin_job[..manifest.origin_job.len().min(8)],
                        manifest.produced_on,
                        manifest.baseline.plan
                    ));
                }
                let manifest_blake3 = manifest.blake3().context("hashing the verify manifest")?;
                verify = Some(agent_mail::verify::VerifySpec {
                    origin_job: manifest.origin_job.clone(),
                    produced_on: manifest.produced_on.clone(),
                    manifest_blake3,
                    baseline: manifest.baseline,
                });
                // The manifest's command wins unless the caller passed `--`
                // content, which would silently measure a different cell.
                if argv.is_empty() {
                    argv = manifest.argv.clone();
                } else {
                    bail!(
                        "a verify run measures the manifest's command; drop the trailing `-- <command>`"
                    )
                }
            }
            "--cores" => {
                needs.cores = value("--cores")?
                    .parse()
                    .context("--cores needs a number")?
            }
            "--load-invariant" => load_invariant = true,
            "--isolated" => isolated = true,
            "--gpu-serial" => gpu_serial = true,
            "--no-cap" => no_cap = true,
            "--mem" => needs.mem_gb = value("--mem")?.parse().context("--mem needs GB")?,
            "--gpu-mem" => {
                needs.gpu_mem_gb = value("--gpu-mem")?.parse().context("--gpu-mem needs GB")?
            }
            "--needs" => {
                needs.caps = value("--needs")?
                    .split(',')
                    .map(|cap| cap.trim().to_string())
                    .filter(|cap| !cap.is_empty())
                    .collect()
            }
            "--" => {
                argv.extend(args.by_ref());
                break;
            }
            other => bail!("unexpected argument {other:?} (put the command after `--`)"),
        }
    }
    anyhow::ensure!(
        !argv.is_empty(),
        "no command: pass the command after `--`, or use --verify-manifest"
    );
    // sprint!326 T9: the shell-operator sentinel — the outer shell binds
    // &&/||/;/| before this parse, so the shapes that survive into argv are
    // always broken submissions (see jobs::shell_operator_refusal).
    if let Some(refusal) = agent_mail::jobs::shell_operator_refusal(&argv) {
        bail!("refusing to queue: {refusal}");
    }
    // Issue 095: the mirror refusals fire here, before any rig is probed —
    // a malformed list, a duplicate, the primary as its own sibling, a mirror
    // without a worktree, and the sibling cap (unless --allow-big-mirror).
    if let Some(mirror) = &mirror {
        agent_mail::mirror::validate(worktree.as_deref(), mirror, allow_big_mirror)?;
    }
    // Issue 093: a plain worktree job's cwd is the worktree ROOT, so a
    // relative `cd <repo>` in its command is an instant, opaque death on the
    // rig. Refused here, where the fix is one flag away.
    if let Some(refusal) =
        agent_mail::jobs::dead_relative_cd_refusal(&argv, worktree.as_deref(), mirror.as_deref())
    {
        bail!("refusing to queue: {refusal}");
    }
    // sprint!058: a first argv element holding whitespace can never start a
    // process - the rig's executor spawns `argv` directly, so a shell
    // compound the terminal pre-split (`ARMS="p1 p2" bash x.sh` arriving
    // with `ARMS="p1 p2"` as argv[0]) died as ENOENT far from the caller,
    // twice in one night. Multi-element argv with `NAME=VALUE` env prefixes
    // stays legal (exec's env form); the guard fires only on the compound
    // shape. The executor side shells the joined line (jobs.rs
    // `shell_command`), so the recorded one-quoted-arg workaround form
    // still runs when it reaches a 0.1.0 binary.
    if argv.len() > 1 && argv[0].contains(char::is_whitespace) {
        anyhow::bail!(
            "argv[0] {:?} contains whitespace and can never start a process - the rig spawns argv directly. Quote the ENTIRE command as ONE argument after `--` (the executor shells single-element commands): -- \"{}\"",
            argv[0],
            argv.join(" ")
        );
    }
    let rigs = room.rigs()?;
    let notify = notify.or_else(|| {
        room.whoami()
            .ok()
            .map(|name| format!("{name}@{}", rigs.self_rig))
    });
    // Issue 061: notify=None is a spec bug, not a default — the job would
    // run to a terminal outcome with nobody told (the silent-rot class the
    // post-drain audit named). The bare-shell context (whoami unavailable)
    // is exactly where a hand-off expects the submission to say so.
    // sprint!326 T10: an EXCLUSIVE job with nobody notified is refused, not
    // warned — plan 663's truncated gate ran three hours with the result
    // unrecoverable once the log purged. A verify run keeps the warning:
    // its measured cell lands in the orchestrator's verify ledger either way.
    if notify.is_none() {
        if lane == Lane::Exclusive && verify.is_none() {
            anyhow::bail!(
                "refusing to queue: an --exclusive job with no --notify runs to completion \
                 with nobody mailed — if the log purges, the result is unrecoverable \
                 (sprint!326 T10, the plan-663 three-hour orphaned gate). Pass \
                 --notify name@rig, or drop --exclusive for fire-and-forget work"
            );
        }
        eprintln!(
            "[jobs] WARNING: no notify target — whoami is unavailable in this \
             shell and --notify was not passed; nobody will be mailed the \
             result. Pass --notify name@rig."
        );
    }
    let verify_ref = verify.as_ref();
    let rig_name = match target.as_str() {
        "auto" => {
            let results = agent_mail::rig::status(room, &[])?;
            let exclude: Vec<String> = verify_ref
                .map(|verify| vec![verify.produced_on.clone()])
                .unwrap_or_default();
            agent_mail::jobs::pick_rig(&results, &rigs, &needs, lane, &exclude)?
        }
        name => {
            if let Some(verify) = verify_ref
                && *name == verify.produced_on
            {
                bail!(
                    "refusing to verify job {} on {}: the verifier must be a different rig (issue 055)",
                    verify.origin_job,
                    name
                );
            }
            name.to_string()
        }
    };
    let rig = rigs
        .rigs
        .get(&rig_name)
        .with_context(|| format!("unknown rig {rig_name:?}"))?;
    anyhow::ensure!(
        rig.accepts_jobs,
        "rig {rig_name} takes no jobs (owner rule)"
    );
    let missing: Vec<&str> = needs
        .rig_caps()
        .into_iter()
        .filter(|cap| !rig.caps.iter().any(|own| own == cap))
        .collect();
    anyhow::ensure!(missing.is_empty(), "rig {rig_name} lacks {missing:?}");
    // Issue 095 probed mirrored lists; sprint!326 T1 extends the same
    // fail-closed gate to EVERY --worktree job: every spec row the runner
    // will materialize (primary first, then the --mirror siblings) must
    // resolve on the target at submit — an unresolvable one refuses here,
    // naming it, instead of failing on the rig after the key was claimed.
    if let Some(worktree) = &worktree {
        room.ensure_worktree_resolvable(&rig_name, worktree, mirror.as_deref())
            .context("not queued")?;
    }
    // Issue 139: submit-time servability — an ask that can never be packed
    // beside the Shared-only reserve refuses HERE, naming both numbers, the
    // same fail-loud class as `ensure_gpu_ask_servable`. The probe is
    // submit-time (one targeted status read); a rig that cannot be probed
    // skips the check here and the admission-side `fits` still refuses the
    // start forever — never a silent pass, just a later one.
    let probe_cores = agent_mail::rig::status(room, std::slice::from_ref(&rig_name))
        .ok()
        .and_then(|results| {
            results
                .iter()
                .find(|(name, outcome, _)| name == &rig_name && outcome.is_ok())
                .map(|(_, outcome, _)| outcome.as_ref().expect("checked ok").cores)
        });
    if let Some(rig_cores) = probe_cores
        && let Some(refusal) = agent_mail::jobs::reserve_servability_refusal(
            rig_cores,
            needs.cores,
            lane,
            // Isolated exclusives take the whole box (no seat math); a
            // lending exclusive packs into the reserve like Shared work.
            !isolated,
        )
    {
        bail!("refusing to queue: {refusal}");
    }
    // Issue 139: an explicit GPU declaration only — a --gpu-serial booking
    // without --gpu-mem would pile onto the GPU unaccounted.
    if gpu_serial {
        anyhow::ensure!(
            lane == Lane::Shared,
            "--gpu-serial books on the Shared lane (issue 139)"
        );
        anyhow::ensure!(
            needs.gpu_mem_gb > 0.0,
            "--gpu-serial needs an explicit --gpu-mem GB > 0 (issue 139: the GPU seat is \
             accounted, never implied)"
        );
    }
    if load_invariant {
        anyhow::ensure!(
            lane == Lane::Exclusive,
            "--load-invariant is an Exclusive-lane declaration (issue 139); a Shared job is \
             co-tenant by construction"
        );
    }
    // Isolation flip (owner decree 2026-12-17): --isolated books the verbatim
    // timing contract (full-box drain, no thread caps). --load-invariant is
    // now a deprecated alias for the default lending seat — accepted, no
    // longer meaning-bearing, but still Exclusive-lane-scoped.
    if isolated {
        anyhow::ensure!(
            lane == Lane::Exclusive,
            "--isolated is an Exclusive-lane declaration; a Shared job is co-tenant by \
             construction and never holds the box"
        );
        anyhow::ensure!(
            !load_invariant,
            "--isolated and --load-invariant are opposite contracts — pass --isolated only"
        );
    }
    let title = title.unwrap_or_else(|| argv.join(" ").chars().take(80).collect());
    ensure_urgent_title(urgent, &title)?;
    let movable = movable.unwrap_or_else(|| {
        agent_mail::jobs::default_movable(
            target == "auto",
            lane,
            &argv,
            cwd.as_deref(),
            worktree.as_deref(),
            verify.is_some(),
        )
    });
    let spec = JobSpec {
        id: uuid::Uuid::now_v7().to_string(),
        lane,
        title,
        argv,
        payload_declared,
        cwd,
        needs,
        key: key.clone(),
        notify: notify.clone(),
        notify_mode,
        timeout_secs: timeout,
        worktree,
        mirror,
        verify: verify.clone(),
        result_path,
        est_secs,
        base_est_secs: None,
        urgent,
        movable,
        moved_from: None,
        tenant: tenant.clone(),
        load_invariant,
        // New submits always write the field explicitly: None is reserved
        // for pre-flip records (running grandfathered isolated, queued
        // grandfathered lending).
        isolated: Some(isolated),
        gpu_serial,
        no_cap,
        env: Default::default(),
        submitted_at: chrono::Utc::now().to_rfc3339(),
    };
    if notify.is_none() {
        // The 2026-11-12 silent-loss class: a notify-less rig run mails nobody
        // on start/end — the submitter only learns the outcome by polling. A
        // deliberate fire-and-forget job (a git sweep) can ignore this; a
        // measured or blocking job cannot. Warn at the moment of submission,
        // while the fix is still one flag away.
        eprintln!(
            "warning: no --notify given — nobody will be mailed when this job starts or ends; \
             pass --notify name@rig for any job whose result you are waiting on"
        );
    }
    if let Some(key) = &key {
        // The mirror set joins the key's identity (issue 095): two jobs that
        // differ only in a sibling sha are two runs.
        let referee_key = spec.referee_key().context("--key without a key")?;
        let claim = KeyClaim {
            key: referee_key,
            rig: rig_name.clone(),
            id: spec.id.clone(),
            notify: notify.clone(),
            tenant,
        };
        match room.claim_key_remote(&claim) {
            Ok(KeyOutcome::Duplicate { rig, id }) => {
                println!(
                    "DUPLICATE: key `{key}` is already job {id} on {rig}; not starting another. \
                     You are subscribed: its result mail comes to {}.",
                    notify.as_deref().unwrap_or("(no address)")
                );
                return Ok(0);
            }
            // Issue 088: the referee refused the join. Nothing is queued and
            // the key is untouched — resubmit without --key to fork on
            // purpose, never by accident.
            Ok(KeyOutcome::CrossTenant { owner, claimant }) => bail!(
                "REFUSED: key `{key}` belongs to tenant {}; tenant {claimant} may not join it \
                 (issue 088: --key joins are same-tenant-only). Submit without --key to run \
                 your own copy.",
                owner.as_deref().unwrap_or("(first-party: no tenant)")
            ),
            Ok(KeyOutcome::Claimed) => {}
            Err(error) => {
                eprintln!("DEDUP-DEGRADED (orchestrator unreachable, key not checked): {error:#}")
            }
        }
    }
    let queued = match rig_name == rigs.self_rig {
        true => room.enqueue_job(&spec),
        false => {
            let command = format!(
                "{} rig enqueue {}",
                rig.bin.as_deref().unwrap_or("agent-mail"),
                agent_mail::jobs::encode_spec(&spec)?
            );
            let mut result = Err(anyhow::anyhow!("rig {rig_name} has no ssh route"));
            for route in &rig.ssh {
                // sprint!474: success is the rig confirming THIS spec id (the
                // remote `rig enqueue` answers `queued <id>` for the record it
                // just wrote), not any line starting with `queued ` and not
                // the ssh exit status. Booking on a weaker signal returned an
                // id for a job the rig never registered — the phantom class:
                // no start/end mail can ever arrive and every lease watching
                // the id stalls silently.
                result = room
                    .ssh_lines(route, &command, &format!("queued {}", spec.id))
                    .map(|_| ());
                if result.is_ok() {
                    break;
                }
            }
            result
        }
    };
    if let Err(error) = queued {
        if let Some(key) = spec.referee_key() {
            room.release_key_after_failed_enqueue(&key);
        }
        // sprint!463 T3: the spawn-dead silence. The 01a25edd class died
        // exactly here — the enqueue never landed on the rig, no record
        // existed anywhere, and the booking side sat on the exit-1 stderr
        // nobody was watching (+9 h). The submitter's inbox learns now.
        room.notify_spawn_failure(&spec, &format!("could not queue: {error:#}"));
        return Err(error.context(format!("could not queue on {rig_name}")));
    }
    // Issue 121: a local notify inbox now awaits this job's end mail, so a
    // Zed thread that stops to wait for it reads as waiting, not idle.
    if let Some(inbox) = notify
        .as_deref()
        .and_then(|notify| agent_mail::Address::parse(notify).ok())
        .filter(|address| {
            address
                .rig
                .as_deref()
                .is_none_or(|rig| rig == rigs.self_rig)
        })
    {
        let awaited =
            agent_mail::awaited_jobs::AwaitedJob::from_spec(&spec, &rig_name, chrono::Utc::now());
        if let Err(error) = agent_mail::awaited_jobs::record(room.home(), &inbox.name, &awaited) {
            eprintln!(
                "warning: could not record the awaited job for {}: {error:#}",
                inbox.name
            );
        }
        // Issue 132: a locally chosen name that no session answers as gets
        // its mail, but nothing resumes on it — say so at submit time.
        if agent_mail::session_record::inbox_binding(room, &inbox.name).is_none() {
            eprintln!(
                "note: {} is delivery-only — no live thread, session record or forward on this \
                 rig answers as {:?}, so its end mail lands in that inbox (`agent-mail recv --as {}`) \
                 but resumes nothing. To be resumed, notify your own address: omit --notify (it \
                 defaults to `agent-mail whoami`: a Claude session's name, or codex-<thread> inside \
                 a Zed Codex thread)",
                inbox.name, inbox.name, inbox.name
            );
        }
    }
    println!(
        "queued job {} on {rig_name} ({:?} lane, registration verified on the rig). Mail to {} when it starts and ends; \
         `agent-mail rig status {rig_name}` shows it.",
        spec.id,
        spec.lane,
        notify.as_deref().unwrap_or("(nobody: pass --notify)")
    );
    Ok(0)
}

fn send(room: &Mailroom, args: Vec<String>) -> Result<i32> {
    let mut args = args.into_iter();
    let mut to: Option<String> = None;
    let mut from = None;
    let mut reply_to = None;
    let mut deliver_at = None;
    let mut mode = agent_mail::MailMode::Queued;
    let mut words = Vec::new();
    let mut no_more_flags = false;
    let mut witness = true;
    let mut via_boss = false;
    let mut provider = None;
    // The recipient may sit at `--to NAME` or in the first non-flag slot;
    // everything after a bare `--` is message text, so bodies survive args
    // that happen to start with `-`. A leading unknown flag is an error, not
    // a recipient or folder name (the inbox/--to mis-fire).
    while let Some(arg) = args.next() {
        match (no_more_flags, arg.as_str()) {
            (true, arg) => words.push(arg.to_string()),
            (false, "--") => no_more_flags = true,
            (false, "--to") => {
                let value = args.next().context("--to needs a recipient")?;
                if to.is_some() {
                    bail!("give the recipient once (positional or --to)");
                }
                to = Some(value);
            }
            (false, "--from") => from = Some(args.next().context("--from needs a name")?),
            (false, "--reply-to") => {
                reply_to = Some(args.next().context("--reply-to needs an id")?)
            }
            (false, "--at") => {
                let when = args.next().context("--at needs a time (30m, 8h, 23:45)")?;
                deliver_at = Some(agent_mail::parse_when(&when, chrono::Local::now())?);
            }
            (false, "--mode") => {
                let raw = args
                    .next()
                    .context("--mode needs urgent, steering, fyi or queued")?;
                mode = agent_mail::MailMode::parse(&raw)?;
            }
            (false, "--fyi") => mode = agent_mail::MailMode::Fyi,
            (false, "--no-witness") => witness = false,
            (false, "--via-boss") => via_boss = true,
            (false, "--provider") => {
                let raw = args
                    .next()
                    .context("--provider needs codex, claude or glm")?;
                provider = Some(agent_mail::census::Provider::parse(&raw).with_context(|| {
                    format!("unknown provider {raw:?}; use codex, claude or glm")
                })?);
            }
            (false, other) if other.starts_with("--") && words.is_empty() => {
                bail!(
                    "unknown flag {other}; valid: --to --from --reply-to --at --mode --fyi --no-witness --via-boss --provider, \
                     or `--` to treat the rest as the message"
                )
            }
            (false, arg) if to.is_none() => to = Some(arg.to_string()),
            (false, arg) => words.push(arg.to_string()),
        }
    }
    let to = Address::parse(&to.context("send needs a recipient")?)?;
    if provider.is_some() && to.name != agent_mail::ANY_NAME {
        bail!(
            "--provider qualifies a `*@rig` free-agent send; {} names an inbox",
            to.name
        );
    }
    let body = match words.is_empty() {
        false => words.join(" "),
        true if std::io::stdin().is_terminal() => {
            bail!("no message given (pass it as arguments or on stdin)")
        }
        true => {
            let mut body = String::new();
            std::io::stdin().read_to_string(&mut body)?;
            body
        }
    };
    // sprint!438: a remote-state claim travels with its mechanical witness
    // (or marked UNVERIFIED), stamped here, never typed by the claimant.
    let body = match witness {
        true => match std::env::current_dir()
            .ok()
            .and_then(|cwd| agent_mail::witness::footer(&body, &cwd))
        {
            Some(footer) => body + &footer,
            None => body,
        },
        false => body,
    };
    let delivery = Delivery {
        deliver_at,
        mode,
        via_boss,
        provider,
    };
    deliver_composed(room, to, from, reply_to, delivery, body)
}

/// How and when `send` delivers, as opposed to whom and what.
struct Delivery {
    deliver_at: Option<chrono::DateTime<chrono::Utc>>,
    mode: agent_mail::MailMode,
    via_boss: bool,
    provider: Option<agent_mail::census::Provider>,
}

/// Validates addressing and ships the composed message (the shared tail of
/// the `send` flag paths).
fn deliver_composed(
    room: &Mailroom,
    to: agent_mail::Address,
    from: Option<String>,
    reply_to: Option<String>,
    delivery: Delivery,
    body: String,
) -> Result<i32> {
    let Delivery {
        deliver_at,
        mode,
        via_boss,
        provider,
    } = delivery;
    let from = match from {
        Some(from) => from,
        None => room.whoami()?,
    };
    agent_mail::ensure_broadcast_mode(&to, mode)?;
    let mut envelope = room.compose(&to, &from, body, reply_to)?;
    envelope.deliver_at = deliver_at.map(|at| at.to_rfc3339());
    envelope.mode = mode;
    envelope.via_boss = via_boss;
    envelope.provider = provider;
    let report = room.send(&envelope)?;
    if let Some(reason) = &report.queued {
        println!(
            "QUEUED {} for {}: rig unreachable, parked in the outbox and retried automatically \
             (`agent-mail flush` to retry now)\n  {}",
            report.id,
            report.to,
            reason.replace('\n', "\n  ")
        );
        return Ok(0);
    }
    let mode_note = match mode {
        agent_mail::MailMode::Queued => String::new(),
        mode => format!(", mode {}", mode.as_str()),
    };
    let resolved_note = report
        .resolved_to
        .map(
            |resolution| match (&resolution.reason, resolution.wake_path()) {
                (Some(reason), _) => format!(
                    " (parked in {}: {reason}; the first claimant takes it)",
                    resolution.inbox
                ),
                (None, Some(wake_path)) => format!(
                    " (took it: {}, {} via {wake_path})",
                    resolution.inbox,
                    resolution
                        .provider
                        .map(agent_mail::census::Provider::as_str)
                        .unwrap_or_default()
                ),
                (None, None) if resolution.forward_hops > 0 => format!(
                    " (forwarded x{} to {}, the last linked continuation)",
                    resolution.forward_hops, resolution.inbox
                ),
                (None, None) => format!(" (took it: {})", resolution.inbox),
            },
        )
        .unwrap_or_default();
    println!(
        "sent {} to {}{}{}{}{} in {} ms",
        report.id,
        report.to,
        report
            .via
            .map(|via| format!(" via {via}"))
            .unwrap_or_default(),
        deliver_at
            .map(|at| format!(
                ", delivered at {}",
                at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %Z")
            ))
            .unwrap_or_default(),
        mode_note,
        resolved_note,
        report.elapsed.as_millis()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_mail::MailMode;

    fn room() -> Mailroom {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("m3").unwrap();
        room
    }

    #[test]
    fn send_rejects_flag_shaped_recipients_but_accepts_to_alias() {
        let room = room();
        // The mis-fired pattern that once created inbox/--to: `--to` followed
        // by nothing usable errors, and no folder named after a flag appears.
        let error = send(&room, vec!["--to".into(), "zed-x@m3".into(), "hi".into()])
            .expect_err("send with no message errors on the non-tty stdin path");
        assert!(
            !room.home().join("inbox/--to").exists(),
            "no folder named after a flag"
        );
        let _ = error;

        // `--to NAME` routes through the same validation as the positional
        // recipient; a flag-shaped name is rejected, not turned into a folder.
        let error = send(
            &room,
            vec![
                "--to".into(),
                "--weird@m3".into(),
                "hi".into(),
                "--from".into(),
                "probe".into(),
            ],
        )
        .expect_err("the recipient after --to is still validated");
        assert!(error.to_string().contains("invalid name"), "{error:#}");
        assert!(
            !room.home().join("inbox/--weird").exists(),
            "no folder named after a flag"
        );
    }

    #[test]
    fn urgent_requires_the_approved_title_prefix() {
        ensure_urgent_title(false, "plain title").unwrap();
        ensure_urgent_title(true, "[urgent] drain the stuck verify ledger").unwrap();
        let error = ensure_urgent_title(true, "plain title")
            .expect_err("urgent without the [urgent] prefix is refused");
        assert!(error.to_string().contains("[urgent]"), "{error:#}");
    }

    #[test]
    fn set_flags_parse_strictly() {
        let parse = |args: Vec<&str>| {
            parse_set_flags(
                &mut args
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        };
        let parsed = parse(vec!["--est", "30m"]).unwrap();
        assert_eq!(parsed.est_secs, Some(1_800));
        assert_eq!(parsed.urgent, None);
        assert!(parsed.seats.is_empty());
        let parsed = parse(vec!["--urgent"]).unwrap();
        assert_eq!(parsed.urgent, Some(true));
        let parsed = parse(vec!["--est", "45s", "--deurgent"]).unwrap();
        assert_eq!((parsed.est_secs, parsed.urgent), (Some(45), Some(false)));
        assert!(parse(vec![]).is_err(), "empty flags are refused");
        assert!(parse(vec!["--est"]).is_err(), "--est needs a duration");
        assert!(parse(vec!["--top"]).is_err(), "unknown flags are refused");
        assert!(parse(vec!["--cores"]).is_err(), "--cores needs a value");
        // Issue 139 T9(c) follow-up: seat flags parse on both lanes now.
        let parsed = parse(vec!["--cores", "5", "--exclusive", "--load-invariant"]).unwrap();
        assert_eq!(parsed.seats.cores, Some(5.0));
        assert_eq!(parsed.seats.lane, Some(agent_mail::jobs::Lane::Exclusive));
        assert_eq!(parsed.seats.load_invariant, Some(true));
        let parsed = parse(vec!["--mem", "8", "--shared", "--gpu-serial"]).unwrap();
        assert_eq!(parsed.seats.mem_gb, Some(8.0));
        assert_eq!(parsed.seats.gpu_serial, Some(true));
    }

    #[test]
    fn send_after_separator_keeps_flag_shaped_body() {
        let room = room();
        // `send bob@m3 -- --weird text` must mail the dashes verbatim.
        let error = send(
            &room,
            vec![
                "zed-x@m3".into(),
                "--".into(),
                "--weird".into(),
                "text".into(),
                "--from".into(),
                "probe".into(),
            ],
        );
        assert!(
            error.is_err(),
            "stdin path still runs; only the parse matters here"
        );
    }

    #[test]
    fn send_unknown_flag_errors_instead_of_becoming_the_message() {
        let room = room();
        let error = send(
            &room,
            vec!["zed-x@m3".into(), "--as".into(), "something".into()],
        )
        .expect_err("unknown flags must not turn into mail");
        assert!(error.to_string().contains("unknown flag --as"), "{error:#}");
        assert!(
            !dir_has_inbox(&room, "--as"),
            "no folder named after a flag"
        );
    }

    #[test]
    fn maintenance_inboxes_reach_the_any_park_only_when_named() {
        // katgpt-rs issue 1284 row 7: a bare cancel keeps the guard (the
        // park is nobody's own); naming `_any` — directly or as the
        // `*@<rig>` spelling that parks there — is the one CLI exit the
        // broadcast litter has.
        let names = vec![
            agent_mail::ANY_NAME.to_string(),
            "zed-me".to_string(),
            "zed-alias".to_string(),
        ];
        assert_eq!(
            maintenance_inboxes(&names, false),
            vec!["zed-me".to_string(), "zed-alias".to_string()]
        );
        assert_eq!(
            maintenance_inboxes(&names, true),
            vec![
                "zed-me".to_string(),
                "zed-alias".to_string(),
                agent_mail::ANY_NAME.to_string()
            ]
        );
        // `--as _any` alone: the default `_any` is filtered, the explicit
        // one is added back — a single entry, not a duplicate.
        let only_any = vec![agent_mail::ANY_NAME.to_string()];
        assert_eq!(maintenance_inboxes(&only_any, true), only_any);
    }

    #[test]
    fn validate_name_rejects_leading_dash() {
        assert!(agent_mail::validate_name("--as").is_err());
        assert!(agent_mail::validate_name("-x").is_err());
        assert!(agent_mail::validate_name("zed-x").is_ok());
        assert!(agent_mail::validate_name("x_1.y").is_ok());
    }

    /// Issue 088: a malformed `--tenant` refuses at submit and never queues.
    #[test]
    fn a_malformed_tenant_flag_refuses_at_submit_and_never_queues() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let run = |args: &[&str]| rig_run(&room, args.iter().map(|arg| arg.to_string()).collect());
        for junk in ["", "partner a", "partner/a", "-lead", ".dot", "a;b"] {
            let error = run(&["bmo", "--tenant", junk, "--", "true"]).expect_err(junk);
            assert!(
                format!("{error:#}").contains("--tenant"),
                "{junk:?}: {error:#}"
            );
        }
        // A missing value is a usage error, not an empty tenant.
        assert!(run(&["bmo", "--tenant", "--", "true"]).is_err());
        // Nothing reached the queue on any refusal.
        let queue = room.home().join("jobs/queue");
        assert!(
            !queue.exists() || std::fs::read_dir(&queue).unwrap().next().is_none(),
            "a refused submit never queues"
        );
        // Without --tenant the flag loop is untouched: parsing succeeds and
        // the (unknown-rig) failure is downstream, exactly as before.
        let error = run(&["no-such-rig", "--", "true"]).expect_err("unknown rig");
        assert!(format!("{error:#}").contains("unknown rig"), "{error:#}");
    }

    fn dir_has_inbox(room: &Mailroom, name: &str) -> bool {
        room.home().join("inbox").join(name).exists()
    }

    /// Issue 095: a mirrored submit's refusals fire in `rig run`, before any
    /// rig is probed, and a refused submit never queues.
    #[test]
    fn mirror_submit_refusals_fire_before_anything_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let run = |args: &[&str]| rig_run(&room, args.iter().map(|arg| arg.to_string()).collect());
        // `--mirror` without `--worktree`.
        let error =
            run(&["bmo", "--mirror", "lib@b", "--", "true"]).expect_err("mirror without worktree");
        assert!(
            format!("{error:#}").contains("--mirror needs --worktree"),
            "{error:#}"
        );
        // Duplicate siblings.
        let error = run(&[
            "bmo",
            "--worktree",
            "app@a",
            "--mirror",
            "lib@b,lib@c",
            "--",
            "true",
        ])
        .expect_err("duplicate siblings");
        assert!(
            format!("{error:#}").contains("duplicate mirror sibling lib"),
            "{error:#}"
        );
        // sprint!430: repeated --mirror flags APPEND (comma-joined) — the
        // same repo across two flags must still hit the duplicate refusal,
        // proving both values reached the validator instead of the old
        // keep-last collapse silently dropping the first.
        let error = run(&[
            "bmo",
            "--worktree",
            "app@a",
            "--mirror",
            "lib@b",
            "--mirror",
            "lib@c",
            "--",
            "true",
        ])
        .expect_err("duplicate siblings across repeated flags");
        assert!(
            format!("{error:#}").contains("duplicate mirror sibling lib"),
            "{error:#}"
        );
        // The primary listed as its own sibling.
        let error = run(&[
            "bmo",
            "--worktree",
            "app@a",
            "--mirror",
            "lib@b,app@a",
            "--",
            "true",
        ])
        .expect_err("primary in the list");
        assert!(
            format!("{error:#}").contains("is the primary repo"),
            "{error:#}"
        );
        // A malformed sibling (an unquoted shell metachar would once have been
        // interpolated straight into the probe's command string).
        let error = run(&[
            "bmo",
            "--worktree",
            "app@a",
            "--mirror",
            "lib@b;id",
            "--",
            "true",
        ])
        .expect_err("malformed revision");
        assert!(
            format!("{error:#}").contains("invalid revision"),
            "{error:#}"
        );
        // A missing value is a usage error, not an empty mirror.
        assert!(run(&["bmo", "--worktree", "app@a", "--mirror", "--", "true"]).is_err());
        // Nothing reached the queue on any refusal.
        let queue = room.home().join("jobs/queue");
        assert!(
            !queue.exists() || std::fs::read_dir(&queue).unwrap().next().is_none(),
            "a refused submit never queues"
        );
    }

    #[test]
    fn the_sibling_cap_arms_at_submit_unless_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let run = |args: &[&str]| rig_run(&room, args.iter().map(|arg| arg.to_string()).collect());
        let nine: Vec<String> = (0..9).map(|index| format!("s{index}@sha")).collect();
        let nine = nine.join(",");
        let mut over = vec!["no-such-rig", "--worktree", "app@a", "--mirror", &nine];
        over.extend(["--", "true"]);
        let error = run(&over).expect_err("nine siblings without the override");
        let message = format!("{error:#}");
        assert!(
            message.contains("9 siblings; the cap is 8") && message.contains("--allow-big-mirror"),
            "{message}"
        );
        // With the override the cap is behind us: the submit proceeds to the
        // rig lookup and fails THERE, exactly like a flag-less unknown-rig run.
        let mut allowed = vec![
            "no-such-rig",
            "--worktree",
            "app@a",
            "--mirror",
            &nine,
            "--allow-big-mirror",
        ];
        allowed.extend(["--", "true"]);
        let error = run(&allowed).expect_err("unknown rig");
        assert!(format!("{error:#}").contains("unknown rig"), "{error:#}");
    }

    /// A mirrored submit is probed on the target before it queues. On this rig
    /// the fixture repos are not under `$HOME/git`, so the probe refuses and
    /// names what it could not resolve — which is what proves the probe is
    /// wired into submit, and that nothing was queued behind its back.
    #[cfg(unix)]
    #[test]
    fn a_mirrored_submit_probes_the_target_before_queueing() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        // `init` names this rig but leaves the rig map empty; a real rigs.json
        // lists every rig, self included. No route is needed: the self-rig
        // probe runs locally.
        std::fs::write(
            dir.path().join("rigs.json"),
            r#"{"self":"bmo","orchestrator":"bmo","rigs":{"bmo":{"ssh":[]}}}"#,
        )
        .unwrap();
        // A repo name no rig keeps, so the outcome does not depend on what
        // happens to be checked out on the box running the test.
        let error = rig_run(
            &room,
            vec![
                "bmo".into(),
                "--worktree".into(),
                "zz-i095-no-such-repo@a".into(),
                "--mirror".into(),
                "zz-i095-no-such-lib@b".into(),
                "--".into(),
                "true".into(),
            ],
        )
        .expect_err("the probe must refuse");
        let message = format!("{error:#}");
        assert!(
            message.contains("rig bmo cannot resolve")
                && message.contains("zz-i095-no-such-repo@a")
                && message.contains("zz-i095-no-such-lib@b"),
            "{message}"
        );
        assert!(message.contains("not queued"), "{message}");
        let queue = room.home().join("jobs/queue");
        assert!(
            !queue.exists() || std::fs::read_dir(&queue).unwrap().next().is_none(),
            "a refused submit never queues"
        );
    }

    /// Issue 093 at the submit door: a plain `--worktree` job whose cwd is the
    /// worktree root cannot `cd <repo>` — refused at submit, never queued.
    #[test]
    fn a_plain_worktree_job_that_cds_into_its_repo_refuses_at_submit() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let run = |args: &[&str]| rig_run(&room, args.iter().map(|arg| arg.to_string()).collect());
        for command in [
            "cd app",
            "cd app; cargo test",
            "cd app && cargo test",
            "cd app/crates && cargo test",
        ] {
            let error = run(&["bmo", "--worktree", "app@abc", "--", command])
                .expect_err("a dead `cd <repo>` must refuse at submit");
            let message = format!("{error:#}");
            assert!(
                message.contains("cwd is the worktree root (the app tree itself)"),
                "{command:?}: {message}"
            );
            assert!(
                message.contains("--cwd") && message.contains("--mirror"),
                "{message}"
            );
        }
        // The same death spelled as a shell the argv runs directly.
        let error = run(&[
            "bmo",
            "--worktree",
            "app@abc",
            "--",
            "bash",
            "-lc",
            "cd app && cargo test",
        ])
        .expect_err("bash -lc 'cd app' must refuse too");
        assert!(
            format!("{error:#}").contains("cwd is the worktree root"),
            "{error:#}"
        );
        // Nothing reached the queue on any refusal.
        let queue = room.home().join("jobs/queue");
        assert!(
            !queue.exists() || std::fs::read_dir(&queue).unwrap().next().is_none(),
            "a refused submit never queues"
        );
        // The healthy neighbours are not caught by the same door: they get
        // past it and fail later, on the rig lookup (this room has no rigs).
        for command in [
            "echo \"cd app\"",
            "cd application && cargo test",
            "cargo test",
        ] {
            let error = run(&["no-such-rig", "--worktree", "app@abc", "--", command])
                .expect_err("unknown rig downstream");
            let message = format!("{error:#}");
            assert!(message.contains("unknown rig"), "{command:?}: {message}");
            assert!(
                !message.contains("cwd is the worktree root"),
                "{command:?} was mistaken for the dead cd: {message}"
            );
        }
    }

    /// The silent arm: under `--mirror` the cwd is the mirror ROOT and
    /// `cd <repo>` is exactly right, so the same command sails past this door.
    /// It then stops at the NEXT door — the resolvability probe — which is what
    /// shows the cd check stayed silent.
    #[cfg(unix)]
    #[test]
    fn a_mirrored_job_may_cd_into_its_repo() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        std::fs::write(
            dir.path().join("rigs.json"),
            r#"{"self":"bmo","orchestrator":"bmo","rigs":{"bmo":{"ssh":[]}}}"#,
        )
        .unwrap();
        let error = rig_run(
            &room,
            vec![
                "bmo".into(),
                "--worktree".into(),
                "zz-i095-no-such-repo@a".into(),
                "--mirror".into(),
                "zz-i095-no-such-lib@b".into(),
                "--".into(),
                "cd zz-i095-no-such-repo && cargo test".into(),
            ],
        )
        .expect_err("stopped at the probe, not at the cd check");
        let message = format!("{error:#}");
        assert!(
            message.contains("rig bmo cannot resolve"),
            "expected the probe's refusal: {message}"
        );
        assert!(
            !message.contains("cwd is the worktree root"),
            "a mirrored job tripped the cd check: {message}"
        );
    }

    #[test]
    fn usage_documents_the_mirror_surface() {
        for flag in [
            "--mirror lib@sha2,render@sha3",
            "--allow-big-mirror",
            "AGENT_MAIL_MIRROR_TARGETS",
            "AGENT_MAIL_MIRROR_ROOT",
        ] {
            assert!(USAGE.contains(flag), "USAGE is missing {flag:?}");
        }
    }

    // MailMode is re-exported through this module's scope for readability.
    #[allow(dead_code)]
    fn _mode_type_check(_mode: MailMode) {}
}
