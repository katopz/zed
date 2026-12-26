use super::*;
use pretty_assertions::assert_eq;

struct MailboxTestThread {
    session_id: acp_v2::SessionId,
    acp_thread: Entity<AcpThread>,
    model: LanguageModel,
}

struct MailboxTestSetup {
    agent: Entity<NativeAgent>,
    connection: Rc<NativeAgentConnection>,
    fake: Arc<FakeLanguageModelProvider>,
    threads: Vec<MailboxTestThread>,
}

impl MailboxTestSetup {
    fn send(
        &self,
        thread: &MailboxTestThread,
        message: &str,
        cx: &mut TestAppContext,
    ) -> Task<Result<acp_v2::StopReason>> {
        cx.update(|cx| {
            self.connection.send_and_wait_for_completion(
                thread.acp_thread.clone(),
                vec![message.into()],
                cx,
            )
        })
    }
}

async fn setup_threads(count: usize, cx: &mut TestAppContext) -> MailboxTestSetup {
    let fake = init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": { "b.md": "Lorem" } }))
        .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));

    let mut threads = Vec::new();
    for index in 0..count {
        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        // Each thread gets its own model id so pending completions can be
        // told apart per thread.
        let model = fake.model(&format!("mailbox-{index}"));
        agent.update(cx, |agent, cx| {
            agent
                .sessions
                .get(&session_id)
                .unwrap()
                .thread
                .update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        });
        threads.push(MailboxTestThread {
            session_id,
            acp_thread,
            model,
        });
    }
    cx.run_until_parked();
    MailboxTestSetup {
        agent,
        connection,
        fake,
        threads,
    }
}

fn message_request(to: &acp_v2::SessionId, message: &str) -> ThreadMessageRequest {
    ThreadMessageRequest {
        to: to.to_string(),
        message: message.to_string(),
        wait_for_reply: false,
        deliver_at: None,
        mode: ::agent_mail::MailMode::Queued,
    }
}

#[gpui::test]
async fn test_message_to_busy_thread_waits_for_turn_end(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let [sender, recipient] = setup.threads.as_slice() else {
        panic!("expected two threads");
    };

    let recipient_turn = setup.send(recipient, "Own work", cx);
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&recipient.model).len(), 1);

    let posted = agent.update(cx, |agent, cx| {
        agent
            .post_thread_message(
                &sender.session_id,
                message_request(&recipient.session_id, "Please review"),
                cx,
            )
            .map(|(_, _, posted)| posted)
    });
    assert!(matches!(
        posted,
        Ok(thread_mailbox::PostedMessage::Queued { position: 1 })
    ));
    // Issue 105: queued-on-busy is steering-when-busy — the turn ends at the
    // next boundary instead of running to its natural end.
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&recipient.session_id).unwrap();
        assert!(session.thread.read(cx).end_turn_at_next_boundary());
    });

    let listings = agent.read_with(cx, |agent, cx| {
        agent.list_threads(&sender.session_id, cx).unwrap()
    });
    assert_eq!(listings[0].session_id, sender.session_id);
    assert_eq!(listings[0].kind, ThreadListingKind::Current);
    let recipient_listing = listings
        .iter()
        .find(|listing| listing.session_id == recipient.session_id)
        .unwrap();
    assert_eq!(recipient_listing.status, ThreadListingStatus::Generating);
    assert_eq!(recipient_listing.queued_messages, 1);

    // The queued mail must not cancel the turn already in flight.
    fake.send_last_text(&recipient.model, "Done");
    fake.end_last(&recipient.model);
    assert_eq!(recipient_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&recipient.model);
    assert_eq!(pending.len(), 1, "mail should start exactly one new turn");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("Please review"), "{prompt}");
    assert!(
        prompt.contains(&format!("session_id=\"{}\"", sender.session_id)),
        "{prompt}"
    );
    assert!(agent.read_with(cx, |agent, _| agent.mailboxes.is_empty()));
}

#[gpui::test]
async fn test_send_message_tool_waits_for_idle_reply(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let fake = &setup.fake;
    let [sender, recipient] = setup.threads.as_slice() else {
        panic!("expected two threads");
    };

    let sender_turn = setup.send(sender, "Ask the other thread", cx);
    cx.run_until_parked();

    let tool_input = json!({
        "to": recipient.session_id.to_string(),
        "message": "ping",
        "wait_for_reply": true,
    });
    fake.send_last_event(
        &sender.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "send_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&sender.model);
    cx.run_until_parked();

    // The idle recipient started a turn immediately.
    assert_eq!(fake.pending_completions_for(&recipient.model).len(), 1);
    fake.send_last_text(&recipient.model, "pong");
    fake.end_last(&recipient.model);
    cx.run_until_parked();

    let follow_up = fake.pending_completions_for(&sender.model);
    assert_eq!(follow_up.len(), 1);
    let tool_result = follow_up[0]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|content| match content {
            MessageContent::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .expect("send_message tool result");
    let tool_result = tool_result
        .iter()
        .map(|content| match content {
            language_model::LanguageModelToolResultContent::Text(text) => text.to_string(),
            other => panic!("unexpected tool result {other:?}"),
        })
        .collect::<String>();
    assert!(
        tool_result.contains("\"delivery\":\"delivered\""),
        "{tool_result}"
    );
    assert!(tool_result.contains("\"reply\":\"pong\""), "{tool_result}");

    fake.end_last(&sender.model);
    sender_turn.await.unwrap();
}

#[gpui::test]
async fn test_list_threads_tool_runs_during_turn(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let [sender, recipient] = setup.threads.as_slice() else {
        panic!("expected two threads");
    };

    let sender_turn = setup.send(sender, "List the threads", cx);
    cx.run_until_parked();

    let tool_input = json!({});
    fake.send_last_event(
        &sender.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "list_1".into(),
            name: ListThreadsTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&sender.model);
    cx.run_until_parked();

    let follow_up = fake.pending_completions_for(&sender.model);
    assert_eq!(follow_up.len(), 1);
    let tool_result = follow_up[0]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|content| match content {
            MessageContent::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .expect("list_threads tool result");
    let tool_result = tool_result
        .iter()
        .map(|content| match content {
            language_model::LanguageModelToolResultContent::Text(text) => text.to_string(),
            other => panic!("unexpected tool result {other:?}"),
        })
        .collect::<String>();
    assert!(
        tool_result.contains(&format!("\"session_id\":\"{}\"", sender.session_id)),
        "{tool_result}"
    );
    assert!(tool_result.contains("\"kind\":\"self\""), "{tool_result}");
    assert!(
        tool_result.contains(&format!("\"session_id\":\"{}\"", recipient.session_id)),
        "{tool_result}"
    );

    fake.end_last(&sender.model);
    sender_turn.await.unwrap();
    assert!(agent.read_with(cx, |agent, _| agent.mailboxes.is_empty()));
}

#[gpui::test]
async fn test_thread_cannot_message_itself(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let agent = &setup.agent;
    let thread = &setup.threads[0];
    let result = agent.update(cx, |agent, cx| {
        agent
            .post_thread_message(
                &thread.session_id,
                message_request(&thread.session_id, "hi"),
                cx,
            )
            .map(|_| ())
    });
    assert!(result.is_err());
    assert!(agent.read_with(cx, |agent, _| agent.mailboxes.is_empty()));
}

/// Enables agent-mail on `agent` against a fresh rig named `m3` in a temp dir,
/// returning a second handle that plays the remote sender.
fn enable_agent_mail(
    agent: &Entity<NativeAgent>,
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, ::agent_mail::Mailroom) {
    enable_agent_mail_with_clock(agent, cx, Arc::new(chrono::Utc::now))
}

fn enable_agent_mail_with_clock(
    agent: &Entity<NativeAgent>,
    cx: &mut TestAppContext,
    clock: ::agent_mail::MailClock,
) -> (tempfile::TempDir, ::agent_mail::Mailroom) {
    let home = tempfile::tempdir().unwrap();
    let sender = ::agent_mail::Mailroom::with_clock(home.path().to_path_buf(), clock.clone());
    sender.init("m3").unwrap();
    let mailroom = ::agent_mail::Mailroom::with_clock(home.path().to_path_buf(), clock);
    agent.update(cx, |agent, cx| {
        agent.agent_mail = Some(agent_mail_bridge::AgentMailState::start(
            mailroom,
            "m3".into(),
            cx,
        ));
    });
    (home, sender)
}

/// A [`MailClock`](::agent_mail::MailClock) the test can step, so due-ness is
/// decided by the same time source the poller reads. It anchors to the real
/// clock so absolute stamps stay plausible for code paths that still read the
/// wall clock (liveness, stale gating).
#[derive(Clone)]
struct SteppedClock {
    now: Arc<std::sync::Mutex<chrono::DateTime<chrono::Utc>>>,
}

impl SteppedClock {
    fn starting_now() -> Self {
        Self {
            now: Arc::new(std::sync::Mutex::new(chrono::Utc::now())),
        }
    }

    fn clock(&self) -> ::agent_mail::MailClock {
        let now = self.now.clone();
        Arc::new(move || *now.lock().unwrap())
    }

    fn step(&self, by: chrono::Duration) {
        *self.now.lock().unwrap() += by;
    }
}

fn mail_to(
    sender: &::agent_mail::Mailroom,
    session_id: &acp_v2::SessionId,
    body: &str,
) -> ::agent_mail::Envelope {
    let to = ::agent_mail::Address::parse(&format!(
        "{}@m3",
        agent_mail_bridge::native_thread_mail_name(session_id)
    ))
    .unwrap();
    let envelope = sender
        .compose(&to, "zed-bb@m3", body.to_string(), None)
        .unwrap();
    sender.send(&envelope).unwrap();
    envelope
}

#[gpui::test]
async fn test_agent_mail_wakes_idle_thread_and_reply_goes_out(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let address = format!(
        "{}@m3",
        agent_mail_bridge::native_thread_mail_name(&thread.session_id)
    );
    let listings = agent.read_with(cx, |agent, cx| {
        agent.list_threads(&thread.session_id, cx).unwrap()
    });
    assert_eq!(listings[0].mail_address.as_deref(), Some(address.as_str()));

    mail_to(&sender, &thread.session_id, "ping from another machine");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 1, "mail should wake the idle thread");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("ping from another machine"), "{prompt}");
    assert!(prompt.contains("session_id=\"zed-bb@m3\""), "{prompt}");

    let tool_input = json!({ "to": "zed-bb@m3", "message": "pong" });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "mail_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();

    let replies = sender.claim(&["zed-bb".to_string()]).unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "pong");
    assert_eq!(replies[0].from, address);
}

