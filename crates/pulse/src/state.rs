use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, TrySendError};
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

/// La homografia de una camara, con su inversa ya calculada.
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub camera_id: String,
    /// Pixel -> mundo (metros), calibrada en `config/cameras.toml`.
    pub homography: Matrix3,
    /// Mundo (metros) -> pixel, para exponerle al frontend las zonas en las
    /// mismas coordenadas que ve esa camara.
    pub homography_inv: Matrix3,
}

impl Calibration {
    /// `Err` si la homografia es singular. El mensaje nombra la camara y nada
    /// mas: PULSE no arranca con una calibracion que no se puede invertir.
    pub fn new(camera_id: String, homography: Matrix3) -> Result<Self, String> {
        let homography_inv = homography::invert(&homography).ok_or_else(|| {
            format!("la homografia de la camara '{camera_id}' es singular (no invertible)")
        })?;
        Ok(Self {
            camera_id,
            homography,
            homography_inv,
        })
    }
}

/// La calibracion de `camera_id`, si esta en la lista.
pub fn calibration_for<'a>(
    calibrations: &'a [Calibration],
    camera_id: &str,
) -> Option<&'a Calibration> {
    calibrations.iter().find(|c| c.camera_id == camera_id)
}

/// Estado compartido entre todos los handlers HTTP y el receptor ZeroMQ.
#[derive(Clone)]
pub struct AppState {
    pub zones_path: PathBuf,
    pub rules_path: PathBuf,
    /// `config/cameras.toml`: se relee en cada GET /cameras, igual que zonas
    /// y reglas, para que agregar una camara no obligue a reiniciar PULSE.
    pub cameras_path: PathBuf,

    /// La calibracion de cada camara de `config/cameras.toml`, en el orden del
    /// archivo (la primera es a donde va una zona escrita sin vistas). Se lee
    /// al arrancar: una camara agregada despues necesita reiniciar PULSE para
    /// entrar en la API de zonas.
    pub calibrations: Arc<Vec<Calibration>>,

    /// Exclusion de las escrituras de `zones.toml`: leer, modificar y
    /// reescribir es una sola operacion. Sin ella, dos pedidos simultaneos
    /// parten del mismo archivo y el segundo pisa al primero, con 2xx en los
    /// dos. Los handlers de escritura toman este lock antes de leer y lo
    /// sueltan despues de escribir.
    pub zones_write_lock: Arc<tokio::sync::Mutex<()>>,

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

    /// Directorio donde BLACKBOX deja `<incident_id>.mp4` (ver `clips.rs`).
    /// Por defecto `clips`; se cambia con `with_clips_dir`.
    pub clips_dir: PathBuf,

    /// `data/incidents.db`, la base de BLACKBOX. PULSE la abre solo lectura,
    /// en cada pedido (ver `attention.rs`). Por defecto
    /// `common::evidence_db::DB_PATH`; se cambia con `with_evidence_db_path`.
    pub evidence_db_path: PathBuf,

    /// Cola hacia el hilo que manda a BLACKBOX (ver `attention::spawn_blackbox_sender`).
    /// `None` si no se pudo armar: las atenciones responden 503.
    pub attention_tx: Option<SyncSender<String>>,
}

/// Resultado de marcar la atencion de un incidente del buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkOutcome {
    /// Estaba en el buffer sin atencion: quedo marcado.
    Marked,
    /// Estaba en el buffer y ya tenia una atencion; no se cambio.
    AlreadyAttended,
    /// No esta en el buffer (lo descarto `INCIDENTS_MAX` o PULSE se reinicio).
    NotBuffered,
}

/// Por que no entro un mensaje en la cola hacia BLACKBOX.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueError {
    /// No hay hilo emisor, o murio.
    Unavailable,
    /// La cola esta llena.
    Full,
}

impl AppState {
    pub fn new(
        zones_path: PathBuf,
        rules_path: PathBuf,
        cameras_path: PathBuf,
        homographies: Vec<(String, Matrix3)>,
        mock_base_url: String,
    ) -> Result<Self, String> {
        let calibrations = homographies
            .into_iter()
            .map(|(camera_id, homography)| Calibration::new(camera_id, homography))
            .collect::<Result<Vec<_>, String>>()?;

        let (ws_tx, _rx) = broadcast::channel(256);

        Ok(Self {
            zones_path,
            rules_path,
            cameras_path,
            calibrations: Arc::new(calibrations),
            zones_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            ws_tx,
            incidents: Arc::new(Mutex::new(VecDeque::with_capacity(INCIDENTS_MAX))),
            http_client: reqwest::Client::new(),
            mock_base_url,
            personnel_path: PathBuf::from(crate::personnel::DEFAULT_PERSONNEL_PATH),
            clips_dir: PathBuf::from(common::clips::DEFAULT_CLIPS_DIR),
            evidence_db_path: PathBuf::from(common::evidence_db::DB_PATH),
            attention_tx: None,
        })
    }

