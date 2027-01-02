//! Issue 132: agent-mail for Zed-hosted Codex threads, against a fixture
//! mailroom (the live-session reproduction is these fixtures).

use super::*;
use crate::auto_prompt::continuation_cap::{
    AwaitedJobSessions, arm_signals, can_recover, send_handoff,
};
use crate::codex_mail::MailroomOverride;
use agent_mail::census::{ArmSignals, ArmedThread, Census, PriceClass};
use agent_mail::{Address, Mailroom, awaited_jobs, session_record};

fn fixture_mailroom(cx: &mut TestAppContext) -> (tempfile::TempDir, Arc<Mailroom>) {
    let home = tempfile::tempdir().expect("tempdir");
    let mailroom = Arc::new(Mailroom::new(home.path().to_path_buf()));
    mailroom.init("amo").expect("init mailroom");
    cx.update(|cx| cx.set_global(MailroomOverride(mailroom.clone())));
    (home, mailroom)
}

fn mail(mailroom: &Mailroom, to: &str, body: &str) {
    let envelope = mailroom
        .compose(
            &Address::parse(to).expect("address"),
            "jobs@bmo",
            body.to_string(),
            None,
        )
        .expect("compose");
    mailroom.deliver(&envelope).expect("deliver");
}

fn await_job(mailroom: &Mailroom, inbox: &str, id: &str) {
    let now = chrono::Utc::now();
    awaited_jobs::record(
        mailroom.home(),
        inbox,
        &awaited_jobs::AwaitedJob {
            id: id.to_string(),
            rig: "bmo".to_string(),
            title: "gate".to_string(),
            submitted_at: now,
            deadline: now + chrono::Duration::hours(1),
        },
    )
    .expect("record awaited job");
}

fn codex_connection() -> StubAgentConnection {
    StubAgentConnection::new().with_agent_id(agent_servers::CODEX_ID.into())
}

async fn setup_codex_thread(
    connection: StubAgentConnection,
    cx: &mut TestAppContext,
) -> (
    Entity<ConversationView>,
    Entity<AcpThread>,
    &mut VisualTestContext,
) {
    let (conversation_view, cx) =
        setup_conversation_view(StubAgentServer::new(connection), cx).await;
    add_to_workspace(conversation_view.clone(), cx);
    active_thread(&conversation_view, cx).update(cx, |view, _| {
        view.fork.auto_prompt_enabled = true;
    });
    let thread = active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
    cx.run_until_parked();
    (conversation_view, thread, cx)
}

fn poll(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
}

fn user_messages(thread: &Entity<AcpThread>, cx: &mut VisualTestContext) -> Vec<String> {
    thread.read_with(cx, |thread, cx| {
        thread
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                AgentThreadEntry::UserMessage(message) => Some(message.content.to_markdown(cx)),
                _ => None,
            })
            .collect()
    })
}

/// The address a Codex thread with `thread`'s session id answers as.
fn inbox(thread: &Entity<AcpThread>, cx: &mut VisualTestContext) -> String {
    thread
        .read_with(cx, |thread, _| {
            session_record::codex_thread_inbox(&thread.session_id().0)
        })
        .expect("codex inbox")
}

#[gpui::test]
async fn test_codex_thread_binds_its_inbox_in_the_shared_lookup(cx: &mut TestAppContext) {
    init_test(cx);
    let (_home, mailroom) = fixture_mailroom(cx);
    let (_view, thread, cx) = setup_codex_thread(codex_connection(), cx).await;

    let inbox = inbox(&thread, cx);
    assert_eq!(
        thread.read_with(cx, |thread, _| crate::codex_mail::thread_inbox(thread)),
        Some(inbox.clone())
    );
    assert_eq!(
        session_record::inbox_binding(&mailroom, &inbox),
        Some("a recorded agent session"),
        "the session-owned address resolves through the session records"
    );
    let record = session_record::SessionStore::for_mailroom(&mailroom)
        .find_by_inbox(&inbox)
        .expect("session record");
    assert_eq!(
        record.session_id,
        thread.read_with(cx, |thread, _| thread.session_id().to_string())
    );
    assert_eq!(record.entrypoint, None, "never relaunched with `claude`");
}

