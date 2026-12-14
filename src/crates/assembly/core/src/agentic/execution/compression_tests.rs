use super::*;
use crate::agentic::events::EventQueueConfig;
use crate::agentic::execution::round_executor::tests::{
    retry_test_success, test_round_executor, RetryTestServer,
};
use crate::agentic::persistence::PersistenceManager;
use crate::agentic::session::{SessionContextStore, SessionManagerConfig};

pub(super) fn engine() -> (tempfile::TempDir, ExecutionEngine) {
    let temp = tempfile::Builder::new()
        .prefix("compression-")
        .tempdir()
        .unwrap();
    // The temp root doubles as the session workspace; sessions only exist
    // inside registered workspaces, so register it like a host-opened folder.
    crate::service::workspace::legacy_compat::register_local_fixture_blocking(temp.path());
    let manager = SessionManager::new(
        Arc::new(SessionContextStore::new()),
        Arc::new(
            PersistenceManager::new(Arc::new(
                crate::infrastructure::PathManager::with_user_root_for_tests(temp.path().into()),
            ))
            .unwrap(),
        ),
        SessionManagerConfig {
            enable_persistence: false,
            ..Default::default()
        },
    );
    (
        temp,
        ExecutionEngine::new(
            Arc::new(test_round_executor()),
            Arc::new(EventQueue::new(EventQueueConfig::default())),
            Arc::new(manager),
            Arc::new(ContextCompressor::new()),
            ExecutionEngineConfig::default(),
        ),
    )
}

fn messages() -> Vec<Message> {
    let mut messages = vec![Message::system("system".into())];
    for index in 0..8 {
        messages.push(Message::user(format!(
            "Request {index}: {}",
            "old context ".repeat(4_000)
        )));
        messages.push(Message::assistant(format!(
            "Answer {index}: {}",
            "earlier work ".repeat(4_000)
        )));
    }
    messages
}

fn overflow() -> (u16, String) {
    (
        400,
        serde_json::json!({"error": {
            "code": "context_length_exceeded", "message": "context length exceeded"
        }})
        .to_string(),
    )
}

fn prefetch_job(
    engine: &ExecutionEngine,
    server: &RetryTestServer,
    messages: &[Message],
    recent: usize,
) -> CompressionJob {
    CompressionJob::new(
        engine.context_compressor.clone(),
        "session",
        128_000,
        recent,
        CompressionModelSummaryInput {
            ai_client: server.client(),
            model_request_context: &ModelRequestContext::default(),
            runtime_messages: messages,
            dialog_turn_id: "turn",
            workspace: None,
            workspace_services: None,
            tool_definitions: &None,
            prepended_prompt_reminders: &PrependedPromptReminders::default(),
            primary_supports_image_understanding: false,
            trace_config: None,
        },
    )
}