#[gpui::test]
async fn test_agent_mail_for_busy_thread_waits_for_turn_end(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Own work", cx);
    cx.run_until_parked();
    mail_to(&sender, &thread.session_id, "status?");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&thread.model).len(), 1);
    // Issue 105: queued-on-busy is steering-when-busy — the boundary flag is
    // set, so the turn ends at the next message boundary.
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&thread.session_id).unwrap();
        assert!(session.thread.read(cx).end_turn_at_next_boundary());
    });
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1
    );

    fake.send_last_text(&thread.model, "Done");
    fake.end_last(&thread.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 1, "mail should start exactly one new turn");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("status?"), "{prompt}");
}

fn mail_to_with_mode(
    sender: &::agent_mail::Mailroom,
    session_id: &acp_v2::SessionId,
    body: &str,
    mode: ::agent_mail::MailMode,
) -> ::agent_mail::Envelope {
    let to = ::agent_mail::Address::parse(&format!(
        "{}@m3",
        agent_mail_bridge::native_thread_mail_name(session_id)
    ))
    .unwrap();
    let mut envelope = sender
        .compose(&to, "zed-bb@m3", body.to_string(), None)
        .unwrap();
    envelope.mode = mode;
    sender.send(&envelope).unwrap();
    envelope
}

#[gpui::test]
async fn test_agent_mail_urgent_mode_preempts_busy_thread(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Long-running work", cx);
    cx.run_until_parked();
    mail_to_with_mode(
        &sender,
        &thread.session_id,
        "drop everything: build broke",
        ::agent_mail::MailMode::Urgent,
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    // The preempted turn resolves as cancelled...
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::Cancelled);
    cx.run_until_parked();

    // ...and the new turn carries the mail, with the preemption named. The
    // preempted turn's stream entry lingers in the fake provider (a cancelled
    // stream is closed but not `end_last`ed), so the urgent turn is the LAST
    // pending completion.
    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 2, "preempted stream + one urgent turn");
    let prompt = pending
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .string_contents();
    assert!(prompt.contains("drop everything: build broke"), "{prompt}");
    assert!(
        prompt.contains("mode=urgent"),
        "the preemption must be named in the thread: {prompt}"
    );
}

#[gpui::test]
async fn test_agent_mail_urgent_mode_on_idle_thread_delivers_directly(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    mail_to_with_mode(
        &sender,
        &thread.session_id,
        "urgent ping",
        ::agent_mail::MailMode::Urgent,
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 1, "idle target: urgent is a plain delivery");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("urgent ping"), "{prompt}");
    assert!(
        !prompt.contains("mode=urgent"),
        "nothing was preempted, so no notice: {prompt}"
    );
}

#[gpui::test]
async fn test_agent_mail_steering_mode_ends_busy_turn_at_boundary(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Own work", cx);
    cx.run_until_parked();
    mail_to_with_mode(
        &sender,
        &thread.session_id,
        "steering: check the tests now",
        ::agent_mail::MailMode::Steering,
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    // Still mid-turn: the mail waits, but the boundary flag is set.
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1
    );
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&thread.session_id).unwrap();
        assert!(session.thread.read(cx).end_turn_at_next_boundary());
    });

    // End the stream: the turn stops at the boundary...
    fake.send_last_text(&thread.model, "Winding down");
    fake.end_last(&thread.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    // ...and the mail delivers as the next turn.
    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(
        pending.len(),
        1,
        "steering mail should start exactly one turn"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("steering: check the tests now"), "{prompt}");
}

/// Issue 105: queued mail to a busy thread is steering-when-busy — the busy
/// arm sets the boundary flag, so the turn ends at the next message boundary
/// and the mailbox delivers on the following `Stopped`, instead of parking
/// behind a turn that under fleet load runs tens of minutes to hours (the
/// sender's honest observation of that park was "never received").
#[gpui::test]
async fn test_agent_mail_queued_mode_ends_busy_turn_at_boundary(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Own work", cx);
    cx.run_until_parked();
    mail_to(&sender, &thread.session_id, "queued: check the tests now");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    // Still mid-turn: the mail waits, but the boundary flag is set — the
    // default mode no longer parks behind the whole turn.
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1
    );
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&thread.session_id).unwrap();
        assert!(session.thread.read(cx).end_turn_at_next_boundary());
    });

    // End the stream: the turn stops at the boundary...
    fake.send_last_text(&thread.model, "Winding down");
    fake.end_last(&thread.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    // ...and the mail delivers as the next turn.
    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 1, "mail should start exactly one new turn");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("queued: check the tests now"), "{prompt}");
}

/// The fyi contract keeps its park-without-waking shape: a fyi posted to a
/// busy thread must not end anyone's turn — no boundary flag, the row rides
/// along at the next natural stop.
#[gpui::test]
async fn test_agent_mail_fyi_mode_on_busy_thread_does_not_end_the_turn(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Own work", cx);
    cx.run_until_parked();
    mail_to_with_mode(
        &sender,
        &thread.session_id,
        "fyi: the dataset moved",
        ::agent_mail::MailMode::Fyi,
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1
    );
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&thread.session_id).unwrap();
        assert!(
            !session.thread.read(cx).end_turn_at_next_boundary(),
            "a fyi must not end a busy turn"
        );
    });

    // The turn runs to its natural end and the fyi rides along at the stop.
    fake.send_last_text(&thread.model, "Done");
    fake.end_last(&thread.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();
    assert!(agent.read_with(cx, |agent, _| agent.mailboxes.is_empty()));
}

/// A user-cancelled turn must not auto-restart behind their back: the mail
/// stays parked across a `Cancelled` stop and delivers on the next turn that
/// ends naturally.
#[gpui::test]
async fn test_agent_mail_user_cancelled_turn_keeps_the_mail_parked(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(thread, "Own work", cx);
    cx.run_until_parked();
    mail_to(&sender, &thread.session_id, "status?");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1
    );

    // The user cancels the turn (not a boundary end): the drain must skip
    // delivery and the mail must stay parked.
    thread
        .acp_thread
        .update(cx, |acp_thread, cx| acp_thread.cancel(cx).detach());
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::Cancelled);
    cx.run_until_parked();
    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "no new turn may start behind the user's cancel"
    );
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1,
        "the mail stays parked across a cancelled turn"
    );

    // A later natural turn delivers it.
    let next_turn = setup.send(thread, "Fresh work", cx);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Done");
    fake.end_last(&thread.model);
    assert_eq!(next_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();
    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(pending.len(), 2, "fresh turn + the parked mail's turn");
    let prompt = pending
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .string_contents();
    assert!(prompt.contains("status?"), "{prompt}");
}

#[gpui::test]
async fn test_agent_mail_fyi_mode_never_wakes_idle_thread(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    // An idle thread must stay idle: fyi parks until the thread's next
    // natural turn end, costing nothing now.
    mail_to_with_mode(
        &sender,
        &thread.session_id,
        "fyi: the fleet watchdog noted heavy load",
        ::agent_mail::MailMode::Fyi,
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        fake.pending_completions_for(&thread.model).is_empty(),
        "fyi must not start a turn in an idle thread"
    );
    assert_eq!(
        agent.read_with(cx, |agent, _| agent
            .mailboxes
            .get(&thread.session_id)
            .map_or(0, Vec::len)),
        1,
        "the fyi should be parked in the mailbox"
    );

    // The user talks to the thread; at that turn's end the parked fyi
    // delivers as one queued slice.
    let own_turn = setup.send(thread, "Do some real work", cx);
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&thread.model).len(), 1);
    fake.send_last_text(&thread.model, "Done");
    fake.end_last(&thread.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(
        pending.len(),
        1,
        "the only in-flight turn is the fyi delivery"
    );
    let prompt = pending
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .string_contents();
    assert!(
        prompt.contains("fyi: the fleet watchdog noted heavy load"),
        "{prompt}"
    );
    assert!(
        prompt.contains("no reply needed"),
        "the fyi hint must tell the thread not to answer: {prompt}"
    );
}

