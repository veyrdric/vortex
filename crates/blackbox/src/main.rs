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
//! El PULL escucha solo en `127.0.0.1`. Todos los procesos corren en la
//! misma MiniPC, asi que ningun equipo de afuera necesita este puerto, y
//! escuchando en todas las interfaces cualquiera en la red podria mandar
//! alertas que BLACKBOX firmaria como autenticas (ADR-13, hallazgo 1).
//!
//! ## Campos `camera_id`, `class` y `rule`
//!
//! El evento de alerta de VORTEX trae la camara, la clase EPP y la regla que
//! autorizo el comando (ADR-12), y los tres entran en la firma. Si alguno
//! falta, la entrada se firma con `"desconocido"` en ese campo en lugar de
//! descartarse: un campo faltante indica un emisor desactualizado o con un
//! bug, y la alerta igual tiene que quedar en el log forense. La primera vez
//! que falta cada campo se emite un `tracing::warn!` (ver
//! `MissingFieldWarnings`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use blackbox::integrity::hmac_secret;
use blackbox::logger::{self, LogEntry};

/// Debe coincidir con `vortex::network::BLACKBOX_PUSH_ADDR` (puerto 5559).
/// VORTEX conecta como PUSH a `tcp://localhost:5559`; este lado bindea.
///
/// Solo loopback (ver el encabezado del modulo). El `connect` de VORTEX a
/// `localhost` llega igual: con IPv6 desactivado, que es el valor por defecto
/// de ZeroMQ, `localhost` se resuelve a `127.0.0.1`.
const VORTEX_BLACKBOX_BIND_ADDR: &str = "tcp://127.0.0.1:5559";

const LOG_PATH: &str = "logs/incidents.jsonl";

/// Valor que se firma cuando un campo de texto del evento falta o no es un
/// string.
const UNKNOWN: &str = "desconocido";

/// Registro de los campos del evento que ya llegaron faltantes. Permite emitir
/// un unico aviso por campo durante toda la vida del proceso.
///
/// El aviso es unico porque hoy VORTEX emite una alerta por cuadro mientras
/// dura la condicion, unas 15 por segundo y por camara: un aviso por mensaje
/// ocultaria el resto del log de BLACKBOX. VORTEX-44 reemplaza esa rafaga por
/// incidentes con apertura y cierre (ADR-14), lo que baja el volumen de
/// mensajes; el aviso por campo sigue alcanzando, porque lo que informa es
/// que el emisor esta desactualizado, no cuantas veces ocurrio.
struct MissingFieldWarnings {
    warned: Mutex<BTreeSet<&'static str>>,
}

impl MissingFieldWarnings {
    const fn new() -> Self {
        Self {
            warned: Mutex::new(BTreeSet::new()),
        }
    }

    /// Devuelve `true` solo la primera vez que se registra `field`.
    fn first_time(&self, field: &'static str) -> bool {
        // El lock solo queda envenenado si un hilo hizo panic mientras lo
        // tenia tomado. El conjunto sigue siendo valido en ese caso, asi que
        // se recupera y se sigue usando en lugar de detener el logger.
        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
        warned.insert(field)
    }
}

static MISSING_FIELDS: MissingFieldWarnings = MissingFieldWarnings::new();