    /// La calibracion de `camera_id`; `None` si la camara no esta en
    /// `cameras.toml` (tal como estaba al arrancar).
    pub fn calibration(&self, camera_id: &str) -> Option<&Calibration> {
        calibration_for(&self.calibrations, camera_id)
    }

    /// La primera camara de `cameras.toml`: a ella va una zona escrita con
    /// `polygon` y sin `views` (ADR-15, decision 5).
    pub fn first_camera_id(&self) -> Option<&str> {
        self.calibrations.first().map(|c| c.camera_id.as_str())
    }

    /// Usa el padron de `path` en lugar de `data/personnel.toml`. Es un metodo
    /// aparte, y no un parametro mas de `new`, para no cambiar su firma.
    pub fn with_personnel_path(mut self, path: PathBuf) -> Self {
        self.personnel_path = path;
        self
    }

    /// Busca los clips en `path` en lugar de `clips`.
    pub fn with_clips_dir(mut self, path: PathBuf) -> Self {
        self.clips_dir = path;
        self
    }

    /// Lee la base de evidencia de `path` en lugar de `data/incidents.db`.
    pub fn with_evidence_db_path(mut self, path: PathBuf) -> Self {
        self.evidence_db_path = path;
        self
    }

    /// Manda las atenciones firmadas por `tx` (ver `attention.rs`).
    pub fn with_attention_sender(mut self, tx: SyncSender<String>) -> Self {
        self.attention_tx = Some(tx);
        self
    }

    /// Pone `message` en la cola hacia BLACKBOX sin esperar: si esta llena o
    /// el hilo emisor ya no existe, devuelve el motivo.
    pub fn enqueue_for_blackbox(&self, message: String) -> Result<(), EnqueueError> {
        let Some(tx) = &self.attention_tx else {
            return Err(EnqueueError::Unavailable);
        };
        tx.try_send(message).map_err(|err| match err {
            TrySendError::Full(_) => EnqueueError::Full,
            TrySendError::Disconnected(_) => EnqueueError::Unavailable,
        })
    }

    /// Marca la atencion de `incident_id` en el buffer: chequea que no tenga
    /// una y la agrega, **en una sola operacion bajo el lock**. Dos pedidos
    /// simultaneos del mismo incidente no pueden pasar los dos (uno recibe
    /// `AlreadyAttended`).
    ///
    /// `attention` es el objeto `{operator_id, person_id, note, timestamp_ms}`
    /// que sale en `/incidents`.
    pub fn mark_attention(&self, incident_id: &str, attention: &Value) -> MarkOutcome {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(incident) = find_incident_mut(&mut guard, incident_id) else {
            return MarkOutcome::NotBuffered;
        };
        if incident.contains_key("attention") {
            return MarkOutcome::AlreadyAttended;
        }
        incident.insert("attention".to_string(), attention.clone());
        MarkOutcome::Marked
    }

    /// Deshace `mark_attention`: la atencion no llego a salir (cola llena), y
    /// el incidente tiene que poder atenderse de nuevo.
    pub fn unmark_attention(&self, incident_id: &str) {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(incident) = find_incident_mut(&mut guard, incident_id) {
            incident.remove("attention");
        }
    }

    /// Los incidentes del buffer cuyo clip hay que buscar a `now_ms` (ver
    /// `clips::pending_clip_ids`). El lock se suelta al volver: el llamador
    /// mira el disco sin tenerlo.
    pub fn clip_candidates(&self, now_ms: u64) -> Vec<String> {
        let guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        crate::clips::pending_clip_ids(now_ms, guard.iter())
    }

    /// Le agrega `clip_url` a las aperturas de `incident_ids` que todavia no la
    /// tienen. Devuelve las que marco, para avisar solo de esas: un incidente
    /// que ya la tenia no vuelve a anunciarse. Si el incidente ya no esta en
    /// el buffer (`INCIDENTS_MAX`), no hace nada.
    pub fn mark_clips_ready(&self, incident_ids: &[String]) -> Vec<String> {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut marked = Vec::new();
        for incident_id in incident_ids {
            let opened =
                guard
                    .iter_mut()
                    .rev()
                    .find_map(|incident| match incident.get("incident_id") {
                        Some(id) if id == incident_id.as_str() => incident.as_object_mut(),
                        _ => None,
                    });
            if let Some(opened) = opened
                && !opened.contains_key("clip_url")
            {
                opened.insert(
                    "clip_url".to_string(),
                    json!(crate::clips::clip_url(incident_id)),
                );
                marked.push(incident_id.clone());
            }
        }
        marked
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
                violations: Vec::new(),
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

/// La apertura de `incident_id` en el buffer, buscando desde el final: una
/// atencion llega poco despues de la apertura.
fn find_incident_mut<'a>(
    buffer: &'a mut VecDeque<Value>,
    incident_id: &str,
) -> Option<&'a mut Map<String, Value>> {
    buffer
        .iter_mut()
        .rev()
        .find_map(|incident| match incident.get("incident_id") {
            Some(id) if id == incident_id => incident.as_object_mut(),
            _ => None,
        })
}

