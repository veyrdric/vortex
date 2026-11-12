//! La atencion de cada incidente: `POST /incidents/:incident_id/attention` y
//! `GET /people/:id/incidents` (VORTEX-34, ADR-14).
//!
//! El operador mira el clip, elige a la persona del padron y firma. PULSE
//! valida el pedido, marca el incidente en su buffer, le manda a BLACKBOX un
//! `attention_signed` (que BLACKBOX firma y guarda en `data/incidents.db`) y
//! avisa por el WebSocket para que otro dashboard abierto la vea. El historial
//! de cada persona se lee de esa base, en solo lectura.
//!
//! ## Datos personales
//!
//! `operator_id`, `person_id`, `note` y el `incident_id` que llega por la URL
//! son datos de afuera. **Ninguna respuesta de error ni ningun log de PULSE
//! los cita**: cada error es un texto fijo. Por eso el cuerpo se lee como bytes
//! y se parsea a mano, y no con el extractor `Json` de axum, cuyo rechazo
//! cita el error de `serde`, y ese error puede traer el valor. Lo mismo vale
//! para los errores de la base: los de `rusqlite` van al log, pero ninguna
//! consulta lleva un valor recibido en su texto.
//!
//! ## Una sola atencion por incidente
//!
//! Chequear que no tenga atencion y marcarla en el buffer es una sola
//! operacion bajo el lock (`AppState::mark_attention`): dos pedidos
//! simultaneos del mismo incidente dan un 202 y un 409. El lock no se tiene
//! mientras se lee el padron, se consulta la base o se envia.
//!
//! Si el incidente ya no esta en el buffer (lo descarto `INCIDENTS_MAX` o PULSE
//! se reinicio), se consulta la base. **Limite que se acepta:** la carrera de
//! dos pedidos del mismo incidente fuera del buffer no se detecta aca. La base
//! guarda la primera (`ON CONFLICT DO NOTHING`) y las dos quedan firmadas en
//! el log.
//!
//! ## El envio a BLACKBOX
//!
//! El socket de ZeroMQ no se comparte entre hilos: lo tiene un hilo propio
//! (`spawn_blackbox_sender`) y los handlers le pasan el mensaje por un canal
//! acotado. **Limite que se declara:** PULSE no espera la confirmacion de
//! BLACKBOX. Si BLACKBOX esta caido, ZeroMQ guarda el mensaje en memoria y lo
//! entrega cuando vuelve; si PULSE se reinicia antes, esa atencion se pierde
//! aunque el dashboard la mostro como firmada.
//!
//! ## La base
//!
//! La escribe solo BLACKBOX. PULSE la abre **solo lectura**, en cada pedido y
//! dentro de `spawn_blocking`; nunca la crea ni la migra. Con un
//! `user_version` distinto de `common::evidence_db::SCHEMA_VERSION`, o si no
//! existe, la base cuenta como no disponible.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

use common::clips::is_valid_name;
use common::evidence_db::SCHEMA_VERSION;
use common::messages::{AttentionSigned, EvidenceEvent};

use crate::clips::now_ms;
use crate::personnel::{self, UNAVAILABLE_MESSAGE};
use crate::state::{AppState, EnqueueError, MarkOutcome};

/// Debe coincidir con `blackbox::VORTEX_BLACKBOX_BIND_ADDR` (puerto 5559).
/// BLACKBOX bindea el PULL; PULSE conecta como PUSH, igual que VORTEX con su
/// `tcp://localhost:5559` (ver `vortex::network::BLACKBOX_PUSH_ADDR`). PUSH
/// conecta sin fallar aunque BLACKBOX no este: ZeroMQ retiene los mensajes.
///
/// Es `127.0.0.1` y no `localhost` porque BLACKBOX solo escucha en loopback
/// IPv4 (ver su encabezado).
pub const BLACKBOX_PUSH_ADDR: &str = "tcp://127.0.0.1:5559";

/// Capacidad del canal hacia el hilo emisor. Acotada: una atencion que no entra
/// se responde 503 en vez de acumularse sin limite.
pub const SEND_QUEUE_CAPACITY: usize = 64;

