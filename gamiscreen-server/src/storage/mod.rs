pub mod calendar;
pub mod models;
pub mod schema;

use chrono::{Datelike, NaiveDateTime, Timelike, Utc};
use chrono_tz::Tz;
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, Pool};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};
use models::{
    Child, NewChild, NewPushSubscription, NewReward, NewSession, NewTask, NewTaskAssignment,
    PushSubscription, Session, Task,
};
use tracing::{info, trace};
use uuid::Uuid;

/// Generate a human-readable task ID from the task name.
///
/// The ID is composed of the slugified name plus an 8-character hex suffix
/// derived from a UUID v4, e.g. `homework-a1b2c3d4`.
pub fn generate_task_id(name: &str) -> String {
    let slug_part = slug::slugify(name);
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    if slug_part.is_empty() {
        // Fallback for names that slugify to empty (e.g. all-emoji names)
        format!("task-{suffix}")
    } else {
        format!("{slug_part}-{suffix}")
    }
}

/// Structured error type for all storage operations.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("calendar serialization error: {0}")]
    CalendarJson(#[from] serde_json::Error),
    /// A Diesel ORM error (query failure, constraint violation, etc.)
    #[error("database error: {0}")]
    Database(#[from] diesel::result::Error),

    /// Failed to acquire or build a connection from the pool.
    #[error("pool error: {0}")]
    Pool(#[from] diesel::r2d2::PoolError),

    /// A `spawn_blocking` task panicked or was cancelled.
    #[error("task error: {0}")]
    Task(#[from] tokio::task::JoinError),

    /// A database migration failed to apply.
    #[error("migration error: {0}")]
    Migration(String),

    /// The caller supplied invalid input.
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

#[derive(Clone)]
pub struct Store {
    pool: Pool<ConnectionManager<SqliteConnection>>,
}

impl Store {
    pub async fn connect_sqlite(path: &str) -> Result<Self, StorageError> {
        let url = path.to_string();
        let manager = ConnectionManager::<SqliteConnection>::new(url);
        let pool = Pool::builder().max_size(8).build(manager)?;

        // Run pending Diesel migrations on startup (auto-init empty DBs)
        {
            let pool_clone = pool.clone();
            tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
                const MIGRATIONS: EmbeddedMigrations = embed_migrations!();
                let mut conn = pool_clone.get()?;
                configure_sqlite_conn(&mut conn)?;
                conn.run_pending_migrations(MIGRATIONS)
                    .map_err(|e| StorageError::Migration(e.to_string()))?;
                Ok(())
            })
            .await??;
        }

        Ok(Store { pool })
    }

    /// Seed children and tasks from config.
    ///
    /// This is a convenience wrapper that calls `seed_children_from_config` and
    /// `migrate_yaml_tasks_to_db`. Kept for backward compatibility with tests.
    pub async fn seed_from_config(
        &self,
        cfg_children: &[gamiscreen_shared::domain::Child],
        cfg_tasks: &[gamiscreen_shared::domain::Task],
    ) -> Result<(), StorageError> {
        self.seed_children_from_config(cfg_children).await?;
        self.migrate_yaml_tasks_to_db(cfg_tasks).await?;
        Ok(())
    }

    pub async fn list_children(&self) -> Result<Vec<Child>, StorageError> {
        use schema::children::dsl::*;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<Child>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(children
                .order(display_name.asc())
                .load::<Child>(&mut conn)?)
        })
        .await?
    }

    pub async fn upsert_push_subscription(
        &self,
        tenant_id: &str,
        child_id: &str,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
    ) -> Result<PushSubscription, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        let child_owned = child_id.to_string();
        let endpoint_owned = endpoint.to_string();
        let p256dh_owned = p256dh.to_string();
        let auth_owned = auth.to_string();
        trace!(
            child_id = %child_owned,
            endpoint = %endpoint_owned,
            "upsert_push_subscription starting"
        );
        tokio::task::spawn_blocking(move || -> Result<PushSubscription, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let now = Utc::now().naive_utc();
            let new_row = NewPushSubscription {
                tenant_id: &tenant_owned,
                child_id: &child_owned,
                endpoint: &endpoint_owned,
                p256dh: &p256dh_owned,
                auth: &auth_owned,
                created_at: now,
                updated_at: now,
            };
            diesel::insert_into(ps::push_subscriptions)
                .values(&new_row)
                .on_conflict(ps::endpoint)
                .do_update()
                .set((
                    ps::tenant_id.eq(&tenant_owned),
                    ps::child_id.eq(&child_owned),
                    ps::p256dh.eq(&p256dh_owned),
                    ps::auth.eq(&auth_owned),
                    ps::updated_at.eq(now),
                    ps::last_error.eq::<Option<String>>(None::<String>),
                    ps::last_success_at
                        .eq::<Option<chrono::NaiveDateTime>>(None::<chrono::NaiveDateTime>),
                ))
                .execute(&mut conn)?;
            Ok(ps::push_subscriptions
                .filter(ps::tenant_id.eq(&tenant_owned))
                .filter(ps::endpoint.eq(&endpoint_owned))
                .first::<PushSubscription>(&mut conn)?)
        })
        .await?
    }

    pub async fn list_push_subscriptions_for_child(
        &self,
        tenant_id: &str,
        child_id: &str,
    ) -> Result<Vec<PushSubscription>, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        let child_owned = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<PushSubscription>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(ps::push_subscriptions
                .filter(ps::tenant_id.eq(&tenant_owned))
                .filter(ps::child_id.eq(&child_owned))
                .order(ps::created_at.asc())
                .load::<PushSubscription>(&mut conn)?)
        })
        .await?
    }

    pub async fn list_all_push_subscriptions(
        &self,
        tenant_id: &str,
    ) -> Result<Vec<PushSubscription>, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<PushSubscription>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(ps::push_subscriptions
                .filter(ps::tenant_id.eq(&tenant_owned))
                .order(ps::created_at.asc())
                .load::<PushSubscription>(&mut conn)?)
        })
        .await?
    }

    pub async fn push_subscription_count_for_child(
        &self,
        tenant_id: &str,
        child_id: &str,
    ) -> Result<i64, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        let child_owned = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<i64, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(ps::push_subscriptions
                .filter(ps::tenant_id.eq(&tenant_owned))
                .filter(ps::child_id.eq(&child_owned))
                .count()
                .get_result::<i64>(&mut conn)?)
        })
        .await?
    }

    pub async fn get_push_subscription_by_endpoint(
        &self,
        tenant_id: &str,
        endpoint: &str,
    ) -> Result<Option<PushSubscription>, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        let endpoint_owned = endpoint.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<PushSubscription>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(ps::push_subscriptions
                .filter(ps::tenant_id.eq(&tenant_owned))
                .filter(ps::endpoint.eq(&endpoint_owned))
                .first::<PushSubscription>(&mut conn)
                .optional()?)
        })
        .await?
    }

    pub async fn delete_push_subscription(
        &self,
        tenant_id: &str,
        child_id: &str,
        endpoint: &str,
    ) -> Result<bool, StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let tenant_owned = tenant_id.to_string();
        let child_owned = child_id.to_string();
        let endpoint_owned = endpoint.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let deleted = diesel::delete(
                ps::push_subscriptions
                    .filter(ps::tenant_id.eq(&tenant_owned))
                    .filter(ps::child_id.eq(&child_owned))
                    .filter(ps::endpoint.eq(&endpoint_owned)),
            )
            .execute(&mut conn)?;
            Ok(deleted > 0)
        })
        .await?
    }

    pub async fn mark_push_delivery_result(
        &self,
        id: i32,
        success: bool,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        use schema::push_subscriptions::dsl as ps;
        let pool = self.pool.clone();
        let error_owned = error.map(|s| s.to_string());
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let now = Utc::now().naive_utc();
            if success {
                diesel::update(ps::push_subscriptions.filter(ps::id.eq(id)))
                    .set((
                        ps::updated_at.eq(now),
                        ps::last_success_at.eq(Some(now)),
                        ps::last_error.eq::<Option<String>>(None::<String>),
                    ))
                    .execute(&mut conn)?;
            } else {
                diesel::update(ps::push_subscriptions.filter(ps::id.eq(id)))
                    .set((
                        ps::updated_at.eq(now),
                        ps::last_error.eq(error_owned.as_deref()),
                    ))
                    .execute(&mut conn)?;
            }
            Ok(())
        })
        .await?
    }

    pub async fn child_exists(&self, child: &str) -> Result<bool, StorageError> {
        use schema::children::dsl::*;
        let pool = self.pool.clone();
        let child_id = child.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let count: i64 = children
                .filter(id.eq(&child_id))
                .count()
                .get_result(&mut conn)?;
            Ok(count > 0)
        })
        .await?
    }

    pub async fn list_tasks(&self) -> Result<Vec<Task>, StorageError> {
        use schema::tasks::dsl::*;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<Task>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(tasks
                .filter(deleted_at.is_null())
                .order((priority.asc(), name.asc()))
                .load::<Task>(&mut conn)?)
        })
        .await?
    }

    /// List all non-deleted tasks with their child assignments in two queries
    /// (avoids N+1 per-task lookups).
    pub async fn list_tasks_with_assignments(
        &self,
    ) -> Result<Vec<(Task, Vec<String>)>, StorageError> {
        use schema::tasks::dsl::*;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<(Task, Vec<String>)>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;

            let all_tasks: Vec<Task> = tasks
                .filter(deleted_at.is_null())
                .order((priority.asc(), name.asc()))
                .load::<Task>(&mut conn)?;

            let task_ids: Vec<&str> = all_tasks.iter().map(|t| t.id.as_str()).collect();

            // Fetch all assignments in one query
            let all_assignments: Vec<(String, String)> = schema::task_assignments::table
                .filter(schema::task_assignments::task_id.eq_any(&task_ids))
                .select((
                    schema::task_assignments::task_id,
                    schema::task_assignments::child_id,
                ))
                .load::<(String, String)>(&mut conn)?;

            // Group assignments by task_id
            let mut assignment_map: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for (tid, cid) in all_assignments {
                assignment_map.entry(tid).or_default().push(cid);
            }

            Ok(all_tasks
                .into_iter()
                .map(|t| {
                    let assigned = assignment_map.remove(&t.id).unwrap_or_default();
                    (t, assigned)
                })
                .collect())
        })
        .await?
    }

    /// Create a new task with optional child assignments.
    ///
    /// Generates a slug-based ID, derives `required` from `mandatory_days`,
    /// and inserts assignment rows if specific children are provided.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_task(
        &self,
        name_: &str,
        minutes_: i32,
        priority_: i32,
        mandatory_days_: i32,
        mandatory_start_time_: Option<&str>,
        assigned_children: Option<Vec<String>>,
    ) -> Result<Task, StorageError> {
        let pool = self.pool.clone();
        let name_owned = name_.to_string();
        let minutes_owned = minutes_;
        let priority_owned = priority_;
        let mandatory_days_owned = mandatory_days_;
        let mandatory_start_time_owned = mandatory_start_time_.map(|s| s.to_string());
        let children_owned = assigned_children;
        tokio::task::spawn_blocking(move || -> Result<Task, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| -> Result<Task, StorageError> {
                let task_id = generate_task_id(&name_owned);
                let required = mandatory_days_owned != 0;
                let now = Utc::now().naive_utc();
                let new_task = NewTask {
                    id: &task_id,
                    name: &name_owned,
                    minutes: minutes_owned,
                    required,
                    priority: priority_owned,
                    mandatory_days: mandatory_days_owned,
                    mandatory_start_time: mandatory_start_time_owned.as_deref(),
                    created_at: now,
                    updated_at: now,
                };
                diesel::insert_into(schema::tasks::table)
                    .values(&new_task)
                    .execute(conn)?;

                sync_task_assignments_inner(conn, &task_id, &children_owned)?;

                let task = schema::tasks::table
                    .filter(schema::tasks::id.eq(&task_id))
                    .first::<Task>(conn)?;
                Ok(task)
            })
        })
        .await?
    }

    /// Update an existing task. Returns error if task not found or soft-deleted.
    ///
    /// Replaces all fields and reassigns children.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_task(
        &self,
        id_: &str,
        name_: &str,
        minutes_: i32,
        priority_: i32,
        mandatory_days_: i32,
        mandatory_start_time_: Option<&str>,
        assigned_children: Option<Vec<String>>,
    ) -> Result<Task, StorageError> {
        let pool = self.pool.clone();
        let id_owned = id_.to_string();
        let name_owned = name_.to_string();
        let minutes_owned = minutes_;
        let priority_owned = priority_;
        let mandatory_days_owned = mandatory_days_;
        let mandatory_start_time_owned = mandatory_start_time_.map(|s| s.to_string());
        let children_owned = assigned_children;
        tokio::task::spawn_blocking(move || -> Result<Task, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| -> Result<Task, StorageError> {
                use schema::tasks::dsl::*;

                // Verify task exists and is not soft-deleted
                let existing: Option<Task> = tasks
                    .filter(id.eq(&id_owned))
                    .filter(deleted_at.is_null())
                    .first::<Task>(conn)
                    .optional()?;

                if existing.is_none() {
                    return Err(StorageError::InvalidInput(format!(
                        "task '{}' not found or deleted",
                        id_owned
                    )));
                }

                let now = Utc::now().naive_utc();
                let required_val = mandatory_days_owned != 0;

                diesel::update(tasks.filter(id.eq(&id_owned)))
                    .set((
                        name.eq(&name_owned),
                        minutes.eq(minutes_owned),
                        required.eq(required_val),
                        priority.eq(priority_owned),
                        mandatory_days.eq(mandatory_days_owned),
                        mandatory_start_time.eq(mandatory_start_time_owned.as_deref()),
                        updated_at.eq(now),
                    ))
                    .execute(conn)?;

                sync_task_assignments_inner(conn, &id_owned, &children_owned)?;

                let task = tasks.filter(id.eq(&id_owned)).first::<Task>(conn)?;
                Ok(task)
            })
        })
        .await?
    }

    /// Soft-delete a task and remove its pending submissions.
    ///
    /// Returns `true` if the task was found and deleted, `false` if not found.
    pub async fn soft_delete_task(&self, id_: &str) -> Result<bool, StorageError> {
        let pool = self.pool.clone();
        let id_owned = id_.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| -> Result<bool, StorageError> {
                use schema::tasks::dsl::*;

                let now = Utc::now().naive_utc();
                let updated =
                    diesel::update(tasks.filter(id.eq(&id_owned)).filter(deleted_at.is_null()))
                        .set(deleted_at.eq(Some(now)))
                        .execute(conn)?;

                if updated == 0 {
                    return Ok(false);
                }

                // Delete pending task_submissions for this task
                diesel::delete(
                    schema::task_submissions::table
                        .filter(schema::task_submissions::task_id.eq(&id_owned)),
                )
                .execute(conn)?;

                Ok(true)
            })
        })
        .await?
    }

    /// Get a task with its assigned child IDs. Empty vec means all children.
    ///
    /// Excludes soft-deleted tasks.
    pub async fn get_task_with_assignments(
        &self,
        id_: &str,
    ) -> Result<Option<(Task, Vec<String>)>, StorageError> {
        let pool = self.pool.clone();
        let id_owned = id_.to_string();
        tokio::task::spawn_blocking(
            move || -> Result<Option<(Task, Vec<String>)>, StorageError> {
                let mut conn = pool.get()?;
                configure_sqlite_conn(&mut conn)?;
                use schema::tasks::dsl::*;

                let task_opt: Option<Task> = tasks
                    .filter(id.eq(&id_owned))
                    .filter(deleted_at.is_null())
                    .first::<Task>(&mut conn)
                    .optional()?;

                let Some(task) = task_opt else {
                    return Ok(None);
                };

                let assigned: Vec<String> = schema::task_assignments::table
                    .filter(schema::task_assignments::task_id.eq(&id_owned))
                    .select(schema::task_assignments::child_id)
                    .load::<String>(&mut conn)?;

                Ok(Some((task, assigned)))
            },
        )
        .await?
    }

    /// List tasks assigned to a specific child (or all children), with last_done timestamp.
    ///
    /// A task is assigned to a child if it has no rows in `task_assignments` (meaning all
    /// children) or has a specific row matching the child_id. Excludes soft-deleted tasks.
    pub async fn list_tasks_for_child(
        &self,
        child_id_: &str,
    ) -> Result<Vec<(Task, Option<NaiveDateTime>)>, StorageError> {
        let pool = self.pool.clone();
        let child_owned = child_id_.to_string();
        tokio::task::spawn_blocking(
            move || -> Result<Vec<(Task, Option<NaiveDateTime>)>, StorageError> {
                let mut conn = pool.get()?;
                configure_sqlite_conn(&mut conn)?;

                // Get tasks that are either assigned to all children (no assignment rows)
                // or specifically assigned to this child
                let assigned_tasks: Vec<Task> = diesel::sql_query(
                    "SELECT t.id, t.name, t.minutes, t.required, t.priority, \
                     t.mandatory_days, t.mandatory_start_time, t.created_at, \
                     t.updated_at, t.deleted_at \
                     FROM tasks t \
                     WHERE t.deleted_at IS NULL \
                     AND (NOT EXISTS (SELECT 1 FROM task_assignments ta WHERE ta.task_id = t.id) \
                          OR EXISTS (SELECT 1 FROM task_assignments ta WHERE ta.task_id = t.id AND ta.child_id = ?)) \
                     ORDER BY t.priority ASC, t.name ASC",
                )
                .bind::<diesel::sql_types::Text, _>(&child_owned)
                .load::<Task>(&mut conn)?;

                // Fetch last done per task for this child
                use diesel::dsl::max;
                use schema::task_completions::dsl as tc;
                let rows: Vec<(String, Option<NaiveDateTime>)> = tc::task_completions
                    .filter(tc::child_id.eq(&child_owned))
                    .group_by(tc::task_id)
                    .select((tc::task_id, max(tc::done_at)))
                    .load::<(String, Option<NaiveDateTime>)>(&mut conn)?;
                let done_map: std::collections::HashMap<String, Option<NaiveDateTime>> =
                    rows.into_iter().collect();

                let out = assigned_tasks
                    .into_iter()
                    .map(|t| {
                        let ld = done_map.get(&t.id).cloned().unwrap_or(None);
                        (t, ld)
                    })
                    .collect();
                Ok(out)
            },
        )
        .await?
    }

    /// Task IDs submitted by this child and still awaiting parent approval.
    pub async fn pending_task_ids_for_child(
        &self,
        child_id_: &str,
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        use schema::task_submissions::dsl::*;
        let pool = self.pool.clone();
        let child = child_id_.to_string();
        tokio::task::spawn_blocking(move || -> Result<_, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(task_submissions
                .filter(child_id.eq(child))
                .select(task_id)
                .load::<String>(&mut conn)?
                .into_iter()
                .collect())
        })
        .await?
    }

    /// Seed children from config (always runs on startup).
    pub async fn seed_children_from_config(
        &self,
        cfg_children: &[gamiscreen_shared::domain::Child],
    ) -> Result<(), StorageError> {
        use schema::children;

        let pool = self.pool.clone();
        let children_owned = cfg_children.to_owned();
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;

            for c in &children_owned {
                let new_child = NewChild {
                    id: &c.id,
                    display_name: &c.display_name,
                };
                diesel::insert_into(children::table)
                    .values(&new_child)
                    .on_conflict(children::id)
                    .do_update()
                    .set(children::display_name.eq(new_child.display_name))
                    .execute(&mut conn)?;

                // Ensure every child has a balances row
                diesel::insert_into(schema::balances::table)
                    .values(schema::balances::child_id.eq(&c.id))
                    .on_conflict_do_nothing()
                    .execute(&mut conn)?;
            }

            Ok(())
        })
        .await?
    }

    /// Migrate tasks from YAML config to DB (runs only if no non-deleted tasks exist).
    ///
    /// Preserves original YAML IDs. Sets `priority = 2`, derives `mandatory_days`
    /// from `required`, and assigns to all children (no assignment rows).
    pub async fn migrate_yaml_tasks_to_db(
        &self,
        cfg_tasks: &[gamiscreen_shared::domain::Task],
    ) -> Result<(), StorageError> {
        use schema::tasks;

        let pool = self.pool.clone();
        let tasks_owned = cfg_tasks.to_owned();
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;

            // Check if any non-deleted tasks exist
            let existing_count: i64 = tasks::table
                .filter(tasks::deleted_at.is_null())
                .count()
                .get_result(&mut conn)?;

            if existing_count > 0 {
                info!(
                    count = existing_count,
                    "DB tasks exist, skipping YAML migration"
                );
                return Ok(());
            }

            if tasks_owned.is_empty() {
                return Ok(());
            }

            for t in &tasks_owned {
                let mandatory_days = if t.required { 127 } else { 0 };
                let mandatory_start_time = if t.required { Some("00:00") } else { None };
                let now = Utc::now().naive_utc();
                let new_task = NewTask {
                    id: &t.id,
                    name: &t.name,
                    minutes: t.minutes,
                    required: t.required,
                    priority: 2,
                    mandatory_days,
                    mandatory_start_time,
                    created_at: now,
                    updated_at: now,
                };
                diesel::insert_into(tasks::table)
                    .values(&new_task)
                    .on_conflict(tasks::id)
                    .do_nothing()
                    .execute(&mut conn)?;
            }

            info!(
                count = tasks_owned.len(),
                "Migrated tasks from YAML config to database"
            );
            Ok(())
        })
        .await?
    }

    pub async fn record_task_done(
        &self,
        child: &str,
        task: &str,
        by_username: &str,
    ) -> Result<(), StorageError> {
        let pool = self.pool.clone();
        let child = child.to_string();
        let task = task.to_string();
        let user = by_username.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            record_task_done_inner(&mut conn, &child, &task, &user)
        })
        .await?
    }

    pub async fn list_tasks_with_last_done(
        &self,
        child: &str,
    ) -> Result<Vec<(Task, Option<chrono::NaiveDateTime>)>, StorageError> {
        let pool = self.pool.clone();
        let child = child.to_string();
        tokio::task::spawn_blocking(
            move || -> Result<Vec<(Task, Option<chrono::NaiveDateTime>)>, StorageError> {
                let mut conn = pool.get()?;
                configure_sqlite_conn(&mut conn)?;
                // Fetch tasks
                use crate::storage::schema::tasks::dsl as t;
                let ts = t::tasks.order(t::name.asc()).load::<Task>(&mut conn)?;
                // Fetch last done per task for child using Diesel aggregates
                use diesel::dsl::max;

                use crate::storage::schema::task_completions::dsl as tc;
                let rows: Vec<(String, Option<chrono::NaiveDateTime>)> = tc::task_completions
                    .filter(tc::child_id.eq(&child))
                    .group_by(tc::task_id)
                    .select((tc::task_id, max(tc::done_at)))
                    .load::<(String, Option<chrono::NaiveDateTime>)>(&mut conn)?;
                let mut map: std::collections::HashMap<String, Option<chrono::NaiveDateTime>> =
                    std::collections::HashMap::new();
                for (tid, last) in rows {
                    map.insert(tid, last);
                }
                let out = ts
                    .into_iter()
                    .map(|t| {
                        let ld = map.get(&t.id).cloned().unwrap_or(None);
                        (t, ld)
                    })
                    .collect();
                Ok(out)
            },
        )
        .await?
    }

    // Task submissions (pending approvals)
    /// Records a pending submission; returns `false` if one is already pending.
    /// Rejects tasks the child already completed today in `family_tz`.
    pub async fn submit_task(
        &self,
        child: &str,
        task: &str,
        family_tz: Tz,
    ) -> Result<bool, StorageError> {
        use models::NewTaskSubmission;
        use schema::{task_completions, task_submissions};
        let pool = self.pool.clone();
        let c = child.to_string();
        let t = task.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| {
                use diesel::dsl::{exists, not};
                use schema::{task_assignments as ta, tasks};
                let available = tasks::table
                    .filter(tasks::id.eq(&t))
                    .filter(tasks::deleted_at.is_null())
                    .filter(
                        not(exists(ta::table.filter(ta::task_id.eq(&t)))).or(exists(
                            ta::table
                                .filter(ta::task_id.eq(&t))
                                .filter(ta::child_id.eq(&c)),
                        )),
                    );
                if !diesel::select(exists(available)).get_result::<bool>(conn)? {
                    return Err(StorageError::InvalidInput(
                        "task is not available to this child".into(),
                    ));
                }
                let last_done: Option<NaiveDateTime> = task_completions::table
                    .filter(task_completions::child_id.eq(&c))
                    .filter(task_completions::task_id.eq(&t))
                    .select(diesel::dsl::max(task_completions::done_at))
                    .first(conn)?;
                if is_completed_today(last_done, Utc::now().with_timezone(&family_tz)) {
                    return Err(StorageError::InvalidInput(
                        "task was already completed today".into(),
                    ));
                }
                let pending = task_submissions::table
                    .filter(task_submissions::child_id.eq(&c))
                    .filter(task_submissions::task_id.eq(&t));
                if diesel::select(exists(pending)).get_result::<bool>(conn)? {
                    return Ok(false);
                }
                let rec = NewTaskSubmission {
                    child_id: &c,
                    task_id: &t,
                };
                diesel::insert_into(task_submissions::table)
                    .values(&rec)
                    .execute(conn)?;
                Ok(true)
            })
        })
        .await?
    }

    pub async fn list_pending_submissions(
        &self,
    ) -> Result<Vec<(models::TaskSubmission, Child, Task)>, StorageError> {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(
            move || -> Result<Vec<(models::TaskSubmission, Child, Task)>, StorageError> {
                let mut conn = pool.get()?;
                configure_sqlite_conn(&mut conn)?;
                use crate::storage::schema::{children, task_submissions, tasks};
                let rows = task_submissions::table
                    .inner_join(children::table.on(children::id.eq(task_submissions::child_id)))
                    .inner_join(tasks::table.on(tasks::id.eq(task_submissions::task_id)))
                    .order(task_submissions::submitted_at.desc())
                    .select((
                        models::TaskSubmission::as_select(),
                        Child::as_select(),
                        Task::as_select(),
                    ))
                    .load::<(models::TaskSubmission, Child, Task)>(&mut conn)?;
                Ok(rows)
            },
        )
        .await?
    }

    pub async fn pending_submissions_count(&self) -> Result<i64, StorageError> {
        use schema::task_submissions::dsl as ts;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<i64, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(ts::task_submissions.count().get_result(&mut conn)?)
        })
        .await?
    }

    /// Approve a task submission: insert reward, record completion, delete submission.
    /// Returns (child_id, new_remaining) if a submission was found.
    pub async fn approve_submission(
        &self,
        submission_id: i32,
        approver: &str,
    ) -> Result<Option<(String, i32)>, StorageError> {
        let pool = self.pool.clone();
        let approver = approver.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<(String, i32)>, StorageError> {
            use crate::storage::schema::{balances, rewards, task_submissions, tasks};
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let mut result: Option<(String, i32)> = None;
            conn.immediate_transaction(|conn| -> Result<(), StorageError> {
                let rec: Option<(String, String, i32, String)> = task_submissions::table
                    .inner_join(tasks::table.on(tasks::id.eq(task_submissions::task_id)))
                    .filter(task_submissions::id.eq(submission_id))
                    .select((
                        task_submissions::child_id,
                        task_submissions::task_id,
                        tasks::minutes,
                        tasks::name,
                    ))
                    .first::<(String, String, i32, String)>(conn)
                    .optional()?;
                let Some((child_id, task_id, mins, task_name)) = rec else {
                    return Ok(());
                };

                if mins <= 0 {
                    return Err(StorageError::InvalidInput(
                        "Edit this task to award positive minutes first".into(),
                    ));
                }
                // Read current account_balance for debt tracking
                let account_balance: i32 = balances::table
                    .filter(balances::child_id.eq(&child_id))
                    .select(balances::account_balance)
                    .first(conn)?;

                let new_reward = NewReward {
                    child_id: &child_id,
                    task_id: Some(&task_id),
                    minutes: mins,
                    description: Some(&task_name),
                    is_borrowed: false,
                };
                let reward_id: i32 = diesel::insert_into(rewards::table)
                    .values(&new_reward)
                    .returning(rewards::id)
                    .get_result(conn)?;

                let (rem_delta, bal_delta) = apply_reward_to_balance(
                    conn,
                    &child_id,
                    mins,
                    false, // task approvals are never borrowed
                    account_balance,
                    reward_id,
                )?;

                diesel::update(balances::table.filter(balances::child_id.eq(&child_id)))
                    .set((
                        balances::minutes_remaining.eq(balances::minutes_remaining + rem_delta),
                        balances::account_balance.eq(balances::account_balance + bal_delta),
                    ))
                    .execute(conn)?;

                let new_remaining: i32 = balances::table
                    .filter(balances::child_id.eq(&child_id))
                    .select(balances::minutes_remaining)
                    .first(conn)?;
                record_task_done_inner(conn, &child_id, &task_id, &approver)?;
                result = Some((child_id, new_remaining));
                Ok(())
            })?;
            Ok(result)
        })
        .await?
    }

    pub async fn discard_submission(&self, submission_id: i32) -> Result<(), StorageError> {
        use schema::task_submissions::dsl as ts;
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let _ = diesel::delete(ts::task_submissions.filter(ts::id.eq(submission_id)))
                .execute(&mut conn)?;
            Ok(())
        })
        .await?
    }

    pub async fn list_rewards_for_child(
        &self,
        child: &str,
        page: usize,
        per_page: usize,
    ) -> Result<Vec<models::Reward>, StorageError> {
        let pool = self.pool.clone();
        let child = child.to_string();
        let page = page.max(1);
        let per_page = per_page.clamp(1, 1000) as i64;
        let offset = ((page as i64) - 1) * per_page;
        tokio::task::spawn_blocking(move || -> Result<Vec<models::Reward>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            use crate::storage::schema::rewards;
            // Only read from rewards; description is stored at creation time
            Ok(rewards::table
                .filter(rewards::child_id.eq(&child))
                .order(rewards::created_at.desc())
                .offset(offset)
                .limit(per_page)
                .select((
                    rewards::id,
                    rewards::child_id,
                    rewards::task_id,
                    rewards::minutes,
                    rewards::description,
                    rewards::created_at,
                    rewards::is_borrowed,
                ))
                .load::<models::Reward>(&mut conn)?)
        })
        .await?
    }

    pub async fn get_task_by_id(&self, id_: &str) -> Result<Option<Task>, StorageError> {
        use schema::tasks::dsl::*;
        let pool = self.pool.clone();
        let tid = id_.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Task>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(tasks
                .filter(id.eq(&tid))
                .filter(deleted_at.is_null())
                .first::<Task>(&mut conn)
                .optional()?)
        })
        .await?
    }

    /// Add a reward and optionally record task completion in a single transaction.
    ///
    /// When `task_completion` is `Some((task_id, approved_by))`, the task is marked
    /// done inside the same transaction as the reward, ensuring atomicity.
    pub async fn add_reward_minutes(
        &self,
        child_id: &str,
        mins: i32,
        task: Option<&str>,
        description: Option<&str>,
        is_borrowed: bool,
        task_completion: Option<(&str, &str)>,
    ) -> Result<i32, StorageError> {
        use schema::{balances, rewards};
        let pool = self.pool.clone();
        let child = child_id.to_string();
        let task_opt = task.map(|s| s.to_string());
        let description_opt = description.map(|s| s.to_string());
        let completion_opt = task_completion.map(|(tid, user)| (tid.to_string(), user.to_string()));
        tokio::task::spawn_blocking(move || -> Result<i32, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| -> Result<i32, StorageError> {
                if let Some(task_id) = &task_opt {
                    let active = schema::tasks::table
                        .filter(schema::tasks::id.eq(task_id))
                        .filter(schema::tasks::deleted_at.is_null());
                    if !diesel::select(diesel::dsl::exists(active)).get_result::<bool>(conn)? {
                        return Err(StorageError::InvalidInput(
                            "task is no longer available".into(),
                        ));
                    }
                }
                // Read current account_balance for debt tracking
                let account_balance: i32 = balances::table
                    .filter(balances::child_id.eq(&child))
                    .select(balances::account_balance)
                    .first(conn)?;

                // Insert reward row — is_borrowed is a display flag for "(lent)" labels in UI
                let new_reward = NewReward {
                    child_id: &child,
                    task_id: task_opt.as_deref(),
                    minutes: mins,
                    description: description_opt.as_deref(),
                    is_borrowed,
                };
                let reward_id: i32 = diesel::insert_into(rewards::table)
                    .values(&new_reward)
                    .returning(rewards::id)
                    .get_result(conn)?;

                let (rem_delta, bal_delta) = apply_reward_to_balance(
                    conn,
                    &child,
                    mins,
                    is_borrowed,
                    account_balance,
                    reward_id,
                )?;

                diesel::update(balances::table.filter(balances::child_id.eq(&child)))
                    .set((
                        balances::minutes_remaining.eq(balances::minutes_remaining + rem_delta),
                        balances::account_balance.eq(balances::account_balance + bal_delta),
                    ))
                    .execute(conn)?;

                if let Some((ref tid, ref user)) = completion_opt {
                    record_task_done_inner(conn, &child, tid, user)?;
                }

                let new_remaining: i32 = balances::table
                    .filter(balances::child_id.eq(&child))
                    .select(balances::minutes_remaining)
                    .first(conn)?;
                Ok(new_remaining)
            })
        })
        .await?
    }

    pub async fn process_usage_minutes(
        &self,
        child: &str,
        device: &str,
        minutes: &[i64],
    ) -> Result<i32, StorageError> {
        use schema::{balances, usage_minutes};

        use crate::storage::models::NewUsageMinute;
        if minutes.is_empty() {
            return Err(StorageError::InvalidInput(
                "no minutes provided".to_string(),
            ));
        }
        // Validate timestamp bounds to prevent retroactive inflation or
        // future-timestamp poisoning of screen-time accounting.
        let now_minute = Utc::now().timestamp() / 60;
        let window_past = 7 * 24 * 60; // 7 days back
        if minutes
            .iter()
            .any(|&m| m < now_minute - window_past || m > now_minute)
        {
            return Err(StorageError::InvalidInput(
                "minute timestamp out of acceptable range".to_string(),
            ));
        }
        let pool = self.pool.clone();
        let child_owned = child.to_string();
        let device_owned = device.to_string();
        let minutes_vec = minutes.to_vec();
        tokio::task::spawn_blocking(move || -> Result<i32, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            conn.immediate_transaction(|conn| -> Result<i32, StorageError> {
                use gamiscreen_shared::api::CalendarMode;
                use schema::accounted_minutes as account;

                let mut credit = balances::table
                    .find(&child_owned)
                    .select(balances::minutes_remaining)
                    .first::<i32>(conn)?;
                let mut minutes_vec = minutes_vec;
                minutes_vec.sort_unstable();
                minutes_vec.dedup();
                for m in minutes_vec {
                    let observation = NewUsageMinute {
                        child_id: &child_owned,
                        minute_ts: m,
                        device_id: &device_owned,
                    };
                    diesel::insert_into(usage_minutes::table)
                        .values(&observation)
                        .on_conflict_do_nothing()
                        .execute(conn)?;
                    let (plan, zone) = calendar::read_at(conn, &child_owned, m, chrono_tz::UTC)?;
                    let instant = chrono::DateTime::from_timestamp(m * 60, 0)
                        .ok_or_else(|| StorageError::InvalidInput("Invalid minute".into()))?;
                    let mode = calendar::mode_at(&plan.windows, zone, instant);
                    let label = match mode {
                        CalendarMode::Free => "free",
                        CalendarMode::Earned => "earned",
                        CalendarMode::Blocked => "blocked",
                    };
                    let cost = i32::from(mode == CalendarMode::Earned && credit > 0);
                    let inserted = diesel::insert_into(account::table)
                        .values((
                            account::child_id.eq(&child_owned),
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
                diesel::update(balances::table.find(&child_owned))
                    .set(balances::minutes_remaining.eq(credit))
                    .execute(conn)?;
                Ok(credit)
            })
        })
        .await?
    }

    pub async fn list_usage_minutes(
        &self,
        child: &str,
        minute_from: i64,
        minute_to: i64,
    ) -> Result<Vec<i64>, StorageError> {
        use schema::usage_minutes::dsl as um;
        if minute_to <= minute_from {
            return Ok(Vec::new());
        }
        let pool = self.pool.clone();
        let child_owned = child.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<i64>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(um::usage_minutes
                .filter(um::child_id.eq(&child_owned))
                .filter(um::minute_ts.ge(minute_from))
                .filter(um::minute_ts.lt(minute_to))
                .select(um::minute_ts)
                .distinct()
                .order(um::minute_ts.asc())
                .load::<i64>(&mut conn)?)
        })
        .await?
    }

    pub async fn get_remaining(&self, child_id: &str) -> Result<i32, StorageError> {
        use schema::balances;
        let pool = self.pool.clone();
        let child = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<i32, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(balances::table
                .filter(balances::child_id.eq(&child))
                .select(balances::minutes_remaining)
                .first(&mut conn)?)
        })
        .await?
    }

    pub async fn get_balance(&self, child_id: &str) -> Result<i32, StorageError> {
        let pool = self.pool.clone();
        let child = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<i32, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            get_balance_inner(&mut conn, &child)
        })
        .await?
    }

    pub async fn all_required_tasks_done_today(
        &self,
        child_id: &str,
        family_tz: Tz,
    ) -> Result<bool, StorageError> {
        let pool = self.pool.clone();
        let child = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let now = Utc::now().with_timezone(&family_tz);
            all_required_tasks_done_today_inner(&mut conn, &child, now)
        })
        .await?
    }

    /// Check if a single task is currently blocking a child.
    ///
    /// A task is blocking when:
    /// - It is not soft-deleted
    /// - It is assigned to the child (or to all children)
    /// - Its `mandatory_days` bitmask includes the current day-of-week
    /// - The current time >= `mandatory_start_time`
    /// - It has NOT been completed today by this child
    pub async fn is_task_currently_blocking(
        &self,
        task: &Task,
        child_id: &str,
        family_tz: Tz,
    ) -> Result<bool, StorageError> {
        let pool = self.pool.clone();
        let task_owned = task.clone();
        let child = child_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let now = Utc::now().with_timezone(&family_tz);
            is_task_currently_blocking_inner(&mut conn, &task_owned, &child, now)
        })
        .await?
    }

    // Session helpers for JWT inactivity windows
    pub async fn create_session(&self, jti_: &str, username_: &str) -> Result<(), StorageError> {
        use schema::sessions;
        let pool = self.pool.clone();
        let j = jti_.to_string();
        let u = username_.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let new = NewSession {
                jti: &j,
                username: &u,
            };
            diesel::insert_into(sessions::table)
                .values(&new)
                .on_conflict_do_nothing()
                .execute(&mut conn)?;
            Ok(())
        })
        .await?
    }

    pub async fn get_session(&self, jti_: &str) -> Result<Option<Session>, StorageError> {
        use schema::sessions::dsl::*;
        let pool = self.pool.clone();
        let j = jti_.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<Session>, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            Ok(sessions
                .filter(jti.eq(&j))
                .first::<Session>(&mut conn)
                .optional()?)
        })
        .await?
    }

    pub async fn delete_session(&self, jti_: &str) -> Result<bool, StorageError> {
        use schema::sessions::dsl::*;
        let pool = self.pool.clone();
        let j = jti_.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let deleted = diesel::delete(sessions.filter(jti.eq(&j))).execute(&mut conn)?;
            Ok(deleted > 0)
        })
        .await?
    }

    /// Touch session atomically, but only if it hasn't expired.
    /// Returns `true` if the session was found and updated, `false` otherwise.
    ///
    /// This combines the idle timeout check and the `last_used_at` update into
    /// a single atomic UPDATE, eliminating the race condition between checking
    /// and updating the session.
    pub async fn touch_session_with_cutoff(
        &self,
        jti_: &str,
        cutoff: chrono::NaiveDateTime,
    ) -> Result<bool, StorageError> {
        use schema::sessions::dsl::*;
        let pool = self.pool.clone();
        let j = jti_.to_string();
        tokio::task::spawn_blocking(move || -> Result<bool, StorageError> {
            let mut conn = pool.get()?;
            configure_sqlite_conn(&mut conn)?;
            let now = Utc::now().naive_utc();
            let updated =
                diesel::update(sessions.filter(jti.eq(&j)).filter(last_used_at.ge(cutoff)))
                    .set(last_used_at.eq(now))
                    .execute(&mut conn)?;
            Ok(updated > 0)
        })
        .await?
    }
}