/// Agrega a una apertura del buffer los dos campos de su cierre.
fn mark_closed(opened: &mut Map<String, Value>, closed: &IncidentClosed) {
    opened.insert(
        "closed_timestamp_ms".to_string(),
        json!(closed.timestamp_ms),
    );
    opened.insert("close_reason".to_string(), json!(closed.reason));
    // El cierre trae todas las faltas vistas durante el incidente, y la
    // apertura solo las del primer cuadro. Un cierre sin faltas (los que
    // decide PULSE al ver `engine_started`) deja las de la apertura.
    if !closed.violations.is_empty() {
        opened.insert("violations".to_string(), json!(closed.violations));
    }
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
            vec![(
                "cam_industrial_01".to_string(),
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )],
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
            violations: Vec::new(),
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
                    violations: Vec::new(),
                },
                IncidentClosed {
                    incident_id: "nuevo".to_string(),
                    timestamp_ms: 1_234_600_000,
                    reason: CloseReason::EngineRestarted,
                    violations: Vec::new(),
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

    #[test]
    fn marking_a_clip_adds_the_url_once_and_reports_only_new_marks() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.push_incident(opened("otro-incidente"));
        let ids = vec![INCIDENT_ID.to_string(), "no-esta-en-el-buffer".to_string()];

        assert_eq!(state.mark_clips_ready(&ids), vec![INCIDENT_ID.to_string()]);
        assert!(state.mark_clips_ready(&ids).is_empty(), "una sola vez");

        let incidents = state.recent_incidents(10);
        assert_eq!(incidents[1]["clip_url"], format!("/clips/{INCIDENT_ID}"));
        assert!(incidents[0].get("clip_url").is_none());
    }

    fn attention_value() -> Value {
        json!({"operator_id": "op-1", "person_id": null, "note": null, "timestamp_ms": 5})
    }

    #[test]
    fn marking_an_attention_is_done_once_and_shows_in_the_buffer() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.push_incident(opened("otro-incidente"));

        assert_eq!(
            state.mark_attention(INCIDENT_ID, &attention_value()),
            MarkOutcome::Marked
        );
        assert_eq!(
            state.mark_attention(INCIDENT_ID, &json!({"operator_id": "op-2"})),
            MarkOutcome::AlreadyAttended
        );
        assert_eq!(
            state.mark_attention("no-esta", &attention_value()),
            MarkOutcome::NotBuffered
        );

        let incidents = state.recent_incidents(10);
        assert_eq!(incidents[1]["attention"], attention_value(), "la primera");
        assert!(incidents[0].get("attention").is_none());
    }

    #[test]
    fn unmarking_an_attention_lets_the_incident_be_attended_again() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.mark_attention(INCIDENT_ID, &attention_value());

        state.unmark_attention(INCIDENT_ID);

        assert!(state.recent_incidents(1)[0].get("attention").is_none());
        assert_eq!(
            state.mark_attention(INCIDENT_ID, &attention_value()),
            MarkOutcome::Marked
        );
    }

    #[test]
    fn an_attended_incident_keeps_its_attention_when_it_closes() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.mark_attention(INCIDENT_ID, &attention_value());

        state.close_incident(&closed(INCIDENT_ID));

        let incident = &state.recent_incidents(1)[0];
        assert_eq!(incident["attention"], attention_value());
        assert_eq!(incident["close_reason"], "left_zone");
    }

    #[test]
    fn the_queue_to_blackbox_reports_full_and_gone_apart() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let state = test_state().with_attention_sender(tx);

        assert_eq!(state.enqueue_for_blackbox("a".to_string()), Ok(()));
        assert_eq!(
            state.enqueue_for_blackbox("b".to_string()),
            Err(EnqueueError::Full)
        );
        drop(rx);
        assert_eq!(
            state.enqueue_for_blackbox("c".to_string()),
            Err(EnqueueError::Unavailable)
        );
        assert_eq!(
            test_state().enqueue_for_blackbox("d".to_string()),
            Err(EnqueueError::Unavailable),
            "sin hilo emisor"
        );
    }

    #[test]
    fn a_closed_incident_keeps_its_clip_url() {
        let state = test_state();
        state.push_incident(opened(INCIDENT_ID));
        state.mark_clips_ready(&[INCIDENT_ID.to_string()]);

        state.close_incident(&closed(INCIDENT_ID));

        let incident = &state.recent_incidents(10)[0];
        assert_eq!(incident["clip_url"], format!("/clips/{INCIDENT_ID}"));
        assert_eq!(incident["close_reason"], "left_zone");
    }
}
