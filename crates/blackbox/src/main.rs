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
//! ADR-12). Un mensaje que no es un `common::messages::EvidenceEvent` se firma
//! igual, porque la evidencia se registra y no se descarta, y se avisa una vez
//! por `type`. Un mensaje que no es un objeto, no tiene `type` de texto o ya
//! trae `hmac` se descarta con un aviso.
//!
//! ## La base de incidentes
//!
//! Despues de firmar, cada `EvidenceEvent` se guarda tambien en
//! `data/incidents.db` (ver `db.rs`), que es para consultar. El orden importa:
//! la linea firmada ya esta en disco cuando se toca la base, y un error de la
//! base se registra y no corta la recepcion.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use serde_json::Value;

use blackbox::db::{CloseOutcome, IncidentDb, OpenOutcome};
use blackbox::integrity::hmac_secret;
use blackbox::logger;
use common::messages::EvidenceEvent;

/// Debe coincidir con `vortex::network::BLACKBOX_PUSH_ADDR` (puerto 5559).
/// VORTEX conecta como PUSH a `tcp://localhost:5559`; este lado bindea.
///
/// Solo loopback (ver el encabezado del modulo). El `connect` de VORTEX a
/// `localhost` llega igual: con IPv6 desactivado, que es el valor por defecto
/// de ZeroMQ, `localhost` se resuelve a `127.0.0.1`.
const VORTEX_BLACKBOX_BIND_ADDR: &str = "tcp://127.0.0.1:5559";

const LOG_PATH: &str = "logs/incidents.jsonl";

/// Relativa al directorio de trabajo, igual que `LOG_PATH`.
const DB_PATH: &str = "data/incidents.db";

/// Registro de los `type` que no son un `EvidenceEvent` y ya se avisaron, para
/// emitir un unico aviso por tipo durante toda la vida del proceso: un emisor nuevo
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

