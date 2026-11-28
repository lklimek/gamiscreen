use axum::Json;
use axum::extract::{Path, State};
use chrono::Utc;
use gamiscreen_shared::api::{CalendarPlan, CalendarView};

use super::{AppError, AppState};
use crate::storage::calendar::{mode_at, validate};

async fn snapshot(state: &AppState, child: &str) -> Result<Json<CalendarView>, AppError> {
    if !state
        .store
        .child_exists(child)
        .await
        .map_err(AppError::internal)?
    {
        return Err(AppError::not_found("Unknown child"));
    }
    let (plan, zone) = state
        .store
        .calendar(child.to_owned(), state.config.family_tz)
        .await
        .map_err(AppError::internal)?;
    let now = Utc::now();
    let (credit_minutes, paid) = state
        .store
        .current_credit(child.into(), now.timestamp() / 60)
        .await
        .map_err(AppError::internal)?;
    let usage = state
        .store
        .daily_usage(child.into(), zone, now)
        .await
        .map_err(AppError::internal)?;
    Ok(Json(CalendarView {
        allowed: match mode_at(&plan.windows, zone, now) {
            gamiscreen_shared::api::CalendarMode::Free => true,
            gamiscreen_shared::api::CalendarMode::Blocked => false,
            gamiscreen_shared::api::CalendarMode::Earned => credit_minutes > 0 || paid,
        },
        mode: mode_at(&plan.windows, zone, now),
        plan,
        timezone: zone.name().into(),
        credit_minutes,
        today_minutes: usage.total,
        today_free: usage.free,
        today_earned: usage.earned,
        today_blocked: usage.blocked,
        today_charged: usage.charged,
    }))
}

pub(super) async fn view(
    State(state): State<AppState>,
    Path(child): Path<String>,
) -> Result<Json<CalendarView>, AppError> {
    snapshot(&state, &child).await
}

pub(super) async fn update(
    State(state): State<AppState>,
    Path(child): Path<String>,
    Json(mut plan): Json<CalendarPlan>,
) -> Result<axum::http::StatusCode, AppError> {
    validate(&mut plan).map_err(AppError::bad_request)?;
    let lock = state.child_mutex(&child).await;
    let _guard = lock.lock().await;
    if !state
        .store
        .child_exists(&child)
        .await
        .map_err(AppError::internal)?
    {
        return Err(AppError::not_found("Unknown child"));
    }
    if !state
        .store
        .save_calendar(child.clone(), plan, state.config.family_tz)
        .await
        .map_err(AppError::internal)?
    {
        return Err(AppError::CalendarConflict);
    }
    if let Err(err) = state.publish_child_status(&child).await {
        tracing::warn!(
            ?err,
            child,
            "Calendar saved; devices will refresh at the next poll"
        );
    }
    Ok(axum::http::StatusCode::NO_CONTENT)
}
