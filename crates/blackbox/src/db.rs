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

use common::messages::{IncidentClosed, IncidentOpened};

/// Version del esquema, guardada en `PRAGMA user_version`. Una base recien
/// creada por SQLite tiene 0. Si un ticket futuro cambia la tabla, sube este
/// numero y agrega la migracion desde el anterior.
pub const SCHEMA_VERSION: i64 = 1;

/// Las otras tablas (clips, padron, atencion) se crean con sus propios
/// tickets: VORTEX-32, VORTEX-33 y VORTEX-34.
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

/// Que paso al guardar una apertura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOutcome {
    Inserted,
    /// Ya habia una fila con ese `incident_id`; quedo como estaba.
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
        if version != 0 && version != SCHEMA_VERSION {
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

        if version == 0 {
            // La tabla y la version van en la misma transaccion: una base no
            // puede quedar con la tabla creada y la version en 0, ni al reves.
            conn.execute_batch(&format!(
                "BEGIN;\n{CREATE_INCIDENTS}\nPRAGMA user_version = {SCHEMA_VERSION};\nCOMMIT;"
            ))
            .context("no se pudo crear la tabla incidents")?;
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
        }
    }

    fn closed(id: &str, timestamp_ms: u64, reason: CloseReason) -> IncidentClosed {
        IncidentClosed {
            incident_id: id.to_string(),
            timestamp_ms,
            reason,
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
    fn a_new_file_gets_schema_version_1_wal_and_only_the_incidents_table() {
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

        assert_eq!(version, 1);
        assert_eq!(journal_mode, "wal");
        assert_eq!(tables, vec!["incidents".to_string()]);
    }

    #[test]
    fn a_database_with_another_schema_version_is_rejected() {
        let path = fresh_db_path("version_2.db");
        {
            let conn = Connection::open(&path).expect("crear");
            conn.pragma_update(None, "user_version", 2)
                .expect("fijar version");
        }

        let err = match IncidentDb::open(&path) {
            Ok(_) => panic!("una base version 2 no se debe abrir"),
            Err(err) => err,
        };
        assert_eq!(
            err.downcast_ref::<OtherSchemaVersion>(),
            Some(&OtherSchemaVersion { found: 2 }),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("version 2"), "{err:#}");
    }
}
