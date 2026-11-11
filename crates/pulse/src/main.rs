use std::path::{Path, PathBuf};

use pulse::cameras::load_homography;
use pulse::personnel::{self, DEFAULT_PERSONNEL_PATH, PERSONNEL_FILE_ENV};
use pulse::state::AppState;
use pulse::zmq_receiver;

/// Direccion HTTP donde PULSE expone su API REST + WebSocket.
const HTTP_ADDR: &str = "0.0.0.0:8080";

/// Debe coincidir con `camera_id` en `config/cameras.toml`.
const CAMERA_ID: &str = "cam_industrial_01";

/// Direccion del servidor de control HTTP de `tools/vision-mock`.
const MOCK_BASE_URL: &str = "http://localhost:3001";

/// Origenes permitidos para CORS: lista separada por comas en
/// `PULSE_ALLOWED_ORIGINS`, o `pulse::DEFAULT_ALLOWED_ORIGIN` si no esta
/// configurada. Restringe el origen (no es autenticacion real, ver
/// `lib.rs::build_cors_layer`) para que PUT /rules y DELETE /zones no
/// queden abiertos a cualquier maquina de la LAN.
fn allowed_origins_from_env() -> Vec<String> {
    match std::env::var("PULSE_ALLOWED_ORIGINS") {
        Ok(valor) => valor
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => vec![pulse::DEFAULT_ALLOWED_ORIGIN.to_string()],
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let config_dir = Path::new("config");
    let zones_path = config_dir.join("zones.toml");
    let rules_path = config_dir.join("rules.toml");
    let cameras_path = config_dir.join("cameras.toml");

    let homography = match load_homography(&cameras_path, CAMERA_ID) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(error = %err, "no se pudo cargar la homografia de camaras.toml");
            std::process::exit(1);
        }
    };

    // Padron de personal y de operadores. Sin padron, PULSE arranca igual:
    // /operators y /people responden 503 hasta que el archivo exista.
    let personnel_path = std::env::var_os(PERSONNEL_FILE_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_PERSONNEL_PATH), PathBuf::from);
    match personnel::load_roster(&personnel_path) {
        Ok(roster) if roster.operators.is_empty() || roster.people.is_empty() => {
            for (list, resource, count) in [
                ("operators", "/operators", roster.operators.len()),
                ("people", "/people", roster.people.len()),
            ] {
                if count == 0 {
                    tracing::warn!(
                        padron = %personnel_path.display(),
                        "el padron no tiene [[{list}]], o la tiene vacia: {resource} \
                         responde 503 hasta que se complete"
                    );
                }
            }
        }
        Ok(roster) => tracing::info!(
            padron = %personnel_path.display(),
            operadores = roster.operators.len(),
            personas = roster.people.len(),
            "padron cargado"
        ),
        Err(err) => tracing::warn!(
            error = %err,
            "padron no disponible: /operators y /people responden 503 hasta que se arregle"
        ),
    }

    let state = match AppState::new(
        zones_path.clone(),
        rules_path,
        cameras_path.clone(),
        homography,
        MOCK_BASE_URL.to_string(),
    ) {
        Ok(state) => state.with_personnel_path(personnel_path),
        Err(err) => {
            tracing::error!(error = %err, "no se pudo inicializar el estado de PULSE");
            std::process::exit(1);
        }
    };

    zmq_receiver::spawn(
        zmq_receiver::VORTEX_EVENTS_BIND_ADDR.to_string(),
        zones_path,
        state.ws_tx.clone(),
        state.clone(),
    );
    zmq_receiver::spawn_telemetry(
        zmq_receiver::VORTEX_TELEMETRY_BIND_ADDR.to_string(),
        state.ws_tx.clone(),
    );

    let allowed_origins = allowed_origins_from_env();
    let app = match pulse::build_router(state, &allowed_origins) {
        Ok(app) => {
            tracing::info!(origenes = ?allowed_origins, "CORS restringido a estos origenes");
            app
        }
        Err(err) => {
            // Falla fuerte en el arranque: un origen mal configurado no
            // debe dejar a PULSE corriendo con CORS silenciosamente vacio
            // (bloqueando al dashboard legitimo sin ningun indicio).
            tracing::error!(error = %err, "configuracion de CORS invalida (revisar PULSE_ALLOWED_ORIGINS)");
            std::process::exit(1);
        }
    };

    let listener = match tokio::net::TcpListener::bind(HTTP_ADDR).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(error = %err, addr = HTTP_ADDR, "no se pudo bindear el servidor HTTP de PULSE");
            std::process::exit(1);
        }
    };

    tracing::info!(addr = HTTP_ADDR, "PULSE iniciado");
    if let Err(err) = axum::serve(listener, app).await {
        tracing::error!(error = %err, "error en el servidor HTTP de PULSE");
    }
}