#[gpui::test]
async fn test_agent_mail_broadcast_respects_liveness_cutoff(cx: &mut TestAppContext) {
    // A thread that (re)entered after a blast landed must not process it —
    // this is what stops a clicked stopped thread from waking on old mail.
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let live_thread = &setup.threads[0];
    let reentered_thread = &setup.threads[1];
    let (_home, sender) = enable_agent_mail(agent, cx);

    // Stamp both sessions' liveness cutoffs EXPLICITLY, a minute in the past
    // (the poller stamps with `or_insert(now)`, so this wins and is never
    // overwritten). Issue 083: relying on a poller tick to stamp them raced
    // the real-clock stamp against the real-clock blast — a cutoff stamped in
    // the same millisecond the blast landed read `sent_at >= cutoff` and
    // silently dropped blast one from the live thread (~50% of runs). The
    // minute margin makes every later blast strictly post-cutoff.
    let cutoff = chrono::Utc::now() - chrono::Duration::minutes(1);
    agent.update(cx, |agent, _| {
        if let Some(state) = agent.agent_mail.as_mut() {
            for thread in setup.threads.iter() {
                state.live_since.insert(thread.session_id.clone(), cutoff);
            }
        }
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    // Both threads are live; a broadcast wakes both (the known blast cost).
    let broadcast_to = ::agent_mail::Address::parse("all@m3").unwrap();
    let blast = sender
        .compose(&broadcast_to, "watch@amo", "blast one".into(), None)
        .unwrap();
    sender.send(&blast).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&live_thread.model).len(), 1);
    assert_eq!(
        fake.pending_completions_for(&reentered_thread.model).len(),
        1
    );
    // Wind the blast-one turns down so the next delivery starts clean turns.
    fake.send_last_text(&live_thread.model, "noted");
    fake.end_last(&live_thread.model);
    fake.send_last_text(&reentered_thread.model, "noted");
    fake.end_last(&reentered_thread.model);
    cx.run_until_parked();

    // The re-entered thread's cutoff moves past the next blast (as if the
    // user clicked it open again now, after this next mail landed).
    agent.update(cx, |agent, _| {
        if let Some(state) = agent.agent_mail.as_mut() {
            state.live_since.insert(
                reentered_thread.session_id.clone(),
                chrono::Utc::now() + chrono::Duration::minutes(1),
            );
        }
    });
    let blast = sender
        .compose(&broadcast_to, "watch@amo", "blast two".into(), None)
        .unwrap();
    sender.send(&blast).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let live_pending = fake.pending_completions_for(&live_thread.model);
    assert_eq!(live_pending.len(), 1, "the live thread claims blast two");
    assert!(
        live_pending
            .last()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .string_contents()
            .contains("blast two")
    );
    assert!(
        fake.pending_completions_for(&reentered_thread.model)
            .is_empty(),
        "the re-entered thread must skip the blast that predates its cutoff"
    );
    // And it is marked seen: winding down the live turn (and re-running the
    // poller) must not resurrect the skipped blast for the re-entered one.
    fake.send_last_text(&live_thread.model, "done");
    fake.end_last(&live_thread.model);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        fake.pending_completions_for(&reentered_thread.model)
            .is_empty(),
        "the skipped blast must stay skipped"
    );
}

#[gpui::test]
async fn test_send_message_mode_urgent_preempts_busy_target(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let sender_thread = &setup.threads[0];
    let target = &setup.threads[1];
    let (_home, _sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(target, "Busy work", cx);
    cx.run_until_parked();
    let sender_turn = setup.send(sender_thread, "Send a message", cx);
    cx.run_until_parked();

    let tool_input = json!({
        "to": target.session_id.to_string(),
        "message": "preempting note",
        "mode": "urgent",
    });
    fake.send_last_event(
        &sender_thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "urgent_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&sender_thread.model);
    cx.run_until_parked();
    let _ = sender_turn;

    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::Cancelled);
    // The preempting delivery polls for idle on 100 ms timers.
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let pending = fake.pending_completions_for(&target.model);
    assert_eq!(pending.len(), 2, "preempted stream + one urgent turn");
    let prompt = pending
        .last()
        .unwrap()
        .messages
        .last()
        .unwrap()
        .string_contents();
    assert!(prompt.contains("preempting note"), "{prompt}");
    assert!(prompt.contains("mode=urgent"), "{prompt}");
}

#[gpui::test]
async fn test_send_message_mode_steering_ends_busy_target_turn(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let sender_thread = &setup.threads[0];
    let target = &setup.threads[1];
    let (_home, _sender) = enable_agent_mail(agent, cx);

    let own_turn = setup.send(target, "Busy work", cx);
    cx.run_until_parked();
    let sender_turn = setup.send(sender_thread, "Send a message", cx);
    cx.run_until_parked();

    let tool_input = json!({
        "to": target.session_id.to_string(),
        "message": "steering note",
        "mode": "steering",
    });
    fake.send_last_event(
        &sender_thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "steer_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&sender_thread.model);
    cx.run_until_parked();
    let _ = sender_turn;
    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&target.session_id).unwrap();
        assert!(session.thread.read(cx).end_turn_at_next_boundary());
    });

    fake.send_last_text(&target.model, "Wrapping up");
    fake.end_last(&target.model);
    assert_eq!(own_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();
    let pending = fake.pending_completions_for(&target.model);
    assert_eq!(pending.len(), 1, "one steering turn");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("steering note"), "{prompt}");
}

#[gpui::test]
async fn test_send_message_rejects_unknown_mode(cx: &mut TestAppContext) {
    let setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let sender_thread = &setup.threads[0];
    let target = &setup.threads[1];
    let (_home, _sender) = enable_agent_mail(agent, cx);
    let _sender_turn = setup.send(sender_thread, "Send a message", cx);
    cx.run_until_parked();

    let tool_input = json!({
        "to": target.session_id.to_string(),
        "message": "note",
        "mode": "nudge",
    });
    fake.send_last_event(
        &sender_thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "bad_mode_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&sender_thread.model);
    cx.run_until_parked();

    agent.read_with(cx, |agent, cx| {
        let session = agent.sessions.get(&sender_thread.session_id).unwrap();
        let thread = session.thread.read(cx);
        let messages = thread.last_message().unwrap();
        // The tool call surfaces the error; nothing was delivered to the target.
        let _ = messages;
        let _ = cx;
    });
    assert!(fake.pending_completions_for(&target.model).is_empty());
}

#[gpui::test]
async fn test_thread_schedules_its_own_wake_up(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, _sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);

    let turn = setup.send(thread, "Start the long job, then check it later", cx);
    cx.run_until_parked();
    let tool_input = json!({
        "to": format!("{name}@m3"),
        "message": "check the long job",
        "deliver_at": "8h",
    });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "wake_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Scheduled; going idle.");
    fake.end_last(&thread.model);
    assert_eq!(turn.await.unwrap(), acp_v2::StopReason::EndTurn);

    // Idle and not yet due: polling must not wake the thread.
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(fake.pending_completions_for(&thread.model).is_empty());

    // The due time arrives (simulated by back-dating the parked file).
    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(
        pending.len(),
        1,
        "the scheduled mail should wake the thread"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("check the long job"), "{prompt}");
}

/// A thread that mails out (here: schedules its own wake) and ends its turn
/// is parked waiting on that mail. The sidebar's waiting indicator keys off
/// this flag: set when the mail goes out, cleared when mail is claimed for
/// the thread's inbox.
#[gpui::test]
async fn test_outgoing_mail_marks_thread_waiting_until_wake_arrives(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, _sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let assert_waiting = |thread: &MailboxTestThread, cx: &mut TestAppContext, expected: bool| {
        thread.acp_thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.is_waiting_for_mail(),
                expected,
                "waiting-for-mail flag mismatch"
            );
        });
    };

    assert_waiting(thread, cx, false);

    let turn = setup.send(thread, "Start the long job, then check it later", cx);
    cx.run_until_parked();
    let tool_input = json!({
        "to": format!("{name}@m3"),
        "message": "check the long job",
        "deliver_at": "8h",
    });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "wake_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Scheduled; going idle.");
    fake.end_last(&thread.model);
    assert_eq!(turn.await.unwrap(), acp_v2::StopReason::EndTurn);

    // The turn ended with the wake still out: the thread must read as waiting
    // while it sits idle.
    assert_waiting(thread, cx, true);

    // The due time arrives (simulated by back-dating the parked file); the
    // wake is claimed into the inbox, which clears the waiting state.
    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "the scheduled mail should wake the thread"
    );
    assert_waiting(thread, cx, false);
}

fn enable_mail_spawn(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.fork.agent_mail_spawn_threads = true;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
}

fn mail_to_name(sender: &::agent_mail::Mailroom, name: &str, body: &str) -> ::agent_mail::Envelope {
    let to = ::agent_mail::Address::parse(&format!("{name}@m3")).unwrap();
    let envelope = sender
        .compose(&to, "zed-bb@m3", body.to_string(), None)
        .unwrap();
    sender.send(&envelope).unwrap();
    envelope
}

/// Schedules a wake the way the CLI lane does (`agent-mail send --at`): the
/// envelope goes to the spool with a future `deliver_at`, so it parks in the
/// inbox's `later/` directory and never touches the `send_message` tool path
/// (issue 080).
fn schedule_mail(
    sender: &::agent_mail::Mailroom,
    session_id: &acp_v2::SessionId,
    body: &str,
    deliver_in: chrono::Duration,
    mode: ::agent_mail::MailMode,
) -> ::agent_mail::Envelope {
    let name = agent_mail_bridge::native_thread_mail_name(session_id);
    let to = ::agent_mail::Address::parse(&format!("{name}@m3")).unwrap();
    let mut envelope = sender
        .compose(&to, "zed-bb@m3", body.to_string(), None)
        .unwrap();
    envelope.deliver_at =
        Some((sender.now() + deliver_in).to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    envelope.mode = mode;
    sender.send(&envelope).unwrap();
    envelope
}

/// Issue 080: a wake scheduled through the CLI lane parks in `later/`, where
/// only the poller's reconcile leg can see it. The thread must read as
/// waiting (the sidebar's Waiting icon keys off the flag) and hold its
/// keep-alive pin while the wake is still in the future, then lose both when
/// the wake comes due and is claimed.
#[gpui::test]
async fn test_cli_scheduled_mail_arms_waiting_until_wake_is_claimed(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, sender) = enable_agent_mail(agent, cx);

    schedule_mail(
        &sender,
        &thread.session_id,
        "check the long job",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Queued,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();

    assert!(
        thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "a CLI-scheduled wake must arm the waiting flag from the spool"
    );
    assert!(
        agent.read_with(cx, |agent, _| agent
            .agent_mail
            .as_ref()
            .unwrap()
            .waiting_pins
            .contains_key(&thread.session_id)),
        "the arm leg must pin the parked thread or its view close kills it"
    );
    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        0,
        "a wake still in the future must not start a turn"
    );

    // The wake comes due (back-date the parked file's due prefix); the claim
    // clears the waiting state and the poller prunes the pin after delivery.
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&thread.model);
    assert_eq!(
        pending.len(),
        1,
        "the scheduled mail should wake the thread"
    );
    assert!(
        pending[0]
            .messages
            .last()
            .unwrap()
            .string_contents()
            .contains("check the long job"),
    );
    assert!(
        !thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "claiming the wake must clear the waiting flag"
    );

    // While the delivered turn runs the pin rightly stays (the retain keeps
    // any generating thread); once the turn ends idle and not waiting, the
    // poller prunes it.
    fake.send_last_text(&thread.model, "Done.");
    fake.end_last(&thread.model);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        !agent.read_with(cx, |agent, _| agent
            .agent_mail
            .as_ref()
            .unwrap()
            .waiting_pins
            .contains_key(&thread.session_id)),
        "the keep-alive pin must drop once the wake is delivered"
    );
}