fn record_task_done_inner(
    conn: &mut SqliteConnection,
    child_id: &str,
    task_id: &str,
    by_username: &str,
) -> Result<(), StorageError> {
    use models::NewTaskCompletion;
    use schema::{task_completions, task_submissions};
    conn.transaction(|conn| {
        let rec = NewTaskCompletion {
            child_id,
            task_id,
            by_username,
        };
        diesel::insert_into(task_completions::table)
            .values(&rec)
            .execute(conn)?;
        diesel::delete(
            task_submissions::table
                .filter(task_submissions::child_id.eq(child_id))
                .filter(task_submissions::task_id.eq(task_id)),
        )
        .execute(conn)?;
        Ok(())
    })
}

/// Read the stored account balance (virtual bank) for a child.
///
/// This is a simple column read — no computation. The account_balance is
/// maintained transactionally by `add_reward_minutes` and `approve_submission`.
/// Negative values indicate debt from borrowed time.
fn get_balance_inner(conn: &mut SqliteConnection, child_id: &str) -> Result<i32, StorageError> {
    use schema::balances;
    Ok(balances::table
        .filter(balances::child_id.eq(child_id))
        .select(balances::account_balance)
        .first(conn)?)
}

/// Compute whether a task is currently blocking based on its fields and last completion time.
///
/// This is a pure function (no DB access) that determines blocking status from:
/// - The task's `mandatory_days` bitmask and `mandatory_start_time`
/// - The last completion timestamp (`last_done` in UTC)
/// - The current time in the family timezone
///
/// A task is blocking when:
/// 1. `mandatory_days` includes today (in family timezone)
/// 2. Current time >= `mandatory_start_time` (in family timezone)
/// 3. The task has NOT been completed today (in family timezone)
pub fn is_blocking_from_last_done(
    mandatory_days: i32,
    mandatory_start_time: Option<&str>,
    last_done: Option<NaiveDateTime>,
    now: chrono::DateTime<Tz>,
) -> bool {
    let weekday = now.weekday();

    // Not mandatory today
    if !is_mandatory_on_day(mandatory_days, weekday) {
        return false;
    }

    // Not yet past start time
    let current_time = format!("{:02}:{:02}", now.hour(), now.minute());
    if !is_past_start_time(&current_time, mandatory_start_time) {
        return false;
    }

    !is_completed_today(last_done, now)
}