#[gpui::test]
async fn test_codex_end_turn_with_pending_jobs_waits_then_one_end_mail_resumes_once(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let (_home, mailroom) = fixture_mailroom(cx);
    let connection = codex_connection();
    let (conversation_view, thread, cx) = setup_codex_thread(connection.clone(), cx).await;
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let inbox = inbox(&thread, cx);
    await_job(&mailroom, &inbox, "01a27500-0000-7000-8000-0000aaaaaaaa");
    await_job(&mailroom, &inbox, "01a27500-0000-7000-8000-0000bbbbbbbb");

    let turn = thread.update(cx, |thread, cx| thread.send_raw("queue two gates", cx));
    cx.run_until_parked();
    cx.update(|_, _| connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn));
    turn.await.log_err();
    cx.run_until_parked();

    active_thread(&conversation_view, cx).read_with(cx, |view, _| {
        assert_eq!(
            view.fork.auto_prompt_state,
            crate::auto_prompt::AutoPromptState::WaitingForBackground,
            "pending jobs park the turn instead of continuing it"
        );
        assert_eq!(
            view.fork.awaited_jobs_detail.as_deref(),
            Some("2 rig jobs pending on bmo")
        );
    });
    assert!(
        thread.read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "the sidebar row reads as waiting"
    );
    assert_eq!(user_messages(&thread, cx).len(), 1, "no idle continuation");

    let waiter = active_thread(&conversation_view, cx);
    cx.update(|_, cx| {
        cx.set_global(AwaitedJobSessions([session_id.to_string()].into()));
        let signals = arm_signals(&waiter, cx);
        assert!(signals.is_dormant(), "{signals:?}");
        assert!(!signals.is_active());
    });

    // A progress notice is fyi: it neither resumes the thread nor ends the wait.
    let progress = mailroom
        .compose(
            &Address::parse(&format!("{inbox}@amo")).expect("address"),
            "jobs@bmo",
            "job aaaaaaaa STARTED on bmo (Shared lane): gate".to_string(),
            None,
        )
        .map(|mut envelope| {
            envelope.mode = agent_mail::MailMode::Fyi;
            envelope
        })
        .expect("compose");
    mailroom.deliver(&progress).expect("deliver");
    poll(cx);
    assert_eq!(user_messages(&thread, cx).len(), 1);

    mail(
        &mailroom,
        &format!("{inbox}@amo"),
        "job aaaaaaaa DONE on bmo (exit 0): gate",
    );
    poll(cx);
    let messages = user_messages(&thread, cx);
    assert_eq!(messages.len(), 2, "the end mail resumes the Codex session");
    assert!(messages[1].contains("job aaaaaaaa DONE on bmo"));
    assert!(thread.read_with(cx, |thread, _| thread.latest_submission_was_mail()));
    assert!(!thread.read_with(cx, |thread, _| thread.is_waiting_for_mail()));
    assert!(mailroom.peek(std::slice::from_ref(&inbox)).is_empty());

    cx.update(|_, _| connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn));
    cx.run_until_parked();
    // The other job is still pending, so the mail turn's end waits again.
    active_thread(&conversation_view, cx).read_with(cx, |view, _| {
        assert_eq!(
            view.fork.awaited_jobs_detail.as_deref(),
            Some("1 rig job pending on bmo")
        );
    });

    // A re-sent end notice for the same job is dropped, not a second resume.
    mail(
        &mailroom,
        &format!("{inbox}@amo"),
        "job aaaaaaaa DONE on bmo (exit 0): gate",
    );
    poll(cx);
    assert_eq!(user_messages(&thread, cx).len(), 2);
    assert!(mailroom.peek(std::slice::from_ref(&inbox)).is_empty());
}

#[gpui::test]
async fn test_codex_mail_defers_while_streaming_and_respects_disable(cx: &mut TestAppContext) {
    init_test(cx);
    let (_home, mailroom) = fixture_mailroom(cx);
    let connection = codex_connection();
    let (conversation_view, thread, cx) = setup_codex_thread(connection.clone(), cx).await;
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let inbox = inbox(&thread, cx);

    let turn = thread.update(cx, |thread, cx| thread.send_raw("working", cx));
    cx.run_until_parked();
    mail(
        &mailroom,
        &format!("{inbox}@amo"),
        "job cccccccc FAILED on bmo (exit 1): bench",
    );
    poll(cx);
    assert_eq!(
        user_messages(&thread, cx).len(),
        1,
        "deferred while streaming"
    );
    assert_eq!(mailroom.peek(std::slice::from_ref(&inbox)).len(), 1);

    active_thread(&conversation_view, cx).update(cx, |view, _| {
        view.fork.auto_prompt_enabled = false;
    });
    cx.update(|_, _| connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn));
    turn.await.log_err();
    poll(cx);
    assert_eq!(user_messages(&thread, cx).len(), 1, "disabled: no resume");
    assert_eq!(
        mailroom.peek(std::slice::from_ref(&inbox)).len(),
        1,
        "the result stays readable in the inbox"
    );

    active_thread(&conversation_view, cx).update(cx, |view, _| {
        view.fork.auto_prompt_enabled = true;
    });
    poll(cx);
    let messages = user_messages(&thread, cx);
    assert_eq!(messages.len(), 2);
    assert!(messages[1].contains("job cccccccc FAILED on bmo"));
}

