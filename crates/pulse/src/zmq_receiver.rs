//! Hilo receptor de eventos de VORTEX.
//!
//! VORTEX (`crates/vortex/src/network.rs`) usa un socket PUSH que se
//! CONECTA a `PULSE_PUSH_ADDR` ("tcp://localhost:5558"). Un PUSH solo se
//! empareja con un PULL — nunca con un SUB — asi que este receptor bindea
//! un PULL en el mismo puerto. Si en el futuro VORTEX migra a PUB (broadcast
//! a multiples suscriptores reales), este modulo deberia migrar a SUB en
//! conjunto.
//!
//! Por ese socket llegan los mensajes de evidencia de
//! `common::messages::EvidenceEvent` (ADR-14): `incident_opened`,
//! `incident_closed` y `engine_started`. Se leen con los mismos structs con que VORTEX los
//! escribe, asi un mensaje que no respeta el contrato se descarta con un
//! aviso en lugar de mostrarse con campos vacios. PULSE es la vista: la
//! evidencia la guarda BLACKBOX, que firma todo lo que recibe.

use std::path::{Path, PathBuf};

use common::messages::{CloseReason, EngineStarted, EvidenceEvent, IncidentClosed, IncidentOpened};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::state::{AppState, Calibration, calibration_for};
use crate::zones::{snapshot_a_json_pixeles, zone_name_by_id};

/// Debe coincidir con `vortex::network::PULSE_PUSH_ADDR` (puerto 5558).
/// VORTEX conecta como PUSH a `tcp://localhost:5558`; este lado bindea.
/// Solo recibe mensajes de evidencia (ver el encabezado del modulo).
///
/// Escucha solo en `127.0.0.1`: VORTEX corre en la misma MiniPC, y
/// escuchando en todas las interfaces cualquier equipo de la red podria
/// mandar alertas falsas al dashboard (ADR-13, hallazgo 1). Con IPv6
/// desactivado, que es el valor por defecto de ZeroMQ, el `connect` a
/// `localhost` de VORTEX se resuelve a `127.0.0.1` y llega igual. La API HTTP
/// sigue el mismo criterio: escucha en `127.0.0.1:8080` por defecto, y solo
/// atiende a otros equipos si se configura `PULSE_HTTP_ADDR` (ver `main.rs`).
pub const VORTEX_EVENTS_BIND_ADDR: &str = "tcp://127.0.0.1:5558";

/// Debe coincidir con `vortex::network::TELEMETRY_PUSH_ADDR` (puerto 5560).
/// Es un canal separado del de evidencia: el mensaje de telemetria
/// `{"type":"frame",...}` se publica en cada cuadro y no es un
/// `EvidenceEvent`. Si compartiera el socket de evidencia, se descartaria con
/// un aviso en cada cuadro y nunca llegaria al dashboard.
///
/// Escucha solo en `127.0.0.1`, por el mismo motivo que
/// `VORTEX_EVENTS_BIND_ADDR`.
pub const VORTEX_TELEMETRY_BIND_ADDR: &str = "tcp://127.0.0.1:5560";

/// Lo que se hace con un mensaje de evidencia ya traducido.
#[derive(Debug, PartialEq)]
enum Routed {
    /// Una apertura o un cierre de VORTEX.
    Incident {
        /// Mensaje para todos los clientes del WebSocket.
        ws_message: Value,
        /// Que le pasa al ring buffer de `/incidents`.
        buffer: BufferAction,
    },
    /// VORTEX arranco: se cierran los incidentes abiertos del buffer (ver
    /// `handle_message`). El mensaje en si no va al WebSocket ni al buffer.
    EngineStarted(EngineStarted),
}

/// Efecto de un mensaje de evidencia sobre el ring buffer de `/incidents`.
#[derive(Debug, PartialEq)]
enum BufferAction {
    /// Se agrega `ws_message` como incidente nuevo.
    Store,
    /// Se marca cerrada la apertura que ya esta en el buffer; no agrega nada.
    Close(IncidentClosed),
}

