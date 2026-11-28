mod acl;
pub mod auth;
mod calendar;
mod config;
mod push;
mod rate_limit;
#[cfg(test)]
mod task_status_tests;

use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::Response as AxumResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use bcrypt::verify;
pub use config::{AppConfig, Role, UserConfig};
use gamiscreen_shared::api::{ChildDto, ConfigResp};
use gamiscreen_shared::{api, jwt};
use mime_guess::from_path;
use push::PushService;
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{Span, info_span};
use uuid::Uuid;

use crate::server::auth::AuthCtx;
use crate::server::rate_limit::LoginRateLimiter;

const MAX_PUSH_SUBSCRIPTIONS_PER_CHILD: i64 = 10;

type ChildLockMap =
    std::sync::Arc<Mutex<std::collections::HashMap<String, std::sync::Arc<Mutex<()>>>>>;
#[derive(Clone, Copy, PartialEq, Eq)]
struct ChildStatus {
    usable: i32,
    debt: i32,
    credit: i32,
    mode: api::CalendarMode,
    revision: i32,
}

impl ChildStatus {
    fn event(self, child: &str) -> ServerEvent {
        ServerEvent::RemainingUpdated {
            child_id: child.into(),
            remaining_minutes: self.usable,
            balance: self.debt,
            blocked_by_tasks: false,
            credit_minutes: Some(self.credit),
        }
    }
}
type PublishedStatusMap = std::sync::Arc<Mutex<std::collections::HashMap<String, ChildStatus>>>;

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub store: crate::storage::Store,
    // Per-child locks that keep status publishes in update order.
    child_locks: ChildLockMap,
    published_status: PublishedStatusMap,
    // Broadcast notifications to connected websocket clients
    notif_tx: broadcast::Sender<ServerEvent>,
    // Global shutdown token to allow canceling long-lived streams (e.g., SSE)
    pub shutdown: CancellationToken,
    push: Option<PushService>,
    // Per-IP rate limiter for login attempts
    login_limiter: std::sync::Arc<LoginRateLimiter>,
}

impl AppState {
    pub fn new(config: AppConfig, store: crate::storage::Store) -> Self {
        let (notif_tx, _rx) = broadcast::channel(64);
        let push = PushService::from_config(&config);
        Self {
            config,
            store,
            child_locks: Default::default(),
            published_status: Default::default(),
            notif_tx,
            shutdown: CancellationToken::new(),
            push,
            login_limiter: std::sync::Arc::new(LoginRateLimiter::default()),
        }
    }

    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    async fn child_mutex(&self, child_id: &str) -> std::sync::Arc<Mutex<()>> {
        let mut map = self.child_locks.lock().await;
        map.entry(child_id.to_string())
            .or_insert_with(Default::default)
            .clone()
    }

    // Call while holding the child's mutex so status events preserve update order.
    async fn publish_child_status(&self, child_id: &str) -> Result<ChildStatus, AppError> {
        self.publish_status_at(child_id, chrono::Utc::now()).await
    }

