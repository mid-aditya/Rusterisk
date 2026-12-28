//! Multi-node cluster runtime: membership heartbeat and CDR single-writer lease.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use pbx_acd::{ClusterNode, Store, CDR_WRITER_LEASE};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::ClusterConfig;

pub struct ClusterRuntime {
    node_id: String,
    address: String,
    store: Arc<Store>,
    draining: Arc<AtomicBool>,
    is_cdr_writer: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl ClusterRuntime {
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn is_cdr_writer(&self) -> bool {
        self.is_cdr_writer.load(Ordering::Relaxed)
    }

    pub fn cdr_writer_flag(&self) -> Arc<AtomicBool> {
        self.is_cdr_writer.clone()
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    /// Mark this node as draining in the cluster table so the replacement node
    /// can be promoted while existing calls finish here.
    pub async fn begin_drain(&self) {
        self.draining.store(true, Ordering::Relaxed);
        let node = ClusterNode {
            node_id: self.node_id.clone(),
            address: self.address.clone(),
            role: "draining".to_string(),
            last_seen: SystemTime::now(),
        };
        if let Err(error) = self.store.upsert_cluster_node(&node).await {
            warn!(%error, node_id = %self.node_id, "failed to mark cluster node draining");
        } else {
            info!(node_id = %self.node_id, "cluster node marked draining");
        }
    }

    /// Stop cluster background tasks and hand the CDR single-writer lease to
    /// another node immediately (instead of waiting for the TTL to expire).
    pub async fn release(&self) {
        self.abort();
        let was_writer = self.is_cdr_writer.swap(false, Ordering::Relaxed);
        if let Err(error) = self
            .store
            .release_cluster_lease(CDR_WRITER_LEASE, &self.node_id)
            .await
        {
            warn!(%error, node_id = %self.node_id, "failed to release CDR lease");
        } else if was_writer {
            info!(node_id = %self.node_id, "released CDR single-writer lease");
        }
    }

    pub fn abort(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

pub async fn start(
    store: Arc<Store>,
    config: &ClusterConfig,
) -> Result<Arc<ClusterRuntime>, pbx_acd::StoreError> {
    let node_id = config.node_id.clone();
    let node = ClusterNode {
        node_id: node_id.clone(),
        address: config.address.clone(),
        role: config.role.clone(),
        last_seen: SystemTime::now(),
    };
    store.upsert_cluster_node(&node).await?;

    let lease_ttl = Duration::from_secs(config.lease_ttl_secs.max(1));
    let is_cdr_writer = Arc::new(AtomicBool::new(!config.cdr_single_writer));
    if config.cdr_single_writer {
        let acquired = store
            .acquire_cluster_lease(CDR_WRITER_LEASE, &node_id, lease_ttl)
            .await?;
        is_cdr_writer.store(acquired, Ordering::Relaxed);
    }
    info!(
        node_id = %node_id,
        address = %config.address,
        role = %config.role,
        cdr_single_writer = config.cdr_single_writer,
        cdr_writer = is_cdr_writer.load(Ordering::Relaxed),
        "cluster node registered"
    );

    let mut handles = Vec::new();
    let draining = Arc::new(AtomicBool::new(false));
    {
        let store = store.clone();
        let node_id = node_id.clone();
        let address = config.address.clone();
        let role = config.role.clone();
        let draining = draining.clone();
        let interval_secs = config.heartbeat_secs.max(1);
        handles.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
            interval.tick().await;
            loop {
                interval.tick().await;
                let role = if draining.load(Ordering::Relaxed) {
                    "draining".to_string()
                } else {
                    role.clone()
                };
                let node = ClusterNode {
                    node_id: node_id.clone(),
                    address: address.clone(),
                    role,
                    last_seen: SystemTime::now(),
                };
                if let Err(error) = store.upsert_cluster_node(&node).await {
                    warn!(%error, %node_id, "cluster heartbeat failed");
                }
            }
        }));
    }

    if config.cdr_single_writer {
        let store = store.clone();
        let node_id = node_id.clone();
        let flag = is_cdr_writer.clone();
        let renew_secs = (config.lease_ttl_secs / 2).max(1);
        handles.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(renew_secs));
            interval.tick().await;
            loop {
                interval.tick().await;
                match store
                    .acquire_cluster_lease(CDR_WRITER_LEASE, &node_id, lease_ttl)
                    .await
                {
                    Ok(acquired) => {
                        let previous = flag.swap(acquired, Ordering::Relaxed);
                        if previous != acquired {
                            if acquired {
                                info!(%node_id, "cluster acquired CDR single-writer lease");
                            } else {
                                warn!(%node_id, "cluster lost CDR single-writer lease");
                            }
                        }
                    }
                    Err(error) => {
                        warn!(%error, %node_id, "cluster lease renewal failed");
                        flag.store(false, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    Ok(Arc::new(ClusterRuntime {
        node_id,
        address: config.address.clone(),
        store,
        draining,
        is_cdr_writer,
        handles,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn memory_store() -> Arc<Store> {
        let store = Store::connect("sqlite::memory:")
            .await
            .expect("sqlite memory");
        store.migrate().await.expect("migrate");
        Arc::new(store)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registers_nodes_and_elects_single_cdr_writer() {
        let store = memory_store().await;
        let first_config = ClusterConfig {
            enabled: true,
            node_id: "node-a".to_string(),
            address: "127.0.0.1:5060".to_string(),
            cdr_single_writer: true,
            lease_ttl_secs: 2,
            heartbeat_secs: 1,
            ..ClusterConfig::default()
        };
        let first = start(store.clone(), &first_config)
            .await
            .expect("first node start");
        assert!(first.is_cdr_writer());
        let nodes = store.cluster_nodes().await.expect("nodes");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, "node-a");
        assert_eq!(
            store
                .cluster_lease_holder(CDR_WRITER_LEASE)
                .await
                .expect("holder")
                .as_deref(),
            Some("node-a")
        );

        let second_config = ClusterConfig {
            enabled: true,
            node_id: "node-b".to_string(),
            address: "127.0.0.1:5061".to_string(),
            cdr_single_writer: true,
            lease_ttl_secs: 2,
            heartbeat_secs: 1,
            ..ClusterConfig::default()
        };
        let second = start(store.clone(), &second_config)
            .await
            .expect("second node start");
        assert!(!second.is_cdr_writer());
        assert_eq!(store.cluster_nodes().await.expect("nodes").len(), 2);
        assert_eq!(
            store
                .cluster_lease_holder(CDR_WRITER_LEASE)
                .await
                .expect("holder")
                .as_deref(),
            Some("node-a"),
            "existing lease holder keeps the CDR single-writer role"
        );
        first.abort();
        second.abort();
        let _ = Duration::from_millis(1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_marks_node_and_releases_cdr_lease() {
        let store = memory_store().await;
        let config = ClusterConfig {
            enabled: true,
            node_id: "node-a".to_string(),
            address: "127.0.0.1:5060".to_string(),
            cdr_single_writer: true,
            lease_ttl_secs: 2,
            heartbeat_secs: 1,
            ..ClusterConfig::default()
        };
        let runtime = start(store.clone(), &config).await.expect("node start");
        assert!(runtime.is_cdr_writer());
        assert!(!runtime.is_draining());

        runtime.begin_drain().await;
        assert!(runtime.is_draining());
        let nodes = store.cluster_nodes().await.expect("nodes");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].role, "draining");

        runtime.release().await;
        assert!(!runtime.is_cdr_writer());
        assert_eq!(
            store
                .cluster_lease_holder(CDR_WRITER_LEASE)
                .await
                .expect("holder"),
            None,
            "lease is released immediately so the replacement node can take over"
        );
    }
}