/// Traduce un `incident_opened` al mensaje `alert` que el front ya entiende:
/// `{"type":"alert", "track_id", "zone" (nombre), "action", "timestamp_ms",
/// "class", "rule", "camera_id", "incident_id", "zone_snapshot", "violations"}`.
///
/// `violations` es la lista de lo que le falta a la persona (ADR-16), siempre
/// presente: `[]` si el incidente no es por una falta. VORTEX no la manda si
/// esta vacia, pero el front recibe siempre la misma forma.
///
/// `zone_snapshot` es la zona tal como la evaluo el motor (VORTEX-85), en
/// pixeles y con las claves de `GET /zones` (`name`, `risk`, `polygon`), o
/// `null` si el mensaje no la trae o no se pudo convertir.
///
/// `type`, `track_id`, `zone`, `action` y `timestamp_ms` son los campos que
/// consume el front, con nombre y tipo fijos. `class`, `rule`, `camera_id` e
/// `incident_id` se reenvian sin transformar; el front todavia no los
/// muestra. Si la zona ya no esta en `zones.toml`, el nombre es `zona_<id>`.
fn translate_opened(
    opened: &IncidentOpened,
    zones_path: &Path,
    calibrations: &[Calibration],
) -> Value {
    let zone_display_name = zone_name_by_id(
        zones_path,
        calibrations.first().map(|c| c.camera_id.as_str()),
        opened.zone_id,
    )
    .unwrap_or_else(|| format!("zona_{}", opened.zone_id));

    // La zona del mensaje es la que evaluo el motor en ese cuadro, en los
    // metros de la camara del incidente; se pasa a pixeles con la homografia
    // de ESA camara, la misma con la que `GET /zones` dibuja su vista. Si no
    // se puede, el incidente se entrega igual, sin dibujo.
    let zone_snapshot = match (
        &opened.zone,
        calibration_for(calibrations, &opened.camera_id),
    ) {
        (Some(zone), Some(calibration)) => {
            match snapshot_a_json_pixeles(zone, &calibration.homography_inv) {
                Ok(json) => json,
                Err(err) => {
                    tracing::warn!(incident_id = %opened.incident_id, %err, "no se pudo convertir la zona del incidente, va sin zone_snapshot");
                    Value::Null
                }
            }
        }
        (Some(_), None) => {
            tracing::warn!(incident_id = %opened.incident_id, camera_id = %opened.camera_id, "el incidente es de una camara que no esta en cameras.toml, va sin zone_snapshot");
            Value::Null
        }
        (None, _) => {
            tracing::warn!(incident_id = %opened.incident_id, "el incident_opened no trae zone, va sin zone_snapshot");
            Value::Null
        }
    };

    json!({
        "type": "alert",
        "track_id": opened.track_id,
        "zone": zone_display_name,
        "action": opened.command,
        "timestamp_ms": opened.timestamp_ms,
        "class": opened.class,
        "rule": opened.rule,
        "camera_id": opened.camera_id,
        "incident_id": opened.incident_id,
        "zone_snapshot": zone_snapshot,
        "violations": opened.violations,
    })
}

/// Traduce un `incident_closed` a
/// `{"type":"incident_closed", "incident_id", "timestamp_ms", "reason",
/// "violations"}`. `violations` son todas las faltas vistas durante el
/// incidente (ADR-16), siempre presente. El
/// front ignora los `type` que no conoce, asi que este mensaje no lo rompe;
/// un ticket propio del front lo va a usar para cerrar la alerta en pantalla.
fn translate_closed(closed: &IncidentClosed) -> Value {
    json!({
        "type": "incident_closed",
        "incident_id": closed.incident_id,
        "timestamp_ms": closed.timestamp_ms,
        "reason": closed.reason,
        "violations": closed.violations,
    })
}

/// Lee un mensaje crudo del socket de evidencia y decide que hacer con el.
/// Devuelve `None`, con un aviso, si no es un `EvidenceEvent`.
///
/// Solo las aperturas se agregan a `/incidents`: el ring buffer lista
/// incidentes, y un cierre no es un incidente nuevo. El cierre marca su
/// apertura, para que el historial sepa cuales terminaron.
fn route_message(
    raw_json: &str,
    zones_path: &Path,
    calibrations: &[Calibration],
) -> Option<Routed> {
    match serde_json::from_str::<EvidenceEvent>(raw_json) {
        Ok(EvidenceEvent::IncidentOpened(opened)) => Some(Routed::Incident {
            ws_message: translate_opened(&opened, zones_path, calibrations),
            buffer: BufferAction::Store,
        }),
        Ok(EvidenceEvent::IncidentClosed(closed)) => Some(Routed::Incident {
            ws_message: translate_closed(&closed),
            buffer: BufferAction::Close(closed),
        }),
        Ok(EvidenceEvent::EngineStarted(started)) => Some(Routed::EngineStarted(started)),
        // La atencion la origina PULSE (ver `attention.rs`): si llega por el
        // socket de VORTEX, no es de quien dice ser. No se cita ningun campo:
        // lleva ids del padron y una nota del operador.
        Ok(EvidenceEvent::AttentionSigned(_)) => {
            tracing::warn!("attention_signed por el socket de VORTEX, se descarta");
            None
        }
        Err(err) => {
            tracing::warn!(%err, "mensaje de VORTEX que no es un EvidenceEvent, se descarta");
            None
        }
    }
}

