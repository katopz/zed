//! Fork-only tests for this module, kept out of the upstream file so syncs
//! do not conflict on them (plan 038).

use super::*;

#[gpui::test]
async fn test_thread_for_session_prefix_resolves_active_thread(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_visible_panel(cx).await;
    open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
    cx.run_until_parked();

    let session_id = active_session_id(&panel, &cx).to_string();
    assert!(
        !session_id.is_empty(),
        "stub session id should be non-empty"
    );

    // Full session id and its first char both resolve to the active thread.
    // (Stub session ids are short numeric strings like "0", so we use a
    // 1-char prefix instead of the production 4-char prefix.)
    let prefix = &session_id[..1];
    panel.read_with(&cx, |panel, cx| {
        let found = panel.thread_for_session_prefix(&session_id, cx);
        assert!(
            found.is_some(),
            "full session id lookup should find the thread"
        );
        let found = found.unwrap();
        assert_eq!(
            found.read(cx).session_id().to_string(),
            session_id,
            "resolved thread should match the active session"
        );

        let found_prefix = panel.thread_for_session_prefix(prefix, cx);
        assert!(
            found_prefix.is_some(),
            "prefix lookup should find the active thread"
        );

        // Non-existent prefix returns None (no crash).
        assert!(
            panel
                .thread_for_session_prefix("zzz-not-a-session", cx)
                .is_none(),
            "unknown prefix should resolve to None"
        );
    });
}

// Regression: auto-prompt start-context gathering runs inside the
// dispatching ConversationView's `update`, so it must not read that view
// (the entity is leased while being updated — reading it panics with
// "cannot read ... while it is already being updated").
#[gpui::test]
async fn test_active_thread_activity_skips_leased_dispatching_view(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        agent::ThreadStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
    });

    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    fs.insert_tree("/project", json!({ "file.txt": "" })).await;
    let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

    let multi_workspace =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace
        .read_with(cx, |mw, _cx| mw.workspace().clone())
        .unwrap();
    let mut cx = VisualTestContext::from_window(multi_workspace.into(), cx);
    let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
        cx.new(|cx| AgentPanel::new(workspace, window, cx))
    });

    // Sibling thread: the stub holds the prompt response open, so this
    // thread stays Generating and is retained when the next thread opens.
    open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);
    send_message(&panel, &mut cx);

    // Dispatching thread: now the displayed conversation view.
    open_thread_with_connection(&panel, StubAgentConnection::new(), &mut cx);

    let dispatching_view = panel.read_with(&cx, |panel, _cx| {
        panel.active_conversation_view().unwrap().clone()
    });
    let dispatching_view_id = dispatching_view.entity_id();

    let activity = dispatching_view.update(&mut cx, |_view, cx| {
        panel
            .read(cx)
            .active_thread_activity(cx, Some(dispatching_view_id))
    });
    assert_eq!(activity.len(), 1, "only the generating sibling is reported");
}

/// Regression test: auto_prompt creates a new thread that starts in
/// Loading state. If the user clicks another thread in the sidebar before
/// the new thread's connection establishes, `cleanup_retained_threads`
/// must not remove the loading thread (which would cancel its async load
/// task and lose the thread entirely).
#[gpui::test]
async fn test_loading_thread_retained_and_not_cleaned_up(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;

    // Create a thread that's fully connected and idle, then retain it.
    let connection_a = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    let (_session_id_a, thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_a = active_session_id(&panel, &cx);

    // End turn so thread A becomes idle.
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // Open a second thread — this pushes thread A into retained_threads.
    let connection_b = StubAgentConnection::new();
    open_thread_with_custom_connection(&panel, connection_b, &mut cx);
    cx.run_until_parked();

    // Confirm thread A is retained.
    panel.read_with(&cx, |panel, _cx| {
        assert!(panel.retained_threads.contains_key(&thread_id_a));
    });

    // Now create a new thread C, but DON'T let it connect yet.
    // We do this by calling external_thread without running_until_parked.
    let thread_id_c = panel.update_in(&mut cx, |panel, window, cx| {
        panel.external_thread(
            None,
            None,
            None,
            None,
            None,
            true,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        panel.active_thread_id(cx).unwrap()
    });
    // Do NOT call cx.run_until_parked() — thread C stays in Loading.

    // Verify the loading view C has no root_thread_view.
    panel.read_with(&cx, |panel, cx| {
        let base = panel.active_conversation_view().unwrap();
        assert!(base.read(cx).is_loading());
        assert!(base.read(cx).root_thread_view().is_none());
    });

    // Set max_idle to 0 for aggressive cleanup.
    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });

    // Move the loading thread C into retained_threads by switching to thread A.
    panel.update_in(&mut cx, |panel, window, cx| {
        panel.load_agent_thread(
            crate::Agent::NativeAgent,
            thread_id_a,
            None,
            None,
            true,
            AgentThreadSource::Sidebar,
            window,
            cx,
        );
    });
    // Don't run_until_parked to keep thread C loading.

    // Thread C should now be in retained_threads.
    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_c),
            "loading thread C should be in retained_threads after navigating away"
        );
    });

    // Run cleanup — the loading thread C should NOT be removed.
    panel.update(&mut cx, |panel, cx| {
        panel.cleanup_retained_threads(cx);
    });

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_c),
            "loading thread C should survive cleanup_retained_threads"
        );
    });
}