/// Whether the last completion belongs to the current day in the family timezone.
pub fn is_completed_today(last_done: Option<NaiveDateTime>, now: chrono::DateTime<Tz>) -> bool {
    last_done.is_some_and(|done| {
        chrono::DateTime::<Utc>::from_naive_utc_and_offset(done, Utc)
            .with_timezone(&now.timezone())
            .date_naive()
            == now.date_naive()
    })
}

/// Convert a date in a given timezone to its midnight UTC `NaiveDateTime`,
/// with a DST-gap fallback to 01:00 if midnight does not exist.
fn day_start_utc(date: chrono::NaiveDate, tz: chrono_tz::Tz) -> chrono::NaiveDateTime {
    date.and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_local_timezone(tz)
        .earliest()
        .or_else(|| {
            date.and_hms_opt(1, 0, 0)
                .expect("valid 01:00")
                .and_local_timezone(tz)
                .earliest()
        })
        .expect("valid day start")
        .naive_utc()
}

/// Check whether a task's mandatory_days bitmask includes the given day-of-week.
///
/// Bitmask encoding: Mon=bit0(1), Tue=bit1(2), ..., Sun=bit6(64).
/// Uses `chrono::Weekday::num_days_from_monday()` (Mon=0..Sun=6).
fn is_mandatory_on_day(mandatory_days: i32, weekday: chrono::Weekday) -> bool {
    if mandatory_days == 0 {
        return false;
    }
    let bit = 1 << weekday.num_days_from_monday();
    (mandatory_days & bit) != 0
}