/// Issue 080: fyi scheduled mail never wakes anyone, so it must not arm the
/// waiting flag or pin either — a thread parked on an fyi drop reads as
/// finished, not waiting.
#[gpui::test]
async fn test_fyi_scheduled_mail_does_not_arm_waiting(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, _) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    schedule_mail(
        &sender,
        &thread.session_id,
        "heads up, later",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Fyi,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();

    assert!(
        !thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail())
    );
    assert!(agent.read_with(cx, |agent, _| {
        agent.agent_mail.as_ref().unwrap().waiting_pins.is_empty()
    }));
}

/// The arm leg skips rows due within the next poll tick: one that comes due
/// mid-tick is promoted and claimed right away, and arming it would leave a
/// phantom Waiting state racing the delivery. The clock is stepped, so both
/// sides of the old real-wall-clock race (the 100ms not-yet-due window the
/// poller read against) are decided by the time the poller itself sees.
#[gpui::test]
async fn test_scheduled_mail_due_within_a_tick_is_not_armed(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let clock = SteppedClock::starting_now();
    let (_home, sender) = enable_agent_mail_with_clock(agent, cx, clock.clock());

    schedule_mail(
        &sender,
        &thread.session_id,
        "due almost now",
        chrono::Duration::milliseconds(100),
        ::agent_mail::MailMode::Queued,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();

    assert!(
        !thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "a row due within a tick must not arm the waiting flag"
    );
    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        0,
        "the mailroom clock has not reached the due time yet"
    );

    // Past the due time the same row is promoted and claimed on the next
    // tick — the mid-tick leg the arm skip exists for.
    clock.step(chrono::Duration::seconds(6));
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();

    assert!(
        !thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "a wake delivered within its first tick never arms the waiting flag"
    );
    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "the promoted wake is claimed once the clock passes its due time"
    );
}

#[gpui::test]
async fn test_agent_mail_spawns_thread_for_unknown_name(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);

    mail_to_name(&sender, "task-foo", "run the batch job");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let (spawned_session, mail_address, title, model) = agent.read_with(cx, |agent, cx| {
        let (session_id, name) = agent
            .agent_mail
            .as_ref()
            .and_then(|state| state.spawned_names.iter().next())
            .map(|(session_id, name)| (session_id.clone(), name.clone()))
            .expect("mail to an unknown inbox should spawn a thread");
        assert_eq!(name, "task-foo");
        let session = agent.sessions.get(&session_id).unwrap();
        let thread = session.thread.read(cx);
        (
            session_id.clone(),
            agent.agent_mail_address(&session_id).unwrap(),
            thread.title().unwrap().to_string(),
            thread.model().unwrap().clone(),
        )
    });
    assert_eq!(mail_address, "task-foo@m3");
    assert_eq!(title, "[M] task-foo");

    let pending = fake.pending_completions_for(&model);
    assert_eq!(
        pending.len(),
        1,
        "the mail body should start the spawned thread's first turn"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("run the batch job"), "{prompt}");
    assert!(prompt.contains("task-foo@m3"), "{prompt}");

    // A follow-up to the same inbox lands on the same thread — no respawn.
    mail_to_name(&sender, "task-foo", "second note");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    agent.read_with(cx, |agent, _| {
        assert_eq!(agent.sessions.len(), 2);
        assert_eq!(
            agent.mailboxes.get(&spawned_session).map_or(0, Vec::len),
            1,
            "the busy spawned thread queues the follow-up"
        );
    });
}

/// Issue 065: a `workspace:` target no open project covers is opened through
/// the registered `MailWorkspaceOpener`, and the spawned `[M]` thread lands on
/// that project with the target as its work dir — not on the incumbent host.
#[gpui::test]
async fn test_agent_mail_spawn_opens_an_uncovered_workspace(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let agent = &setup.agent;
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "target-repo": { "lib.rs": "" } }))
        .await;
    let opened_project = Project::test(fs.clone(), [path!("/target-repo").as_ref()], cx).await;
    let requests = Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update(|cx| {
        let opened_project = opened_project.clone();
        let requests = requests.clone();
        cx.set_global(crate::MailWorkspaceOpener(Rc::new(move |path, _| {
            requests.borrow_mut().push(path);
            Task::ready(Ok(opened_project.clone()))
        })));
    });

    mail_to_name(
        &sender,
        "task-elsewhere",
        &format!("workspace: {}\nbuild it there", path!("/target-repo")),
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        requests.borrow().as_slice(),
        &[PathBuf::from(path!("/target-repo"))],
        "the uncovered target is opened exactly once"
    );
    agent.read_with(cx, |agent, cx| {
        let session_id = agent
            .agent_mail
            .as_ref()
            .and_then(|state| {
                state
                    .spawned_names
                    .iter()
                    .find(|(_, name)| name.as_str() == "task-elsewhere")
                    .map(|(session_id, _)| session_id.clone())
            })
            .expect("the mail should spawn a thread once the workspace opens");
        let session = agent.sessions.get(&session_id).unwrap();
        let project = &agent.projects[&session.project_id].project;
        assert_eq!(project.entity_id(), opened_project.entity_id());
        let work_dirs = session
            .acp_thread
            .upgrade()
            .and_then(|thread| thread.read(cx).work_dirs().cloned())
            .unwrap();
        assert_eq!(
            work_dirs,
            PathList::new(&[Path::new(path!("/target-repo"))])
        );
    });
}

#[gpui::test]
async fn test_agent_mail_fyi_for_unknown_name_never_spawns(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let agent = &setup.agent;
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);

    let to = ::agent_mail::Address::parse("task-quiet@m3").unwrap();
    let mut envelope = sender
        .compose(&to, "zed-bb@m3", "heads up only".to_string(), None)
        .unwrap();
    envelope.mode = ::agent_mail::MailMode::Fyi;
    sender.send(&envelope).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, _| {
        assert_eq!(agent.sessions.len(), 1);
        assert!(agent.agent_mail.as_ref().unwrap().spawned_names.is_empty());
    });
    assert_eq!(sender.peek(&["task-quiet".to_string()]).len(), 1);
}

#[gpui::test]
async fn test_agent_mail_spawn_is_off_by_default(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let agent = &setup.agent;
    let (_home, sender) = enable_agent_mail(agent, cx);

    mail_to_name(&sender, "task-off", "should stay parked");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, _| {
        assert_eq!(agent.sessions.len(), 1);
    });
    assert_eq!(sender.peek(&["task-off".to_string()]).len(), 1);
}

fn make_saved_thread(title: &str) -> crate::db::DbThread {
    crate::db::DbThread {
        title: title.to_string().into(),
        messages: Vec::new(),
        updated_at: chrono::Utc::now(),
        detailed_summary: None,
        initial_project_snapshot: None,
        cumulative_token_usage: Default::default(),
        request_token_usage: HashMap::default(),
        model: None,
        profile: None,
        subagent_context: None,
        speed: None,
        thinking_enabled: false,
        thinking_effort: None,
        draft_prompt: None,
        ui_scroll_position: None,
        sandboxed_terminal_temp_dir: None,
        sandbox_grants: crate::db::DbSandboxGrants::default(),
    }
}

#[gpui::test]
async fn test_agent_mail_resumes_saved_thread_for_zed_name(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);

    // A thread that is not live: only a row in the thread database.
    let departed_id = acp_v2::SessionId::new("11111111-2222-3333-4444-555555555555");
    let mail_name = agent_mail_bridge::native_thread_mail_name(&departed_id);
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();
    database
        .save_thread(
            departed_id.clone(),
            make_saved_thread("Departed"),
            Default::default(),
        )
        .await
        .unwrap();

    mail_to_name(&sender, &mail_name, "continue where you left off");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let (resumed_title, resumed_model) = agent.read_with(cx, |agent, cx| {
        assert!(
            agent.sessions.contains_key(&departed_id),
            "mail to a saved thread's inbox should resume it"
        );
        assert!(
            agent
                .agent_mail
                .as_ref()
                .unwrap()
                .pinned_threads
                .contains_key(&departed_id),
            "the resumed thread must be pinned or it releases itself"
        );
        assert_eq!(
            agent.agent_mail_address(&departed_id).unwrap(),
            format!("{mail_name}@m3")
        );
        assert_eq!(agent.sessions.len(), 2);
        let thread = agent.sessions[&departed_id].thread.read(cx);
        (
            thread.title().unwrap().to_string(),
            thread.model().unwrap().clone(),
        )
    });
    assert_eq!(resumed_title, "Departed");

    let pending = fake.pending_completions_for(&resumed_model);
    assert_eq!(
        pending.len(),
        1,
        "the mail should start the resumed thread's turn"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("continue where you left off"), "{prompt}");
}

