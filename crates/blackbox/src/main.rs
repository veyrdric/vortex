//! BLACKBOX — logger forense de VORTEX.
//!
//! Recibe mensajes de evidencia de VORTEX por ZeroMQ y los persiste en
//! `logs/incidents.jsonl`, cada linea firmada con HMAC-SHA256 (ver
//! `integrity.rs`) para poder probar despues que el log no fue alterado.
//!
//! La clave sale de un archivo propio de la instalacion: el que diga
//! `BLACKBOX_SECRET_FILE`, o `secrets/blackbox.secret`. BLACKBOX no arranca
//! (no abre la base ni el socket, y sale con codigo 1) si el archivo falta,
//! si otros usuarios pueden leerlo, si la clave tiene menos de 32 bytes, o si
//! no verifica la ultima linea del log que ya existe (ver `startup_secret`).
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
//! hoy `incident_opened`, `incident_closed` y `engine_started`. BLACKBOX firma el objeto
//! completo tal como llega, sin interpretar sus campos (enmienda del 05-11 de
//! ADR-12). Un mensaje que no es un `common::messages::EvidenceEvent` se firma
//! igual, porque la evidencia se registra y no se descarta. Despues se avisa
//! segun el caso:
//!
//! - un `type` que `EvidenceEvent` no tiene: un `warn` por tipo, una sola vez;
//! - un `type` de `EvidenceEvent` con el resto mal formado: un `error` por
//!   mensaje, porque es una fila que falta en la base.
//!
//! Un mensaje que no es un objeto, no tiene `type` de texto o ya trae `hmac`
//! se descarta con un aviso, sin escribir nada.
//!
//! ## La base de incidentes
//!
//! Despues de firmar, cada `EvidenceEvent` se guarda tambien en
//! `data/incidents.db` (ver `db.rs`), que es para consultar. El orden importa:
//! la linea firmada ya esta en disco cuando se toca la base, y un error de la
//! base se registra y no corta la recepcion. Si la base no abre al arrancar,
//! BLACKBOX sigue sin base (ver `open_database`).
//!
//! ## Cuando VORTEX vuelve a arrancar
//!
//! Los incidentes viven en la memoria de VORTEX: si se cae con uno abierto,
//! su `incident_closed` no llega nunca. Al arrancar, VORTEX manda
//! `engine_started` como primer mensaje. BLACKBOX lo firma y cierra cada
//! incidente que sigue abierto en la base con un `incident_closed` propio,
//! motivo `engine_restarted` y la hora del `engine_started`. Ese cierre se
//! firma en el log antes de tocar la base, igual que uno de VORTEX (ver
//! `close_orphans`).

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use serde::de::value::MapDeserializer;
use serde_json::Value;

use blackbox::db::{CloseOutcome, IncidentDb, OpenOutcome, OtherSchemaVersion};
use blackbox::integrity::read_secret_file;
use blackbox::logger::{self, LastLine};
use common::messages::{CloseReason, EngineStarted, EvidenceEvent, IncidentClosed};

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

/// Variable de entorno con la ruta del archivo del secreto.
const SECRET_FILE_ENV: &str = "BLACKBOX_SECRET_FILE";

/// Ruta del secreto si `SECRET_FILE_ENV` no esta definida. Relativa al
/// directorio de trabajo, igual que `LOG_PATH` y `DB_PATH`.
const INSTALLED_SECRET_PATH: &str = "secrets/blackbox.secret";

