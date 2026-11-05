//! Proxy hacia el servidor de control HTTP de `tools/vision-mock`, para
//! que el frontend no necesite conocer esa direccion directamente.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::AppState;

fn bad_gateway(err: impl std::fmt::Display) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({"error": format!("no se pudo contactar vision-mock: {err}")})),
    )
        .into_response()
}

async fn forward(resp: reqwest::Response) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    match resp.json::<Value>().await {
        Ok(body) => (status, Json(body)).into_response(),
        Err(err) => bad_gateway(err),
    }
}

pub async fn get_mock_scenario(State(state): State<AppState>) -> Response {
    let url = format!("{}/scenario", state.mock_base_url);
    match state.http_client.get(&url).send().await {
        Ok(resp) => forward(resp).await,
        Err(err) => bad_gateway(err),
    }
}

pub async fn post_mock_scenario(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let url = format!("{}/scenario", state.mock_base_url);
    match state.http_client.post(&url).json(&body).send().await {
        Ok(resp) => forward(resp).await,
        Err(err) => bad_gateway(err),
    }
}