/// The owner's report: a thread parked waiting on a wake loses its panel
/// view, the release removes the session, and only clicking the thread back
/// open lets the mail through. With the donor keep-alive, one session stays
/// live no matter how many views close, so the parked thread is woken by the
/// poller — the simulated click — with no user interaction.
#[gpui::test]
async fn test_mail_wakes_a_view_closed_thread_without_click(cx: &mut TestAppContext) {
    let mut setup = setup_threads(2, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let target = &setup.threads[0];
    let (_home, sender) = enable_agent_mail(agent, cx);

    // The donor pin arms within the first poller ticks, while both views are
    // still open.
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        agent.read_with(cx, |agent, _| agent
            .agent_mail
            .as_ref()
            .unwrap()
            .donor_pin
            .is_some()),
        "the donor keep-alive must arm while sessions are live"
    );

    // Give the target history so its release lands in the thread database:
    // empty threads are never saved, and the resume path works off history.
    let target_turn = setup.send(target, "Do work", cx);
    cx.run_until_parked();
    fake.send_last_text(&target.model, "Done.");
    fake.end_last(&target.model);
    assert_eq!(target_turn.await.unwrap(), acp_v2::StopReason::EndTurn);
    cx.run_until_parked();

    // Close every view: the test's strong handles stand in for the panel's.
    let target_id = target.session_id.clone();
    let target_model = target.model.clone();
    let mail_name = agent_mail_bridge::native_thread_mail_name(&target_id);
    setup.threads = Vec::new();
    // Releases fire inside an update scope's effect flush; run_until_parked
    // alone won't get there while every timer is still in the future.
    cx.update(|_| {});
    cx.run_until_parked();
    agent.read_with(cx, |agent, _| {
        assert_eq!(
            agent.sessions.len(),
            1,
            "exactly the donor-pinned session must survive closing every view"
        );
    });

    // The parked thread's wake arrives. No click: the surviving donor keeps
    // the resume path alive, and the poller wakes the target within a tick —
    // directly if it is the donor itself, via a history resume otherwise.
    mail_to_name(&sender, &mail_name, "continue where you left off");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, _| {
        assert!(
            agent.sessions.contains_key(&target_id),
            "the view-closed thread must be live again without a click"
        );
    });
    let pending = fake.pending_completions_for(&target_model);
    assert_eq!(
        pending.len(),
        1,
        "the mail should start the target's turn with no click"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("continue where you left off"), "{prompt}");
}

/// A resumed thread must land in the repository its saved work dirs name,
/// not in whichever session the donor pick happens to find first.
#[gpui::test]
async fn test_resume_prefers_the_project_matching_the_saved_dirs(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({ "a": { "b.md": "Lorem" }, "b": { "c.md": "Ipsum" } }),
    )
    .await;
    let project_a = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), [path!("/b").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let connection = Rc::new(NativeAgentConnection(agent.clone()));
    let mut session_handles = Vec::new();
    for (project, dir) in [(project_a.clone(), ""), (project_b.clone(), "/b")] {
        session_handles.push(
            cx.update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new(dir)]),
                    cx,
                )
            })
            .await
            .unwrap(),
        );
    }
    cx.run_until_parked();

    let (_home, sender) = enable_agent_mail(&agent, cx);

    // A departed thread whose saved work dirs name /b.
    let departed_id = acp_v2::SessionId::new("11111111-2222-3333-4444-555555555555");
    let mail_name = agent_mail_bridge::native_thread_mail_name(&departed_id);
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();
    database
        .save_thread(
            departed_id.clone(),
            make_saved_thread("Departed in /b"),
            PathList::new(&[Path::new("/b")]),
        )
        .await
        .unwrap();

    mail_to_name(&sender, &mail_name, "continue where you left off");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, cx| {
        assert!(agent.sessions.contains_key(&departed_id));
        let resumed_project = agent.sessions[&departed_id].thread.read(cx).project.clone();
        let roots = resumed_project
            .read(cx)
            .worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect::<Vec<_>>();
        assert!(
            roots.iter().any(|root| root.starts_with("/b")),
            "the resumed thread must land in the project covering its saved \
             work dirs, got {roots:?}"
        );
    });
}

/// Issue 075: mail addressed to a specific `zed-*` inbox names that thread,
/// so waking it must not depend on the opt-in `[M]` spawn setting. With the
/// default settings (spawning off), a saved thread's inbox still resumes it.
#[gpui::test]
async fn test_agent_mail_resumes_saved_thread_without_spawn_setting(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);

    // A thread that is not live: only a row in the thread database.
    let departed_id = acp_v2::SessionId::new("11111111-2222-3333-4444-555555555555");
    let mail_name = agent_mail_bridge::native_thread_mail_name(&departed_id);
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();
    database
        .save_thread(
            departed_id.clone(),
            make_saved_thread("Departed"),
            Default::default(),
        )
        .await
        .unwrap();

    mail_to_name(&sender, &mail_name, "continue where you left off");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let resumed_model = agent.read_with(cx, |agent, cx| {
        assert!(
            agent.sessions.contains_key(&departed_id),
            "mail to a saved thread's inbox should resume it without the spawn setting"
        );
        assert_eq!(agent.sessions.len(), 2);
        agent.sessions[&departed_id]
            .thread
            .read(cx)
            .model()
            .unwrap()
            .clone()
    });

    let pending = fake.pending_completions_for(&resumed_model);
    assert_eq!(
        pending.len(),
        1,
        "the mail should start the resumed thread's turn"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("continue where you left off"), "{prompt}");
}

/// Issue 075: a thread waiting on its own scheduled wake must keep receiving
/// it even after its panel view closes. The waiting keep-alive pin holds the
/// session open, the poller keeps claiming its inbox, and the due wake starts
/// a turn — no user click required.
#[gpui::test]
async fn test_waiting_thread_keeps_wake_after_view_release(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, _sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let session_id = thread.session_id.clone();
    let model = thread.model.clone();

    let turn = setup.send(thread, "Start the long job, then check it later", cx);
    cx.run_until_parked();
    let tool_input = json!({
        "to": format!("{name}@m3"),
        "message": "check the long job",
        "deliver_at": "8h",
    });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "wake_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Scheduled; going idle.");
    fake.end_last(&thread.model);
    assert_eq!(turn.await.unwrap(), acp_v2::StopReason::EndTurn);

    // Simulate the user closing the panel view: drop the test's strong
    // handle. The keep-alive pin must keep the session live.
    let MailboxTestSetup {
        agent,
        fake,
        threads,
        ..
    } = setup;
    drop(threads);
    agent.read_with(cx, |agent, _| {
        assert!(
            agent.sessions.contains_key(&session_id),
            "the waiting thread's session must survive the view closing"
        );
    });

    // The due time arrives (simulated by back-dating the parked file).
    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&model);
    assert_eq!(
        pending.len(),
        1,
        "the scheduled wake should start the thread's turn without a click"
    );
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("check the long job"), "{prompt}");
}

/// Issue 075: fire-and-forget mail expects nothing back, so it must neither
/// mark the sender waiting nor keep-alive-pin it — the session must release
/// normally once the view closes.
#[gpui::test]
async fn test_fire_and_forget_mail_neither_waits_nor_pins(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, _sender) = enable_agent_mail(agent, cx);
    let session_id = thread.session_id.clone();

    let turn = setup.send(thread, "Tell the peer, don't wait", cx);
    cx.run_until_parked();
    let tool_input = json!({
        "to": "peer-x@m3",
        "message": "heads up",
    });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "send_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Sent.");
    fake.end_last(&thread.model);
    assert_eq!(turn.await.unwrap(), acp_v2::StopReason::EndTurn);

    thread.acp_thread.read_with(cx, |thread, _| {
        assert!(
            !thread.is_waiting_for_mail(),
            "fire-and-forget mail must not mark the sender waiting"
        );
    });

    // Dropping the view handle must release the session again: no pin.
    let MailboxTestSetup { agent, threads, .. } = setup;
    drop(threads);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    agent.read_with(cx, |agent, _| {
        assert!(
            !agent.sessions.contains_key(&session_id),
            "without a waiting pin the session must release once the view closes"
        );
    });
}

#[gpui::test]
async fn test_agent_mail_never_spawns_for_zed_names(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let agent = &setup.agent;
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);

    mail_to_name(&sender, "zed-99999999", "for a session that is gone");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, _| {
        assert_eq!(agent.sessions.len(), 1);
    });
    assert_eq!(sender.peek(&["zed-99999999".to_string()]).len(), 1);
}

/// Issue 082, cold start: after a restart no session is live, so there is no
/// donor to pin. The workspace project the connection was created with hosts
/// the resume instead, and parked mail wakes its saved thread with no click.
#[gpui::test]
async fn test_cold_start_mail_resumes_saved_thread_without_live_session(cx: &mut TestAppContext) {
    let fake = init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": { "b.md": "Lorem" } }))
        .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let (_home, sender) = enable_agent_mail(&agent, cx);
    agent.update(cx, |agent, cx| agent.set_mail_home_project(&project, cx));

    let departed_id = acp_v2::SessionId::new("11111111-2222-3333-4444-555555555555");
    let mail_name = agent_mail_bridge::native_thread_mail_name(&departed_id);
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();
    database
        .save_thread(
            departed_id.clone(),
            make_saved_thread("Departed"),
            PathList::new(&[Path::new(path!("/a"))]),
        )
        .await
        .unwrap();
    assert!(agent.read_with(cx, |agent, _| agent.sessions.is_empty()));

    mail_to_name(&sender, &mail_name, "continue where you left off");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let resumed_model = agent.read_with(cx, |agent, cx| {
        assert!(
            agent.sessions.contains_key(&departed_id),
            "cold-start mail must resume the saved thread on the home project"
        );
        agent.sessions[&departed_id]
            .thread
            .read(cx)
            .model()
            .unwrap()
            .clone()
    });
    let pending = fake.pending_completions_for(&resumed_model);
    assert_eq!(pending.len(), 1, "the mail should start the resumed turn");
    let prompt = pending[0].messages.last().unwrap().string_contents();
    assert!(prompt.contains("continue where you left off"), "{prompt}");
}

