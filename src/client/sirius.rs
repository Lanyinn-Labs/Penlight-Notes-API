//! In-process integration of Sirius Project's MIT-licensed protocol implementation.
//! The unchanged upstream source and its original copyright notices live under
//! Integrated Sirius API proxy client. See docs/upstream-attribution.md for provenance.

use crate::{
    config::SiriusConfig,
    error::AppError,
    ranking::{RankingPoint, RankingRequest, RankingSource},
    region::Region,
};
use serde_json::{json, Value};
use sirius_api_proxy::{client::GameClient, peer::Operation};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

type TableCache = Arc<std::sync::Mutex<std::collections::HashMap<(String, String), Arc<Value>>>>;

pub struct SiriusClient {
    pub core: Arc<GameClient>,
    settings: SiriusConfig,
    player_data: Mutex<Option<(Instant, Arc<Value>)>>,
    table_cache: TableCache,
}

impl SiriusClient {
    pub fn new(settings: SiriusConfig) -> Result<Self, String> {
        if settings.region != sirius_api_proxy::region::Region::Jp {
            return Err("JP integration requires a JP protocol configuration".into());
        }
        let core = GameClient::new(settings.clone())
            .map_err(|error| format!("protocol initialization failed: {error}"))?;
        Ok(Self {
            core,
            settings,
            player_data: Mutex::new(None),
            table_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    pub async fn ready(&self) -> bool {
        let observation = self.core.observation().await;
        observation_status(&observation, chrono::Utc::now(), Duration::from_secs(300)).1
            == "available"
    }

    pub async fn upstream_status(&self, ttl: Duration) -> Value {
        let observation = self.core.observation().await;
        upstream_snapshot(&observation, chrono::Utc::now(), ttl)
    }

    pub async fn resource_snapshot(&self) -> Result<Value, AppError> {
        let snapshot = self
            .core
            .refresh_resource_snapshot()
            .await
            .map_err(map_error)?;
        Ok(json!({"snapshot": snapshot, "stale": false}))
    }

    pub async fn application(&self) -> Result<Value, AppError> {
        let execution = self.core.public_query(Operation::Version {}).await;
        let available = match execution.result {
            Ok(_) => true,
            Err(
                sirius_api_proxy::error::AppError::Grpc(_)
                | sirius_api_proxy::error::AppError::Maintenance(_)
                | sirius_api_proxy::error::AppError::UpstreamUnavailable,
            ) => false,
            Err(error) => return Err(map_error(error)),
        };
        Ok(
            json!({"region":"jp", "status":if available {"available"} else {"unavailable"},
            "platform":self.core.platform(), "observation":execution.observation,
            "supported_rpcs":self.core.supported_routes()}),
        )
    }

    pub async fn query(&self, operation: Operation) -> Result<Value, AppError> {
        let ranking = matches!(
            operation,
            Operation::MusicRanking { .. } | Operation::ChallengeRanking { .. }
        );
        let mut value = self.core.public_call(operation).await.map_err(map_error)?;
        if ranking {
            if let Some(object) = value.as_object_mut() {
                object.remove("myRank");
                object.remove("myScore");
            }
        }
        Ok(value)
    }

    pub async fn whoami(&self) -> Result<Value, AppError> {
        self.core
            .call("/app.player.PlayerService/Whoami", json!({}))
            .await
            .map_err(map_error)
    }

    pub async fn account_data(&self) -> Result<Value, AppError> {
        self.account_data_shared().await.map(|data| (*data).clone())
    }

    pub(crate) async fn account_data_shared(&self) -> Result<Arc<Value>, AppError> {
        let mut cache = self.player_data.lock().await;
        if let Some((at, data)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(15) {
                return Ok(data.clone());
            }
        }
        let data = self
            .core
            .call("/app.player.PlayerService/GetPlayerData", json!({}))
            .await
            .map_err(map_error)?;
        if !data["playerData"].is_object() {
            return Err(AppError::UpstreamInvalidResponse);
        }
        let data = Arc::new(data);
        *cache = Some((Instant::now(), data.clone()));
        Ok(data)
    }

    pub fn master_configured(&self) -> bool {
        self.core.master_directory().is_some()
    }

    pub async fn master_manifest(
        &self,
    ) -> Result<sirius_api_proxy::master_registry::PublishedManifest, AppError> {
        let root = self
            .core
            .master_directory()
            .ok_or(AppError::MasterDataUnavailable)?
            .to_path_buf();
        let scope = sirius_api_proxy::master_registry::Scope {
            region: self.core.region(),
            environment: self.core.environment().into(),
            platform: self.core.platform(),
        };
        tokio::task::spawn_blocking(move || {
            let document = sirius_api_proxy::master_registry::manifest(&root, None, scope)
                .map_err(|error| {
                    tracing::warn!(?error, "cannot load Master manifest");
                    AppError::MasterDataUnavailable
                })?;
            serde_json::from_slice(&document.bytes).map_err(|error| {
                tracing::warn!(?error, "cannot deserialize Master manifest");
                AppError::MasterDataUnavailable
            })
        })
        .await
        .map_err(|_| AppError::MasterDataUnavailable)?
    }

    async fn master_entries_at(
        &self,
        manifest: &sirius_api_proxy::master_registry::PublishedManifest,
        table: &str,
    ) -> Result<Arc<Value>, AppError> {
        let file = manifest
            .files
            .iter()
            .find(|file| file.name.strip_suffix(".json") == Some(table))
            .ok_or(AppError::NotFound)?;
        let root = self
            .core
            .master_directory()
            .ok_or(AppError::MasterDataUnavailable)?
            .to_path_buf();
        let snapshot = manifest.snapshot.clone();
        let hash = file.sha256.clone();
        let table_name = table.to_owned();
        let table_cache = Arc::clone(&self.table_cache);
        tokio::task::spawn_blocking(move || {
            let bytes = sirius_api_proxy::master_registry::table(
                &root,
                sirius_api_proxy::region::Region::Jp,
                &snapshot,
                &table_name,
                &hash,
            )
            .map_err(|error| {
                tracing::warn!(table = %table_name, %snapshot, ?error, "Master table verification failed");
                AppError::MasterDataUnavailable
            })?
            .bytes;
            let key = (table_name, hash);
            if let Some(entries) = table_cache
                .lock()
                .expect("table cache mutex poisoned")
                .get(&key)
                .cloned()
            {
                return Ok(entries);
            }
            let mut document: Value =
                serde_json::from_slice(&bytes).map_err(|_| AppError::MasterDataUnavailable)?;
            let entries = Arc::new(
                document
                    .as_object_mut()
                    .and_then(|map| map.remove("_allData"))
                    .filter(Value::is_array)
                    .ok_or(AppError::MasterDataUnavailable)?,
            );
            let mut cache = table_cache.lock().expect("table cache mutex poisoned");
            if cache.len() >= 32 {
                cache.clear();
            }
            cache.insert(key, Arc::clone(&entries));
            Ok(entries)
        })
        .await
        .map_err(|_| AppError::MasterDataUnavailable)?
    }

    pub async fn master_records_at(
        &self,
        manifest: &sirius_api_proxy::master_registry::PublishedManifest,
        table: &str,
    ) -> Result<Value, AppError> {
        let entries = self.master_entries_at(manifest, table).await?;
        Ok(
            json!({"region":"jp", "source":"master_snapshot", "master_version":manifest.version, "snapshot":manifest.snapshot, "resource_version":manifest.resource_version, "entries":(*entries).clone()}),
        )
    }

    pub async fn master_records(&self, table: &str) -> Result<Value, AppError> {
        self.master_records_at(&self.master_manifest().await?, table)
            .await
    }

    pub async fn catalog(&self, resource: &str) -> Result<Value, AppError> {
        let spec = crate::offline_master::catalog_spec(resource).ok_or(AppError::NotFound)?;
        let manifest = self.master_manifest().await?;
        let document = self.master_records_at(&manifest, spec.table).await?;
        let texts = if spec.needs_text(&document) {
            Some(self.master_records_at(&manifest, "MasterText").await?)
        } else {
            None
        };
        let resource = resource.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::offline_master::normalize_jp_catalog(document, texts.as_ref(), &resource)
        })
        .await
        .map_err(|_| AppError::MasterDataUnavailable)?
    }

    pub async fn catalog_entry(&self, resource: &str, id: &str) -> Result<Value, AppError> {
        let id = crate::offline_master::parse_master_id(id)?;
        let spec = crate::offline_master::catalog_spec(resource).ok_or(AppError::NotFound)?;
        let manifest = self.master_manifest().await?;
        let entries = self.master_entries_at(&manifest, spec.table).await?;
        let entry = entries
            .as_array()
            .ok_or(AppError::MasterDataUnavailable)?
            .iter()
            .find(|entry| {
                entry["_id"].as_i64() == Some(id)
                    || entry["_id"].as_str().and_then(|v| v.parse::<i64>().ok()) == Some(id)
            })
            .cloned()
            .ok_or(AppError::NotFound)?;
        let document = json!({"region":"jp", "source":"master_snapshot", "master_version":manifest.version, "snapshot":manifest.snapshot, "resource_version":manifest.resource_version});
        let texts = if spec.entry_needs_text(&entry) {
            Some(self.master_records_at(&manifest, "MasterText").await?)
        } else {
            None
        };
        crate::offline_master::normalize_jp_catalog_entry(document, entry, texts.as_ref(), resource)
    }

    pub async fn profile_summary(&self, raw: &Value) -> Value {
        // Pin one validated snapshot across all lookups. Public data remains usable
        // when optional enrichment tables are unavailable.
        let manifest = self.master_manifest().await.ok();
        let (ranks, cards, texts) = match &manifest {
            Some(manifest) => tokio::join!(
                self.master_entries_at(manifest, "MasterPlayerRank"),
                self.master_entries_at(manifest, "MasterMemberCard"),
                self.master_entries_at(manifest, "MasterText"),
            ),
            None => return super::profile::summarize(raw, None, None, None, None),
        };
        let ranks = ranks.ok();
        let cards = cards.ok();
        let texts = texts.ok();
        super::profile::summarize(
            raw,
            ranks
                .as_deref()
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            cards
                .as_deref()
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            texts
                .as_deref()
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            manifest.as_ref().map(|manifest| manifest.version.as_str()),
        )
    }

    pub fn start_worker(&self) -> Result<Option<BackgroundTask>, String> {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        // Configuration allows exactly one Master update mode.
        let handle = if self.settings.master_update.is_some() {
            let worker = sirius_api_proxy::master_update::MasterUpdater::new(
                &self.settings,
                self.core.clone(),
            )
            .map_err(|_| "Master updater initialization failed")?;
            tokio::spawn(worker.run(receiver))
        } else if self.settings.master_sync.is_some() {
            let worker =
                sirius_api_proxy::master_sync::Syncer::new(&self.settings, self.core.clone())
                    .map_err(|_| "Master synchronization initialization failed")?;
            tokio::spawn(worker.run(receiver))
        } else {
            return Ok(None);
        };
        Ok(Some(BackgroundTask { shutdown, handle }))
    }
}

pub struct BackgroundTask {
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl BackgroundTask {
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if tokio::time::timeout(Duration::from_secs(5), &mut self.handle)
            .await
            .is_err()
        {
            self.handle.abort();
        }
    }
}

impl Drop for BackgroundTask {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.handle.abort();
    }
}

