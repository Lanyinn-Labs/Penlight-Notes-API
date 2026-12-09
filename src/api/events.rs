//! Activity routes, verified Master capabilities and cached cutoff responses.
use super::{
    handlers::{envelope_json, jp_master_table, online, positive},
    SharedState,
};
use crate::{error::AppError, ranking::RankingRequest, region::Region};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::{header::CACHE_CONTROL, HeaderValue},
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sirius_api_proxy::peer::Operation;

pub async fn event_rankings(
    State(state): State<SharedState>,
    Path((region, event)): Path<(String, String)>,
    query: Result<Query<CutoffQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let Query(query) = query.map_err(|_| AppError::InvalidRankingQuery)?;
    let request = RankingRequest::parse(
        &event,
        query
            .ranks
            .as_deref()
            .ok_or(AppError::InvalidRankingQuery)?,
    )?;
    let region = Region::parse(&region)?;
    let client = online(&state, region)?;
    ensure_event_ranking(&state, region, request.event_id).await?;
    client
        .query(Operation::EventRanking {
            event_id: request.event_id,
            ranks: request.ranks,
        })
        .await
        .map(envelope_json)
}

pub async fn event_deck(
    State(state): State<SharedState>,
    Path((region, event, player)): Path<(String, String, String)>,
) -> Result<impl IntoResponse, AppError> {
    online(&state, Region::parse(&region)?)?
        .query(Operation::EventDeck {
            event_id: positive(&event)?,
            player_id: player,
        })
        .await
        .map(envelope_json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CutoffQuery {
    #[serde(default)]
    pub(crate) ranks: Option<String>,
}

fn parse_cutoff_ranks(state: &SharedState, ranks: Option<&str>) -> Result<Vec<i32>, AppError> {
    match ranks {
        Some(ranks) => RankingRequest::parse_ranks(ranks),
        None => Ok(state.config.ranking_default_ranks.clone()),
    }
}

async fn ensure_event_ranking(
    state: &SharedState,
    region: Region,
    event_id: i64,
) -> Result<(), AppError> {
    // Explicit-ID queries remain usable without a Master store. When configured,
    // verified Master capabilities prevent querying a disabled or unknown event.
    let configured = state
        .sirius
        .as_ref()
        .is_some_and(|client| client.master_configured())
        || state.config.region(region).master_dir.is_some();
    if region != Region::Jp || !configured {
        return Ok(());
    }
    let document = jp_master_table(state, region, "MasterEvent").await?;
    let entries = document["entries"]
        .as_array()
        .ok_or(AppError::MasterDataUnavailable)?;
    let event = entries
        .iter()
        .find(|entry| entry["_id"].as_i64() == Some(event_id))
        .ok_or(AppError::NotFound)?;
    match event["_isRankingDisabled"].as_bool() {
        Some(false) => Ok(()),
        Some(true) => Err(AppError::EventRankingDisabled),
        None => Err(AppError::MasterDataUnavailable),
    }
}

async fn active_event(
    state: &SharedState,
    region: Region,
) -> Result<(crate::events::Event, Value), AppError> {
    let document = jp_master_table(state, region, "MasterEvent").await?;
    let entries = document["entries"]
        .as_array()
        .ok_or(AppError::MasterDataUnavailable)?;
    Ok((
        crate::events::current(entries, chrono::Utc::now())?,
        document,
    ))
}

#[derive(Serialize)]
struct CurrentEventResponse {
    region: &'static str,
    source: Value,
    master_version: Value,
    snapshot: Value,
    event: crate::events::Event,
}

pub async fn current_event(
    State(state): State<SharedState>,
    Path(region): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let (event, mut document) = active_event(&state, Region::parse(&region)?).await?;
    Ok(Json(CurrentEventResponse {
        region: "jp",
        source: document["source"].take(),
        master_version: document["master_version"].take(),
        snapshot: document["snapshot"].take(),
        event,
    }))
}

pub async fn current_event_cutoffs(
    State(state): State<SharedState>,
    Path(region): Path<String>,
    query: Result<Query<CutoffQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let region = Region::parse(&region)?;
    let Query(query) = query.map_err(|_| AppError::InvalidRankingQuery)?;
    // Validate ranks before reading Master data or contacting the game.
    let ranks = parse_cutoff_ranks(&state, query.ranks.as_deref())?;
    let (event, _) = active_event(&state, region).await?;
    if !event.ranking_enabled {
        return Err(AppError::EventRankingDisabled);
    }
    cutoff_response(
        &state,
        region,
        RankingRequest {
            event_id: event.id,
            ranks,
        },
    )
    .await
}

async fn cutoff_response(
    state: &SharedState,
    region: Region,
    request: RankingRequest,
) -> Result<impl IntoResponse, AppError> {
    let response = state.rankings.get(region, request).await?;
    Ok((
        [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
        Json(response),
    ))
}

pub async fn event_cutoffs(
    State(state): State<SharedState>,
    Path((region, event_id)): Path<(String, String)>,
    query: Result<Query<CutoffQuery>, QueryRejection>,
) -> Result<impl IntoResponse, AppError> {
    let region = Region::parse(&region)?;
    if !state.config.region(region).enabled {
        return Err(AppError::RegionDisabled);
    }
    let Query(query) = query.map_err(|_| AppError::InvalidRankingQuery)?;
    let request = RankingRequest {
        event_id: RankingRequest::parse_event_id(&event_id)?,
        ranks: parse_cutoff_ranks(&state, query.ranks.as_deref())?,
    };
    ensure_event_ranking(&state, region, request.event_id).await?;
    cutoff_response(&state, region, request).await
}
