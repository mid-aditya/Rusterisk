use std::sync::Arc;

use dashmap::DashMap;
use tokio::sync::broadcast;

use crate::error::CoreError;
use crate::events::Event;
use crate::model::{
    AorId, CallId, CallSession, CallState, ContactBinding, Subscription, SubscriptionState,
};

/// Normalize a Contact header value to its URI identity so `<sip:u@h>;expires=60`
/// and `<sip:u@h>;expires=120` refer to the same binding.
fn contact_identity(contact: &str) -> String {
    let trimmed = contact.trim();
    if let Some(start) = trimmed.find('<') {
        let after = &trimmed[start + 1..];
        let end = after.find('>').unwrap_or(after.len());
        return after[..end].trim().to_string();
    }
    trimmed.split(';').next().unwrap_or("").trim().to_string()
}

/// Presence/registrar store and call-event publisher.
///
/// Backed by `DashMap` (lock-free reads) for the endpoint table and a
/// `tokio::sync::broadcast` channel for the event bus, so no `Mutex`/`RwLock`
/// is ever held across an `.await`.
#[derive(Clone)]
pub struct Registry {
    endpoints: Arc<DashMap<AorId, Vec<ContactBinding>>>,
    /// Active subscriptions, keyed by Call-ID + local tag
    subscriptions: Arc<DashMap<String, Subscription>>,
    tx: broadcast::Sender<Event>,
}

