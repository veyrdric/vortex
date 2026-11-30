//! Base de datos local de incidentes (`data/incidents.db`, SQLite).
//!
//! Cubre el inciso 3 de la Clausula Cuarta del contrato: *"base de datos
//! local para el almacenamiento del registro de alertas (fecha, hora, tipo y
//! ubicacion)"*. Cada campo del contrato sale de estas columnas de la tabla
//! `incidents`:
//!
//! | Campo del contrato | Columnas                       |
//! |--------------------|--------------------------------|
//! | fecha y hora       | `opened_at_ms`, `closed_at_ms` |
//! | tipo               | `class`, `rule`, `command`     |
//! | ubicacion          | `camera_id`, `zone_id`         |
//!
//! Hay **una fila por incidente** (ADR-14, seccion 4 bis): el
//! `incident_opened` la inserta y el `incident_closed` la completa.
//!
//! La base es para **consultar**, no es la evidencia. La evidencia es el log
//! firmado (`logs/incidents.jsonl`, enmienda del 05-11 de ADR-12): BLACKBOX
//! escribe y sincroniza la linea firmada antes de tocar la base, y un error de
//! la base no le impide seguir recibiendo. Por eso alcanza con
//! `synchronous = NORMAL`: si un corte de energia se lleva la ultima fila, la
//! linea firmada ya esta en disco.
//!
//! Las horas son el `timestamp_ms` de cada mensaje, el reloj de los cuadros,
//! y nunca la hora de BLACKBOX: asi cada fila coincide con su linea del log.

use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::clips::ClipEvent;
use common::evidence_db::SCHEMA_VERSION;
use common::messages::{AttentionSigned, IncidentClosed, IncidentOpened};

// La version del esquema (`SCHEMA_VERSION`, guardada en `PRAGMA user_version`)
// vive en `common::evidence_db`, porque PULSE tambien la comprueba al leer.
// Si un ticket futuro cambia una tabla, sube ese numero y agrega aca la
// migracion desde el anterior. Una base recien creada por SQLite tiene 0.
//
// - 1: tabla `incidents`.
// - 2: suma la tabla `clips` (VORTEX-32a).
// - 3: suma la tabla `attentions` (VORTEX-34).
// Una base de una version anterior se migra al abrirla.

const CREATE_INCIDENTS: &str = "
CREATE TABLE IF NOT EXISTS incidents (
    incident_id   TEXT    PRIMARY KEY,
    opened_at_ms  INTEGER NOT NULL,  -- fecha y hora de apertura (ms desde 1970, UTC)
    closed_at_ms  INTEGER,           -- NULL mientras esta abierto
    close_reason  TEXT,              -- left_zone | entity_lost | engine_restarted; NULL mientras esta abierto
    camera_id     TEXT    NOT NULL,  -- ubicacion: camara
    zone_id       INTEGER NOT NULL,  -- ubicacion: zona
    track_id      INTEGER NOT NULL,
    class         TEXT    NOT NULL,  -- tipo: que EPP falta
    rule          TEXT    NOT NULL,  -- tipo: que regla lo autorizo
    command       TEXT    NOT NULL   -- tipo: warning | emergency_stop
);";

/// Una fila por incidente con el resultado de su clip: o quedo sellado (con su
/// ruta y su SHA-256) o no esta disponible (con el motivo). `path` y `sha256`
/// solo son del primero; `reason`, del segundo. Los `CHECK` de `status` y el
/// `ON CONFLICT DO NOTHING` de `record_clip` evitan que un incidente tenga dos
/// resultados.
const CREATE_CLIPS: &str = "
CREATE TABLE IF NOT EXISTS clips (
    incident_id    TEXT    PRIMARY KEY,
    status         TEXT    NOT NULL CHECK (status IN ('sealed', 'unavailable')),
    path           TEXT,              -- solo sealed
    sha256         TEXT,              -- solo sealed
    reason         TEXT,              -- solo unavailable
    from_ms        INTEGER NOT NULL,
    to_ms          INTEGER NOT NULL,
    recorded_at_ms INTEGER NOT NULL
);";

/// La atencion de un incidente: quien la firmo, a quien se le atribuye y que
/// escribio. Una fila por incidente: la primera atencion es la que vale. La
/// `note` es texto libre del operador y no se borra nunca; las columnas
/// guardan solo los `id` del padron, no los nombres (ADR-13). No hay clave
/// foranea a `incidents`: la base pudo no estar cuando se abrio el incidente, y
/// una atencion firmada no se descarta por eso.
const CREATE_ATTENTIONS: &str = "
CREATE TABLE IF NOT EXISTS attentions (
    incident_id  TEXT    PRIMARY KEY,
    operator_id  TEXT    NOT NULL,
    person_id    TEXT,
    note         TEXT,
    signed_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS attentions_by_person ON attentions (person_id, signed_at_ms);";

/// Que paso al guardar una apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOutcome {
    Inserted,
    /// Ya habia una fila con ese `incident_id`; quedo como estaba.
    AlreadyExists,
}

