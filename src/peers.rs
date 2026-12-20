use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::RwLock;

use crate::dimse::{parse_move_destination_uri, validate_ae_title};
use crate::stow_client::{is_stow_destination_uri, parse_stow_destination_uri};

pub const MAX_RUNTIME_GATEWAY_PEERS: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum GatewayPeerError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    NotFound(String),
    #[error("maximum number of runtime gateway peers ({MAX_RUNTIME_GATEWAY_PEERS}) reached")]
    TooManyPeers,
}

/// Shared registry combining immutable static CLI/env peers with durable runtime peers
/// persisted to `<data_dir>/gateway_peers.json`.
#[derive(Debug)]
pub struct GatewayPeerRegistry {
    static_peers: BTreeMap<String, String>,
    runtime_peers: RwLock<BTreeMap<String, String>>,
    persist_path: Option<PathBuf>,
}

impl GatewayPeerRegistry {
    pub fn new(
        static_peers: BTreeMap<String, String>,
        persist_path: Option<PathBuf>,
    ) -> Result<Self, GatewayPeerError> {
        let mut initial = BTreeMap::new();
        if let Some(path) = persist_path.as_deref() {
            if path.exists() {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    GatewayPeerError::Invalid(format!(
                        "failed reading persisted gateway peers {}: {e}",
                        path.display()
                    ))
                })?;
                if !raw.trim().is_empty() {
                    let loaded: BTreeMap<String, String> =
                        serde_json::from_str(&raw).map_err(|e| {
                            GatewayPeerError::Invalid(format!(
                                "invalid JSON in gateway peers {}: {e}",
                                path.display()
                            ))
                        })?;
                    for (ae, endpoint) in loaded {
                        // Static CLI/env configuration always takes precedence over persisted entries.
                        if !static_peers.contains_key(&ae) {
                            initial.insert(ae, endpoint);
                        }
                    }
                }
            }
        }
        Ok(Self {
            static_peers,
            runtime_peers: RwLock::new(initial),
            persist_path,
        })
    }

    pub fn get(&self, ae_title: &str) -> Option<String> {
        if let Some(v) = self.static_peers.get(ae_title) {
            return Some(v.clone());
        }
        self.runtime_peers
            .read()
            .ok()
            .and_then(|map| map.get(ae_title).cloned())
    }

    /// Returns sorted `(ae_title, target_spec, is_runtime)` tuples across static and runtime peers.
    pub fn list_all(&self) -> Vec<(String, String, bool)> {
        let mut merged: BTreeMap<String, (String, bool)> = self
            .static_peers
            .iter()
            .map(|(k, v)| (k.clone(), (v.clone(), false)))
            .collect();
        if let Ok(map) = self.runtime_peers.read() {
            for (k, v) in map.iter() {
                merged
                    .entry(k.clone())
                    .or_insert_with(|| (v.clone(), true));
            }
        }
        merged
            .into_iter()
            .map(|(ae, (spec, is_runtime))| (ae, spec, is_runtime))
            .collect()
    }

    pub fn list_ae_titles(&self) -> Vec<String> {
        let mut aes: BTreeSet<String> = self.static_peers.keys().cloned().collect();
        if let Ok(map) = self.runtime_peers.read() {
            for k in map.keys() {
                aes.insert(k.clone());
            }
        }
        aes.into_iter().collect()
    }

    pub fn upsert_runtime(
        &self,
        ae_title: &str,
        endpoint: &str,
    ) -> Result<(String, String), GatewayPeerError> {
        let clean_ae = validate_ae_title(ae_title)
            .map_err(|e| GatewayPeerError::Invalid(format!("invalid AE title: {e}")))?;

        if self.static_peers.contains_key(&clean_ae) {
            return Err(GatewayPeerError::Conflict(format!(
                "peer {clean_ae} is managed by static server configuration"
            )));
        }

        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            return Err(GatewayPeerError::Invalid(
                "peer endpoint must not be empty".to_string(),
            ));
        }
        let stored_spec = if is_stow_destination_uri(trimmed) {
            let parsed =
                parse_stow_destination_uri(trimmed).map_err(GatewayPeerError::Invalid)?;
            parsed.original
        } else {
            parse_move_destination_uri(trimmed)
                .map_err(|e| GatewayPeerError::Invalid(format!("invalid DIMSE endpoint: {e}")))?;
            trimmed.to_string()
        };

        let mut map = self
            .runtime_peers
            .write()
            .map_err(|_| GatewayPeerError::Invalid("peer registry lock poisoned".to_string()))?;
        if !map.contains_key(&clean_ae) && map.len() >= MAX_RUNTIME_GATEWAY_PEERS {
            return Err(GatewayPeerError::TooManyPeers);
        }
        map.insert(clean_ae.clone(), stored_spec.clone());
        self.persist_locked(&map)?;
        Ok((clean_ae, stored_spec))
    }

    pub fn remove_runtime(&self, ae_title: &str) -> Result<String, GatewayPeerError> {
        let clean_ae = ae_title.trim();
        if self.static_peers.contains_key(clean_ae) {
            return Err(GatewayPeerError::Conflict(format!(
                "peer {clean_ae} is managed by static server configuration"
            )));
        }
        let mut map = self
            .runtime_peers
            .write()
            .map_err(|_| GatewayPeerError::Invalid("peer registry lock poisoned".to_string()))?;
        if map.remove(clean_ae).is_none() {
            return Err(GatewayPeerError::NotFound(format!(
                "unknown runtime gateway peer AE: {clean_ae}"
            )));
        }
        self.persist_locked(&map)?;
        Ok(clean_ae.to_string())
    }

    fn persist_locked(&self, map: &BTreeMap<String, String>) -> Result<(), GatewayPeerError> {
        let Some(path) = self.persist_path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    GatewayPeerError::Invalid(format!(
                        "failed creating gateway peers directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_vec_pretty(map).map_err(|e| {
            GatewayPeerError::Invalid(format!("failed serializing gateway peers: {e}"))
        })?;
        std::fs::write(&tmp_path, serialized).map_err(|e| {
            GatewayPeerError::Invalid(format!(
                "failed writing temporary gateway peers file {}: {e}",
                tmp_path.display()
            ))
        })?;
        std::fs::rename(&tmp_path, path).map_err(|e| {
            GatewayPeerError::Invalid(format!(
                "failed replacing gateway peers file {}: {e}",
                path.display()
            ))
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_peers_persist_reload_and_respect_static_immutability() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("gateway_peers.json");

        let mut static_peers = BTreeMap::new();
        static_peers.insert("STATIC_PACS".to_string(), "10.0.0.10:104".to_string());

        let reg = GatewayPeerRegistry::new(static_peers.clone(), Some(path.clone())).unwrap();
        let (ae, spec) = reg
            .upsert_runtime("AI_ROUTER", "stows://ai.example.org/dicomweb/studies")
            .unwrap();
        assert_eq!(ae, "AI_ROUTER");
        assert_eq!(spec, "stows://ai.example.org/dicomweb/studies");

        reg.upsert_runtime("EDGE_SCP", "tls://10.0.0.20:2762?sni=edge.internal")
            .unwrap();

        assert!(matches!(
            reg.upsert_runtime("STATIC_PACS", "10.0.0.99:104"),
            Err(GatewayPeerError::Conflict(_))
        ));
        assert!(matches!(
            reg.remove_runtime("STATIC_PACS"),
            Err(GatewayPeerError::Conflict(_))
        ));

        let reloaded = GatewayPeerRegistry::new(static_peers, Some(path)).unwrap();
        assert_eq!(
            reloaded.get("STATIC_PACS").as_deref(),
            Some("10.0.0.10:104")
        );
        assert_eq!(
            reloaded.get("AI_ROUTER").as_deref(),
            Some("stows://ai.example.org/dicomweb/studies")
        );
        assert_eq!(
            reloaded.get("EDGE_SCP").as_deref(),
            Some("tls://10.0.0.20:2762?sni=edge.internal")
        );
        assert_eq!(
            reloaded.list_ae_titles(),
            vec!["AI_ROUTER", "EDGE_SCP", "STATIC_PACS"]
        );

        let all = reloaded.list_all();
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|(a, _, r)| a == "STATIC_PACS" && !r));
        assert!(all.iter().any(|(a, _, r)| a == "AI_ROUTER" && *r));

        assert_eq!(reloaded.remove_runtime("AI_ROUTER").unwrap(), "AI_ROUTER");
        assert!(reloaded.get("AI_ROUTER").is_none());
        assert!(matches!(
            reloaded.remove_runtime("AI_ROUTER"),
            Err(GatewayPeerError::NotFound(_))
        ));
    }

    #[test]
    fn runtime_peers_validate_ae_uris_and_enforce_cap() {
        let reg = GatewayPeerRegistry::new(BTreeMap::new(), None).unwrap();
        assert!(matches!(
            reg.upsert_runtime("", "10.0.0.1:104"),
            Err(GatewayPeerError::Invalid(_))
        ));
        assert!(matches!(
            reg.upsert_runtime("TOO_LONG_AE_TITLE_123", "10.0.0.1:104"),
            Err(GatewayPeerError::Invalid(_))
        ));
        assert!(matches!(
            reg.upsert_runtime("BAD_URI", "not-a-valid-endpoint"),
            Err(GatewayPeerError::Invalid(_))
        ));

        for i in 0..MAX_RUNTIME_GATEWAY_PEERS {
            reg.upsert_runtime(&format!("PEER_{i:02}"), "10.0.0.1:104")
                .unwrap();
        }
        assert!(matches!(
            reg.upsert_runtime("PEER_OVER", "10.0.0.1:104"),
            Err(GatewayPeerError::TooManyPeers)
        ));
        // Updating an existing peer still succeeds at capacity.
        reg.upsert_runtime("PEER_00", "10.0.0.2:104").unwrap();
        assert_eq!(reg.get("PEER_00").as_deref(), Some("10.0.0.2:104"));
    }
}
