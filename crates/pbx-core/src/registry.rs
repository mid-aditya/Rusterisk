use dashmap::DashMap;
use tokio::sync::broadcast;

use crate::error::CoreError;
use crate::events::Event;
use crate::model::{
    Aor, CallId, CallSession, CallState, Endpoint, Subscription, SubscriptionState,
};

/// Presence/registrar store and call-event publisher.
///
/// Backed by `DashMap` (lock-free reads) for the endpoint table and a
/// `tokio::sync::broadcast` channel for the event bus, so no `Mutex`/`RwLock`
/// is ever held across an `.await`.
pub struct Registry {
    endpoints: DashMap<Aor, Endpoint>,
    /// Active subscriptions, keyed by Call-ID + local tag
    subscriptions: DashMap<String, Subscription>,
    tx: broadcast::Sender<Event>,
}

impl Registry {
    pub fn new() -> (Self, broadcast::Receiver<Event>) {
        let (tx, rx) = broadcast::channel(256);
        (
            Self {
                endpoints: DashMap::new(),
                subscriptions: DashMap::new(),
                tx,
            },
            rx,
        )
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// Insert/replace a registration. Upsert semantics: an already-registered
    /// AOR is simply refreshed.
    pub fn register(&self, endpoint: Endpoint) -> Result<(), CoreError> {
        let _ = self.tx.send(Event::EndpointRegistered(endpoint.clone()));
        self.endpoints.insert(endpoint.aor.clone(), endpoint);
        Ok(())
    }

    pub fn unregister(&self, aor: &str) -> Option<Endpoint> {
        let removed = self.endpoints.remove(aor).map(|(_, ep)| ep);
        if removed.is_some() {
            let _ = self.tx.send(Event::EndpointUnregistered {
                aor: aor.to_string(),
            });
        }
        removed
    }

    /// Lookup an endpoint, evicting it eagerly if its registration has expired.
    pub fn lookup(&self, aor: &str) -> Result<Endpoint, CoreError> {
        if let Some(ep) = self.endpoints.get(aor) {
            if ep.is_expired() {
                drop(ep);
                self.endpoints.remove(aor);
                return Err(CoreError::EndpointNotFound(aor.to_string()));
            }
            return Ok(ep.clone());
        }
        Err(CoreError::EndpointNotFound(aor.to_string()))
    }

    pub fn create_call(&self, session: CallSession) {
        let _ = self.tx.send(Event::CallCreated(session));
    }

    pub fn set_call_state(&self, call_id: CallId, state: CallState) {
        let _ = self.tx.send(Event::CallStateChanged { call_id, state });
    }

    /// Store a subscription.
    pub fn store_subscription(&self, subscription: Subscription) {
        let key = format!("{};{}", subscription.call_id, subscription.local_tag);
        self.subscriptions.insert(key, subscription);
    }

    /// Retrieve a subscription by Call-ID and local tag.
    pub fn get_subscription(&self, call_id: &str, local_tag: &str) -> Option<Subscription> {
        let key = format!("{call_id};{local_tag}");
        self.subscriptions.get(&key).map(|s| s.clone())
    }

    /// Update a subscription's state.
    pub fn update_subscription_state(
        &self,
        call_id: &str,
        local_tag: &str,
        state: SubscriptionState,
    ) -> bool {
        let key = format!("{call_id};{local_tag}");
        if let Some(mut sub) = self.subscriptions.get_mut(&key) {
            sub.state = state;
            true
        } else {
            false
        }
    }

    /// Remove a subscription.
    pub fn remove_subscription(&self, call_id: &str, local_tag: &str) -> Option<Subscription> {
        let key = format!("{call_id};{local_tag}");
        self.subscriptions.remove(&key).map(|(_, s)| s)
    }

    /// Send an event on the event bus.
    pub fn send_event(&self, event: Event) {
        let _ = self.tx.send(event);
    }
}
