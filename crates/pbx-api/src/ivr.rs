use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use pbx_sip::ivr::{IvrError, IvrMenu, IvrStore};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Claims;
use crate::ws::WsState;

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route("/api/v1/ivr", get(status).put(publish))
        .route("/api/v1/ivr/simulate", post(simulate))
        .route("/api/v1/ivr/rollback", post(rollback))
        .layer(DefaultBodyLimit::max(16 * 1024))
}

pub(crate) fn permission(write: bool, path: &str) -> Option<&'static str> {
    match path {
        "/api/v1/ivr/simulate" => Some("config:read"),
        "/api/v1/ivr" | "/api/v1/ivr/rollback" => {
            Some(if write { "config:write" } else { "config:read" })
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    base_version: Option<u64>,
    menu: IvrMenu,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Simulate {
    menu: IvrMenu,
    digit: Option<char>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    base_version: Option<u64>,
    version: u64,
}

async fn status(State(state): State<WsState>) -> Response {
    run(state, |store| store.snapshot()).await
}

async fn simulate(State(state): State<WsState>, Json(input): Json<Simulate>) -> Response {
    run(state, move |store| store.simulate(&input.menu, input.digit)).await
}

async fn publish(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Json(input): Json<Publish>,
) -> Response {
    run(state, move |store| {
        store.publish(input.base_version, input.menu, claims.sub)
    })
    .await
}

async fn rollback(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Json(input): Json<Rollback>,
) -> Response {
    run(state, move |store| {
        store.rollback(input.base_version, input.version, claims.sub)
    })
    .await
}

async fn run<T: Serialize + Send + 'static>(
    state: WsState,
    action: impl FnOnce(Arc<IvrStore>) -> Result<T, IvrError> + Send + 'static,
) -> Response {
    let Some(store) = state.ivr else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Set dialplan.ivr_state_path and dialplan.sound_dir to enable the IVR editor.",
        );
    };
    match tokio::task::spawn_blocking(move || action(store)).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(err @ IvrError::Conflict)) => error(StatusCode::CONFLICT, &err.to_string()),
        Ok(Err(err @ IvrError::MissingVersion)) => error(StatusCode::NOT_FOUND, &err.to_string()),
        Ok(Err(err @ IvrError::Invalid(_))) => {
            error(StatusCode::UNPROCESSABLE_ENTITY, &err.to_string())
        }
        failure => {
            match failure {
                Ok(Err(error)) => tracing::warn!(?error, "IVR operation failed"),
                Err(error) => tracing::warn!(%error, "IVR worker failed"),
                Ok(Ok(_)) => unreachable!(),
            }
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The IVR menu could not be read or saved.",
            )
        }
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