/// Que paso al guardar el clip de un incidente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipOutcome {
    Inserted,
    /// Ya habia una fila con ese `incident_id`; quedo como estaba.
    AlreadyExists,
}

/// Que paso al guardar la atencion de un incidente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttentionOutcome {
    /// Se guardo, y el incidente esta en la base.
    Inserted,
    /// Se guardo, pero la base no tiene ese incidente (pudo no estar
    /// disponible cuando se abrio).
    InsertedWithoutIncident,
    /// Ya habia una atencion de ese incidente; quedo como estaba.
    AlreadyExists,
}

/// Que paso al guardar un cierre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed,
    /// La fila ya estaba cerrada; quedo como estaba.
    AlreadyClosed,
    /// No hay ninguna fila con ese `incident_id`.
    UnknownIncident,
}

/// La base tiene otra version del esquema. Es el unico error de apertura que
/// impide arrancar a BLACKBOX (ver `main.rs::open_database`), asi que tiene un
/// tipo propio para poder distinguirlo de los demas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherSchemaVersion {
    pub found: i64,
}

impl fmt::Display for OtherSchemaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "la base tiene el esquema version {} y BLACKBOX usa la version \
             {SCHEMA_VERSION}: es una base de otra version de BLACKBOX",
            self.found
        )
    }
}

impl std::error::Error for OtherSchemaVersion {}

pub struct IncidentDb {
    conn: Connection,
}