/// Regression test for the "new thread disappears while summary is loading"
/// bug. The previous fixes only protected threads in `ServerState::Loading`
/// (no `root_thread_view`) or with native-agent background flags
/// (title/summary/queued). They missed `ThreadView::is_loading_contents` —
/// the window between `send()` and the turn starting, where the editor is
/// resolving mention content (e.g. the ThreadSummary follow-up) into blocks.
/// During this window the thread reports `ThreadStatus::Idle` with no
/// background flags, so `cleanup_retained_threads` would evict it,
/// cancelling the in-flight content resolution and losing the thread.
/// This test simulates that exact state by flipping `is_loading_contents`
/// on a retained thread and asserting cleanup leaves it alone.
#[gpui::test]
async fn test_loading_contents_thread_not_cleaned_up(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;

    // Thread A: connected, idle, loadable — will become the navigation
    // target so the loading-contents thread B can be retained.
    let connection_a = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    let (_session_id_a, thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_a = active_session_id(&panel, &cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // Thread B: also connected, idle, loadable. This is the thread that
    // would be created by auto_prompt's ThreadSummary dispatch.
    let (_session_id_b, thread_id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_b = active_session_id(&panel, &cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_b.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // Simulate the "summary loading" window: the thread is connected and
    // Idle, but `is_loading_contents` is true because its message (with a
    // ThreadSummary mention) is being resolved into content blocks.
    //
    // Clear any stale auto_prompt_task so is_loading_contents is the only
    // relevant state differing from a plain idle thread.
    panel.update(&mut cx, |panel, cx| {
        let view = panel
            .active_conversation_view()
            .expect("thread B should be active");
        let thread_view = view
            .read(cx)
            .root_thread_view()
            .expect("thread B should be connected");
        thread_view.update(cx, |tv, _cx| {
            tv.fork._auto_prompt_task = None;
            tv.is_loading_contents = true;
        });
    });

    // Force aggressive cleanup so any non-protected idle thread is dropped.
    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });

    // Navigate away to thread A — this retains thread B.
    panel.update_in(&mut cx, |panel, window, cx| {
        panel.load_agent_thread(
            crate::Agent::NativeAgent,
            thread_id_a,
            None,
            None,
            true,
            AgentThreadSource::Sidebar,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_b),
            "loading-contents thread B should be retained after navigating away"
        );
    });

    // Run cleanup — thread B must survive because is_loading_contents is true.
    panel.update(&mut cx, |panel, cx| {
        panel.cleanup_retained_threads(cx);
    });

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_b),
            "loading-contents thread B should survive cleanup_retained_threads"
        );
    });

    // Sanity check: prove the protection was specifically due to
    // is_loading_contents, not some other quirk. Clear is_loading_contents
    // and re-evaluate the exact predicate from cleanup_retained_threads;
    // the thread should now be a cleanup candidate given it is idle,
    // loadable, and not native.
    panel.update(&mut cx, |panel, cx| {
        let view = panel
            .retained_threads
            .get(&thread_id_b)
            .expect("thread B still present")
            .clone();
        let thread_view_entity = view
            .read(cx)
            .root_thread_view()
            .expect("thread B connected");
        thread_view_entity.update(cx, |tv, _cx| {
            tv.is_loading_contents = false;
        });
        let tv = thread_view_entity.read(cx);
        let acp_thread = tv.thread.read(cx);
        let is_candidate = acp_thread.connection().supports_load_session()
            && acp_thread.status() == ThreadStatus::Idle
            && !tv.is_loading_contents;
        assert!(
            is_candidate,
            "after clearing is_loading_contents, idle loadable stub thread should be a cleanup candidate (status={:?}, supports_load={}, loading_contents={})",
            acp_thread.status(),
            acp_thread.connection().supports_load_session(),
            tv.is_loading_contents
        );
    });
}

