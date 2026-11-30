pub mod atomic_fs;
pub mod attention;
pub mod cameras;
pub mod clips;
pub mod incidents;
pub mod mock_proxy;
pub mod personnel;
pub mod rules;
pub mod state;
pub mod toml_util;
pub mod websocket;
pub mod zmq_receiver;
pub mod zones;

use axum::Router;
use axum::http::{HeaderValue, Method};
use axum::routing::{get, post, put};
use tower_http::cors::CorsLayer;

use state::AppState;

/// Origen por defecto si no se configura `PULSE_ALLOWED_ORIGINS`: el puerto
/// convencional de un dev server de React/Vite.
pub const DEFAULT_ALLOWED_ORIGIN: &str = "http://localhost:3000";

/// Construye el layer de CORS a partir de una lista explicita de origenes.
/// `CorsLayer::permissive()` (usado antes) refleja cualquier origen: en una
/// LAN industrial OT/IT convergida, eso deja PUT /rules/:nombre (desactivar
/// reglas de seguridad) y DELETE /zones/:id abiertos a cualquier maquina de
/// la red. Restringir el origen no es autenticacion real (eso queda para
/// una tarea dedicada), pero cierra el vector mas obvio: un script corrido
/// desde cualquier pestaña de un navegador en la LAN ya no puede llamar a
/// estos endpoints sin que el origen este en la lista.
fn build_cors_layer(allowed_origins: &[String]) -> Result<CorsLayer, String> {
    // Sin esto, un origen mal escrito en PULSE_ALLOWED_ORIGINS se descarta
    // en silencio: el log de arranque muestra la lista configurada (no la
    // que realmente quedo activa), PULSE arranca "normal", y el dashboard
    // legitimo se encuentra bloqueado por CORS sin ningun indicio del lado
    // del servidor de que algo esta mal.
    let mut origenes = Vec::with_capacity(allowed_origins.len());
    for origen in allowed_origins {
        let valor = origen
            .parse::<HeaderValue>()
            .map_err(|_| format!("PULSE_ALLOWED_ORIGINS: origen invalido: '{origen}'"))?;
        origenes.push(valor);
    }

    Ok(CorsLayer::new()
        .allow_origin(origenes)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers([axum::http::header::CONTENT_TYPE]))
}

/// Construye el router completo de PULSE. Separado de `main()` para poder
/// testear la API real (incluido el handshake de WebSocket) levantando un
/// servidor de verdad en un puerto efimero, sin duplicar el armado de rutas.
/// Falla explicitamente (en vez de arrancar con un CORS silenciosamente mal
/// configurado) si algun origen de `allowed_origins` no es valido.
pub fn build_router(state: AppState, allowed_origins: &[String]) -> Result<Router, String> {
    let cors = build_cors_layer(allowed_origins)?;

    Ok(Router::new()
        .route("/zones", get(zones::get_zones).post(zones::post_zone))
        .route(
            "/zones/:id",
            put(zones::put_zone).delete(zones::delete_zone),
        )
        .route(
            "/zones/:id/views/:camera_id",
            put(zones::put_view).delete(zones::delete_view),
        )
        .route("/rules", get(rules::get_rules))
        .route("/rules/:name", put(rules::put_rule))
        .route("/incidents", get(incidents::get_incidents))
        .route(
            "/incidents/:incident_id/attention",
            post(attention::post_attention),
        )
        .route("/cameras", get(cameras::get_cameras))
        .route("/clips/:incident_id", get(clips::get_clip))
        .route("/operators", get(personnel::get_operators))
        .route("/people", get(personnel::get_people))
        .route(
            "/people/:id/incidents",
            get(attention::get_person_incidents),
        )
        .route("/stream", get(stream_not_implemented))
        .route(
            "/mock/scenario",
            get(mock_proxy::get_mock_scenario).post(mock_proxy::post_mock_scenario),
        )
        .route("/ws", get(websocket::ws_handler))
        .layer(cors)
        .with_state(state))
}

async fn stream_not_implemented() -> impl axum::response::IntoResponse {
    (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        axum::Json(serde_json::json!({
            "error": "MJPEG stream no implementado todavia: pendiente configurar la URL RTSP \
                      de la camara y el pipeline de transcodificacion de video.",
        })),
    )
}
