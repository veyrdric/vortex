//! BLACKBOX — logger forense de VORTEX.
//!
//! Recibe mensajes de evidencia de VORTEX por ZeroMQ y los persiste en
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
//! ## Que se firma
//!
//! Cada mensaje es un objeto JSON con un campo `type` (ADR-14, seccion 2):
//! hoy `incident_opened` e `incident_closed`. BLACKBOX firma el objeto
//! completo tal como llega, sin interpretar sus campos (enmienda del 05-11 de
//! ADR-12). Un `type` que no esta en `KNOWN_TYPES` se firma igual, porque la
//! evidencia se registra y no se descarta, y se avisa una vez por tipo. Un
//! mensaje que no es un objeto, no tiene `type` de texto o ya trae `hmac` se
//! descarta con un aviso.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use serde_json::Value;

use blackbox::integrity::hmac_secret;
use blackbox::logger;

/// Debe coincidir con `vortex::network::BLACKBOX_PUSH_ADDR` (puerto 5559).
/// VORTEX conecta como PUSH a `tcp://localhost:5559`; este lado bindea.
///
/// Solo loopback (ver el encabezado del modulo). El `connect` de VORTEX a
/// `localhost` llega igual: con IPv6 desactivado, que es el valor por defecto
/// de ZeroMQ, `localhost` se resuelve a `127.0.0.1`.
const VORTEX_BLACKBOX_BIND_ADDR: &str = "tcp://127.0.0.1:5559";

const LOG_PATH: &str = "logs/incidents.jsonl";

/// Tipos de mensaje que emite VORTEX hoy: las variantes de
/// `common::messages::EvidenceEvent`. BLACKBOX no depende de `common`, asi
/// que la lista se repite aca; solo decide si corresponde avisar, no que se
/// firma. ADR-14 suma `heartbeat` (VORTEX-49) y `config_changed` (VORTEX-50).
const KNOWN_TYPES: [&str; 2] = ["incident_opened", "incident_closed"];

/// Registro de los `type` fuera de `KNOWN_TYPES` que ya se avisaron, para emitir un
/// unico aviso por tipo durante toda la vida del proceso: un emisor nuevo
/// puede mandar ese tipo en cada mensaje, y un aviso por mensaje ocultaria el
/// resto del log de BLACKBOX.
struct UnknownTypeWarnings {
    warned: Mutex<BTreeSet<String>>,
}

impl UnknownTypeWarnings {
    const fn new() -> Self {
        Self {
            warned: Mutex::new(BTreeSet::new()),
        }
    }

    /// Devuelve `true` solo la primera vez que se registra `kind`.
    fn first_time(&self, kind: &str) -> bool {
        // El lock solo queda envenenado si un hilo hizo panic mientras lo
        // tenia tomado. El conjunto sigue siendo valido en ese caso, asi que
        // se recupera y se sigue usando en lugar de detener el logger.
        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
        warned.insert(kind.to_string())
    }
}

