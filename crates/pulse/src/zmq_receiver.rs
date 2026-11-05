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
//! `common::messages::EvidenceEvent` (ADR-14): `incident_opened` e
//! `incident_closed`. Se leen con los mismos structs con que VORTEX los
//! escribe, asi un mensaje que no respeta el contrato se descarta con un
//! aviso en lugar de mostrarse con campos vacios. PULSE es la vista: la
//! evidencia la guarda BLACKBOX, que firma todo lo que recibe.

use std::path::{Path, PathBuf};

use common::messages::{EvidenceEvent, IncidentClosed, IncidentOpened};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::state::AppState;
use crate::zones::zone_name_by_id;

/// Debe coincidir con `vortex::network::PULSE_PUSH_ADDR` (puerto 5558).
/// VORTEX conecta como PUSH a `tcp://localhost:5558`; este lado bindea.
/// Solo recibe mensajes de evidencia (ver el encabezado del modulo).
///
/// Escucha solo en `127.0.0.1`: VORTEX corre en la misma MiniPC, y
/// escuchando en todas las interfaces cualquier equipo de la red podria
/// mandar alertas falsas al dashboard (ADR-13, hallazgo 1). Con IPv6
/// desactivado, que es el valor por defecto de ZeroMQ, el `connect` a
/// `localhost` de VORTEX se resuelve a `127.0.0.1` y llega igual. La API HTTP
/// es distinta: tiene que verse desde los puestos del dashboard y sigue
/// escuchando en todas las interfaces (ver `HTTP_ADDR` en `main.rs`).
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
struct Routed {
    /// Mensaje para todos los clientes del WebSocket.
    ws_message: Value,
    /// `true` si ademas va al ring buffer de `/incidents`.
    store_as_incident: bool,
}

/// Traduce un `incident_opened` al mensaje `alert` que el front ya entiende:
/// `{"type":"alert", "track_id", "zone" (nombre), "action", "timestamp_ms",
/// "class", "rule", "camera_id", "incident_id"}`.
///
/// `type`, `track_id`, `zone`, `action` y `timestamp_ms` son los campos que
/// consume el front, con nombre y tipo fijos. `class`, `rule`, `camera_id` e
/// `incident_id` se reenvian sin transformar; el front todavia no los
/// muestra. Si la zona ya no esta en `zones.toml`, el nombre es `zona_<id>`.
fn translate_opened(opened: &IncidentOpened, zones_path: &Path) -> Value {
    let zone_display_name =
        zone_name_by_id(zones_path, opened.zone_id).unwrap_or_else(|| format!("zona_{}", opened.zone_id));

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
    })
}

/// Traduce un `incident_closed` a
/// `{"type":"incident_closed", "incident_id", "timestamp_ms", "reason"}`. El
/// front ignora los `type` que no conoce, asi que este mensaje no lo rompe;
/// un ticket propio del front lo va a usar para cerrar la alerta en pantalla.
fn translate_closed(closed: &IncidentClosed) -> Value {
    json!({
        "type": "incident_closed",
        "incident_id": closed.incident_id,
        "timestamp_ms": closed.timestamp_ms,
        "reason": closed.reason,
    })
}

/// Lee un mensaje crudo del socket de evidencia y decide que hacer con el.
/// Devuelve `None`, con un aviso, si no es un `EvidenceEvent`.
///
/// Solo las aperturas van a `/incidents`: el ring buffer lista incidentes, y
/// un cierre no es un incidente nuevo.
fn route_message(raw_json: &str, zones_path: &Path) -> Option<Routed> {
    match serde_json::from_str::<EvidenceEvent>(raw_json) {
        Ok(EvidenceEvent::IncidentOpened(opened)) => Some(Routed {
            ws_message: translate_opened(&opened, zones_path),
            store_as_incident: true,
        }),
        Ok(EvidenceEvent::IncidentClosed(closed)) => Some(Routed {
            ws_message: translate_closed(&closed),
            store_as_incident: false,
        }),
        Err(err) => {
            tracing::warn!(%err, "mensaje de VORTEX que no es un EvidenceEvent, se descarta");
            None
        }
    }
}

/// Bindea el PULL en un hilo OS dedicado (el socket de `zmq` es sincronico)
/// y por cada mensaje recibido: lo traduce, lo publica al broadcast de
/// WebSocket y, si es una apertura, lo guarda en el ring buffer de
/// incidentes.
pub fn spawn(bind_addr: String, zones_path: PathBuf, ws_tx: broadcast::Sender<String>, state: AppState) {
    run_pull_loop(bind_addr, "eventos", move |raw_json| {
        let Some(routed) = route_message(&raw_json, &zones_path) else {
            return;
        };

        // Nadie conectado al WebSocket ahora: no es un error, solo "sin
        // suscriptores" (broadcast::Sender::send falla si el canal no
        // tiene receptores vivos).
        let _ = ws_tx.send(routed.ws_message.to_string());
        if routed.store_as_incident {
            state.push_incident(routed.ws_message);
        }
    });
}

