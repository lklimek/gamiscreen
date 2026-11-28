use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use chrono_tz::Tz;
use diesel::prelude::*;
use gamiscreen_shared::api::{CalendarMode, CalendarPlan, CalendarWindow};

use super::schema::calendar_versions as versions;
use super::{StorageError, Store, configure_sqlite_conn};

pub fn validate(plan: &mut CalendarPlan) -> Result<(), &'static str> {
    if plan.windows.len() > 512 {
        return Err("At most 512 windows are supported");
    }
    plan.windows
        .sort_by(|a, b| (&a.day, a.start).cmp(&(&b.day, b.start)));
    for (i, w) in plan.windows.iter().enumerate() {
        let weekday = matches!(w.day.as_str(), "1" | "2" | "3" | "4" | "5" | "6" | "7");
        let date =
            NaiveDate::parse_from_str(&w.day, "%Y-%m-%d").is_ok_and(|d| d.to_string() == w.day);
        if !(weekday || date) || w.start >= w.end || w.end > 1440 {
            return Err("Invalid day or time range");
        }
        if i > 0 && plan.windows[i - 1].day == w.day && plan.windows[i - 1].end > w.start {
            return Err("Windows on the same day overlap");
        }
    }
    Ok(())
}

pub fn mode_at(windows: &[CalendarWindow], timezone: Tz, utc: DateTime<Utc>) -> CalendarMode {
    let local = utc.with_timezone(&timezone);
    let date = local.date_naive().to_string();
    let weekday = local.weekday().number_from_monday().to_string();
    let minute = (local.hour() * 60 + local.minute()) as u16;
    let at = |key: &str| {
        let end = windows.partition_point(|w| (w.day.as_str(), w.start) <= (key, minute));
        end.checked_sub(1)
            .and_then(|i| windows.get(i))
            .filter(|w| w.day == key && minute < w.end)
            .map(|w| w.mode)
    };
    at(&date).or_else(|| at(&weekday)).unwrap_or_default()
}

/// Cap the legacy agent's usable minutes at a calendar transition.
pub fn usable_minutes(plan: &CalendarPlan, tz: Tz, now: DateTime<Utc>, credit: i32) -> i32 {
    let mut available = credit;
    for elapsed in 0..1440 {
        let time = now + chrono::Duration::minutes(i64::from(elapsed));
        match mode_at(&plan.windows, tz, time) {
            CalendarMode::Free => {}
            CalendarMode::Earned if available > 0 => available -= 1,
            _ => return elapsed,
        }
    }
    1440
}

pub(super) fn read_at(
    conn: &mut SqliteConnection,
    child: &str,
    minute: i64,
    fallback: Tz,
) -> Result<(CalendarPlan, Tz), StorageError> {
    let row = versions::table
        .filter(versions::child_id.eq(child))
        .filter(versions::effective_minute.le(minute))
        .order((versions::effective_minute.desc(), versions::id.desc()))
        .select((versions::id, versions::windows, versions::timezone))
        .first::<(i32, String, String)>(conn)
        .optional()?;
    match row {
        Some((revision, json, zone)) => Ok((
            CalendarPlan {
                revision,
                windows: serde_json::from_str(&json)?,
            },
            zone.parse()
                .map_err(|_| StorageError::InvalidInput("Unknown calendar timezone".into()))?,
        )),
        None => Ok((CalendarPlan::default(), fallback)),
    }
}