/// Largo maximo de la nota, en caracteres (no bytes).
pub const NOTE_MAX_CHARS: usize = 500;

/// Cuantas atenciones devuelve `GET /people/:id/incidents` como mucho.
pub const HISTORY_LIMIT: usize = 200;

/// Cuerpo maximo de un `POST`: sobra para una nota de 500 caracteres con todos
/// los escapes posibles. Un cuerpo mas grande es un 400, sin leerlo entero.
const BODY_LIMIT_BYTES: usize = 16 * 1024;

/// Cuanto espera una lectura de la base si BLACKBOX esta escribiendo.
const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Los textos fijos de los errores. Ninguno cita un valor recibido.
const ERR_NOT_FOUND: &str = "incidente no encontrado";
const ERR_BAD_BODY: &str = "el cuerpo tiene que ser un objeto JSON con operator_id (texto) y, \
                            opcionales, person_id y note (texto o null), sin otras claves";
const ERR_NOT_JSON: &str = "el Content-Type tiene que ser application/json";
const ERR_EMPTY_ID: &str =
    "operator_id y person_id no pueden ser texto vacio (sin persona va null)";
const ERR_BAD_NOTE: &str = "la nota tiene mas de 500 caracteres o un caracter de control";
const ERR_UNKNOWN_OPERATOR: &str = "el operador no esta en el padron";
const ERR_UNKNOWN_PERSON: &str = "la persona no esta en el padron";
const ERR_ALREADY_ATTENDED: &str = "el incidente ya tiene una atencion";
const ERR_DB_UNAVAILABLE: &str =
    "la base de evidencia no esta disponible; el motivo esta en el registro de PULSE";
const ERR_QUEUE: &str = "no se pudo enviar la atencion a BLACKBOX; reintentar en un momento";

fn error(status: StatusCode, text: &'static str) -> Response {
    (status, Json(json!({ "error": text }))).into_response()
}

// ---------------------------------------------------------------------------
// El hilo que manda a BLACKBOX
// ---------------------------------------------------------------------------

/// Crea el PUSH hacia `addr` y el hilo que lo atiende. Devuelve el extremo del
/// canal por donde los handlers le pasan los mensajes, o `None` (con un
/// `error!`) si no se pudo armar el socket.
///
/// El hilo queda listo para otros mensajes de PULSE hacia BLACKBOX
/// (`config_changed`, VORTEX-50): manda cualquier texto que le pasen.
pub fn spawn_blackbox_sender(addr: &str) -> Option<SyncSender<String>> {
    let ctx = zmq::Context::new();
    let socket = match ctx.socket(zmq::PUSH) {
        Ok(socket) => socket,
        Err(err) => {
            tracing::error!(%err, "no se pudo crear el socket PUSH hacia BLACKBOX");
            return None;
        }
    };
    if let Err(err) = socket.connect(addr) {
        tracing::error!(%err, addr, "no se pudo conectar el socket PUSH hacia BLACKBOX");
        return None;
    }

    let (tx, rx) = sync_channel::<String>(SEND_QUEUE_CAPACITY);
    let spawned = std::thread::Builder::new()
        .name("blackbox-sender".to_string())
        .spawn(move || {
            // `ctx` tiene que vivir tanto como el socket: se destruye despues.
            let _ctx = ctx;
            for message in rx {
                deliver(
                    |text| socket.send(text, zmq::DONTWAIT),
                    std::thread::sleep,
                    &message,
                );
            }
        });
    match spawned {
        Ok(_) => Some(tx),
        Err(err) => {
            tracing::error!(%err, "no se pudo lanzar el hilo que envia a BLACKBOX");
            None
        }
    }
}