/// Registro de los `type` que `EvidenceEvent` no tiene y ya se avisaron, para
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

    let log_path = PathBuf::from(LOG_PATH);
    let secret_path = std::env::var_os(SECRET_FILE_ENV)
        .map_or_else(|| PathBuf::from(INSTALLED_SECRET_PATH), PathBuf::from);

    // Antes que nada: sin una clave valida no se crea `logs/` ni `data/`, ni
    // se ocupa el puerto. `process::exit` y no `return Err`, porque `main`
    // imprimiria el error una segunda vez, fuera de `tracing`.
    let Some(secret) = signing_secret(&secret_path, &log_path) else {
        std::process::exit(1);
    };

    let db = open_database(Path::new(DB_PATH))?;

    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PULL)?;
    socket.bind(VORTEX_BLACKBOX_BIND_ADDR)?;
    tracing::info!(
        addr = VORTEX_BLACKBOX_BIND_ADDR,
        log_path = LOG_PATH,
        db_path = DB_PATH,
        con_base = db.is_some(),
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
                if let Err(err) =
                    process_event(&raw_json, &log_path, &secret, db.as_ref(), &TYPE_WARNINGS)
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

/// La clave de firma, o `None` despues de registrar por que BLACKBOX no
/// arranca. Los errores de `startup_secret` nunca llevan el contenido del
/// archivo del secreto, asi que se registran enteros.
fn signing_secret(secret_path: &Path, log_path: &Path) -> Option<Vec<u8>> {
    match startup_secret(secret_path, log_path) {
        Ok(secret) => Some(secret),
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "BLACKBOX no arranca");
            None
        }
    }
}

/// Lee la clave de `secret_path` y comprueba que coincide con el log que ya
/// existe en `log_path`. Un log que no existe o esta vacio se empieza con esta
/// clave.
///
/// Si la ultima linea no verifica, BLACKBOX no arranca: seguir escribiendo
/// dejaria el log con firmas de dos claves, o de dos formatos, y la
/// verificacion fallaria sin que nadie lo haya alterado.
fn startup_secret(secret_path: &Path, log_path: &Path) -> anyhow::Result<Vec<u8>> {
    let secret = read_secret_file(secret_path)?;
    let log = log_path.display();
    let way_out = format!(
        "Hay dos salidas: usar el secreto de esta instalacion (el archivo que diga \
         {SECRET_FILE_ENV}, o {INSTALLED_SECRET_PATH} si no esta definida), o, si el log \
         es de otro secreto o de otro formato, archivarlo antes de arrancar, por ejemplo \
         con `mv {log} {log}.archivado-AAAAMMDD`"
    );
    match logger::check_last_line(log_path, &secret)? {
        LastLine::Missing | LastLine::Empty | LastLine::Matches => Ok(secret),
        LastLine::OtherSecret => anyhow::bail!(
            "la ultima linea de {log} no verifica con el secreto de {}: el log se firmo \
             con otro secreto, o esa linea se altero. {way_out}",
            secret_path.display()
        ),
        LastLine::OtherFormat => anyhow::bail!(
            "la ultima linea de {log} no es del formato actual del log, asi que no se \
             puede saber con que secreto se firmo. {way_out}"
        ),
    }
}

/// Abre la base al arrancar. Devuelve `Ok(None)` si BLACKBOX tiene que
/// arrancar sin base.
///
/// Solo una base de otra version del esquema impide arrancar: es un error de
/// instalacion, se arregla con el binario o la base que corresponden, y
/// escribir en ella mezclaria filas de dos formatos. Cualquier otro error
/// (archivo corrupto, que no es SQLite, `data/` sin permisos) no puede costar
/// la evidencia: el log firmado es la evidencia y la base es para consultar
/// (enmienda del 05-11 de ADR-12), asi que BLACKBOX sigue firmando sin base y
/// lo dice una vez, al arrancar. El archivo que no abrio no se toca.
fn open_database(path: &Path) -> anyhow::Result<Option<IncidentDb>> {
    match IncidentDb::open(path) {
        Ok(db) => Ok(Some(db)),
        Err(err) if err.downcast_ref::<OtherSchemaVersion>().is_some() => {
            Err(err.context("BLACKBOX no arranca: la base de incidentes es de otra version"))
        }
        Err(err) => {
            tracing::error!(
                db_path = %path.display(),
                error = %format!("{err:#}"),
                "no se pudo abrir la base de incidentes: BLACKBOX arranca sin base y no se \
                 va a guardar nada en la base hasta reiniciarlo. El log firmado se escribe \
                 igual"
            );
            Ok(None)
        }
    }
}

