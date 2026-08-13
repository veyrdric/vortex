//! Hilo receptor de eventos de VORTEX.
//!
//! VORTEX (`crates/vortex/src/network.rs`) usa un socket PUSH que se
//! CONECTA a `PULSE_PUSH_ADDR` ("tcp://localhost:5558"). Un PUSH solo se
//! empareja con un PULL — nunca con un SUB — asi que este receptor bindea
//! un PULL en el mismo puerto, no un SUB (el ticket original decia "SUB",
//! pero eso no podria recibir nada de un peer PUSH; ver discusion de la
//! sesion). Si en el futuro VORTEX migra a PUB (broadcast a N suscriptores
//! reales), este modulo deberia migrar a SUB en conjunto.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::state::AppState;
use crate::zones::zone_nombre_by_id;

/// Debe coincidir con `vortex::network::PULSE_PUSH_ADDR` (puerto 5558).
/// VORTEX conecta como PUSH a `tcp://localhost:5558`; este lado bindea.
/// Solo recibe alertas (`{"track_id","zone_id","command","timestamp_ms"}`).
pub const VORTEX_EVENTS_BIND_ADDR: &str = "tcp://*:5558";

/// Debe coincidir con `vortex::network::TELEMETRY_PUSH_ADDR` (puerto 5560).
/// Canal SEPARADO del de alertas a proposito: el mensaje de telemetria
/// `{"type":"frame",...}` se publica a 30fps y no tiene track_id/zone_id/
/// command. Si compartiera el socket de alertas, `traducir_evento` lo
/// interpretaria como una alerta rota (fallback a track_id=0,
/// action="desconocido") 30 veces por segundo, saturando /incidents y el
/// WebSocket del dashboard con basura.
pub const VORTEX_TELEMETRY_BIND_ADDR: &str = "tcp://*:5560";

/// Traduce el JSON crudo que emite `vortex::pipeline::build_event_json`
/// (`{"track_id", "zone_id", "command", "timestamp_ms"}`) al formato de
/// mensaje de WebSocket pedido por el dashboard:
/// `{"type": "alert", "track_id", "zone" (nombre), "action", "timestamp_ms"}`.
///
/// Decision deliberada: los campos ausentes o del tipo incorrecto usan
/// fallback (`track_id=0`, `action="desconocido"`, `zone_id=0`) en vez de
/// devolver `Option`/`Result` y descartar el evento. VORTEX es la unica
/// fuente de este socket (no es input de un usuario ni de la red externa),
/// asi que un JSON incompleto aca indicaria un bug real en el emisor —
/// preferimos mostrarlo igual en el dashboard con un valor evidentemente
/// "sospechoso" (track_id=0 nunca lo asigna ByteTrack) antes que perder la
/// alerta en silencio. Este comportamiento esta cubierto por los tests de
/// abajo, no es un descuido.
fn traducir_evento(raw: &Value, zones_path: &Path) -> Value {
    let track_id = raw.get("track_id").and_then(Value::as_u64).unwrap_or(0);
    let zone_id = raw.get("zone_id").and_then(Value::as_u64).unwrap_or(0) as u32;
    let action = raw.get("command").and_then(Value::as_str).unwrap_or("desconocido").to_string();
    let timestamp_ms = raw.get("timestamp_ms").and_then(Value::as_u64).unwrap_or(0);
    let zone_nombre = zone_nombre_by_id(zones_path, zone_id).unwrap_or_else(|| format!("zona_{zone_id}"));

    json!({
        "type": "alert",
        "track_id": track_id,
        "zone": zone_nombre,
        "action": action,
        "timestamp_ms": timestamp_ms,
    })
}

/// Bindea el PULL en un hilo OS dedicado (el socket de `zmq` es sincronico)
/// y por cada evento recibido: lo traduce, lo publica al broadcast de
/// WebSocket y lo guarda en el ring buffer de incidentes.
pub fn spawn(bind_addr: String, zones_path: PathBuf, ws_tx: broadcast::Sender<String>, state: AppState) {
    run_pull_loop(bind_addr, "eventos", move |raw_json| match serde_json::from_str::<Value>(&raw_json) {
        Ok(raw) => {
            let evento = traducir_evento(&raw, &zones_path);
            let evento_str = evento.to_string();

            // Nadie conectado al WebSocket ahora: no es un error, solo "sin
            // suscriptores" (broadcast::Sender::send falla si el canal no
            // tiene receptores vivos).
            let _ = ws_tx.send(evento_str);
            state.push_incident(evento);
        }
        Err(err) => {
            tracing::warn!(%err, "evento de VORTEX con JSON invalido, se descarta");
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
    use std::fs;
    use std::time::Duration;

    #[test]
    fn backoff_grows_exponentially_and_caps_at_5_seconds() {
        assert_eq!(backoff(1), Duration::from_millis(100));
        assert_eq!(backoff(2), Duration::from_millis(200));
        assert_eq!(backoff(3), Duration::from_millis(400));
        assert_eq!(backoff(20), Duration::from_millis(5_000));
    }

    #[test]
    fn traducir_evento_resolves_zone_name_and_reshapes_fields() {
        let dir = std::env::temp_dir().join(format!("pulse_zmq_receiver_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let zones_path = dir.join("zones.toml");
        fs::write(
            &zones_path,
            r#"
                [[zonas]]
                id = 1
                nombre = "Zona Paletizadora A"
                riesgo = "rojo"
                tiempo_limite_ms = 500
                poligono = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
            "#,
        )
        .expect("escribir zones.toml de test");

        let raw = json!({
            "track_id": 7,
            "zone_id": 1,
            "command": "emergency_stop",
            "timestamp_ms": 1234567890,
        });

        let traducido = traducir_evento(&raw, &zones_path);

        assert_eq!(traducido["type"], "alert");
        assert_eq!(traducido["track_id"], 7);
        assert_eq!(traducido["zone"], "Zona Paletizadora A");
        assert_eq!(traducido["action"], "emergency_stop");
        assert_eq!(traducido["timestamp_ms"], 1234567890);
    }

    #[test]
    fn traducir_evento_falls_back_to_placeholder_name_for_unknown_zone() {
        let dir = std::env::temp_dir().join(format!("pulse_zmq_receiver_test_unknown_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let zones_path = dir.join("zones.toml");
        fs::write(&zones_path, "zonas = []\n").expect("escribir zones.toml vacio");

        let raw = json!({"track_id": 1, "zone_id": 99, "command": "warning", "timestamp_ms": 1});
        let traducido = traducir_evento(&raw, &zones_path);

        assert_eq!(traducido["zone"], "zona_99");
    }

    #[test]
    fn traducir_evento_uses_intentional_fallbacks_for_incomplete_json() {
        let dir = std::env::temp_dir().join(format!("pulse_zmq_receiver_test_incompleto_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let zones_path = dir.join("zones.toml");
        fs::write(&zones_path, "zonas = []\n").expect("escribir zones.toml vacio");

        // JSON vacio: ningun campo esperado esta presente.
        let traducido = traducir_evento(&json!({}), &zones_path);

        assert_eq!(traducido["type"], "alert");
        assert_eq!(traducido["track_id"], 0, "track_id=0 es el fallback intencional: ByteTrack nunca lo asigna");
        assert_eq!(traducido["action"], "desconocido");
        assert_eq!(traducido["zone"], "zona_0");
        assert_eq!(traducido["timestamp_ms"], 0);
    }
}
