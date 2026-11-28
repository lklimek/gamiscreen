use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gamiscreen_shared::api::ServerEvent;
use tokio::sync::Mutex;
use tracing::{info, warn};
mod transport;
use transport::{PushTransport, TransportError};

#[derive(Debug, thiserror::Error)]
enum PushError {
    #[error(transparent)]
    Storage(#[from] crate::storage::StorageError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
}

use super::config::AppConfig;
use crate::storage::Store;
use crate::storage::models::PushSubscription;

#[derive(Clone)]
pub struct PushService {
    inner: Arc<PushServiceInner>,
}

struct PushServiceInner {
    transport: PushTransport,
    tenant_id: String,
    recent_remaining: Mutex<HashMap<String, RemainingSnapshot>>,
}

struct RemainingSnapshot {
    last_seen: DateTime<Utc>,
    last_remaining: i32,
    last_credit: Option<i32>,
    sent_threshold: bool,
}

impl PushService {
    pub fn from_config(cfg: &AppConfig) -> Option<Self> {
        let push_cfg = cfg.push.as_ref()?;
        if !push_cfg.enabled {
            return None;
        }
        let vapid_private = push_cfg.vapid_private.clone()?;
        if push_cfg
            .vapid_public
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
            || vapid_private.trim().is_empty()
        {
            warn!("push: missing VAPID key(s); disabling push service");
            return None;
        }

        let transport = match PushTransport::new(
            &vapid_private,
            push_cfg.vapid_public.as_deref()?,
            push_cfg.contact_email.clone(),
        ) {
            Ok(transport) => transport,
            Err(error) => {
                warn!(%error, "push: invalid VAPID configuration; disabling push service");
                return None;
            }
        };

        Some(Self {
            inner: Arc::new(PushServiceInner {
                transport,
                tenant_id: cfg.tenant_id.clone(),
                recent_remaining: Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn dispatch_event(&self, store: Store, event: ServerEvent) {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Err(err) = inner.handle_event(store, event).await {
                warn!(error = %err, "push: failed to handle event");
            }
        });
    }
}

impl PushServiceInner {
    async fn handle_event(
        self: Arc<Self>,
        store: Store,
        event: ServerEvent,
    ) -> Result<(), PushError> {
        match &event {
            ServerEvent::RemainingUpdated {
                child_id,
                remaining_minutes,
                credit_minutes,
                ..
            } => {
                if !self
                    .should_push_remaining(child_id, *remaining_minutes, *credit_minutes)
                    .await
                {
                    return Ok(());
                }
                let subs = store
                    .list_push_subscriptions_for_child(&self.tenant_id, child_id)
                    .await?;
                if subs.is_empty() {
                    return Ok(());
                }
                let payload = Arc::new(serde_json::to_vec(&event)?);
                self.send_to_subscriptions(store, subs, payload).await
            }
            ServerEvent::PendingCount { .. } => {
                let subs = store.list_all_push_subscriptions(&self.tenant_id).await?;
                if subs.is_empty() {
                    return Ok(());
                }
                let payload = Arc::new(serde_json::to_vec(&event)?);
                self.send_to_subscriptions(store, subs, payload).await
            }
        }
    }

    async fn send_to_subscriptions(
        self: Arc<Self>,
        store: Store,
        subscriptions: Vec<PushSubscription>,
        payload: Arc<Vec<u8>>,
    ) -> Result<(), PushError> {
        for sub in subscriptions {
            let store_clone = store.clone();
            let payload_clone = payload.clone();
            let service = self.clone();
            tokio::spawn(async move {
                if let Err(err) = service.send_single(store_clone, sub, payload_clone).await {
                    warn!(error = %err, "push: send attempt failed");
                }
            });
        }
        Ok(())
    }

    async fn send_single(
        &self,
        store: Store,
        subscription: PushSubscription,
        payload: Arc<Vec<u8>>,
    ) -> Result<(), PushError> {
        let endpoint = subscription.endpoint.clone();

        let result = self
            .transport
            .send(
                &endpoint,
                &subscription.p256dh,
                &subscription.auth,
                payload.as_ref(),
            )
            .await;
        match result {
            Ok(()) => {
                info!(endpoint = %endpoint, "push: delivered");
                if let Err(e) = store
                    .mark_push_delivery_result(subscription.id, true, None)
                    .await
                {
                    warn!(endpoint = %endpoint, error = %e, "push: failed to mark success");
                }
            }
            Err(err) => {
                let err_str = err.to_string();
                warn!(endpoint = %endpoint, error = %err_str, "push: send failed");

                if let Err(e) = store
                    .mark_push_delivery_result(subscription.id, false, Some(&err_str))
                    .await
                {
                    warn!(endpoint = %endpoint, error = %e, "push: failed to mark error");
                }

                if err.is_stale_subscription()
                    && let Err(e) = store
                        .delete_push_subscription(
                            &self.tenant_id,
                            &subscription.child_id,
                            &endpoint,
                        )
                        .await
                {
                    warn!(
                        endpoint = %endpoint,
                        error = %e,
                        "push: failed to remove stale subscription"
                    );
                }

                return Err(err.into());
            }
        }

        Ok(())
    }
}

impl PushServiceInner {
    async fn should_push_remaining(
        &self,
        child_id: &str,
        remaining: i32,
        credit: Option<i32>,
    ) -> bool {
        let mut map = self.recent_remaining.lock().await;
        let now = Utc::now();
        let entry = map
            .entry(child_id.to_string())
            .or_insert(RemainingSnapshot {
                last_seen: now,
                last_remaining: remaining,
                last_credit: credit,
                sent_threshold: false,
            });

        entry.last_seen = now;
        let prev_remaining = entry.last_remaining;
        entry.last_remaining = remaining;

        let increased = remaining > prev_remaining
            || credit
                .zip(entry.last_credit)
                .is_some_and(|(now, old)| now > old);
        entry.last_credit = credit;
        if increased {
            entry.sent_threshold = remaining <= 5;
            return true;
        }

        if remaining > 5 || remaining <= 0 {
            entry.sent_threshold = false;
            return false;
        }

        if !entry.sent_threshold && remaining <= 5 {
            entry.sent_threshold = true;
            return true;
        }

        false
    }
}
