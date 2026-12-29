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
use sirius_core::{error::AppError as UpstreamError, future::BoxFuture, scope::Scope};
use sirius_game::GameClient;
use sirius_internal::{observation::Observation, peer::Operation};
use sirius_master::published::PublishedManifest;
use sirius_master_pipeline::{
    hub::{PublicationHub, Workers},
    sync::{self, Syncer},
    target::{MasterTarget, MasterTargetSource, TargetError},
    update::{self, MasterUpdater},
};
use sirius_routing::{QueryService, Settings as RoutingSettings};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

type TableCache = Arc<std::sync::Mutex<std::collections::HashMap<(String, String), Arc<Value>>>>;

const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

struct GameMasterTargets(Arc<GameClient>);
impl MasterTargetSource for GameMasterTargets {
    fn current(&self) -> BoxFuture<'_, Result<MasterTarget, TargetError>> {
        Box::pin(async {
            match self.0.announced_master().await {
                Ok(announced) => Ok(MasterTarget {
                    version: announced.version,
                    resource_version: announced.resource_version,
                    root: announced.cdn_root,
                    password: announced.cdn_password,
                }),
                Err(UpstreamError::Maintenance(_)) => Err(TargetError::Maintenance),
                Err(_) => Err(TargetError::Unavailable),
            }
        })
    }
}

pub struct SiriusClient {
    pub core: Arc<GameClient>,
    queries: QueryService,
    hub: Arc<PublicationHub>,
    settings: SiriusConfig,
    player_data: Mutex<Option<(Instant, Arc<Value>)>>,
    table_cache: TableCache,
}

impl SiriusClient {
    pub fn new(settings: SiriusConfig) -> Result<Self, String> {
        if settings.game.region != sirius_core::region::Region::Jp {
            return Err("JP integration requires a JP protocol configuration".into());
        }
        let core = GameClient::new(settings.game.clone())
            .map_err(|error| format!("protocol initialization failed: {error}"))?;
        let routing = match &settings.node_routing {
            Some(policy) => {
                let tokens = policy
                    .tokens()
                    .map_err(|error| format!("peer routing configuration failed: {error}"))?;
                Some(RoutingSettings {
                    region: settings.game.region,
                    policy: policy.clone(),
                    tokens,
                })
            }
            None => None,
        };
        let queries = QueryService::new(core.clone(), routing)
            .map_err(|error| format!("query router initialization failed: {error}"))?;
        let scope = Scope {
            region: settings.game.region,
            environment: settings.game.environment.clone(),
            platform: settings.game.platform,
        };
        let hub = Arc::new(PublicationHub::new(
            scope,
            Workers {
                update: settings.master_update.is_some(),
                sync: settings.master_sync.is_some(),
                git: false,
                database: false,
            },
        ));
        Ok(Self {
            core,
            queries,
            hub,
            settings,
            player_data: Mutex::new(None),
            table_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    pub fn master_update_status(&self) -> Value {
        self.hub.update_status()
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
        let execution = self.queries.query(Operation::Version {}).await;
        let available = match execution.result {
            Ok(_) => true,
            Err(
                UpstreamError::Grpc(_)
                | UpstreamError::Maintenance(_)
                | UpstreamError::UpstreamUnavailable,
            ) => false,
            Err(error) => return Err(map_error(error)),
        };
        let routes = sirius_core::rpc::for_family(self.settings.game.region.family());
        Ok(
            json!({"region":"jp", "status":if available {"available"} else {"unavailable"},
            "platform":self.settings.game.platform, "observation":execution.observation,
            "supported_rpcs":routes}),
        )
    }

    pub async fn query(&self, operation: Operation) -> Result<Value, AppError> {
        let ranking = matches!(
            operation,
            Operation::MusicRanking { .. } | Operation::ChallengeRanking { .. }
        );
        let mut value = self.queries.call(operation).await.map_err(map_error)?;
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
        self.settings.master_directory.is_some()
    }

    pub async fn master_manifest(&self) -> Result<PublishedManifest, AppError> {
        let root = self
            .settings
            .master_directory
            .clone()
            .ok_or(AppError::MasterDataUnavailable)?;
        let scope = Scope {
            region: self.settings.game.region,
            environment: self.settings.game.environment.clone(),
            platform: self.settings.game.platform,
        };
        tokio::task::spawn_blocking(move || {
            let document =
                sirius_master::published::manifest(&root, None, scope).map_err(|error| {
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
        manifest: &PublishedManifest,
        table: &str,
    ) -> Result<Arc<Value>, AppError> {
        let file = manifest
            .files
            .iter()
            .find(|file| file.name.strip_suffix(".json") == Some(table))
            .ok_or(AppError::NotFound)?;
        let root = self
            .settings
            .master_directory
            .clone()
            .ok_or(AppError::MasterDataUnavailable)?;
        let snapshot = manifest.snapshot.clone();
        let hash = file.sha256.clone();
        let table_name = table.to_owned();
        let table_cache = Arc::clone(&self.table_cache);
        tokio::task::spawn_blocking(move || {
            let bytes = sirius_master::published::table(
                &root,
                sirius_core::region::Region::Jp,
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
        manifest: &PublishedManifest,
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

    pub fn build_master_updater(&self) -> Result<Arc<MasterUpdater>, String> {
        let policy = self
            .settings
            .master_update
            .as_ref()
            .ok_or("Master update configuration is unavailable")?
            .clone();
        let directory = self
            .settings
            .master_directory
            .clone()
            .ok_or("Master directory is unavailable")?;
        let secrets = policy
            .secrets()
            .map_err(|_| "Master update secrets are unavailable")?;
        let cdn_credential = self
            .settings
            .game
            .cdn_credential_env
            .contains_key(&self.settings.game.default_cdn_root);
        let settings = update::Settings {
            region: self.settings.game.region,
            directory,
            policy,
            secrets,
            cdn_root: self.settings.game.default_cdn_root.clone(),
            cdn_credential,
            retention: None,
            user_agent: USER_AGENT,
        };
        MasterUpdater::new(
            settings,
            Box::new(GameMasterTargets(self.core.clone())),
            self.hub.clone(),
        )
        .map_err(|_| "Master updater initialization failed".into())
    }

    pub fn start_worker(&self) -> Result<Option<BackgroundTask>, String> {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        // Configuration allows exactly one Master update mode.
        let handle = if self.settings.master_update.is_some() {
            let worker = self.build_master_updater()?;
            tokio::spawn(worker.run(receiver))
        } else if let Some(policy) = &self.settings.master_sync {
            let directory = self
                .settings
                .master_directory
                .clone()
                .ok_or("Master directory is unavailable")?;
            let token = policy
                .token()
                .map_err(|_| "Master synchronization token is unavailable")?;
            let scope = Scope {
                region: self.settings.game.region,
                environment: self.settings.game.environment.clone(),
                platform: self.settings.game.platform,
            };
            let worker = Syncer::new(
                sync::Settings {
                    policy: policy.clone(),
                    scope,
                    directory,
                    token,
                    retention: None,
                },
                Some(self.hub.clone()),
            )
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

pub fn map_error(error: UpstreamError) -> AppError {
    use UpstreamError as Upstream;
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
        | Upstream::Settings(_)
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
    observation: &Observation,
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
    observation: &Observation,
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
        let mut observation = Observation::default();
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