/// Check whether the current time is past the task's mandatory start time.
///
/// `current_time_str` should be "HH:MM" in family timezone.
/// `start_time` is the task's mandatory_start_time ("HH:MM").
/// String comparison works for "HH:MM" ordering.
fn is_past_start_time(current_time_str: &str, start_time: Option<&str>) -> bool {
    match start_time {
        None => true, // No start time means always active when mandatory
        Some(st) => current_time_str >= st,
    }
}

/// Timezone-aware blocking logic: checks if all mandatory tasks for a child are done today.
///
/// A task is considered mandatory right now when:
/// - It is not soft-deleted (`deleted_at IS NULL`)
/// - It is assigned to this child (or to all children — no rows in task_assignments)
/// - Its `mandatory_days` bitmask includes the current day-of-week in family timezone
/// - The current time in family timezone >= `mandatory_start_time`
///
/// `now` is the current time in the family timezone. Passed as parameter for testability.
fn all_required_tasks_done_today_inner(
    conn: &mut SqliteConnection,
    child_id: &str,
    now: chrono::DateTime<Tz>,
) -> Result<bool, StorageError> {
    let today = now.date_naive();
    let weekday = now.weekday();
    let current_time = format!("{:02}:{:02}", now.hour(), now.minute());

    // Day boundaries in family timezone, converted to UTC NaiveDateTime for DB comparison.
    // task_completions.done_at is stored in UTC.
    let today_start_utc = day_start_utc(today, now.timezone());
    let tomorrow = today + chrono::Days::new(1);
    let tomorrow_start_utc = day_start_utc(tomorrow, now.timezone());

    // Find mandatory tasks assigned to this child that are active right now.
    // Uses raw SQL for the bitmask `&` operation (Diesel doesn't support SQLite bitwise AND).
    let day_bit = 1i32 << weekday.num_days_from_monday();

    #[derive(QueryableByName)]
    struct TaskIdRow {
        #[diesel(sql_type = diesel::sql_types::Text)]
        id: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        mandatory_start_time: Option<String>,
    }

    let candidate_tasks: Vec<TaskIdRow> = diesel::sql_query(
        "SELECT t.id, t.mandatory_start_time \
         FROM tasks t \
         WHERE t.deleted_at IS NULL \
         AND (t.mandatory_days & ?) != 0 \
         AND (NOT EXISTS (SELECT 1 FROM task_assignments ta WHERE ta.task_id = t.id) \
              OR EXISTS (SELECT 1 FROM task_assignments ta WHERE ta.task_id = t.id AND ta.child_id = ?))",
    )
    .bind::<diesel::sql_types::Integer, _>(day_bit)
    .bind::<diesel::sql_types::Text, _>(child_id)
    .load::<TaskIdRow>(conn)?;

    // Filter by start time in Rust (simple string comparison)
    let blocking_task_ids: Vec<&str> = candidate_tasks
        .iter()
        .filter(|t| is_past_start_time(&current_time, t.mandatory_start_time.as_deref()))
        .map(|t| t.id.as_str())
        .collect();

    if blocking_task_ids.is_empty() {
        return Ok(true);
    }

    // Check completions for today (in family timezone day boundary)
    let completed_task_ids: Vec<String> = schema::task_completions::table
        .filter(schema::task_completions::child_id.eq(child_id))
        .filter(schema::task_completions::done_at.ge(today_start_utc))
        .filter(schema::task_completions::done_at.lt(tomorrow_start_utc))
        .select(schema::task_completions::task_id)
        .distinct()
        .load(conn)?;

    Ok(blocking_task_ids
        .iter()
        .all(|tid| completed_task_ids.iter().any(|c| c == *tid)))
}