impl Registry {
    pub fn new() -> (Self, broadcast::Receiver<Event>) {
        let (tx, rx) = broadcast::channel(256);
        (
            Self {
                endpoints: Arc::new(DashMap::new()),
                subscriptions: Arc::new(DashMap::new()),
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
    pub fn register(&self, endpoint: ContactBinding) -> Result<(), CoreError> {
        self.restore_registration(endpoint.clone());
        let _ = self.tx.send(Event::EndpointRegistered(endpoint));
        Ok(())
    }

    /// Insert a persisted registration during startup without re-publishing an event.
    pub fn restore_registration(&self, endpoint: ContactBinding) {
        let aor = endpoint.aor.clone();
        let identity = contact_identity(&endpoint.contact);
        let mut bindings = self.endpoints.entry(aor).or_default();
        if let Some(existing) = bindings
            .iter_mut()
            .find(|ep| contact_identity(&ep.contact) == identity)
        {
            *existing = endpoint;
        } else {
            bindings.push(endpoint);
        }
    }

    pub fn unregister(&self, aor: &str) -> Option<ContactBinding> {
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

    /// Remove a single contact binding (`Expires: 0` for that Contact).
    pub fn unregister_contact(&self, aor: &str, contact: &str) -> Option<ContactBinding> {
        let identity = contact_identity(contact);
        let mut removed = None;
        let mut empty = false;
        if let Some(mut bindings) = self.endpoints.get_mut(aor) {
            if let Some(index) = bindings
                .iter()
                .position(|ep| contact_identity(&ep.contact) == identity)
            {
                removed = Some(bindings.remove(index));
            }
            empty = bindings.is_empty();
        }
        if empty {
            self.endpoints.remove(aor);
        }
        if let Some(contact) = &removed {
            let _ = self.tx.send(Event::EndpointContactRemoved {
                aor: aor.to_string(),
                contact: contact.contact.clone(),
            });
        }
        if removed.is_some() && empty {
            let _ = self.tx.send(Event::EndpointUnregistered {
                aor: aor.to_string(),
            });
        }
        removed
    }

    /// Evict expired contacts across all AORs; returns the number removed.
    pub fn sweep_expired(&self) -> usize {
        let mut removed = 0;
        let aors: Vec<AorId> = self
            .endpoints
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for aor in aors {
            let mut empty = false;
            let mut expired_contacts = Vec::new();
            if let Some(mut bindings) = self.endpoints.get_mut(&aor) {
                let before = bindings.len();
                bindings.retain(|ep| {
                    if ep.is_expired() {
                        expired_contacts.push(ep.contact.clone());
                        false
                    } else {
                        true
                    }
                });
                removed += before - bindings.len();
                empty = bindings.is_empty();
            }
            for contact in expired_contacts {
                let _ = self.tx.send(Event::EndpointContactRemoved {
                    aor: aor.clone(),
                    contact,
                });
            }
            if empty {
                self.endpoints.remove(&aor);
                let _ = self.tx.send(Event::EndpointUnregistered { aor });
            }
        }
        removed
    }

    /// Return all non-expired bindings for an AOR, evicting expired contacts.
    pub fn lookup_all(&self, aor: &str) -> Result<Vec<ContactBinding>, CoreError> {
        let mut empty = false;
        let mut expired_contacts = Vec::new();
        let result = if let Some(mut bindings) = self.endpoints.get_mut(aor) {
            bindings.retain(|ep| {
                if ep.is_expired() {
                    expired_contacts.push(ep.contact.clone());
                    false
                } else {
                    true
                }
            });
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
        for contact in expired_contacts {
            let _ = self.tx.send(Event::EndpointContactRemoved {
                aor: aor.to_string(),
                contact,
            });
        }
        if empty {
            self.endpoints.remove(aor);
            let _ = self.tx.send(Event::EndpointUnregistered {
                aor: aor.to_string(),
            });
            return Err(CoreError::EndpointNotFound(aor.to_string()));
        }
        Ok(result)
    }

    /// Lookup the first live binding for an AOR.
    pub fn lookup(&self, aor: &str) -> Result<ContactBinding, CoreError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Transport;
    use std::net::SocketAddr;
    use std::time::{Duration, SystemTime};

    fn sock(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn endpoint(
        aor: &str,
        contact: &str,
        port: u16,
        expires: u32,
        age_secs: u64,
    ) -> ContactBinding {
        ContactBinding {
            aor: aor.to_string(),
            contact: contact.to_string(),
            transport: Transport::Udp,
            source: sock(port),
            expires,
            registered_at: SystemTime::now() - Duration::from_secs(age_secs),
        }
    }

    #[test]
    fn contact_identity_ignores_display_and_parameters() {
        assert_eq!(
            contact_identity("\"Bob\" <sip:bob@host>;expires=60"),
            "sip:bob@host"
        );
        assert_eq!(
            contact_identity("sip:bob@host;transport=udp;expires=120"),
            "sip:bob@host"
        );
    }

    #[test]
    fn sweep_expired_removes_only_expired_contacts() {
        let (registry, _events) = Registry::new();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5200>;expires=60",
                5200,
                60,
                0,
            ))
            .unwrap();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5300>;expires=60",
                5300,
                60,
                120,
            ))
            .unwrap();

        assert_eq!(registry.sweep_expired(), 1);
        let live = registry.lookup_all("bob").expect("remaining binding");
        assert_eq!(live.len(), 1);
        assert!(live[0].contact.contains("5200"));
        assert_eq!(registry.sweep_expired(), 0);
    }

    #[test]
    fn unregister_contact_removes_only_matching_binding() {
        let (registry, _events) = Registry::new();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5200>;expires=60",
                5200,
                60,
                0,
            ))
            .unwrap();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5300>;expires=60",
                5300,
                60,
                0,
            ))
            .unwrap();

        let removed = registry
            .unregister_contact("bob", "<sip:bob@127.0.0.1:5200>;expires=0")
            .expect("contact removed");
        assert_eq!(removed.source, sock(5200));
        let live = registry.lookup_all("bob").expect("one binding remains");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].source, sock(5300));

        assert!(registry
            .unregister_contact("bob", "<sip:bob@127.0.0.1:5300>")
            .is_some());
        assert!(registry.lookup_all("bob").is_err());
    }

    #[test]
    fn registering_same_contact_uri_refreshes_in_place() {
        let (registry, _events) = Registry::new();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5200>;expires=60",
                5200,
                60,
                0,
            ))
            .unwrap();
        registry
            .register(endpoint(
                "bob",
                "<sip:bob@127.0.0.1:5200>;expires=120",
                5300,
                120,
                0,
            ))
            .unwrap();
        let live = registry.lookup_all("bob").unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].source, sock(5300));
        assert_eq!(live[0].expires, 120);
    }
}
