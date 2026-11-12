//! El clip de cada incidente: `GET /clips/:incident_id`, el `clip_url` de
//! `/incidents` y el aviso `clip_ready` por el WebSocket (VORTEX-32b, ADR-10).
//!
//! BLACKBOX corta el clip y lo deja en `clips/<incident_id>.mp4`. Lo escribe
//! con otro nombre y lo renombra al final, asi que si el archivo existe esta
//! completo. PULSE no se entera por ZeroMQ: mira el directorio.
//!
//! ## Que se sirve
//!
//! Solo `GET` y `HEAD` de `/clips/:incident_id`. El id se valida con
//! `common::clips::is_valid_name` (la misma validacion de BLACKBOX) **antes**
//! de armar ninguna ruta: un `..`, un `/` o un `%` no llegan nunca al disco.
//! No hay listado del directorio ni otra ruta debajo de `/clips`. El archivo
//! lo sirve `tower_http::services::ServeFile`, que sabe de `Range` (206): sin
//! eso el navegador no puede adelantar el video.
//!
//! ## El barrido
//!
//! Una tarea de tokio mira cada `SCAN_INTERVAL` si aparecieron clips de los
//! incidentes recientes y, por cada uno, le agrega `clip_url` en el buffer y
//! manda `clip_ready` al WebSocket. El lock del buffer se toma en dos
//! momentos cortos (juntar candidatos, marcar los que aparecieron) y **nunca**
//! esta tomado mientras se mira el disco o se publica.
//!
//! Solo se miran las aperturas de los ultimos `SCAN_WINDOW_MS`: cubre el peor
//! caso de BLACKBOX (2 minutos de ventana mas hasta 5 de recuperacion al
//! reiniciar). Un clip que aparece despues no se avisa, pero `GET` lo sirve
//! igual.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tower_http::services::ServeFile;

use common::clips::{clip_path, is_valid_name};

use crate::state::AppState;

/// Cada cuanto se mira el directorio de clips.
pub const SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Cuanto tiempo despues de su apertura se sigue esperando el clip de un
/// incidente: 10 minutos. Una apertura de hace exactamente esto todavia se
/// mira; una de un milisegundo mas, no.
pub const SCAN_WINDOW_MS: u64 = 10 * 60 * 1_000;

/// La URL del clip, relativa a la API: sin host ni puerto, porque el front la
/// usa a traves de su proxy o de `VITE_PULSE_URL`.
pub fn clip_url(incident_id: &str) -> String {
    format!("/clips/{incident_id}")
}

/// La hora del sistema en milisegundos desde 1970 (UTC): el reloj con que
/// VORTEX estampa `timestamp_ms`.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------------
// GET /clips/:incident_id
// ---------------------------------------------------------------------------

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "clip no encontrado" })),
    )
        .into_response()
}

/// Sirve el clip del incidente, con `Range`. Un id invalido y un clip que no
/// esta responden lo mismo (404): quien pregunta no aprende nada de la
/// estructura del disco.
pub async fn get_clip(
    State(state): State<AppState>,
    UrlPath(incident_id): UrlPath<String>,
    request: Request,
) -> Response {
    // Antes de armar la ruta. Un id que no pasa no toca el disco.
    if !is_valid_name(&incident_id) {
        return not_found();
    }
    let path = clip_path(&state.clips_dir, &incident_id);
    if !is_regular_file(&path).await {
        return not_found();
    }
    match ServeFile::new(&path).try_call(request).await {
        // El archivo desaparecio entre la comprobacion y la apertura.
        Ok(response) if response.status() == StatusCode::NOT_FOUND => not_found(),
        Ok(response) => response.map(Body::new),
        Err(err) => {
            tracing::error!(%err, incident_id = %incident_id, "no se pudo servir el clip");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "no se pudo leer el clip" })),
            )
                .into_response()
        }
    }
}

/// `true` si `path` es un archivo regular. Un enlace simbolico no lo es: es el
/// mismo criterio con el que BLACKBOX decide si un clip ya existe.
async fn is_regular_file(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file())
}

// ---------------------------------------------------------------------------
// El barrido
// ---------------------------------------------------------------------------

/// Los `incident_id` de `incidents` cuyo clip hay que buscar a `now_ms`: las
/// aperturas **sin** `clip_url`, con un `incident_id` valido y de los ultimos
/// `SCAN_WINDOW_MS`. Funcion pura: no lee el reloj ni el disco.
///
/// Una apertura con la hora en el futuro (relojes distintos) entra. Un
/// `incident_id` invalido no entra, y por lo tanto nunca se mira el disco por
/// el.
pub fn pending_clip_ids<'a>(
    now_ms: u64,
    incidents: impl IntoIterator<Item = &'a Value>,
) -> Vec<String> {
    incidents
        .into_iter()
        .filter(|incident| incident.get("clip_url").is_none())
        .filter_map(|incident| {
            let id = incident.get("incident_id")?.as_str()?;
            let opened_ms = incident.get("timestamp_ms")?.as_u64()?;
            (is_valid_name(id) && now_ms.saturating_sub(opened_ms) <= SCAN_WINDOW_MS)
                .then(|| id.to_string())
        })
        .collect()
}