#[gpui::test]
async fn test_unbound_threads_never_claim_codex_mail(cx: &mut TestAppContext) {
    init_test(cx);
    let (_home, mailroom) = fixture_mailroom(cx);
    let connection = StubAgentConnection::new();
    let (conversation_view, cx) =
        setup_conversation_view(StubAgentServer::new(connection), cx).await;
    add_to_workspace(conversation_view.clone(), cx);
    let thread = active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
    active_thread(&conversation_view, cx).update(cx, |view, _| {
        view.fork.auto_prompt_enabled = true;
    });
    cx.run_until_parked();

    let inbox = inbox(&thread, cx);
    assert_eq!(
        thread.read_with(cx, |thread, _| crate::codex_mail::thread_inbox(thread)),
        None
    );
    assert_eq!(
        session_record::inbox_binding(&mailroom, &inbox),
        None,
        "an address no Codex thread bound is delivery-only"
    );
    mail(
        &mailroom,
        &format!("{inbox}@amo"),
        "job dddddddd DONE on bmo (exit 0): gate",
    );
    poll(cx);
    assert!(user_messages(&thread, cx).is_empty());
    assert_eq!(mailroom.peek(std::slice::from_ref(&inbox)).len(), 1);
}

#[gpui::test]
async fn test_codex_mail_waits_after_a_user_stop(cx: &mut TestAppContext) {
    init_test(cx);
    let (_home, mailroom) = fixture_mailroom(cx);
    let connection = codex_connection();
    let (_view, thread, cx) = setup_codex_thread(connection.clone(), cx).await;
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let inbox = inbox(&thread, cx);

    let turn = thread.update(cx, |thread, cx| thread.send_raw("queue a gate", cx));
    cx.run_until_parked();
    cx.update(|_, _| connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn));
    turn.await.log_err();
    poll(cx);
    // Codex is in the issue-117 Summary guard's scope, so a stop without a
    // Summary may already have been re-prompted: compare against this count.
    let before = user_messages(&thread, cx).len();
    if thread.read_with(cx, |thread, _| thread.status()) != ThreadStatus::Idle {
        cx.update(|_, _| connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn));
        poll(cx);
    }
    assert_eq!(
        thread.read_with(cx, |thread, _| thread.status()),
        ThreadStatus::Idle
    );
    let before = before.max(user_messages(&thread, cx).len());
    cx.update(|_, cx| crate::auto_prompt::record_user_stop(&session_id, cx));
    mail(
        &mailroom,
        &format!("{inbox}@amo"),
        "job eeeeeeee CANCELLED on bmo: gate",
    );
    poll(cx);
    assert_eq!(
        user_messages(&thread, cx).len(),
        before,
        "a user stop is respected"
    );
    assert_eq!(mailroom.peek(std::slice::from_ref(&inbox)).len(), 1);
}

#[gpui::test]
async fn continuation_cap_recovers_one_handoff_after_job_parks(cx: &mut TestAppContext) {
    init_test(cx);
    let (_home, _mailroom) = fixture_mailroom(cx);
    let (conversation, thread, cx) = setup_codex_thread(codex_connection(), cx).await;
    let view = active_thread(&conversation, cx);
    let handoff = "## Thread Summary\n\nResume the build.";
    view.update_in(cx, |view, window, cx| {
        view.fork.auto_prompt_enabled = false;
        view.message_editor.update(cx, |editor, cx| {
            let text =
                format!("> **continuation blocked: 2 active ≥ cap 2 — queued.**\n\n{handoff}");
            editor.set_message(
                vec![agent_client_protocol::schema::v2::ContentBlock::Text(
                    agent_client_protocol::schema::v2::TextContent::new(text),
                )],
                window,
                cx,
            );
        });
    });
    let generator = ArmSignals {
        generating: true,
        ..Default::default()
    };
    let parked = ArmSignals {
        awaited_job: true,
        ..Default::default()
    };
    for (second, expected) in [(generator, false), (parked, true), (parked, false)] {
        let census = Census::new(
            [generator, second]
                .into_iter()
                .enumerate()
                .map(|(i, signals)| ArmedThread {
                    session: i.to_string(),
                    title: String::new(),
                    signals,
                    class: PriceClass::Codex,
                    window: 0,
                })
                .collect(),
            2,
            0,
        );
        view.update_in(cx, |view, window, cx| {
            let eligible = can_recover(view, &census, cx);
            assert_eq!(eligible, expected);
            if eligible {
                send_handoff(view, window, cx);
            }
        });
        cx.run_until_parked();
    }
    assert_eq!(user_messages(&thread, cx), [handoff]);
}
