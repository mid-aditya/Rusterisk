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
    endpoints: DashMap<Aor, Vec<Endpoint>>,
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

    /// Insert/replace a registration. Contacts are upserted per contact URI so
    /// one AOR can hold multiple bindings (parallel forking).
    pub fn register(&self, endpoint: Endpoint) -> Result<(), CoreError> {
        let _ = self.tx.send(Event::EndpointRegistered(endpoint.clone()));
        let aor = endpoint.aor.clone();
        let contact = endpoint.contact.trim().to_string();
        let mut bindings = self.endpoints.entry(aor).or_default();
        if let Some(existing) = bindings.iter_mut().find(|ep| ep.contact.trim() == contact) {
            *existing = endpoint;
        } else {
            bindings.push(endpoint);
        }
        Ok(())
    }

    pub fn unregister(&self, aor: &str) -> Option<Endpoint> {
        let removed = self
            .endpoints
            .remove(aor)
            .and_then(|(_, mut list)| list.pop());
        if removed.is_some() {
            let _ = self.tx.send(Event::EndpointUnregistered {
                aor: aor.to_string(),
            });
        }
        removed
    }

    /// Return all non-expired bindings for an AOR, evicting expired contacts.
    pub fn lookup_all(&self, aor: &str) -> Result<Vec<Endpoint>, CoreError> {
        let mut empty = false;
        let result = if let Some(mut bindings) = self.endpoints.get_mut(aor) {
            bindings.retain(|ep| !ep.is_expired());
            if bindings.is_empty() {
                empty = true;
                Vec::new()
            } else {
                bindings.clone()
            }
        } else {
            empty = true;
            Vec::new()
        };
        if empty {
            self.endpoints.remove(aor);
            return Err(CoreError::EndpointNotFound(aor.to_string()));
        }
        Ok(result)
    }

    /// Lookup the first live binding for an AOR.
    pub fn lookup(&self, aor: &str) -> Result<Endpoint, CoreError> {
        self.lookup_all(aor)?
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::EndpointNotFound(aor.to_string()))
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