/// Lee un campo de texto del evento, o `UNKNOWN` si falta o no es string.
fn text_field(raw: &Value, field: &'static str, warnings: &MissingFieldWarnings) -> String {
    match raw.get(field).and_then(Value::as_str) {
        Some(value) => value.to_string(),
        None => {
            if warnings.first_time(field) {
                tracing::warn!(
                    campo = field,
                    "el evento de VORTEX llego sin este campo: se firma \"desconocido\". \
                     No se vuelve a avisar por este campo hasta reiniciar BLACKBOX"
                );
            }
            UNKNOWN.to_string()
        }
    }
}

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
                if let Err(err) = process_event(&raw_json, &log_path, &secret, &MISSING_FIELDS) {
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
fn process_event(
    raw_json: &str,
    log_path: &Path,
    secret: &[u8],
    warnings: &MissingFieldWarnings,
) -> anyhow::Result<()> {
    let raw: Value = serde_json::from_str(raw_json)?;

    let timestamp_ms = raw.get("timestamp_ms").and_then(Value::as_u64).unwrap_or(0);
    let track_id = raw.get("track_id").and_then(Value::as_u64).unwrap_or(0);
    let zone_id = raw.get("zone_id").and_then(Value::as_u64).unwrap_or(0);
    let action = text_field(&raw, "command", warnings);
    let camera_id = text_field(&raw, "camera_id", warnings);
    let class = text_field(&raw, "class", warnings);
    let rule = text_field(&raw, "rule", warnings);

    let entry = LogEntry {
        // VORTEX mide en milisegundos; el formato de log pide nanosegundos.
        // Multiplicar no agrega precision real, solo re-expresa la unidad.
        timestamp_ns: timestamp_ms.saturating_mul(1_000_000),
        track_id,
        zone_id,
        camera_id,
        class,
        rule,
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
    fn the_vortex_socket_binds_only_on_loopback() {
        assert!(
            VORTEX_BLACKBOX_BIND_ADDR.starts_with("tcp://127.0.0.1:"),
            "BLACKBOX no debe escuchar fuera de la MiniPC: {VORTEX_BLACKBOX_BIND_ADDR}"
        );
    }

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

        let raw_json = r#"{"track_id":7,"zone_id":1,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
        process_event(raw_json, &log_path, secret, &MissingFieldWarnings::new()).expect("evento valido");

        let contenido = std::fs::read_to_string(&log_path).expect("leer log");
        let entry: Value = serde_json::from_str(contenido.lines().next().expect("una linea")).expect("JSON valido");

        assert_eq!(entry["track_id"], 7);
        assert_eq!(entry["zone_id"], 1);
        assert_eq!(entry["action"], "emergency_stop");
        assert_eq!(entry["timestamp_ns"], 1_700_000_000_000u64 * 1_000_000);
        assert_eq!(entry["camera_id"], "cam_industrial_01");
        assert_eq!(entry["class"], "no_helmet");
        assert_eq!(entry["rule"], "no_helmet_red_emergency");
        assert!(blackbox::integrity::verify_entry(&entry, secret).expect("entrada bien formada"));
    }

    #[test]
    fn process_event_falls_back_to_unknown_when_new_fields_are_missing() {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_fallback_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("incidents.jsonl");

        // Evento con el formato anterior a ADR-12: se registra igual, con
        // "desconocido" en los campos que faltan.
        let raw_json = r#"{"track_id":7,"zone_id":1,"command":"emergency_stop","timestamp_ms":1700000000000}"#;
        process_event(raw_json, &log_path, b"clave-de-test", &MissingFieldWarnings::new()).expect("evento valido");

        let contenido = std::fs::read_to_string(&log_path).expect("leer log");
        let entry: Value = serde_json::from_str(contenido.lines().next().expect("una linea")).expect("JSON valido");

        assert_eq!(entry["camera_id"], "desconocido");
        assert_eq!(entry["class"], "desconocido");
        assert_eq!(entry["rule"], "desconocido");
    }

    #[test]
    fn a_missing_field_is_warned_once_per_field_not_once_per_message() {
        let warnings = MissingFieldWarnings::new();
        let incompleto = serde_json::json!({"command": "emergency_stop"});

        // Muchas alertas seguidas sin `rule`: solo la primera dispara el aviso.
        for _ in 0..15 {
            assert_eq!(text_field(&incompleto, "rule", &warnings), UNKNOWN);
        }
        assert!(!warnings.first_time("rule"), "'rule' ya se aviso: no debe volver a avisarse");

        // Otro campo faltante tiene su propio aviso.
        assert!(warnings.first_time("camera_id"));

        // Un campo presente no consume el aviso.
        assert_eq!(text_field(&incompleto, "command", &warnings), "emergency_stop");
        assert!(warnings.first_time("command"));
    }

    #[test]
    fn process_event_rejects_invalid_json() {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_invalid_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("incidents.jsonl");

        let result = process_event("esto no es JSON", &log_path, b"clave", &MissingFieldWarnings::new());
        assert!(result.is_err());
    }
}