/// Parsea un mensaje crudo, lo agrega al log firmado y, si es un
/// `EvidenceEvent` y hay base, lo guarda en la base. Devuelve `Err`, sin
/// escribir nada, si no es JSON o no se puede firmar (ver
/// `logger::append_message`). Un error de la base no es un `Err`: la linea ya
/// quedo firmada y el mensaje no era invalido.
fn process_event(
    raw_json: &str,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
    unknown_types: &UnknownTypeWarnings,
) -> anyhow::Result<()> {
    let message: Value = serde_json::from_str(raw_json).context("el mensaje no es JSON valido")?;
    logger::append_message(log_path, &message, secret)?;

    match classify(&message) {
        Signed::Event(EvidenceEvent::EngineStarted(started)) => {
            close_orphans(&started, log_path, secret, db, unknown_types);
        }
        Signed::Event(event) => {
            // Sin base ya se aviso al arrancar; repetirlo en cada mensaje no
            // agrega nada.
            if let Some(db) = db {
                store(db, &event);
            }
        }
        Signed::UnknownType(kind) => {
            if unknown_types.first_time(&kind) {
                tracing::warn!(
                    tipo = %kind,
                    "se firmo un mensaje de un tipo que common::messages::EvidenceEvent \
                     no tiene, y no se guarda en la base. No se vuelve a avisar por este \
                     tipo hasta reiniciar BLACKBOX"
                );
            }
        }
        Signed::MalformedEvent {
            kind,
            incident_id,
            error,
        } => tracing::error!(
            tipo = %kind,
            incident_id = incident_id.as_deref().unwrap_or("(no trae)"),
            error = %error,
            "se firmo un mensaje de evidencia que no coincide con common::messages: \
             falta su fila en la base"
        ),
    }
    Ok(())
}

/// Que es un mensaje que ya quedo firmado, visto desde la base.
#[derive(Debug)]
enum Signed {
    /// Se guarda en la base.
    Event(EvidenceEvent),
    /// Un `type` que `EvidenceEvent` no tiene, por ejemplo de un emisor mas
    /// nuevo que este BLACKBOX. No le corresponde ninguna fila.
    UnknownType(String),
    /// Un `type` de `EvidenceEvent` cuyo resto no coincide con el contrato: le
    /// corresponde una fila que no se puede escribir.
    MalformedEvent {
        kind: String,
        incident_id: Option<String>,
        error: serde_json::Error,
    },
}

fn classify(message: &Value) -> Signed {
    let error = match serde_json::from_value::<EvidenceEvent>(message.clone()) {
        Ok(event) => return Signed::Event(event),
        Err(error) => error,
    };
    // `append_message` ya comprobo que `type` es un texto.
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !is_evidence_type(&kind) {
        return Signed::UnknownType(kind);
    }
    let incident_id = message
        .get("incident_id")
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_string));
    Signed::MalformedEvent {
        kind,
        incident_id,
        error,
    }
}

/// `true` si `kind` es el `type` de alguna variante de `EvidenceEvent`.
///
/// Los nombres de los tipos estan solo en `common::messages`, en el enum. En
/// vez de repetirlos aca, se le pide a serde que lea un objeto que trae solo
/// `{"type": kind}`: serde llama a `unknown_variant` unicamente cuando el
/// `type` no es de ninguna variante. Si lo es, falla despues, por los campos
/// que faltan, y eso no importa. Una variante nueva en `common` queda
/// reconocida sin tocar BLACKBOX.
fn is_evidence_type(kind: &str) -> bool {
    let only_type = MapDeserializer::<_, TagProbe>::new(std::iter::once(("type", kind)));
    !matches!(
        EvidenceEvent::deserialize(only_type),
        Err(TagProbe::UnknownType)
    )
}