/// Un barrido: busca en disco los clips que faltan y avisa de los que
/// aparecieron. Devuelve los incidentes a los que les puso `clip_url`.
pub async fn scan_once(state: &AppState, now_ms: u64) -> Vec<String> {
    // 1. Con el lock, solo juntar ids. Se suelta al volver.
    let candidates = state.clip_candidates(now_ms);

    // 2. Sin el lock, mirar el disco.
    let mut present = Vec::new();
    for incident_id in candidates {
        if is_regular_file(&clip_path(&state.clips_dir, &incident_id)).await {
            present.push(incident_id);
        }
    }
    if present.is_empty() {
        return present;
    }

    // 3. Con el lock otra vez, marcar. Devuelve solo los que no tenian
    // `clip_url` todavia.
    let marked = state.mark_clips_ready(&present);

    // 4. Sin el lock, avisar: uno por incidente, una sola vez.
    for incident_id in &marked {
        let message = json!({
            "type": "clip_ready",
            "incident_id": incident_id,
            "clip_url": clip_url(incident_id),
        });
        // Sin clientes conectados `send` falla y no pasa nada: el clip ya
        // esta en `/incidents` para el que se conecte despues.
        let _ = state.ws_tx.send(message.to_string());
    }
    marked
}

/// Lanza el barrido cada `SCAN_INTERVAL`.
pub fn spawn_scanner(state: AppState) -> JoinHandle<()> {
    spawn_scanner_every(state, SCAN_INTERVAL)
}

/// Como `spawn_scanner`, con otro intervalo (los tests no esperan 2 s).
pub fn spawn_scanner_every(state: AppState, interval: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let marked = scan_once(&state, now_ms()).await;
            if !marked.is_empty() {
                tracing::info!(incidentes = marked.len(), "clips nuevos avisados");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_794_410_859_000;

    fn opening(id: &str, timestamp_ms: u64) -> Value {
        json!({ "type": "alert", "incident_id": id, "timestamp_ms": timestamp_ms })
    }

    fn pick(incidents: &[Value]) -> Vec<String> {
        pending_clip_ids(NOW, incidents)
    }

    #[test]
    fn an_opening_without_a_clip_url_is_picked() {
        assert_eq!(pick(&[opening("inc-1", NOW - 30_000)]), vec!["inc-1"]);
    }

    #[test]
    fn the_edge_of_the_window_is_inclusive_on_the_inside_and_exclusive_past_it() {
        assert_eq!(
            pick(&[opening("dentro", NOW - 600_000)]),
            vec!["dentro"],
            "now - 600 000 entra"
        );
        assert!(
            pick(&[opening("fuera", NOW - 600_001)]).is_empty(),
            "now - 600 001 no entra"
        );
    }

    #[test]
    fn an_opening_that_already_has_a_clip_url_is_not_picked_again() {
        let mut incident = opening("inc-1", NOW - 1_000);
        incident["clip_url"] = json!("/clips/inc-1");
        assert!(pick(&[incident]).is_empty());
    }

    #[test]
    fn an_invalid_incident_id_is_never_picked() {
        let incidents: Vec<Value> = ["../x", "a/b", "..", ".", "", "a%2e", &"a".repeat(65)]
            .iter()
            .map(|id| opening(id, NOW - 1_000))
            .collect();
        assert!(pick(&incidents).is_empty());
    }

    #[test]
    fn entries_without_an_id_or_a_time_are_skipped() {
        let incidents = [
            json!({ "type": "alert", "timestamp_ms": NOW }),
            json!({ "type": "alert", "incident_id": "sin-hora" }),
            json!({ "type": "alert", "incident_id": 7, "timestamp_ms": NOW }),
            json!({ "track_id": 1 }),
        ];
        assert!(pick(&incidents).is_empty());
    }

    #[test]
    fn an_opening_with_a_time_in_the_future_is_picked() {
        assert_eq!(pick(&[opening("futuro", NOW + 5_000)]), vec!["futuro"]);
    }

    #[test]
    fn only_the_eligible_ones_come_out_in_buffer_order() {
        let mut done = opening("listo", NOW - 5_000);
        done["clip_url"] = json!("/clips/listo");
        let incidents = [
            opening("a", NOW - 10_000),
            done,
            opening("viejo", NOW - 700_000),
            opening("b", NOW - 1_000),
        ];
        assert_eq!(pick(&incidents), vec!["a", "b"]);
    }

    #[test]
    fn the_clip_url_is_relative_to_the_api() {
        assert_eq!(clip_url("inc-1"), "/clips/inc-1");
    }
}