/// Settle each child's observed minute once, including legacy reports that are now due.
/// Called inside the caller's immediate transaction so access and accounting agree.
pub(super) fn settle_due(
    conn: &mut SqliteConnection,
    child: &str,
    minute: i64,
    mut observations: Vec<(i64, String)>,
) -> Result<i32, StorageError> {
    use super::models::NewUsageMinute;
    use super::schema::{
        accounted_minutes as account, balances, deferred_observations as pending, usage_minutes,
    };
    let due = pending::table
        .filter(pending::child_id.eq(child))
        .filter(pending::minute_ts.le(minute));
    let queued = due
        .select((pending::minute_ts, pending::device_id))
        .load::<(i64, String)>(conn)?;
    if !queued.is_empty() {
        diesel::delete(due).execute(conn)?;
        observations.extend(queued);
    }
    let initial = balances::table
        .find(child)
        .select(balances::minutes_remaining)
        .first::<i32>(conn)?;
    let mut credit = initial;
    observations.sort_unstable();
    observations.dedup();
    for (m, device) in observations {
        let observation = NewUsageMinute {
            child_id: child,
            minute_ts: m,
            device_id: &device,
        };
        diesel::insert_into(usage_minutes::table)
            .values(&observation)
            .on_conflict_do_nothing()
            .execute(conn)?;
        let (plan, zone) = read_at(conn, child, m, chrono_tz::UTC)?;
        let instant = chrono::DateTime::from_timestamp(m * 60, 0)
            .ok_or_else(|| StorageError::InvalidInput("Invalid minute".into()))?;
        let mode = mode_at(&plan.windows, zone, instant);
        let label = match mode {
            CalendarMode::Free => "free",
            CalendarMode::Earned => "earned",
            CalendarMode::Blocked => "blocked",
        };
        let cost = i32::from(mode == CalendarMode::Earned && credit > 0);
        let inserted = diesel::insert_into(account::table)
            .values((
                account::child_id.eq(child),
                account::minute_ts.eq(m),
                account::mode.eq(label),
                account::charged.eq(cost),
            ))
            .on_conflict_do_nothing()
            .execute(conn)?;
        if inserted != 0 {
            credit -= cost;
        }
    }
    if credit != initial {
        diesel::update(balances::table.find(child))
            .set(balances::minutes_remaining.eq(credit))
            .execute(conn)?;
    }
    Ok(credit)
}

#[derive(Default)]
pub struct DailyUsage {
    pub total: i32,
    pub free: i32,
    pub earned: i32,
    pub blocked: i32,
    pub charged: i32,
}