/// Error de serde para `is_evidence_type`: solo distingue si el `type` fue
/// rechazado.
#[derive(Debug)]
enum TagProbe {
    UnknownType,
    Other,
}

impl fmt::Display for TagProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TagProbe::UnknownType => "type desconocido",
            TagProbe::Other => "otro error",
        })
    }
}

impl std::error::Error for TagProbe {}

impl serde::de::Error for TagProbe {
    fn custom<T: fmt::Display>(_msg: T) -> Self {
        TagProbe::Other
    }

    fn unknown_variant(_variant: &str, _expected: &'static [&'static str]) -> Self {
        TagProbe::UnknownType
    }
}

/// VORTEX volvio a arrancar: los incidentes que siguen abiertos en la base
/// quedaron huerfanos, porque el VORTEX que los abrio se cayo y sus cierres no
/// van a llegar. Cada uno se cierra con `engine_restarted` y la hora del
/// `engine_started` (ADR-14, seccion 4 bis).
///
/// El cierre va por `process_event`, el mismo camino que un `incident_closed`
/// de VORTEX: primero se firma en el log y despues se guarda en la base. Asi
/// el cierre queda en la evidencia, y no solo en la base. Un segundo
/// `engine_started` ya no encuentra nada abierto y no escribe ningun cierre.
///
/// Sin base, BLACKBOX no tiene de donde saber cuales quedaron abiertos: el
/// `engine_started` ya quedo firmado, y se avisa que no se cierra nada.
fn close_orphans(
    started: &EngineStarted,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
    unknown_types: &UnknownTypeWarnings,
) {
    let Some(db) = db else {
        tracing::warn!(
            "VORTEX volvio a arrancar, pero BLACKBOX no tiene base: no puede saber que \
             incidentes quedaron abiertos y no cierra ninguno"
        );
        return;
    };
    let open = match db.open_incident_ids() {
        Ok(open) => open,
        Err(err) => {
            tracing::error!(
                error = %format!("{err:#}"),
                "VORTEX volvio a arrancar, pero no se pudieron buscar los incidentes \
                 abiertos en la base: quedan sin cerrar"
            );
            return;
        }
    };

    let mut closed_count: usize = 0;
    for incident_id in open {
        let closed = EvidenceEvent::IncidentClosed(IncidentClosed {
            incident_id: incident_id.clone(),
            timestamp_ms: started.timestamp_ms,
            reason: CloseReason::EngineRestarted,
        });
        let result = serde_json::to_string(&closed)
            .context("no se pudo serializar el cierre")
            .and_then(|raw| process_event(&raw, log_path, secret, Some(db), unknown_types));
        match result {
            Ok(()) => closed_count += 1,
            Err(err) => tracing::error!(
                %incident_id,
                error = %format!("{err:#}"),
                "no se pudo firmar el cierre de un incidente que quedo abierto: sigue \
                 abierto en la base"
            ),
        }
    }
    tracing::info!(
        cerrados = closed_count,
        "VORTEX arranco: se cerraron los incidentes que habian quedado abiertos"
    );
}