/// Check if a single task is currently blocking a child.
///
/// This is used by the enhanced child tasks endpoint (T-10) to compute
/// `is_currently_blocking` per-task.
fn is_task_currently_blocking_inner(
    conn: &mut SqliteConnection,
    task: &Task,
    child_id: &str,
    now: chrono::DateTime<Tz>,
) -> Result<bool, StorageError> {
    // Soft-deleted tasks never block
    if task.deleted_at.is_some() {
        return Ok(false);
    }

    let weekday = now.weekday();

    // Not mandatory today
    if !is_mandatory_on_day(task.mandatory_days, weekday) {
        return Ok(false);
    }

    // Not yet past start time
    let current_time = format!("{:02}:{:02}", now.hour(), now.minute());
    if !is_past_start_time(&current_time, task.mandatory_start_time.as_deref()) {
        return Ok(false);
    }

    // Check assignment: if task has assignment rows but child is not in them, not blocking
    let assignment_count: i64 = schema::task_assignments::table
        .filter(schema::task_assignments::task_id.eq(&task.id))
        .count()
        .get_result(conn)?;

    if assignment_count > 0 {
        let assigned_to_child: i64 = schema::task_assignments::table
            .filter(schema::task_assignments::task_id.eq(&task.id))
            .filter(schema::task_assignments::child_id.eq(child_id))
            .count()
            .get_result(conn)?;
        if assigned_to_child == 0 {
            return Ok(false);
        }
    }

    // Check if completed today
    let today = now.date_naive();
    let today_start_utc = day_start_utc(today, now.timezone());
    let tomorrow = today + chrono::Days::new(1);
    let tomorrow_start_utc = day_start_utc(tomorrow, now.timezone());

    let completion_count: i64 = schema::task_completions::table
        .filter(schema::task_completions::child_id.eq(child_id))
        .filter(schema::task_completions::task_id.eq(&task.id))
        .filter(schema::task_completions::done_at.ge(today_start_utc))
        .filter(schema::task_completions::done_at.lt(tomorrow_start_utc))
        .count()
        .get_result(conn)?;

    // Blocking if NOT completed today
    Ok(completion_count == 0)
}

/// Apply reward/penalty logic to balances and record balance transactions.
///
/// Returns `(remaining_delta, balance_delta)` — the changes to apply to the
/// stored `minutes_remaining` and `account_balance` columns respectively.
///
/// This also inserts the appropriate `balance_transactions` row(s) for audit.
fn apply_reward_to_balance(
    conn: &mut SqliteConnection,
    child_id: &str,
    mins: i32,
    is_borrowed: bool,
    account_balance: i32,
    reward_id: i32,
) -> Result<(i32, i32), StorageError> {
    use models::NewBalanceTransaction;
    use schema::balance_transactions;

    if is_borrowed {
        // LEND: remaining goes up, account_balance goes down (debt)
        diesel::insert_into(balance_transactions::table)
            .values(&NewBalanceTransaction {
                child_id,
                amount: -mins,
                description: Some("Lent time"),
                related_reward_id: Some(reward_id),
            })
            .execute(conn)?;
        Ok((mins, -mins))
    } else if mins < 0 {
        // PENALTY: remaining goes down directly, balance untouched
        Ok((mins, 0))
    } else {
        // EARN: repay debt first, then add surplus to remaining
        if account_balance < 0 {
            let repay = mins.min(account_balance.saturating_abs());
            let surplus = mins - repay;
            diesel::insert_into(balance_transactions::table)
                .values(&NewBalanceTransaction {
                    child_id,
                    amount: repay,
                    description: Some("Auto-repayment"),
                    related_reward_id: Some(reward_id),
                })
                .execute(conn)?;
            Ok((surplus, repay))
        } else {
            // No debt — full amount goes to remaining
            Ok((mins, 0))
        }
    }
}

/// Sync task assignments: replace all assignment rows for a task.
///
/// `None` or empty vec means "all children" (delete all rows).
/// `Some(vec)` means specific children (delete existing, insert new).
fn sync_task_assignments_inner(
    conn: &mut SqliteConnection,
    task_id: &str,
    assigned_children: &Option<Vec<String>>,
) -> Result<(), StorageError> {
    // Always delete existing assignments first
    diesel::delete(
        schema::task_assignments::table.filter(schema::task_assignments::task_id.eq(task_id)),
    )
    .execute(conn)?;

    // Insert new assignments if specific children are provided
    if let Some(children) = assigned_children
        && !children.is_empty()
    {
        for child_id in children {
            let assignment = NewTaskAssignment { task_id, child_id };
            diesel::insert_into(schema::task_assignments::table)
                .values(&assignment)
                .execute(conn)?;
        }
    }

    Ok(())
}

