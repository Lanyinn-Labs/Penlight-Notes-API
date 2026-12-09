use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::{header::CACHE_CONTROL, HeaderValue},
    response::IntoResponse,
    Json,
};
use serde::{ser::SerializeSeq, Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sirius_api_proxy::{master_registry::PublishedManifest, peer::Operation};
use std::{path::Path as FsPath, sync::Arc};

use super::SharedState;
use crate::{client::sirius::SiriusClient, error::AppError, offline_master, region::Region};

#[derive(Serialize)]
pub(super) struct Envelope<T> {
    region: &'static str,
    source: &'static str,
    protocol_implementation: &'static str,
    data: T,
}

pub(super) fn envelope_json<T: Serialize>(data: T) -> Json<Envelope<T>> {
    Json(Envelope {
        region: "jp",
        source: "official_game_service",
        protocol_implementation: "sirius_api_proxy",
        data,
    })
}

struct SharedValue(Arc<Value>);

impl Serialize for SharedValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

struct UserResource {
    data: Arc<Value>,
    field: &'static str,
}

impl Serialize for UserResource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.data["playerData"].get(self.field) {
            Some(value) => value.serialize(serializer),
            None if matches!(
                self.field,
                "myProfile" | "playerMissionData" | "tutorialProgress"
            ) =>
            {
                serializer.serialize_unit()
            }
            None => serializer.serialize_seq(Some(0))?.end(),
        }
    }
}

fn disabled_upstream_status() -> Value {
    json!({"configured":false,"status":"disabled","last_observed_at":null,"age_ms":null})
}

async fn upstream_status(state: &SharedState) -> Value {
    match &state.sirius {
        Some(client) if state.config.region(Region::Jp).enabled => {
            client
                .upstream_status(state.config.upstream_status_ttl)
                .await
        }
        _ => disabled_upstream_status(),
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    service: &'static str,
    upstream_ready: bool,
    upstream: Value,
    master_update: MasterUpdateHealth,
}

#[derive(Serialize)]
#[serde(untagged)]
enum MasterUpdateHealth {
    Disabled {
        status: &'static str,
    },
    Enabled {
        status: Value,
        started_at: Value,
        completed_at: Value,
    },
}

pub async fn health(State(state): State<SharedState>) -> impl IntoResponse {
    let (upstream, master_update) = match &state.sirius {
        Some(client) => {
            let (upstream, mut raw) =
                tokio::join!(upstream_status(&state), client.core.master_update_status());
            // Health is public: expose task state, never account data or private diagnostics.
            (
                upstream,
                MasterUpdateHealth::Enabled {
                    status: raw["status"].take(),
                    started_at: raw["started_at"].take(),
                    completed_at: raw["completed_at"].take(),
                },
            )
        }
        None => (
            disabled_upstream_status(),
            MasterUpdateHealth::Disabled { status: "disabled" },
        ),
    };
    Json(HealthResponse {
        status: "ok",
        service: "penlight-notes-api",
        upstream_ready: upstream["status"] == "available",
        upstream,
        master_update,
    })
}

#[derive(Serialize)]
struct VersionResponse {
    name: &'static str,
    version: &'static str,
    stage: &'static str,
    protocol_implementation: &'static str,
    upstream_version: &'static str,
    protocol_revision: &'static str,
    protocol_version: Option<String>,
}

pub async fn version(State(state): State<SharedState>) -> impl IntoResponse {
    let upstream = crate::upstream::provenance();
    let protocol = state
        .sirius
        .as_ref()
        .and_then(|client| client.core.protocol_status().ok());
    Json(VersionResponse {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        stage: "online",
        protocol_implementation: "sirius-api-proxy",
        upstream_version: &upstream.version,
        protocol_revision: &upstream.revision,
        protocol_version: protocol.map(|status| status.version),
    })
}

#[derive(Serialize)]
struct ServersResponse<'a> {
    servers: Vec<ServerEntry<'a>>,
}

#[derive(Serialize)]
struct ServerEntry<'a> {
    region: Region,
    enabled: bool,
    client_version: Option<&'a str>,
    upstream_configured: bool,
    upstream_ready: bool,
    status: &'static str,
}

pub async fn servers(State(config): State<SharedState>) -> impl IntoResponse {
    let upstream = upstream_status(&config).await;
    let upstream_ready = upstream["status"] == "available";
    let servers = config
        .config
        .regions
        .iter()
        .map(|region| ServerEntry {
            region: region.region,
            enabled: region.enabled,
            client_version: region
                .sirius
                .as_ref()
                .map(|protocol| protocol.client_version.as_str()),
            upstream_configured: region.sirius.is_some(),
            upstream_ready: region.region == Region::Jp && region.enabled && upstream_ready,
            status: if !region.enabled {
                "disabled"
            } else if region.sirius.is_some() {
                "protocol_configured"
            } else {
                "protocol_pending"
            },
        })
        .collect();
    Json(ServersResponse { servers }).into_response()
}