static UNKNOWN_TYPES: UnknownTypeWarnings = UnknownTypeWarnings::new();

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let secret = hmac_secret();
    let log_path = PathBuf::from(LOG_PATH);

    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PULL)?;
    socket.bind(VORTEX_BLACKBOX_BIND_ADDR)?;
    tracing::info!(
        addr = VORTEX_BLACKBOX_BIND_ADDR,
        log_path = LOG_PATH,
        "BLACKBOX escuchando"
    );

    // Reintentos con backoff en vez de morir ante un error de ZeroMQ
    // (EINTR, una reconexion momentanea): un logger forense que se cae en
    // silencio mientras VORTEX sigue emitiendo evidencia es peor que uno que
    // tarda un poco en recuperarse. `consecutive_failures` solo cuenta
    // errores del socket, no mensajes invalidos (esos se descartan y se sigue
    // leyendo).
    let mut consecutive_failures: u32 = 0;

    loop {
        match socket.recv_string(0) {
            Ok(Ok(raw_json)) => {
                consecutive_failures = 0;
                if let Err(err) = process_event(&raw_json, &log_path, &secret, &UNKNOWN_TYPES) {
                    tracing::warn!(error = %format!("{err:#}"), "mensaje invalido, se descarta");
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

/// Parsea un mensaje crudo y lo agrega al log firmado. Devuelve `Err`, sin
/// escribir nada, si no es JSON o no se puede firmar (ver
/// `logger::append_message`).
fn process_event(
    raw_json: &str,
    log_path: &Path,
    secret: &[u8],
    unknown_types: &UnknownTypeWarnings,
) -> anyhow::Result<()> {
    let message: Value = serde_json::from_str(raw_json).context("el mensaje no es JSON valido")?;
    logger::append_message(log_path, &message, secret)?;

    if let Some(kind) = message.get("type").and_then(Value::as_str)
        && !KNOWN_TYPES.contains(&kind)
        && unknown_types.first_time(kind)
    {
        tracing::warn!(
            tipo = kind,
            "se firmo un mensaje de un tipo que BLACKBOX no conoce. \
             No se vuelve a avisar por este tipo hasta reiniciar BLACKBOX"
        );
    }
    Ok(())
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

    /// Ruta de log propia de cada test, vacia al empezar.
    fn fresh_log_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    fn written_lines(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .expect("leer log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("JSON valido"))
            .collect()
    }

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
    fn process_event_signs_the_messages_vortex_emits() {
        let log_path = fresh_log_path("mensajes_de_vortex.jsonl");
        let secret = b"clave-de-test";
        let opened = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":1,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
        let closed = r#"{"type":"incident_closed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","timestamp_ms":1700000002000,"reason":"left_zone"}"#;

        process_event(opened, &log_path, secret, &UnknownTypeWarnings::new())
            .expect("apertura valida");
        process_event(closed, &log_path, secret, &UnknownTypeWarnings::new())
            .expect("cierre valido");

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["rule"], "no_helmet_red_emergency");
        assert_eq!(lines[1]["reason"], "left_zone");
        for line in &lines {
            assert!(blackbox::integrity::verify_entry(line, secret).expect("linea bien formada"));
        }
    }

    #[test]
    fn messages_that_cannot_be_signed_are_rejected_without_writing() {
        let log_path = fresh_log_path("rechazados.jsonl");
        for raw in [
            "esto no es JSON",
            "[1,2,3]",
            r#"{"track_id":7,"zone_id":1,"command":"emergency_stop","timestamp_ms":1}"#,
            r#"{"type":5}"#,
            r#"{"type":"incident_opened","hmac":"puesto por el emisor"}"#,
        ] {
            let result = process_event(
                raw,
                &log_path,
                b"clave-de-test",
                &UnknownTypeWarnings::new(),
            );
            assert!(result.is_err(), "{raw}");
        }
        assert!(
            !log_path.exists(),
            "ningun mensaje rechazado debe escribir el log"
        );
    }

    #[test]
    fn an_unknown_type_is_signed_and_warned_once_per_type() {
        let log_path = fresh_log_path("tipo_nuevo.jsonl");
        let warnings = UnknownTypeWarnings::new();

        for _ in 0..3 {
            process_event(
                r#"{"type":"heartbeat","ts_ms":1}"#,
                &log_path,
                b"clave-de-test",
                &warnings,
            )
            .expect("se firma igual");
        }
        assert_eq!(written_lines(&log_path).len(), 3);
        assert!(!warnings.first_time("heartbeat"), "'heartbeat' ya se aviso");
        assert!(
            warnings.first_time("config_changed"),
            "otro tipo tiene su propio aviso"
        );
    }

    #[test]
    fn known_types_do_not_consume_a_warning() {
        let log_path = fresh_log_path("tipos_conocidos.jsonl");
        let warnings = UnknownTypeWarnings::new();
        let closed =
            r#"{"type":"incident_closed","incident_id":"x","timestamp_ms":1,"reason":"left_zone"}"#;

        process_event(closed, &log_path, b"clave-de-test", &warnings).expect("cierre valido");
        assert!(warnings.first_time("incident_closed"));
    }
}