async fn prefetch_session(
    engine: &ExecutionEngine,
    path: &std::path::Path,
    messages: &[Message],
) -> String {
    let session = engine
        .session_manager
        .create_session(
            "prefetch test".into(),
            "Standard".into(),
            crate::agentic::core::SessionConfig {
                tool_presentation_mode: Default::default(),
                workspace_path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    engine
        .session_manager
        .replace_context_messages(&session.session_id, messages.to_vec())
        .await;
    session.session_id
}

async fn apply_prefetch(
    engine: &ExecutionEngine,
    session: &str,
    server: &RetryTestServer,
    messages: &[Message],
    prefetch: Option<PrefetchedCompression>,
) -> OpenBitFunResult<Option<(usize, Vec<Message>)>> {
    let pressure = ExecutionEngine::estimate_auto_compression_pressure(
        messages,
        None,
        CompressionTriggerBudget::for_model(128_000, None),
        0,
    );
    engine
        .compress_messages(
            session,
            "turn",
            "auto",
            messages.to_vec(),
            pressure,
            server.client(),
            &ModelRequestContext::default(),
            &None,
            messages[0].clone(),
            &PrependedPromptReminders::default(),
            false,
            None,
            None,
            prefetch,
        )
        .await
        .map(|result| match result {
            AutoCompressionOutcome::Applied(tokens, messages) => Some((tokens, messages)),
            AutoCompressionOutcome::NoGain(_) => None,
        })
}

#[tokio::test]
async fn compression_summary_projects_images_using_the_full_conversation() {
    use crate::agentic::core::{ToolCall, ToolResult};
    use crate::util::types::ToolImageAttachment;

    let (_temp, engine) = engine();
    let image = crate::agentic::image_analysis::attachments::test_image();
    let url = image.data_url.unwrap();
    let call = ToolCall {
        tool_id: "read".into(),
        tool_name: "view_image".into(),
        arguments: serde_json::json!({"path": "screenshot.png"}),
        raw_arguments: None,
        is_error: false,
        parse_error: None,
        recovered_from_truncation: false,
        repair_kind: Default::default(),
    };
    let result = Message::tool_result(ToolResult {
        tool_id: call.tool_id.clone(),
        tool_name: call.tool_name.clone(),
        effective_tool_name: None,
        result: serde_json::json!({"path": "screenshot.png"}),
        result_for_assistant: None,
        is_error: false,
        duration_ms: None,
        image_attachments: Some(vec![ToolImageAttachment {
            mime_type: image.mime_type,
            data_base64: url.split_once(',').unwrap().1.into(),
        }]),
    });
    let messages = [
        Message::user("Inspect the screenshot".into()),
        Message::assistant_with_tools(String::new(), vec![call]),
        result,
        Message::assistant("The screenshot shows a blue icon".into()),
    ]
    .map(|message| message.with_turn_id("turn".into()));
    let observed_answer_tokens = messages[3].estimate_tokens_with_reasoning(true);
    for (history, recent_tokens, pending) in [
        (&messages[..], observed_answer_tokens, false),
        (&messages[..3], 0, true),
    ] {
        let server = RetryTestServer::new(vec![retry_test_success()]);
        let job = CompressionJob::new(
            engine.context_compressor.clone(),
            "session",
            128_000,
            recent_tokens,
            CompressionModelSummaryInput {
                ai_client: server.client(),
                model_request_context: &ModelRequestContext::default(),
                runtime_messages: history,
                dialog_turn_id: "turn",
                workspace: None,
                workspace_services: None,
                tool_definitions: &None,
                prepended_prompt_reminders: &PrependedPromptReminders::default(),
                primary_supports_image_understanding: true,
                trace_config: None,
            },
        );
        let candidate = job.run_manual().await.unwrap();
        assert_eq!(
            candidate.plan.summary_messages.last().unwrap().id,
            messages[2].id
        );
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let wire = requests[0]["messages"].to_string();
        assert_eq!(wire.contains(&url), pending);
        assert_eq!(wire.contains("Earlier image pixels omitted"), !pending);
    }

    let tail_tokens = messages[1..]
        .iter()
        .map(|message| message.estimate_non_image_tokens_with_reasoning(true))
        .sum();
    let plan = engine
        .context_compressor
        .plan_compression_for_turn("session", "turn", &messages, 128_000, tail_tokens)
        .unwrap()
        .unwrap();
    assert_eq!(plan.recent_tail_messages.len(), 3);
    assert_eq!(plan.recent_tail_tokens, tail_tokens);
}

#[tokio::test]
async fn compression_skips_retained_history_and_reconsiders_after_large_tool_result() {
    use crate::agentic::core::{ToolCall, ToolResult};

    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let mut messages = vec![Message::system("system".into()), Message::user("Hi".into())];
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let work = prefetch_job(&engine, &server, &messages, 0)
        .spawn_prefetch(&CancellationToken::new(), None);
    assert!(
        apply_prefetch(&engine, &session, &server, &messages, Some(work))
            .await
            .unwrap()
            .is_none()
    );
    assert!(server.requests.lock().unwrap().is_empty());

    let budget = CompressionTriggerBudget::for_model(128_000, None);
    let pressure = ExecutionEngine::estimate_auto_compression_pressure(&messages, None, budget, 0);
    let rejected = NoGainHistory::new(&messages, "model", pressure);
    assert!(rejected.matches(&messages, "model", pressure));
    assert!(!rejected.matches(&messages, "other-model", pressure));
    let smaller_budget = CompressionTriggerBudget::for_model(32_000, None);
    let changed =
        ExecutionEngine::estimate_auto_compression_pressure(&messages, None, smaller_budget, 0);
    assert!(!rejected.matches(&messages, "model", changed));

    let call = ToolCall {
        tool_id: "read".into(),
        tool_name: "Read".into(),
        arguments: serde_json::json!({"path": "log"}),
        raw_arguments: None,
        is_error: false,
        parse_error: None,
        recovered_from_truncation: false,
        repair_kind: Default::default(),
    };
    let result = ToolResult {
        tool_id: call.tool_id.clone(),
        tool_name: call.tool_name.clone(),
        effective_tool_name: None,
        result: serde_json::json!({"output": "long log entry ".repeat(10_000)}),
        result_for_assistant: None,
        is_error: false,
        duration_ms: None,
        image_attachments: None,
    };
    for message in [
        Message::assistant_with_tools(String::new(), vec![call]),
        Message::tool_result(result),
    ] {
        engine
            .session_manager
            .add_message(&session, message.clone())
            .await
            .unwrap();
        messages.push(message);
    }
    let changed = ExecutionEngine::estimate_auto_compression_pressure(&messages, None, budget, 0);
    assert!(!rejected.matches(&messages, "model", changed));
    let (tokens, _) = apply_prefetch(&engine, &session, &server, &messages, None)
        .await
        .unwrap()
        .unwrap();
    assert!(tokens < changed.total_tokens);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compression_discards_oversized_summary_without_changing_session() {
    for use_prefetch in [false, true] {
        let (temp, engine) = engine();
        let (status, response) = retry_test_success();
        let server = RetryTestServer::new(vec![(
            status,
            response.replace("Recovered", &"verbose summary ".repeat(1_000)),
        )]);
        let messages = vec![
            Message::system("system".into()),
            Message::assistant("earlier work ".repeat(300)),
        ];
        let session = prefetch_session(&engine, temp.path(), &messages).await;
        let before = serde_json::to_value(&messages).unwrap();
        let work = use_prefetch.then(|| {
            prefetch_job(&engine, &server, &messages, 0)
                .spawn_prefetch(&CancellationToken::new(), None)
        });
        assert!(apply_prefetch(&engine, &session, &server, &messages, work)
            .await
            .unwrap()
            .is_none());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        let stored = engine
            .session_manager
            .get_context_messages(&session)
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(stored).unwrap(), before);
        assert_eq!(
            engine
                .session_manager
                .get_session(&session)
                .unwrap()
                .compression_state
                .compression_count,
            0
        );
        let events = engine.event_queue.dequeue_batch(100).await;
        assert!(events.iter().any(|event| matches!(
            event.event, AgenticEvent::ContextCompressionCompleted {
                applied: false, has_summary: false, compression_count: 0, tokens_before, tokens_after, ..
            } if tokens_before == tokens_after
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event.event, AgenticEvent::ContextCompressionFailed { .. })));
    }
}

#[test]
fn compression_fixed_cost_diagnostic_allows_the_safety_margin() {
    let budget = CompressionTriggerBudget::for_model(128_000, Some(32_000));
    let pressure =
        |fixed| ExecutionEngine::estimate_auto_compression_pressure(&[], None, budget, fixed);
    assert!(pressure(95_999).check_fixed_input_fits().is_ok());
    let error = pressure(96_001)
        .check_fixed_input_fits()
        .unwrap_err()
        .to_string();
    assert!(error.contains("prepended_reminder_tokens=96001"));
    assert!(error.contains("available_input_tokens=96000"));
}

#[tokio::test]
async fn compression_prefetch_starts_at_zero_and_replans_with_fresh_tail() {
    let (_temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let messages = messages();
    let zero = prefetch_job(&engine, &server, &messages, 0)
        .run_automatic(None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(zero.plan.recent_target_tokens, 0);
    assert!(zero.plan.recent_tail_messages.is_empty());
    assert_eq!(zero.plan.summary_messages.len(), messages.len() - 1);
    let server = RetryTestServer::new(vec![overflow(), retry_test_success()]);
    let replanned = prefetch_job(&engine, &server, &messages, 0)
        .run_automatic(None)
        .await
        .unwrap()
        .unwrap();
    assert!(replanned.plan.recent_target_tokens >= 10_000);
    assert!(replanned.plan.cutoff_message_index < zero.plan.cutoff_message_index);
    let new = Message::assistant("New evidence during prefetch".into());
    let mut latest = messages.clone();
    latest.push(new.clone());
    let plan = engine
        .context_compressor
        .rebase_plan(replanned.plan.clone(), &latest, "turn")
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.recent_tail_messages.len(),
        replanned.plan.recent_tail_messages.len() + 1
    );
    assert_eq!(plan.recent_tail_messages.last().unwrap().id, new.id);
}

#[tokio::test]
async fn compression_prefetch_ready_is_silent_and_reused_with_new_tail() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let mut messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    engine.event_queue.dequeue_batch(100).await;
    let job = prefetch_job(&engine, &server, &messages, 0);
    let (published, barrier) = tokio::sync::oneshot::channel();
    let work = job.spawn_prefetch_with(&CancellationToken::new(), |job| async move {
        let result = job.run_automatic(None).await;
        let _ = published.send(());
        result
    });
    barrier.await.unwrap();
    assert!(engine.event_queue.dequeue_batch(100).await.is_empty());
    assert_eq!(
        engine
            .session_manager
            .get_session(&session)
            .unwrap()
            .compression_state
            .compression_count,
        0
    );
    let new = Message::assistant("New evidence during prefetch".into());
    // Bookkeeping changes keep identity and must not invalidate the candidate.
    messages[1].metadata.tokens = Some(99);
    messages[1].timestamp = std::time::UNIX_EPOCH;
    messages.push(new.clone());
    engine
        .session_manager
        .add_message(&session, new.clone())
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        apply_prefetch(&engine, &session, &server, &messages, Some(work)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(result.1.iter().any(|message| message.id == new.id));
    assert_eq!(
        server.requests.lock().unwrap().len(),
        1,
        "ready candidate must not send another request"
    );
    let events = engine.event_queue.dequeue_batch(100).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.event, AgenticEvent::ContextCompressionStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event.event,
                AgenticEvent::ContextCompressionCompleted { applied: true, .. }
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn compression_prefetch_completed_failure_starts_new_blocking_request() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let (published, barrier) = tokio::sync::oneshot::channel();
    let work = prefetch_job(&engine, &server, &messages, 0).spawn_prefetch_with(
        &CancellationToken::new(),
        |_| async {
            let _ = published.send(());
            Err(OpenBitFunError::AIClient("Speculative failure".into()))
        },
    );
    barrier.await.unwrap();
    apply_prefetch(&engine, &session, &server, &messages, Some(work))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[test]
fn compression_commit_id_prefix_accepts_bookkeeping_and_rejects_replacement() {
    let snapshot = vec![
        Message::user("first".into()),
        Message::assistant("second".into()),
    ];
    let extra = Message::assistant("new tail".into());
    let mut latest = snapshot.clone();
    latest[0].metadata.tokens = Some(7);
    latest[0].timestamp = std::time::UNIX_EPOCH;
    latest.push(extra.clone());
    let mut runtime = snapshot.clone();
    runtime.push(extra.clone());
    let merged = compression_job::merge_latest_context(&runtime, &snapshot, &latest).unwrap();
    assert_eq!(
        merged.len(),
        3,
        "tail already present in runtime must not be duplicated"
    );
    assert_eq!(merged[2].id, extra.id);
    assert!(compression_job::merge_latest_context(&runtime, &snapshot, &latest[..1]).is_err());
    latest.swap(0, 1);
    assert!(compression_job::merge_latest_context(&runtime, &snapshot, &latest).is_err());
    latest.swap(0, 1);
    latest[0] = Message::user("first".into());
    assert_ne!(
        latest[0].id, snapshot[0].id,
        "even same-text replacements have new identity"
    );
    assert!(compression_job::merge_latest_context(&runtime, &snapshot, &latest).is_err());
}

#[tokio::test]
async fn compression_prefetch_oversized_latest_tail_starts_fresh_blocking_plan() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let mut messages = messages();
    let job = prefetch_job(&engine, &server, &messages, 0);
    let (published, barrier) = tokio::sync::oneshot::channel();
    let work = job.spawn_prefetch_with(&CancellationToken::new(), |job| async move {
        let result = job.run_automatic(None).await;
        let _ = published.send(());
        result
    });
    barrier.await.unwrap();
    messages.push(Message::assistant(
        "New large tool evidence ".repeat(100_000),
    ));
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let (_, result) = apply_prefetch(&engine, &session, &server, &messages, Some(work))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert!(result
        .iter()
        .any(|message| message.content.to_string().contains("Recovered")));
}

#[tokio::test]
async fn compression_prefetch_invalid_running_task_is_discarded_without_waiting() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let mut messages = messages();
    let work = prefetch_job(&engine, &server, &messages, 0)
        .spawn_prefetch_with(&CancellationToken::new(), |_| std::future::pending());
    messages[1] = Message::user("Rewritten history".into());
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        apply_prefetch(&engine, &session, &server, &messages, Some(work)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compression_prefetch_cancelled_owner_never_falls_back() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let token = engine.round_executor.ensure_cancel_token("turn");
    let work = prefetch_job(&engine, &server, &messages, 0).spawn_prefetch(&token, None);
    token.cancel();
    let error = apply_prefetch(&engine, &session, &server, &messages, Some(work))
        .await
        .unwrap_err();
    assert!(matches!(error, OpenBitFunError::Cancelled(_)));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn compression_prefetch_claimed_failure_ends_turn_without_new_request() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let (release, barrier) = tokio::sync::oneshot::channel();
    let work = prefetch_job(&engine, &server, &messages, 0).spawn_prefetch_with(
        &CancellationToken::new(),
        |_| async {
            barrier.await.unwrap();
            Err(OpenBitFunError::AIClient("Claimed failure".into()))
        },
    );
    let release_after_started = async {
        loop {
            if engine
                .event_queue
                .dequeue_batch(100)
                .await
                .iter()
                .any(|event| matches!(event.event, AgenticEvent::ContextCompressionStarted { .. }))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        release.send(()).unwrap();
    };
    let (result, _) = tokio::join!(
        apply_prefetch(&engine, &session, &server, &messages, Some(work)),
        release_after_started
    );
    assert!(result.unwrap_err().to_string().contains("Claimed failure"));
    assert!(server.requests.lock().unwrap().is_empty());
    assert_eq!(
        engine
            .session_manager
            .get_session(&session)
            .unwrap()
            .compression_state
            .compression_count,
        0
    );
}

#[tokio::test]
async fn compression_prefetch_commit_includes_append_during_formal_wait() {
    let (temp, engine) = engine();
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;
    let candidate = prefetch_job(&engine, &server, &messages, 0)
        .run_automatic(None)
        .await
        .unwrap();
    engine.event_queue.dequeue_batch(100).await;
    let new = Message::assistant("Appended after formal snapshot".into());
    let (release, barrier) = tokio::sync::oneshot::channel();
    let work = prefetch_job(&engine, &server, &messages, 0).spawn_prefetch_with(
        &CancellationToken::new(),
        |_| async {
            barrier.await.unwrap();
            Ok(candidate)
        },
    );
    let append = async {
        loop {
            if engine
                .event_queue
                .dequeue_batch(100)
                .await
                .iter()
                .any(|event| matches!(event.event, AgenticEvent::ContextCompressionStarted { .. }))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        engine
            .session_manager
            .add_message(&session, new.clone())
            .await
            .unwrap();
        release.send(()).unwrap();
    };
    let (result, _) = tokio::join!(
        apply_prefetch(&engine, &session, &server, &messages, Some(work)),
        append
    );
    let (_, result) = result.unwrap().unwrap();
    assert!(result.iter().any(|message| message.id == new.id));
    let stored = engine
        .session_manager
        .get_context_messages(&session)
        .await
        .unwrap();
    assert!(stored.iter().any(|message| message.id == new.id));
    let mut latest = messages;
    latest.push(new);
    let latest_tokens = ExecutionEngine::estimate_request_tokens_internal(&latest, None);
    let candidate_tokens = ExecutionEngine::estimate_request_tokens_internal(&result, None);
    let events = engine.event_queue.dequeue_batch(100).await;
    assert!(events.iter().any(|event| matches!(
        event.event, AgenticEvent::ContextCompressionCompleted {
            applied: true, tokens_before, tokens_after, ..
        } if tokens_before == latest_tokens && tokens_after == candidate_tokens && tokens_after < tokens_before
    )));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn compression_overflow_replans_with_smaller_input() {
    let (_temp, engine) = engine();
    let server = RetryTestServer::new(vec![overflow(), retry_test_success()]);
    let result = engine
        .build_planned_compression_result(
            "session",
            "turn",
            &messages(),
            128_000,
            None,
            server.client(),
            &ModelRequestContext::default(),
            &None,
            &PrependedPromptReminders::default(),
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(result
        .messages
        .iter()
        .any(|message| message.content.to_string().contains("Recovered")));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["messages"].as_array().unwrap().len()
            < requests[0]["messages"].as_array().unwrap().len()
    );
}

#[tokio::test]
async fn compression_overflow_exhausts_four_plans_without_local_summary() {
    let (_temp, engine) = engine();
    let server = RetryTestServer::new(vec![overflow()]);
    let error = engine
        .build_planned_compression_result(
            "session",
            "turn",
            &messages(),
            128_000,
            None,
            server.client(),
            &ModelRequestContext::default(),
            &None,
            &PrependedPromptReminders::default(),
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("plan 4"), "{error}");
    assert_eq!(server.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn compression_failure_preserves_context_and_success_count() {
    let (_temp, engine) = engine();
    let session = engine
        .session_manager
        .create_session(
            "compression test".into(),
            "Standard".into(),
            crate::agentic::core::SessionConfig {
                tool_presentation_mode: Default::default(),
                workspace_path: Some(_temp.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let messages = messages();
    engine
        .session_manager
        .replace_context_messages(&session.session_id, messages.clone())
        .await;
    let before = serde_json::to_value(
        engine
            .session_manager
            .get_context_messages(&session.session_id)
            .await
            .unwrap(),
    )
    .unwrap();
    let before_state = serde_json::to_value(
        engine
            .session_manager
            .get_session(&session.session_id)
            .unwrap()
            .compression_state,
    )
    .unwrap();
    let server = RetryTestServer::new(vec![(
        401,
        serde_json::json!({
            "error": {"code": "invalid_api_key", "message": "invalid api key"}
        })
        .to_string(),
    )]);
    let pressure = ExecutionEngine::estimate_auto_compression_pressure(
        &messages,
        None,
        CompressionTriggerBudget::for_model(128_000, None),
        0,
    );
    let error = engine
        .compress_messages(
            &session.session_id,
            "turn",
            "auto",
            messages,
            pressure,
            server.client(),
            &ModelRequestContext::default(),
            &None,
            Message::system("system".into()),
            &PrependedPromptReminders::default(),
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("plan 1"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(
        before,
        serde_json::to_value(
            engine
                .session_manager
                .get_context_messages(&session.session_id)
                .await
                .unwrap()
        )
        .unwrap()
    );
    assert_eq!(
        before_state,
        serde_json::to_value(
            engine
                .session_manager
                .get_session(&session.session_id)
                .unwrap()
                .compression_state
        )
        .unwrap()
    );
    let events = engine.event_queue.dequeue_batch(20).await;
    assert!(events
        .iter()
        .any(|event| matches!(event.event, AgenticEvent::ContextCompressionFailed { .. })));
    assert!(!events.iter().any(|event| matches!(
        event.event,
        AgenticEvent::ContextCompressionCompleted { .. }
    )));
}

/// Blocks the regression where the **automatic** compression commit forgets to reset the Session's
/// delivered rules projection.
///
/// The manual compaction path tells the projection to rebuild at the front; the automatic one used
/// to keep the tail the discarded context carried, so the next assembly appended to it and new
/// rules were silently dropped once the projected bound was reached. This drives the real lifecycle
/// auto path through [`apply_prefetch`] to its `Applied` arm and then asks the real prompt assembly
/// what the Session's next turn carries: a rebuild of the *currently effective* set, not an append
/// over the summary.
#[cfg(all(
    feature = "workspace-intelligence-host",
    feature = "agent-runtime",
    feature = "test-support"
))]
#[tokio::test]
async fn an_automatic_compaction_resets_the_delivered_rules_projection() {
    use crate::service::workspace_intelligence::host_fixture::{
        enable_workspace, seed_local_workspace, test_path_manager,
    };
    use crate::service::workspace_intelligence::policy::CONTROL_SCHEMA_VERSION;
    use crate::service::workspace_intelligence::rules_injection;
    use crate::service::workspace_intelligence::rules_projection::{
        NOTHING_TO_APPEND_CODE, PROJECTION_COMPLETE_CODE, RULES_SECTION_TITLE,
    };
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::{
        decide_candidate, record_pending_candidates, CandidateDecision, CandidateProvenance,
        PendingCandidate,
    };
    use openbitfun_services_core::workspace_intelligence_store::{
        ControlFieldUpdate, ControlGenerationExpectation, WorkspaceIntelligenceControlPatch,
        WorkspaceIntelligenceStore,
    };

    const WORKSPACE: &str = "workspace-compression";
    const CORE: &str = "## System\n\nYou are OpenBitFun.\n";

    let (temp, engine) = engine();
    let user_root = temp.path().join("rules");
    std::fs::create_dir_all(&user_root).unwrap();
    let paths = test_path_manager(&user_root);
    seed_local_workspace(&paths, WORKSPACE, &temp.path().join("rules-workspace"))
        .await
        .expect("one local workspace");
    enable_workspace(&paths, WORKSPACE)
        .await
        .expect("the scope enables");
    // Only an `Intelligent` scope injects anything, and it becomes one by naming an explicit model.
    let scope = crate::service::workspace_intelligence::scoped_read_io::resolve_scope_handle(
        &paths, WORKSPACE,
    )
    .await
    .expect("the scope resolves")
    .1
    .as_str()
    .to_owned();
    let control = WorkspaceIntelligenceStore::new(
        paths.workspace_intelligence_control_dir(),
        vec![CONTROL_SCHEMA_VERSION],
    );
    let generation = control
        .read(&scope)
        .await
        .expect("the control record reads")
        .expect("the control record exists")
        .control_generation;
    control
        .update(
            &scope,
            ControlGenerationExpectation::Exactly(generation),
            WorkspaceIntelligenceControlPatch {
                model_ref: ControlFieldUpdate::Set("workspace-model".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("the reference is stored");

    // One rule that stays and one this test retires.
    let root = paths.workspace_intelligence_rules_candidates_dir();
    let keeper = PendingCandidate::content_addressed(
        "run the focused test first",
        vec![CandidateProvenance::prompt(
            "session-source",
            0,
            "turn-0",
            "message-0",
            "a".repeat(64),
        )],
        Vec::new(),
    );
    let retiring = PendingCandidate::content_addressed(
        "prefer unit tests",
        vec![CandidateProvenance::prompt(
            "session-source",
            1,
            "turn-1",
            "message-1",
            "b".repeat(64),
        )],
        Vec::new(),
    );
    record_pending_candidates(
        &root,
        &scope,
        WORKSPACE,
        generation,
        "workspace-model",
        "source-revision",
        &[keeper.clone(), retiring.clone()],
    )
    .await
    .expect("two proposals are recorded");
    for candidate in [&keeper, &retiring] {
        decide_candidate(
            &root,
            &scope,
            WORKSPACE,
            &candidate.candidate_id,
            CandidateDecision::Approve,
        )
        .await
        .expect("the proposal is approved");
    }

    let messages = messages();
    let session = prefetch_session(&engine, temp.path(), &messages).await;

    // One turn is only delivered once its request really reached a model, so a turn this fixture
    // sends is composed and then confirmed at the send boundary.
    async fn sent_turn(
        paths: &crate::infrastructure::PathManager,
        session: &str,
    ) -> (String, rules_injection::RulesTail) {
        let (composed, tail, credential) =
            rules_injection::system_prompt_with_rules(CORE.to_owned(), paths, session, WORKSPACE)
                .await;
        let Some(credential) = credential else {
            return (composed, tail);
        };
        // The boundary re-assembles the prompt under the authorization in force and answers what
        // this request really carries; the delivery is recorded from the ticket it answers.
        match rules_injection::revalidate_before_send(&credential).await {
            rules_injection::SendGate::Send { ticket, .. } => {
                assert!(
                    rules_injection::note_sent(ticket),
                    "a confirmed send records the delivery"
                );
                (composed, tail)
            }
            rules_injection::SendGate::Rewrite { prompt, ticket, .. } => {
                if let Some(ticket) = ticket {
                    assert!(
                        rules_injection::note_sent(ticket),
                        "a re-assembled send records what it delivered"
                    );
                }
                (prompt, tail)
            }
        }
    }

    // One online turn delivers the section and remembers it as delivered: the turn after it has
    // nothing new to append, which is the state a compaction has to discard.
    let (first_prompt, first) = sent_turn(&paths, &session).await;
    assert_eq!(
        first.code, PROJECTION_COMPLETE_CODE,
        "the first delivery is the whole section"
    );
    assert!(first_prompt.contains("run the focused test first"));
    assert!(first_prompt.contains("prefer unit tests"));
    let (_, quiet) = sent_turn(&paths, &session).await;
    assert_eq!(
        quiet.code, NOTHING_TO_APPEND_CODE,
        "the Session is in the delivered state before the compaction"
    );

    // A human retires one rule, and then a real automatic compaction commits.
    decide_candidate(
        &root,
        &scope,
        WORKSPACE,
        &retiring.candidate_id,
        CandidateDecision::Revoke,
    )
    .await
    .expect("the approval is withdrawn");
    let server = RetryTestServer::new(vec![retry_test_success()]);
    let applied = apply_prefetch(&engine, &session, &server, &messages, None)
        .await
        .expect("the automatic commit runs");
    assert!(
        applied.is_some(),
        "the automatic path reached its `Applied` arm, not `NoGain`"
    );

    // The next assembly rebuilds the section at the front from the currently effective set alone.
    let (second_prompt, second) = sent_turn(&paths, &session).await;
    assert_eq!(
        second.code, PROJECTION_COMPLETE_CODE,
        "an automatic compaction is a rebuild, not an append over the summary"
    );
    let text = second.text.expect("the rebuild carries the effective set");
    assert!(
        text.contains("run the focused test first"),
        "the surviving rule is still injected"
    );
    assert!(
        !text.contains("prefer unit tests"),
        "a rule retired before the compaction cannot come back through the summary"
    );
    assert!(
        !text.contains("Invalidate"),
        "a rebuild appends no invalidation directive"
    );
    assert_eq!(
        second_prompt.matches(RULES_SECTION_TITLE).count(),
        1,
        "exactly one section, and it is the rebuilt one"
    );
    assert!(second_prompt.starts_with(CORE), "the template core is the prefix");

    // The rebuilt section is what the Session has been shown now, so the turn after it appends
    // nothing: a refactor that kept the old delivered state would append here.
    let (_, next, _) =
        rules_injection::system_prompt_with_rules(CORE.to_owned(), &paths, &session, WORKSPACE)
            .await;
    assert_eq!(
        next.code, NOTHING_TO_APPEND_CODE,
        "the delivered state was reset to the rebuilt section"
    );
}

/// Blocks a compaction summary request carrying this turn's workspace rules tail, and blocks that
/// send being recorded as a conversation delivery.
///
/// The request this drives is the real one `CompressionJob` opens: a summary is not a projection, so
/// it carries the tail-less core of the turn that triggered it and the rules reach a model only
/// through a turn. Nothing about that send may move the delivered projection, because no model was
/// shown the rules as part of this conversation.
#[cfg(all(
    feature = "workspace-intelligence-host",
    feature = "agent-runtime",
    feature = "test-support"
))]
#[tokio::test]
async fn a_compression_summary_request_carries_no_rules_tail_and_records_no_delivery() {
    use crate::service::workspace_intelligence::host_fixture::{
        enable_workspace, seed_local_workspace, test_path_manager,
    };
    use crate::service::workspace_intelligence::rules_injection;
    use openbitfun_services_core::workspace_intelligence_rules_candidate_store::append_human_rule;

    const WORKSPACE: &str = "workspace-summary-request";
    const SESSION: &str = "session-summary-request";
    const RULE: &str = "keep the focused test green";

    let (_temp, engine) = engine();
    let user_root = _temp.path().join("summary-rules");
    std::fs::create_dir_all(&user_root).unwrap();
    let paths = test_path_manager(&user_root);
    seed_local_workspace(&paths, WORKSPACE, &_temp.path().join("summary-workspace"))
        .await
        .expect("one local workspace");
    enable_workspace(&paths, WORKSPACE)
        .await
        .expect("the scope enables");
    let scope = crate::service::workspace_intelligence::scoped_read_io::resolve_scope_handle(
        &paths, WORKSPACE,
    )
    .await
    .expect("the scope resolves")
    .1
    .as_str()
    .to_owned();
    append_human_rule(
        &paths.workspace_intelligence_rules_candidates_dir(),
        &scope,
        WORKSPACE,
        1,
        RULE,
    )
    .await
    .expect("the human rule is recorded");

    // The turn this compression belongs to really composed a rules tail.
    let (composed, _, credential) =
        rules_injection::system_prompt_with_rules("core".to_owned(), &paths, SESSION, WORKSPACE)
            .await;
    assert!(
        composed.contains(RULE),
        "the turn's prompt carries the rules in force: {composed}"
    );
    let scaffold = TurnPromptScaffold {
        system_prompt_message: Message::system(composed.clone()),
        prepended_prompt_reminders: PrependedPromptReminders::default(),
        core_system_prompt: "core".to_owned(),
        #[cfg(all(feature = "workspace-intelligence-host", feature = "agent-runtime"))]
        rules_credential: credential,
    };

    let mut conversation = messages();
    conversation[0] = Message::system(composed.clone());
    let (projected, _) = ExecutionEngine::compression_runtime_messages(&conversation, &scaffold);

    let server = RetryTestServer::new(vec![retry_test_success()]);
    let job = CompressionJob::new(
        engine.context_compressor.clone(),
        SESSION,
        128_000,
        ContextCompressor::DEFAULT_RECENT_CONTEXT_TOKENS,
        CompressionModelSummaryInput {
            ai_client: server.client(),
            model_request_context: &ModelRequestContext::default(),
            runtime_messages: &projected,
            dialog_turn_id: "turn",
            workspace: None,
            workspace_services: None,
            tool_definitions: &None,
            prepended_prompt_reminders: &PrependedPromptReminders::default(),
            primary_supports_image_understanding: false,
            trace_config: None,
        },
    );
    job.run_manual().await.expect("the summary request runs");

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "one summary request reached the provider");
    let wire = requests[0].to_string();
    assert!(
        !wire.contains(RULE),
        "a summary request carries no workspace rule: {wire}"
    );
    drop(requests);

    // The compression send is not a conversation delivery: the assembly this turn planned was never
    // sent to a turn, so the next assembly still answers the whole section.
    let (_, next, _) =
        rules_injection::system_prompt_with_rules("core".to_owned(), &paths, SESSION, WORKSPACE)
            .await;
    assert!(
        next.appended.is_some(),
        "a compression send delivered nothing to the conversation"
    );
}
