//! GET /incidents?limit=N — sirve desde el ring buffer en memoria de
//! `AppState` (ver notas ahi sobre por que no hay persistencia real todavia).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Query, State};
use serde_json::{Value, json};

use crate::state::AppState;

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = crate::state::INCIDENTS_MAX;

pub async fn get_incidents(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);

    Json(json!({ "incidents": state.recent_incidents(limit) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_state() -> AppState {
        AppState::new(
            PathBuf::from("/tmp/pulse_incidents_test_zones.toml"),
            PathBuf::from("/tmp/pulse_incidents_test_rules.toml"),
            std::path::PathBuf::from("config/cameras.toml"),
            vec![(
                "cam_industrial_01".to_string(),
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido")
    }

    #[tokio::test]
    async fn respects_limit_query_param() {
        let state = test_state();
        for i in 0..10 {
            state.push_incident(json!({"track_id": i}));
        }

        let mut params = HashMap::new();
        params.insert("limit".to_string(), "3".to_string());

        let Json(body) = get_incidents(State(state), Query(params)).await;

        assert_eq!(body["incidents"].as_array().expect("array").len(), 3);
    }

    #[tokio::test]
    async fn most_recent_incident_comes_first() {
        let state = test_state();
        state.push_incident(json!({"track_id": 1}));
        state.push_incident(json!({"track_id": 2}));

        let Json(body) = get_incidents(State(state), Query(HashMap::new())).await;

        assert_eq!(body["incidents"][0]["track_id"], 2);
    }
}