static TYPE_WARNINGS: UnknownTypeWarnings = UnknownTypeWarnings::new();

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let secret = hmac_secret();
    let log_path = PathBuf::from(LOG_PATH);

    // Se abre antes del socket: si la base es de otra version o no se puede
    // abrir, BLACKBOX no arranca y lo dice, en lugar de recibir evidencia
    // durante horas sin que nadie note que la base no se llena.
    let db = IncidentDb::open(Path::new(DB_PATH))
        .context("BLACKBOX no arranca: no se pudo abrir la base de incidentes")?;

    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PULL)?;
    socket.bind(VORTEX_BLACKBOX_BIND_ADDR)?;
    tracing::info!(
        addr = VORTEX_BLACKBOX_BIND_ADDR,
        log_path = LOG_PATH,
        db_path = DB_PATH,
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
                if let Err(err) = process_event(&raw_json, &log_path, &secret, &db, &TYPE_WARNINGS)
                {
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

/// Parsea un mensaje crudo, lo agrega al log firmado y, si es un
/// `EvidenceEvent`, lo guarda en la base. Devuelve `Err`, sin escribir nada,
/// si no es JSON o no se puede firmar (ver `logger::append_message`). Un error
/// de la base no es un `Err`: la linea ya quedo firmada y el mensaje no era
/// invalido.
fn process_event(
    raw_json: &str,
    log_path: &Path,
    secret: &[u8],
    db: &IncidentDb,
    unknown_types: &UnknownTypeWarnings,
) -> anyhow::Result<()> {
    let message: Value = serde_json::from_str(raw_json).context("el mensaje no es JSON valido")?;
    logger::append_message(log_path, &message, secret)?;

    match serde_json::from_value::<EvidenceEvent>(message.clone()) {
        Ok(event) => store(db, &event),
        Err(err) => {
            // `append_message` ya comprobo que `type` es un texto.
            let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
            if unknown_types.first_time(kind) {
                tracing::warn!(
                    tipo = kind,
                    error = %err,
                    "se firmo un mensaje que no es un EvidenceEvent de common::messages, \
                     y no se guarda en la base. No se vuelve a avisar por este tipo \
                     hasta reiniciar BLACKBOX"
                );
            }
        }
    }
    Ok(())
}

/// Guarda un evento en la base. No devuelve el error: lo registra, porque la
/// evidencia ya esta en el log y BLACKBOX tiene que seguir recibiendo.
fn store(db: &IncidentDb, event: &EvidenceEvent) {
    match event {
        EvidenceEvent::IncidentOpened(opened) => match db.record_opened(opened) {
            Ok(OpenOutcome::Inserted) => {}
            Ok(OpenOutcome::AlreadyExists) => tracing::warn!(
                incident_id = %opened.incident_id,
                "apertura repetida: la fila del incidente ya existia y no se cambia"
            ),
            Err(err) => tracing::error!(
                incident_id = %opened.incident_id,
                error = %format!("{err:#}"),
                "no se pudo guardar la apertura en la base; la linea firmada si quedo en el log"
            ),
        },
        EvidenceEvent::IncidentClosed(closed) => match db.record_closed(closed) {
            Ok(CloseOutcome::Closed) => {}
            Ok(CloseOutcome::UnknownIncident) => tracing::warn!(
                incident_id = %closed.incident_id,
                "cierre de un incidente que no esta en la base; no se guarda"
            ),
            Ok(CloseOutcome::AlreadyClosed) => tracing::warn!(
                incident_id = %closed.incident_id,
                "cierre repetido: el incidente ya estaba cerrado y la fila no se cambia"
            ),
            Err(err) => tracing::error!(
                incident_id = %closed.incident_id,
                error = %format!("{err:#}"),
                "no se pudo guardar el cierre en la base; la linea firmada si quedo en el log"
            ),
        },
    }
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

    const OPENED: &str = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":1,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
    const CLOSED: &str = r#"{"type":"incident_closed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","timestamp_ms":1700000002000,"reason":"left_zone"}"#;

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_main_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Ruta de log propia de cada test, vacia al empezar.
    fn fresh_log_path(name: &str) -> PathBuf {
        let path = test_dir().join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Base propia de cada test, recien creada.
    fn fresh_db(name: &str) -> (IncidentDb, PathBuf) {
        let path = test_dir().join(name);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        (IncidentDb::open(&path).expect("abrir base"), path)
    }

    /// Las filas de la base, leidas por otra conexion: `incident_id`,
    /// `closed_at_ms` y `close_reason`.
    fn db_rows(path: &Path) -> Vec<(String, Option<i64>, Option<String>)> {
        let conn = rusqlite::Connection::open(path).expect("abrir para leer");
        let mut stmt = conn
            .prepare(
                "SELECT incident_id, closed_at_ms, close_reason FROM incidents \
                 ORDER BY incident_id",
            )
            .expect("preparar");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("leer filas")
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
    fn process_event_signs_the_messages_vortex_emits_and_stores_one_row() {
        let log_path = fresh_log_path("mensajes_de_vortex.jsonl");
        let (db, db_path) = fresh_db("mensajes_de_vortex.db");
        let secret = b"clave-de-test";

        process_event(OPENED, &log_path, secret, &db, &UnknownTypeWarnings::new())
            .expect("apertura valida");
        assert_eq!(
            db_rows(&db_path),
            vec![(
                "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
                None,
                None
            )]
        );

        process_event(CLOSED, &log_path, secret, &db, &UnknownTypeWarnings::new())
            .expect("cierre valido");

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["rule"], "no_helmet_red_emergency");
        assert_eq!(lines[1]["reason"], "left_zone");
        for line in &lines {
            assert!(blackbox::integrity::verify_entry(line, secret).expect("linea bien formada"));
        }
        assert_eq!(
            db_rows(&db_path),
            vec![(
                "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
                Some(1_700_000_002_000),
                Some("left_zone".to_string())
            )]
        );
    }

    #[test]
    fn messages_that_cannot_be_signed_are_rejected_without_writing() {
        let log_path = fresh_log_path("rechazados.jsonl");
        let (db, db_path) = fresh_db("rechazados.db");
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
                &db,
                &UnknownTypeWarnings::new(),
            );
            assert!(result.is_err(), "{raw}");
        }
        assert!(
            !log_path.exists(),
            "ningun mensaje rechazado debe escribir el log"
        );
        assert!(db_rows(&db_path).is_empty());
    }

    #[test]
    fn an_unknown_type_is_signed_warned_once_per_type_and_not_stored() {
        let log_path = fresh_log_path("tipo_nuevo.jsonl");
        let (db, db_path) = fresh_db("tipo_nuevo.db");
        let warnings = UnknownTypeWarnings::new();

        for _ in 0..3 {
            process_event(
                r#"{"type":"heartbeat","ts_ms":1}"#,
                &log_path,
                b"clave-de-test",
                &db,
                &warnings,
            )
            .expect("se firma igual");
        }
        assert_eq!(written_lines(&log_path).len(), 3);
        assert!(
            db_rows(&db_path).is_empty(),
            "un tipo desconocido no toca la base"
        );
        assert!(!warnings.first_time("heartbeat"), "'heartbeat' ya se aviso");
        assert!(
            warnings.first_time("config_changed"),
            "otro tipo tiene su propio aviso"
        );
    }

    #[test]
    fn known_types_do_not_consume_a_warning() {
        let log_path = fresh_log_path("tipos_conocidos.jsonl");
        let (db, _) = fresh_db("tipos_conocidos.db");
        let warnings = UnknownTypeWarnings::new();
        let closed =
            r#"{"type":"incident_closed","incident_id":"x","timestamp_ms":1,"reason":"left_zone"}"#;

        process_event(closed, &log_path, b"clave-de-test", &db, &warnings).expect("cierre valido");
        assert!(warnings.first_time("incident_closed"));
    }

    #[test]
    fn a_database_that_rejects_writes_does_not_stop_the_signed_line_nor_the_loop() {
        let log_path = fresh_log_path("base_rota.jsonl");
        let (db, db_path) = fresh_db("base_rota.db");
        let secret = b"clave-de-test";

        // Otra conexion le pone a la tabla triggers que hacen fallar todo
        // INSERT y todo UPDATE: la base queda abierta pero no se puede
        // escribir, como si estuviera en solo lectura o el disco estuviera
        // lleno.
        rusqlite::Connection::open(&db_path)
            .expect("abrir otra conexion")
            .execute_batch(
                "CREATE TRIGGER no_insert BEFORE INSERT ON incidents
                     BEGIN SELECT RAISE(FAIL, 'escritura forzada a fallar'); END;
                 CREATE TRIGGER no_update BEFORE UPDATE ON incidents
                     BEGIN SELECT RAISE(FAIL, 'escritura forzada a fallar'); END;",
            )
            .expect("crear triggers");

        let warnings = UnknownTypeWarnings::new();
        process_event(OPENED, &log_path, secret, &db, &warnings)
            .expect("un error de la base no es un mensaje invalido");
        process_event(CLOSED, &log_path, secret, &db, &warnings)
            .expect("y el siguiente mensaje tambien se procesa");

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 2, "las dos lineas firmadas quedaron en el log");
        for line in &lines {
            assert!(blackbox::integrity::verify_entry(line, secret).expect("linea bien formada"));
        }
        assert!(
            db_rows(&db_path).is_empty(),
            "la escritura en la base fallo"
        );
    }
}
