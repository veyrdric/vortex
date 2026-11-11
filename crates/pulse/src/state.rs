use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use common::homography::{self, Matrix3};
use common::messages::{CloseReason, IncidentClosed};

/// Cantidad maxima de incidentes retenidos en memoria. PULSE no tiene un
/// store persistente (eso le corresponderia a BLACKBOX, que todavia no
/// existe como servicio): esto es un ring buffer en RAM, se pierde al
/// reiniciar el proceso.
pub const INCIDENTS_MAX: usize = 500;

/// Estado compartido entre todos los handlers HTTP y el receptor ZeroMQ.
#[derive(Clone)]
pub struct AppState {
    pub zones_path: PathBuf,
    pub rules_path: PathBuf,
    /// `config/cameras.toml`: se relee en cada GET /cameras, igual que zonas
    /// y reglas, para que agregar una camara no obligue a reiniciar PULSE.
    pub cameras_path: PathBuf,

    /// Homografia pixel -> mundo (metros), calibrada en `config/cameras.toml`.
    pub homography: Matrix3,
    /// Inversa precomputada: mundo (metros) -> pixel, para exponerle al
    /// frontend las zonas en las mismas coordenadas que ve la camara.
    pub homography_inv: Matrix3,

    /// Emisor de broadcast: cada evento recibido de VORTEX por ZeroMQ se
    /// publica aca: todo cliente WebSocket conectado a /ws se suscribe y
    /// recibe una copia.
    pub ws_tx: broadcast::Sender<String>,

    /// Ring buffer en memoria de los ultimos incidentes, para GET /incidents.
    pub incidents: Arc<Mutex<VecDeque<Value>>>,

    /// Cliente HTTP para el proxy hacia el servidor de control de vision-mock.
    pub http_client: reqwest::Client,
    pub mock_base_url: String,

    /// Padron de personal y de operadores (ver `personnel.rs`). Se relee en
    /// cada pedido. Por defecto `data/personnel.toml`; se cambia con
    /// `with_personnel_path`.
    pub personnel_path: PathBuf,
}

impl AppState {
    pub fn new(
        zones_path: PathBuf,
        rules_path: PathBuf,
        cameras_path: PathBuf,
        homography: Matrix3,
        mock_base_url: String,
    ) -> Result<Self, String> {
        let homography_inv = homography::invert(&homography).ok_or_else(|| {
            "la homografia calibrada en config/cameras.toml es singular (no invertible)".to_string()
        })?;

        let (ws_tx, _rx) = broadcast::channel(256);

        Ok(Self {
            zones_path,
            rules_path,
            cameras_path,
            homography,
            homography_inv,
            ws_tx,
            incidents: Arc::new(Mutex::new(VecDeque::with_capacity(INCIDENTS_MAX))),
            http_client: reqwest::Client::new(),
            mock_base_url,
            personnel_path: PathBuf::from(crate::personnel::DEFAULT_PERSONNEL_PATH),
        })
    }

    /// Usa el padron de `path` en lugar de `data/personnel.toml`. Es un metodo
    /// aparte, y no un parametro mas de `new`, para no cambiar su firma.
    pub fn with_personnel_path(mut self, path: PathBuf) -> Self {
        self.personnel_path = path;
        self
    }

    /// Registra un incidente en el ring buffer, descartando el mas viejo si
    /// se alcanza `INCIDENTS_MAX`. Si el lock esta envenenado, se ignora el
    /// registro en vez de propagar el panic — nunca debe caerse por esto.
    pub fn push_incident(&self, incidente: Value) {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() >= INCIDENTS_MAX {
            guard.pop_front();
        }
        guard.push_back(incidente);
    }

    /// Marca como cerrada la apertura de `closed.incident_id` que esta en el
    /// buffer: le agrega `closed_timestamp_ms` y `close_reason`. Sin esto, un
    /// dashboard que arma el historial con `/incidents` al recargar veria
    /// todos los incidentes abiertos (VORTEX-55, prerequisito de GV-01).
    ///
    /// Si la apertura no esta, porque `INCIDENTS_MAX` ya la descarto o porque
    /// PULSE arranco despues de que se abrio, no hace nada: el buffer solo
    /// lista aperturas, y un cierre suelto no es un incidente nuevo.
    pub fn close_incident(&self, closed: &IncidentClosed) {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Se busca desde el final: un cierre suele llegar segundos despues de
        // su apertura, asi que casi siempre esta entre las ultimas.
        let opened =
            guard
                .iter_mut()
                .rev()
                .find_map(|incident| match incident.get("incident_id") {
                    Some(id) if id == closed.incident_id.as_str() => incident.as_object_mut(),
                    _ => None,
                });
        if let Some(opened) = opened {
            mark_closed(opened, closed);
        }
    }

    /// Cierra todas las aperturas del buffer que siguen abiertas, con
    /// `timestamp_ms` y `reason`, de la misma forma que `close_incident`.
    /// Devuelve los cierres que aplico, de la apertura mas vieja a la mas
    /// nueva, para mandarlos al WebSocket.
    ///
    /// Es lo que pasa cuando VORTEX anuncia `engine_started`: los incidentes
    /// abiertos son de un VORTEX que se cayo, y sus cierres no van a llegar.
    pub fn close_all_open_incidents(
        &self,
        timestamp_ms: u64,
        reason: CloseReason,
    ) -> Vec<IncidentClosed> {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut closes = Vec::new();
        for incident in guard.iter_mut() {
            let Some(opened) = incident.as_object_mut() else {
                continue;
            };
            if opened.contains_key("closed_timestamp_ms") {
                continue;
            }
            let Some(incident_id) = opened.get("incident_id").and_then(Value::as_str) else {
                continue;
            };
            let closed = IncidentClosed {
                incident_id: incident_id.to_string(),
                timestamp_ms,
                reason,
            };
            mark_closed(opened, &closed);
            closes.push(closed);
        }
        closes
    }