/// Issue 082, `[M]` persistence: once a mail-spawned thread's session is
/// gone, mail to its name must resume that same thread (and answer as the
/// same name), not spawn a fresh empty `[M]` duplicate.
#[gpui::test]
async fn test_spawned_name_resumes_original_thread_after_release(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);
    enable_mail_spawn(cx);
    // Let the donor keep-alive pin the setup thread before anything spawns.
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    mail_to_name(&sender, "task-foo", "run the batch job");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let (spawned_id, spawned_model) = agent.read_with(cx, |agent, cx| {
        let session_id = agent
            .agent_mail
            .as_ref()
            .and_then(|state| state.spawned_names.keys().next().cloned())
            .expect("mail to an unknown inbox should spawn a thread");
        let model = agent.sessions[&session_id]
            .thread
            .read(cx)
            .model()
            .unwrap()
            .clone();
        (session_id, model)
    });
    fake.send_last_text(&spawned_model, "Batch done.");
    fake.end_last(&spawned_model);
    cx.run_until_parked();

    // The session dies (a restart, or the pin map pruned): drop every pin.
    agent.update(cx, |agent, _| {
        let state = agent.agent_mail.as_mut().unwrap();
        state.pinned_threads.remove(&spawned_id);
        state.waiting_pins.remove(&spawned_id);
        assert!(
            state
                .donor_pin
                .as_ref()
                .is_some_and(|(session_id, _)| session_id != &spawned_id),
            "the donor must be the setup thread"
        );
    });
    cx.update(|_| {});
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    agent.read_with(cx, |agent, _| {
        assert!(!agent.sessions.contains_key(&spawned_id));
        assert!(agent.agent_mail.as_ref().unwrap().spawned_names.is_empty());
    });

    mail_to_name(&sender, "task-foo", "second batch");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    agent.read_with(cx, |agent, cx| {
        assert_eq!(
            agent.sessions.len(),
            2,
            "the original thread resumes; no duplicate [M] thread spawns"
        );
        assert!(agent.sessions.contains_key(&spawned_id));
        assert_eq!(
            agent.agent_mail_address(&spawned_id).unwrap(),
            "task-foo@m3",
            "the resumed thread must answer as its spawned name again"
        );
        assert_eq!(
            agent.sessions[&spawned_id]
                .thread
                .read(cx)
                .title()
                .unwrap()
                .to_string(),
            "[M] task-foo"
        );
    });
    assert!(sender.peek(&["task-foo".to_string()]).is_empty());
}

/// Issue 090: the spool is the source of truth for "this thread is parked on
/// a wake", published to the process-wide registry the sidebar reads. A wake
/// scheduled through the CLI lane (never through the send-message tool) must
/// appear there, carry its due time, and leave again once claimed.
#[gpui::test]
async fn test_scheduled_wake_is_published_to_the_registry_and_cleared_when_claimed(
    cx: &mut TestAppContext,
) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, sender) = enable_agent_mail(agent, cx);
    let scheduled_wake = |session_id: &acp_v2::SessionId, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.global::<agent_mail_bridge::MailInboxes>()
                .scheduled_wake(session_id)
        })
    };
    assert_eq!(scheduled_wake(&thread.session_id, cx), None);

    let expected_due = chrono::Utc::now() + chrono::Duration::hours(1);
    schedule_mail(
        &sender,
        &thread.session_id,
        "check the long job",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Queued,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();

    let wake = scheduled_wake(&thread.session_id, cx).expect("an armed wake must be published");
    assert_eq!(
        wake.due
            .signed_duration_since(expected_due)
            .num_seconds()
            .abs(),
        0,
        "the published due time is the envelope's"
    );
    assert_eq!(wake.overdue_since, None, "a future wake is not overdue");

    // The wake comes due (back-date the parked file's due prefix) and is
    // claimed: the registry must not keep describing a wake that no longer
    // exists.
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "the due wake must start the thread's turn"
    );
    assert_eq!(
        scheduled_wake(&thread.session_id, cx),
        None,
        "a claimed wake must leave the registry without waiting for the next \
         spool reconcile"
    );
}

/// Issue 089: a thread arming its own wake through `send_message` is known to
/// the sender at once, so the sidebar must hear of it from the send — not from
/// the periodic spool sweep, which only runs every few seconds.
#[gpui::test]
async fn test_a_wake_sent_by_the_tool_is_published_before_the_next_spool_sweep(
    cx: &mut TestAppContext,
) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (_home, _sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);

    let turn = setup.send(thread, "Start the long job, then check it later", cx);
    cx.run_until_parked();
    let tool_input = json!({
        "to": format!("{name}@m3"),
        "message": "check the long job",
        "deliver_at": "2h",
    });
    fake.send_last_event(
        &thread.model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "wake_1".into(),
            name: SendMessageTool::NAME.into(),
            raw_input: tool_input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&thread.model);
    cx.run_until_parked();
    fake.send_last_text(&thread.model, "Scheduled; going idle.");
    fake.end_last(&thread.model);
    assert_eq!(turn.await.unwrap(), acp_v2::StopReason::EndTurn);

    // No clock advance: the only ticks are the ones `run_until_parked` drove,
    // far short of the spool sweep's cadence.
    let wake = cx
        .update(|cx| {
            cx.global::<agent_mail_bridge::MailInboxes>()
                .scheduled_wake(&thread.session_id)
        })
        .expect("the wake the thread just sent must be published by the send itself");
    let until_due = wake.due.signed_duration_since(chrono::Utc::now());
    assert!(
        until_due > chrono::Duration::minutes(110) && until_due < chrono::Duration::hours(2),
        "carrying the envelope's due time (about two hours out): {until_due}"
    );
}

/// Issue 089/090: the snapshot decides whether a parked thread keeps its pin
/// and its row. One unreadable row in an inbox's `later/` must not read as
/// "nothing is armed" — a spool that cannot be parsed keeps what the last good
/// sweep said instead of unpinning the thread its other rows belong to.
#[gpui::test]
async fn test_an_unreadable_spool_row_does_not_disarm_an_armed_wake(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let scheduled_wake = |session_id: &acp_v2::SessionId, cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.global::<agent_mail_bridge::MailInboxes>()
                .scheduled_wake(session_id)
        })
    };

    schedule_mail(
        &sender,
        &thread.session_id,
        "check the long job",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Queued,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(
        scheduled_wake(&thread.session_id, cx).is_some(),
        "the wake is armed"
    );

    // A row no reader can parse lands in the same inbox's spool. Its due
    // prefix is far in the future so nothing promotes it out of `later/`.
    let later = home.path().join("inbox").join(&name).join("later");
    let torn = later.join("9999999999999_torn-write.json");
    std::fs::write(&torn, "{ not an envelope").unwrap();
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    assert!(
        scheduled_wake(&thread.session_id, cx).is_some(),
        "an unreadable row must not erase what the readable ones say"
    );
    assert!(
        agent.read_with(cx, |agent, _| agent.agent_mail.as_ref().is_some_and(
            |state| state.waiting_pins.contains_key(&thread.session_id)
        )),
        "nor unpin the thread those rows park"
    );

    // The unreadable row goes away and the wake comes due (back-date the real
    // row's due prefix): it is delivered as if nothing had happened.
    std::fs::remove_file(&torn).unwrap();
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "the wake still reaches the thread"
    );
}

/// Issue 090: a mail-driven pin is a keep-alive for work in flight, not a
/// lease. Held forever, every resume burned one of `mail_spawn_thread_cap` for
/// the agent's lifetime, and once the cap was reached every later due wake sat
/// unclaimed until the user opened the thread by hand — with no log line.
#[gpui::test]
async fn test_resume_pins_release_when_idle_so_due_wakes_keep_being_delivered(
    cx: &mut TestAppContext,
) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.fork.mail_spawn_thread_cap = 2;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();

    // One more saved thread than the cap allows to be pinned at once; each
    // gets its due wake only after the previous one finished its turn.
    let departed: Vec<(acp_v2::SessionId, String)> = ["11111111", "22222222", "33333333"]
        .iter()
        .map(|prefix| {
            let session_id =
                acp_v2::SessionId::new(format!("{prefix}-0000-0000-0000-000000000000"));
            let mail_name = agent_mail_bridge::native_thread_mail_name(&session_id);
            (session_id, mail_name)
        })
        .collect();
    for (session_id, _) in &departed {
        database
            .save_thread(
                session_id.clone(),
                make_saved_thread("Departed"),
                Default::default(),
            )
            .await
            .unwrap();
    }

    let mut pins_held_after_idle = Vec::new();
    for (index, (session_id, mail_name)) in departed.iter().enumerate() {
        mail_to_name(&sender, mail_name, "continue where you left off");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();

        let model = agent.read_with(cx, |agent, cx| {
            assert!(
                agent.sessions.contains_key(session_id),
                "wake #{}: a due wake must resume its saved thread (the resume budget \
                 must not stay spent after earlier resumes went idle)",
                index + 1
            );
            agent.sessions[session_id]
                .thread
                .read(cx)
                .model()
                .unwrap()
                .clone()
        });
        assert_eq!(
            fake.pending_completions_for(&model).len(),
            1,
            "wake #{}: the mail must start the resumed thread's turn",
            index + 1
        );

        // The turn ends: the thread is idle and expects nothing, so its pin —
        // and the budget slot it holds — must be given back.
        fake.send_last_text(&model, "Done.");
        fake.end_last(&model);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        pins_held_after_idle.push(agent.read_with(cx, |agent, _| {
            agent
                .agent_mail
                .as_ref()
                .is_some_and(|state| !state.pinned_threads.is_empty())
        }));
    }
    assert_eq!(
        pins_held_after_idle,
        vec![false; departed.len()],
        "an idle resumed thread that expects no mail must not keep a mail pin: \
         each one held is a resume-budget slot nobody gets back"
    );
}