pub async fn resource_snapshot(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<Json<Value>, AppError> {
    online(&state, Region::parse(&region)?)?
        .resource_snapshot()
        .await
        .map(Json)
}

pub async fn application(
    State(config): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let region = Region::parse(&region)?;
    online(&config, region)?
        .application()
        .await
        .map(envelope_json)
}

pub(super) fn online(state: &SharedState, region: Region) -> Result<&SiriusClient, AppError> {
    if !state.config.region(region).enabled {
        return Err(AppError::RegionDisabled);
    }
    if region != Region::Jp {
        return Err(AppError::ProtocolPending);
    }
    state.sirius.as_deref().ok_or(AppError::ProtocolPending)
}

pub(super) enum JpMasterBackend<'a> {
    Online(&'a SiriusClient),
    Offline(&'a FsPath),
}

pub(super) fn jp_master_backend(
    state: &SharedState,
    region: Region,
) -> Result<JpMasterBackend<'_>, AppError> {
    let settings = state.config.region(region);
    if !settings.enabled {
        return Err(AppError::RegionDisabled);
    }
    if region != Region::Jp {
        return Err(AppError::ProtocolPending);
    }
    if let Some(client) = state
        .sirius
        .as_deref()
        .filter(|client| client.master_configured())
    {
        return Ok(JpMasterBackend::Online(client));
    }
    let directory = settings
        .master_dir
        .as_deref()
        .ok_or(AppError::MasterDataUnavailable)?;
    Ok(JpMasterBackend::Offline(directory))
}

pub(super) async fn jp_master_table(
    state: &SharedState,
    region: Region,
    table: &str,
) -> Result<Value, AppError> {
    match jp_master_backend(state, region)? {
        JpMasterBackend::Online(client) => client.master_records(table).await,
        JpMasterBackend::Offline(directory) => {
            offline_master::records(region, directory, table).await
        }
    }
}

fn private_online(state: &SharedState, region: Region) -> Result<&SiriusClient, AppError> {
    // Private account queries require configured frontend authentication even if
    // the operator deliberately leaves public resource routes unauthenticated.
    if state.config.api_key.is_none() {
        return Err(AppError::Unauthorized);
    }
    online(state, region)
}

pub(super) fn positive(raw: &str) -> Result<i64, AppError> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or(AppError::InvalidQuery)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnouncementQuery {
    #[serde(default)]
    tab: i32,
}

pub async fn announcements(
    State(state): State<SharedState>,
    Path(region): Path<String>,
    query: Result<Query<AnnouncementQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let Query(query) = query.map_err(|_| AppError::InvalidQuery)?;
    online(&state, Region::parse(&region)?)?
        .query(Operation::Announcements { tab: query.tab })
        .await
        .map(envelope_json)
}

pub async fn announcement(
    State(state): State<SharedState>,
    Path((region, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    online(&state, Region::parse(&region)?)?
        .query(Operation::Announcement { id: positive(&id)? })
        .await
        .map(envelope_json)
}

#[derive(Serialize)]
struct ProfileEnvelope {
    region: &'static str,
    source: &'static str,
    protocol_implementation: &'static str,
    data: Value,
    summary: Value,
}

pub async fn player_profile(
    State(state): State<SharedState>,
    Path((region, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    let client = online(&state, Region::parse(&region)?)?;
    let raw = client
        .query(Operation::Profile {
            profile_id: positive(&id)?,
        })
        .await?;
    let summary = client.profile_summary(&raw).await;
    Ok(Json(ProfileEnvelope {
        region: "jp",
        source: "official_game_service",
        protocol_implementation: "sirius_api_proxy",
        data: raw,
        summary,
    }))
}

pub async fn music_rankings(
    State(state): State<SharedState>,
    Path((region, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    online(&state, Region::parse(&region)?)?
        .query(Operation::MusicRanking {
            music_id: positive(&id)?,
        })
        .await
        .map(envelope_json)
}

pub async fn challenge_rankings(
    State(state): State<SharedState>,
    Path((region, id)): Path<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    online(&state, Region::parse(&region)?)?
        .query(Operation::ChallengeRanking {
            challenge_music_id: positive(&id)?,
        })
        .await
        .map(envelope_json)
}

#[derive(Serialize)]
struct Authenticated {
    authenticated: bool,
}

pub async fn account(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    private_online(&state, Region::parse(&region)?)?
        .account_data_shared()
        .await?;
    Ok(envelope_json(Authenticated {
        authenticated: true,
    }))
}

pub async fn user_data(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    private_online(&state, Region::parse(&region)?)?
        .account_data_shared()
        .await
        .map(SharedValue)
        .map(envelope_json)
}

pub async fn user_export(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let data = private_online(&state, Region::parse(&region)?)?
        .account_data_shared()
        .await?;
    let snapshot = crate::account_export::snapshot(
        &data,
        &chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )?;
    Ok((
        [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
        Json(snapshot),
    ))
}

pub const USER_RESOURCES: &[(&str, &str)] = &[
    ("profile", "myProfile"),
    ("decks", "decks"),
    ("cards", "memberCards"),
    ("support-cards", "supportCards"),
    ("items", "items"),
    ("stamps", "stamps"),
    ("characters", "characterRank"),
    ("character-costumes", "characterCurrentCostumes"),
    ("unlocked-costumes", "characterUnlockedCostumes"),
    ("music-scores", "liveScore"),
    ("music", "liveMusic"),
    ("missions", "playerMissionData"),
    ("login-bonuses", "loginBonusUpdate"),
    ("gacha", "gachaCount"),
    ("events", "events"),
    ("tutorial", "tutorialProgress"),
];

pub async fn user_resource(
    state: SharedState,
    region: String,
    field: &'static str,
) -> Result<impl IntoResponse, AppError> {
    let data = private_online(&state, Region::parse(&region)?)?
        .account_data_shared()
        .await?;
    Ok(envelope_json(UserResource { data, field }))
}

pub async fn master_schema_list(
    State(config): State<SharedState>,
    Path(region): Path<String>,
) -> Result<Json<Value>, AppError> {
    let region = Region::parse(&region)?;
    if !config.config.region(region).enabled {
        return Err(AppError::RegionDisabled);
    }
    Ok(Json(offline_master::list(region)))
}

pub async fn master_schema(
    State(config): State<SharedState>,
    Path((region, table)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let region = Region::parse(&region)?;
    if !config.config.region(region).enabled {
        return Err(AppError::RegionDisabled);
    }
    offline_master::get(region, &table).map(Json)
}

pub async fn master_records(
    State(config): State<SharedState>,
    Path((region, table)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let region = Region::parse(&region)?;
    let settings = config.config.region(region);
    if !settings.enabled {
        return Err(AppError::RegionDisabled);
    }
    if region == Region::Jp {
        if let Some(client) = config
            .sirius
            .as_ref()
            .filter(|client| client.master_configured())
        {
            return client.master_records(&table).await.map(Json);
        }
    }
    let directory = settings
        .master_dir
        .as_deref()
        .ok_or(AppError::MasterDataUnavailable)?;
    offline_master::records(region, directory, &table)
        .await
        .map(Json)
}

pub async fn jp_catalog_list(
    state: SharedState,
    region: String,
    resource: &'static str,
) -> Result<Json<Value>, AppError> {
    let region = Region::parse(&region)?;
    match jp_master_backend(&state, region)? {
        JpMasterBackend::Online(client) => client.catalog(resource).await.map(Json),
        JpMasterBackend::Offline(directory) => offline_master::jp_catalog(directory, resource)
            .await
            .map(Json),
    }
}

pub async fn jp_catalog_entry(
    state: SharedState,
    region: String,
    resource: &'static str,
    id: String,
) -> Result<Json<Value>, AppError> {
    let region = Region::parse(&region)?;
    match jp_master_backend(&state, region)? {
        JpMasterBackend::Online(client) => client.catalog_entry(resource, &id).await.map(Json),
        JpMasterBackend::Offline(directory) => {
            offline_master::jp_catalog_entry(directory, resource, &id)
                .await
                .map(Json)
        }
    }
}

#[derive(Serialize)]
struct MasterDataResponse {
    region: &'static str,
    source: &'static str,
    manifest: PublishedManifest,
}

pub async fn master_data(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let manifest = online(&state, Region::parse(&region)?)?
        .master_manifest()
        .await?;
    Ok(Json(MasterDataResponse {
        region: "jp",
        source: "master_snapshot",
        manifest,
    }))
}

/// Read-only status of the configured Master updater/synchronizer.
pub async fn master_updater(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let client = online(&state, Region::parse(&region)?)?;
    Ok(envelope_json(client.core.master_update_status().await))
}