/// Bindea el PULL en un hilo OS dedicado (el socket de `zmq` es sincronico)
/// y entrega cada mensaje recibido a `handle_message`.
pub fn spawn(
    bind_addr: String,
    zones_path: PathBuf,
    ws_tx: broadcast::Sender<String>,
    state: AppState,
) {
    run_pull_loop(bind_addr, "eventos", move |raw_json| {
        handle_message(&raw_json, &zones_path, &ws_tx, &state);
    });
}

/// Traduce un mensaje de evidencia, lo publica al broadcast de WebSocket y
/// aplica su efecto sobre el ring buffer de incidentes.
///
/// Una apertura o un cierre se mandan al WebSocket antes de tocar el buffer.
/// Los metodos de `AppState` toman y sueltan el lock adentro: el lock nunca
/// queda tomado mientras se publica.
///
/// Un `engine_started` va al reves: primero se cierran en el buffer los
/// incidentes que seguian abiertos, con `engine_restarted` y la hora del
/// arranque, y despues se manda al WebSocket un `incident_closed` por cada
/// uno, con la misma forma que los de VORTEX. Asi el dashboard deja de
/// mostrarlos abiertos, en vivo y al recargar.
pub fn handle_message(
    raw_json: &str,
    zones_path: &Path,
    ws_tx: &broadcast::Sender<String>,
    state: &AppState,
) {
    let Some(routed) = route_message(raw_json, zones_path, &state.calibrations) else {
        return;
    };

    // Nadie conectado al WebSocket ahora: no es un error, solo "sin
    // suscriptores" (broadcast::Sender::send falla si el canal no
    // tiene receptores vivos).
    match routed {
        Routed::Incident { ws_message, buffer } => {
            let _ = ws_tx.send(ws_message.to_string());
            match buffer {
                BufferAction::Store => state.push_incident(ws_message),
                BufferAction::Close(closed) => state.close_incident(&closed),
            }
        }
        Routed::EngineStarted(started) => {
            let closes =
                state.close_all_open_incidents(started.timestamp_ms, CloseReason::EngineRestarted);
            tracing::info!(
                cerrados = closes.len(),
                "VORTEX arranco: se cerraron los incidentes que habian quedado abiertos"
            );
            for closed in &closes {
                let _ = ws_tx.send(translate_closed(closed).to_string());
            }
        }
    }
}

/// Bindea el PULL de telemetria (`{"type":"frame",...}`) y retransmite cada
/// mensaje TAL CUAL al broadcast de WebSocket: VORTEX ya lo emite en el
/// formato que espera el dashboard, no hace falta traducirlo ni tocar el
/// ring buffer de incidentes (esto no es una alerta).
///
/// Cada caja del cuadro trae su `class`, y las personas su `ppe` (ADR-16).
/// Como el mensaje no se reconstruye, esos campos llegan al dashboard sin que
/// PULSE tenga que conocerlos.
pub fn spawn_telemetry(bind_addr: String, ws_tx: broadcast::Sender<String>) {
    run_pull_loop(bind_addr, "telemetria", move |raw_json| {
        relay_telemetry(raw_json, &ws_tx);
    });
}

/// Pasa un cuadro de telemetria al WebSocket sin tocarlo.
fn relay_telemetry(raw_json: String, ws_tx: &broadcast::Sender<String>) {
    let _ = ws_tx.send(raw_json);
}