pub fn map_error(error: sirius_api_proxy::error::AppError) -> AppError {
    use sirius_api_proxy::error::AppError as Upstream;
    match error {
        Upstream::AccountUnavailable
        | Upstream::PeerAccountUnavailable
        | Upstream::Grpc(7 | 16) => AppError::UpstreamAuthenticationUnavailable,
        Upstream::Grpc(8) => AppError::UpstreamRateLimited,
        Upstream::Grpc(5) | Upstream::NotFound => AppError::NotFound,
        Upstream::Maintenance(_) => AppError::UpstreamMaintenance,
        Upstream::Grpc(14)
        | Upstream::Transport
        | Upstream::Proxy
        | Upstream::NodeUnavailable
        | Upstream::UpstreamUnavailable
        | Upstream::SnapshotUnavailable
        | Upstream::AuthUnavailable => AppError::UpstreamUnavailable,
        Upstream::Grpc(status) => AppError::UpstreamGameError(status),
        Upstream::Timeout => AppError::UpstreamTimeout,
        Upstream::UnsupportedRegionOperation => AppError::ProtocolPending,
        Upstream::InvalidRequest => AppError::InvalidQuery,
        Upstream::MasterUnavailable => AppError::MasterDataUnavailable,
        Upstream::PeerIdentityMismatch
        | Upstream::ProtocolDefinition
        | Upstream::Config(_)
        | Upstream::Unauthorized
        | Upstream::Forbidden
        | Upstream::Protocol => AppError::UpstreamInvalidResponse,
    }
}