/// Manda `message` hasta que ZeroMQ lo acepta. Devuelve cuantos intentos hizo.
///
/// Con `DONTWAIT`, ZeroMQ rechaza (`EAGAIN`) cuando su cola esta llena porque
/// BLACKBOX no esta leyendo. Se reintenta con espera creciente y un `warn!`
/// que **no** lleva el contenido (puede ser una nota del operador). Cualquier
/// otro error no se arregla reintentando: se registra y el mensaje se
/// descarta.
fn deliver(
    mut send: impl FnMut(&str) -> Result<(), zmq::Error>,
    mut wait: impl FnMut(Duration),
    message: &str,
) -> u32 {
    let mut attempts: u32 = 0;
    loop {
        attempts += 1;
        match send(message) {
            Ok(()) => return attempts,
            Err(zmq::Error::EAGAIN | zmq::Error::EINTR) => {
                tracing::warn!(
                    intentos = attempts,
                    "BLACKBOX no acepta el mensaje (cola de ZeroMQ llena), se reintenta"
                );
                wait(retry_delay(attempts));
            }
            Err(err) => {
                tracing::error!(
                    %err,
                    "fallo al enviar un mensaje a BLACKBOX: se descarta (no esta firmado)"
                );
                return attempts;
            }
        }
    }
}

/// 100 ms, 200 ms, 400 ms... hasta 5 s.
fn retry_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(10);
    Duration::from_millis(100u64.saturating_mul(1 << exponent).min(5_000))
}

// ---------------------------------------------------------------------------
// POST /incidents/:incident_id/attention
// ---------------------------------------------------------------------------

/// El cuerpo del pedido, ya validado en su forma.
#[derive(Debug, PartialEq, Eq)]
struct AttentionRequest {
    operator_id: String,
    person_id: Option<String>,
    /// Ya sin la nota vacia: una nota en blanco es `None`.
    note: Option<String>,
}

/// Parsea y valida el cuerpo. El error es un texto fijo, nunca un valor.
///
/// Orden: JSON, objeto, claves, tipos; despues ids vacios; despues la nota.
fn parse_request(body: &[u8]) -> Result<AttentionRequest, &'static str> {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return Err(ERR_BAD_BODY);
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "operator_id" | "person_id" | "note"))
    {
        return Err(ERR_BAD_BODY);
    }
    let operator_id = match object.get("operator_id") {
        Some(Value::String(text)) => text.clone(),
        _ => return Err(ERR_BAD_BODY),
    };
    let person_id = optional_text(object.get("person_id"))?;
    let note = optional_text(object.get("note"))?;

    if operator_id.is_empty() || person_id.as_deref() == Some("") {
        return Err(ERR_EMPTY_ID);
    }
    let note = match note {
        Some(text)
            if text.chars().count() > NOTE_MAX_CHARS
                || text.chars().any(|c| c.is_control() && c != '\n') =>
        {
            return Err(ERR_BAD_NOTE);
        }
        Some(text) if text.trim().is_empty() => None,
        other => other,
    };
    Ok(AttentionRequest {
        operator_id,
        person_id,
        note,
    })
}

/// Un campo que puede faltar, ser `null` o ser texto. Cualquier otro tipo es
/// un error.
fn optional_text(value: Option<&Value>) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ERR_BAD_BODY),
    }
}

/// Que dice la base de un incidente que el buffer no tiene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// Ni el incidente ni una atencion suya estan en la base.
    No,
    /// El incidente esta, sin atencion.
    Unattended,
    /// Ya tiene una atencion.
    Attended,
}

/// Si el pedido declara un cuerpo JSON (`application/json` o `application/*+json`,
/// con o sin parametros, sin distinguir mayusculas). Un `Content-Type` ausente
/// o de otro tipo (`text/plain`, formulario) es una peticion CORS "simple": el
/// navegador la manda desde cualquier pagina sin preflight. Exigir JSON obliga
/// a ese preflight, que `CorsLayer` solo concede a los origenes permitidos. Es
/// el mismo criterio que aplica el extractor `Json` en los otros endpoints.
fn declares_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = value.split(';').next().unwrap_or("").trim();
    let Some((main, sub)) = essence.split_once('/') else {
        return false;
    };
    main.eq_ignore_ascii_case("application")
        && (sub.eq_ignore_ascii_case("json")
            || sub
                .rsplit_once('+')
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json")))
}

