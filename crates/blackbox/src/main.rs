//! BLACKBOX — logger forense de VORTEX.
//!
//! Recibe eventos de alerta de VORTEX por ZeroMQ y los persiste en
//! `logs/incidents.jsonl`, cada linea firmada con HMAC-SHA256 (ver
//! `integrity.rs`) para poder probar despues que el log no fue alterado.
//!
//! ## Topologia del socket
//!
//! VORTEX (`crates/vortex/src/network.rs::BLACKBOX_PUSH_ADDR`) emite por un
//! socket **PUSH** que se **conecta** a `tcp://localhost:5559`. Un PUSH solo
//! se empareja con un **PULL** — nunca con un SUB — asi que este receptor
//! bindea un PULL en ese mismo puerto. Misma topologia que usa PULSE para
//! recibir sus propios eventos de VORTEX.
//!
//! ## Campo `class`
//!
//! El mensaje de alerta de VORTEX tiene el shape
//! `{"track_id","zone_id","command","timestamp_ms"}` y todavia no incluye la
//! clase EPP detectada (`no_helmet`, `no_vest`, etc.). Se usa `"desconocido"`
//! como valor por defecto hasta que ese campo se incorpore al payload; se
//! lee de `raw.get("class")` primero para no requerir ningun cambio aca
//! cuando eso ocurra.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use blackbox::integrity::hmac_secret;
use blackbox::logger::{self, LogEntry};

/// Debe coincidir con `vortex::network::BLACKBOX_PUSH_ADDR` (puerto 5559).
/// VORTEX conecta como PUSH a `tcp://localhost:5559`; este lado bindea.
const VORTEX_BLACKBOX_BIND_ADDR: &str = "tcp://*:5559";

const LOG_PATH: &str = "logs/incidents.jsonl";

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let secret = hmac_secret();
    let log_path = PathBuf::from(LOG_PATH);

    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PULL)?;
    socket.bind(VORTEX_BLACKBOX_BIND_ADDR)?;
    tracing::info!(addr = VORTEX_BLACKBOX_BIND_ADDR, log_path = LOG_PATH, "BLACKBOX escuchando");

    // Reintentos con backoff en vez de morir ante un error de ZeroMQ
    // (EINTR, una reconexion momentanea): un logger forense que se cae en
    // silencio mientras VORTEX sigue emitiendo alertas es peor que uno que
    // tarda un poco en recuperarse. `consecutive_failures` solo cuenta
    // errores del socket, no eventos con JSON invalido (esos se descartan
    // y se sigue leyendo).
    let mut consecutive_failures: u32 = 0;

    loop {
        match socket.recv_string(0) {
            Ok(Ok(raw_json)) => {
                consecutive_failures = 0;
                if let Err(err) = process_event(&raw_json, &log_path, &secret) {
                    tracing::warn!(error = %format!("{err:#}"), "evento invalido, se descarta");
                }
            }
            Ok(Err(_)) => {
                consecutive_failures = 0;
                tracing::warn!("mensaje de VORTEX no es UTF-8 valido, se descarta");
            }
            Err(err) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let wait = backoff(consecutive_failures);
                tracing::error!(%err, intento = consecutive_failures, espera_ms = wait.as_millis() as u64, "error recibiendo del socket ZeroMQ, reintentando");
                std::thread::sleep(wait);
            }
        }
    }
}

/// Parsea un evento de alerta crudo y lo agrega al log firmado. Campos
/// ausentes o del tipo incorrecto usan un fallback explicito en vez de
/// abortar: VORTEX es la unica fuente de este socket (no es input externo
/// no confiable), asi que un JSON incompleto indicaria un bug en el emisor,
/// no un ataque — preferimos igual dejar constancia en el log forense (con
/// un valor evidentemente "sospechoso") a perder el evento en silencio.
fn process_event(raw_json: &str, log_path: &Path, secret: &[u8]) -> anyhow::Result<()> {
    let raw: Value = serde_json::from_str(raw_json)?;

    let timestamp_ms = raw.get("timestamp_ms").and_then(Value::as_u64).unwrap_or(0);
    let track_id = raw.get("track_id").and_then(Value::as_u64).unwrap_or(0);
    let zone_id = raw.get("zone_id").and_then(Value::as_u64).unwrap_or(0);
    let action = raw.get("command").and_then(Value::as_str).unwrap_or("desconocido").to_string();
    let class = raw.get("class").and_then(Value::as_str).unwrap_or("desconocido").to_string();

    let entry = LogEntry {
        // VORTEX mide en milisegundos; el formato de log pide nanosegundos.
        // Multiplicar no agrega precision real, solo re-expresa la unidad.
        timestamp_ns: timestamp_ms.saturating_mul(1_000_000),
        track_id,
        zone_id,
        class,
        action,
    };

    logger::append_entry(log_path, &entry, secret)
}

/// Backoff exponencial acotado: 100ms, 200ms, 400ms... hasta un techo de 5s.
/// Mismo criterio que `pulse::zmq_receiver`.
fn backoff(consecutive_failures: u32) -> Duration {
    const BASE_MS: u64 = 100;
    const CAP_MS: u64 = 5_000;
    let exponent = consecutive_failures.saturating_sub(1).min(10);
    let wait_ms = BASE_MS.saturating_mul(1u64 << exponent).min(CAP_MS);
    Duration::from_millis(wait_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_caps_at_5_seconds() {
        assert_eq!(backoff(1), Duration::from_millis(100));
        assert_eq!(backoff(2), Duration::from_millis(200));
        assert_eq!(backoff(3), Duration::from_millis(400));
        assert_eq!(backoff(20), Duration::from_millis(5_000));
    }

    #[test]
    fn process_event_parses_a_real_vortex_alert_message() {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("incidents.jsonl");
        let secret = b"clave-de-test";

        let raw_json = r#"{"track_id":7,"zone_id":1,"command":"emergency_stop","timestamp_ms":1700000000000}"#;
        process_event(raw_json, &log_path, secret).expect("evento valido");

        let contenido = std::fs::read_to_string(&log_path).expect("leer log");
        let entrada: Value = serde_json::from_str(contenido.lines().next().expect("una linea")).expect("JSON valido");

        assert_eq!(entrada["track_id"], 7);
        assert_eq!(entrada["zone_id"], 1);
        assert_eq!(entrada["action"], "emergency_stop");
        assert_eq!(entrada["timestamp_ns"], 1_700_000_000_000u64 * 1_000_000);
        assert_eq!(entrada["class"], "desconocido");
    }

    #[test]
    fn process_event_rejects_invalid_json() {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_invalid_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("incidents.jsonl");

        let result = process_event("esto no es JSON", &log_path, b"clave");
        assert!(result.is_err());
    }
}
