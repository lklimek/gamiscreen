use gamiscreen_shared::jwt::JwtClaims;
use serde_json::{Value, json};

use super::*;
use crate::storage::Store;

fn auth(child: Option<&str>) -> Extension<AuthCtx> {
    Extension(AuthCtx {
        claims: JwtClaims {
            sub: child.unwrap_or("parent").into(),
            jti: "test-session".into(),
            exp: i64::MAX / 2,
            role: if child.is_some() {
                Role::Child
            } else {
                Role::Parent
            },
            child_id: child.map(str::to_owned),
            device_id: None,
            tenant_id: "family".into(),
        },
    })
}

async fn setup(minutes: i32) -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect_sqlite(dir.path().join("test.db").to_str().unwrap())
        .await
        .unwrap();
    let config: AppConfig = serde_json::from_value(json!({
        "tenant_id": "family", "jwt_secret": "test-secret", "users": [],
        "children": [{"id": "alice", "display_name": "Alice"},
                     {"id": "bob", "display_name": "Bob"}]
    }))
    .unwrap();
    store
        .seed_children_from_config(&config.children)
        .await
        .unwrap();
    for child in &config.children {
        if minutes != 0 {
            store
                .add_reward_minutes(&child.id, minutes, None, None, false, None)
                .await
                .unwrap();
        }
    }
    (AppState::new(config, store), dir)
}

fn task_body() -> Value {
    json!({"name": "Homework", "minutes": 5, "mandatory_days": 127,
           "mandatory_start_time": "00:00", "assigned_children": ["alice"]})
}

fn expect_status(rx: &mut broadcast::Receiver<ServerEvent>, child: &str, blocked: bool) {
    let mut found = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::RemainingUpdated {
            child_id,
            blocked_by_tasks,
            ..
        } = event
            && child_id == child
        {
            assert_eq!(blocked_by_tasks, blocked);
            found = true;
        }
    }
    assert!(found, "missing status event for {child}, blocked={blocked}");
}

#[tokio::test]
async fn calendar_controls_heartbeat_even_with_due_tasks() {
    let (state, _dir) = setup(2).await;
    let child = "alice";
    state
        .store
        .create_task("Homework", 5, 2, 127, Some("00:00"), None)
        .await
        .unwrap();
    let minute = chrono::Utc::now().timestamp() / 60;
    let heartbeat = |device: &str| {
        api_device_heartbeat(
            State(state.clone()),
            auth(Some(child)),
            Path(ChildDevicePath {
                id: child.into(),
                device_id: device.into(),
            }),
            Query(HeartbeatOptions::default()),
            Json(api::HeartbeatReq {
                minutes: vec![minute],
            }),
        )
    };
    let Json(blocked) = heartbeat("desktop").await.unwrap();
    assert_eq!(blocked.remaining_minutes, 0);
    assert!(!blocked.blocked_by_tasks);
    for mode in [api::CalendarMode::Free, api::CalendarMode::Earned] {
        let mut plan = state
            .store
            .calendar(child.into(), chrono_tz::UTC)
            .await
            .unwrap()
            .0;
        plan.windows = (1..=7)
            .map(|day| api::CalendarWindow {
                day: day.to_string(),
                start: 0,
                end: 1440,
                mode,
            })
            .collect();
        let _ = calendar::update(State(state.clone()), Path(child.into()), Json(plan.clone()))
            .await
            .unwrap();
        let Json(saved) = calendar::view(State(state.clone()), Path(child.into()))
            .await
            .unwrap();
        assert_eq!(saved.mode, mode);
        assert_eq!(
            state
                .store
                .list_usage_minutes(child, minute, minute + 1)
                .await
                .unwrap(),
            vec![minute]
        );
        assert!(matches!(
            calendar::update(State(state.clone()), Path(child.into()), Json(plan)).await,
            Err(AppError::CalendarConflict)
        ));
        let Json(allowed) = heartbeat("laptop").await.unwrap();
        assert!(allowed.remaining_minutes > 0);
        assert!(!allowed.blocked_by_tasks);
        assert_eq!(
            state.store.get_remaining(child).await.unwrap(),
            2,
            "same minute across devices must keep its original accounting"
        );
    }
}

async fn child_task(state: &AppState) -> Value {
    let Json(tasks) = api_list_child_tasks(
        State(state.clone()),
        auth(Some("alice")),
        Path("alice".into()),
    )
    .await
    .unwrap();
    serde_json::to_value(&tasks[0]).unwrap()
}