/// `POST /incidents/:incident_id/attention`. La tabla de respuestas esta en
/// `VORTEX-34.md`.
pub async fn post_attention(
    State(state): State<AppState>,
    UrlPath(incident_id): UrlPath<String>,
    request: Request,
) -> Response {
    // Antes que nada: sin JSON declarado no se lee el cuerpo ni se toca nada.
    if !declares_json(request.headers()) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, ERR_NOT_JSON);
    }
    // Antes de tocar el cuerpo, el buffer o la base.
    if !is_valid_name(&incident_id) {
        return error(StatusCode::NOT_FOUND, ERR_NOT_FOUND);
    }
    let Ok(body) = to_bytes(request.into_body(), BODY_LIMIT_BYTES).await else {
        return error(StatusCode::BAD_REQUEST, ERR_BAD_BODY);
    };
    let parsed = match parse_request(&body) {
        Ok(parsed) => parsed,
        Err(text) => return error(StatusCode::BAD_REQUEST, text),
    };

    // El padron, con el mismo criterio de `/operators` y `/people`: sin
    // archivo valido, o sin la lista que hace falta, no esta disponible.
    let roster = match personnel::load_roster(&state.personnel_path) {
        Ok(roster) => roster,
        Err(reason) => return roster_unavailable(&reason),
    };
    if roster.operators.is_empty() {
        return roster_unavailable("el padron no tiene [[operators]], o la tiene vacia");
    }
    if parsed.person_id.is_some() && roster.people.is_empty() {
        return roster_unavailable("el padron no tiene [[people]], o la tiene vacia");
    }
    if personnel::find_operator(&roster, &parsed.operator_id).is_none() {
        return error(StatusCode::UNPROCESSABLE_ENTITY, ERR_UNKNOWN_OPERATOR);
    }
    if let Some(person_id) = &parsed.person_id
        && personnel::find_person(&roster, person_id).is_none()
    {
        return error(StatusCode::UNPROCESSABLE_ENTITY, ERR_UNKNOWN_PERSON);
    }

    let signed = AttentionSigned {
        incident_id: incident_id.clone(),
        operator_id: parsed.operator_id,
        person_id: parsed.person_id,
        note: parsed.note,
        timestamp_ms: now_ms(),
    };
    let marked = json!({
        "operator_id": signed.operator_id,
        "person_id": signed.person_id,
        "note": signed.note,
        "timestamp_ms": signed.timestamp_ms,
    });

    // Chequear y marcar, de una vez, bajo el lock.
    let in_buffer = match state.mark_attention(&incident_id, &marked) {
        MarkOutcome::Marked => true,
        MarkOutcome::AlreadyAttended => return error(StatusCode::CONFLICT, ERR_ALREADY_ATTENDED),
        MarkOutcome::NotBuffered => {
            // Sin el lock: consultar la base.
            match lookup_in_database(state.evidence_db_path.clone(), incident_id.clone()).await {
                Ok(Known::No) => return error(StatusCode::NOT_FOUND, ERR_NOT_FOUND),
                Ok(Known::Attended) => {
                    return error(StatusCode::CONFLICT, ERR_ALREADY_ATTENDED);
                }
                Ok(Known::Unattended) => false,
                Err(reason) => return database_unavailable(&reason),
            }
        }
    };

    let event = EvidenceEvent::AttentionSigned(signed);
    let message = match serde_json::to_string(&event) {
        Ok(message) => message,
        Err(_) => {
            if in_buffer {
                state.unmark_attention(&incident_id);
            }
            return error(StatusCode::INTERNAL_SERVER_ERROR, ERR_QUEUE);
        }
    };
    if let Err(why) = state.enqueue_for_blackbox(message.clone()) {
        if in_buffer {
            state.unmark_attention(&incident_id);
        }
        tracing::warn!(
            motivo = match why {
                EnqueueError::Full => "la cola hacia BLACKBOX esta llena",
                EnqueueError::Unavailable => "el hilo que envia a BLACKBOX no esta",
            },
            "atencion no enviada: se responde 503 y el incidente sigue sin atender"
        );
        return error(StatusCode::SERVICE_UNAVAILABLE, ERR_QUEUE);
    }

    // Para otro dashboard abierto. Sin clientes `send` falla y no pasa nada:
    // la atencion ya esta en `/incidents`.
    let _ = state.ws_tx.send(message);
    (StatusCode::ACCEPTED, Json(event)).into_response()
}