    /// Ultimos `limit` incidentes, mas reciente primero.
    pub fn recent_incidents(&self, limit: usize) -> Vec<Value> {
        let guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.iter().rev().take(limit).cloned().collect()
    }
}

/// Agrega a una apertura del buffer los dos campos de su cierre.
fn mark_closed(opened: &mut Map<String, Value>, closed: &IncidentClosed) {
    opened.insert(
        "closed_timestamp_ms".to_string(),
        json!(closed.timestamp_ms),
    );
    opened.insert("close_reason".to_string(), json!(closed.reason));
}

#[cfg(test)]
mod tests {
    use super::*;

    const INCIDENT_ID: &str = "0192f0c4-7a3b-7c2d-9e1f-0123456789ab";

    fn test_state() -> AppState {
        AppState::new(
            PathBuf::from("/tmp/pulse_state_test_zones.toml"),
            PathBuf::from("/tmp/pulse_state_test_rules.toml"),
            PathBuf::from("config/cameras.toml"),
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido")
    }

    fn opened(incident_id: &str) -> Value {
        json!({
            "type": "alert",
            "track_id": 7,
            "zone": "Zona Paletizadora A",
            "action": "emergency_stop",
            "timestamp_ms": 1_234_567_890u64,
            "incident_id": incident_id,
        })
    }

    fn closed(incident_id: &str) -> IncidentClosed {
        IncidentClosed {
            incident_id: incident_id.to_string(),
            timestamp_ms: 1_234_569_890,
            reason: CloseReason::LeftZone,
        }
    }

    #[test]
    fn a_closed_incident_carries_its_close_time_and_reason() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.push_incident(opened("otro-incidente"));

        state.close_incident(&closed(INCIDENT_ID));

        let incidents = state.recent_incidents(10);
        let still_open = &incidents[0];
        let closed_one = &incidents[1];
        assert_eq!(closed_one["incident_id"], INCIDENT_ID);
        assert_eq!(closed_one["closed_timestamp_ms"], 1_234_569_890u64);
        assert_eq!(closed_one["close_reason"], "left_zone");
        // Los campos de la apertura quedan como estaban.
        assert_eq!(closed_one["timestamp_ms"], 1_234_567_890u64);
        assert_eq!(closed_one["action"], "emergency_stop");

        assert_eq!(still_open["incident_id"], "otro-incidente");
        assert!(still_open.get("closed_timestamp_ms").is_none());
        assert!(still_open.get("close_reason").is_none());
    }

    #[test]
    fn closing_an_incident_that_is_not_buffered_changes_nothing() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        let before = state.recent_incidents(INCIDENTS_MAX);

        state.close_incident(&closed("descartado-por-incidents-max"));

        assert_eq!(state.recent_incidents(INCIDENTS_MAX), before);
    }

    #[test]
    fn closing_an_incident_on_an_empty_buffer_does_not_fail() {
        let state = test_state();

        state.close_incident(&closed(INCIDENT_ID));

        assert!(state.recent_incidents(INCIDENTS_MAX).is_empty());
    }

    #[test]
    fn closing_an_incident_does_not_add_to_the_buffer() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));

        state.close_incident(&closed(INCIDENT_ID));

        assert_eq!(state.recent_incidents(INCIDENTS_MAX).len(), 1);
    }

    #[test]
    fn closing_all_open_incidents_skips_the_closed_ones_and_returns_the_closes() {
        let state = test_state();
        state.push_incident(opened("viejo"));
        state.push_incident(opened(INCIDENT_ID));
        state.push_incident(opened("nuevo"));
        state.close_incident(&closed(INCIDENT_ID));

        let closes = state.close_all_open_incidents(1_234_600_000, CloseReason::EngineRestarted);

        assert_eq!(
            closes,
            vec![
                IncidentClosed {
                    incident_id: "viejo".to_string(),
                    timestamp_ms: 1_234_600_000,
                    reason: CloseReason::EngineRestarted,
                },
                IncidentClosed {
                    incident_id: "nuevo".to_string(),
                    timestamp_ms: 1_234_600_000,
                    reason: CloseReason::EngineRestarted,
                },
            ],
            "de la apertura mas vieja a la mas nueva, sin la que ya estaba cerrada"
        );
        let incidents = state.recent_incidents(10);
        assert_eq!(incidents[1]["incident_id"], INCIDENT_ID);
        assert_eq!(incidents[1]["close_reason"], "left_zone", "no cambia");
        assert_eq!(incidents[1]["closed_timestamp_ms"], 1_234_569_890u64);
        for i in [0, 2] {
            assert_eq!(incidents[i]["close_reason"], "engine_restarted");
            assert_eq!(incidents[i]["closed_timestamp_ms"], 1_234_600_000u64);
        }
        assert!(
            state
                .close_all_open_incidents(1_234_700_000, CloseReason::EngineRestarted)
                .is_empty(),
            "una segunda vez no queda nada abierto"
        );
    }
}
