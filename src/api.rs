use crate::agent::AgentState;
use crate::homelab::{InvalidSeasonSelection, MissingTvdbId};
use crate::models::{
    ActingCredit, DeletePayload, DeleteResult, HomelabStatus, MediaCreditsAndKeywords, MediaType,
    RequestPayload, RequestResult, RequestSeason, SyncStatus, WatchlistEntry,
};
use crate::ui::INDEX_HTML;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

pub fn build_router(state: AgentState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/health", get(health_handler))
        .route("/status", get(health_handler))
        .route("/api/status", get(sync_status_handler))
        .route("/api/items", get(list_items_handler))
        .route("/api/watchlist", get(watchlist_handler))
        .route(
            "/api/watchlist/{media_type}/{id}",
            axum::routing::put(save_title_handler).delete(unsave_title_handler),
        )
        .route(
            "/api/watchlist/{media_type}/{id}/read",
            post(mark_watchlist_alert_read_handler),
        )
        .route("/api/details/{media_type}/{id}", get(item_details_handler))
        .route("/api/people/{id}/credits", get(person_credits_handler))
        .route("/api/series/{id}/seasons", get(request_seasons_handler))
        .route("/api/request", post(request_item_handler))
        .route(
            "/api/delete",
            post(delete_item_handler).delete(delete_item_handler),
        )
        .route("/api/sync", post(trigger_sync_handler))
        .layer(CompressionLayer::new())
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn health_handler(State(state): State<AgentState>) -> impl IntoResponse {
    match state.sync_status() {
        Ok(st) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "service": "bollyseerr",
                "movies": st.total_movies,
                "series": st.total_series,
                "is_syncing": st.is_syncing,
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": e.to_string()
            })),
        ),
    }
}

async fn sync_status_handler(
    State(state): State<AgentState>,
) -> Result<Json<SyncStatus>, (StatusCode, String)> {
    state
        .sync_status()
        .map(Json)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn list_items_handler(
    State(state): State<AgentState>,
) -> Result<Response, (StatusCode, String)> {
    let payload = state
        .db
        .get_all_items_json()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        payload.to_string(),
    )
        .into_response())
}

async fn watchlist_handler(
    State(state): State<AgentState>,
) -> Result<Json<Vec<WatchlistEntry>>, StatusCode> {
    state
        .db
        .get_watchlist()
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn save_title_handler(
    State(state): State<AgentState>,
    Path((media_type, id)): Path<(MediaType, i64)>,
) -> Result<StatusCode, StatusCode> {
    match state.db.save_title(id, media_type) {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn unsave_title_handler(
    State(state): State<AgentState>,
    Path((media_type, id)): Path<(MediaType, i64)>,
) -> Result<StatusCode, StatusCode> {
    state
        .db
        .unsave_title(id, media_type)
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn mark_watchlist_alert_read_handler(
    State(state): State<AgentState>,
    Path((media_type, id)): Path<(MediaType, i64)>,
) -> Result<StatusCode, StatusCode> {
    state
        .db
        .mark_watchlist_alert_read(id, media_type)
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn request_seasons_handler(
    State(state): State<AgentState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<RequestSeason>>, (StatusCode, String)> {
    let item = state.db.get_item(id, MediaType::Tv).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read the catalog".to_string(),
        )
    })?;
    if item.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            "Series not found in the catalog".to_string(),
        ));
    }
    state
        .homelab
        .request_seasons(id)
        .await
        .map(Json)
        .map_err(|error| (StatusCode::BAD_GATEWAY, error.to_string()))
}

async fn request_item_handler(
    State(state): State<AgentState>,
    Json(payload): Json<RequestPayload>,
) -> impl IntoResponse {
    match state
        .homelab
        .request_media(
            &state.db,
            payload.tmdb_id,
            payload.media_type,
            payload.seasons,
        )
        .await
    {
        Ok(res) => {
            // Spawn immediate background status sync to reconcile Radarr/Sonarr/Seerr state
            let bg_state = state.clone();
            tokio::spawn(async move {
                let _ = bg_state.run_status_sync().await;
            });
            (StatusCode::OK, Json(res))
        }
        Err(e) => (
            if e.is::<MissingTvdbId>() || e.is::<InvalidSeasonSelection>() {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::BAD_GATEWAY
            },
            Json(RequestResult {
                success: false,
                status: HomelabStatus::Unrequested,
                message: format!("{e:#}"),
                via: "none".to_string(),
            }),
        ),
    }
}

async fn delete_item_handler(
    State(state): State<AgentState>,
    Json(payload): Json<DeletePayload>,
) -> impl IntoResponse {
    match state
        .homelab
        .delete_media(&state.db, payload.tmdb_id, payload.media_type)
        .await
    {
        Ok(res) => {
            let bg_state = state.clone();
            tokio::spawn(async move {
                let _ = bg_state.run_status_sync().await;
            });
            (StatusCode::OK, Json(res))
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(DeleteResult {
                success: false,
                message: format!("{e:#}"),
                radarr_deleted: false,
                sonarr_deleted: false,
                seerr_deleted: false,
                jellyfin_refreshed: false,
            }),
        ),
    }
}

async fn trigger_sync_handler(State(state): State<AgentState>) -> impl IntoResponse {
    let bg_state = state.clone();
    tokio::spawn(async move {
        let _ = bg_state.run_discovery_and_prune().await;
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "triggered": true,
            "message": "Background TMDB discovery & homelab status sync started"
        })),
    )
}

async fn item_details_handler(
    State(state): State<AgentState>,
    Path((media_type, id)): Path<(String, i64)>,
) -> Result<Json<MediaCreditsAndKeywords>, (StatusCode, String)> {
    let key = (media_type.clone(), id);
    {
        let cache = state.details_cache.read().await;
        if let Some(details) = cache.get(&key) {
            return Ok(Json(details.clone()));
        }
    }

    let stored = state.db.get_media_details(&media_type, id).ok().flatten();
    if let Some(details) = stored.as_ref()
        && details.cast.iter().all(|member| member.person_id.is_some())
    {
        let mut cache = state.details_cache.write().await;
        cache.insert(key, details.clone());
        return Ok(Json(details.clone()));
    }

    match state.tmdb.get_credits_and_keywords(&media_type, id).await {
        Ok(details) => {
            let _ = state.db.save_media_details(&media_type, id, &details);
            let mut cache = state.details_cache.write().await;
            cache.insert(key, details.clone());
            Ok(Json(details))
        }
        Err(_) => stored.map(Json).ok_or((
            StatusCode::BAD_GATEWAY,
            "Could not load title details from TMDB".to_string(),
        )),
    }
}

async fn person_credits_handler(
    State(state): State<AgentState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<ActingCredit>>, (StatusCode, &'static str)> {
    if id <= 0 {
        return Err((StatusCode::BAD_REQUEST, "Invalid TMDB person ID"));
    }
    state
        .tmdb
        .get_acting_credits(id)
        .await
        .map(Json)
        .map_err(|_| {
            (
                StatusCode::BAD_GATEWAY,
                "Could not load acting credits from TMDB",
            )
        })
}