/// Turns Auto-Prompt off on the active thread, so its turn end starts no
/// automatic continuation (the i117 Summary re-prompt or a chained turn) and
/// the thread stays idle; the test plants its own pending task instead.
fn disable_auto_prompt_on_active_thread(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) {
    panel.update(cx, |panel, cx| {
        let thread_view = panel
            .active_conversation_view()
            .and_then(|view| view.read(cx).root_thread_view())
            .expect("active thread");
        thread_view.update(cx, |thread_view, _cx| {
            thread_view.fork.auto_prompt_enabled = false;
        });
    });
}

/// Regression test: a thread with an in-flight `_auto_prompt_task` SHOULD
/// be cleanable — the task is the auto_prompt orchestration LLM call, and
/// cancelling it on eviction merely stops the auto_prompt chain for an
/// otherwise idle thread; it does not lose user data. This test pins that
/// contract so a future "protect everything" change can't silently break
/// cleanup of idle threads whose `on_thread_stopped` planted a pending task.
#[gpui::test]
async fn test_auto_prompt_task_thread_is_cleanable(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;

    let connection_a = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    let (_session_id_a, thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_a = active_session_id(&panel, &cx);
    disable_auto_prompt_on_active_thread(&panel, &mut cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    let (_session_id_b, thread_id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_b = active_session_id(&panel, &cx);
    disable_auto_prompt_on_active_thread(&panel, &mut cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_b.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // Plant a dummy non-completing auto_prompt task to simulate an in-flight
    // orchestration call, and ensure is_loading_contents is false so the
    // ONLY potential guard would be _auto_prompt_task (which we deliberately
    // do NOT guard on).
    panel.update(&mut cx, |panel, cx| {
        let view = panel.active_conversation_view().expect("thread B active");
        let thread_view = view
            .read(cx)
            .root_thread_view()
            .expect("thread B connected");
        thread_view.update(cx, |tv, cx| {
            tv.is_loading_contents = false;
            tv.fork._auto_prompt_task = Some(cx.background_executor().spawn(async {
                std::future::pending::<()>().await;
            }));
        });
    });

    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });

    panel.update_in(&mut cx, |panel, window, cx| {
        panel.load_agent_thread(
            crate::Agent::NativeAgent,
            thread_id_a,
            None,
            None,
            true,
            AgentThreadSource::Sidebar,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    panel.update(&mut cx, |panel, cx| {
        panel.cleanup_retained_threads(cx);
    });

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            !panel.retained_threads.contains_key(&thread_id_b),
            "idle thread with only an in-flight auto_prompt_task should still be cleaned up"
        );
    });
}

/// Regression test (issue 089/094): a thread parked on agent-mail — a reply
/// or an armed `deliver_at` wake it expects — reports Idle and is otherwise
/// fully evictable, but evicting its ConversationView demotes its row to
/// metadata-only rendering (the wake indicator disappears from the live
/// list) for no cleanup gain: the thread must stay loadable for the wake
/// anyway. It must survive aggressive cleanup, and clearing the flag must
/// make it a candidate again — proving the guard is what protected it.
#[gpui::test]
async fn test_waiting_for_mail_thread_not_cleaned_up(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;

    let connection_a = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    let (_session_id_a, thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_a = active_session_id(&panel, &cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    let (_session_id_b, thread_id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection_a, &mut cx);
    let session_id_b = active_session_id(&panel, &cx);
    cx.update(|_, _cx| {
        connection_a.end_turn(session_id_b.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // Park the thread on mail: Idle + loadable + not loading contents, but
    // waiting for a reply (the state after any non-fyi outbound mail).
    panel.update(&mut cx, |panel, cx| {
        let view = panel
            .active_conversation_view()
            .expect("thread B should be active");
        let thread_view = view
            .read(cx)
            .root_thread_view()
            .expect("thread B should be connected");
        thread_view.update(cx, |tv, cx| {
            tv.fork._auto_prompt_task = None;
            tv.is_loading_contents = false;
            tv.thread.update(cx, |thread, cx| {
                thread.set_waiting_for_mail(true, cx);
            });
        });
    });

    // Force aggressive cleanup so any non-protected idle thread is dropped.
    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });

    // Navigate away to thread A — this retains thread B.
    panel.update_in(&mut cx, |panel, window, cx| {
        panel.load_agent_thread(
            crate::Agent::NativeAgent,
            thread_id_a,
            None,
            None,
            true,
            AgentThreadSource::Sidebar,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    panel.update(&mut cx, |panel, cx| {
        panel.cleanup_retained_threads(cx);
    });

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_b),
            "waiting-for-mail thread B should survive cleanup_retained_threads"
        );
    });

    // Sanity check: clear the flag and the thread becomes a cleanup
    // candidate again — the mail-parked state is the only protection.
    panel.update(&mut cx, |panel, cx| {
        let view = panel
            .retained_threads
            .get(&thread_id_b)
            .expect("thread B still present")
            .clone();
        let thread_view_entity = view
            .read(cx)
            .root_thread_view()
            .expect("thread B connected");
        thread_view_entity.update(cx, |tv, cx| {
            tv.thread.update(cx, |thread, cx| {
                thread.set_waiting_for_mail(false, cx);
            });
        });
        panel.cleanup_retained_threads(cx);
    });

    panel.read_with(&cx, |panel, _cx| {
        assert!(
            !panel.retained_threads.contains_key(&thread_id_b),
            "once the mail is claimed (flag cleared), the idle thread should be cleanable"
        );
    });
}

/// End the active stub thread's turn and clear its loading flag so it
/// becomes fully evictable (Idle + loadable + not loading contents).
fn park_idle_thread(
    panel: &Entity<AgentPanel>,
    connection: &StubAgentConnection,
    session_id: &acp_v2::SessionId,
    cx: &mut VisualTestContext,
) {
    cx.update(|_, _cx| {
        connection.end_turn(session_id.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();
    panel.update(cx, |panel, cx| {
        let view = panel
            .active_conversation_view()
            .expect("thread still active when parking");
        let thread_view = view.read(cx).root_thread_view().expect("thread connected");
        thread_view.update(cx, |tv, _cx| {
            tv.is_loading_contents = false;
        });
    });
}

/// Regression test: when the retained-thread hard cap is exceeded, the
/// backstop must evict the oldest EVICTABLE (idle) thread — never a
/// Generating one. Evicting a generating thread drops its
/// ConversationView, which cancels the watchdog and auto_prompt tasks
/// that are the only recovery paths for a wedged stream (issue 003).
#[gpui::test]
async fn test_hard_cap_evicts_idle_thread_not_generating(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    // Threads 1-5: opened, ended, parked idle in the background.
    let mut idle_thread_ids = Vec::new();
    for _ in 0..5 {
        let (session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
        park_idle_thread(&panel, &connection, &session_id, &mut cx);
        idle_thread_ids.push(thread_id);
    }

    // Threads 6-9: opened and left Generating in the background.
    let mut generating_thread_ids = Vec::new();
    for _ in 0..4 {
        let (_session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
        generating_thread_ids.push(thread_id);
    }

    // Retained = 5 idle + 4 generating = 9 threads (cap is 8); opening
    // the 10th moves thread 9 into retained and trips the hard cap. The idle
    // threads must be past the park grace (issue 147) to be evictable.
    cx.executor().advance_clock(RETAINED_THREAD_PARK_GRACE);
    let (_session_id_10, _thread_id_10) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.retained_threads.len(),
            MAX_RETAINED_THREADS,
            "the oldest idle thread should have been evicted to satisfy the cap"
        );
        assert!(
            !panel.retained_threads.contains_key(&idle_thread_ids[0]),
            "the oldest idle thread is the eviction victim"
        );
        for thread_id in &idle_thread_ids[1..] {
            assert!(
                panel.retained_threads.contains_key(thread_id),
                "remaining idle threads stay retained"
            );
        }
        for thread_id in &generating_thread_ids {
            assert!(
                panel.retained_threads.contains_key(thread_id),
                "generating threads must never be evicted by the hard cap"
            );
        }
    });
}

/// When every retained thread is busy, the hard-cap backstop must exceed
/// the cap rather than kill active work.
#[gpui::test]
async fn test_hard_cap_exceeds_cap_when_all_threads_busy(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    let mut thread_ids = Vec::new();
    for _ in 0..10 {
        let (_session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
        thread_ids.push(thread_id);
    }

    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.retained_threads.len(),
            MAX_RETAINED_THREADS + 1,
            "with no evictable thread the cap is exceeded, not enforced by killing work"
        );
        for thread_id in &thread_ids[..MAX_RETAINED_THREADS] {
            assert!(
                panel.retained_threads.contains_key(thread_id),
                "generating threads must survive the hard-cap backstop"
            );
        }
    });
}

/// Issue 147: the thread the user just left must survive the hard cap inside
/// the park grace window — the hard cap evicted the only idle row seconds
/// after its turn ended, and (on ACP v1) eviction closed the session, killing
/// the agent's background shells and subagents. Past the grace window the
/// oldest idle thread is evictable again.
#[gpui::test]
async fn test_hard_cap_keeps_freshly_parked_idle_threads_within_grace(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    let mut idle_thread_ids = Vec::new();
    for _ in 0..5 {
        let (session_id, thread_id) =
            open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
        park_idle_thread(&panel, &connection, &session_id, &mut cx);
        idle_thread_ids.push(thread_id);
    }
    for _ in 0..4 {
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    }
    // The 10th open parks the 9th thread: 5 idle (all inside the grace) + 4
    // generating = 9 retained, over the cap of 8.
    open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.retained_threads.len(),
            MAX_RETAINED_THREADS + 1,
            "freshly parked idle threads exceed the cap instead of being evicted"
        );
        for thread_id in &idle_thread_ids {
            assert!(panel.retained_threads.contains_key(thread_id));
        }
    });

    cx.executor().advance_clock(RETAINED_THREAD_PARK_GRACE);
    open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.retained_threads.len(),
            MAX_RETAINED_THREADS,
            "past the grace window the cap is enforced again"
        );
        assert!(
            !panel.retained_threads.contains_key(&idle_thread_ids[0]),
            "the oldest idle thread is evictable once its grace expires"
        );
    });
}