/// Guarda un evento en la base. No devuelve el error: lo registra, porque la
/// evidencia ya esta en el log y BLACKBOX tiene que seguir recibiendo.
fn store(db: &IncidentDb, event: &EvidenceEvent) {
    match event {
        // No tiene fila propia: cierra las de otros (ver `close_orphans`).
        EvidenceEvent::EngineStarted(_) => {}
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
    use std::sync::Arc;

    const OPENED: &str = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":1,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
    const CLOSED: &str = r#"{"type":"incident_closed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","timestamp_ms":1700000002000,"reason":"left_zone"}"#;
    const STARTED: &str = r#"{"type":"engine_started","timestamp_ms":1700000100000}"#;
    const STARTED_MS: i64 = 1_700_000_100_000;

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

    /// Lo que se escribe con `tracing` mientras corre `f`, en este hilo.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("buffer").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
            type Writer = Buffer;
            fn make_writer(&'a self) -> Buffer {
                self.clone()
            }
        }

        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, f);
        let logs = String::from_utf8(buffer.0.lock().expect("buffer").clone()).expect("UTF-8");
        (result, logs)
    }

    /// Las lineas de `logs` de un nivel (`ERROR`, `WARN`) que contienen `text`.
    fn log_lines(logs: &str, level: &str, text: &str) -> usize {
        logs.lines()
            .filter(|l| l.contains(level) && l.contains(text))
            .count()
    }

    const HEX_64: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const OTHER_HEX_64: &str = "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752";

    /// Archivo de secreto con permisos `0600`, propio de cada test.
    fn secret_file(name: &str, contents: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = test_dir().join(name);
        std::fs::write(&path, contents).expect("escribir secreto");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("fijar permisos");
        path
    }

    #[test]
    fn blackbox_starts_without_a_log_or_with_an_empty_one() {
        let secret_path = secret_file("arranque_sin_log.secret", &format!("{HEX_64}\n"));
        let log_path = fresh_log_path("arranque_sin_log.jsonl");

        let secret = startup_secret(&secret_path, &log_path).expect("no hay log");
        assert_eq!(secret, HEX_64.as_bytes());

        std::fs::write(&log_path, "").expect("log vacio");
        startup_secret(&secret_path, &log_path).expect("log vacio");
    }

    #[test]
    fn blackbox_starts_when_the_last_line_was_signed_with_the_same_secret() {
        let secret_path = secret_file("arranque_mismo.secret", &format!("{HEX_64}\n"));
        let log_path = fresh_log_path("arranque_mismo.jsonl");
        let message: Value = serde_json::from_str(OPENED).expect("JSON valido");
        logger::append_message(&log_path, &message, HEX_64.as_bytes()).expect("escribir");

        startup_secret(&secret_path, &log_path).expect("mismo secreto");
    }

    #[test]
    fn blackbox_does_not_start_when_the_last_line_was_signed_with_another_secret() {
        let secret_path = secret_file("arranque_otro.secret", &format!("{HEX_64}\n"));
        let log_path = fresh_log_path("arranque_otro.jsonl");
        let message: Value = serde_json::from_str(OPENED).expect("JSON valido");
        logger::append_message(&log_path, &message, OTHER_HEX_64.as_bytes()).expect("escribir");

        let err = match startup_secret(&secret_path, &log_path) {
            Ok(_) => panic!("otro secreto no puede arrancar"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("otro secreto"), "{err}");
        assert!(err.contains("BLACKBOX_SECRET_FILE"), "{err}");
        assert!(err.contains("mv "), "{err}");
    }

    #[test]
    fn blackbox_does_not_start_when_the_last_line_is_of_another_format() {
        let secret_path = secret_file("arranque_formato.secret", &format!("{HEX_64}\n"));
        let log_path = fresh_log_path("arranque_formato.jsonl");
        std::fs::write(
            &log_path,
            r#"{"action":"emergency_stop","camera_id":"cam_industrial_01","class":"no_helmet","hmac":"fd8e25a0765ba97ea6b34619537934f6109af09edac50642d6ffdf183f7de2ce","rule":"no_helmet_red_emergency","timestamp_ns":1793886410209000000,"track_id":1,"zone_id":3}"#,
        )
        .expect("escribir linea de VORTEX-30");

        let err = match startup_secret(&secret_path, &log_path) {
            Ok(_) => panic!("otro formato no puede arrancar"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("formato"), "{err}");
        assert!(err.contains("mv "), "{err}");
    }

    #[test]
    fn without_a_valid_secret_blackbox_logs_why_and_never_the_value() {
        // Sin palabras ni numeros que puedan aparecer en el mensaje.
        let short = "Qz9#Wv2!Xq";
        let secret_path = secret_file("arranque_corto.secret", &format!("{short}\n"));
        let log_path = fresh_log_path("arranque_corto.jsonl");

        let (secret, logs) = capture_logs(|| signing_secret(&secret_path, &log_path));

        assert!(secret.is_none());
        assert_eq!(
            log_lines(&logs, "ERROR", "BLACKBOX no arranca"),
            1,
            "{logs}"
        );
        assert!(logs.contains("openssl rand -hex 32"), "{logs}");
        for piece in short.as_bytes().windows(4) {
            let piece = std::str::from_utf8(piece).expect("secreto ASCII");
            assert!(!logs.contains(piece), "'{piece}' aparece en: {logs}");
        }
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

        process_event(
            OPENED,
            &log_path,
            secret,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
        .expect("apertura valida");
        assert_eq!(
            db_rows(&db_path),
            vec![(
                "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
                None,
                None
            )]
        );

        process_event(
            CLOSED,
            &log_path,
            secret,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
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
                Some(&db),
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

        let ((), logs) = capture_logs(|| {
            for _ in 0..3 {
                process_event(
                    r#"{"type":"heartbeat","ts_ms":1}"#,
                    &log_path,
                    b"clave-de-test",
                    Some(&db),
                    &warnings,
                )
                .expect("se firma igual");
            }
        });
        assert_eq!(written_lines(&log_path).len(), 3);
        assert_eq!(log_lines(&logs, "WARN", "heartbeat"), 1, "{logs}");
        assert_eq!(log_lines(&logs, "ERROR", ""), 0, "{logs}");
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

        process_event(closed, &log_path, b"clave-de-test", Some(&db), &warnings)
            .expect("cierre valido");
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
        process_event(OPENED, &log_path, secret, Some(&db), &warnings)
            .expect("un error de la base no es un mensaje invalido");
        process_event(CLOSED, &log_path, secret, Some(&db), &warnings)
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

    #[test]
    fn a_signed_line_goes_before_the_row_so_a_rejected_message_writes_neither() {
        let log_path = fresh_log_path("orden_linea_fila.jsonl");
        let (db, db_path) = fresh_db("orden_linea_fila.db");
        // Una apertura completa y valida como `EvidenceEvent`, pero con `hmac`:
        // el log la rechaza. Si la base se escribiera antes que el log, la fila
        // quedaria sin su linea firmada.
        let mut message: Value = serde_json::from_str(OPENED).expect("JSON valido");
        message["hmac"] = Value::String("puesto por el emisor".to_string());
        assert!(
            serde_json::from_value::<EvidenceEvent>(message.clone()).is_ok(),
            "el mensaje tiene que ser un EvidenceEvent valido para que el test sirva"
        );

        let result = process_event(
            &message.to_string(),
            &log_path,
            b"clave-de-test",
            Some(&db),
            &UnknownTypeWarnings::new(),
        );

        assert!(result.is_err(), "el log rechaza un mensaje con hmac");
        assert!(!log_path.exists(), "no hay linea");
        assert!(db_rows(&db_path).is_empty(), "y tampoco fila");
    }

    #[test]
    fn a_file_that_is_not_sqlite_lets_blackbox_start_without_database_and_keep_signing() {
        let db_path = test_dir().join("no_es_sqlite.db");
        let content = "esto es un archivo de texto, no una base SQLite\n".repeat(100);
        std::fs::write(&db_path, &content).expect("escribir archivo");
        assert!(
            IncidentDb::open(&db_path).is_err(),
            "el archivo tiene que fallar al abrirse para que el test sirva"
        );

        let (opened, logs) = capture_logs(|| open_database(&db_path));

        let db = opened.expect("un archivo que no es SQLite no impide arrancar");
        assert!(db.is_none(), "BLACKBOX queda sin base");
        assert_eq!(
            log_lines(&logs, "ERROR", "no se va a guardar nada en la base"),
            1,
            "{logs}"
        );
        assert_eq!(
            std::fs::read_to_string(&db_path).expect("leer archivo"),
            content,
            "el archivo que no abrio no se toca"
        );

        let log_path = fresh_log_path("sin_base.jsonl");
        let secret = b"clave-de-test";
        let warnings = UnknownTypeWarnings::new();
        process_event(OPENED, &log_path, secret, db.as_ref(), &warnings).expect("apertura");
        process_event(CLOSED, &log_path, secret, db.as_ref(), &warnings).expect("cierre");
        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert!(blackbox::integrity::verify_entry(line, secret).expect("linea bien formada"));
        }
    }

    #[test]
    fn a_database_of_another_schema_version_stops_blackbox_from_starting() {
        let db_path = test_dir().join("otra_version.db");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
        rusqlite::Connection::open(&db_path)
            .expect("crear")
            .pragma_update(None, "user_version", 2)
            .expect("fijar version");

        let err = match open_database(&db_path) {
            Ok(_) => panic!("una base version 2 tiene que impedir arrancar"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("no arranca"), "{err}");
        assert!(err.contains("version 2"), "{err}");
    }

    #[test]
    fn the_evidence_types_are_the_ones_of_common_messages() {
        let samples = [OPENED, CLOSED, STARTED];
        for raw in samples {
            let event: EvidenceEvent = serde_json::from_str(raw).expect("EvidenceEvent");
            let tag = serde_json::to_value(&event).expect("serializa")["type"].clone();
            let tag = tag.as_str().expect("type de texto");
            assert!(is_evidence_type(tag), "{tag}");
        }
        for unknown in ["heartbeat", "config_changed", "", "Incident_Opened"] {
            assert!(!is_evidence_type(unknown), "{unknown}");
        }
    }

    #[test]
    fn a_malformed_evidence_message_is_signed_and_reported_as_an_error_every_time() {
        let log_path = fresh_log_path("mal_formado.jsonl");
        let (db, db_path) = fresh_db("mal_formado.db");
        let warnings = UnknownTypeWarnings::new();
        // Una apertura sin `camera_id` ni el resto de los campos, y un cierre
        // con un motivo que no existe y sin `incident_id`.
        let opened = r#"{"type":"incident_opened","incident_id":"inc-roto","track_id":7}"#;
        let closed = r#"{"type":"incident_closed","timestamp_ms":1,"reason":"se_fue"}"#;

        let ((), logs) = capture_logs(|| {
            for raw in [opened, opened, opened, closed, closed] {
                process_event(raw, &log_path, b"clave-de-test", Some(&db), &warnings)
                    .expect("se firma igual");
            }
        });

        assert_eq!(
            written_lines(&log_path).len(),
            5,
            "las cinco lineas se firman"
        );
        assert!(db_rows(&db_path).is_empty());
        assert_eq!(log_lines(&logs, "ERROR", "inc-roto"), 3, "{logs}");
        assert_eq!(log_lines(&logs, "ERROR", "(no trae)"), 2, "{logs}");
        assert_eq!(log_lines(&logs, "WARN", ""), 0, "{logs}");
        assert!(
            warnings.first_time("incident_opened") && warnings.first_time("incident_closed"),
            "un mensaje mal formado no gasta el aviso de los tipos desconocidos"
        );
    }

    /// Un `incident_opened` de `incident_id` y hora dados.
    fn opened_message(incident_id: &str, timestamp_ms: u64) -> String {
        format!(
            r#"{{"type":"incident_opened","incident_id":"{incident_id}","track_id":7,"zone_id":3,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":{timestamp_ms}}}"#
        )
    }

    /// Log y base con tres incidentes: `inc-a` e `inc-b` abiertos, e `inc-c`
    /// cerrado por VORTEX con `left_zone`.
    fn two_open_and_one_closed(name: &str) -> (PathBuf, IncidentDb, PathBuf) {
        let log_path = fresh_log_path(&format!("{name}.jsonl"));
        let (db, db_path) = fresh_db(&format!("{name}.db"));
        let closed_c = r#"{"type":"incident_closed","incident_id":"inc-c","timestamp_ms":1700000003000,"reason":"left_zone"}"#;
        for raw in [
            opened_message("inc-a", 1_700_000_000_000),
            opened_message("inc-b", 1_700_000_001_000),
            opened_message("inc-c", 1_700_000_002_000),
            closed_c.to_string(),
        ] {
            process_event(
                &raw,
                &log_path,
                SECRET,
                Some(&db),
                &UnknownTypeWarnings::new(),
            )
            .expect("mensaje valido");
        }
        (log_path, db, db_path)
    }

    const SECRET: &[u8] = b"clave-de-test";

    #[test]
    fn engine_started_closes_the_open_incidents_in_the_database_with_its_time() {
        let (log_path, db, db_path) = two_open_and_one_closed("arranque_cierra_base");

        process_event(
            STARTED,
            &log_path,
            SECRET,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
        .expect("engine_started valido");

        assert_eq!(
            db_rows(&db_path),
            vec![
                (
                    "inc-a".to_string(),
                    Some(STARTED_MS),
                    Some("engine_restarted".to_string())
                ),
                (
                    "inc-b".to_string(),
                    Some(STARTED_MS),
                    Some("engine_restarted".to_string())
                ),
                (
                    "inc-c".to_string(),
                    Some(1_700_000_003_000),
                    Some("left_zone".to_string())
                ),
            ],
            "los dos abiertos se cierran y el cerrado no cambia"
        );
    }

    #[test]
    fn engine_started_and_the_closes_it_causes_are_signed_in_order() {
        let (log_path, db, _) = two_open_and_one_closed("arranque_cierra_log");

        process_event(
            STARTED,
            &log_path,
            SECRET,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
        .expect("engine_started valido");

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 7, "cuatro de antes, el arranque y dos cierres");
        assert_eq!(lines[4]["type"], "engine_started");
        assert_eq!(lines[4]["timestamp_ms"], STARTED_MS);
        for (line, incident_id) in lines[5..].iter().zip(["inc-a", "inc-b"]) {
            assert_eq!(line["type"], "incident_closed");
            assert_eq!(line["incident_id"], incident_id);
            assert_eq!(line["timestamp_ms"], STARTED_MS);
            assert_eq!(line["reason"], "engine_restarted");
        }
        let path = log_path.to_str().expect("ruta UTF-8");
        assert!(
            logger::verify_log_integrity(path, SECRET).expect("log legible"),
            "todas las lineas verifican con el secreto"
        );
    }

    #[test]
    fn a_second_engine_started_writes_no_new_close() {
        let (log_path, db, db_path) = two_open_and_one_closed("arranque_dos_veces");
        process_event(
            STARTED,
            &log_path,
            SECRET,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
        .expect("primer engine_started");
        let rows_after_first = db_rows(&db_path);

        let second = r#"{"type":"engine_started","timestamp_ms":1700000200000}"#;
        process_event(
            second,
            &log_path,
            SECRET,
            Some(&db),
            &UnknownTypeWarnings::new(),
        )
        .expect("segundo engine_started");

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 8, "solo se agrega el segundo engine_started");
        assert_eq!(lines[7]["type"], "engine_started");
        assert_eq!(
            lines
                .iter()
                .filter(|l| l["reason"] == "engine_restarted")
                .count(),
            2
        );
        assert_eq!(db_rows(&db_path), rows_after_first);
    }

    #[test]
    fn without_a_database_engine_started_is_signed_and_warns_that_nothing_is_closed() {
        let log_path = fresh_log_path("arranque_sin_base.jsonl");

        let ((), logs) = capture_logs(|| {
            process_event(
                STARTED,
                &log_path,
                SECRET,
                None,
                &UnknownTypeWarnings::new(),
            )
            .expect("se firma igual");
        });

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "engine_started");
        assert_eq!(log_lines(&logs, "WARN", "no tiene base"), 1, "{logs}");
    }
}