/// Skeleton compartido: bindea un PULL, y por cada mensaje recibido llama a
/// `on_message`. Reintentos con backoff en vez de matar el hilo ante un
/// error de ZeroMQ (EINTR, una reconexion momentanea, etc.): el receptor
/// nunca debe quedar sordo en silencio mientras la API HTTP sigue
/// respondiendo 200 como si todo estuviera bien.
fn run_pull_loop(
    bind_addr: String,
    etiqueta: &'static str,
    mut on_message: impl FnMut(String) + Send + 'static,
) {
    std::thread::spawn(move || {
        let ctx = zmq::Context::new();
        let socket = match ctx.socket(zmq::PULL) {
            Ok(socket) => socket,
            Err(err) => {
                tracing::error!(%err, etiqueta, "no se pudo crear el socket ZeroMQ PULL");
                return;
            }
        };
        if let Err(err) = socket.bind(&bind_addr) {
            tracing::error!(%err, addr = %bind_addr, etiqueta, "no se pudo bindear el socket ZeroMQ PULL");
            return;
        }
        tracing::info!(addr = %bind_addr, etiqueta, "escuchando por ZeroMQ");

        // `fallos_consecutivos` solo se resetea con una recepcion exitosa
        // (payload valido o no); solo errores del propio socket cuentan.
        let mut fallos_consecutivos: u32 = 0;

        loop {
            match socket.recv_string(0) {
                Ok(Ok(raw_json)) => {
                    fallos_consecutivos = 0;
                    on_message(raw_json);
                }
                Ok(Err(_)) => {
                    fallos_consecutivos = 0;
                    tracing::warn!(
                        etiqueta,
                        "mensaje de VORTEX no es UTF-8 valido, se descarta"
                    );
                }
                Err(err) => {
                    fallos_consecutivos = fallos_consecutivos.saturating_add(1);
                    let espera = backoff(fallos_consecutivos);
                    tracing::error!(
                        %err,
                        etiqueta,
                        intento = fallos_consecutivos,
                        espera_ms = espera.as_millis() as u64,
                        "error recibiendo del socket ZeroMQ, reintentando (el receptor sigue vivo)"
                    );
                    std::thread::sleep(espera);
                }
            }
        }
    });
}