impl Store {
    pub async fn daily_usage(
        &self,
        child: String,
        zone: Tz,
        now: DateTime<Utc>,
    ) -> Result<DailyUsage, StorageError> {
        use super::schema::accounted_minutes as a;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            let minute = now.timestamp() / 60;
            let today = now.with_timezone(&zone).date_naive();
            let rows = a::table
                .filter(a::child_id.eq(child))
                .filter(a::minute_ts.between(minute - 26 * 60, minute))
                .select((a::minute_ts, a::mode, a::charged))
                .load::<(i64, String, i32)>(&mut conn)?;
            let mut usage = DailyUsage::default();
            for (minute, mode, cost) in rows {
                if DateTime::from_timestamp(minute * 60, 0)
                    .is_some_and(|ts| ts.with_timezone(&zone).date_naive() == today)
                {
                    usage.total += 1;
                    usage.charged += cost;
                    match mode.as_str() {
                        "free" => usage.free += 1,
                        "earned" => usage.earned += 1,
                        "blocked" => usage.blocked += 1,
                        _ => {}
                    }
                }
            }
            Ok(usage)
        })
        .await?
    }

    pub async fn current_credit(
        &self,
        child: String,
        minute: i64,
    ) -> Result<(i32, bool), StorageError> {
        use super::schema::accounted_minutes as a;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| {
                let credit = settle_due(conn, &child, minute, Vec::new())?;
                let paid = a::table
                    .find((&child, minute))
                    .select(a::charged)
                    .first::<i32>(conn)
                    .optional()?
                    .unwrap_or(0)
                    > 0;
                Ok((credit, paid))
            })
        })
        .await?
    }
    pub async fn calendar(
        &self,
        child: String,
        tz: Tz,
    ) -> Result<(CalendarPlan, Tz), StorageError> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            read_at(&mut *pool.get()?, &child, Utc::now().timestamp() / 60, tz)
        })
        .await?
    }
    pub async fn save_calendar(
        &self,
        child: String,
        plan: CalendarPlan,
        tz: Tz,
    ) -> Result<bool, StorageError> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| {
                let minute = Utc::now().timestamp() / 60;
                if read_at(conn, &child, minute, tz)?.0.revision != plan.revision {
                    return Ok(false);
                }
                diesel::insert_into(versions::table)
                    .values((
                        versions::child_id.eq(child),
                        versions::effective_minute.eq(minute),
                        versions::timezone.eq(tz.name()),
                        versions::windows.eq(serde_json::to_string(&plan.windows)?),
                    ))
                    .execute(conn)?;
                Ok(true)
            })
        })
        .await?
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_overrides_only_its_half_open_window() {
        let plan = CalendarPlan {
            revision: 1,
            windows: vec![
                CalendarWindow {
                    day: "1".into(),
                    start: 600,
                    end: 660,
                    mode: CalendarMode::Free,
                },
                CalendarWindow {
                    day: "2026-11-30".into(),
                    start: 620,
                    end: 630,
                    mode: CalendarMode::Earned,
                },
            ],
        };
        for (minute, expected) in [
            (599, CalendarMode::Blocked),
            (600, CalendarMode::Free),
            (620, CalendarMode::Earned),
            (630, CalendarMode::Free),
            (660, CalendarMode::Blocked),
        ] {
            let ts = DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z")
                .unwrap()
                .to_utc()
                + chrono::Duration::minutes(minute);
            assert_eq!(mode_at(&plan.windows, chrono_tz::UTC, ts), expected);
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use gamiscreen_shared::domain::Child;

    use super::*;

    fn window(day: &str, start: u16, end: u16, mode: CalendarMode) -> CalendarWindow {
        CalendarWindow {
            day: day.into(),
            start,
            end,
            mode,
        }
    }
    #[test]
    fn free_and_earned_continue_until_credit_or_schedule_ends() {
        use CalendarMode::*;
        let now = DateTime::parse_from_rfc3339("2026-11-30T09:59:45Z")
            .unwrap()
            .to_utc();
        let plan = CalendarPlan {
            revision: 1,
            windows: vec![
                window("1", 599, 600, Free),
                window("1", 600, 605, Earned),
                window("1", 605, 607, Free),
            ],
        };
        assert_eq!(usable_minutes(&plan, chrono_tz::UTC, now, 0), 1);
        assert_eq!(usable_minutes(&plan, chrono_tz::UTC, now, 2), 3);
        assert_eq!(usable_minutes(&plan, chrono_tz::UTC, now, 5), 8);
    }
    #[test]
    fn invalid_windows_and_overlap_are_rejected() {
        use CalendarMode::*;
        for windows in [
            vec![window("2026-02-30", 10, 20, Free)],
            vec![window("1", 9, 1441, Free)],
            vec![window("1", 8, 8, Free)],
            vec![window("1", 10, 20, Free), window("1", 18, 22, Earned)],
        ] {
            assert!(
                validate(&mut CalendarPlan {
                    revision: 0,
                    windows
                })
                .is_err()
            );
        }
    }
    #[test]
    fn repeated_local_hour_has_two_observable_utc_minutes() {
        let plan = [window("7", 120, 180, CalendarMode::Free)];
        for instant in ["2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z"] {
            assert_eq!(
                mode_at(
                    &plan,
                    chrono_tz::Europe::Warsaw,
                    DateTime::parse_from_rfc3339(instant).unwrap().to_utc()
                ),
                CalendarMode::Free
            );
        }
    }
    #[tokio::test]
    async fn late_usage_uses_historical_mode_and_only_charges_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::connect_sqlite(dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        store
            .seed_from_config(
                &[Child {
                    id: "kid".into(),
                    display_name: "Kid".into(),
                }],
                &[],
            )
            .await
            .unwrap();
        store
            .add_reward_minutes("kid", 1, None, None, false, None)
            .await
            .unwrap();
        let now = Utc::now().timestamp() / 60;
        for (start, mode) in [
            (now - 4, CalendarMode::Free),
            (now - 2, CalendarMode::Earned),
        ] {
            let windows = (1..=7)
                .map(|d| window(&d.to_string(), 0, 1440, mode))
                .collect::<Vec<_>>();
            diesel::insert_into(versions::table)
                .values((
                    versions::child_id.eq("kid"),
                    versions::effective_minute.eq(start),
                    versions::timezone.eq("UTC"),
                    versions::windows.eq(serde_json::to_string(&windows).unwrap()),
                ))
                .execute(&mut store.pool.get().unwrap())
                .unwrap();
        }
        assert_eq!(
            store
                .process_usage_minutes("kid", "pc", &[now - 5, now - 4])
                .await
                .unwrap(),
            1
        );
        let same_minute = [now - 2];
        let (a, b) = tokio::join!(
            store.process_usage_minutes("kid", "pc", &same_minute),
            store.process_usage_minutes("kid", "laptop", &same_minute)
        );
        assert_eq!((a.unwrap(), b.unwrap()), (0, 0));
        assert_eq!(
            store
                .process_usage_minutes("kid", "pc", &[now - 1])
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store.list_usage_minutes("kid", now - 5, now).await.unwrap(),
            vec![now - 5, now - 4, now - 2, now - 1]
        );
        use super::super::schema::accounted_minutes as a;
        let rows = a::table
            .order(a::minute_ts)
            .select((a::mode, a::charged))
            .load::<(String, i32)>(&mut store.pool.get().unwrap())
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("blocked".into(), 0),
                ("free".into(), 0),
                ("earned".into(), 1),
                ("earned".into(), 0)
            ]
        );
    }
}
