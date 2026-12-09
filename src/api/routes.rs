use axum::{
    extract::{Path, Request, State},
    middleware::{self, Next},
    response::Response,
    routing::get,
    Router,
};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tower_http::trace::TraceLayer;

use super::{arena, events, handlers, ApiState, SharedState};
use crate::{
    client::sirius::{SiriusClient, SiriusRankingSource},
    config::Config,
    error::AppError,
    offline_master,
    ranking::{RankingService, RankingSource},
};

pub fn build(config: Arc<Config>) -> Router {
    let client = load_client(&config).expect("protocol client initialization failed");
    build_with_client(config, client)
}

pub fn load_client(config: &Config) -> Result<Option<Arc<SiriusClient>>, String> {
    let region = config.region(crate::region::Region::Jp);
    if !region.enabled {
        return Ok(None);
    }
    region
        .sirius
        .clone()
        .map(SiriusClient::new)
        .transpose()
        .map(|client| client.map(Arc::new))
}

pub fn build_with_client(config: Arc<Config>, client: Option<Arc<SiriusClient>>) -> Router {
    assemble(
        config,
        Arc::new(SiriusRankingSource(client.clone())),
        client,
    )
}

pub fn build_with_ranking_source(config: Arc<Config>, source: Arc<dyn RankingSource>) -> Router {
    let client = load_client(&config).expect("protocol client initialization failed");
    assemble(config, source, client)
}

fn assemble(
    config: Arc<Config>,
    source: Arc<dyn RankingSource>,
    client: Option<Arc<SiriusClient>>,
) -> Router {
    let state = Arc::new(ApiState {
        gate: super::limits::RequestGate::new(config.request_limits),
        rankings: RankingService::new(source, config.ranking_cache),
        sirius: client,
        config,
    });
    let mut api = Router::new()
        .route("/{region}/application", get(handlers::application))
        .route("/{region}/arena/current", get(arena::current_arena))
        .route(
            "/{region}/arena/seasons/{season_id}/leagues/{league_id}/rankings",
            get(arena::arena_rankings),
        )
        .route(
            "/{region}/arena/ranking-rewards",
            get(arena::ranking_rewards),
        )
        .route("/{region}/events/current", get(events::current_event))
        .route(
            "/{region}/events/current/cutoffs",
            get(events::current_event_cutoffs),
        )
        .route("/{region}/announcements", get(handlers::announcements))
        .route("/{region}/announcements/{id}", get(handlers::announcement))
        .route(
            "/{region}/players/by-profile-id/{id}",
            get(handlers::player_profile),
        )
        .route(
            "/{region}/events/{event_id}/rankings",
            get(events::event_rankings),
        )
        .route(
            "/{region}/events/{event_id}/players/{player_id}/deck",
            get(events::event_deck),
        )
        .route(
            "/{region}/music/{id}/rankings",
            get(handlers::music_rankings),
        )
        .route(
            "/{region}/challenge-music/{id}/rankings",
            get(handlers::challenge_rankings),
        )
        .route("/{region}/user/account", get(handlers::account))
        .route("/{region}/user/data", get(handlers::user_data))
        .route("/{region}/user/export", get(handlers::user_export))
        .route(
            "/{region}/events/{event_id}/cutoffs",
            get(events::event_cutoffs),
        )
        .route("/{region}/master-schema", get(handlers::master_schema_list))
        .route("/{region}/master-data", get(handlers::master_data))
        .route("/{region}/master-updater", get(handlers::master_updater))
        .route("/{region}/master/{table}", get(handlers::master_records))
        .route(
            "/{region}/master-schema/{table}",
            get(handlers::master_schema),
        );
    for &(resource, field) in handlers::USER_RESOURCES {
        api = api.route(
            &format!("/{{region}}/user/{resource}"),
            get(
                move |State(state): State<SharedState>, Path(region): Path<String>| async move {
                    handlers::user_resource(state, region, field).await
                },
            ),
        );
    }
    for &(path_segment, resource) in &[
        ("arena/seasons", "arena-seasons"),
        ("arena/leagues", "arena-leagues"),
        ("arena/ranks", "arena-ranks"),
    ] {
        api = register_jp_catalog_routes(api, path_segment, resource);
    }
    for &resource in offline_master::JP_RESOURCES {
        api = register_jp_catalog_routes(api, resource, resource);
    }
    let api = api
        .fallback(|| async { AppError::NotFound })
        .layer(middleware::from_fn_with_state(state.clone(), authorize));
    let internal = Router::new()
        .route(
            "/{region}/resources/snapshot",
            get(handlers::resource_snapshot),
        )
        .fallback(|| async { AppError::NotFound })
        .layer(middleware::from_fn_with_state(state.clone(), authorize));

    Router::new()
        .route("/health", get(handlers::health))
        .route("/version", get(handlers::version))
        .route("/servers", get(handlers::servers))
        .nest("/api", api)
        .nest("/internal/v1", internal)
        .fallback(|| async { AppError::NotFound })
        .method_not_allowed_fallback(|| async { AppError::MethodNotAllowed })
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn register_jp_catalog_routes(
    api: Router<SharedState>,
    path_segment: &str,
    resource: &'static str,
) -> Router<SharedState> {
    api.route(
        &format!("/{{region}}/{path_segment}"),
        get(
            move |State(state): State<SharedState>, Path(region): Path<String>| async move {
                handlers::jp_catalog_list(state, region, resource).await
            },
        ),
    )
    .route(
        &format!("/{{region}}/{path_segment}/{{id}}"),
        get(
            move |State(state): State<SharedState>, Path((region, id)): Path<(String, String)>| async move {
                handlers::jp_catalog_entry(state, region, resource, id).await
            },
        ),
    )
}

async fn authorize(
    State(config): State<SharedState>,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    if let Some(expected) = &config.config.api_key {
        let authorized = request
            .headers()
            .get("x-api-key")
            .is_some_and(|h| api_key_matches(expected, h.as_bytes()))
            || request
                .headers()
                .get("authorization")
                .and_then(|h| h.as_bytes().strip_prefix(b"Bearer "))
                .is_some_and(|candidate| api_key_matches(expected, candidate));
        if !authorized {
            return Err(AppError::Unauthorized);
        }
    }
    let _permit = config.gate.enter()?;
    tokio::time::timeout(config.gate.timeout(), next.run(request))
        .await
        .map_err(|_| AppError::ApiTimeout)
}

fn api_key_matches(expected: &str, candidate: &[u8]) -> bool {
    expected.as_bytes().ct_eq(candidate).into()
}
