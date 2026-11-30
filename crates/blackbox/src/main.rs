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
//! hoy `incident_opened`, `incident_closed`, `engine_started` y `attention_signed`
//! (este ultimo lo manda PULSE, no VORTEX). BLACKBOX firma el objeto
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
//! ## Datos personales en la atencion
//!
//! Un `attention_signed` lleva `operator_id`, `person_id` y `note` (texto libre
//! del operador). Van al log firmado, que es la evidencia, y a la base, pero
//! **nunca a un `tracing`**: los avisos de BLACKBOX nombran solo el
//! `incident_id`. Por eso un `attention_signed` mal formado se avisa sin el
//! error de serde, que puede citar el valor que no coincidio.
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

use blackbox::clips::{
    self, CLIPS_DIR_ENV, ClipQueue, Cutter, DEFAULT_CLIPS_DIR, Pending, is_own_type,
};
use blackbox::db::{AttentionOutcome, CloseOutcome, IncidentDb, OpenOutcome, OtherSchemaVersion};
use blackbox::integrity::read_secret_file;
use blackbox::logger::{self, LastLine};
use common::evidence_db::DB_PATH;
use common::messages::{CloseReason, EngineStarted, EvidenceEvent, IncidentClosed};
use common::segments::{DEFAULT_SEGMENTS_DIR, SEGMENTS_DIR_ENV};

/// Debe coincidir con `vortex::network::BLACKBOX_PUSH_ADDR` (puerto 5559).
/// VORTEX conecta como PUSH a `tcp://localhost:5559`; este lado bindea.
///
/// Solo loopback (ver el encabezado del modulo). El `connect` de VORTEX a
/// `localhost` llega igual: con IPv6 desactivado, que es el valor por defecto
/// de ZeroMQ, `localhost` se resuelve a `127.0.0.1`.
const VORTEX_BLACKBOX_BIND_ADDR: &str = "tcp://127.0.0.1:5559";

const LOG_PATH: &str = "logs/incidents.jsonl";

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

    let cutter = Cutter::new(
        std::env::var_os(SEGMENTS_DIR_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_SEGMENTS_DIR), PathBuf::from),
        std::env::var_os(CLIPS_DIR_ENV)
            .map_or_else(|| PathBuf::from(DEFAULT_CLIPS_DIR), PathBuf::from),
    );
    // Los cortes que quedaron pendientes cuando BLACKBOX se cayo. Sin base no
    // hay de donde sacarlos y la cola arranca vacia.
    let mut clip_queue = match db.as_ref() {
        Some(db) => ClipQueue::from_database(db, clips::now_ms(), &log_path, &secret),
        None => ClipQueue::new(),
    };

    let ctx = zmq::Context::new();
    let socket = ctx.socket(zmq::PULL)?;
    socket.bind(VORTEX_BLACKBOX_BIND_ADDR)?;
    // Sin timeout el `recv` se bloquearia hasta el proximo mensaje y un corte
    // vencido esperaria a que VORTEX hable. Con 1 s, los cortes se revisan al
    // menos una vez por segundo.
    socket.set_rcvtimeo(RECV_TIMEOUT_MS)?;
    tracing::info!(
        addr = VORTEX_BLACKBOX_BIND_ADDR,
        log_path = LOG_PATH,
        db_path = DB_PATH,
        segments_dir = %cutter.segments_dir.display(),
        clips_dir = %cutter.clips_dir.display(),
        con_base = db.is_some(),
        "BLACKBOX escuchando"
    );

    // Reintentos con backoff en vez de morir ante un error de ZeroMQ
    // (EINTR, una reconexion momentanea): un logger forense que se cae en
    // silencio mientras VORTEX sigue emitiendo evidencia es peor que uno que
    // tarda un poco en recuperarse. `consecutive_failures` solo cuenta
    // errores del socket, no mensajes invalidos (esos se descartan y se sigue
    // leyendo) ni el timeout de lectura (ver `on_socket_error`).
    let mut consecutive_failures: u32 = 0;

    loop {
        match socket.recv_string(0) {
            Ok(Ok(raw_json)) => {
                consecutive_failures = 0;
                if let Err(err) = process_event(
                    &raw_json,
                    &log_path,
                    &secret,
                    db.as_ref(),
                    &TYPE_WARNINGS,
                    &mut clip_queue,
                ) {
                    tracing::warn!(error = %format!("{err:#}"), "mensaje invalido, se descarta");
                }
            }
            Ok(Err(_)) => {
                consecutive_failures = 0;
                tracing::warn!("mensaje de VORTEX no es UTF-8 valido, se descarta");
            }
            Err(err) => {
                if let Some(wait) = on_socket_error(err, &mut consecutive_failures) {
                    std::thread::sleep(wait);
                }
            }
        }
        // Despues de cada mensaje y de cada timeout. El corte corre en este
        // mismo hilo: mientras dura, ZeroMQ encola lo que mande VORTEX.
        clips::process_due(
            &mut clip_queue,
            clips::now_ms(),
            &cutter,
            &log_path,
            &secret,
            db.as_ref(),
        );
    }
}

/// Cuanto espera el `recv` antes de devolver el control al bucle.
const RECV_TIMEOUT_MS: i32 = 1_000;