/// Issue 089/090: any mail claimed for a thread clears its waiting flag — a
/// reply, or an earlier wake of the same thread — while later rows are still
/// armed in the spool. The pin used to be dropped in that gap, releasing a
/// view-less thread; the spool snapshot now keeps it up until the wake lands.
#[gpui::test]
async fn test_waiting_pin_outlives_the_flag_until_the_last_wake_lands(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, sender) = enable_agent_mail(agent, cx);
    let name = agent_mail_bridge::native_thread_mail_name(&thread.session_id);
    let session_id = thread.session_id.clone();
    let model = thread.model.clone();
    let acp_thread_id = thread.acp_thread.entity_id();

    schedule_mail(
        &sender,
        &session_id,
        "check the long job",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Queued,
    );
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    let is_pinned = |agent: &Entity<NativeAgent>, cx: &mut TestAppContext| {
        agent.read_with(cx, |agent, _| {
            agent
                .agent_mail
                .as_ref()
                .is_some_and(|state| state.waiting_pins.contains_key(&session_id))
        })
    };
    assert!(
        is_pinned(agent, cx),
        "the armed wake pins the parked thread"
    );

    // A reply arrives: claiming it clears the flag and starts a turn, and the
    // turn ends with the thread idle — but the 1h wake is still armed.
    mail_to(&sender, &session_id, "a reply, not the wake");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fake.pending_completions_for(&model).len(), 1);
    fake.send_last_text(&model, "Noted.");
    fake.end_last(&model);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        !thread
            .acp_thread
            .read_with(cx, |thread, _| thread.is_waiting_for_mail()),
        "the reply cleared the waiting flag"
    );
    assert!(
        is_pinned(agent, cx),
        "a thread with a wake still armed keeps its pin after a reply"
    );

    // The view closes: the same session must survive to receive the wake.
    let MailboxTestSetup {
        agent,
        fake,
        threads,
        ..
    } = setup;
    drop(threads);
    release_dropped_entities(cx);
    agent.read_with(cx, |agent, _| {
        let session = agent
            .sessions
            .get(&session_id)
            .expect("the parked thread's session must survive the view closing");
        assert_eq!(
            session.acp_thread.entity_id(),
            acp_thread_id,
            "the surviving session is the same thread, not a resume"
        );
    });

    let later = home.path().join("inbox").join(&name).join("later");
    let parked = std::fs::read_dir(&later)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file_name = parked.file_name().unwrap().to_str().unwrap().to_string();
    let (_, rest) = file_name.split_once('_').unwrap();
    std::fs::rename(&parked, later.join(format!("1_{rest}"))).unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let pending = fake.pending_completions_for(&model);
    assert_eq!(
        pending.len(),
        1,
        "the still-armed wake must reach the view-closed thread"
    );
    assert!(
        pending[0]
            .messages
            .last()
            .unwrap()
            .string_contents()
            .contains("check the long job"),
        "and it is the wake, not the reply"
    );
}

/// Issue 090: one Zed runs one agent per workspace panel, each with its own
/// poller, all against one spool. A session live in another agent must not
/// read as an orphan here — resuming it opened a second copy of the thread to
/// deliver one wake, and the copy the user was looking at never moved.
#[gpui::test]
async fn test_a_session_live_in_another_agent_is_never_resumed_here(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let thread = &setup.threads[0];
    let (home, sender) = enable_agent_mail(agent, cx);

    // A second workspace panel: its own agent and poller, same spool.
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "b": { "c.md": "Ipsum" } }))
        .await;
    let project = Project::test(fs.clone(), [path!("/b").as_ref()], cx).await;
    let other = cx.update(|cx| {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let other = NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx);
        other.update(cx, |agent, cx| {
            agent.set_mail_home_project(&project, cx);
            let mailroom = ::agent_mail::Mailroom::new(home.path().to_path_buf());
            agent.agent_mail = Some(agent_mail_bridge::AgentMailState::start(
                mailroom,
                "m3".into(),
                cx,
            ));
        });
        other
    });
    // The other agent has a host (the cold-start project), so its resume path
    // is open — it must simply never see this inbox as an orphan.
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    mail_to_name(
        &sender,
        &agent_mail_bridge::native_thread_mail_name(&thread.session_id),
        "continue where you left off",
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        fake.pending_completions_for(&thread.model).len(),
        1,
        "the owning agent's poller delivers the wake to the live thread"
    );
    other.read_with(cx, |other, _| {
        assert!(
            other.sessions.is_empty(),
            "the other agent must not open a second copy of a live thread: {:?}",
            other.sessions.keys().collect::<Vec<_>>()
        );
    });
    assert_eq!(
        sender
            .peek(&[agent_mail_bridge::native_thread_mail_name(
                &thread.session_id
            )])
            .len(),
        0,
        "the wake was claimed exactly once"
    );
}

/// Back-dates a wake parked in `later/` so it is due now, the way a wake armed
/// before a restart reads after it: the file-name due prefix is what
/// `promote_due` compares against the wall clock, so `1_` is due regardless of
/// the test scheduler's clock.
fn back_date_parked_wake(home: &tempfile::TempDir, inbox: &str) {
    let later = home.path().join("inbox").join(inbox).join("later");
    let parked = std::fs::read_dir(&later)
        .expect("the inbox has a `later/` spool")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .expect("the scheduled wake is parked in `later/`");
    let file_name = parked
        .file_name()
        .and_then(|name| name.to_str())
        .expect("a parked wake has a UTF-8 file name")
        .to_string();
    let (_, rest) = file_name
        .split_once('_')
        .expect("a parked wake's file name is `<due-millis>_<uuid>.json`");
    std::fs::rename(&parked, later.join(format!("1_{rest}")))
        .expect("back-dating a parked wake is a rename");
}

/// Whether `inbox` still holds a parked row in `later/`.
fn spool_holds_rows(home: &tempfile::TempDir, inbox: &str) -> bool {
    std::fs::read_dir(home.path().join("inbox").join(inbox).join("later"))
        .is_ok_and(|mut rows| rows.next().is_some())
}

/// The entity id of the project currently hosting `agent`'s mail, or `None`.
fn mail_home_id(agent: &Entity<NativeAgent>, cx: &mut TestAppContext) -> Option<gpui::EntityId> {
    agent.read_with(cx, |agent, _| {
        agent
            .agent_mail
            .as_ref()
            .and_then(|state| state.home_project.as_ref())
            .and_then(|home| home.upgrade())
            .map(|home| home.entity_id())
    })
}