    async fn publish_status_at(
        &self,
        child_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ChildStatus, AppError> {
        let status = self.compute_child_status(child_id, now).await?;
        let mut published = self.published_status.lock().await;
        if published.get(child_id).copied() != Some(status) {
            published.insert(child_id.to_string(), status);
            self.dispatch_event(status.event(child_id));
        }
        Ok(status)
    }

    /// Best-effort republish of every child's status; failures are logged per child.
    async fn refresh_children_status(&self) {
        // Refresh all children to cover both removed and newly added assignments.
        for child in &self.config.children {
            let mutex = self.child_mutex(&child.id).await;
            let _guard = mutex.lock().await;
            if let Err(error) = self.publish_child_status(&child.id).await {
                tracing::warn!(
                    child_id = %child.id,
                    error = ?error,
                    "failed to republish child status after task change; clients update on next heartbeat"
                );
            }
        }
    }

    /// Compute (effective_remaining, balance, blocked_by_tasks) for a child.
    async fn compute_child_status(
        &self,
        child_id: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<ChildStatus, AppError> {
        let (remaining, paid) = self
            .store
            .current_credit(child_id.into(), now.timestamp() / 60)
            .await
            .map_err(AppError::internal)?;
        let (plan, tz) = self
            .store
            .calendar(child_id.to_owned(), self.config.family_tz)
            .await
            .map_err(AppError::internal)?;
        let effective = crate::storage::calendar::usable_minutes(
            &plan,
            tz,
            now,
            remaining.max(0).saturating_add(i32::from(
                paid && crate::storage::calendar::mode_at(&plan.windows, tz, now)
                    == api::CalendarMode::Earned,
            )),
        );
        let balance = self
            .store
            .get_balance(child_id)
            .await
            .map_err(AppError::internal)?;
        Ok(ChildStatus {
            usable: effective,
            debt: balance,
            credit: remaining,
            mode: crate::storage::calendar::mode_at(&plan.windows, tz, now),
            revision: plan.revision,
        })
    }

    fn dispatch_event(&self, event: ServerEvent) {
        let _ = self.notif_tx.send(event.clone());
        if let Some(push) = &self.push {
            push.dispatch_event(self.store.clone(), event);
        }
    }
}

use gamiscreen_shared::api::ServerEvent;

#[derive(Clone, Debug)]
struct ReqId(pub String);

pub fn router(state: AppState) -> Router {
    let tenant_scope = gamiscreen_shared::api::tenant_scope(&state.config.tenant_id);
    let api_v1_prefix = gamiscreen_shared::api::API_V1_PREFIX;
    let sse_path = format!("{}/sse", tenant_scope);
    let version_path = format!("{}/version", api_v1_prefix);
    let auth_login_path = format!("{}/auth/login", api_v1_prefix);
    let auth_renew_path = format!("{}/auth/renew", api_v1_prefix);

    let tenant_private = Router::new()
        .route("/children", get(api_list_children))
        .route("/tasks", get(api_list_tasks).post(api_create_task))
        .route(
            "/tasks/{task_id}",
            get(api_get_task)
                .put(api_update_task)
                .delete(api_delete_task),
        )
        .route("/notifications", get(api_list_notifications))
        .route("/notifications/count", get(api_notifications_count))
        .route(
            "/notifications/task-submissions/{id}/approve",
            post(api_approve_submission),
        )
        .route(
            "/notifications/task-submissions/{id}/discard",
            post(api_discard_submission),
        )
        .route(
            "/children/{id}/calendar",
            get(calendar::view).put(calendar::update),
        )
        .route("/children/{id}/remaining", get(api_remaining))
        .route("/children/{id}/reward", post(api_child_reward))
        .route("/children/{id}/reward", get(api_list_child_rewards))
        .route("/children/{id}/usage", get(api_list_child_usage))
        .route(
            "/children/{id}/device/{device_id}/heartbeat",
            post(api_device_heartbeat),
        )
        .route(
            "/children/{id}/push/subscriptions",
            post(api_push_subscribe),
        )
        .route(
            "/children/{id}/push/subscriptions/unsubscribe",
            post(api_push_unsubscribe),
        )
        .route("/children/{id}/register", post(api_child_register))
        .route("/children/{id}/tasks", get(api_list_child_tasks))
        .route(
            "/children/{id}/tasks/{task_id}/submit",
            post(api_submit_task),
        )
        .route("/config", get(api_config))
        .with_state(state.clone())
        // IMPORTANT: Last-added layer runs first on request. We want:
        // require_bearer -> enforce_acl -> set_auth_span_fields -> handler
        .layer(middleware::from_fn_with_state(
            state.clone(),
            acl::enforce_acl,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ))
        .layer(middleware::from_fn(set_auth_span_fields));

    let private = Router::new().nest(tenant_scope.as_str(), tenant_private);

    // Trace with request context (method, path, request_id)
    let trace = TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
        let request_id = req
            .extensions()
            .get::<ReqId>()
            .map(|r| r.0.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        info_span!(
            "request",
            method = %req.method(),
            path = %req.uri().path(),
            request_id = %request_id,
            username = tracing::field::Empty,
            role = tracing::field::Empty,
            tenant_id = tracing::field::Empty,
            child_id = tracing::field::Empty,
            device_id = tracing::field::Empty
        )
    });

    // Public SSE route for push notifications (token passed via query)
    let sse = Router::new()
        .route(&sse_path, get(sse_notifications))
        .with_state(state.clone());

    let auth_router = Router::new()
        .route(&auth_renew_path, post(api_auth_renew))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ))
        .layer(middleware::from_fn(set_auth_span_fields));

    let app = Router::new()
        .route("/healthz", get(health))
        .route("/api/version", get(api_version))
        .route(&version_path, get(api_version))
        .route(&auth_login_path, post(api_auth_login))
        .merge(auth_router)
        .merge(sse)
        .merge(private)
        .fallback(get(serve_embedded))
        .with_state(state.clone())
        .layer(trace)
        .layer(middleware::from_fn(add_security_headers))
        .layer(middleware::from_fn(add_request_id));

    // Optionally add CORS for dev if configured

    if let Some(origin_cfg) = &state.config.dev_cors_origin {
        let mut origins: Vec<header::HeaderValue> = origin_cfg
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| header::HeaderValue::from_str(s).ok())
            .collect();
        let embedded_host = header::HeaderValue::from_static("https://gamiscreen.klimek.ws");
        if !origins.contains(&embedded_host) {
            origins.push(embedded_host);
        }
        if origins.is_empty() {
            origins.push(header::HeaderValue::from_static("http://localhost:5151"));
        }
        let cors = CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);
        app.layer(cors)
    } else {
        app
    }
}

async fn health() -> &'static str {
    "ok"
}

async fn api_version() -> Result<Json<api::VersionInfoDto>, AppError> {
    let v = env!("CARGO_PKG_VERSION").to_string();
    Ok(Json(api::VersionInfoDto { version: v }))
}