pub struct SiriusRankingSource(pub Option<Arc<SiriusClient>>);

impl RankingSource for SiriusRankingSource {
    fn fetch<'a>(
        &'a self,
        region: Region,
        request: &'a RankingRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<RankingPoint>, AppError>> + Send + 'a>> {
        Box::pin(async move {
            if region != Region::Jp {
                return Err(AppError::ProtocolPending);
            }
            let client = self.0.as_ref().ok_or(AppError::ProtocolPending)?;
            let data = client
                .query(Operation::EventRanking {
                    event_id: request.event_id,
                    ranks: request.ranks.clone(),
                })
                .await?;
            ranking_points(&data)
        })
    }
}

fn ranking_points(data: &Value) -> Result<Vec<RankingPoint>, AppError> {
    if !data.is_object() {
        return Err(AppError::UpstreamInvalidResponse);
    }
    let entries = match data.get("ranking") {
        None => return Ok(Vec::new()), // An empty Protobuf repeated field may be absent.
        Some(value) => value.as_array().ok_or(AppError::UpstreamInvalidResponse)?,
    };
    entries
        .iter()
        .map(|entry| {
            let integer = |field: &str| {
                entry[field]
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or(AppError::UpstreamInvalidResponse)
            };
            Ok(RankingPoint {
                rank: integer("rank")?,
                point: if entry.get("point").is_none() {
                    0
                } else {
                    integer("point")?
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod ranking_tests {
    use super::*;
    #[test]
    fn protobuf_rankings_keep_zero_and_reject_malformed_data() {
        assert!(ranking_points(&json!({})).unwrap().is_empty());
        assert!(ranking_points(&json!({"ranking":[]})).unwrap().is_empty());
        assert_eq!(
            ranking_points(&json!({"ranking":[{"rank":100}]})).unwrap(),
            vec![RankingPoint {
                rank: 100,
                point: 0
            }]
        );
        assert_eq!(
            ranking_points(&json!({"ranking":[{"rank":1,"point":2147483647}]})).unwrap()[0].point,
            i32::MAX
        );
        for invalid in [
            json!(null),
            json!([]),
            json!({"ranking":null}),
            json!({"ranking":[{"rank":1,"point":null}]}),
            json!({"ranking":[{"rank":1,"point":2147483648u64}]}),
            json!({"ranking":[{"point":100}]}),
            json!({"ranking":[{"rank":"100"}]}),
        ] {
            assert!(ranking_points(&invalid).is_err(), "{invalid}");
        }
    }
}

pub fn envelope(data: Value) -> Value {
    json!({"region":"jp", "source":"official_game_service", "protocol_implementation":"sirius_api_proxy", "data":data})
}

fn observation_status(
    observation: &sirius_api_proxy::client::Observation,
    now: chrono::DateTime<chrono::Utc>,
    ttl: Duration,
) -> (Option<u64>, &'static str) {
    let age_ms = observation
        .observed_at
        .map(|at| (now - at).num_milliseconds().max(0) as u64);
    let status = match age_ms {
        None => "unknown",
        Some(age) if u128::from(age) >= ttl.as_millis() => "stale",
        _ if observation.grpc_status == Some(0) && !observation.maintenance => "available",
        _ => "unavailable",
    };
    (age_ms, status)
}

fn upstream_snapshot(
    observation: &sirius_api_proxy::client::Observation,
    now: chrono::DateTime<chrono::Utc>,
    ttl: Duration,
) -> Value {
    let (age_ms, status) = observation_status(observation, now, ttl);
    json!({"configured":true, "status":status, "last_observed_at":observation.observed_at,
        "age_ms":age_ms, "grpc_status":observation.grpc_status,
        "application_code":observation.application_code, "maintenance":observation.maintenance})
}

#[cfg(test)]
mod health_tests {
    use super::*;
    #[test]
    fn health_distinguishes_unknown_success_failure_maintenance_and_staleness() {
        let now = chrono::Utc::now();
        let ttl = Duration::from_secs(300);
        let mut observation = sirius_api_proxy::client::Observation::default();
        assert_eq!(
            upstream_snapshot(&observation, now, ttl)["status"],
            "unknown"
        );
        observation.observed_at = Some(now);
        observation.grpc_status = Some(0);
        assert_eq!(
            upstream_snapshot(&observation, now, ttl)["status"],
            "available"
        );
        observation.maintenance = true;
        assert_eq!(
            upstream_snapshot(&observation, now, ttl)["status"],
            "unavailable"
        );
        observation.maintenance = false;
        observation.application_code = Some("CLIENT_UPDATE_REQUIRED".into());
        observation.grpc_status = Some(2);
        let health = upstream_snapshot(&observation, now, ttl);
        assert_eq!(health["status"], "unavailable");
        assert_eq!(health["application_code"], "CLIENT_UPDATE_REQUIRED");
        observation.application_code = None;
        observation.grpc_status = Some(16);
        assert_eq!(
            upstream_snapshot(&observation, now, ttl)["status"],
            "unavailable"
        );
        observation.grpc_status = Some(0);
        assert_eq!(
            upstream_snapshot(&observation, now + chrono::Duration::seconds(301), ttl)["status"],
            "stale"
        );
    }
}