/// Issue 006 P2: the generating-thread count (the auto_prompt dispatch
/// cap's input) must span both the active view and retained threads.
#[gpui::test]
async fn test_generating_thread_count_mixed_states(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    // Thread A: open, then parked idle.
    let (session_a, _id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    park_idle_thread(&panel, &connection, &session_a, &mut cx);

    // Threads B and C: left Generating (B parks in retained_threads when
    // C opens and becomes active).
    let (_session_b, _id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    let (session_c, _id_c) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

    panel.read_with(&cx, |panel, cx| {
        assert_eq!(
            panel.generating_thread_count(cx, None),
            2,
            "generating threads must be counted across retained + active views"
        );
    });

    // Park the active thread; the count must drop to the retained one.
    park_idle_thread(&panel, &connection, &session_c, &mut cx);
    panel.read_with(&cx, |panel, cx| {
        assert_eq!(
            panel.generating_thread_count(cx, None),
            1,
            "only the retained generating thread remains"
        );
    });
}

/// Issue 006 P2: when the concurrent-stream cap is reached, a background
/// chain (focus_new_thread == false) must NOT create its continuation
/// thread — it queues and retries. Once a slot frees, the retry creates
/// the thread. The dispatching view itself is excluded from the count
/// (it is leased during dispatch and, in real flows, has just stopped).
#[gpui::test]
async fn test_stream_cap_defers_background_continuation_until_slot_frees(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    // Three generating threads: A and B park in retained_threads as C
    // opens and becomes active. Register the panel with the workspace so
    // dispatch's panel lookup resolves (setup_panel keeps it standalone;
    // production panels are registered at startup).
    let (session_a, _id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    // Stub threads are external agents, which the continuation cap never
    // prices (issue 138), so nothing parks A's stop any more: A must not
    // auto-continue, or ending its turn would not free the slot under test.
    disable_auto_prompt_on_active_thread(&panel, &mut cx);
    let (_session_b, _id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    let (session_c, _id_c) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);

    let active_view = panel.update(&mut cx, |panel, _cx| {
        panel
            .active_conversation_view()
            .expect("active view")
            .clone()
    });
    let workspace = active_view.read_with(&cx, |view, _| {
        view.workspace().upgrade().expect("workspace")
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });

    // Sanity: two streams counted (active C excluded from the cap budget).
    panel.read_with(&cx, |panel, cx| {
        assert_eq!(
            panel.generating_thread_count(cx, Some(active_view.entity_id())),
            2,
            "A and B must count against the cap; the leased dispatching view must not"
        );
    });

    let view_count_at_cap = panel.read_with(&cx, |panel, _cx| panel.conversation_views().len());
    assert_eq!(view_count_at_cap, 3);

    let action = auto_prompt::AutoPromptAction {
        from_session_id: session_c,
        from_title: None,
        next_prompt: "continue the work".to_string(),
        work_dirs: None,
        original_user_message: None,
        profile_id: None,
        actual_input_tokens: None,
        approximate_token_count: 0,
        last_assistant_message: None,
        force_new_thread: true,
        focus_new_thread: false,
    };

    // Dispatch from the active conversation view: at cap, this must
    // queue (no new thread, retry timer pending).
    active_view.update_in(&mut cx, |view, window, cx| {
        crate::auto_prompt::dispatch_action(action, view, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.conversation_views().len(),
            view_count_at_cap,
            "at cap the background continuation must be queued, not created"
        );
    });

    // Free a slot: end the retained thread A's turn.
    cx.update(|_, _cx| {
        connection.end_turn(session_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    panel.read_with(&cx, |panel, cx| {
        assert_eq!(
            panel.generating_thread_count(cx, Some(active_view.entity_id())),
            1,
            "ending the retained thread's turn must free a stream slot"
        );
    });

    // Advance past the retry delay; the queued dispatch must now create
    // the continuation thread.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(5_000));
    cx.run_until_parked();

    panel.read_with(&cx, |panel, _cx| {
        assert_eq!(
            panel.conversation_views().len(),
            view_count_at_cap + 1,
            "queued continuation must be created once a stream slot frees"
        );
    });
}

/// Issue 106: the auto-prompt toggle is a per-thread choice. Toggling OFF on
/// a thread records the choice against that session (not just the live view
/// entity), and the record survives navigating away — including when the
/// idle view is evicted under the retention cap, which is the path that used
/// to reset the toggle to ON: a recreated view resolves the thread's own
/// last choice from this map instead of defaulting to ON
/// (`resolve_auto_prompt_fallback`).
#[gpui::test]
async fn test_toggle_off_is_recorded_per_thread_and_survives_navigation(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());

    let (session_a, _thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    cx.update(|_, _cx| {
        connection.end_turn(session_a.clone(), acp::StopReason::EndTurn);
    });
    cx.run_until_parked();

    // The toggle handler resolves the panel through the workspace.
    let active_view = panel.update(&mut cx, |panel, _cx| {
        panel
            .active_conversation_view()
            .expect("active view")
            .clone()
    });
    let workspace = active_view.read_with(&cx, |view, _| {
        view.workspace().upgrade().expect("workspace")
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    let toggle_on = active_view.read_with(&cx, |view, cx| {
        view.root_thread_view()
            .expect("thread view")
            .read(cx)
            .fork
            .auto_prompt_enabled
    });
    assert!(
        toggle_on,
        "sanity: a fresh thread starts with the toggle on"
    );

    // Toggle OFF on thread A (currently active).
    workspace.update_in(&mut cx, |_workspace, window, cx| {
        window.dispatch_action(crate::auto_prompt::ToggleAutoPrompt.boxed_clone(), cx);
    });
    cx.run_until_parked();
    panel.read_with(&cx, |panel, cx| {
        let view = panel.active_conversation_view().expect("active view");
        let tv = view.read(cx).root_thread_view().expect("thread view");
        assert!(
            !tv.read(cx).fork.auto_prompt_enabled,
            "the toggle must turn the active thread's auto-prompt off"
        );
        assert_eq!(
            panel.per_thread_auto_prompt(&session_a),
            Some(false),
            "the choice must be recorded for this session, not just the view"
        );
    });

    // Navigate away and evict the idle view: the recorded choice must
    // outlive the view entity — it is what the recreated view resolves.
    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });
    let (_session_b, _thread_id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    cx.run_until_parked();
    panel.update(&mut cx, |panel, cx| panel.cleanup_retained_threads(cx));
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(&cx, |panel, _| panel.conversation_views().len()),
        1,
        "the setup: A's view must actually be evicted for recreation to resolve the record"
    );
    assert_eq!(
        panel.read_with(&cx, |panel, _| panel.per_thread_auto_prompt(&session_a)),
        Some(false),
        "the per-thread choice must survive the view's eviction"
    );
}

/// Issue 106: the resolution order for a recreated view — the thread's own
/// last choice wins over the panel default; with neither, a view starts on.
#[test]
fn resolve_auto_prompt_fallback_prefers_the_thread_choice() {
    use crate::conversation_view::resolve_auto_prompt_fallback;
    assert!(!resolve_auto_prompt_fallback(Some(false), Some(true)));
    assert!(resolve_auto_prompt_fallback(Some(true), Some(false)));
    assert!(!resolve_auto_prompt_fallback(None, Some(false)));
    assert!(resolve_auto_prompt_fallback(None, Some(true)));
    assert!(resolve_auto_prompt_fallback(None, None));
}

fn mail_snapshot(session: &str, generating: bool) -> agent::MailSessionSnapshot {
    agent::MailSessionSnapshot {
        session_id: acp_v2::SessionId::new(session),
        inbox: format!("zed-{session}"),
        title: None,
        title_generating: false,
        generating,
        unconfirmed: false,
        turn_failed: false,
        waiting_for_mail: false,
        background_work: 0,
        background_work_summary: None,
        terminal_wait_stopped: false,
    }
}

/// i118 gap 7: only a mail-driven session that is mid-turn and owned by no
/// panel view needs a background view; an idle one has no stop coming, and
/// a viewed one already reaches auto_prompt through its view.
#[test]
fn test_unhosted_mail_sessions_selects_generating_view_less_sessions() {
    let sessions = [
        mail_snapshot("viewed-busy", true),
        mail_snapshot("viewless-busy", true),
        mail_snapshot("viewless-idle", false),
    ];
    let viewed = [acp_v2::SessionId::new("viewed-busy")]
        .into_iter()
        .collect::<collections::HashSet<_>>();
    assert_eq!(
        crate::agent_panel::fork::unhosted_mail_sessions(sessions.iter(), &viewed),
        vec![acp_v2::SessionId::new("viewless-busy")]
    );
}

/// i118: a view whose fork waits behind the stream cap must survive idle
/// cleanup — evicting it drops the queued fork's source view and the chain.
#[gpui::test]
async fn test_fork_queued_thread_not_cleaned_up(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;

    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    let (_session_id_a, thread_id_a) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    let session_id_a = active_session_id(&panel, &cx);
    cx.update(|_, _cx| connection.end_turn(session_id_a.clone(), acp::StopReason::EndTurn));
    cx.run_until_parked();

    let (_session_id_b, thread_id_b) =
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    let session_id_b = active_session_id(&panel, &cx);
    cx.update(|_, _cx| connection.end_turn(session_id_b.clone(), acp::StopReason::EndTurn));
    cx.run_until_parked();

    let set_state = |panel: &mut AgentPanel,
                     thread_id: Option<ThreadId>,
                     state: crate::auto_prompt::AutoPromptState,
                     cx: &mut Context<AgentPanel>| {
        let view = match thread_id {
            Some(thread_id) => panel
                .retained_threads
                .get(&thread_id)
                .expect("thread B retained")
                .clone(),
            None => panel
                .active_conversation_view()
                .expect("thread B active")
                .clone(),
        };
        let thread_view = view
            .read(cx)
            .root_thread_view()
            .expect("thread B connected");
        thread_view.update(cx, |tv, _cx| {
            tv.fork._auto_prompt_task = None;
            tv.is_loading_contents = false;
            tv.fork.auto_prompt_state = state;
        });
    };
    panel.update(&mut cx, |panel, cx| {
        set_state(
            panel,
            None,
            crate::auto_prompt::AutoPromptState::ForkQueued {
                generating: 5,
                cap: 2,
                deferral: 1,
            },
            cx,
        )
    });

    cx.update(|_, cx| {
        AgentSettings::override_global(
            AgentSettings {
                max_idle_retained_threads: 0,
                ..AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });
    panel.update_in(&mut cx, |panel, window, cx| {
        panel.load_agent_thread(
            crate::Agent::NativeAgent,
            thread_id_a,
            None,
            None,
            true,
            AgentThreadSource::Sidebar,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    panel.update(&mut cx, |panel, cx| panel.cleanup_retained_threads(cx));
    panel.read_with(&cx, |panel, _cx| {
        assert!(
            panel.retained_threads.contains_key(&thread_id_b),
            "a thread with a stream-cap-queued fork must survive cleanup"
        );
    });

    panel.update(&mut cx, |panel, cx| {
        set_state(
            panel,
            Some(thread_id_b),
            crate::auto_prompt::AutoPromptState::Idle,
            cx,
        );
        panel.cleanup_retained_threads(cx);
    });
    panel.read_with(&cx, |panel, _cx| {
        assert!(
            !panel.retained_threads.contains_key(&thread_id_b),
            "once the fork is gone, the idle thread is cleanable again"
        );
    });
}

/// Issue 138: the continuation cap prices only Zed-native top-level threads.
/// Generating external (stub ACP) threads are seen by the census but never
/// occupy a cap slot, so a reviewer fleet cannot stand a box down.
#[gpui::test]
async fn test_continuation_census_never_prices_external_threads(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id("loadable-stub".into())
        .with_telemetry_id("loadable-stub".into());
    for _ in 0..3 {
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    }

    panel.read_with(&cx, |panel, cx| {
        let seen = panel.continuation_census(cx, None, 1);
        assert_eq!(seen.len(), 3, "the census still sees every armed thread");
        // Keep the live ACP applicant while filling the other three slots.
        let applicant = seen[0].class;
        let mut native = seen.clone();
        for thread in &mut native {
            thread.class = agent_mail::census::PriceClass::Priced;
        }
        let full = agent_mail::census::Census::new(native, 3, 0);
        assert!(full.lane_at_cap(agent_mail::census::Provider::Glm));
        assert!(!full.blocks_continuation(applicant));

        let census = agent_mail::census::Census::new(seen, 3, 0);
        assert_eq!(census.active_count(), 0);
        assert_eq!(census.excluded_external, 3);
        assert!(!census.lane_at_cap(agent_mail::census::Provider::Glm));
        assert!(
            census
                .provenance_line()
                .ends_with("(+3 external not priced)")
        );
    });
}

/// Issue 144: a verdict reviewer session declared through
/// `acp_thread::verdict` is classed `Verdict` — listed, never priced — even
/// on a Codex connection whose other threads fill the Codex lane.
#[gpui::test]
async fn test_continuation_census_never_prices_a_declared_verdict_session(cx: &mut TestAppContext) {
    use agent_mail::census::{Census, LaneCaps, PriceClass, Provider};
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id(agent_servers::CODEX_ID.into())
        .with_telemetry_id("codex-stub".into());
    for _ in 0..3 {
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    }
    let reviewer = panel.read_with(&cx, |panel, cx| {
        panel.continuation_census(cx, None, 1)[0].session.clone()
    });
    let reviewer = agent_client_protocol::schema::v2::SessionId::new(reviewer);
    acp_thread::verdict::register(&reviewer);

    panel.read_with(&cx, |panel, cx| {
        let seen = panel.continuation_census(cx, None, 1);
        assert_eq!(seen.len(), 3, "the verdict session stays listed");
        let caps = LaneCaps {
            codex: 2,
            claude: 2,
            glm: 2,
        };
        let census = Census::new_with_caps(seen, 2, caps, 0);
        assert_eq!(census.excluded_verdict, 1);
        assert_eq!(census.lane_active(Provider::Codex), 2);
        assert!(census.blocks_continuation(PriceClass::Codex));
        assert!(!census.blocks_continuation(PriceClass::Verdict));
    });
    acp_thread::verdict::complete(&reviewer);
}

/// Issue 143: Codex threads are priced in their own lane, so three of them
/// fill the Codex lane without walling a GLM or Claude applicant.
#[gpui::test]
async fn test_continuation_census_prices_codex_in_its_own_lane(cx: &mut TestAppContext) {
    use agent_mail::census::{Census, PriceClass, Provider};
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .with_agent_id(agent_servers::CODEX_ID.into())
        .with_telemetry_id("codex-stub".into());
    for _ in 0..3 {
        open_generating_thread_with_loadable_connection(&panel, &connection, &mut cx);
    }

    panel.read_with(&cx, |panel, cx| {
        let seen = panel.continuation_census(cx, None, 1);
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|thread| thread.class == PriceClass::Codex));
        let census = Census::new(seen, 3, 0);
        assert_eq!(census.lane_active(Provider::Codex), 3);
        assert!(census.blocks_continuation(PriceClass::Codex));
        assert!(!census.blocks_continuation(PriceClass::Priced));
        assert!(!census.blocks_continuation(PriceClass::Claude));
        assert!(!census.all_lanes_at_cap());
    });
}