/// Que hacer con un error de `recv`. Devuelve cuanto esperar antes de
/// reintentar, o `None` si no hay que esperar.
///
/// El timeout de `RECV_TIMEOUT_MS` llega como `EAGAIN`: es el funcionamiento
/// normal de un socket sin mensajes, no una falla. No suma al contador ni
/// dispara la espera creciente, o un BLACKBOX en una instalacion tranquila
/// terminaria esperando 5 s entre lecturas.
fn on_socket_error(err: zmq::Error, consecutive_failures: &mut u32) -> Option<Duration> {
    if err == zmq::Error::EAGAIN {
        return None;
    }
    *consecutive_failures = consecutive_failures.saturating_add(1);
    let wait = backoff(*consecutive_failures);
    tracing::error!(%err, intento = *consecutive_failures, espera_ms = wait.as_millis() as u64, "error recibiendo del socket ZeroMQ, reintentando");
    Some(wait)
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
/// `EvidenceEvent` y hay base, lo guarda en la base. Una apertura entra en la
/// cola de cortes y un cierre la completa (ver `blackbox::clips`). Devuelve `Err`, sin
/// escribir nada, si no es JSON o no se puede firmar (ver
/// `logger::append_message`). Un error de la base no es un `Err`: la linea ya
/// quedo firmada y el mensaje no era invalido.
fn process_event(
    raw_json: &str,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
    unknown_types: &UnknownTypeWarnings,
    clip_queue: &mut ClipQueue,
) -> anyhow::Result<()> {
    let message: Value = serde_json::from_str(raw_json).context("el mensaje no es JSON valido")?;
    // `clip_sealed` y `clip_unavailable` los escribe solo BLACKBOX (ver
    // `blackbox::clips`). Si se firmaran viniendo del socket, un proceso local
    // podria sellar un clip que no existe y la evidencia no lo distinguiria de
    // uno cortado de verdad.
    if let Some(kind) = message.get("type").and_then(Value::as_str)
        && is_own_type(kind)
    {
        anyhow::bail!(
            "el tipo {kind} lo escribe solo BLACKBOX: llego por el socket de VORTEX y no se firma"
        );
    }
    logger::append_message(log_path, &message, secret)?;

    match classify(&message) {
        Signed::Event(EvidenceEvent::EngineStarted(started)) => {
            close_orphans(&started, log_path, secret, db, unknown_types, clip_queue);
        }
        Signed::Event(event) => {
            // Sin base ya se aviso al arrancar; repetirlo en cada mensaje no
            // agrega nada. Una apertura repetida no agrega otro corte: el
            // incidente ya tiene el suyo.
            let first_time = db.is_none_or(|db| store(db, &event));
            match event {
                EvidenceEvent::IncidentOpened(opened) if first_time => clips::enqueue(
                    clip_queue,
                    Pending {
                        incident_id: opened.incident_id,
                        camera_id: opened.camera_id,
                        open_ms: opened.timestamp_ms,
                        close_ms: None,
                    },
                    log_path,
                    secret,
                    db,
                ),
                EvidenceEvent::IncidentClosed(closed) => {
                    clip_queue.set_closed(&closed.incident_id, closed.timestamp_ms);
                }
                _ => {}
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
        // Sin el error de serde: cita el valor que no coincidio, y en una atencion
        // puede ser el `operator_id`, el `person_id` o la nota.
        Signed::MalformedEvent {
            kind,
            incident_id,
            error: _,
        } if kind == ATTENTION_TYPE => tracing::error!(
            tipo = %kind,
            incident_id = incident_id.as_deref().unwrap_or("(no trae)"),
            "se firmo una atencion que no coincide con common::messages: falta su fila en \
             la base"
        ),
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

/// El `type` de la atencion (`common::messages::EvidenceEvent::AttentionSigned`).
const ATTENTION_TYPE: &str = "attention_signed";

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
    // El `incident_id` de una atencion mal formada se cita solo si es un texto:
    // otro tipo de valor no es un id, y no hay por que repetirlo en el log.
    let incident_id = message.get("incident_id").and_then(|id| {
        if kind == ATTENTION_TYPE {
            id.as_str().map(str::to_string)
        } else {
            Some(id.as_str().map_or_else(|| id.to_string(), str::to_string))
        }
    });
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
    clip_queue: &mut ClipQueue,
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
            violations: Vec::new(),
        });
        let result = serde_json::to_string(&closed)
            .context("no se pudo serializar el cierre")
            .and_then(|raw| {
                process_event(&raw, log_path, secret, Some(db), unknown_types, clip_queue)
            });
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
///
/// Devuelve `false` solo para una apertura repetida (la fila ya existia): ese
/// incidente ya tiene, o ya tuvo, su corte de clip.
fn store(db: &IncidentDb, event: &EvidenceEvent) -> bool {
    match event {
        // No tiene fila propia: cierra las de otros (ver `close_orphans`).
        EvidenceEvent::EngineStarted(_) => {}
        EvidenceEvent::IncidentOpened(opened) => match db.record_opened(opened) {
            Ok(OpenOutcome::Inserted) => {}
            Ok(OpenOutcome::AlreadyExists) => {
                tracing::warn!(
                    incident_id = %opened.incident_id,
                    "apertura repetida: la fila del incidente ya existia y no se cambia"
                );
                return false;
            }
            Err(err) => tracing::error!(
                incident_id = %opened.incident_id,
                error = %format!("{err:#}"),
                "no se pudo guardar la apertura en la base; la linea firmada si quedo en el log"
            ),
        },
        // Solo el `incident_id` va al log: el resto es del padron y de la nota
        // del operador (ver el encabezado del modulo).
        EvidenceEvent::AttentionSigned(attention) => match db.record_attention(attention) {
            Ok(AttentionOutcome::Inserted) => {}
            Ok(AttentionOutcome::InsertedWithoutIncident) => tracing::warn!(
                incident_id = %attention.incident_id,
                "atencion de un incidente que no esta en la base: se guarda igual"
            ),
            Ok(AttentionOutcome::AlreadyExists) => tracing::warn!(
                incident_id = %attention.incident_id,
                "atencion repetida: el incidente ya tenia una y la fila no se cambia"
            ),
            Err(err) => tracing::error!(
                incident_id = %attention.incident_id,
                error = %format!("{err:#}"),
                "no se pudo guardar la atencion en la base; la linea firmada si quedo en el log"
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
    true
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
    const ATTENTION: &str = r#"{"type":"attention_signed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","operator_id":"op-01","person_id":"p-17","note":"Se le entrego casco","timestamp_ms":1794500000000}"#;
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
            &mut ClipQueue::new(),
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
            &mut ClipQueue::new(),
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
    fn violations_are_an_event_and_stay_in_the_signed_line() {
        // ADR-16: la apertura y el cierre traen `violations`. Se clasifican
        // como eventos (no como mensajes mal formados) y la linea firmada
        // conserva el campo, cubierto por la firma.
        const OPENED_WITH: &str = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":1,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000,"violations":["no_helmet","no_vest"]}"#;
        const CLOSED_WITH: &str = r#"{"type":"incident_closed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","timestamp_ms":1700000002000,"reason":"left_zone","violations":["no_helmet","no_vest","no_mask"]}"#;

        let opened: Value = serde_json::from_str(OPENED_WITH).expect("JSON");
        match classify(&opened) {
            Signed::Event(EvidenceEvent::IncidentOpened(o)) => {
                assert_eq!(o.violations, vec!["no_helmet", "no_vest"]);
            }
            _ => panic!("la apertura con violations tiene que ser un evento"),
        }
        let closed: Value = serde_json::from_str(CLOSED_WITH).expect("JSON");
        assert!(matches!(
            classify(&closed),
            Signed::Event(EvidenceEvent::IncidentClosed(_))
        ));

        let log_path = fresh_log_path("con_violations.jsonl");
        let (db, db_path) = fresh_db("con_violations.db");
        let secret = b"clave-de-test";
        for raw in [OPENED_WITH, CLOSED_WITH] {
            process_event(
                raw,
                &log_path,
                secret,
                Some(&db),
                &UnknownTypeWarnings::new(),
                &mut ClipQueue::new(),
            )
            .expect("mensaje valido");
        }

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["violations"],
            serde_json::json!(["no_helmet", "no_vest"])
        );
        assert_eq!(
            lines[1]["violations"],
            serde_json::json!(["no_helmet", "no_vest", "no_mask"])
        );
        for line in &lines {
            assert!(blackbox::integrity::verify_entry(line, secret).expect("linea bien formada"));
        }
        assert_eq!(db_rows(&db_path).len(), 1, "la base guarda el incidente");

        // La firma cubre el campo: si alguien lo cambia, la linea no verifica.
        let mut tampered = lines[0].clone();
        tampered["violations"] = serde_json::json!(["no_vest"]);
        assert!(
            !blackbox::integrity::verify_entry(&tampered, secret).expect("linea bien formada"),
            "cambiar violations rompe la firma"
        );
    }

    #[test]
    fn a_line_from_before_violations_still_parses_and_verifies() {
        // `OPENED` y `CLOSED` son el formato de antes de VORTEX-91.
        for raw in [OPENED, CLOSED] {
            let message: Value = serde_json::from_str(raw).expect("JSON");
            assert!(matches!(classify(&message), Signed::Event(_)), "{raw}");
        }
        let log_path = fresh_log_path("sin_violations.jsonl");
        let secret = b"clave-de-test";
        for raw in [OPENED, CLOSED] {
            process_event(
                raw,
                &log_path,
                secret,
                None,
                &UnknownTypeWarnings::new(),
                &mut ClipQueue::new(),
            )
            .expect("mensaje valido");
        }
        for line in written_lines(&log_path) {
            assert!(line.get("violations").is_none());
            assert!(blackbox::integrity::verify_entry(&line, secret).expect("linea bien formada"));
        }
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
                &mut ClipQueue::new(),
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
                    &mut ClipQueue::new(),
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

        process_event(
            closed,
            &log_path,
            b"clave-de-test",
            Some(&db),
            &warnings,
            &mut ClipQueue::new(),
        )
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
        process_event(
            OPENED,
            &log_path,
            secret,
            Some(&db),
            &warnings,
            &mut ClipQueue::new(),
        )
        .expect("un error de la base no es un mensaje invalido");
        process_event(
            CLOSED,
            &log_path,
            secret,
            Some(&db),
            &warnings,
            &mut ClipQueue::new(),
        )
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
            &mut ClipQueue::new(),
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
        process_event(
            OPENED,
            &log_path,
            secret,
            db.as_ref(),
            &warnings,
            &mut ClipQueue::new(),
        )
        .expect("apertura");
        process_event(
            CLOSED,
            &log_path,
            secret,
            db.as_ref(),
            &warnings,
            &mut ClipQueue::new(),
        )
        .expect("cierre");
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
            .pragma_update(None, "user_version", 4)
            .expect("fijar version");

        let err = match open_database(&db_path) {
            Ok(_) => panic!("una base version 4 tiene que impedir arrancar"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("no arranca"), "{err}");
        assert!(err.contains("version 4"), "{err}");
    }

    #[test]
    fn the_evidence_types_are_the_ones_of_common_messages() {
        let samples = [OPENED, CLOSED, STARTED, ATTENTION];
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
                process_event(
                    raw,
                    &log_path,
                    b"clave-de-test",
                    Some(&db),
                    &warnings,
                    &mut ClipQueue::new(),
                )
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

    type AttentionRow = (String, String, Option<String>, Option<String>, i64);

    /// Las filas de `attentions`, leidas por otra conexion.
    fn attention_db_rows(path: &Path) -> Vec<AttentionRow> {
        let conn = rusqlite::Connection::open(path).expect("abrir para leer");
        let mut stmt = conn
            .prepare(
                "SELECT incident_id, operator_id, person_id, note, signed_at_ms \
                 FROM attentions ORDER BY incident_id",
            )
            .expect("preparar");
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("consultar")
        .collect::<rusqlite::Result<_>>()
        .expect("leer filas")
    }

    fn process(raw: &str, log_path: &Path, db: &IncidentDb) -> anyhow::Result<()> {
        process_event(
            raw,
            log_path,
            b"clave-de-test",
            Some(db),
            &UnknownTypeWarnings::new(),
            &mut ClipQueue::new(),
        )
    }

    #[test]
    fn the_attention_type_constant_is_the_tag_of_common_messages() {
        let event: EvidenceEvent = serde_json::from_str(ATTENTION).expect("EvidenceEvent");
        assert_eq!(
            serde_json::to_value(&event).expect("serializa")["type"],
            ATTENTION_TYPE
        );
    }

    #[test]
    fn a_valid_attention_is_signed_and_stored_and_a_repeated_one_is_signed_but_changes_nothing() {
        let log_path = fresh_log_path("atencion.jsonl");
        let (db, db_path) = fresh_db("atencion.db");
        process(OPENED, &log_path, &db).expect("apertura");

        process(ATTENTION, &log_path, &db).expect("atencion");
        let first_rows = attention_db_rows(&db_path);
        assert_eq!(
            first_rows,
            vec![(
                "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
                "op-01".to_string(),
                Some("p-17".to_string()),
                Some("Se le entrego casco".to_string()),
                1_794_500_000_000
            )]
        );

        let other = ATTENTION
            .replace("op-01", "op-02")
            .replace("p-17", "p-99")
            .replace("1794500000000", "1794500009999");
        process(&other, &log_path, &db).expect("atencion repetida");

        assert_eq!(attention_db_rows(&db_path), first_rows, "vale la primera");
        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 3, "las dos atenciones quedaron firmadas");
        for line in &lines {
            assert!(
                blackbox::integrity::verify_entry(line, b"clave-de-test").expect("bien formada")
            );
        }
        assert_eq!(lines[1]["type"], "attention_signed");
        assert_eq!(lines[1]["operator_id"], "op-01");
        assert_eq!(lines[2]["operator_id"], "op-02");
    }

    #[test]
    fn an_attention_without_person_or_note_stores_nulls() {
        let log_path = fresh_log_path("atencion_null.jsonl");
        let (db, db_path) = fresh_db("atencion_null.db");
        let raw = r#"{"type":"attention_signed","incident_id":"inc-n","operator_id":"op-01","person_id":null,"note":null,"timestamp_ms":5}"#;

        process(raw, &log_path, &db).expect("atencion");

        assert_eq!(
            attention_db_rows(&db_path),
            vec![("inc-n".to_string(), "op-01".to_string(), None, None, 5)]
        );
    }

    #[test]
    fn an_attention_of_an_unknown_incident_is_stored_with_one_warning() {
        let log_path = fresh_log_path("atencion_huerfana.jsonl");
        let (db, db_path) = fresh_db("atencion_huerfana.db");

        let (result, logs) = capture_logs(|| process(ATTENTION, &log_path, &db));

        result.expect("atencion");
        assert_eq!(attention_db_rows(&db_path).len(), 1);
        assert_eq!(log_lines(&logs, "WARN", "0192f0c4-7a3b"), 1, "{logs}");
        assert_eq!(log_lines(&logs, "ERROR", ""), 0, "{logs}");
    }

    #[test]
    fn a_malformed_attention_is_signed_without_a_row_and_reported_as_an_error() {
        let log_path = fresh_log_path("atencion_rota.jsonl");
        let (db, db_path) = fresh_db("atencion_rota.db");
        // Sin `operator_id` y con la hora de otro tipo.
        let missing = r#"{"type":"attention_signed","incident_id":"inc-roto","timestamp_ms":5}"#;
        let wrong_type = r#"{"type":"attention_signed","incident_id":"inc-roto-2","operator_id":"op-01","person_id":null,"note":null,"timestamp_ms":"ayer"}"#;

        let (result, logs) = capture_logs(|| {
            process(missing, &log_path, &db)?;
            process(wrong_type, &log_path, &db)
        });

        result.expect("se firman igual");
        assert_eq!(written_lines(&log_path).len(), 2);
        assert!(attention_db_rows(&db_path).is_empty());
        assert_eq!(log_lines(&logs, "ERROR", "inc-roto"), 2, "{logs}");
    }

    #[test]
    fn a_database_that_rejects_an_attention_keeps_the_signed_line() {
        let log_path = fresh_log_path("atencion_base_rota.jsonl");
        let (db, db_path) = fresh_db("atencion_base_rota.db");
        rusqlite::Connection::open(&db_path)
            .expect("abrir otra conexion")
            .execute_batch(
                "CREATE TRIGGER no_insert BEFORE INSERT ON attentions
                     BEGIN SELECT RAISE(FAIL, 'escritura forzada a fallar'); END;",
            )
            .expect("crear trigger");

        let (result, logs) = capture_logs(|| process(ATTENTION, &log_path, &db));

        result.expect("un error de la base no es un mensaje invalido");
        assert_eq!(written_lines(&log_path).len(), 1);
        assert!(attention_db_rows(&db_path).is_empty());
        assert_eq!(log_lines(&logs, "ERROR", "0192f0c4-7a3b"), 1, "{logs}");
    }

    #[test]
    fn no_tracing_line_shows_the_operator_the_person_or_the_note() {
        let log_path = fresh_log_path("atencion_marcas.jsonl");
        let (db, db_path) = fresh_db("atencion_marcas.db");
        let marked = |incident_id: &str, timestamp: &str| {
            format!(
                r#"{{"type":"attention_signed","incident_id":"{incident_id}","operator_id":"OP_MARCA","person_id":"PERSONA_MARCA","note":"NOTA_MARCA","timestamp_ms":{timestamp}}}"#
            )
        };
        let valid = marked("inc-m", "1794500000000");
        let known_incident = marked("inc-m", "1794500000001");
        // Un tipo equivocado en cada campo: el error de serde cita el valor.
        let bad_time = marked("inc-m2", r#""NOTA_MARCA""#);
        let bad_operator = r#"{"type":"attention_signed","incident_id":"inc-m3","operator_id":{"x":"OP_MARCA"},"person_id":"PERSONA_MARCA","note":"NOTA_MARCA","timestamp_ms":1}"#;
        let bad_person = r#"{"type":"attention_signed","incident_id":"inc-m4","operator_id":"OP_MARCA","person_id":["PERSONA_MARCA"],"note":"NOTA_MARCA","timestamp_ms":1}"#;
        let bad_note = r#"{"type":"attention_signed","incident_id":"inc-m5","operator_id":"OP_MARCA","person_id":"PERSONA_MARCA","note":{"n":"NOTA_MARCA"},"timestamp_ms":1}"#;
        let bad_id = r#"{"type":"attention_signed","incident_id":{"x":"OP_MARCA"},"operator_id":"OP_MARCA","person_id":"PERSONA_MARCA","note":"NOTA_MARCA","timestamp_ms":1}"#;
        let missing_field = r#"{"type":"attention_signed","incident_id":"inc-m6","person_id":"PERSONA_MARCA","note":"NOTA_MARCA","timestamp_ms":1}"#;

        let (result, logs) = capture_logs(|| {
            for raw in [
                &valid,
                &known_incident,
                &bad_time,
                bad_operator,
                bad_person,
                bad_note,
                bad_id,
                missing_field,
            ] {
                process(raw, &log_path, &db)?;
            }
            Ok::<(), anyhow::Error>(())
        });
        result.expect("todas se firman");

        // Ademas de las advertencias de arriba, una base que rechaza la fila.
        rusqlite::Connection::open(&db_path)
            .expect("abrir otra conexion")
            .execute_batch(
                "CREATE TRIGGER no_insert BEFORE INSERT ON attentions
                     BEGIN SELECT RAISE(FAIL, 'escritura forzada a fallar'); END;",
            )
            .expect("crear trigger");
        let (result, logs_rejected) =
            capture_logs(|| process(&marked("inc-m7", "1794500000002"), &log_path, &db));
        result.expect("firmada");

        assert!(
            logs.contains("inc-m"),
            "el test tiene que producir avisos: {logs}"
        );
        assert!(logs_rejected.contains("ERROR"), "{logs_rejected}");
        for mark in ["OP_MARCA", "PERSONA_MARCA", "NOTA_MARCA"] {
            assert!(!logs.contains(mark), "{mark} en el log:\n{logs}");
            assert!(
                !logs_rejected.contains(mark),
                "{mark} en el log:\n{logs_rejected}"
            );
        }
        assert_eq!(written_lines(&log_path).len(), 9, "todas quedaron firmadas");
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
                &mut ClipQueue::new(),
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
            &mut ClipQueue::new(),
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
            &mut ClipQueue::new(),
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
            &mut ClipQueue::new(),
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
            &mut ClipQueue::new(),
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
                &mut ClipQueue::new(),
            )
            .expect("se firma igual");
        });

        let lines = written_lines(&log_path);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "engine_started");
        assert_eq!(log_lines(&logs, "WARN", "no tiene base"), 1, "{logs}");
    }

    // --- Clips --------------------------------------------------------------

    use blackbox::clips::{self, ClipQueue, Cutter, Pending};

    /// La apertura de los tests de clips. La ventana de un cierre a +2 s es
    /// de `T - 15 s` a `T + 17 s`.
    const T: u64 = 1_700_000_000_000;
    const CLIP_INCIDENT: &str = "0192f0c4-7a3b-7c2d-9e1f-0123456789ab";

    /// `AAAAMMDDTHHMMSS.ts` de una hora en milisegundos desde 1970 (UTC).
    fn segment_name(ms: u64) -> String {
        let secs = ms / 1_000;
        let days = i64::try_from(secs / 86_400).expect("dias");
        let rest = secs % 86_400;
        // `civil_from_days` de Howard Hinnant.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        format!(
            "{year:04}{month:02}{day:02}T{:02}{:02}{:02}.ts",
            rest / 3_600,
            (rest / 60) % 60,
            rest % 60
        )
    }

    #[test]
    fn segment_name_matches_the_recorder_pattern() {
        let ms = 1_794_410_859_000;
        assert_eq!(segment_name(ms), "20261111T152739.ts");
        assert_eq!(common::segments::segment_time_ms(&segment_name(T)), Some(T));
    }

    /// Directorio propio de un test, vacio.
    fn fresh_dir(name: &str) -> PathBuf {
        let dir = test_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("crear directorio");
        dir
    }

    /// Segmentos de 4 s de `camera`, de `from_ms` a `to_ms`, con contenido
    /// falso: los tests de este grupo cortan con `fake_ffmpeg`.
    fn write_segments(root: &Path, camera: &str, from_ms: u64, to_ms: u64) {
        let dir = root.join(camera);
        std::fs::create_dir_all(&dir).expect("crear segmentos");
        let mut ms = from_ms;
        while ms <= to_ms {
            std::fs::write(dir.join(segment_name(ms)), b"segmento").expect("segmento");
            ms += 4_000;
        }
    }

    /// Un `ffmpeg` falso: escribe "clip falso" en el ultimo argumento, que es
    /// la salida. Se escribe una sola vez para todo el proceso de test.
    fn fake_ffmpeg() -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        PATH.get_or_init(|| {
            let path = test_dir().join("ffmpeg_falso.sh");
            std::fs::write(
                &path,
                "#!/bin/sh\nfor last; do :; done\nprintf 'clip falso' > \"$last\"\n",
            )
            .expect("script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("permisos");
            path
        })
        .clone()
    }

    /// Un cutter que usa `fake_ffmpeg`, con segmentos y clips en `root`.
    fn fake_cutter(root: &Path) -> Cutter {
        let mut cutter = Cutter::new(root.join("segments"), root.join("clips"));
        cutter.ffmpeg = fake_ffmpeg();
        cutter
    }

    fn closed_message(incident_id: &str, timestamp_ms: u64) -> String {
        format!(
            r#"{{"type":"incident_closed","incident_id":"{incident_id}","timestamp_ms":{timestamp_ms},"reason":"left_zone"}}"#
        )
    }

    fn opened_in(incident_id: &str, camera_id: &str, timestamp_ms: u64) -> String {
        format!(
            r#"{{"type":"incident_opened","incident_id":"{incident_id}","track_id":7,"zone_id":3,"camera_id":"{camera_id}","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":{timestamp_ms}}}"#
        )
    }

    fn send(
        raw: &str,
        log: &Path,
        db: Option<&IncidentDb>,
        queue: &mut ClipQueue,
    ) -> anyhow::Result<()> {
        process_event(raw, log, SECRET, db, &UnknownTypeWarnings::new(), queue)
    }

    fn line_types(log: &Path) -> Vec<String> {
        written_lines(log)
            .iter()
            .map(|l| l["type"].as_str().expect("type").to_string())
            .collect()
    }

    /// `(status, path, reason)` de las filas de `clips`.
    fn clip_db_rows(path: &Path) -> Vec<(String, String, Option<String>, Option<String>)> {
        let conn = rusqlite::Connection::open(path).expect("abrir para leer");
        let mut stmt = conn
            .prepare("SELECT incident_id, status, sha256, reason FROM clips ORDER BY incident_id")
            .expect("preparar");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("leer filas")
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| {
                        e.expect("entrada")
                            .file_name()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn an_incident_with_its_segments_ends_with_open_close_and_clip_sealed_in_that_order() {
        let root = fresh_dir("clip_completo");
        let log = fresh_log_path("clip_completo.jsonl");
        let (db, db_path) = fresh_db("clip_completo.db");
        write_segments(
            &root.join("segments"),
            "cam_industrial_01",
            T - 20_000,
            T + 40_000,
        );
        let cutter = fake_cutter(&root);
        let mut queue = ClipQueue::new();

        send(
            &opened_in(CLIP_INCIDENT, "cam_industrial_01", T),
            &log,
            Some(&db),
            &mut queue,
        )
        .expect("apertura");
        send(
            &closed_message(CLIP_INCIDENT, T + 2_000),
            &log,
            Some(&db),
            &mut queue,
        )
        .expect("cierre");
        // Antes de vencer (T + 27 s) no se corta nada.
        assert_eq!(
            clips::process_due(&mut queue, T + 26_999, &cutter, &log, SECRET, Some(&db)),
            0
        );
        assert_eq!(line_types(&log), vec!["incident_opened", "incident_closed"]);

        assert_eq!(
            clips::process_due(&mut queue, T + 27_000, &cutter, &log, SECRET, Some(&db)),
            1
        );

        assert_eq!(
            line_types(&log),
            vec!["incident_opened", "incident_closed", "clip_sealed"]
        );
        let sealed = written_lines(&log).pop().expect("ultima linea");
        assert_eq!(sealed["incident_id"], CLIP_INCIDENT);
        assert_eq!(sealed["camera_id"], "cam_industrial_01");
        assert_eq!(sealed["path"], format!("clips/{CLIP_INCIDENT}.mp4"));
        // Hash de "clip falso", calculado aparte con sha256sum.
        assert_eq!(
            sealed["sha256"],
            "a87b4612c30454d241736a75570d7cca7c2d7b1aad22a00a9b88f11a2ba656cd"
        );
        // Cubre lo que pidio: del segmento anterior a `from` al posterior a `to`.
        assert_eq!(sealed["from_ms"], T - 16_000);
        assert_eq!(sealed["to_ms"], T + 20_000);
        assert!(blackbox::integrity::verify_entry(&sealed, SECRET).expect("bien formada"));
        assert_eq!(
            clip_db_rows(&db_path),
            vec![(
                CLIP_INCIDENT.to_string(),
                "sealed".to_string(),
                Some(sealed["sha256"].as_str().expect("hash").to_string()),
                None
            )]
        );
        assert_eq!(
            files_in(&root.join("clips")),
            vec![format!("{CLIP_INCIDENT}.mp4")]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn without_segments_the_incident_gets_clip_unavailable_and_no_file() {
        let root = fresh_dir("clip_sin_segmentos");
        let log = fresh_log_path("clip_sin_segmentos.jsonl");
        let (db, db_path) = fresh_db("clip_sin_segmentos.db");
        let cutter = fake_cutter(&root);
        let mut queue = ClipQueue::new();

        send(
            &opened_in(CLIP_INCIDENT, "cam_industrial_01", T),
            &log,
            Some(&db),
            &mut queue,
        )
        .expect("apertura");
        send(
            &closed_message(CLIP_INCIDENT, T + 2_000),
            &log,
            Some(&db),
            &mut queue,
        )
        .expect("cierre");
        clips::process_due(&mut queue, T + 27_000, &cutter, &log, SECRET, Some(&db));

        let last = written_lines(&log).pop().expect("ultima linea");
        assert_eq!(last["type"], "clip_unavailable");
        assert_eq!(last["reason"], "missing_segments");
        assert_eq!(last["from_ms"], T - 15_000);
        assert_eq!(last["to_ms"], T + 17_000);
        assert_eq!(
            clip_db_rows(&db_path),
            vec![(
                CLIP_INCIDENT.to_string(),
                "unavailable".to_string(),
                None,
                Some("missing_segments".to_string())
            )]
        );
        assert!(files_in(&root.join("clips")).is_empty());
    }

    #[test]
    fn a_camera_id_that_leaves_the_directory_is_invalid_and_touches_nothing() {
        let root = fresh_dir("clip_id_invalido");
        let log = fresh_log_path("clip_id_invalido.jsonl");
        let (db, _) = fresh_db("clip_id_invalido.db");
        let cutter = fake_cutter(&root);
        let mut queue = ClipQueue::new();

        for (n, (incident, camera)) in [
            (CLIP_INCIDENT, "../x"),
            (CLIP_INCIDENT, "../../etc"),
            ("../escapa", "cam_industrial_01"),
        ]
        .into_iter()
        .enumerate()
        {
            let log_n = fresh_log_path(&format!("clip_id_invalido_{n}.jsonl"));
            let mut queue_n = ClipQueue::new();
            send(&opened_in(incident, camera, T), &log_n, None, &mut queue_n).expect("apertura");
            clips::process_due(&mut queue_n, T + 200_000, &cutter, &log_n, SECRET, None);
            let last = written_lines(&log_n).pop().expect("ultima linea");
            assert_eq!(last["type"], "clip_unavailable", "{camera}");
            assert_eq!(last["reason"], "invalid_id", "{camera}");
        }
        // Y con base, una vez.
        send(
            &opened_in(CLIP_INCIDENT, "../x", T),
            &log,
            Some(&db),
            &mut queue,
        )
        .expect("apertura");
        clips::process_due(&mut queue, T + 200_000, &cutter, &log, SECRET, Some(&db));

        // Ni `segments/` ni `clips/` se crearon, ni nada fuera de ellos.
        assert_eq!(files_in(&root), Vec::<String>::new());
    }

    #[test]
    fn clip_messages_that_arrive_by_the_socket_are_rejected_without_signing() {
        let log = fresh_log_path("clip_por_el_socket.jsonl");
        let (db, db_path) = fresh_db("clip_por_el_socket.db");
        let mut queue = ClipQueue::new();
        send(OPENED, &log, Some(&db), &mut queue).expect("apertura");
        let before = std::fs::read_to_string(&log).expect("log");

        for raw in [
            format!(
                r#"{{"type":"clip_sealed","incident_id":"{CLIP_INCIDENT}","camera_id":"cam_industrial_01","path":"clips/x.mp4","sha256":"{HEX_64}","from_ms":1,"to_ms":2}}"#
            ),
            format!(
                r#"{{"type":"clip_unavailable","incident_id":"{CLIP_INCIDENT}","camera_id":"cam_industrial_01","reason":"missing_segments","from_ms":1,"to_ms":2}}"#
            ),
        ] {
            let err = send(&raw, &log, Some(&db), &mut queue).expect_err("se rechaza");
            assert!(format!("{err:#}").contains("solo BLACKBOX"), "{err:#}");
        }

        assert_eq!(std::fs::read_to_string(&log).expect("log"), before);
        assert!(clip_db_rows(&db_path).is_empty());
    }

    #[test]
    fn an_opening_with_500_pending_is_recorded_as_queue_full() {
        let log = fresh_log_path("clip_cola_llena.jsonl");
        let (db, db_path) = fresh_db("clip_cola_llena.db");
        let mut queue = ClipQueue::new();
        for n in 0..500 {
            send(
                &opened_in(&format!("inc-{n}"), "cam", T),
                &log,
                Some(&db),
                &mut queue,
            )
            .expect("apertura");
        }
        assert_eq!(queue.len(), 500);
        assert!(!line_types(&log).iter().any(|t| t.starts_with("clip_")));

        send(&opened_in("inc-501", "cam", T), &log, Some(&db), &mut queue).expect("apertura");

        let last = written_lines(&log).pop().expect("ultima linea");
        assert_eq!(last["type"], "clip_unavailable");
        assert_eq!(last["reason"], "queue_full");
        assert_eq!(last["incident_id"], "inc-501");
        assert_eq!(queue.len(), 500);
        assert_eq!(
            clip_db_rows(&db_path),
            vec![(
                "inc-501".to_string(),
                "unavailable".to_string(),
                None,
                Some("queue_full".to_string())
            )]
        );
    }

    #[test]
    fn a_pending_incident_in_the_database_is_cut_after_a_restart() {
        let root = fresh_dir("clip_reinicio");
        let log = fresh_log_path("clip_reinicio.jsonl");
        let (db, db_path) = fresh_db("clip_reinicio.db");
        write_segments(
            &root.join("segments"),
            "cam_industrial_01",
            T - 20_000,
            T + 140_000,
        );
        // El "arranque anterior": firma la apertura y se cae sin cortar.
        {
            let mut queue = ClipQueue::new();
            send(
                &opened_in(CLIP_INCIDENT, "cam_industrial_01", T),
                &log,
                Some(&db),
                &mut queue,
            )
            .expect("apertura");
        }
        // Un incidente viejo sin clip: no se corta ni se registra.
        send(
            &opened_in("inc-viejo", "cam_industrial_01", T - 3_600_000),
            &log,
            Some(&db),
            &mut ClipQueue::new(),
        )
        .expect("apertura vieja");
        drop(db);

        // El "arranque nuevo": abre la base y llena la cola desde ella.
        let db = IncidentDb::open(&db_path).expect("reabrir");
        let now = T + 200_000;
        let (mut queue, logs) = capture_logs(|| ClipQueue::from_database(&db, now, &log, SECRET));
        assert_eq!(queue.len(), 1);
        assert!(
            log_lines(&logs, "INFO", "demasiado_viejos=1") == 1,
            "{logs}"
        );
        clips::process_due(
            &mut queue,
            now,
            &fake_cutter(&root),
            &log,
            SECRET,
            Some(&db),
        );

        let types = line_types(&log);
        assert_eq!(types.iter().filter(|t| *t == "clip_sealed").count(), 1);
        assert_eq!(types.iter().filter(|t| *t == "clip_unavailable").count(), 0);
        assert_eq!(
            written_lines(&log).pop().expect("ultima")["incident_id"],
            CLIP_INCIDENT
        );
        assert_eq!(clip_db_rows(&db_path).len(), 1);
    }

    #[test]
    fn an_orphan_closed_by_engine_restarted_completes_its_pending_cut() {
        let log = fresh_log_path("clip_huerfano.jsonl");
        let (db, _) = fresh_db("clip_huerfano.db");
        let mut queue = ClipQueue::new();
        send(OPENED, &log, Some(&db), &mut queue).expect("apertura");
        // Abierto, vence en el tope: from + 120 s + 10 s = T + 115 s.
        let open_ms = 1_700_000_000_000;
        assert!(queue.due(open_ms + 114_999).is_empty());
        assert_eq!(queue.due(open_ms + 115_000).len(), 1);

        // VORTEX arranca de nuevo 10 s despues: el cierre `engine_restarted`
        // lleva esa hora, to = T + 25 s y vence en T + 35 s.
        let restarted = format!(
            r#"{{"type":"engine_started","timestamp_ms":{}}}"#,
            open_ms + 10_000
        );
        send(&restarted, &log, Some(&db), &mut queue).expect("engine_started");

        assert!(queue.due(open_ms + 34_999).is_empty());
        assert_eq!(queue.due(open_ms + 35_000).len(), 1);
    }

    #[test]
    fn a_repeated_opening_never_gives_a_second_result() {
        for with_db in [true, false] {
            let name = format!("clip_apertura_repetida_{with_db}");
            let root = fresh_dir(&name);
            let log = fresh_log_path(&format!("{name}.jsonl"));
            let (db, _) = fresh_db(&format!("{name}.db"));
            let db = with_db.then_some(&db);
            write_segments(
                &root.join("segments"),
                "cam_industrial_01",
                T - 20_000,
                T + 40_000,
            );
            let cutter = fake_cutter(&root);
            let mut queue = ClipQueue::new();
            let opening = opened_in(CLIP_INCIDENT, "cam_industrial_01", T);

            send(&opening, &log, db, &mut queue).expect("apertura");
            send(&opening, &log, db, &mut queue).expect("apertura repetida");
            clips::process_due(&mut queue, T + 200_000, &cutter, &log, SECRET, db);
            // Despues de resuelto: otra apertura repetida y otra vuelta.
            send(&opening, &log, db, &mut queue).expect("apertura repetida");
            clips::process_due(&mut queue, T + 300_000, &cutter, &log, SECRET, db);

            let types = line_types(&log);
            let results = types.iter().filter(|t| t.starts_with("clip_")).count();
            assert_eq!(results, 1, "con_base={with_db}: {types:?}");
        }
    }

    #[test]
    fn a_socket_timeout_is_not_a_failure_and_does_not_wait() {
        let mut failures = 0;
        for _ in 0..10 {
            assert_eq!(on_socket_error(zmq::Error::EAGAIN, &mut failures), None);
        }
        assert_eq!(failures, 0);

        // Un error de verdad si cuenta y espera, y crece.
        assert_eq!(
            on_socket_error(zmq::Error::EINTR, &mut failures),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            on_socket_error(zmq::Error::EINTR, &mut failures),
            Some(Duration::from_millis(200))
        );
        assert_eq!(failures, 2);
        // Un timeout en el medio no la reinicia ni la sube.
        assert_eq!(on_socket_error(zmq::Error::EAGAIN, &mut failures), None);
        assert_eq!(failures, 2);
    }

    // --- El corte ---------------------------------------------------------------

    fn pending_for(camera: &str) -> Pending {
        Pending {
            incident_id: CLIP_INCIDENT.to_string(),
            camera_id: camera.to_string(),
            open_ms: T,
            close_ms: Some(T + 2_000),
        }
    }

    #[test]
    fn an_existing_clip_is_sealed_as_it_is_and_never_overwritten() {
        let root = fresh_dir("clip_existente");
        write_segments(
            &root.join("segments"),
            "cam_industrial_01",
            T - 20_000,
            T + 40_000,
        );
        std::fs::create_dir_all(root.join("clips")).expect("clips");
        let existing = root.join("clips").join(format!("{CLIP_INCIDENT}.mp4"));
        std::fs::write(&existing, b"otro contenido").expect("clip previo");

        let (event, logs) =
            capture_logs(|| fake_cutter(&root).resolve(&pending_for("cam_industrial_01")));

        let clips::ClipEvent::ClipSealed(sealed) = event else {
            panic!("tenia que sellarse: {event:?}");
        };
        // sha256 de "otro contenido", calculado aparte.
        assert_eq!(sealed.sha256.len(), 64);
        assert_eq!(std::fs::read(&existing).expect("leer"), b"otro contenido");
        assert_eq!(
            log_lines(&logs, "WARN", "se sella el archivo que esta"),
            1,
            "{logs}"
        );
        assert_eq!(
            files_in(&root.join("clips")),
            vec![format!("{CLIP_INCIDENT}.mp4")]
        );
    }

    #[test]
    fn a_missing_ffmpeg_gives_cut_failed_and_leaves_no_temporary_files() {
        let root = fresh_dir("clip_sin_ffmpeg");
        write_segments(
            &root.join("segments"),
            "cam_industrial_01",
            T - 20_000,
            T + 40_000,
        );
        let mut cutter = fake_cutter(&root);
        cutter.ffmpeg = root.join("no-existe");

        let event = cutter.resolve(&pending_for("cam_industrial_01"));

        let clips::ClipEvent::ClipUnavailable(unavailable) = event else {
            panic!("tenia que fallar");
        };
        assert_eq!(unavailable.reason, clips::Reason::CutFailed);
        assert!(files_in(&root.join("clips")).is_empty());
    }

    #[test]
    fn an_ffmpeg_that_takes_too_long_is_killed_and_gives_cut_failed() {
        use std::os::unix::fs::PermissionsExt;
        let root = fresh_dir("clip_ffmpeg_lento");
        write_segments(
            &root.join("segments"),
            "cam_industrial_01",
            T - 20_000,
            T + 40_000,
        );
        let slow = root.join("lento.sh");
        std::fs::write(&slow, "#!/bin/sh\nexec sleep 30\n").expect("script");
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).expect("permisos");
        let mut cutter = fake_cutter(&root);
        cutter.ffmpeg = slow;
        cutter.timeout = Duration::from_millis(300);

        let started = std::time::Instant::now();
        let event = cutter.resolve(&pending_for("cam_industrial_01"));

        assert!(started.elapsed() < Duration::from_secs(10));
        let clips::ClipEvent::ClipUnavailable(unavailable) = event else {
            panic!("tenia que fallar");
        };
        assert_eq!(unavailable.reason, clips::Reason::CutFailed);
        assert!(files_in(&root.join("clips")).is_empty());
    }
}