fn configure_sqlite_conn(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    // Enable WAL for better read/write concurrency and set a busy timeout
    // Ignore the result rows; Diesel's execute is fine for PRAGMAs
    diesel::sql_query("PRAGMA journal_mode=WAL;").execute(conn)?;
    diesel::sql_query("PRAGMA synchronous=NORMAL;").execute(conn)?;
    diesel::sql_query("PRAGMA busy_timeout=5000;").execute(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use diesel::sqlite::SqliteConnection;

    use super::*;

    /// Create an in-memory SQLite database with the schema for testing.
    fn setup_test_db() -> SqliteConnection {
        let mut conn =
            SqliteConnection::establish(":memory:").expect("Failed to create test database");
        // Create tables needed for balance tests
        diesel::sql_query(
            "CREATE TABLE children (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE balances (
                child_id TEXT PRIMARY KEY REFERENCES children(id),
                minutes_remaining INTEGER NOT NULL DEFAULT 0,
                account_balance INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                minutes INTEGER NOT NULL,
                required INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE rewards (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL REFERENCES children(id),
                task_id TEXT REFERENCES tasks(id),
                minutes INTEGER NOT NULL,
                description TEXT,
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                is_borrowed INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE balance_transactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL REFERENCES children(id),
                amount INTEGER NOT NULL,
                description TEXT,
                related_reward_id INTEGER REFERENCES rewards(id),
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE usage_minutes (
                child_id TEXT NOT NULL,
                minute_ts BIGINT NOT NULL,
                device_id TEXT NOT NULL,
                PRIMARY KEY (child_id, minute_ts, device_id)
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE task_completions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                by_username TEXT NOT NULL,
                done_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();

        // Insert a test child and balance row
        diesel::sql_query(
            "INSERT INTO children (id, display_name) VALUES ('child1', 'Test Child')",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "INSERT INTO balances (child_id, minutes_remaining, account_balance) VALUES ('child1', 0, 0)",
        )
        .execute(&mut conn)
        .unwrap();
        conn
    }

    /// Helper: insert a reward and apply balance logic, returning (remaining, account_balance).
    fn do_reward(
        conn: &mut SqliteConnection,
        child_id: &str,
        mins: i32,
        is_borrowed: bool,
    ) -> (i32, i32) {
        use schema::{balances, rewards};

        // Read current account_balance
        let acct: i32 = balances::table
            .filter(balances::child_id.eq(child_id))
            .select(balances::account_balance)
            .first(conn)
            .unwrap();

        // Insert reward row
        let new_reward = models::NewReward {
            child_id,
            task_id: None,
            minutes: mins,
            description: Some("test"),
            is_borrowed, // display flag for "(lent)" labels in reward history
        };
        let reward_id: i32 = diesel::insert_into(rewards::table)
            .values(&new_reward)
            .returning(rewards::id)
            .get_result(conn)
            .unwrap();

        let (rem_delta, bal_delta) =
            apply_reward_to_balance(conn, child_id, mins, is_borrowed, acct, reward_id).unwrap();

        diesel::update(balances::table.filter(balances::child_id.eq(child_id)))
            .set((
                balances::minutes_remaining.eq(balances::minutes_remaining + rem_delta),
                balances::account_balance.eq(balances::account_balance + bal_delta),
            ))
            .execute(conn)
            .unwrap();

        let (r, b): (i32, i32) = balances::table
            .filter(balances::child_id.eq(child_id))
            .select((balances::minutes_remaining, balances::account_balance))
            .first(conn)
            .unwrap();
        (r, b)
    }

    #[test]
    fn earn_with_no_debt_full_to_remaining() {
        let mut conn = setup_test_db();
        let (rem, bal) = do_reward(&mut conn, "child1", 10, false);
        assert_eq!(rem, 10, "all earned minutes go to remaining");
        assert_eq!(bal, 0, "no debt, balance stays 0");
    }

    #[test]
    fn earn_with_partial_debt_split() {
        let mut conn = setup_test_db();
        // Create debt by lending 15 minutes
        let (rem, bal) = do_reward(&mut conn, "child1", 15, true);
        assert_eq!(rem, 15, "lent time added to remaining");
        assert_eq!(bal, -15, "debt created");

        // Earn 20 minutes — 15 repays debt, 5 goes to remaining
        let (rem, bal) = do_reward(&mut conn, "child1", 20, false);
        assert_eq!(rem, 20, "remaining = 15 + 5 surplus");
        assert_eq!(bal, 0, "debt fully repaid");
    }

    #[test]
    fn earn_with_debt_exceeding_earnings() {
        let mut conn = setup_test_db();
        // Create debt by lending 20 minutes
        let (rem, bal) = do_reward(&mut conn, "child1", 20, true);
        assert_eq!(rem, 20);
        assert_eq!(bal, -20);

        // Earn 5 minutes — all goes to repayment, no remaining change
        let (rem, bal) = do_reward(&mut conn, "child1", 5, false);
        assert_eq!(rem, 20, "remaining unchanged, all earnings to repayment");
        assert_eq!(bal, -15, "debt partially repaid");
    }

    #[test]
    fn lend_increases_remaining_decreases_balance() {
        let mut conn = setup_test_db();
        let (rem, bal) = do_reward(&mut conn, "child1", 10, true);
        assert_eq!(rem, 10, "lent time goes to remaining");
        assert_eq!(bal, -10, "debt created");
    }

    #[test]
    fn penalty_reduces_remaining_balance_unchanged() {
        let mut conn = setup_test_db();
        // First earn some time
        let (rem, bal) = do_reward(&mut conn, "child1", 20, false);
        assert_eq!(rem, 20);
        assert_eq!(bal, 0);

        // Apply penalty
        let (rem, bal) = do_reward(&mut conn, "child1", -5, false);
        assert_eq!(rem, 15, "penalty reduces remaining");
        assert_eq!(bal, 0, "penalty does not affect balance");
    }

    #[test]
    fn penalty_during_debt_remaining_down_balance_unchanged() {
        let mut conn = setup_test_db();
        // Lend 10 (remaining=10, balance=-10)
        let (rem, bal) = do_reward(&mut conn, "child1", 10, true);
        assert_eq!(rem, 10);
        assert_eq!(bal, -10);

        // Penalty of 3 (remaining=7, balance still -10)
        let (rem, bal) = do_reward(&mut conn, "child1", -3, false);
        assert_eq!(rem, 7, "penalty reduces remaining even during debt");
        assert_eq!(bal, -10, "penalty never touches balance");
    }

    #[test]
    fn full_scenario_lend_earn_penalty_sequence() {
        let mut conn = setup_test_db();

        // Earn 20 (remaining=20, balance=0)
        let (rem, bal) = do_reward(&mut conn, "child1", 20, false);
        assert_eq!((rem, bal), (20, 0));

        // Penalty -15 (remaining=5, balance=0)
        let (rem, bal) = do_reward(&mut conn, "child1", -15, false);
        assert_eq!((rem, bal), (5, 0));

        // Lend 10 (remaining=15, balance=-10)
        let (rem, bal) = do_reward(&mut conn, "child1", 10, true);
        assert_eq!((rem, bal), (15, -10));

        // Earn 5 (all to repayment, remaining=15, balance=-5)
        let (rem, bal) = do_reward(&mut conn, "child1", 5, false);
        assert_eq!((rem, bal), (15, -5));

        // Earn 8 (5 to repayment, 3 to remaining, remaining=18, balance=0)
        let (rem, bal) = do_reward(&mut conn, "child1", 8, false);
        assert_eq!((rem, bal), (18, 0));

        // Penalty -3 during zero balance (remaining=15, balance=0)
        let (rem, bal) = do_reward(&mut conn, "child1", -3, false);
        assert_eq!((rem, bal), (15, 0));
    }

    // ── Task CRUD tests ──────────────────────────────────────────────

    /// Setup a test DB with the full schema including new task columns and task_assignments.
    fn setup_task_crud_db() -> SqliteConnection {
        let mut conn =
            SqliteConnection::establish(":memory:").expect("Failed to create test database");
        diesel::sql_query(
            "CREATE TABLE children (
                id TEXT PRIMARY KEY,
                display_name TEXT NOT NULL
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE balances (
                child_id TEXT PRIMARY KEY REFERENCES children(id),
                minutes_remaining INTEGER NOT NULL DEFAULT 0,
                account_balance INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                minutes INTEGER NOT NULL,
                required INTEGER NOT NULL DEFAULT 0,
                priority INTEGER NOT NULL DEFAULT 2,
                mandatory_days INTEGER NOT NULL DEFAULT 0,
                mandatory_start_time TEXT,
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                deleted_at TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE task_assignments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                child_id TEXT NOT NULL REFERENCES children(id) ON DELETE CASCADE,
                UNIQUE(task_id, child_id)
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE task_completions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                by_username TEXT NOT NULL,
                done_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE task_submissions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                submitted_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE rewards (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL REFERENCES children(id),
                task_id TEXT REFERENCES tasks(id),
                minutes INTEGER NOT NULL,
                description TEXT,
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                is_borrowed INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE balance_transactions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                child_id TEXT NOT NULL REFERENCES children(id),
                amount INTEGER NOT NULL,
                description TEXT,
                related_reward_id INTEGER REFERENCES rewards(id),
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE usage_minutes (
                child_id TEXT NOT NULL,
                minute_ts BIGINT NOT NULL,
                device_id TEXT NOT NULL,
                PRIMARY KEY (child_id, minute_ts, device_id)
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE sessions (
                jti TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                issued_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                last_used_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut conn)
        .unwrap();
        diesel::sql_query(
            "CREATE TABLE push_subscriptions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                tenant_id TEXT NOT NULL,
                child_id TEXT NOT NULL REFERENCES children(id),
                endpoint TEXT NOT NULL UNIQUE,
                p256dh TEXT NOT NULL,
                auth TEXT NOT NULL,
                created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                last_success_at TIMESTAMP,
                last_error TEXT
            )",
        )
        .execute(&mut conn)
        .unwrap();
        // Seed test children
        diesel::sql_query("INSERT INTO children (id, display_name) VALUES ('child1', 'Alice')")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query("INSERT INTO children (id, display_name) VALUES ('child2', 'Bob')")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query("INSERT INTO balances (child_id) VALUES ('child1')")
            .execute(&mut conn)
            .unwrap();
        diesel::sql_query("INSERT INTO balances (child_id) VALUES ('child2')")
            .execute(&mut conn)
            .unwrap();
        conn
    }

    #[tokio::test]
    async fn create_task_with_all_fields() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");
        // Seed children
        let children = vec![gamiscreen_shared::domain::Child {
            id: "alice".into(),
            display_name: "Alice".into(),
        }];
        store.seed_children_from_config(&children).await.unwrap();

        let task = store
            .create_task(
                "Homework",
                30,
                1,
                31,
                Some("15:00"),
                Some(vec!["alice".into()]),
            )
            .await
            .expect("create_task");

        assert!(task.id.starts_with("homework-"));
        assert_eq!(task.name, "Homework");
        assert_eq!(task.minutes, 30);
        assert_eq!(task.priority, 1);
        assert_eq!(task.mandatory_days, 31);
        assert_eq!(task.mandatory_start_time.as_deref(), Some("15:00"));
        assert!(task.required); // mandatory_days != 0
        assert!(task.deleted_at.is_none());
    }

    #[tokio::test]
    async fn create_task_with_defaults() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let task = store
            .create_task("Play", 15, 2, 0, None, None)
            .await
            .expect("create_task");

        assert_eq!(task.priority, 2);
        assert_eq!(task.mandatory_days, 0);
        assert!(task.mandatory_start_time.is_none());
        assert!(!task.required); // mandatory_days == 0
    }

    #[tokio::test]
    async fn update_task_changes_persisted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let task = store
            .create_task("Old Name", 10, 2, 0, None, None)
            .await
            .expect("create");

        let updated = store
            .update_task(&task.id, "New Name", 20, 1, 127, Some("08:00"), None)
            .await
            .expect("update");

        assert_eq!(updated.name, "New Name");
        assert_eq!(updated.minutes, 20);
        assert_eq!(updated.priority, 1);
        assert_eq!(updated.mandatory_days, 127);
        assert_eq!(updated.mandatory_start_time.as_deref(), Some("08:00"));
        assert!(updated.required);
        assert!(updated.updated_at >= task.updated_at);
    }

    #[tokio::test]
    async fn soft_delete_excludes_from_list() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let task = store
            .create_task("To Delete", 5, 2, 0, None, None)
            .await
            .expect("create");

        let deleted = store.soft_delete_task(&task.id).await.expect("delete");
        assert!(deleted);

        let tasks = store.list_tasks().await.expect("list");
        assert!(
            tasks.is_empty(),
            "soft-deleted task should not appear in list"
        );

        // Deleting again returns false
        let deleted_again = store
            .soft_delete_task(&task.id)
            .await
            .expect("delete again");
        assert!(!deleted_again);
    }

    #[tokio::test]
    async fn list_tasks_ordered_by_priority_then_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        // Create tasks with varying priorities and names
        store
            .create_task("Zebra", 5, 3, 0, None, None)
            .await
            .unwrap();
        store
            .create_task("Apple", 5, 1, 0, None, None)
            .await
            .unwrap();
        store
            .create_task("Banana", 5, 1, 0, None, None)
            .await
            .unwrap();
        store
            .create_task("Cherry", 5, 2, 0, None, None)
            .await
            .unwrap();

        let tasks = store.list_tasks().await.unwrap();
        let names: Vec<&str> = tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Apple", "Banana", "Cherry", "Zebra"]);
    }

    #[tokio::test]
    async fn task_assignments_specific_children() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");
        let children = vec![
            gamiscreen_shared::domain::Child {
                id: "alice".into(),
                display_name: "Alice".into(),
            },
            gamiscreen_shared::domain::Child {
                id: "bob".into(),
                display_name: "Bob".into(),
            },
        ];
        store.seed_children_from_config(&children).await.unwrap();

        // Create task assigned to alice only
        let task = store
            .create_task("Math", 20, 2, 0, None, Some(vec!["alice".into()]))
            .await
            .unwrap();

        let (_, assigned) = store
            .get_task_with_assignments(&task.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assigned, vec!["alice"]);

        // Update to all children (None)
        store
            .update_task(&task.id, "Math", 20, 2, 0, None, None)
            .await
            .unwrap();

        let (_, assigned) = store
            .get_task_with_assignments(&task.id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            assigned.is_empty(),
            "None means all children -> no assignment rows"
        );
    }

    #[tokio::test]
    async fn list_tasks_for_child_filters_by_assignment() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");
        let children = vec![
            gamiscreen_shared::domain::Child {
                id: "alice".into(),
                display_name: "Alice".into(),
            },
            gamiscreen_shared::domain::Child {
                id: "bob".into(),
                display_name: "Bob".into(),
            },
        ];
        store.seed_children_from_config(&children).await.unwrap();

        // Task for all children
        store
            .create_task("Brush Teeth", 5, 1, 0, None, None)
            .await
            .unwrap();
        // Task for alice only
        store
            .create_task("Piano", 30, 2, 0, None, Some(vec!["alice".into()]))
            .await
            .unwrap();
        // Task for bob only
        store
            .create_task("Soccer", 45, 2, 0, None, Some(vec!["bob".into()]))
            .await
            .unwrap();

        let alice_tasks = store.list_tasks_for_child("alice").await.unwrap();
        let alice_names: Vec<&str> = alice_tasks.iter().map(|(t, _)| t.name.as_str()).collect();
        assert!(
            alice_names.contains(&"Brush Teeth"),
            "all-children task visible to alice"
        );
        assert!(
            alice_names.contains(&"Piano"),
            "alice-specific task visible"
        );
        assert!(
            !alice_names.contains(&"Soccer"),
            "bob-specific task not visible to alice"
        );

        let bob_tasks = store.list_tasks_for_child("bob").await.unwrap();
        let bob_names: Vec<&str> = bob_tasks.iter().map(|(t, _)| t.name.as_str()).collect();
        assert!(bob_names.contains(&"Brush Teeth"));
        assert!(bob_names.contains(&"Soccer"));
        assert!(!bob_names.contains(&"Piano"));
    }

    #[tokio::test]
    async fn yaml_migration_skips_when_db_has_tasks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        // Create a task in DB first
        store
            .create_task("Existing", 10, 2, 0, None, None)
            .await
            .unwrap();

        // Attempt YAML migration
        let yaml_tasks = vec![gamiscreen_shared::domain::Task {
            id: "yaml-task".into(),
            name: "YAML Task".into(),
            minutes: 15,
            required: true,
        }];
        store.migrate_yaml_tasks_to_db(&yaml_tasks).await.unwrap();

        // Only the DB task should exist
        let tasks = store.list_tasks().await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "Existing");
    }

    #[tokio::test]
    async fn yaml_migration_runs_when_db_empty() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let yaml_tasks = vec![
            gamiscreen_shared::domain::Task {
                id: "brush-teeth".into(),
                name: "Brush teeth".into(),
                minutes: 10,
                required: true,
            },
            gamiscreen_shared::domain::Task {
                id: "read".into(),
                name: "Read".into(),
                minutes: 20,
                required: false,
            },
        ];
        store.migrate_yaml_tasks_to_db(&yaml_tasks).await.unwrap();

        let tasks = store.list_tasks().await.unwrap();
        assert_eq!(tasks.len(), 2);

        // Required task should have mandatory_days=127
        let brush = tasks.iter().find(|t| t.id == "brush-teeth").unwrap();
        assert_eq!(brush.mandatory_days, 127);
        assert_eq!(brush.mandatory_start_time.as_deref(), Some("00:00"));
        assert!(brush.required);
        assert_eq!(brush.priority, 2);

        // Non-required task should have mandatory_days=0
        let read = tasks.iter().find(|t| t.id == "read").unwrap();
        assert_eq!(read.mandatory_days, 0);
        assert!(read.mandatory_start_time.is_none());
        assert!(!read.required);
    }

    #[tokio::test]
    async fn yaml_migration_preserves_original_ids() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let yaml_tasks = vec![gamiscreen_shared::domain::Task {
            id: "my-custom-id".into(),
            name: "Custom".into(),
            minutes: 5,
            required: false,
        }];
        store.migrate_yaml_tasks_to_db(&yaml_tasks).await.unwrap();

        let tasks = store.list_tasks().await.unwrap();
        assert_eq!(tasks[0].id, "my-custom-id");
    }

    #[tokio::test]
    async fn update_nonexistent_task_returns_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let result = store
            .update_task("nonexistent", "Name", 10, 2, 0, None, None)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn soft_delete_removes_pending_submissions() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");
        let children = vec![gamiscreen_shared::domain::Child {
            id: "alice".into(),
            display_name: "Alice".into(),
        }];
        store.seed_children_from_config(&children).await.unwrap();

        let task = store
            .create_task("Test", 10, 2, 0, None, None)
            .await
            .unwrap();
        store
            .submit_task("alice", &task.id, chrono_tz::UTC)
            .await
            .unwrap();

        let count_before = store.pending_submissions_count().await.unwrap();
        assert_eq!(count_before, 1);

        store.soft_delete_task(&task.id).await.unwrap();

        let count_after = store.pending_submissions_count().await.unwrap();
        assert_eq!(count_after, 0);
    }

    // ── Blocking logic tests ────────────────────────────────────────

    /// Helper: create a DateTime<Tz> for a specific date/time in a timezone.
    fn make_dt(
        tz: Tz,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        min: u32,
    ) -> chrono::DateTime<Tz> {
        use chrono::NaiveDate;
        let naive = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap();
        naive
            .and_local_timezone(tz)
            .earliest()
            .expect("valid datetime in timezone")
    }

    #[test]
    fn completion_status_uses_family_date_across_utc_midnight() {
        let ny = chrono_tz::America::New_York;
        let now = make_dt(ny, 2026, 3, 31, 0, 30);
        let yesterday = make_dt(ny, 2026, 3, 30, 23, 30).naive_utc();
        assert!(!is_completed_today(Some(yesterday), now));
        assert!(is_blocking_from_last_done(
            127,
            Some("00:00"),
            Some(yesterday),
            now
        ));

        let tokyo = chrono_tz::Asia::Tokyo;
        let now = make_dt(tokyo, 2026, 3, 31, 9, 30);
        let earlier_today = make_dt(tokyo, 2026, 3, 31, 0, 30).naive_utc();
        assert!(is_completed_today(Some(earlier_today), now));
        assert!(!is_blocking_from_last_done(
            127,
            Some("00:00"),
            Some(earlier_today),
            now
        ));
        assert!(!is_completed_today(None, now));
    }

    /// Helper: insert a task directly into the test DB with full control.
    fn insert_task_raw(
        conn: &mut SqliteConnection,
        id: &str,
        name: &str,
        minutes: i32,
        mandatory_days: i32,
        mandatory_start_time: Option<&str>,
    ) {
        let required = mandatory_days != 0;
        diesel::sql_query(
            "INSERT INTO tasks (id, name, minutes, required, priority, mandatory_days, mandatory_start_time) \
             VALUES (?, ?, ?, ?, 2, ?, ?)",
        )
        .bind::<diesel::sql_types::Text, _>(id)
        .bind::<diesel::sql_types::Text, _>(name)
        .bind::<diesel::sql_types::Integer, _>(minutes)
        .bind::<diesel::sql_types::Bool, _>(required)
        .bind::<diesel::sql_types::Integer, _>(mandatory_days)
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::Text>, _>(mandatory_start_time)
        .execute(conn)
        .unwrap();
    }

    /// Helper: insert a task assignment.
    fn insert_assignment(conn: &mut SqliteConnection, task_id: &str, child_id: &str) {
        diesel::sql_query("INSERT INTO task_assignments (task_id, child_id) VALUES (?, ?)")
            .bind::<diesel::sql_types::Text, _>(task_id)
            .bind::<diesel::sql_types::Text, _>(child_id)
            .execute(conn)
            .unwrap();
    }

    /// Helper: insert a task completion at a specific UTC time.
    fn insert_completion_at(
        conn: &mut SqliteConnection,
        child_id: &str,
        task_id: &str,
        done_at_utc: NaiveDateTime,
    ) {
        diesel::sql_query(
            "INSERT INTO task_completions (child_id, task_id, by_username, done_at) VALUES (?, ?, 'parent', ?)",
        )
        .bind::<diesel::sql_types::Text, _>(child_id)
        .bind::<diesel::sql_types::Text, _>(task_id)
        .bind::<diesel::sql_types::Timestamp, _>(done_at_utc)
        .execute(conn)
        .unwrap();
    }

    #[test]
    fn blocking_task_mandatory_on_monday_checked_monday() {
        let mut conn = setup_task_crud_db();
        // mandatory_days=1 means Monday only (bit0)
        insert_task_raw(&mut conn, "task1", "Monday Task", 10, 1, Some("00:00"));

        // Monday 2026-03-30 at 10:00 UTC
        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);
        assert_eq!(now.weekday(), chrono::Weekday::Mon);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(!result, "task not completed, should be blocking");
    }

    #[test]
    fn blocking_task_mandatory_on_monday_checked_tuesday() {
        let mut conn = setup_task_crud_db();
        // mandatory_days=1 means Monday only
        insert_task_raw(&mut conn, "task1", "Monday Task", 10, 1, Some("00:00"));

        // Tuesday 2026-03-31 at 10:00 UTC
        let now = make_dt(chrono_tz::UTC, 2026, 3, 31, 10, 0);
        assert_eq!(now.weekday(), chrono::Weekday::Tue);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "Monday task should not block on Tuesday");
    }

    #[test]
    fn blocking_task_before_start_time() {
        let mut conn = setup_task_crud_db();
        // Every day (127), start at 15:00
        insert_task_raw(&mut conn, "task1", "Afternoon Task", 10, 127, Some("15:00"));

        // Monday 2026-03-30 at 14:00 UTC
        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 14, 0);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "before start_time, task should not block");
    }

    #[test]
    fn blocking_task_after_start_time() {
        let mut conn = setup_task_crud_db();
        // Every day (127), start at 15:00
        insert_task_raw(&mut conn, "task1", "Afternoon Task", 10, 127, Some("15:00"));

        // Monday 2026-03-30 at 15:01 UTC
        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 15, 1);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(!result, "after start_time, incomplete task should block");
    }

    #[test]
    fn blocking_task_completed_before_start_time_still_counts() {
        let mut conn = setup_task_crud_db();
        // Every day (127), start at 15:00
        insert_task_raw(&mut conn, "task1", "Afternoon Task", 10, 127, Some("15:00"));

        // Complete at 10:00 UTC on 2026-03-30
        let completion_time = chrono::NaiveDate::from_ymd_opt(2026, 3, 30)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        insert_completion_at(&mut conn, "child1", "task1", completion_time);

        // Check at 15:01 UTC
        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 15, 1);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "task completed earlier today should count as done");
    }

    #[test]
    fn blocking_task_not_assigned_to_child() {
        let mut conn = setup_task_crud_db();
        // Every day, assigned to child2 only
        insert_task_raw(&mut conn, "task1", "Child2 Task", 10, 127, Some("00:00"));
        insert_assignment(&mut conn, "task1", "child2");

        // Check for child1 on Monday at 10:00
        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "task assigned to another child should not block");
    }

    #[test]
    fn blocking_soft_deleted_task_ignored() {
        let mut conn = setup_task_crud_db();
        // Insert then soft-delete
        insert_task_raw(&mut conn, "task1", "Deleted Task", 10, 127, Some("00:00"));
        diesel::sql_query("UPDATE tasks SET deleted_at = CURRENT_TIMESTAMP WHERE id = 'task1'")
            .execute(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "soft-deleted task should not block");
    }

    #[test]
    fn blocking_no_mandatory_tasks_returns_true() {
        let mut conn = setup_task_crud_db();
        // Optional task (mandatory_days=0)
        insert_task_raw(&mut conn, "task1", "Optional", 10, 0, None);

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(result, "no mandatory tasks means not blocking");
    }

    #[test]
    fn blocking_multiple_tasks_one_incomplete() {
        let mut conn = setup_task_crud_db();
        // Two mandatory tasks for every day
        insert_task_raw(&mut conn, "task1", "Task A", 10, 127, Some("00:00"));
        insert_task_raw(&mut conn, "task2", "Task B", 10, 127, Some("00:00"));

        // Complete only task1
        let completion_time = chrono::NaiveDate::from_ymd_opt(2026, 3, 30)
            .unwrap()
            .and_hms_opt(8, 0, 0)
            .unwrap();
        insert_completion_at(&mut conn, "child1", "task1", completion_time);

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);

        let result = all_required_tasks_done_today_inner(&mut conn, "child1", now).unwrap();
        assert!(!result, "one incomplete mandatory task should block");
    }

    #[test]
    fn blocking_timezone_same_utc_different_result() {
        let mut conn = setup_task_crud_db();
        // Task mandatory on Tuesday (bit1=2), start at 00:00
        insert_task_raw(&mut conn, "task1", "Tuesday Task", 10, 2, Some("00:00"));

        // UTC time: Monday 2026-03-30 at 23:00 UTC
        // In UTC: Monday -> task not active (only Tuesday)
        // In UTC+2 (Europe/Warsaw CEST): Tuesday 01:00 -> task IS active
        let utc_now = chrono::NaiveDate::from_ymd_opt(2026, 3, 30)
            .unwrap()
            .and_hms_opt(23, 0, 0)
            .unwrap()
            .and_utc();

        // Check in UTC: should be Monday, task not blocking
        let now_utc = utc_now.with_timezone(&chrono_tz::UTC);
        assert_eq!(now_utc.weekday(), chrono::Weekday::Mon);
        let result_utc = all_required_tasks_done_today_inner(&mut conn, "child1", now_utc).unwrap();
        assert!(result_utc, "Monday in UTC, Tuesday task should not block");

        // Check in Warsaw (UTC+2 in CEST): should be Tuesday, task blocking
        let warsaw: Tz = "Europe/Warsaw".parse().unwrap();
        let now_warsaw = utc_now.with_timezone(&warsaw);
        assert_eq!(now_warsaw.weekday(), chrono::Weekday::Tue);
        let result_warsaw =
            all_required_tasks_done_today_inner(&mut conn, "child1", now_warsaw).unwrap();
        assert!(
            !result_warsaw,
            "Tuesday in Warsaw, Tuesday task should block"
        );
    }

    // ── is_task_currently_blocking tests ──────────────────────────────

    #[test]
    fn is_blocking_mandatory_today_incomplete() {
        let mut conn = setup_task_crud_db();
        insert_task_raw(&mut conn, "task1", "Monday Task", 10, 1, Some("00:00"));

        let task = schema::tasks::table
            .find("task1")
            .first::<Task>(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0); // Monday
        let blocking = is_task_currently_blocking_inner(&mut conn, &task, "child1", now).unwrap();
        assert!(
            blocking,
            "incomplete mandatory task on its day should block"
        );
    }

    #[test]
    fn is_blocking_mandatory_different_day() {
        let mut conn = setup_task_crud_db();
        insert_task_raw(&mut conn, "task1", "Monday Task", 10, 1, Some("00:00"));

        let task = schema::tasks::table
            .find("task1")
            .first::<Task>(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 31, 10, 0); // Tuesday
        let blocking = is_task_currently_blocking_inner(&mut conn, &task, "child1", now).unwrap();
        assert!(!blocking, "Monday task should not block on Tuesday");
    }

    #[test]
    fn is_blocking_soft_deleted() {
        let mut conn = setup_task_crud_db();
        insert_task_raw(&mut conn, "task1", "Deleted", 10, 127, Some("00:00"));
        diesel::sql_query("UPDATE tasks SET deleted_at = CURRENT_TIMESTAMP WHERE id = 'task1'")
            .execute(&mut conn)
            .unwrap();

        let task = schema::tasks::table
            .find("task1")
            .first::<Task>(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);
        let blocking = is_task_currently_blocking_inner(&mut conn, &task, "child1", now).unwrap();
        assert!(!blocking, "soft-deleted task should never block");
    }

    #[test]
    fn is_blocking_not_assigned_to_child() {
        let mut conn = setup_task_crud_db();
        insert_task_raw(&mut conn, "task1", "Child2 Only", 10, 127, Some("00:00"));
        insert_assignment(&mut conn, "task1", "child2");

        let task = schema::tasks::table
            .find("task1")
            .first::<Task>(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);
        let blocking = is_task_currently_blocking_inner(&mut conn, &task, "child1", now).unwrap();
        assert!(!blocking, "task assigned to other child should not block");
    }

    #[test]
    fn is_blocking_assigned_to_all_children() {
        let mut conn = setup_task_crud_db();
        // No assignment rows = all children
        insert_task_raw(&mut conn, "task1", "Everyone", 10, 127, Some("00:00"));

        let task = schema::tasks::table
            .find("task1")
            .first::<Task>(&mut conn)
            .unwrap();

        let now = make_dt(chrono_tz::UTC, 2026, 3, 30, 10, 0);
        let blocking = is_task_currently_blocking_inner(&mut conn, &task, "child1", now).unwrap();
        assert!(
            blocking,
            "task with no assignments should block all children"
        );
    }

    // ── Helper function unit tests ────────────────────────────────────

    #[test]
    fn is_mandatory_on_day_bitmask() {
        use chrono::Weekday;
        // Monday only (1)
        assert!(is_mandatory_on_day(1, Weekday::Mon));
        assert!(!is_mandatory_on_day(1, Weekday::Tue));

        // Every day (127)
        for wd in [
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
            Weekday::Sat,
            Weekday::Sun,
        ] {
            assert!(is_mandatory_on_day(127, wd));
        }

        // Weekdays only (31 = 0b0011111)
        assert!(is_mandatory_on_day(31, Weekday::Mon));
        assert!(is_mandatory_on_day(31, Weekday::Fri));
        assert!(!is_mandatory_on_day(31, Weekday::Sat));
        assert!(!is_mandatory_on_day(31, Weekday::Sun));

        // None (0)
        assert!(!is_mandatory_on_day(0, Weekday::Mon));
    }

    #[test]
    fn is_past_start_time_logic() {
        assert!(is_past_start_time("15:01", Some("15:00")));
        assert!(is_past_start_time("15:00", Some("15:00")));
        assert!(!is_past_start_time("14:59", Some("15:00")));
        assert!(is_past_start_time("00:00", None)); // no start_time = always active
    }

    #[test]
    fn earn_clears_debt_surplus_goes_to_remaining() {
        let mut conn = setup_test_db();
        // Lend 3 (remaining=3, balance=-3)
        let (rem, bal) = do_reward(&mut conn, "child1", 3, true);
        assert_eq!((rem, bal), (3, -3));

        // Earn 8 (3 repays debt, 5 to remaining -> remaining=8, balance=0)
        let (rem, bal) = do_reward(&mut conn, "child1", 8, false);
        assert_eq!(rem, 8, "3 from lend + 5 surplus from earn");
        assert_eq!(bal, 0, "debt fully repaid");
    }

    /// Integration test: balance after earning 1 min, borrowing 5, and using 6.
    ///
    /// With the new system: account_balance tracks debt from borrowing,
    /// usage only affects minutes_remaining (not account_balance).
    #[tokio::test]
    async fn balance_after_loan_and_full_usage() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("test.db");
        let store = crate::storage::Store::connect_sqlite(db_path.to_str().unwrap())
            .await
            .expect("connect");

        let child = gamiscreen_shared::domain::Child {
            id: "kid1".into(),
            display_name: "Kid".into(),
        };
        store.seed_from_config(&[child], &[]).await.expect("seed");

        // 1. Earn 1 minute (remaining=1, balance=0)
        store
            .add_reward_minutes("kid1", 1, None, Some("earned"), false, None)
            .await
            .expect("earn 1 min");

        let balance = store.get_balance("kid1").await.expect("balance");
        assert_eq!(balance, 0, "no debt after pure earning");

        // 2. Borrow 5 minutes (remaining=6, balance=-5)
        store
            .add_reward_minutes("kid1", 5, None, Some("loan"), true, None)
            .await
            .expect("borrow 5 min");

        let remaining = store.get_remaining("kid1").await.expect("remaining");
        assert_eq!(remaining, 6, "remaining after earn 1 + borrow 5");
        let balance = store.get_balance("kid1").await.expect("balance");
        assert_eq!(balance, -5, "debt from borrowing 5");

        let windows = (1..=7)
            .map(|day| gamiscreen_shared::api::CalendarWindow {
                day: day.to_string(),
                start: 0,
                end: 1440,
                mode: gamiscreen_shared::api::CalendarMode::Earned,
            })
            .collect::<Vec<_>>();
        diesel::insert_into(schema::calendar_versions::table)
            .values((
                schema::calendar_versions::child_id.eq("kid1"),
                schema::calendar_versions::effective_minute.eq(0_i64),
                schema::calendar_versions::timezone.eq("UTC"),
                schema::calendar_versions::windows.eq(serde_json::to_string(&windows).unwrap()),
            ))
            .execute(&mut store.pool.get().unwrap())
            .unwrap();

        // 3. Use 6 minutes (remaining=0, balance=-5 — usage doesn't touch balance)
        let now_epoch_min = chrono::Utc::now().timestamp() / 60;
        let usage: Vec<i64> = (0..6).map(|i| now_epoch_min - i).collect();
        store
            .process_usage_minutes("kid1", "dev1", &usage)
            .await
            .expect("use 6 min");

        let remaining = store.get_remaining("kid1").await.expect("remaining");
        assert_eq!(remaining, 0, "remaining after using all 6 minutes");

        // 4. Balance stays at -5 (debt from borrowing, usage doesn't change it)
        let balance = store.get_balance("kid1").await.expect("balance");
        assert_eq!(balance, -5, "balance reflects loan debt of -5");
    }

    #[test]
    fn balance_transactions_recorded_for_lend_then_earn() {
        use models::BalanceTransaction;
        use schema::balance_transactions;

        let mut conn = setup_test_db();

        // Step 1: Lend 10 minutes (creates debt)
        let (_rem, bal) = do_reward(&mut conn, "child1", 10, true);
        assert_eq!(bal, -10);

        // Step 2: Earn 15 minutes (10 repays debt, 5 surplus to remaining)
        let (_rem, bal) = do_reward(&mut conn, "child1", 15, false);
        assert_eq!(bal, 0, "debt fully repaid");

        // Query balance_transactions and verify content
        let txns: Vec<BalanceTransaction> = balance_transactions::table
            .filter(balance_transactions::child_id.eq("child1"))
            .order(balance_transactions::id.asc())
            .load(&mut conn)
            .expect("query balance_transactions");

        assert_eq!(txns.len(), 2, "expected lend + auto-repayment transactions");

        // First transaction: lend (negative amount)
        assert_eq!(txns[0].child_id, "child1");
        assert_eq!(txns[0].amount, -10, "lend creates negative transaction");
        assert_eq!(
            txns[0].description.as_deref(),
            Some("Lent time"),
            "lend description"
        );
        assert!(
            txns[0].related_reward_id.is_some(),
            "should reference a reward"
        );

        // Second transaction: auto-repayment (positive amount)
        assert_eq!(txns[1].child_id, "child1");
        assert_eq!(txns[1].amount, 10, "auto-repayment of full debt");
        assert_eq!(
            txns[1].description.as_deref(),
            Some("Auto-repayment"),
            "repayment description"
        );
        assert!(
            txns[1].related_reward_id.is_some(),
            "should reference a reward"
        );
    }
}