impl IncidentDb {
    /// Abre la base en `path`, o la crea con la tabla `incidents` si no
    /// existe. Si la base es de otra version del esquema, el `Err` lleva un
    /// `OtherSchemaVersion`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("no se pudo crear el directorio {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("no se pudo abrir la base {}", path.display()))?;
        Self::init(conn).with_context(|| format!("base {}", path.display()))
    }

    fn init(conn: Connection) -> Result<Self> {
        // La version se mira antes de cambiar nada, para no tocar una base de
        // otra version ni siquiera con los PRAGMA.
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("no se pudo leer PRAGMA user_version")?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(OtherSchemaVersion { found: version }.into());
        }

        // WAL deja que un lector (VORTEX-57) consulte mientras BLACKBOX
        // escribe. Una base en memoria responde `memory`, y no es un error.
        let journal_mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .context("no se pudo activar PRAGMA journal_mode = WAL")?;
        if !journal_mode.eq_ignore_ascii_case("wal") && !journal_mode.eq_ignore_ascii_case("memory")
        {
            tracing::warn!(
                journal_mode,
                "la base no quedo en modo WAL: un lector puede bloquear las escrituras"
            );
        }
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("no se pudo fijar PRAGMA synchronous = NORMAL")?;

        // Las tablas y la version van en la misma transaccion: una base no
        // puede quedar con la tabla creada y la version vieja, ni al reves. Una
        // base anterior solo necesita las tablas que le faltan, y conserva sus
        // filas. Todas las sentencias son `IF NOT EXISTS`.
        let missing = match version {
            0 => format!("{CREATE_INCIDENTS}\n{CREATE_CLIPS}\n{CREATE_ATTENTIONS}"),
            1 => format!("{CREATE_CLIPS}\n{CREATE_ATTENTIONS}"),
            2 => CREATE_ATTENTIONS.to_string(),
            _ => String::new(),
        };
        if version != SCHEMA_VERSION {
            conn.execute_batch(&format!(
                "BEGIN;\n{missing}\nPRAGMA user_version = {SCHEMA_VERSION};\nCOMMIT;"
            ))
            .with_context(|| {
                format!("no se pudo crear o migrar la base de la version {version} a la {SCHEMA_VERSION}")
            })?;
        }
        Ok(Self { conn })
    }

    /// Inserta la fila de un incidente nuevo, con `closed_at_ms` y
    /// `close_reason` en `NULL`. Si ya existe una fila con ese `incident_id`,
    /// no la cambia: la primera apertura es la que vale.
    pub fn record_opened(&self, opened: &IncidentOpened) -> Result<OpenOutcome> {
        // `ON CONFLICT ... DO NOTHING` y no `INSERT OR REPLACE` ni un UPSERT:
        // una apertura repetida o inyectada no puede pisar la fila original.
        // Tampoco `INSERT OR IGNORE`, que ademas callaria un NOT NULL violado.
        let inserted = self
            .conn
            .execute(
                "INSERT INTO incidents
                    (incident_id, opened_at_ms, camera_id, zone_id, track_id,
                     class, rule, command)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (incident_id) DO NOTHING",
                params![
                    opened.incident_id,
                    to_sql_integer(opened.timestamp_ms, "timestamp_ms")?,
                    opened.camera_id,
                    opened.zone_id,
                    to_sql_integer(opened.track_id, "track_id")?,
                    opened.class,
                    opened.rule,
                    opened.command,
                ],
            )
            .with_context(|| format!("no se pudo guardar la apertura {}", opened.incident_id))?;

        Ok(if inserted == 0 {
            OpenOutcome::AlreadyExists
        } else {
            OpenOutcome::Inserted
        })
    }

    /// Completa `closed_at_ms` y `close_reason` de la fila del incidente,
    /// solo si todavia estaba abierta.
    pub fn record_closed(&self, closed: &IncidentClosed) -> Result<CloseOutcome> {
        let reason = close_reason_name(closed)?;
        // `closed_at_ms IS NULL` evita que un cierre repetido o inyectado
        // reescriba la hora de un incidente que ya estaba cerrado.
        let updated = self
            .conn
            .execute(
                "UPDATE incidents
                 SET closed_at_ms = ?2, close_reason = ?3
                 WHERE incident_id = ?1 AND closed_at_ms IS NULL",
                params![
                    closed.incident_id,
                    to_sql_integer(closed.timestamp_ms, "timestamp_ms")?,
                    reason,
                ],
            )
            .with_context(|| format!("no se pudo guardar el cierre {}", closed.incident_id))?;
        if updated > 0 {
            return Ok(CloseOutcome::Closed);
        }

        let exists = self
            .conn
            .query_row(
                "SELECT 1 FROM incidents WHERE incident_id = ?1",
                params![closed.incident_id],
                |_| Ok(()),
            )
            .optional()
            .with_context(|| format!("no se pudo buscar el incidente {}", closed.incident_id))?
            .is_some();
        Ok(if exists {
            CloseOutcome::AlreadyClosed
        } else {
            CloseOutcome::UnknownIncident
        })
    }

    /// Los `incident_id` de los incidentes que siguen abiertos
    /// (`closed_at_ms IS NULL`), del mas viejo al mas nuevo. Son los que hay
    /// que cerrar cuando VORTEX anuncia que volvio a arrancar.
    pub fn open_incident_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT incident_id FROM incidents
                 WHERE closed_at_ms IS NULL
                 ORDER BY opened_at_ms, incident_id",
            )
            .context("no se pudo preparar la busqueda de incidentes abiertos")?;
        let ids = stmt
            .query_map([], |row| row.get(0))
            .context("no se pudieron buscar los incidentes abiertos")?
            .collect::<rusqlite::Result<Vec<String>>>()
            .context("no se pudieron leer los incidentes abiertos")?;
        Ok(ids)
    }

    /// Guarda el resultado del clip de un incidente. Si el incidente ya tiene
    /// fila, no la cambia: el primer registro es el que vale (igual que
    /// `record_opened`).
    pub fn record_clip(&self, event: &ClipEvent, recorded_at_ms: u64) -> Result<ClipOutcome> {
        let (incident_id, status, path, sha256, reason, from_ms, to_ms) = match event {
            ClipEvent::ClipSealed(sealed) => (
                &sealed.incident_id,
                "sealed",
                Some(sealed.path.as_str()),
                Some(sealed.sha256.as_str()),
                None,
                sealed.from_ms,
                sealed.to_ms,
            ),
            ClipEvent::ClipUnavailable(unavailable) => (
                &unavailable.incident_id,
                "unavailable",
                None,
                None,
                Some(unavailable.reason.name()?),
                unavailable.from_ms,
                unavailable.to_ms,
            ),
        };
        let inserted = self
            .conn
            .execute(
                "INSERT INTO clips
                    (incident_id, status, path, sha256, reason, from_ms, to_ms, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (incident_id) DO NOTHING",
                params![
                    incident_id,
                    status,
                    path,
                    sha256,
                    reason,
                    to_sql_integer(from_ms, "from_ms")?,
                    to_sql_integer(to_ms, "to_ms")?,
                    to_sql_integer(recorded_at_ms, "recorded_at_ms")?,
                ],
            )
            .with_context(|| format!("no se pudo guardar el clip de {incident_id}"))?;
        Ok(if inserted == 0 {
            ClipOutcome::AlreadyExists
        } else {
            ClipOutcome::Inserted
        })
    }

    /// Guarda la atencion de un incidente. Si el incidente ya tiene una, no la
    /// cambia: la primera atencion es la que vale (igual que `record_opened`).
    ///
    /// No exige que el incidente este en `incidents`: PULSE puede haber
    /// atendido uno que la base no recibio. El resultado lo distingue para
    /// que el llamador lo avise.
    pub fn record_attention(&self, attention: &AttentionSigned) -> Result<AttentionOutcome> {
        let inserted = self
            .conn
            .execute(
                "INSERT INTO attentions
                    (incident_id, operator_id, person_id, note, signed_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (incident_id) DO NOTHING",
                params![
                    attention.incident_id,
                    attention.operator_id,
                    attention.person_id,
                    attention.note,
                    to_sql_integer(attention.timestamp_ms, "timestamp_ms")?,
                ],
            )
            .with_context(|| {
                format!(
                    "no se pudo guardar la atencion de {}",
                    attention.incident_id
                )
            })?;
        if inserted == 0 {
            return Ok(AttentionOutcome::AlreadyExists);
        }
        let known = self
            .conn
            .query_row(
                "SELECT 1 FROM incidents WHERE incident_id = ?1",
                params![attention.incident_id],
                |_| Ok(()),
            )
            .optional()
            .with_context(|| format!("no se pudo buscar el incidente {}", attention.incident_id))?
            .is_some();
        Ok(if known {
            AttentionOutcome::Inserted
        } else {
            AttentionOutcome::InsertedWithoutIncident
        })
    }

    /// Los incidentes sin fila en `clips` que se abrieron en `min_open_ms` o
    /// despues, del mas viejo al mas nuevo. Son los cortes que quedaron
    /// pendientes cuando BLACKBOX se cayo (ADR-10, Decision 6).
    pub fn incidents_without_clip_since(&self, min_open_ms: u64) -> Result<Vec<UnclippedIncident>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.incident_id, i.camera_id, i.opened_at_ms, i.closed_at_ms
                 FROM incidents i
                 WHERE i.opened_at_ms >= ?1
                   AND NOT EXISTS (SELECT 1 FROM clips c WHERE c.incident_id = i.incident_id)
                 ORDER BY i.opened_at_ms, i.incident_id",
            )
            .context("no se pudo preparar la busqueda de cortes pendientes")?;
        let rows = stmt
            .query_map(
                params![to_sql_integer(min_open_ms, "min_open_ms")?],
                |row| {
                    let opened: i64 = row.get(2)?;
                    let closed: Option<i64> = row.get(3)?;
                    Ok(UnclippedIncident {
                        incident_id: row.get(0)?,
                        camera_id: row.get(1)?,
                        opened_at_ms: u64::try_from(opened).unwrap_or(0),
                        closed_at_ms: closed.map(|ms| u64::try_from(ms).unwrap_or(0)),
                    })
                },
            )
            .context("no se pudieron buscar los cortes pendientes")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("no se pudieron leer los cortes pendientes")?;
        Ok(rows)
    }

    /// Cuantos incidentes sin fila en `clips` se abrieron antes de
    /// `min_open_ms`: sus segmentos ya no existen, no se cortan.
    pub fn count_incidents_without_clip_before(&self, min_open_ms: u64) -> Result<u64> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM incidents i
                 WHERE i.opened_at_ms < ?1
                   AND NOT EXISTS (SELECT 1 FROM clips c WHERE c.incident_id = i.incident_id)",
                params![to_sql_integer(min_open_ms, "min_open_ms")?],
                |row| row.get(0),
            )
            .context("no se pudieron contar los incidentes viejos sin clip")?;
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