async fn add_request_id(
    mut req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Result<AxumResponse, AppError> {
    let hdr = HeaderName::from_static("x-request-id");
    // Use provided x-request-id if present, else generate
    let rid = req
        .headers()
        .get(&hdr)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    // Put into request extensions for trace layer & handlers
    req.extensions_mut().insert(ReqId(rid.clone()));
    // Call next
    let mut resp = next.run(req).await;
    // Set header on response
    if let Ok(hv) = HeaderValue::from_str(&rid) {
        resp.headers_mut().insert(hdr, hv);
    }
    Ok(resp)
}

async fn add_security_headers(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Result<AxumResponse, AppError> {
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;

    // General security headers for all responses
    let headers = resp.headers_mut();
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("geolocation=(), microphone=(), camera=()"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    // HSTS is only honored on HTTPS; harmless otherwise
    headers.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static("max-age=31536000; includeSubDomains"),
    );

    // Disable caching for API and health endpoints
    if path == "/healthz" || path.starts_with("/api/") || path == "/api" {
        headers.insert(
            HeaderName::from_static("cache-control"),
            HeaderValue::from_static("no-store, no-cache, must-revalidate, private"),
        );
        headers.insert(
            HeaderName::from_static("pragma"),
            HeaderValue::from_static("no-cache"),
        );
        headers.insert(
            HeaderName::from_static("expires"),
            HeaderValue::from_static("0"),
        );
    }

    Ok(resp)
}

async fn set_auth_span_fields(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Result<AxumResponse, AppError> {
    if let Some(auth) = req.extensions().get::<AuthCtx>() {
        let claims = &auth.claims;
        let span = Span::current();
        span.record("username", tracing::field::display(&claims.sub));
        span.record("role", tracing::field::debug(&claims.role));
        span.record("tenant_id", tracing::field::display(&claims.tenant_id));
        if let Some(cid) = &claims.child_id {
            span.record("child_id", tracing::field::display(cid));
        }
        if let Some(did) = &claims.device_id {
            span.record("device_id", tracing::field::display(did));
        }
    }
    Ok(next.run(req).await)
}

async fn api_list_children(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
) -> Result<Json<Vec<ChildDto>>, AppError> {
    // ACL enforced by middleware
    let rows = state
        .store
        .list_children()
        .await
        .map_err(AppError::internal)?;
    let items = rows
        .into_iter()
        .map(|c| ChildDto {
            id: c.id,
            display_name: c.display_name,
        })
        .collect();
    Ok(Json(items))
}

fn task_to_management_dto(
    task: crate::storage::models::Task,
    assigned_children: Vec<String>,
) -> api::TaskManagementDto {
    api::TaskManagementDto {
        id: task.id,
        name: task.name,
        minutes: task.minutes,
        priority: task.priority,
        mandatory_days: task.mandatory_days,
        mandatory_start_time: task.mandatory_start_time,
        assigned_children: if assigned_children.is_empty() {
            None
        } else {
            Some(assigned_children)
        },
        created_at: task.created_at.and_utc().to_rfc3339(),
        updated_at: task.updated_at.and_utc().to_rfc3339(),
    }
}

/// Validate task fields common to create and update requests.
/// Returns (name, minutes, priority, mandatory_days, mandatory_start_time) or an error.
fn validate_task_fields(
    name: &str,
    minutes: i32,
    priority: Option<i32>,
    mandatory_days: Option<i32>,
    mandatory_start_time: Option<&str>,
    assigned_children: &Option<Vec<String>>,
) -> Result<(String, i32, i32, i32, Option<String>), AppError> {
    // Name: 1-100 chars after trim, non-empty
    let trimmed_name = name.trim().to_string();
    if trimmed_name.is_empty() {
        return Err(AppError::bad_request("name must be non-empty"));
    }
    if trimmed_name.chars().count() > 100 {
        return Err(AppError::bad_request("name must be at most 100 characters"));
    }

    // Minutes: non-zero
    if minutes <= 0 {
        return Err(AppError::bad_request("Task rewards must be positive"));
    }

    // Priority: 1, 2, or 3 (default 2)
    let priority = priority.unwrap_or(2);
    if !(1..=3).contains(&priority) {
        return Err(AppError::bad_request("priority must be 1, 2, or 3"));
    }

    // mandatory_days: 0-127 (default 0)
    let mandatory_days = mandatory_days.unwrap_or(0);
    if !(0..=127).contains(&mandatory_days) {
        return Err(AppError::bad_request("mandatory_days must be 0-127"));
    }

    // mandatory_start_time: valid "HH:MM" format when mandatory_days > 0
    let mandatory_start_time = if mandatory_days > 0 {
        let time_str = mandatory_start_time.unwrap_or("00:00");
        validate_time_format(time_str)?;
        Some(time_str.to_string())
    } else if let Some(time_str) = mandatory_start_time {
        validate_time_format(time_str)?;
        Some(time_str.to_string())
    } else {
        None
    };

    // assigned_children: if provided, must be non-empty
    if let Some(children) = assigned_children
        && children.is_empty()
    {
        return Err(AppError::bad_request(
            "assigned_children must be non-empty when provided",
        ));
    }

    Ok((
        trimmed_name,
        minutes,
        priority,
        mandatory_days,
        mandatory_start_time,
    ))
}

/// Validate strict "HH:MM" time format (00:00-23:59).
///
/// Requires exactly 5 characters with zero-padded hours and minutes
/// (e.g. "03:00" not "3:00") because the blocking logic uses lexicographic
/// string comparison which only works correctly with fixed-width format.
fn validate_time_format(time_str: &str) -> Result<(), AppError> {
    let bytes = time_str.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || ![bytes[0], bytes[1], bytes[3], bytes[4]]
            .iter()
            .all(u8::is_ascii_digit)
    {
        return Err(AppError::bad_request(
            "mandatory_start_time must be in HH:MM format (zero-padded, e.g. 03:00)",
        ));
    }
    let hours: u32 = time_str[0..2].parse().map_err(|_| {
        AppError::bad_request(
            "mandatory_start_time must be in HH:MM format (zero-padded, e.g. 03:00)",
        )
    })?;
    let mins: u32 = time_str[3..5].parse().map_err(|_| {
        AppError::bad_request(
            "mandatory_start_time must be in HH:MM format (zero-padded, e.g. 03:00)",
        )
    })?;
    if hours > 23 || mins > 59 {
        return Err(AppError::bad_request(
            "mandatory_start_time must be between 00:00 and 23:59",
        ));
    }
    Ok(())
}

/// Validate that all child IDs in the list exist.
async fn validate_child_ids_exist(
    store: &crate::storage::Store,
    children: &[String],
) -> Result<(), AppError> {
    for child_id in children {
        let exists = store
            .child_exists(child_id)
            .await
            .map_err(AppError::internal)?;
        if !exists {
            return Err(AppError::bad_request(format!(
                "child '{}' not found",
                child_id
            )));
        }
    }
    Ok(())
}

async fn api_list_tasks(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
) -> Result<Json<Vec<api::TaskManagementDto>>, AppError> {
    let rows = state
        .store
        .list_tasks_with_assignments()
        .await
        .map_err(AppError::internal)?;
    let items = rows
        .into_iter()
        .map(|(task, assigned)| task_to_management_dto(task, assigned))
        .collect();
    Ok(Json(items))
}

async fn api_get_task(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(p): Path<TaskPath>,
) -> Result<Json<api::TaskManagementDto>, AppError> {
    let result = state
        .store
        .get_task_with_assignments(&p.task_id)
        .await
        .map_err(AppError::internal)?;
    match result {
        Some((task, assigned)) => Ok(Json(task_to_management_dto(task, assigned))),
        None => Err(AppError::not_found(format!(
            "task '{}' not found",
            p.task_id
        ))),
    }
}

async fn api_create_task(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Json(body): Json<api::CreateTaskReq>,
) -> Result<(StatusCode, Json<api::TaskManagementDto>), AppError> {
    let (name, minutes, priority, mandatory_days, mandatory_start_time) = validate_task_fields(
        &body.name,
        body.minutes,
        body.priority,
        body.mandatory_days,
        body.mandatory_start_time.as_deref(),
        &body.assigned_children,
    )?;

    // Validate child IDs exist
    if let Some(ref children) = body.assigned_children {
        validate_child_ids_exist(&state.store, children).await?;
    }

    let task = state
        .store
        .create_task(
            &name,
            minutes,
            priority,
            mandatory_days,
            mandatory_start_time.as_deref(),
            body.assigned_children,
        )
        .await
        .map_err(AppError::internal)?;

    let result = state
        .store
        .get_task_with_assignments(&task.id)
        .await
        .map_err(AppError::internal)?
        .unwrap_or((task, Vec::new()));

    state.refresh_children_status().await;
    Ok((
        StatusCode::CREATED,
        Json(task_to_management_dto(result.0, result.1)),
    ))
}

async fn api_update_task(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(p): Path<TaskPath>,
    Json(body): Json<api::UpdateTaskReq>,
) -> Result<Json<api::TaskManagementDto>, AppError> {
    let (name, minutes, priority, mandatory_days, mandatory_start_time) = validate_task_fields(
        &body.name,
        body.minutes,
        body.priority,
        body.mandatory_days,
        body.mandatory_start_time.as_deref(),
        &body.assigned_children,
    )?;

    // Validate child IDs exist
    if let Some(ref children) = body.assigned_children {
        validate_child_ids_exist(&state.store, children).await?;
    }

    let task = state
        .store
        .update_task(
            &p.task_id,
            &name,
            minutes,
            priority,
            mandatory_days,
            mandatory_start_time.as_deref(),
            body.assigned_children,
        )
        .await
        .map_err(|e| {
            if e.to_string().contains("not found") {
                AppError::not_found(format!("task '{}' not found", p.task_id))
            } else {
                AppError::internal(e)
            }
        })?;

    let result = state
        .store
        .get_task_with_assignments(&task.id)
        .await
        .map_err(AppError::internal)?
        .unwrap_or((task, Vec::new()));

    state.refresh_children_status().await;
    Ok(Json(task_to_management_dto(result.0, result.1)))
}

async fn api_delete_task(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(p): Path<TaskPath>,
) -> Result<Json<api::DeleteTaskResp>, AppError> {
    let deleted = state
        .store
        .soft_delete_task(&p.task_id)
        .await
        .map_err(AppError::internal)?;

    if !deleted {
        return Err(AppError::not_found(format!(
            "task '{}' not found",
            p.task_id
        )));
    }

    state.refresh_children_status().await;
    Ok(Json(api::DeleteTaskResp { deleted: true }))
}

async fn api_list_child_tasks(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(id): Path<String>,
) -> Result<Json<Vec<api::TaskWithStatusDto>>, AppError> {
    // ACL enforced by middleware
    // Read pending before completions: approval swaps them atomically, so a racing approval
    // shows up as pending or completed, never neither.
    let pending = state
        .store
        .pending_task_ids_for_child(&id)
        .await
        .map_err(AppError::internal)?;
    let rows = state
        .store
        .list_tasks_for_child(&id)
        .await
        .map_err(AppError::internal)?;
    let family_tz = state.config.family_tz;
    let now = chrono::Utc::now().with_timezone(&family_tz);
    let items = rows
        .into_iter()
        .map(|(t, last)| {
            let is_currently_blocking = crate::storage::is_blocking_from_last_done(
                t.mandatory_days,
                t.mandatory_start_time.as_deref(),
                last,
                now,
            );
            api::TaskWithStatusDto {
                pending_submission: pending.contains(&t.id),
                id: t.id,
                name: t.name,
                minutes: t.minutes,
                required: t.mandatory_days != 0,
                last_done: last.map(|dt| {
                    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc)
                        .to_rfc3339()
                }),
                completed_today: crate::storage::is_completed_today(last, now),
                priority: t.priority,
                mandatory_days: t.mandatory_days,
                mandatory_start_time: t.mandatory_start_time,
                is_currently_blocking,
            }
        })
        .collect();
    Ok(Json(items))
}

async fn api_remaining(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(id): Path<String>,
) -> Result<Json<api::RemainingDto>, AppError> {
    // ACL enforced by middleware
    let child_mutex = state.child_mutex(&id).await;
    let _child_guard = child_mutex.lock().await;
    let now = chrono::Utc::now();
    let status = state.publish_status_at(&id, now).await?;
    Ok(Json(api::RemainingDto {
        server_time_ms: Some(now.timestamp_millis()),
        child_id: id,
        remaining_minutes: status.usable,
        balance: status.debt,
        blocked_by_tasks: false,
    }))
}

// New RESTful endpoints (with path ids)
#[derive(Deserialize)]
struct ChildPathId {
    id: String,
}

#[derive(Deserialize)]
struct ChildDevicePath {
    id: String,
    device_id: String,
}

#[derive(Deserialize)]
struct ChildTaskPath {
    id: String,
    task_id: String,
}

#[derive(Deserialize)]
struct TaskPath {
    task_id: String,
}

async fn api_child_reward(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
    Path(p): Path<ChildPathId>,
    Json(body): Json<api::RewardReq>,
) -> Result<Json<api::RewardResp>, AppError> {
    // Verify the child exists before processing the reward
    let exists = state
        .store
        .child_exists(&p.id)
        .await
        .map_err(AppError::internal)?;
    if !exists {
        return Err(AppError::bad_request(format!("unknown child: {}", p.id)));
    }

    // Serialize with other updates for this child; compute after DB update
    let child_mutex = state.child_mutex(&p.id).await;
    let _child_guard = child_mutex.lock().await;

    // Determine minutes and description rules:
    // - If task_id is provided, copy task name into description and use task.minutes
    // - Else custom minutes must be provided; description defaults to 'Additional time' when missing/blank
    // Track whether minutes come from a predefined task or custom
    let (mins, desc_to_store): (i32, String) = if let Some(tid) = &body.task_id {
        match state
            .store
            .get_task_by_id(tid)
            .await
            .map_err(AppError::internal)?
        {
            Some(t) => {
                if t.minutes <= 0 {
                    return Err(AppError::bad_request(
                        "Edit this task to award positive minutes first",
                    ));
                }
                let mut desc = t.name;
                if let Some(note) = body
                    .description
                    .as_ref()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                {
                    desc.push_str(" - ");
                    desc.push_str(&note);
                }
                (t.minutes, desc)
            }
            None => return Err(AppError::bad_request(format!("unknown task_id: {}", tid))),
        }
    } else if let Some(m) = body.minutes {
        let provided = body.description.as_deref().unwrap_or("").trim();
        let desc = if provided.is_empty() {
            "Additional time".to_string()
        } else {
            provided.to_string()
        };
        (m, desc)
    } else {
        return Err(AppError::bad_request("minutes or task_id required"));
    };
    let is_borrowed = body.is_borrowed.unwrap_or(false);
    // Validation: minutes must be non-zero (both task-derived and custom)
    if mins == 0 {
        return Err(AppError::bad_request("minutes must be non-zero"));
    }
    if is_borrowed && mins <= 0 {
        return Err(AppError::bad_request(
            "borrowed minutes must be positive (> 0)",
        ));
    }

    let task_completion = body
        .task_id
        .as_deref()
        .map(|tid| (tid, auth.claims.sub.as_str()));
    state
        .store
        .add_reward_minutes(
            &p.id,
            mins,
            body.task_id.as_deref(),
            Some(desc_to_store.as_str()),
            is_borrowed,
            task_completion,
        )
        .await
        .map_err(|error| match error {
            crate::storage::StorageError::InvalidInput(message) => AppError::bad_request(message),
            other => AppError::internal(other),
        })?;

    let status = state.publish_child_status(&p.id).await?;
    if body.task_id.is_some()
        && let Ok(count) = state.store.pending_submissions_count().await
    {
        state.dispatch_event(ServerEvent::PendingCount {
            count: count as u32,
        });
    }

    Ok(Json(api::RewardResp {
        remaining_minutes: status.usable,
        balance: status.debt,
    }))
}

async fn api_push_subscribe(
    State(state): State<AppState>,
    Path(p): Path<ChildPathId>,
    Json(body): Json<api::PushSubscribeReq>,
) -> Result<Json<api::PushSubscribeResp>, AppError> {
    if body.endpoint.trim().is_empty() {
        return Err(AppError::bad_request("endpoint is required"));
    }
    if body.p256dh.trim().is_empty() {
        return Err(AppError::bad_request("p256dh is required"));
    }
    if body.auth.trim().is_empty() {
        return Err(AppError::bad_request("auth is required"));
    }

    let exists = state
        .store
        .child_exists(&p.id)
        .await
        .map_err(AppError::internal)?;
    if !exists {
        return Err(AppError::not_found(format!("child not found: {}", p.id)));
    }

    let tenant_id = state.config.tenant_id.as_str();

    let existing = state
        .store
        .get_push_subscription_by_endpoint(tenant_id, &body.endpoint)
        .await
        .map_err(AppError::internal)?;

    if existing
        .as_ref()
        .map(|sub| sub.child_id != p.id)
        .unwrap_or(true)
    {
        let count = state
            .store
            .push_subscription_count_for_child(tenant_id, &p.id)
            .await
            .map_err(AppError::internal)?;
        if count >= MAX_PUSH_SUBSCRIPTIONS_PER_CHILD {
            return Err(AppError::bad_request(format!(
                "subscription limit ({}) reached for child {}",
                MAX_PUSH_SUBSCRIPTIONS_PER_CHILD, p.id
            )));
        }
    }

    let record = state
        .store
        .upsert_push_subscription(tenant_id, &p.id, &body.endpoint, &body.p256dh, &body.auth)
        .await
        .map_err(AppError::internal)?;

    Ok(Json(api::PushSubscribeResp {
        subscription_id: record.id,
    }))
}

async fn api_push_unsubscribe(
    State(state): State<AppState>,
    Path(p): Path<ChildPathId>,
    Json(body): Json<api::PushUnsubscribeReq>,
) -> Result<StatusCode, AppError> {
    if body.endpoint.trim().is_empty() {
        return Err(AppError::bad_request("endpoint is required"));
    }
    state
        .store
        .delete_push_subscription(state.config.tenant_id.as_str(), &p.id, &body.endpoint)
        .await
        .map_err(AppError::internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn api_config(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
) -> Result<Json<ConfigResp>, AppError> {
    let push_key = state
        .config
        .push
        .as_ref()
        .filter(|cfg| cfg.enabled)
        .and_then(|cfg| cfg.vapid_public.as_ref())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    Ok(Json(ConfigResp {
        push_public_key: push_key,
    }))
}

#[derive(Deserialize)]
struct PageOpts {
    page: Option<usize>,
    per_page: Option<usize>,
}

#[derive(Deserialize)]
struct UsageOpts {
    days: Option<u32>,
    bucket_minutes: Option<u32>,
}

async fn api_list_child_rewards(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(id): Path<String>,
    Query(opts): Query<PageOpts>,
) -> Result<Json<Vec<api::RewardHistoryItemDto>>, AppError> {
    let page = opts.page.unwrap_or(1);
    let per_page = opts.per_page.unwrap_or(10);
    let rows = state
        .store
        .list_rewards_for_child(&id, page, per_page)
        .await
        .map_err(AppError::internal)?;
    let items = rows
        .into_iter()
        .map(|r| api::RewardHistoryItemDto {
            time: chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
                r.created_at,
                chrono::Utc,
            )
            .to_rfc3339(),
            description: r.description,
            minutes: r.minutes,
            is_borrowed: r.is_borrowed,
        })
        .collect();
    Ok(Json(items))
}

async fn api_list_child_usage(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(id): Path<String>,
    Query(opts): Query<UsageOpts>,
) -> Result<Json<api::UsageSeriesDto>, AppError> {
    let now = chrono::Utc::now();
    let days = opts.days.unwrap_or(7).clamp(1, 90);
    let bucket_minutes = opts.bucket_minutes.unwrap_or(60).clamp(1, (24 * 60) as u32);

    let now_minute = now.timestamp() / 60;
    let end_minute = now_minute + 1;
    let span_minutes = (days as i64) * 24 * 60;
    let start_minute = end_minute - span_minutes;

    let usage_minutes = state
        .store
        .list_usage_minutes(&id, start_minute, end_minute)
        .await
        .map_err(AppError::internal)?;

    let bucket = bucket_minutes as i64;
    let start_bucket = (start_minute / bucket) * bucket;
    let end_bucket = ((end_minute + bucket - 1) / bucket) * bucket;
    let mut counts: std::collections::BTreeMap<i64, u32> = std::collections::BTreeMap::new();
    for minute in usage_minutes.iter().copied() {
        let bucket_start = (minute / bucket) * bucket;
        counts
            .entry(bucket_start)
            .and_modify(|c| *c += 1)
            .or_insert(1);
    }

    let mut buckets = Vec::new();
    let mut cursor = start_bucket;
    let mut total = 0u32;
    while cursor < end_bucket {
        let count = counts.remove(&cursor).unwrap_or(0);
        total = total.saturating_add(count);
        let ts = cursor
            .checked_mul(60)
            .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
            .ok_or_else(|| AppError::internal("invalid usage timestamp"))?;
        let start_iso = ts.to_rfc3339();
        buckets.push(api::UsageBucketDto {
            start: start_iso,
            minutes: count,
        });
        cursor += bucket;
    }

    let series_start = start_minute
        .checked_mul(60)
        .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
        .ok_or_else(|| AppError::internal("invalid usage timestamp"))?;
    let series_end = end_minute
        .checked_mul(60)
        .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
        .ok_or_else(|| AppError::internal("invalid usage timestamp"))?;

    let dto = api::UsageSeriesDto {
        start: series_start.to_rfc3339(),
        end: series_end.to_rfc3339(),
        bucket_minutes,
        buckets,
        total_minutes: total,
    };

    Ok(Json(dto))
}

// Use shared DTOs
use gamiscreen_shared::api::{NotificationItemDto, NotificationsCountDto};

async fn api_notifications_count(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
) -> Result<Json<NotificationsCountDto>, AppError> {
    if auth.claims.role != Role::Parent {
        return Err(AppError::forbidden());
    }
    let c = state
        .store
        .pending_submissions_count()
        .await
        .map_err(AppError::internal)?;
    Ok(Json(NotificationsCountDto { count: c as u32 }))
}

#[derive(Deserialize)]
struct SseQuery {
    token: String,
}

async fn sse_notifications(
    State(state): State<AppState>,
    Query(q): Query<SseQuery>,
) -> Result<Sse<impl futures::Stream<Item = Result<Event, std::convert::Infallible>>>, AppError> {
    // Validate token from query
    // NOTE: SSE auth does not consult or touch the sessions table; it only verifies the JWT.
    let claims = jwt::decode_and_verify(&q.token, state.config.jwt_secret.as_bytes())
        .map_err(|_| AppError::unauthorized())?;
    // Access control
    crate::server::acl::validate_ws_access_from_claims(&claims)?;

    use futures::StreamExt;
    use tokio_stream::wrappers::BroadcastStream;

    let mut rx = state.notif_tx.subscribe();
    // Prepare initial snapshot
    let mut init_items: Vec<ServerEvent> = Vec::new();
    if claims.role == Role::Parent {
        if let Ok(c) = state.store.pending_submissions_count().await {
            init_items.push(ServerEvent::PendingCount { count: c as u32 });
        }
    } else if claims.role == Role::Child
        && let Some(cid) = claims.child_id.clone()
    {
        let child_mutex = state.child_mutex(&cid).await;
        let _guard = child_mutex.lock().await;
        if let Ok(status) = state.publish_child_status(&cid).await {
            init_items.push(status.event(&cid));
        }
        // Subscribe under the child mutex, after the snapshot, to avoid stale queued events.
        rx = state.notif_tx.subscribe();
    }

    let bstream = BroadcastStream::new(rx)
        .filter_map(move |msg| {
            let claims2 = claims.clone();
            futures::future::ready(match msg {
                Ok(ev) => match (&claims.role, &ev) {
                    (Role::Parent, _) => Some(ev),
                    (Role::Child, ServerEvent::RemainingUpdated { child_id, .. }) => {
                        if let Some(cid) = &claims2.child_id {
                            if cid == child_id { Some(ev) } else { None }
                        } else {
                            None
                        }
                    }
                    (Role::Child, ServerEvent::PendingCount { .. }) => None,
                },
                Err(_) => None,
            })
        })
        .map(|ev| Ok(Event::default().data(serde_json::to_string(&ev).unwrap())));

    let init_stream = futures::stream::iter(
        init_items
            .into_iter()
            .map(|ev| Ok(Event::default().data(serde_json::to_string(&ev).unwrap()))),
    );
    let stream = init_stream
        .chain(bstream)
        .take_until(state.shutdown.clone().cancelled_owned());
    Ok(Sse::new(stream))
}

async fn api_list_notifications(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
) -> Result<Json<Vec<NotificationItemDto>>, AppError> {
    if auth.claims.role != Role::Parent {
        return Err(AppError::forbidden());
    }
    let rows = state
        .store
        .list_pending_submissions()
        .await
        .map_err(AppError::internal)?;
    let items = rows
        .into_iter()
        .map(|(s, c, t)| NotificationItemDto {
            id: s.id,
            kind: "task_submission".to_string(),
            child_id: c.id,
            child_display_name: c.display_name,
            task_id: t.id,
            task_name: t.name,
            submitted_at: chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
                s.submitted_at,
                chrono::Utc,
            )
            .to_rfc3339(),
        })
        .collect();
    Ok(Json(items))
}

async fn api_approve_submission(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    if auth.claims.role != Role::Parent {
        return Err(AppError::forbidden());
    }
    let result = state
        .store
        .approve_submission(id, &auth.claims.sub)
        .await
        .map_err(|error| match error {
            crate::storage::StorageError::InvalidInput(message) => AppError::bad_request(message),
            other => AppError::internal(other),
        })?;
    if let Some((child_id, _)) = result {
        let child_mutex = state.child_mutex(&child_id).await;
        let _child_guard = child_mutex.lock().await;
        state.publish_child_status(&child_id).await?;
        if let Ok(c) = state.store.pending_submissions_count().await {
            let event = ServerEvent::PendingCount { count: c as u32 };
            state.dispatch_event(event);
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn api_discard_submission(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(id): Path<i32>,
) -> Result<StatusCode, AppError> {
    state
        .store
        .discard_submission(id)
        .await
        .map_err(AppError::internal)?;
    if let Ok(c) = state.store.pending_submissions_count().await {
        let event = ServerEvent::PendingCount { count: c as u32 };
        state.dispatch_event(event);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn api_submit_task(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
    Path(p): Path<ChildTaskPath>,
) -> Result<StatusCode, AppError> {
    // child can submit only for own id
    if auth.claims.role != Role::Child {
        return Err(AppError::forbidden());
    }
    match &auth.claims.child_id {
        Some(cid) if cid == &p.id => {}
        _ => return Err(AppError::forbidden()),
    }
    let created = state
        .store
        .submit_task(&p.id, &p.task_id, state.config.family_tz)
        .await
        .map_err(|error| match error {
            crate::storage::StorageError::InvalidInput(message) => AppError::bad_request(message),
            other => AppError::internal(other),
        })?;
    if created && let Ok(c) = state.store.pending_submissions_count().await {
        let event = ServerEvent::PendingCount { count: c as u32 };
        state.dispatch_event(event);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct HeartbeatOptions {
    #[serde(default)]
    defer_future: bool,
}

async fn api_device_heartbeat(
    State(state): State<AppState>,
    Extension(_auth): Extension<AuthCtx>,
    Path(p): Path<ChildDevicePath>,
    Query(options): Query<HeartbeatOptions>,
    Json(mut body): Json<api::HeartbeatReq>,
) -> Result<Json<api::HeartbeatResp>, AppError> {
    // Lock the child ID to avoid concurrent updates
    let child_mutex = state.child_mutex(&p.id).await;
    let _child_guard = child_mutex.lock().await;

    let now = chrono::Utc::now();
    let server_time_ms = now.timestamp_millis();
    let minute = server_time_ms / 60_000;
    if body.minutes.is_empty() || body.minutes.iter().any(|m| *m > minute + 5) {
        return Err(AppError::bad_request("Invalid observed minutes"));
    }
    if options.defer_future {
        body.minutes.retain(|m| *m <= minute);
    }
    if !body.minutes.is_empty() {
        state
            .store
            .process_usage_minutes(&p.id, &p.device_id, &body.minutes)
            .await
            .map_err(|err| match err {
                crate::storage::StorageError::InvalidInput(msg) => AppError::bad_request(msg),
                other => AppError::internal(other),
            })?;
    }
    let status = state.publish_status_at(&p.id, now).await?;

    Ok(Json(api::HeartbeatResp {
        server_time_ms: Some(server_time_ms),
        remaining_minutes: status.usable,
        balance: status.debt,
        blocked_by_tasks: false,
    }))
}

async fn api_child_register(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
    Path(p): Path<ChildPathId>,
    Json(body): Json<api::ClientRegisterReq>,
) -> Result<Json<api::ClientRegisterResp>, AppError> {
    // Ensure child exists in DB
    let exists = state
        .store
        .child_exists(&p.id)
        .await
        .map_err(AppError::internal)?;
    if !exists {
        return Err(AppError::not_found(format!("child not found: {}", p.id)));
    }
    let device_id = body.device_id.clone();
    let child_username = state
        .config
        .users
        .iter()
        .find(|u| u.role == Role::Child && u.child_id.as_deref() == Some(p.id.as_str()))
        .map(|u| u.username.clone())
        .ok_or_else(|| {
            tracing::error!(child_id = %p.id, "register: no child user configured for id");
            AppError::internal("child login not configured")
        })?;
    let token = auth::issue_jwt_for_user(
        &state,
        &child_username,
        Role::Child,
        Some(p.id.clone()),
        Some(device_id.clone()),
        &auth.claims.tenant_id,
    )
    .await?;
    Ok(Json(api::ClientRegisterResp {
        token,
        child_id: p.id,
        device_id,
    }))
}

// JwtClaims moved to auth module

async fn api_auth_login(
    State(state): State<AppState>,
    connect_info: axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(body): Json<api::AuthReq>,
) -> Result<Json<api::AuthResp>, AppError> {
    // Rate-limit by client IP
    let client_ip = connect_info.0.ip();
    if let Err(retry_after) = state.login_limiter.check_rate_limit(client_ip) {
        tracing::warn!(ip=%client_ip, retry_after, "login: rate limited");
        return Err(AppError::TooManyRequests {
            retry_after_secs: retry_after,
        });
    }

    // Find user in config
    let user = state
        .config
        .users
        .iter()
        .find(|u| u.username == body.username)
        .ok_or_else(|| {
            tracing::warn!(username=%body.username, "login: unknown username");
            AppError::unauthorized()
        })?;
    if !verify(&body.password, &user.password_hash).map_err(|e| {
        tracing::error!(username=%body.username, error=%e, "login: bcrypt verify failed");
        AppError::internal(e)
    })? {
        tracing::warn!(username=%body.username, "login: invalid password");
        return Err(AppError::unauthorized());
    }
    // For child role, ensure child_id provided
    if user.role == Role::Child && user.child_id.is_none() {
        tracing::error!(username=%body.username, "login: child user missing child_id in config");
        return Err(AppError::internal("child user missing child_id"));
    }
    let token = auth::issue_jwt_for_user(
        &state,
        &user.username,
        user.role,
        user.child_id.clone(),
        None,
        &state.config.tenant_id,
    )
    .await?;
    Ok(Json(api::AuthResp { token }))
}

async fn api_auth_renew(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthCtx>,
) -> Result<Json<api::AuthResp>, AppError> {
    let claims = auth.claims;
    let token = auth::issue_jwt_for_user(
        &state,
        &claims.sub,
        claims.role,
        claims.child_id.clone(),
        claims.device_id.clone(),
        &claims.tenant_id,
    )
    .await?;

    match state.store.delete_session(&claims.jti).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(jti = %claims.jti, "auth renew: previous session missing");
        }
        Err(e) => {
            tracing::error!(jti = %claims.jti, error = %e, "auth renew: failed to delete session");
            if let Ok(new_claims) = jwt::decode_unverified(&token) {
                let _ = state.store.delete_session(&new_claims.jti).await;
            }
            return Err(AppError::internal(e));
        }
    }

    Ok(Json(api::AuthResp { token }))
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    Unauthorized,
    Forbidden,
    CalendarConflict,
    NotFound(String),
    TooManyRequests { retry_after_secs: u64 },
    Internal(String),
}

impl AppError {
    fn bad_request<T: Into<String>>(msg: T) -> Self {
        Self::BadRequest(msg.into())
    }
    fn unauthorized() -> Self {
        Self::Unauthorized
    }
    fn forbidden() -> Self {
        Self::Forbidden
    }
    fn not_found<T: Into<String>>(msg: T) -> Self {
        Self::NotFound(msg.into())
    }
    fn internal<E: std::fmt::Display>(e: E) -> Self {
        Self::Internal(e.to_string())
    }
}

impl axum::response::IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        let (status, msg, kind, detail, extra_headers) = match self {
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m, "bad_request", None, None),
            AppError::CalendarConflict => (
                StatusCode::CONFLICT,
                "Calendar changed. Reload the plan and retry.".into(),
                "conflict",
                None,
                None,
            ),
            AppError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized".into(),
                "unauthorized",
                None,
                None,
            ),
            AppError::Forbidden => (
                StatusCode::FORBIDDEN,
                "forbidden".into(),
                "forbidden",
                None,
                None,
            ),
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, m, "not_found", None, None),
            AppError::TooManyRequests { retry_after_secs } => (
                StatusCode::TOO_MANY_REQUESTS,
                "too many requests".into(),
                "too_many_requests",
                None,
                Some(vec![(
                    HeaderName::from_static("retry-after"),
                    HeaderValue::from_str(&retry_after_secs.to_string())
                        .unwrap_or(HeaderValue::from_static("60")),
                )]),
            ),
            // Do not leak internal error details to clients, but log them
            AppError::Internal(m) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".into(),
                "internal",
                Some(m),
                None,
            ),
        };
        // Log 5xx at ERROR, 4xx at WARN (client errors are expected, not server failures)
        if let Some(detail) = &detail {
            if status.is_server_error() {
                tracing::error!(status = %status, kind = kind, message = %msg, detail = %detail, "request failed");
            } else {
                tracing::warn!(status = %status, kind = kind, message = %msg, detail = %detail, "request failed");
            }
        } else if status.is_server_error() {
            tracing::error!(status = %status, kind = kind, message = %msg, "request failed");
        } else {
            tracing::warn!(status = %status, kind = kind, message = %msg, "request failed");
        }
        let body = axum::Json(ErrorBody { error: msg });
        let mut resp = (status, body).into_response();
        if let Some(headers) = extra_headers {
            for (name, value) in headers {
                resp.headers_mut().insert(name, value);
            }
        }
        resp
    }
}

#[derive(RustEmbed)]
#[folder = "../gamiscreen-web/dist/"]
struct WebAssets;

async fn serve_embedded(
    uri: axum::http::Uri,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let path = uri.path().trim_start_matches('/');
    // Do not serve frontend for API paths; return 404 so clients don't misinterpret as success.
    if path == "api" || path.starts_with("api/") {
        return Err((StatusCode::NOT_FOUND, "not found".to_string()));
    }
    let candidate = if path.is_empty() { "index.html" } else { path };
    let asset = WebAssets::get(candidate)
        .or_else(|| WebAssets::get("index.html"))
        .ok_or((StatusCode::NOT_FOUND, "asset not found".to_string()))?;

    let bytes = asset.data.into_owned();
    let mime = from_path(candidate).first_or_octet_stream();

    let mut resp = axum::response::Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(mime.as_ref())
            .unwrap_or(header::HeaderValue::from_static("application/octet-stream")),
    );
    Ok(resp)
}