fn roster_unavailable(reason: &str) -> Response {
    tracing::warn!(motivo = %reason, "padron no disponible");
    error(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE_MESSAGE)
}

fn database_unavailable(reason: &str) -> Response {
    tracing::warn!(motivo = %reason, "base de evidencia no disponible");
    error(StatusCode::SERVICE_UNAVAILABLE, ERR_DB_UNAVAILABLE)
}

// ---------------------------------------------------------------------------
// La base, solo lectura
// ---------------------------------------------------------------------------

/// Abre la base de BLACKBOX **solo lectura**, sin crearla. Si no existe, no se
/// puede abrir o tiene otro `user_version`, el `Err` dice el motivo (sin datos
/// de personas, pero con la ruta: va al log, no a la respuesta).
fn open_read_only(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| format!("no se pudo abrir la base {}: {err}", path.display()))?;
    conn.busy_timeout(DB_BUSY_TIMEOUT)
        .map_err(|err| format!("base {}: {err}", path.display()))?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|err| {
            format!(
                "no se pudo leer la version de la base {}: {err}",
                path.display()
            )
        })?;
    if version != SCHEMA_VERSION {
        return Err(format!(
            "la base {} tiene el esquema version {version} y PULSE lee la {SCHEMA_VERSION}",
            path.display()
        ));
    }
    Ok(conn)
}

/// Mira en la base si `incident_id` existe y si ya tiene atencion.
async fn lookup_in_database(path: PathBuf, incident_id: String) -> Result<Known, String> {
    tokio::task::spawn_blocking(move || {
        let conn = open_read_only(&path)?;
        let (incident, attention): (bool, bool) = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM incidents WHERE incident_id = ?1),
                        EXISTS (SELECT 1 FROM attentions WHERE incident_id = ?1)",
                params![incident_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|err| format!("no se pudo consultar la base {}: {err}", path.display()))?;
        Ok(match (incident, attention) {
            (_, true) => Known::Attended,
            (true, false) => Known::Unattended,
            (false, false) => Known::No,
        })
    })
    .await
    .map_err(|err| format!("la consulta a la base no termino: {err}"))?
}

// ---------------------------------------------------------------------------
// GET /people/:id/incidents
// ---------------------------------------------------------------------------

/// Una atencion con los datos de su incidente, tal como sale de la base. Los
/// campos del incidente son `None` si la base no lo tiene (`LEFT JOIN`).
#[derive(Debug, PartialEq, Eq)]
struct HistoryRow {
    incident_id: String,
    opened_at_ms: Option<i64>,
    camera_id: Option<String>,
    zone_id: Option<i64>,
    class: Option<String>,
    rule: Option<String>,
    operator_id: String,
    signed_at_ms: i64,
    note: Option<String>,
}

/// Las atenciones de `person_id`, de la mas nueva a la mas vieja, hasta
/// `HISTORY_LIMIT`.
fn person_history(path: &Path, person_id: &str) -> Result<Vec<HistoryRow>, String> {
    let conn = open_read_only(path)?;
    let mut stmt = conn
        .prepare(
            "SELECT a.incident_id, i.opened_at_ms, i.camera_id, i.zone_id, i.class, i.rule,
                    a.operator_id, a.signed_at_ms, a.note
             FROM attentions a
             LEFT JOIN incidents i ON i.incident_id = a.incident_id
             WHERE a.person_id = ?1
             ORDER BY a.signed_at_ms DESC, a.incident_id DESC
             LIMIT ?2",
        )
        .map_err(|err| format!("no se pudo preparar el historial: {err}"))?;
    let limit = i64::try_from(HISTORY_LIMIT).unwrap_or(i64::MAX);
    let rows = stmt
        .query_map(params![person_id, limit], |row| {
            Ok(HistoryRow {
                incident_id: row.get(0)?,
                opened_at_ms: row.get(1)?,
                camera_id: row.get(2)?,
                zone_id: row.get(3)?,
                class: row.get(4)?,
                rule: row.get(5)?,
                operator_id: row.get(6)?,
                signed_at_ms: row.get(7)?,
                note: row.get(8)?,
            })
        })
        .map_err(|err| format!("no se pudo consultar el historial: {err}"))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| format!("no se pudo leer el historial: {err}"))?;
    Ok(rows)
}

