//! Gekisou Arena routes: current season, leagues overview, and ranking rewards.
use super::{
    events::CutoffQuery,
    handlers::{
        envelope_json, jp_master_backend, jp_master_table, online, positive, JpMasterBackend,
    },
    SharedState,
};
use crate::{
    arena::{self, ArenaLeague, ArenaRankingReward, ArenaSeason},
    error::AppError,
    offline_master,
    ranking::RankingRequest,
    region::Region,
};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sirius_api_proxy::peer::Operation;

#[derive(Serialize)]
struct CurrentArenaResponse {
    region: &'static str,
    source: Value,
    master_version: Value,
    snapshot: Value,
    season: ArenaSeason,
    leagues: Vec<ArenaLeague>,
}

fn parse_current_season(
    season_doc: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<ArenaSeason, AppError> {
    let season_entries = season_doc["entries"]
        .as_array()
        .ok_or(AppError::MasterDataUnavailable)?;
    arena::current_season(season_entries, now)
}

pub async fn current_arena(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let region = Region::parse(&region)?;
    let now = chrono::Utc::now();
    let (mut season_doc, season, league_doc) = match jp_master_backend(&state, region)? {
        JpMasterBackend::Online(client) => {
            let manifest = client.master_manifest().await?;
            let season_doc = client
                .master_records_at(&manifest, "MasterArenaSeason")
                .await?;
            let season = parse_current_season(&season_doc, now)?;
            let league_doc = client
                .master_records_at(&manifest, "MasterArenaLeague")
                .await?;
            (season_doc, season, league_doc)
        }
        JpMasterBackend::Offline(directory) => {
            let season_doc =
                offline_master::records(region, directory, "MasterArenaSeason").await?;
            let season = parse_current_season(&season_doc, now)?;
            let league_doc =
                offline_master::records(region, directory, "MasterArenaLeague").await?;
            (season_doc, season, league_doc)
        }
    };
    let league_entries = league_doc["entries"]
        .as_array()
        .ok_or(AppError::MasterDataUnavailable)?;
    let leagues = league_entries
        .iter()
        .map(ArenaLeague::from_master)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(CurrentArenaResponse {
        region: "jp",
        source: season_doc["source"].take(),
        master_version: season_doc["master_version"].take(),
        snapshot: season_doc["snapshot"].take(),
        season,
        leagues,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingRewardsQuery {
    #[serde(default)]
    league_id: Option<i64>,
}

#[derive(Serialize)]
struct RankingRewardsResponse {
    region: &'static str,
    source: Value,
    master_version: Value,
    snapshot: Value,
    rewards: Vec<ArenaRankingReward>,
}

pub async fn ranking_rewards(
    State(state): State<SharedState>,
    Path(region): Path<String>,
    query: Result<Query<RankingRewardsQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let region = Region::parse(&region)?;
    let Query(query) = query.map_err(|_| AppError::InvalidQuery)?;
    let _ = jp_master_backend(&state, region)?;
    if query.league_id.is_some_and(|id| id <= 0) {
        return Err(AppError::InvalidQuery);
    }
    let mut reward_doc = jp_master_table(&state, region, "MasterArenaRankingReward").await?;
    let reward_entries = reward_doc["entries"]
        .as_array()
        .ok_or(AppError::MasterDataUnavailable)?;
    let mut rewards = reward_entries
        .iter()
        .map(ArenaRankingReward::from_master)
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(target_league) = query.league_id {
        rewards.retain(|r| r.league_id == target_league || r.league_id == 0);
    }
    Ok(Json(RankingRewardsResponse {
        region: "jp",
        source: reward_doc["source"].take(),
        master_version: reward_doc["master_version"].take(),
        snapshot: reward_doc["snapshot"].take(),
        rewards,
    }))
}

pub async fn arena_rankings(
    State(state): State<SharedState>,
    Path((region, season_id, league_id)): Path<(String, String, String)>,
    query: Result<Query<CutoffQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let Query(query) = query.map_err(|_| AppError::InvalidRankingQuery)?;
    let region = Region::parse(&region)?;
    let client = online(&state, region)?;
    let season_id = positive(&season_id)?;
    let league_id = positive(&league_id)?;
    let ranks = RankingRequest::parse_ranks(
        query
            .ranks
            .as_deref()
            .ok_or(AppError::InvalidRankingQuery)?,
    )?;
    client
        .query(Operation::ArenaRanking {
            season_id,
            league_id,
            ranks,
        })
        .await
        .map(envelope_json)
}