/// Un incidente que todavia no tiene fila en `clips`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnclippedIncident {
    pub incident_id: String,
    pub camera_id: String,
    pub opened_at_ms: u64,
    /// `None` mientras el incidente sigue abierto.
    pub closed_at_ms: Option<u64>,
}

/// SQLite guarda enteros con signo de 64 bits. Un valor que no entra da
/// error en vez de guardarse truncado o negativo.
fn to_sql_integer(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value)
        .with_context(|| format!("{field} = {value} no entra en un INTEGER de SQLite"))
}

/// El texto del motivo sale de la serializacion de `common::messages`, el
/// mismo que va en el campo `reason` del log, y no de una lista repetida aca.
fn close_reason_name(closed: &IncidentClosed) -> Result<String> {
    match serde_json::to_value(closed.reason).context("no se pudo serializar el motivo")? {
        serde_json::Value::String(name) => Ok(name),
        other => bail!("el motivo de cierre no se serializa como texto: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::messages::CloseReason;
    use std::path::PathBuf;

    /// Ruta de base propia de cada test, sin la base ni sus archivos `-wal` y
    /// `-shm` de una corrida anterior.
    fn fresh_db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_db_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    fn opened(id: &str) -> IncidentOpened {
        IncidentOpened {
            incident_id: id.to_string(),
            track_id: 7,
            zone_id: 3,
            camera_id: "cam_industrial_01".to_string(),
            class: "no_helmet".to_string(),
            rule: "no_helmet_red_emergency".to_string(),
            command: "emergency_stop".to_string(),
            timestamp_ms: 1_700_000_000_000,
            zone: None,
            violations: Vec::new(),
        }
    }

    fn closed(id: &str, timestamp_ms: u64, reason: CloseReason) -> IncidentClosed {
        IncidentClosed {
            incident_id: id.to_string(),
            timestamp_ms,
            reason,
            violations: Vec::new(),
        }
    }

    /// Una fila con los diez campos, en el orden de la tabla.
    #[derive(Debug, PartialEq, Eq)]
    struct Row {
        incident_id: String,
        opened_at_ms: i64,
        closed_at_ms: Option<i64>,
        close_reason: Option<String>,
        camera_id: String,
        zone_id: u32,
        track_id: i64,
        class: String,
        rule: String,
        command: String,
    }

    fn rows(db: &IncidentDb) -> Vec<Row> {
        let mut stmt = db
            .conn
            .prepare(
                "SELECT incident_id, opened_at_ms, closed_at_ms, close_reason, camera_id,
                        zone_id, track_id, class, rule, command
                 FROM incidents ORDER BY incident_id",
            )
            .expect("preparar SELECT");
        stmt.query_map([], |r| {
            Ok(Row {
                incident_id: r.get(0)?,
                opened_at_ms: r.get(1)?,
                closed_at_ms: r.get(2)?,
                close_reason: r.get(3)?,
                camera_id: r.get(4)?,
                zone_id: r.get(5)?,
                track_id: r.get(6)?,
                class: r.get(7)?,
                rule: r.get(8)?,
                command: r.get(9)?,
            })
        })
        .expect("consultar")
        .collect::<rusqlite::Result<_>>()
        .expect("leer filas")
    }

    fn open_row(o: &IncidentOpened) -> Row {
        Row {
            incident_id: o.incident_id.clone(),
            opened_at_ms: i64::try_from(o.timestamp_ms).expect("entra en i64"),
            closed_at_ms: None,
            close_reason: None,
            camera_id: o.camera_id.clone(),
            zone_id: o.zone_id,
            track_id: i64::try_from(o.track_id).expect("entra en i64"),
            class: o.class.clone(),
            rule: o.rule.clone(),
            command: o.command.clone(),
        }
    }

    #[test]
    fn an_opened_inserts_one_row_with_the_message_values_and_no_close() {
        let db = IncidentDb::open(&fresh_db_path("apertura.db")).expect("abrir");
        let o = IncidentOpened {
            incident_id: "inc-a".to_string(),
            track_id: 42,
            zone_id: 9,
            camera_id: "cam_patio_02".to_string(),
            class: "no_vest".to_string(),
            rule: "no_vest_yellow_warning".to_string(),
            command: "warning".to_string(),
            timestamp_ms: 1_793_888_662_151,
            zone: None,
            violations: Vec::new(),
        };

        assert_eq!(
            db.record_opened(&o).expect("guardar"),
            OpenOutcome::Inserted
        );
        assert_eq!(rows(&db), vec![open_row(&o)]);
    }

    #[test]
    fn a_closed_completes_only_its_row_with_the_close_timestamp() {
        let db = IncidentDb::open(&fresh_db_path("cierre.db")).expect("abrir");
        db.record_opened(&opened("inc-a")).expect("abrir a");
        db.record_opened(&opened("inc-b")).expect("abrir b");

        let outcome = db
            .record_closed(&closed("inc-a", 1_700_000_002_000, CloseReason::EntityLost))
            .expect("cerrar");

        assert_eq!(outcome, CloseOutcome::Closed);
        let mut expected_a = open_row(&opened("inc-a"));
        expected_a.closed_at_ms = Some(1_700_000_002_000);
        expected_a.close_reason = Some("entity_lost".to_string());
        assert_eq!(rows(&db), vec![expected_a, open_row(&opened("inc-b"))]);
    }

    #[test]
    fn open_incident_ids_lists_only_the_open_ones_oldest_first() {
        let db = IncidentDb::open(&fresh_db_path("abiertos.db")).expect("abrir");
        let mut newer = opened("inc-nuevo");
        newer.timestamp_ms += 5_000;
        db.record_opened(&newer).expect("apertura");
        db.record_opened(&opened("inc-viejo")).expect("apertura");
        db.record_opened(&opened("inc-cerrado")).expect("apertura");
        db.record_closed(&closed(
            "inc-cerrado",
            1_700_000_002_000,
            CloseReason::LeftZone,
        ))
        .expect("cierre");

        assert_eq!(
            db.open_incident_ids().expect("consultar"),
            vec!["inc-viejo".to_string(), "inc-nuevo".to_string()]
        );
    }

    #[test]
    fn a_second_close_does_not_change_the_row() {
        let db = IncidentDb::open(&fresh_db_path("doble_cierre.db")).expect("abrir");
        db.record_opened(&opened("inc-a")).expect("abrir");
        db.record_closed(&closed("inc-a", 1_700_000_002_000, CloseReason::LeftZone))
            .expect("primer cierre");
        let before = rows(&db);

        let outcome = db
            .record_closed(&closed("inc-a", 1_700_000_009_000, CloseReason::EntityLost))
            .expect("segundo cierre");

        assert_eq!(outcome, CloseOutcome::AlreadyClosed);
        assert_eq!(rows(&db), before);
    }

    #[test]
    fn closing_an_unknown_incident_changes_nothing_and_is_not_an_error() {
        let db = IncidentDb::open(&fresh_db_path("cierre_desconocido.db")).expect("abrir");
        db.record_opened(&opened("inc-a")).expect("abrir");
        let before = rows(&db);

        let outcome = db
            .record_closed(&closed("inc-x", 1_700_000_002_000, CloseReason::LeftZone))
            .expect("no es un error");

        assert_eq!(outcome, CloseOutcome::UnknownIncident);
        assert_eq!(rows(&db), before);
    }

    #[test]
    fn a_repeated_open_keeps_the_first_row() {
        let db = IncidentDb::open(&fresh_db_path("doble_apertura.db")).expect("abrir");
        let first = opened("inc-a");
        let mut second = opened("inc-a");
        second.timestamp_ms = 1_700_000_005_000;
        second.zone_id = 1;
        second.rule = "otra_regla".to_string();
        second.command = "warning".to_string();

        db.record_opened(&first).expect("primera");
        let outcome = db.record_opened(&second).expect("segunda");

        assert_eq!(outcome, OpenOutcome::AlreadyExists);
        assert_eq!(rows(&db), vec![open_row(&first)]);
    }

    #[test]
    fn text_from_outside_is_stored_verbatim_as_a_parameter() {
        let db = IncidentDb::open(&fresh_db_path("texto_hostil.db")).expect("abrir");
        let mut o = opened("inc-'); DROP TABLE incidents; --");
        o.rule = "regla'\"; DELETE FROM incidents; --".to_string();

        db.record_opened(&o).expect("guardar");
        assert_eq!(rows(&db), vec![open_row(&o)]);
    }

    #[test]
    fn a_value_that_does_not_fit_in_an_sqlite_integer_is_an_error_and_writes_nothing() {
        let db = IncidentDb::open(&fresh_db_path("entero_grande.db")).expect("abrir");
        let mut o = opened("inc-a");
        o.track_id = u64::MAX;

        assert!(db.record_opened(&o).is_err());
        assert!(rows(&db).is_empty());
    }

    #[test]
    fn closing_and_reopening_the_file_keeps_the_rows() {
        let path = fresh_db_path("reabrir.db");
        {
            let db = IncidentDb::open(&path).expect("abrir");
            db.record_opened(&opened("inc-a")).expect("abrir a");
            db.record_closed(&closed("inc-a", 1_700_000_002_000, CloseReason::LeftZone))
                .expect("cerrar a");
            db.record_opened(&opened("inc-b")).expect("abrir b");
        }

        let db = IncidentDb::open(&path).expect("reabrir");
        let mut expected_a = open_row(&opened("inc-a"));
        expected_a.closed_at_ms = Some(1_700_000_002_000);
        expected_a.close_reason = Some("left_zone".to_string());
        assert_eq!(rows(&db), vec![expected_a, open_row(&opened("inc-b"))]);
    }

    #[test]
    fn a_new_file_gets_schema_version_3_wal_and_the_three_tables() {
        let db = IncidentDb::open(&fresh_db_path("esquema.db")).expect("abrir");

        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("user_version");
        let journal_mode: String = db
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .expect("journal_mode");
        let tables: Vec<String> = db
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("preparar")
            .query_map([], |r| r.get(0))
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("leer");

        assert_eq!(version, 3);
        assert_eq!(journal_mode, "wal");
        assert_eq!(
            tables,
            vec![
                "attentions".to_string(),
                "clips".to_string(),
                "incidents".to_string()
            ]
        );
    }

    /// Crea una base como la dejaba BLACKBOX antes de VORTEX-32a: version 1,
    /// sin la tabla `clips`, con dos incidentes.
    fn version_1_database(name: &str) -> PathBuf {
        let path = fresh_db_path(name);
        let conn = Connection::open(&path).expect("crear");
        conn.execute_batch(CREATE_INCIDENTS).expect("tabla v1");
        conn.execute_batch(
            "INSERT INTO incidents VALUES ('inc-a', 1700000000000, 1700000002000, 'left_zone',
                 'cam_industrial_01', 3, 7, 'no_helmet', 'r', 'emergency_stop');
             INSERT INTO incidents VALUES ('inc-b', 1700000005000, NULL, NULL,
                 'cam_industrial_01', 3, 8, 'no_vest', 'r', 'warning');",
        )
        .expect("filas v1");
        conn.pragma_update(None, "user_version", 1)
            .expect("version 1");
        path
    }

    #[test]
    fn a_version_1_database_is_migrated_to_3_and_keeps_its_rows() {
        let path = version_1_database("migracion.db");

        let db = IncidentDb::open(&path).expect("abrir y migrar");

        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, 3);
        let ids: Vec<String> = rows(&db).into_iter().map(|r| r.incident_id).collect();
        assert_eq!(ids, vec!["inc-a".to_string(), "inc-b".to_string()]);
        let clips: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM clips", [], |r| r.get(0))
            .expect("la tabla clips existe");
        assert_eq!(clips, 0);
        // Y se puede usar: la migracion no deja la base a medias.
        db.record_clip(&sealed_event("inc-a"), 1_700_000_100_000)
            .expect("guardar clip");
        db.record_attention(&attention("inc-a", Some("p-1"), None))
            .expect("guardar atencion");
    }

    /// Una base como la dejaba BLACKBOX antes de VORTEX-34: version 2, con un
    /// incidente y su clip.
    fn version_2_database(name: &str) -> PathBuf {
        let path = version_1_database(name);
        let conn = Connection::open(&path).expect("reabrir");
        conn.execute_batch(CREATE_CLIPS).expect("tabla v2");
        conn.execute_batch(
            "INSERT INTO clips VALUES ('inc-a', 'unavailable', NULL, NULL, 'no_segments',
                 1, 2, 3);",
        )
        .expect("fila v2");
        conn.pragma_update(None, "user_version", 2)
            .expect("version 2");
        path
    }

    #[test]
    fn a_version_2_database_is_migrated_to_3_and_keeps_its_rows() {
        let path = version_2_database("migracion_v2.db");

        let db = IncidentDb::open(&path).expect("abrir y migrar");

        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, 3);
        let ids: Vec<String> = rows(&db).into_iter().map(|r| r.incident_id).collect();
        assert_eq!(ids, vec!["inc-a".to_string(), "inc-b".to_string()]);
        let clips: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM clips", [], |r| r.get(0))
            .expect("la tabla clips conserva su fila");
        assert_eq!(clips, 1);
        let attentions: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM attentions", [], |r| r.get(0))
            .expect("la tabla attentions existe");
        assert_eq!(attentions, 0);
    }

    fn attention(
        incident_id: &str,
        person_id: Option<&str>,
        note: Option<&str>,
    ) -> AttentionSigned {
        AttentionSigned {
            incident_id: incident_id.to_string(),
            operator_id: "op-01".to_string(),
            person_id: person_id.map(str::to_string),
            note: note.map(str::to_string),
            timestamp_ms: 1_794_500_000_000,
        }
    }

    type AttentionRow = (String, String, Option<String>, Option<String>, i64);

    fn attention_rows(db: &IncidentDb) -> Vec<AttentionRow> {
        db.conn
            .prepare(
                "SELECT incident_id, operator_id, person_id, note, signed_at_ms
                 FROM attentions ORDER BY incident_id",
            )
            .expect("preparar")
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("leer")
    }

    #[test]
    fn an_attention_inserts_one_row_with_the_message_values() {
        let db = IncidentDb::open(&fresh_db_path("atencion.db")).expect("abrir");
        db.record_opened(&opened("inc-a")).expect("abrir incidente");

        let outcome = db
            .record_attention(&attention("inc-a", Some("p-17"), Some("Se le dio casco")))
            .expect("guardar");

        assert_eq!(outcome, AttentionOutcome::Inserted);
        assert_eq!(
            attention_rows(&db),
            vec![(
                "inc-a".to_string(),
                "op-01".to_string(),
                Some("p-17".to_string()),
                Some("Se le dio casco".to_string()),
                1_794_500_000_000
            )]
        );
    }

    #[test]
    fn an_attention_without_person_or_note_stores_nulls() {
        let db = IncidentDb::open(&fresh_db_path("atencion_null.db")).expect("abrir");

        db.record_attention(&attention("inc-a", None, None))
            .expect("guardar");

        let rows = attention_rows(&db);
        assert_eq!(rows[0].2, None);
        assert_eq!(rows[0].3, None);
    }

    #[test]
    fn a_second_attention_of_the_same_incident_does_not_change_the_row() {
        let db = IncidentDb::open(&fresh_db_path("atencion_repetida.db")).expect("abrir");
        db.record_attention(&attention("inc-a", Some("p-1"), Some("primera")))
            .expect("primera");

        let second = AttentionSigned {
            operator_id: "op-02".to_string(),
            timestamp_ms: 1_794_500_999_000,
            ..attention("inc-a", Some("p-2"), Some("segunda"))
        };
        let outcome = db.record_attention(&second).expect("segunda");

        assert_eq!(outcome, AttentionOutcome::AlreadyExists);
        assert_eq!(
            attention_rows(&db),
            vec![(
                "inc-a".to_string(),
                "op-01".to_string(),
                Some("p-1".to_string()),
                Some("primera".to_string()),
                1_794_500_000_000
            )]
        );
    }

    #[test]
    fn an_attention_of_an_incident_the_database_does_not_have_is_stored_and_reported() {
        let db = IncidentDb::open(&fresh_db_path("atencion_sin_incidente.db")).expect("abrir");

        let outcome = db
            .record_attention(&attention("inc-que-no-esta", None, None))
            .expect("guardar");

        assert_eq!(outcome, AttentionOutcome::InsertedWithoutIncident);
        assert_eq!(attention_rows(&db).len(), 1);
    }

    #[test]
    fn text_from_outside_in_an_attention_is_stored_verbatim_as_a_parameter() {
        let db = IncidentDb::open(&fresh_db_path("atencion_texto.db")).expect("abrir");
        let hostile = "'); DROP TABLE attentions; --";

        db.record_attention(&attention("inc-a", Some(hostile), Some(hostile)))
            .expect("guardar");

        let rows = attention_rows(&db);
        assert_eq!(rows[0].2.as_deref(), Some(hostile));
        assert_eq!(rows[0].3.as_deref(), Some(hostile));
    }

    #[test]
    fn a_value_that_does_not_fit_an_sqlite_integer_writes_no_attention() {
        let db = IncidentDb::open(&fresh_db_path("atencion_grande.db")).expect("abrir");
        let huge = AttentionSigned {
            timestamp_ms: u64::MAX,
            ..attention("inc-a", None, None)
        };

        assert!(db.record_attention(&huge).is_err());
        assert!(attention_rows(&db).is_empty());
    }

    #[test]
    fn a_migrated_database_opens_again_without_changes() {
        let path = version_1_database("migracion_dos_veces.db");
        IncidentDb::open(&path).expect("migrar");
        let db = IncidentDb::open(&path).expect("reabrir");
        assert_eq!(rows(&db).len(), 2);
    }

    fn sealed_event(id: &str) -> ClipEvent {
        ClipEvent::ClipSealed(crate::clips::ClipSealed {
            incident_id: id.to_string(),
            camera_id: "cam_industrial_01".to_string(),
            path: format!("clips/{id}.mp4"),
            sha256: "a".repeat(64),
            from_ms: 1_699_999_990_000,
            to_ms: 1_700_000_030_000,
        })
    }

    fn unavailable_event(id: &str) -> ClipEvent {
        ClipEvent::ClipUnavailable(crate::clips::ClipUnavailable {
            incident_id: id.to_string(),
            camera_id: "cam_industrial_01".to_string(),
            reason: crate::clips::Reason::MissingSegments,
            from_ms: 1_699_999_985_000,
            to_ms: 1_700_000_017_000,
        })
    }

    /// Las filas de `clips`: todo menos `recorded_at_ms`.
    #[allow(clippy::type_complexity)]
    fn clip_rows(
        db: &IncidentDb,
    ) -> Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
    )> {
        db.conn
            .prepare(
                "SELECT incident_id, status, path, sha256, reason, from_ms, to_ms, recorded_at_ms
                 FROM clips ORDER BY incident_id",
            )
            .expect("preparar")
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("leer")
    }

    #[test]
    fn a_sealed_and_an_unavailable_clip_fill_only_their_own_columns() {
        let db = IncidentDb::open(&fresh_db_path("clips_filas.db")).expect("abrir");
        db.record_clip(&sealed_event("inc-a"), 11).expect("sealed");
        db.record_clip(&unavailable_event("inc-b"), 22)
            .expect("unavailable");

        assert_eq!(
            clip_rows(&db),
            vec![
                (
                    "inc-a".to_string(),
                    "sealed".to_string(),
                    Some("clips/inc-a.mp4".to_string()),
                    Some("a".repeat(64)),
                    None,
                    1_699_999_990_000,
                    1_700_000_030_000,
                    11
                ),
                (
                    "inc-b".to_string(),
                    "unavailable".to_string(),
                    None,
                    None,
                    Some("missing_segments".to_string()),
                    1_699_999_985_000,
                    1_700_000_017_000,
                    22
                ),
            ]
        );
    }

    #[test]
    fn a_second_clip_record_for_the_same_incident_does_not_change_the_row() {
        let db = IncidentDb::open(&fresh_db_path("clips_doble.db")).expect("abrir");
        assert_eq!(
            db.record_clip(&sealed_event("inc-a"), 11).expect("primero"),
            ClipOutcome::Inserted
        );
        let before = clip_rows(&db);

        let again = db
            .record_clip(&unavailable_event("inc-a"), 99)
            .expect("segundo");

        assert_eq!(again, ClipOutcome::AlreadyExists);
        assert_eq!(clip_rows(&db), before);
    }

    #[test]
    fn pending_clips_are_the_incidents_without_a_clip_opened_inside_the_window() {
        let db = IncidentDb::open(&fresh_db_path("clips_pendientes.db")).expect("abrir");
        let open_at = |id: &str, ms: u64| {
            let mut o = opened(id);
            o.timestamp_ms = ms;
            db.record_opened(&o).expect("abrir");
        };
        open_at("inc-viejo", 1_000);
        open_at("inc-limite", 5_000);
        open_at("inc-con-clip", 6_000);
        open_at("inc-reciente", 7_000);
        db.record_closed(&closed("inc-reciente", 8_000, CloseReason::LeftZone))
            .expect("cerrar");
        db.record_clip(&sealed_event("inc-con-clip"), 1)
            .expect("clip");
        db.record_clip(&unavailable_event("inc-viejo"), 1)
            .expect("clip");

        let pending = db.incidents_without_clip_since(5_000).expect("consultar");

        let summary: Vec<(String, u64, Option<u64>)> = pending
            .into_iter()
            .map(|p| (p.incident_id, p.opened_at_ms, p.closed_at_ms))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("inc-limite".to_string(), 5_000, None),
                ("inc-reciente".to_string(), 7_000, Some(8_000)),
            ]
        );
        // Los sin clip anteriores al limite solo se cuentan.
        assert_eq!(
            db.count_incidents_without_clip_before(5_000)
                .expect("contar"),
            0
        );
        assert_eq!(
            db.count_incidents_without_clip_before(5_001)
                .expect("contar"),
            1
        );
    }

    #[test]
    fn a_database_with_another_schema_version_is_rejected() {
        let path = fresh_db_path("version_4.db");
        {
            let conn = Connection::open(&path).expect("crear");
            conn.pragma_update(None, "user_version", 4)
                .expect("fijar version");
        }

        let err = match IncidentDb::open(&path) {
            Ok(_) => panic!("una base version 4 no se debe abrir"),
            Err(err) => err,
        };
        assert_eq!(
            err.downcast_ref::<OtherSchemaVersion>(),
            Some(&OtherSchemaVersion { found: 4 }),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("version 4"), "{err:#}");
    }
}