/// Bindea el PULL de telemetria (`{"type":"frame",...}`) y retransmite cada
/// mensaje TAL CUAL al broadcast de WebSocket: VORTEX ya lo emite en el
/// formato que espera el dashboard, no hace falta traducirlo ni tocar el
/// ring buffer de incidentes (esto no es una alerta).
pub fn spawn_telemetry(bind_addr: String, ws_tx: broadcast::Sender<String>) {
    run_pull_loop(bind_addr, "telemetria", move |raw_json| {
        let _ = ws_tx.send(raw_json);
    });
}

/// Skeleton compartido: bindea un PULL, y por cada mensaje recibido llama a
/// `on_message`. Reintentos con backoff en vez de matar el hilo ante un
/// error de ZeroMQ (EINTR, una reconexion momentanea, etc.): el receptor
/// nunca debe quedar sordo en silencio mientras la API HTTP sigue
/// respondiendo 200 como si todo estuviera bien.
fn run_pull_loop(bind_addr: String, etiqueta: &'static str, mut on_message: impl FnMut(String) + Send + 'static) {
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
                    tracing::warn!(etiqueta, "mensaje de VORTEX no es UTF-8 valido, se descarta");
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
    use common::messages::CloseReason;
    use std::fs;
    use std::time::Duration;

    fn zones_file(name: &str, contents: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pulse_zmq_receiver_test_{name}_{}", std::process::id()));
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
        }
    }

    fn serialized(event: EvidenceEvent) -> String {
        serde_json::to_string(&event).expect("serializa")
    }

    fn sorted_keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value.as_object().expect("objeto").keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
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
        let routed = route_message(&raw, &one_zone()).expect("es un EvidenceEvent");

        assert!(routed.store_as_incident, "la apertura va a /incidents");
        let message = &routed.ws_message;
        assert_eq!(message["type"], "alert");
        assert_eq!(message["track_id"], 7);
        assert_eq!(message["zone"], "Zona Paletizadora A");
        assert_eq!(message["action"], "emergency_stop");
        assert_eq!(message["timestamp_ms"], 1_234_567_890);
        assert_eq!(message["class"], "no_helmet");
        assert_eq!(message["rule"], "no_helmet_red_emergency");
        assert_eq!(message["camera_id"], "cam_industrial_01");
        assert_eq!(message["incident_id"], "0192f0c4-7a3b-7c2d-9e1f-0123456789ab");

        // El front depende de estos nombres y tipos: si uno cambia de nombre
        // o desaparece, el dashboard deja de mostrar la alerta bien.
        assert!(message["track_id"].is_u64());
        assert!(message["timestamp_ms"].is_u64());
        assert!(message["zone"].is_string());
        assert!(message["action"].is_string());
        assert_eq!(
            sorted_keys(message),
            vec!["action", "camera_id", "class", "incident_id", "rule", "timestamp_ms", "track_id", "type", "zone"]
        );
    }

    #[test]
    fn an_incident_closed_goes_to_the_websocket_but_not_to_incidents() {
        let raw = serialized(EvidenceEvent::IncidentClosed(IncidentClosed {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            timestamp_ms: 1_234_569_890,
            reason: CloseReason::EntityLost,
        }));
        let routed = route_message(&raw, &one_zone()).expect("es un EvidenceEvent");

        assert!(!routed.store_as_incident, "un cierre no es un incidente nuevo");
        assert_eq!(
            routed.ws_message,
            json!({
                "type": "incident_closed",
                "incident_id": "0192f0c4-7a3b-7c2d-9e1f-0123456789ab",
                "timestamp_ms": 1_234_569_890u64,
                "reason": "entity_lost",
            })
        );
    }

    #[test]
    fn an_unknown_zone_falls_back_to_a_placeholder_name() {
        let zones_path = zones_file("sin_zonas", "zones = []\n");
        let raw = serialized(EvidenceEvent::IncidentOpened(opened(99)));
        let routed = route_message(&raw, &zones_path).expect("es un EvidenceEvent");

        assert_eq!(routed.ws_message["zone"], "zona_99");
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
            assert_eq!(route_message(raw, &one_zone()), None, "{raw}");
        }
    }
}