/// `GET /people/:id/incidents`: las atenciones de esa persona.
///
/// - Un `:id` de mas de 64 caracteres, o que no esta en el padron, da `[]`: no
///   hay nada que buscar, y no es un 404.
/// - `handled_by` es el nombre del operador en el padron de ahora; si el padron
///   no esta o ya no lo tiene, va el `id`. Los nombres no estan en la
///   evidencia, que guarda solo ids (ADR-13).
/// - Base no disponible: 503 con un texto fijo.
pub async fn get_person_incidents(
    State(state): State<AppState>,
    UrlPath(person_id): UrlPath<String>,
) -> Response {
    if person_id.chars().count() > 64 {
        return Json(json!([])).into_response();
    }
    // Sin padron no se puede saber si la persona existe: se consulta igual y
    // los nombres caen al `id`.
    let roster = personnel::load_roster(&state.personnel_path).ok();
    if let Some(roster) = &roster
        && personnel::find_person(roster, &person_id).is_none()
    {
        return Json(json!([])).into_response();
    }

    let path = state.evidence_db_path.clone();
    let rows = match tokio::task::spawn_blocking(move || person_history(&path, &person_id)).await {
        Ok(Ok(rows)) => rows,
        Ok(Err(reason)) => return database_unavailable(&reason),
        Err(err) => return database_unavailable(&format!("la consulta no termino: {err}")),
    };

    let history: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let handled_by = roster
                .as_ref()
                .and_then(|roster| personnel::find_operator(roster, &row.operator_id))
                .map_or_else(|| row.operator_id.clone(), |operator| operator.name.clone());
            json!({
                "incident_id": row.incident_id,
                "timestamp_ms": row.opened_at_ms,
                "camera_id": row.camera_id,
                "zone": row.zone_id,
                "class": row.class,
                "rule": row.rule,
                "handled_by": handled_by,
                "handled_by_id": row.operator_id,
                "handled_at_ms": row.signed_at_ms,
                "note": row.note,
            })
        })
        .collect();
    Json(Value::Array(history)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> Result<AttentionRequest, &'static str> {
        parse_request(text.as_bytes())
    }

    #[test]
    fn a_full_body_and_one_with_only_the_operator_are_valid() {
        assert_eq!(
            body(r#"{"operator_id":"op-1","person_id":"p-1","note":"Casco"}"#),
            Ok(AttentionRequest {
                operator_id: "op-1".to_string(),
                person_id: Some("p-1".to_string()),
                note: Some("Casco".to_string()),
            })
        );
        assert_eq!(
            body(r#"{"operator_id":"op-1"}"#),
            Ok(AttentionRequest {
                operator_id: "op-1".to_string(),
                person_id: None,
                note: None,
            })
        );
        assert_eq!(
            body(r#"{"operator_id":"op-1","person_id":null,"note":null}"#),
            body(r#"{"operator_id":"op-1"}"#)
        );
    }

    #[test]
    fn a_body_of_the_wrong_shape_is_a_bad_body() {
        for raw in [
            "",
            "no es json",
            "[]",
            "null",
            "\"texto\"",
            "7",
            r#"{"operator_id":"op-1","extra":1}"#,
            r#"{"person_id":"p-1"}"#,
            r#"{"operator_id":7}"#,
            r#"{"operator_id":null}"#,
            r#"{"operator_id":"op-1","person_id":7}"#,
            r#"{"operator_id":"op-1","note":["a"]}"#,
            r#"{"operator_id":"op-1","note":false}"#,
        ] {
            assert_eq!(body(raw), Err(ERR_BAD_BODY), "{raw}");
        }
        assert_eq!(parse_request(&[0xff, 0xfe]), Err(ERR_BAD_BODY));
    }

    #[test]
    fn an_empty_id_is_rejected_and_null_is_the_way_to_say_no_person() {
        assert_eq!(body(r#"{"operator_id":""}"#), Err(ERR_EMPTY_ID));
        assert_eq!(
            body(r#"{"operator_id":"op-1","person_id":""}"#),
            Err(ERR_EMPTY_ID)
        );
    }

    #[test]
    fn the_note_is_counted_in_characters_not_bytes() {
        let ok = "ñ".repeat(NOTE_MAX_CHARS);
        assert!(ok.len() > NOTE_MAX_CHARS, "en bytes se pasa");
        let parsed = body(&format!(r#"{{"operator_id":"op-1","note":"{ok}"}}"#));
        assert_eq!(parsed.map(|r| r.note), Ok(Some(ok)));

        let too_long = "ñ".repeat(NOTE_MAX_CHARS + 1);
        assert_eq!(
            body(&format!(r#"{{"operator_id":"op-1","note":"{too_long}"}}"#)),
            Err(ERR_BAD_NOTE)
        );
    }

    #[test]
    fn a_control_character_other_than_newline_is_rejected() {
        for control in [r"\t", r"\r", r"\u0000", r"\u001b", r"\u007f", r"\u0085"] {
            assert_eq!(
                body(&format!(r#"{{"operator_id":"op-1","note":"a{control}b"}}"#)),
                Err(ERR_BAD_NOTE),
                "{control}"
            );
        }
        assert_eq!(
            body(r#"{"operator_id":"op-1","note":"a\nb"}"#).map(|r| r.note),
            Ok(Some("a\nb".to_string()))
        );
    }

    #[test]
    fn a_blank_note_is_stored_as_null_and_a_real_one_is_kept_as_written() {
        for blank in ["", " ", "  \n  ", "\u{a0}"] {
            let json = serde_json::to_string(blank).expect("texto");
            assert_eq!(
                body(&format!(r#"{{"operator_id":"op-1","note":{json}}}"#)).map(|r| r.note),
                Ok(None),
                "{blank:?}"
            );
        }
        assert_eq!(
            body(r#"{"operator_id":"op-1","note":"  hola "}"#).map(|r| r.note),
            Ok(Some("  hola ".to_string()))
        );
    }

    #[test]
    fn the_order_is_shape_then_empty_ids_then_note() {
        assert_eq!(
            body(r#"{"operator_id":"","note":"\u0000"}"#),
            Err(ERR_EMPTY_ID)
        );
        assert_eq!(body(r#"{"operator_id":"","note":3}"#), Err(ERR_BAD_BODY));
    }

    #[test]
    fn a_failed_send_is_retried_until_it_goes_and_the_wait_grows() {
        let mut calls = 0;
        let mut waits = Vec::new();
        let attempts = deliver(
            |_| {
                calls += 1;
                if calls < 4 {
                    Err(zmq::Error::EAGAIN)
                } else {
                    Ok(())
                }
            },
            |d| waits.push(d),
            "mensaje",
        );
        assert_eq!(attempts, 4);
        assert_eq!(
            waits,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400)
            ]
        );
    }

    #[test]
    fn an_error_that_retrying_does_not_fix_drops_the_message() {
        let mut waits = 0;
        let attempts = deliver(|_| Err(zmq::Error::ETERM), |_| waits += 1, "mensaje");
        assert_eq!(attempts, 1);
        assert_eq!(waits, 0);
    }

    #[test]
    fn the_retry_wait_is_capped_at_5_seconds() {
        assert_eq!(retry_delay(1), Duration::from_millis(100));
        assert_eq!(retry_delay(7), Duration::from_millis(5_000));
        assert_eq!(retry_delay(u32::MAX), Duration::from_millis(5_000));
    }

    #[test]
    fn the_sender_thread_delivers_what_the_queue_carries() {
        let ctx = zmq::Context::new();
        let pull = ctx.socket(zmq::PULL).expect("pull");
        pull.bind("tcp://127.0.0.1:*").expect("bind");
        pull.set_rcvtimeo(5_000).expect("timeout");
        let addr = pull.get_last_endpoint().expect("endpoint").expect("texto");

        let tx = spawn_blackbox_sender(&addr).expect("hilo emisor");
        tx.send("uno".to_string()).expect("encolar");
        tx.send("dos".to_string()).expect("encolar");

        assert_eq!(pull.recv_string(0).expect("recv").expect("utf8"), "uno");
        assert_eq!(pull.recv_string(0).expect("recv").expect("utf8"), "dos");
    }
}