async fn submit(state: &AppState, id: &str) {
    api_submit_task(
        State(state.clone()),
        auth(Some("alice")),
        Path(ChildTaskPath {
            id: "alice".into(),
            task_id: id.into(),
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn task_status_pending_submission_follows_rejection_approval_and_new_day() {
    let (state, dir) = setup(30).await;
    let task = state
        .store
        .create_task("Homework", 5, 2, 127, Some("00:00"), None)
        .await
        .unwrap();
    assert_eq!(child_task(&state).await["pending_submission"], false);
    submit(&state, &task.id).await;
    assert_eq!(child_task(&state).await["pending_submission"], true);
    let pending = state.store.list_pending_submissions().await.unwrap();
    api_discard_submission(State(state.clone()), auth(None), Path(pending[0].0.id))
        .await
        .unwrap();
    assert_eq!(child_task(&state).await["pending_submission"], false);

    submit(&state, &task.id).await;
    let pending = state.store.list_pending_submissions().await.unwrap();
    api_approve_submission(State(state.clone()), auth(None), Path(pending[0].0.id))
        .await
        .unwrap();
    let approved = child_task(&state).await;
    assert_eq!(approved["pending_submission"], false);
    assert_eq!(approved["completed_today"], true);

    use diesel::{Connection, RunQueryDsl};
    let mut conn =
        diesel::SqliteConnection::establish(dir.path().join("test.db").to_str().unwrap()).unwrap();
    diesel::sql_query("UPDATE task_completions SET done_at = datetime('now', '-1 day')")
        .execute(&mut conn)
        .unwrap();
    let next_day = child_task(&state).await;
    assert_eq!(next_day["pending_submission"], false);
    assert_eq!(next_day["completed_today"], false);
    submit(&state, &task.id).await;
    assert_eq!(child_task(&state).await["pending_submission"], true);
    assert_eq!(
        serde_json::to_value(
            api_list_child_tasks(State(state), auth(Some("bob")), Path("bob".into()))
                .await
                .unwrap()
                .0
        )
        .unwrap()[0]["pending_submission"],
        false
    );
}

#[tokio::test]
async fn task_status_manual_accept_clears_pending_submissions() {
    let (state, _dir) = setup(30).await;
    let task = state
        .store
        .create_task("Homework", 5, 2, 127, Some("00:00"), None)
        .await
        .unwrap();
    submit(&state, &task.id).await;
    let submission_id = state.store.list_pending_submissions().await.unwrap()[0]
        .0
        .id;
    state
        .store
        .submit_task("bob", &task.id, state.config.family_tz)
        .await
        .unwrap();
    let mut rx = state.notif_tx.subscribe();
    let _ = api_child_reward(
        State(state.clone()),
        auth(None),
        Path(ChildPathId { id: "alice".into() }),
        Json(api::RewardReq {
            child_id: "alice".into(),
            task_id: Some(task.id),
            minutes: None,
            description: None,
            is_borrowed: None,
        }),
    )
    .await
    .unwrap();
    let accepted = child_task(&state).await;
    assert_eq!(accepted["completed_today"], true);
    assert_eq!(accepted["pending_submission"], false);
    assert_eq!(state.store.pending_submissions_count().await.unwrap(), 1);
    let mut count_updated = false;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::PendingCount { count } = event {
            assert_eq!(count, 1);
            count_updated = true;
        }
    }
    assert!(
        count_updated,
        "manual acceptance must update the pending notification count"
    );
    api_approve_submission(State(state.clone()), auth(None), Path(submission_id))
        .await
        .unwrap();
    assert_eq!(state.store.get_remaining("alice").await.unwrap(), 35);
    assert_eq!(state.store.pending_submissions_count().await.unwrap(), 1);
}

#[tokio::test]
async fn task_status_refresh_failure_does_not_fail_committed_task_change() {
    let (mut state, _dir) = setup(30).await;
    // A configured child without stored balances makes its status refresh fail.
    state.config.children.insert(
        0,
        gamiscreen_shared::domain::Child {
            id: "carol".into(),
            display_name: "Carol".into(),
        },
    );
    let mut rx = state.notif_tx.subscribe();
    let (_, Json(task)) = api_create_task(
        State(state.clone()),
        auth(None),
        Json(serde_json::from_value(task_body()).unwrap()),
    )
    .await
    .expect("a committed task change must not be reported as failed");
    expect_status(&mut rx, "alice", false);
    assert!(
        state
            .store
            .get_task_by_id(&task.id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn task_status_repeated_submit_keeps_one_pending_submission() {
    let (state, _dir) = setup(30).await;
    let task = state
        .store
        .create_task("Homework", 5, 2, 127, Some("00:00"), None)
        .await
        .unwrap();
    submit(&state, &task.id).await;
    let mut rx = state.notif_tx.subscribe();
    submit(&state, &task.id).await;
    assert_eq!(state.store.pending_submissions_count().await.unwrap(), 1);
    assert_eq!(child_task(&state).await["pending_submission"], true);
    assert!(
        matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
        "a repeated submit must not notify parents again"
    );
}

#[tokio::test]
async fn task_status_submit_after_completion_today_is_rejected() {
    let (state, _dir) = setup(30).await;
    let task = state
        .store
        .create_task("Homework", 5, 2, 127, Some("00:00"), None)
        .await
        .unwrap();
    state
        .store
        .record_task_done("alice", &task.id, "parent")
        .await
        .unwrap();
    let mut rx = state.notif_tx.subscribe();
    let result = api_submit_task(
        State(state.clone()),
        auth(Some("alice")),
        Path(ChildTaskPath {
            id: "alice".into(),
            task_id: task.id.clone(),
        }),
    )
    .await;
    assert!(
        matches!(&result, Err(AppError::BadRequest(message)) if message.contains("already completed today")),
        "unexpected submit result: {result:?}"
    );
    assert_eq!(state.store.pending_submissions_count().await.unwrap(), 0);
    assert!(matches!(
        rx.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    // Bob has not completed the task, so he can still submit it.
    state
        .store
        .submit_task("bob", &task.id, state.config.family_tz)
        .await
        .unwrap();
    assert_eq!(state.store.pending_submissions_count().await.unwrap(), 1);
}

#[tokio::test]
async fn heartbeat_defers_future_minutes_without_dropping_valid_usage() {
    let (state, _dir) = setup(2).await;
    let now = chrono::Utc::now().timestamp() / 60;
    let Json(resp) = api_device_heartbeat(
        State(state.clone()),
        auth(Some("alice")),
        Path(ChildDevicePath {
            id: "alice".into(),
            device_id: "pc".into(),
        }),
        Query(HeartbeatOptions { defer_future: true }),
        Json(api::HeartbeatReq {
            minutes: vec![now - 1, now + 3],
        }),
    )
    .await
    .unwrap();
    assert!(resp.server_time_ms.unwrap() / 60_000 < now + 3);
    assert_eq!(
        state
            .store
            .list_usage_minutes("alice", now - 1, now + 4)
            .await
            .unwrap(),
        vec![now - 1]
    );
}

#[tokio::test]
async fn legacy_heartbeat_preserves_distinct_minutes_across_retries() {
    let (state, _dir) = setup(3).await;
    let now = chrono::Utc::now().timestamp() / 60;
    let plan = api::CalendarPlan {
        revision: 0,
        windows: (1..=7)
            .map(|day| api::CalendarWindow {
                day: day.to_string(),
                start: 0,
                end: 1440,
                mode: api::CalendarMode::Earned,
            })
            .collect(),
    };
    state
        .store
        .save_calendar("alice".into(), plan, chrono_tz::UTC)
        .await
        .unwrap();
    for _ in 0..2 {
        let _ = api_device_heartbeat(
            State(state.clone()),
            auth(Some("alice")),
            Path(ChildDevicePath {
                id: "alice".into(),
                device_id: "pc".into(),
            }),
            Query(HeartbeatOptions::default()),
            Json(api::HeartbeatReq {
                minutes: vec![now + 2, now + 3],
            }),
        )
        .await
        .unwrap();
    }
    for (minute, expected) in [
        (now, (3, false)),
        (now + 2, (2, true)),
        (now + 3, (1, true)),
        (now + 3, (1, true)),
    ] {
        assert_eq!(
            state
                .store
                .current_credit("alice".into(), minute)
                .await
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        state
            .store
            .list_usage_minutes("alice", now, now + 4)
            .await
            .unwrap(),
        vec![now + 2, now + 3]
    );
}