/// Backoff exponencial acotado: 100ms, 200ms, 400ms... hasta un techo de 5s.
/// Evita un busy-loop si el error persiste, sin dejar de reintentar nunca.
fn backoff(fallos_consecutivos: u32) -> std::time::Duration {
    const BASE_MS: u64 = 100;
    const TECHO_MS: u64 = 5_000;
    let exponente = fallos_consecutivos.saturating_sub(1).min(10);
    let espera_ms = BASE_MS.saturating_mul(1u64 << exponente).min(TECHO_MS);
    std::time::Duration::from_millis(espera_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::config::RiskLevel;
    use common::messages::{CloseReason, ZoneSnapshot};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    /// Los tests corren en paralelo y comparten el pid. Sin este contador,
    /// todos los que piden el mismo fixture escribirian el mismo `zones.toml`,
    /// y `fs::write` lo vacia antes de escribirlo: un test que lo lee en ese
    /// momento no encuentra la zona. Es el mismo patron que
    /// `unique_test_dir` de `tests/api.rs`.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Un `zones.toml` con `contents`, en un directorio propio de esta
    /// llamada.
    fn zones_file(name: &str, contents: &str) -> PathBuf {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pulse_zmq_receiver_test_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let zones_path = dir.join("zones.toml");
        fs::write(&zones_path, contents).expect("escribir zones.toml de test");
        zones_path
    }

    fn one_zone() -> PathBuf {
        zones_file(
            "una_zona",
            r#"
                [[zones]]
                id = 1
                name = "Zona Paletizadora A"
                risk = "red"
                dwell_time_ms = 500
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
            "#,
        )
    }

    fn opened(zone_id: u32) -> IncidentOpened {
        IncidentOpened {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            track_id: 7,
            zone_id,
            camera_id: "cam_industrial_01".to_string(),
            class: "no_helmet".to_string(),
            rule: "no_helmet_red_emergency".to_string(),
            command: "emergency_stop".to_string(),
            timestamp_ms: 1_234_567_890,
            zone: Some(ZoneSnapshot {
                name: "Zona Paletizadora A".to_string(),
                risk: RiskLevel::Red,
                polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            }),
            violations: Vec::new(),
        }
    }

    type Matrix3 = common::homography::Matrix3;

    /// Una camara (`cam_industrial_01`, la de `opened`) cuya inversa es `inv`.
    fn cameras_with_inverse(inv: Matrix3) -> Vec<Calibration> {
        vec![Calibration {
            camera_id: "cam_industrial_01".to_string(),
            homography: inv,
            homography_inv: inv,
        }]
    }

    fn identity() -> Vec<Calibration> {
        cameras_with_inverse([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])
    }

    fn closed() -> IncidentClosed {
        IncidentClosed {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            timestamp_ms: 1_234_569_890,
            reason: CloseReason::EntityLost,
            violations: Vec::new(),
        }
    }

    fn test_state() -> AppState {
        AppState::new(
            PathBuf::from("/tmp/pulse_zmq_receiver_test_zones.toml"),
            PathBuf::from("/tmp/pulse_zmq_receiver_test_rules.toml"),
            PathBuf::from("config/cameras.toml"),
            vec![(
                "cam_industrial_01".to_string(),
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido")
    }

    /// El mensaje para el WebSocket y la accion sobre el buffer de una
    /// apertura o un cierre.
    fn incident(routed: Option<Routed>) -> (Value, BufferAction) {
        match routed {
            Some(Routed::Incident { ws_message, buffer }) => (ws_message, buffer),
            other => panic!("se esperaba una apertura o un cierre: {other:?}"),
        }
    }

    fn serialized(event: EvidenceEvent) -> String {
        serde_json::to_string(&event).expect("serializa")
    }

    fn sorted_keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("objeto")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn each_zones_file_gets_its_own_path_even_with_the_same_name() {
        let first = zones_file("mismo_nombre", "zones = []\n");
        let second = zones_file("mismo_nombre", "# otro contenido\nzones = []\n");

        assert_ne!(first, second);
        assert_eq!(
            fs::read_to_string(&first).expect("leer el primero"),
            "zones = []\n",
            "escribir el segundo no toca el primero"
        );
    }

    #[test]
    fn the_zeromq_sockets_bind_only_on_loopback() {
        for addr in [VORTEX_EVENTS_BIND_ADDR, VORTEX_TELEMETRY_BIND_ADDR] {
            assert!(
                addr.starts_with("tcp://127.0.0.1:"),
                "PULSE no debe escuchar ZeroMQ fuera de la MiniPC: {addr}"
            );
        }
    }

    #[test]
    fn backoff_grows_exponentially_and_caps_at_5_seconds() {
        assert_eq!(backoff(1), Duration::from_millis(100));
        assert_eq!(backoff(2), Duration::from_millis(200));
        assert_eq!(backoff(3), Duration::from_millis(400));
        assert_eq!(backoff(20), Duration::from_millis(5_000));
    }

    #[test]
    fn an_incident_opened_becomes_the_alert_message_and_is_stored() {
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(1)));
        let (ws_message, buffer) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(buffer, BufferAction::Store, "la apertura va a /incidents");
        let message = &ws_message;
        assert_eq!(message["type"], "alert");
        assert_eq!(message["track_id"], 7);
        assert_eq!(message["zone"], "Zona Paletizadora A");
        assert_eq!(message["action"], "emergency_stop");
        assert_eq!(message["timestamp_ms"], 1_234_567_890);
        assert_eq!(message["class"], "no_helmet");
        assert_eq!(message["rule"], "no_helmet_red_emergency");
        assert_eq!(message["camera_id"], "cam_industrial_01");
        assert_eq!(
            message["incident_id"],
            "0192f0c4-7a3b-7c2d-9e1f-0123456789ab"
        );

        // El front depende de estos nombres y tipos: si uno cambia de nombre
        // o desaparece, el dashboard deja de mostrar la alerta bien.
        assert!(message["track_id"].is_u64());
        assert!(message["timestamp_ms"].is_u64());
        assert!(message["zone"].is_string());
        assert!(message["action"].is_string());
        assert_eq!(
            sorted_keys(message),
            vec![
                "action",
                "camera_id",
                "class",
                "incident_id",
                "rule",
                "timestamp_ms",
                "track_id",
                "type",
                "violations",
                "zone",
                "zone_snapshot"
            ]
        );
    }

    #[test]
    fn the_alert_carries_the_zone_snapshot_in_pixels_with_the_keys_of_get_zones() {
        // Escala x2: los vertices en pixeles no coinciden con los metros, asi
        // que el test falla si la conversion no se hace.
        let inv = [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]];
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(1)));
        let (ws_message, _) =
            incident(route_message(&raw, &one_zone(), &cameras_with_inverse(inv)));

        assert_eq!(
            ws_message["zone_snapshot"],
            json!({
                "name": "Zona Paletizadora A",
                "risk": "red",
                "polygon": [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]],
            })
        );
    }

    #[test]
    fn the_snapshot_keeps_the_exact_vertices_that_came_in_the_message() {
        // Vertices de 17 cifras que `serde_json` sin `float_roundtrip` relee 1 ulp
        // distintos: la zona entregada tiene que ser la que evaluo el motor.
        let mut exact = opened(1);
        exact.zone.as_mut().expect("zona").polygon = vec![
            (2.3675310036283594, 4.2608398360635436),
            (1.0, 0.0),
            (1.0, 1.0),
        ];
        let raw = serialized(EvidenceEvent::IncidentOpened(exact));
        let (ws_message, _) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(
            ws_message["zone_snapshot"]["polygon"][0],
            json!([2.3675310036283594, 4.2608398360635436])
        );
    }

    #[test]
    fn an_opening_without_zone_gets_a_null_snapshot_and_is_still_delivered() {
        let mut old = opened(1);
        old.zone = None;
        let raw = serialized(EvidenceEvent::IncidentOpened(old));
        let (ws_message, buffer) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(ws_message["zone_snapshot"], Value::Null);
        assert_eq!(ws_message["zone"], "Zona Paletizadora A");
        assert_eq!(buffer, BufferAction::Store);
    }

    #[test]
    fn a_vertex_at_the_horizon_gives_a_null_snapshot_and_keeps_the_alert() {
        // Con esta matriz, w = x - 1: el vertice (1, 0) se proyecta al horizonte.
        let inv = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 0.0, -1.0]];
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(1)));
        let (ws_message, buffer) =
            incident(route_message(&raw, &one_zone(), &cameras_with_inverse(inv)));

        assert_eq!(ws_message["zone_snapshot"], Value::Null);
        assert_eq!(ws_message["track_id"], 7);
        assert_eq!(buffer, BufferAction::Store);
    }

    #[test]
    fn the_snapshot_is_converted_with_the_homography_of_the_incident_camera() {
        // Dos camaras con escalas distintas: usar siempre la primera daria el
        // mismo poligono para las dos.
        let cameras = vec![
            Calibration {
                camera_id: "cam_industrial_01".to_string(),
                homography: identity()[0].homography,
                homography_inv: [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]],
            },
            Calibration {
                camera_id: "cam_industrial_02".to_string(),
                homography: identity()[0].homography,
                homography_inv: [[10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 1.0]],
            },
        ];
        let mut en_la_segunda = opened(1);
        en_la_segunda.camera_id = "cam_industrial_02".to_string();

        let (primera, _) = incident(route_message(
            &serialized(EvidenceEvent::IncidentOpened(opened(1))),
            &one_zone(),
            &cameras,
        ));
        let (segunda, _) = incident(route_message(
            &serialized(EvidenceEvent::IncidentOpened(en_la_segunda)),
            &one_zone(),
            &cameras,
        ));

        assert_eq!(primera["zone_snapshot"]["polygon"][1], json!([2.0, 0.0]));
        assert_eq!(segunda["zone_snapshot"]["polygon"][1], json!([10.0, 0.0]));
    }

    #[test]
    fn an_incident_of_an_unknown_camera_gets_a_null_snapshot_and_keeps_the_alert() {
        let mut desconocida = opened(1);
        desconocida.camera_id = "cam_que_no_existe".to_string();
        let raw = serialized(EvidenceEvent::IncidentOpened(desconocida));

        let (ws_message, buffer) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(ws_message["zone_snapshot"], Value::Null);
        assert_eq!(ws_message["track_id"], 7);
        assert_eq!(buffer, BufferAction::Store);
    }

    #[test]
    fn an_incident_closed_goes_to_the_websocket_and_closes_its_opening() {
        let raw = serialized(EvidenceEvent::IncidentClosed(closed()));
        let (ws_message, buffer) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(
            buffer,
            BufferAction::Close(closed()),
            "un cierre no es un incidente nuevo"
        );
        assert_eq!(
            ws_message,
            json!({
                "type": "incident_closed",
                "incident_id": "0192f0c4-7a3b-7c2d-9e1f-0123456789ab",
                "timestamp_ms": 1_234_569_890u64,
                "reason": "entity_lost",
                "violations": [],
            })
        );
    }

    #[test]
    fn violations_go_in_the_alert_and_in_the_buffer_row() {
        let mut with_violations = opened(1);
        with_violations.violations = vec!["no_helmet".to_string(), "no_vest".to_string()];
        let raw = serialized(EvidenceEvent::IncidentOpened(with_violations));
        let (ws_message, buffer) = incident(route_message(&raw, &one_zone(), &identity()));

        assert_eq!(ws_message["violations"], json!(["no_helmet", "no_vest"]));
        assert_eq!(buffer, BufferAction::Store);

        // La fila de `/incidents` es el mismo mensaje que la alerta.
        let state = test_state();
        handle_message(&raw, &one_zone(), &state.ws_tx, &state);
        let rows = state.recent_incidents(10);
        assert_eq!(rows[0]["violations"], json!(["no_helmet", "no_vest"]));
    }

    #[test]
    fn an_opening_without_violations_sends_an_empty_list() {
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(1)));
        let (ws_message, _) = incident(route_message(&raw, &one_zone(), &identity()));
        assert_eq!(ws_message["violations"], json!([]));
    }

    #[test]
    fn the_close_carries_all_the_violations_and_updates_the_buffer_row() {
        let mut first = opened(1);
        first.violations = vec!["no_helmet".to_string()];
        let mut last = closed();
        last.violations = vec!["no_helmet".to_string(), "no_vest".to_string()];

        let zones_path = one_zone();
        let state = test_state();
        handle_message(
            &serialized(EvidenceEvent::IncidentOpened(first)),
            &zones_path,
            &state.ws_tx,
            &state,
        );
        let mut ws_rx = state.ws_tx.subscribe();
        handle_message(
            &serialized(EvidenceEvent::IncidentClosed(last)),
            &zones_path,
            &state.ws_tx,
            &state,
        );

        let close: Value = serde_json::from_str(&ws_rx.try_recv().expect("cierre")).expect("JSON");
        assert_eq!(close["violations"], json!(["no_helmet", "no_vest"]));
        let rows = state.recent_incidents(10);
        assert_eq!(
            rows[0]["violations"],
            json!(["no_helmet", "no_vest"]),
            "la fila muestra todas las faltas vistas, no solo las de la apertura"
        );
    }

    #[test]
    fn the_telemetry_frame_passes_with_class_and_ppe_untouched() {
        let frame = json!({
            "type": "frame",
            "ts": 1,
            "camera_id": "cam_industrial_01",
            "tracks": [{
                "id": 1,
                "bbox": [0.1, 0.1, 0.2, 0.5],
                "state": "safe",
                "class": "person",
                "ppe": {
                    "helmet": "missing",
                    "vest": "present",
                    "mask": "unknown",
                    "coat": "unknown"
                },
                "epp": {"person": false}
            }]
        })
        .to_string();
        let (ws_tx, mut ws_rx) = broadcast::channel(4);

        relay_telemetry(frame.clone(), &ws_tx);

        let received = ws_rx.try_recv().expect("el cuadro llega");
        assert_eq!(received, frame, "se reenvia tal cual");
        let value: Value = serde_json::from_str(&received).expect("JSON");
        assert_eq!(value["tracks"][0]["class"], "person");
        assert_eq!(value["tracks"][0]["ppe"]["helmet"], "missing");
    }

    #[test]
    fn an_unknown_zone_falls_back_to_a_placeholder_name() {
        let zones_path = zones_file("sin_zonas", "zones = []\n");
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(99)));
        let (ws_message, _) = incident(route_message(&raw, &zones_path, &identity()));

        assert_eq!(ws_message["zone"], "zona_99");
    }

    #[test]
    fn a_message_that_is_not_an_evidence_event_produces_nothing() {
        for raw in [
            "esto no es JSON",
            "{}",
            r#"{"track_id":7,"zone_id":1,"command":"emergency_stop","timestamp_ms":1}"#,
            r#"{"type":"frame","ts":1,"camera_id":"cam","tracks":[]}"#,
            r#"{"type":"incident_opened","incident_id":"x"}"#,
        ] {
            assert_eq!(route_message(raw, &one_zone(), &identity()), None, "{raw}");
        }
    }

    #[test]
    fn an_opening_and_its_close_leave_one_closed_incident_and_two_websocket_messages() {
        let zones_path = one_zone();
        let state = test_state();
        let mut ws_rx = state.ws_tx.subscribe();

        handle_message(
            &serialized(EvidenceEvent::IncidentOpened(opened(1))),
            &zones_path,
            &state.ws_tx,
            &state,
        );
        handle_message(
            &serialized(EvidenceEvent::IncidentClosed(closed())),
            &zones_path,
            &state.ws_tx,
            &state,
        );

        let incidents = state.recent_incidents(10);
        assert_eq!(incidents.len(), 1, "el cierre no agrega un incidente");
        assert_eq!(
            incidents[0]["incident_id"],
            "0192f0c4-7a3b-7c2d-9e1f-0123456789ab"
        );
        assert_eq!(incidents[0]["closed_timestamp_ms"], 1_234_569_890u64);
        assert_eq!(incidents[0]["close_reason"], "entity_lost");

        // El WebSocket recibe los dos mensajes con el formato de VORTEX-44:
        // la apertura sin los campos de cierre, que son solo de `/incidents`.
        let alert: Value = serde_json::from_str(&ws_rx.try_recv().expect("alert")).expect("JSON");
        assert_eq!(alert["type"], "alert");
        assert!(alert.get("closed_timestamp_ms").is_none());
        let close: Value =
            serde_json::from_str(&ws_rx.try_recv().expect("incident_closed")).expect("JSON");
        assert_eq!(
            sorted_keys(&close),
            vec![
                "incident_id",
                "reason",
                "timestamp_ms",
                "type",
                "violations"
            ]
        );
    }

    #[test]
    fn engine_started_closes_the_open_incident_and_sends_one_close() {
        let state = test_state();
        let mut ws_rx = state.ws_tx.subscribe();
        // En el buffer, una apertura que sigue abierta y otra que VORTEX ya
        // cerro. Se cargan directo para no depender de `zones.toml`.
        state.push_incident(json!({
            "type": "alert",
            "incident_id": "abierto",
            "timestamp_ms": 1_234_560_000u64,
        }));
        state.push_incident(json!({
            "type": "alert",
            "incident_id": "cerrado",
            "timestamp_ms": 1_234_561_000u64,
        }));
        state.close_incident(&IncidentClosed {
            incident_id: "cerrado".to_string(),
            timestamp_ms: 1_234_562_000,
            reason: CloseReason::LeftZone,
            violations: Vec::new(),
        });

        let started = r#"{"type":"engine_started","timestamp_ms":1234599000}"#;
        handle_message(started, Path::new("sin-zonas.toml"), &state.ws_tx, &state);

        let incidents = state.recent_incidents(10);
        assert_eq!(incidents.len(), 2, "engine_started no va al buffer");
        let (closed_one, open_one) = (&incidents[0], &incidents[1]);
        assert_eq!(open_one["incident_id"], "abierto");
        assert_eq!(open_one["closed_timestamp_ms"], 1_234_599_000u64);
        assert_eq!(open_one["close_reason"], "engine_restarted");
        assert_eq!(closed_one["incident_id"], "cerrado");
        assert_eq!(closed_one["closed_timestamp_ms"], 1_234_562_000u64);
        assert_eq!(closed_one["close_reason"], "left_zone");

        let close: Value =
            serde_json::from_str(&ws_rx.try_recv().expect("un incident_closed")).expect("JSON");
        assert_eq!(
            close,
            json!({
                "type": "incident_closed",
                "incident_id": "abierto",
                "timestamp_ms": 1_234_599_000u64,
                "reason": "engine_restarted",
                "violations": [],
            })
        );
        assert!(
            ws_rx.try_recv().is_err(),
            "un solo mensaje: ni el engine_started ni el incidente ya cerrado"
        );
    }

    #[test]
    fn engine_started_on_an_empty_buffer_sends_nothing() {
        let state = test_state();
        let mut ws_rx = state.ws_tx.subscribe();

        let started = r#"{"type":"engine_started","timestamp_ms":1234599000}"#;
        handle_message(started, Path::new("sin-zonas.toml"), &state.ws_tx, &state);

        assert!(state.recent_incidents(10).is_empty());
        assert!(ws_rx.try_recv().is_err());
    }
}