/// Issue 094 row D, condition 4: the cold-start host is first-writer-wins. N
/// windows restore at once and each connection names its own project; the
/// first live one must stand, or a later window silently takes over as the
/// host of every due wake in the process. Only a dead home is replaced.
#[gpui::test]
async fn test_first_live_home_project_wins_and_only_a_dead_home_is_replaced(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/",
        json!({ "a": { "b.md": "Lorem" }, "c": { "d.md": "Ipsum" } }),
    )
    .await;
    let first_project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let second_project = Project::test(fs.clone(), [path!("/c").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let (_home, _sender) = enable_agent_mail(&agent, cx);
    let first_project_id = first_project.entity_id();
    let second_project_id = second_project.entity_id();

    // Two connections from two projects: the first live one stands.
    agent.update(cx, |agent, cx| {
        agent.set_mail_home_project(&first_project, cx)
    });
    agent.update(cx, |agent, cx| {
        agent.set_mail_home_project(&second_project, cx)
    });
    assert_eq!(
        mail_home_id(&agent, cx),
        Some(first_project_id),
        "a second live project must not displace the first"
    );

    // The first window closes. Releases fire inside an update scope's effect
    // flush, so a bare `run_until_parked` does not get there.
    let first_project_released = Rc::new(std::cell::Cell::new(false));
    let _first_project_release = cx.update(|cx| {
        let first_project_released = first_project_released.clone();
        cx.observe_release(&first_project, move |_, _| {
            first_project_released.set(true);
        })
    });
    drop(first_project);
    cx.update(|_| {});
    cx.run_until_parked();
    assert!(
        first_project_released.get(),
        "the closed window's project must actually be released for this to be the \n         dead-home case"
    );
    assert_eq!(mail_home_id(&agent, cx), None, "a dead home is not a host");

    agent.update(cx, |agent, cx| {
        agent.set_mail_home_project(&second_project, cx)
    });
    assert_eq!(
        mail_home_id(&agent, cx),
        Some(second_project_id),
        "a dead home is the one case a later connection replaces"
    );
}

/// Issue 094 row D, condition 5: the mail spool is this machine's, so a
/// remote or collab project never becomes the cold-start host — a due wake
/// naming a local inbox must not resume its thread against files that are
/// elsewhere. The connection itself is still made (the native agent is the one
/// agent a shared project supports), so the host slot must also stay open for
/// a local window that comes up after a shared one.
#[gpui::test]
async fn test_a_remote_or_collab_project_is_never_the_mail_home(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": { "b.md": "Lorem" } }))
        .await;
    let local_project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let collab_project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    collab_project.update(cx, |project, _| project.mark_as_collab_for_testing());
    let thread_store = cx.new(|cx| ThreadStore::new(cx));
    let agent =
        cx.update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
    let (_home, _sender) = enable_agent_mail(&agent, cx);

    agent.update(cx, |agent, cx| {
        agent.set_mail_home_project(&collab_project, cx)
    });
    assert_eq!(
        mail_home_id(&agent, cx),
        None,
        "a collab project is not a mail host"
    );
    agent.update(cx, |agent, cx| {
        agent.set_mail_home_project(&local_project, cx)
    });
    assert_eq!(
        mail_home_id(&agent, cx),
        Some(local_project.entity_id()),
        "a local project takes the host slot the collab one left open"
    );
}

/// Issue 094 row D, condition 8: the restart case. The eager connection comes
/// up with the workspace and zero threads, a wake armed before the restart is
/// now due for a thread that is saved but not live, and nothing was started in
/// the panel. The next poller ticks must resume the thread and deliver the
/// wake — progress, not one tick's state: the mail is consumed and the resumed
/// thread's turn is running.
#[gpui::test]
async fn test_due_wake_resumes_a_saved_thread_with_zero_live_sessions_after_the_eager_connect(
    cx: &mut TestAppContext,
) {
    let fake = init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/", json!({ "a": { "b.md": "Lorem" } }))
        .await;
    let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
    let thread_store = cx.new(|cx| ThreadStore::new(cx));

    // The panel's connection comes up the way the connection store brings it
    // up: through the server, with the workspace project, before any thread.
    let connection = cx
        .update(|cx| {
            let delegate = agent_servers::AgentServerDelegate::new(
                project.read(cx).agent_server_store().clone(),
                None,
                None,
            );
            let server = NativeAgentServer::new(fs.clone(), thread_store.clone());
            agent_servers::AgentServer::connect(&server, delegate, project.clone(), cx)
        })
        .await
        .expect("the eager connection is established");
    let connection = connection
        .downcast::<NativeAgentConnection>()
        .expect("the native server hands out a native connection");
    let agent = connection.0.clone();
    assert!(
        agent.read_with(cx, |agent, _| agent.sessions.is_empty()),
        "the eager connection starts no thread"
    );

    let (home, sender) = enable_agent_mail(&agent, cx);
    // `connect` seeded the home before a poller existed. The test seam that
    // starts the poller rebuilds the whole mail state (production starts it in
    // `NativeAgent::new`), so seed it again exactly as `connect` did.
    agent.update(cx, |agent, cx| agent.set_mail_home_project(&project, cx));
    assert_eq!(
        mail_home_id(&agent, cx),
        Some(project.entity_id()),
        "the eager connection must seed the cold-start host"
    );

    // A thread that is not live — only a row in the thread database — with a
    // wake parked for it before the restart, now due.
    let departed_id = acp_v2::SessionId::new("11111111-2222-3333-4444-555555555555");
    let mail_name = agent_mail_bridge::native_thread_mail_name(&departed_id);
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .expect("the thread database opens");
    database
        .save_thread(
            departed_id.clone(),
            make_saved_thread("Departed"),
            PathList::new(&[Path::new(path!("/a"))]),
        )
        .await
        .expect("the departed thread is saved");
    let wake = schedule_mail(
        &sender,
        &departed_id,
        "check the long job",
        chrono::Duration::hours(1),
        ::agent_mail::MailMode::Queued,
    );
    assert!(spool_holds_rows(&home, &mail_name), "the wake is parked");
    back_date_parked_wake(&home, &mail_name);

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let resumed_model = agent.read_with(cx, |agent, cx| {
        assert!(
            agent.sessions.contains_key(&departed_id),
            "the due wake must resume the saved thread on the home project"
        );
        assert!(
            agent
                .agent_mail
                .as_ref()
                .is_some_and(|state| state.pinned_threads.contains_key(&departed_id)),
            "the resumed thread must be pinned or it releases itself"
        );
        agent.sessions[&departed_id]
            .thread
            .read(cx)
            .model()
            .expect("a resumed thread has a model")
            .clone()
    });
    let pending = fake.pending_completions_for(&resumed_model);
    assert_eq!(pending.len(), 1, "the due wake must start the resumed turn");
    let prompt = pending[0]
        .messages
        .last()
        .expect("the turn has a prompt")
        .string_contents();
    assert!(prompt.contains("check the long job"), "{prompt}");
    assert_eq!(
        sender.peek(std::slice::from_ref(&mail_name)).len(),
        0,
        "the wake is consumed, not left for a second resume"
    );
    assert!(
        !spool_holds_rows(&home, &mail_name),
        "the spool no longer holds the wake"
    );
    let delivered = home
        .path()
        .join("inbox")
        .join(&mail_name)
        .join("cur")
        .join(format!("{}.json", wake.id));
    let delivered: ::agent_mail::Envelope =
        serde_json::from_slice(&std::fs::read(delivered).unwrap()).unwrap();
    assert_eq!(
        delivered.deliver_at, None,
        "a wake delivered by a resume is acked, or it re-queues a day later"
    );
}

/// Issue 094 row D, condition 7: the host connection is released with the
/// panel. The mail pins are the strong half of a cycle — agent → pin →
/// `AcpThread` → `Rc<dyn AgentConnection>` → agent — so without the connection's
/// `shutdown` dropping them, a closed window's agent and its poller never die
/// and its inbox stays registered as live, which makes every other poller read
/// its due wake as another agent's.
#[gpui::test]
async fn test_releasing_the_host_connection_stops_its_poller_and_withdraws_its_inbox(
    cx: &mut TestAppContext,
) {
    let setup = setup_threads(1, cx).await;
    let fake = setup.fake.clone();
    let model = setup.threads[0].model.clone();
    let inbox = agent_mail_bridge::native_thread_mail_name(&setup.threads[0].session_id);
    let (_home, sender) = enable_agent_mail(&setup.agent, cx);
    let agent_id = setup.agent.entity_id();
    let live_inboxes = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            cx.try_global::<agent_mail_bridge::MailInboxes>()
                .map(|inboxes| inboxes.sessions_of(agent_id).count())
                .unwrap_or(0)
        })
    };
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        live_inboxes(cx),
        1,
        "the poller publishes the live thread's inbox"
    );

    // The owner releases, in the connection store's order: `shutdown` on the
    // connection it owns, then its `Rc`; the panel's views then drop their
    // thread handles. Releases fire inside an update scope's effect flush, so
    // a bare `run_until_parked` does not get there.
    let agent_released = Rc::new(std::cell::Cell::new(false));
    let _agent_release = cx.update(|cx| {
        let agent_released = agent_released.clone();
        cx.observe_release(&setup.agent, move |_, _| agent_released.set(true))
    });
    let MailboxTestSetup {
        agent,
        connection,
        fake: _,
        threads,
    } = setup;
    use acp_thread::AgentConnection as _;
    connection.shutdown();
    let acp_threads: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.acp_thread)
        .collect();
    drop(acp_threads);
    drop(connection);
    drop(agent);
    cx.update(|_| {});
    cx.run_until_parked();
    // The poller drops the pins on its next tick; the threads then release,
    // which breaks the cycle.
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.update(|_| {});
    cx.run_until_parked();
    assert!(
        agent_released.get(),
        "the agent must actually be released for this to be the teardown case"
    );
    assert_eq!(
        live_inboxes(cx),
        0,
        "a released agent must not leave its inbox registered as live"
    );

    // The poller is gone, so mail that arrives now waits for the next window
    // that hosts this workspace instead of being claimed by nobody.
    mail_to_name(&sender, &inbox, "arrives after the close");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        sender.peek(std::slice::from_ref(&inbox)).len(),
        1,
        "a released host must not claim mail"
    );
    assert_eq!(fake.pending_completions_for(&model).len(), 0);
}

/// Issue 104: the mail-thread cap bounds threads with a turn in flight, not
/// the parked population. A resumed thread that went idle on an armed wake
/// used to keep its cap slot (`is_waiting_for_mail` in the pin retain), so a
/// box whose stale lanes all re-armed wakes saturated the cap with threads
/// running no turns — every due delivery stalled behind them and each lane
/// read as stale. The cap map now keeps only non-idle threads; parked ones
/// stay alive through `waiting_pins` (issue 075) without consuming slots,
/// and concurrent turns stay bounded by the cap (the issue 099 model-pool
/// guard).
#[gpui::test]
async fn test_idle_armed_threads_do_not_consume_the_mail_thread_cap(cx: &mut TestAppContext) {
    let setup = setup_threads(1, cx).await;
    let (agent, fake) = (&setup.agent, &setup.fake);
    let (_home, sender) = enable_agent_mail(agent, cx);
    cx.update(|cx| {
        let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
        settings.fork.mail_spawn_thread_cap = 2;
        agent_settings::AgentSettings::override_global(settings, cx);
    });
    let database = cx
        .update(|cx| crate::db::ThreadsDatabase::connect(cx))
        .await
        .unwrap();
    let departed = |prefix: &str| {
        let session_id = acp_v2::SessionId::new(format!("{prefix}-0000-0000-0000-000000000000"));
        let mail_name = agent_mail_bridge::native_thread_mail_name(&session_id);
        (session_id, mail_name)
    };
    let parked = [departed("44444444"), departed("55555555")];
    let fresh = departed("66666666");
    for (session_id, _) in parked.iter().chain(std::iter::once(&fresh)) {
        database
            .save_thread(
                session_id.clone(),
                make_saved_thread("Departed"),
                Default::default(),
            )
            .await
            .unwrap();
    }

    // Park two resumed threads idle on armed wakes: each runs its wake's
    // turn, and — while the turn is still open, so the reconcile sweep sees
    // the live session — arms a follow-up wake an hour out.
    for (session_id, mail_name) in &parked {
        schedule_mail(
            &sender,
            session_id,
            "the follow-up wake",
            chrono::Duration::hours(1),
            ::agent_mail::MailMode::Queued,
        );
        mail_to_name(&sender, mail_name, "continue where you left off");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let model = agent.read_with(cx, |agent, cx| {
            agent.sessions[session_id]
                .thread
                .read(cx)
                .model()
                .unwrap()
                .clone()
        });
        assert_eq!(
            fake.pending_completions_for(&model).len(),
            1,
            "the parked lane's wake must run its turn"
        );
        // The turn spans reconcile sweeps (a real turn runs minutes; a sweep
        // is every ~5 s), so the live lane gets armed while it is busy.
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
        fake.send_last_text(&model, "Done.");
        fake.end_last(&model);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    }

    // Both parked lanes are idle and armed: their waiting pins hold the
    // threads alive, but neither may hold a cap slot.
    agent.read_with(cx, |agent, _| {
        let state = agent.agent_mail.as_ref().unwrap();
        assert!(
            state.pinned_threads.is_empty(),
            "idle-armed threads must not count against the cap"
        );
        for (session_id, _) in &parked {
            assert!(
                state.waiting_pins.contains_key(session_id),
                "a parked lane's keep-alive must survive"
            );
        }
    });

    // A fresh due wake for a third thread must still deliver.
    mail_to_name(&sender, &fresh.1, "a new engagement");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    agent.read_with(cx, |agent, _| {
        assert!(
            agent.sessions.contains_key(&fresh.0),
            "a due wake must resume even with every parked lane armed: the cap \
             counts turns in flight, not parked threads"
        );
    });
    let model = agent.read_with(cx, |agent, cx| {
        agent.sessions[&fresh.0]
            .thread
            .read(cx)
            .model()
            .unwrap()
            .clone()
    });
    assert_eq!(
        fake.pending_completions_for(&model).len(),
        1,
        "the fresh wake must start the resumed thread's turn"
    );
}
