//! El clip de cada incidente: cuando se corta, que segmentos entran, como se
//! corta y como queda firmado (ADR-10, Decisiones 3 a 6).
//!
//! El grabador (`crates/recorder`) deja en `segments/<camera_id>/` los ultimos
//! 5 minutos de cada camara. Cuando un incidente cumple su ventana, BLACKBOX
//! junta los segmentos que la cubren con `ffmpeg`, sin recodificar, en
//! `clips/<incident_id>.mp4`, y firma en el log un `clip_sealed` con el SHA-256
//! del archivo. Si no puede, firma un `clip_unavailable` con el motivo. Cada
//! incidente termina con uno de los dos y nunca con los dos.
//!
//! ## La ventana
//!
//! Con `open` y `close` (la hora de la apertura y del cierre, de VORTEX o del
//! `engine_restarted` de BLACKBOX):
//!
//! ```text
//! from = open - 15 s
//! to   = min(close + 15 s, from + 120 s)    si esta cerrado
//! to   = from + 120 s                        si sigue abierto
//! el corte vence en to + 10 s
//! ```
//!
//! Los 10 s finales dejan que el segmento que contiene `to` este terminado.
//! Un incidente abierto se corta igual cuando vence su tope. Todas estas
//! cuentas reciben la hora actual como argumento: no leen el reloj, para poder
//! probarlas sin esperar.
//!
//! ## Que segmentos entran
//!
//! No se corta un clip parcial: un video con huecos no prueba lo que paso en
//! el hueco. `select_segments` devuelve `missing_segments` si falta el
//! principio, si el ultimo que entra todavia se esta escribiendo, o si entre
//! dos segmentos seguidos hay mas de 10 s (el umbral con el que el grabador
//! avisa que una camara dejo de grabar).
//!
//! ## El archivo final solo aparece completo, y ya en disco
//!
//! El video se escribe primero en `clips/.<incident_id>.mp4.part` y recien
//! despues se renombra a `clips/<incident_id>.mp4`. Quien lea
//! `clips/<incident_id>.mp4` (PULSE, VORTEX-32b) sabe que esta completo. El
//! orden en `Cutter::cut` es este, y no se puede cambiar:
//!
//! 1. `ffmpeg` termina bien;
//! 2. `sync_all` del `.part`;
//! 3. SHA-256 del `.part`;
//! 4. renombre a `<incident_id>.mp4`;
//! 5. `fsync` del directorio `clips/`;
//! 6. recien ahi la linea firmada `clip_sealed` y la fila.
//!
//! Sin el paso 2, un corte de energia despues del renombre puede dejar el
//! nombre final apuntando a un archivo vacio o truncado; sin el 5, puede
//! dejar el renombre sin hacer. Si falla el 2 o el 5 el motivo es `io_error`
//! y se borra lo que haya quedado (el `.part` o el `.mp4`). Los temporales se
//! borran siempre, salio bien o mal. Un clip que ya existe nunca se pisa: si
//! BLACKBOX se cayo entre el renombre y la firma, se sella el archivo que
//! quedo.
//!
//! ## Nombres de afuera
//!
//! `incident_id` y `camera_id` llegan de VORTEX y terminan en rutas del disco.
//! Antes de tocar el disco se exige `[A-Za-z0-9_-]{1,64}`
//! (`common::clips::is_valid_name`, la misma validacion que usa PULSE).

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use common::clips::{clip_path, is_valid_name};
use common::segments::segment_time_ms;

use crate::db::{IncidentDb, UnclippedIncident};
use crate::logger;

// El directorio y el nombre del clip los comparte PULSE: se definen una sola
// vez en `common::clips` y se reexportan para quien ya las importa de aca.
pub use common::clips::{CLIPS_DIR_ENV, DEFAULT_CLIPS_DIR};

/// Segundos de video anteriores a la apertura del incidente.
pub const PRE_ROLL_MS: u64 = 15_000;
/// Segundos de video posteriores al cierre del incidente.
pub const POST_ROLL_MS: u64 = 15_000;
/// Largo maximo de la ventana, contado desde `from`.
pub const MAX_WINDOW_MS: u64 = 120_000;
/// Espera despues de `to` para que el segmento que lo contiene este terminado.
/// Con keyframes cada 3 s los segmentos salen de 3 a 6 s.
pub const CUT_MARGIN_MS: u64 = 10_000;
/// Mas que esto entre dos segmentos seguidos es un pedazo de video que falta.
pub const MAX_GAP_MS: u64 = 10_000;
/// Cortes pendientes que BLACKBOX lleva en memoria.
pub const MAX_PENDING: usize = 500;
/// Un `ffmpeg` que tarda mas que esto se mata.
pub const CUT_TIMEOUT: Duration = Duration::from_secs(30);
/// Lo que el grabador conserva por camara (`recorder::segments::RETENTION`).
/// Un incidente mas viejo que esto ya no tiene segmentos.
pub const BUFFER_RETENTION_MS: u64 = 5 * 60 * 1_000;

/// Cuantos incidentes ya resueltos se recuerdan para no cortar dos veces el
/// mismo si su `incident_opened` llega repetido.
const FINISHED_MEMORY: usize = 1_000;

/// La hora del sistema en milisegundos desde 1970 (UTC): el mismo reloj que
/// estampa los cuadros y nombra los segmentos.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

// ---------------------------------------------------------------------------
// La ventana
// ---------------------------------------------------------------------------

/// El video que se pide para un incidente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub from_ms: u64,
    pub to_ms: u64,
}

/// La ventana de un incidente. `close_ms` es `None` mientras sigue abierto.
///
/// Un cierre anterior a la apertura (relojes distintos, un mensaje mal
/// formado) se trata como cierre en la apertura: la ventana nunca queda al
/// reves.
pub fn window(open_ms: u64, close_ms: Option<u64>) -> Window {
    let from_ms = open_ms.saturating_sub(PRE_ROLL_MS);
    let cap = from_ms.saturating_add(MAX_WINDOW_MS);
    let to_ms = match close_ms {
        Some(close) => close.max(open_ms).saturating_add(POST_ROLL_MS).min(cap),
        None => cap,
    };
    Window { from_ms, to_ms }
}

/// La hora a partir de la cual el corte esta vencido.
pub fn due_at_ms(open_ms: u64, close_ms: Option<u64>) -> u64 {
    window(open_ms, close_ms)
        .to_ms
        .saturating_add(CUT_MARGIN_MS)
}

// ---------------------------------------------------------------------------
// Los mensajes
// ---------------------------------------------------------------------------

/// Por que un incidente quedo sin clip. Se serializa en snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Falta video de la ventana: el grabador estaba caido, o ya se borro.
    MissingSegments,
    /// `ffmpeg` no esta, salio con error o tardo mas del limite.
    CutFailed,
    /// El `incident_id` o el `camera_id` no sirven como nombre de archivo.
    InvalidId,
    /// Habia `MAX_PENDING` cortes esperando.
    QueueFull,
    /// Un error del disco al leer segmentos o escribir el clip.
    IoError,
}

impl Reason {
    /// El texto del motivo, el mismo del campo `reason` del log: sale de la
    /// serializacion y no de una lista repetida aca.
    pub fn name(self) -> Result<String> {
        match serde_json::to_value(self).context("no se pudo serializar el motivo")? {
            serde_json::Value::String(name) => Ok(name),
            other => anyhow::bail!("el motivo no se serializa como texto: {other}"),
        }
    }
}

/// El clip del incidente se corto y quedo sellado.
///
/// `from_ms` es la hora del primer segmento y `to_ms` la del segmento
/// posterior al ultimo: lo que el clip cubre de verdad, que es igual o mas que
/// la ventana pedida.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClipSealed {
    pub incident_id: String,
    pub camera_id: String,
    pub path: String,
    pub sha256: String,
    pub from_ms: u64,
    pub to_ms: u64,
}

/// El incidente no tiene clip. `from_ms` y `to_ms` son la ventana pedida.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClipUnavailable {
    pub incident_id: String,
    pub camera_id: String,
    pub reason: Reason,
    pub from_ms: u64,
    pub to_ms: u64,
}

/// Los dos mensajes que genera BLACKBOX. Van aca y no en
/// `common::messages::EvidenceEvent` porque nadie mas los emite: si VORTEX
/// pudiera mandarlos, un proceso local podria sellar un clip que no existe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClipEvent {
    ClipSealed(ClipSealed),
    ClipUnavailable(ClipUnavailable),
}

impl ClipEvent {
    pub fn incident_id(&self) -> &str {
        match self {
            ClipEvent::ClipSealed(sealed) => &sealed.incident_id,
            ClipEvent::ClipUnavailable(unavailable) => &unavailable.incident_id,
        }
    }
}

/// `true` si `kind` es el `type` de un mensaje que solo escribe BLACKBOX.
pub fn is_own_type(kind: &str) -> bool {
    matches!(kind, "clip_sealed" | "clip_unavailable")
}

fn unavailable(pending: &Pending, reason: Reason, window: Window) -> ClipEvent {
    ClipEvent::ClipUnavailable(ClipUnavailable {
        incident_id: pending.incident_id.clone(),
        camera_id: pending.camera_id.clone(),
        reason,
        from_ms: window.from_ms,
        to_ms: window.to_ms,
    })
}

// ---------------------------------------------------------------------------
// Que segmentos entran
// ---------------------------------------------------------------------------

/// Los segmentos que cubren una ventana.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// Nombres de archivo, del mas viejo al mas nuevo.
    pub names: Vec<String>,
    /// Hora del primer segmento.
    pub from_ms: u64,
    /// Hora del segmento posterior al ultimo.
    pub to_ms: u64,
}

/// Elige los segmentos de `names` que cubren de `from_ms` a `to_ms`.
///
/// 1. El primero es el ultimo cuya hora es `<= from_ms`.
/// 2. Entran todos hasta el ultimo cuya hora es `<= to_ms`.
/// 3. Despues del ultimo tiene que haber otro segmento: si no, todavia se esta
///    escribiendo.
/// 4. Entre dos segmentos seguidos, contando el posterior al ultimo, no puede
///    haber mas de `MAX_GAP_MS`. El posterior se cuenta porque `to_ms` del
///    clip sellado afirma que el video llega hasta su hora.
///
/// Los nombres que no son una hora (`segment_time_ms`) se ignoran. Cualquier
/// falla es `MissingSegments`.
pub fn select_segments(names: &[String], from_ms: u64, to_ms: u64) -> Result<Selection, Reason> {
    let mut timed: Vec<(u64, &str)> = names
        .iter()
        .filter_map(|name| segment_time_ms(name).map(|time| (time, name.as_str())))
        .collect();
    timed.sort_unstable();

    let first = timed
        .iter()
        .rposition(|&(time, _)| time <= from_ms)
        .ok_or(Reason::MissingSegments)?;
    let last = timed
        .iter()
        .rposition(|&(time, _)| time <= to_ms)
        .filter(|&last| last >= first)
        .ok_or(Reason::MissingSegments)?;
    let after = timed.get(last + 1).ok_or(Reason::MissingSegments)?;

    let covered = &timed[first..=last + 1];
    if covered
        .windows(2)
        .any(|pair| pair[1].0 - pair[0].0 > MAX_GAP_MS)
    {
        return Err(Reason::MissingSegments);
    }

    Ok(Selection {
        names: timed[first..=last]
            .iter()
            .map(|&(_, name)| name.to_string())
            .collect(),
        from_ms: timed[first].0,
        to_ms: after.0,
    })
}

// ---------------------------------------------------------------------------
// La cola de cortes pendientes
// ---------------------------------------------------------------------------

/// Un incidente que espera su corte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub incident_id: String,
    pub camera_id: String,
    pub open_ms: u64,
    /// Llega con el cierre; `None` mientras el incidente sigue abierto.
    pub close_ms: Option<u64>,
}

impl Pending {
    pub fn window(&self) -> Window {
        window(self.open_ms, self.close_ms)
    }

    pub fn is_due(&self, now_ms: u64) -> bool {
        now_ms >= due_at_ms(self.open_ms, self.close_ms)
    }
}

/// Por que `ClipQueue::push` no agrego un incidente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushRejected {
    /// El incidente ya esta en la cola o ya se resolvio.
    Duplicate,
    /// Hay `MAX_PENDING` cortes esperando.
    Full,
}

/// Los incidentes con corte pendiente, en memoria. Se agrega al firmar un
/// `incident_opened`, se completa al firmar su cierre y sale al firmar su
/// `clip_sealed` o `clip_unavailable`.
#[derive(Debug, Default)]
pub struct ClipQueue {
    pending: Vec<Pending>,
    /// Los ultimos incidentes resueltos, para no cortar dos veces el mismo si
    /// su apertura llega repetida y no hay base que lo recuerde.
    finished: VecDeque<String>,
}

impl ClipQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn push(&mut self, pending: Pending) -> Result<(), PushRejected> {
        let known = |id: &str| {
            self.pending.iter().any(|p| p.incident_id == id)
                || self.finished.iter().any(|f| f == id)
        };
        if known(&pending.incident_id) {
            return Err(PushRejected::Duplicate);
        }
        if self.pending.len() >= MAX_PENDING {
            return Err(PushRejected::Full);
        }
        self.pending.push(pending);
        Ok(())
    }

    /// Anota la hora del cierre de un incidente pendiente. Si no esta en la
    /// cola (ya se corto, o es de antes de arrancar) no hace nada; si ya tenia
    /// cierre, queda el primero.
    pub fn set_closed(&mut self, incident_id: &str, close_ms: u64) {
        if let Some(pending) = self
            .pending
            .iter_mut()
            .find(|p| p.incident_id == incident_id && p.close_ms.is_none())
        {
            pending.close_ms = Some(close_ms);
        }
    }

    /// Los cortes vencidos a `now_ms`, sin sacarlos de la cola: salen cuando
    /// su resultado quedo firmado (`finish`).
    pub fn due(&self, now_ms: u64) -> Vec<Pending> {
        self.pending
            .iter()
            .filter(|p| p.is_due(now_ms))
            .cloned()
            .collect()
    }

    /// Saca al incidente de la cola y lo recuerda como resuelto.
    pub fn finish(&mut self, incident_id: &str) {
        self.pending.retain(|p| p.incident_id != incident_id);
        if !self.finished.iter().any(|f| f == incident_id) {
            if self.finished.len() >= FINISHED_MEMORY {
                self.finished.pop_front();
            }
            self.finished.push_back(incident_id.to_string());
        }
    }

    /// La cola con los incidentes que quedaron sin clip antes de que BLACKBOX
    /// arrancara y cuyos segmentos todavia pueden estar (ADR-10, Decision 6).
    /// Los mas viejos no se cortan ni se registran: sus segmentos ya no
    /// existen. Se avisa cuantos en un solo `info!`.
    ///
    /// Lo que sobra del tope de la cola se registra en el acto como
    /// `queue_full`, igual que una apertura en vivo.
    pub fn from_database(db: &IncidentDb, now_ms: u64, log_path: &Path, secret: &[u8]) -> Self {
        let mut queue = Self::new();
        // `from = open - 15 s` tiene que ser de los ultimos 5 minutos.
        let min_open_ms = now_ms
            .saturating_sub(BUFFER_RETENTION_MS)
            .saturating_add(PRE_ROLL_MS);
        let recent = match db.incidents_without_clip_since(min_open_ms) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::error!(
                    error = %format!("{err:#}"),
                    "no se pudieron buscar los cortes pendientes en la base: no se retoman"
                );
                return queue;
            }
        };
        let too_old = db
            .count_incidents_without_clip_before(min_open_ms)
            .unwrap_or_else(|err| {
                tracing::error!(error = %format!("{err:#}"), "no se pudieron contar los incidentes viejos sin clip");
                0
            });
        tracing::info!(
            pendientes = recent.len(),
            demasiado_viejos = too_old,
            "cortes de clip que quedaron pendientes: los demasiado viejos no se cortan ni \
             se registran, porque sus segmentos ya no existen"
        );
        for UnclippedIncident {
            incident_id,
            camera_id,
            opened_at_ms,
            closed_at_ms,
        } in recent
        {
            enqueue(
                &mut queue,
                Pending {
                    incident_id,
                    camera_id,
                    open_ms: opened_at_ms,
                    close_ms: closed_at_ms,
                },
                log_path,
                secret,
                Some(db),
            );
        }
        queue
    }
}

/// Agrega un incidente a la cola. Con la cola llena firma en el acto un
/// `clip_unavailable` con `queue_full`.
pub fn enqueue(
    queue: &mut ClipQueue,
    pending: Pending,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
) {
    match queue.push(pending.clone()) {
        Ok(()) => {}
        Err(PushRejected::Duplicate) => tracing::debug!(
            incident_id = %pending.incident_id,
            "el incidente ya tiene su corte pendiente o resuelto: no se agrega otra vez"
        ),
        Err(PushRejected::Full) => {
            tracing::error!(
                incident_id = %pending.incident_id,
                pendientes = MAX_PENDING,
                "la cola de cortes esta llena: el incidente queda sin clip"
            );
            let event = unavailable(&pending, Reason::QueueFull, pending.window());
            match record(&event, log_path, secret, db) {
                Ok(()) => queue.finish(&pending.incident_id),
                Err(err) => tracing::error!(
                    incident_id = %pending.incident_id,
                    error = %format!("{err:#}"),
                    "no se pudo firmar que el incidente quedo sin clip"
                ),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// El corte
// ---------------------------------------------------------------------------

/// Quien corta: de donde salen los segmentos, donde quedan los clips y con que
/// `ffmpeg`.
#[derive(Debug, Clone)]
pub struct Cutter {
    pub segments_dir: PathBuf,
    pub clips_dir: PathBuf,
    /// El ejecutable de `ffmpeg`. Se busca en el `PATH` si no es una ruta.
    pub ffmpeg: PathBuf,
    pub timeout: Duration,
    /// Baja a disco un archivo (paso 2). Es un campo para poder probar que
    /// pasa cuando falla; en produccion es `sync_file_to_disk`.
    pub sync_file: fn(&Path) -> std::io::Result<()>,
    /// Baja a disco un directorio (paso 5); en produccion `sync_dir_to_disk`.
    pub sync_dir: fn(&Path) -> std::io::Result<()>,
}

/// `sync_all` del archivo: datos y metadatos, no solo lo que esta en cache.
pub fn sync_file_to_disk(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// `fsync` de un directorio, para que un renombre dentro de el sobreviva a un
/// corte de energia. En Linux alcanza con abrirlo y llamar a `sync_all`.
pub fn sync_dir_to_disk(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

impl Cutter {
    pub fn new(segments_dir: PathBuf, clips_dir: PathBuf) -> Self {
        Self {
            segments_dir,
            clips_dir,
            ffmpeg: PathBuf::from("ffmpeg"),
            timeout: CUT_TIMEOUT,
            sync_file: sync_file_to_disk,
            sync_dir: sync_dir_to_disk,
        }
    }

    /// Decide el resultado del incidente: corta el clip y devuelve su
    /// `clip_sealed`, o devuelve el `clip_unavailable` con el motivo. No firma
    /// nada.
    pub fn resolve(&self, pending: &Pending) -> ClipEvent {
        let window = pending.window();
        if !is_valid_name(&pending.incident_id) || !is_valid_name(&pending.camera_id) {
            // Sin tocar el disco: el nombre podria apuntar fuera de
            // `segments/` y `clips/`.
            return unavailable(pending, Reason::InvalidId, window);
        }
        match self.try_resolve(pending, window) {
            Ok(sealed) => ClipEvent::ClipSealed(sealed),
            Err(reason) => {
                tracing::warn!(
                    incident_id = %pending.incident_id,
                    camera_id = %pending.camera_id,
                    motivo = ?reason,
                    "el incidente queda sin clip"
                );
                unavailable(pending, reason, window)
            }
        }
    }

    fn try_resolve(&self, pending: &Pending, window: Window) -> Result<ClipSealed, Reason> {
        let id = &pending.incident_id;
        let final_path = clip_path(&self.clips_dir, id);
        let relative = format!("clips/{id}.mp4");
        let sealed = |sha256: String, from_ms: u64, to_ms: u64| ClipSealed {
            incident_id: id.clone(),
            camera_id: pending.camera_id.clone(),
            path: relative.clone(),
            sha256,
            from_ms,
            to_ms,
        };

        // Nunca se pisa un clip: si el archivo ya esta y el incidente no tiene
        // registro, BLACKBOX se cayo entre el renombre y la firma.
        match std::fs::symlink_metadata(&final_path) {
            Ok(meta) if meta.is_file() => {
                tracing::warn!(
                    incident_id = %id,
                    path = %final_path.display(),
                    "el clip ya existia sin estar registrado (BLACKBOX se cayo entre el \
                     renombre y la firma): se sella el archivo que esta, sin cortar de nuevo"
                );
                let sha256 = hash_file(&final_path).map_err(|err| {
                    tracing::error!(error = %format!("{err:#}"), "no se pudo leer el clip existente");
                    Reason::IoError
                })?;
                // No se sabe que cubre: se registra la ventana pedida.
                return Ok(sealed(sha256, window.from_ms, window.to_ms));
            }
            Ok(_) => {
                tracing::error!(path = %final_path.display(), "hay algo que no es un archivo donde va el clip");
                return Err(Reason::IoError);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::error!(%err, path = %final_path.display(), "no se pudo mirar donde va el clip");
                return Err(Reason::IoError);
            }
        }

        let camera_dir = self.segments_dir.join(&pending.camera_id);
        let names = list_segment_names(&camera_dir)?;
        let selection = select_segments(&names, window.from_ms, window.to_ms)?;
        let sha256 = self.cut(id, &camera_dir, &selection)?;
        Ok(sealed(sha256, selection.from_ms, selection.to_ms))
    }

    /// Junta los segmentos en `clips/<id>.mp4` y devuelve su SHA-256.
    fn cut(&self, id: &str, camera_dir: &Path, selection: &Selection) -> Result<String, Reason> {
        std::fs::create_dir_all(&self.clips_dir).map_err(|err| {
            tracing::error!(%err, dir = %self.clips_dir.display(), "no se pudo crear el directorio de clips");
            Reason::IoError
        })?;
        let list = self.clips_dir.join(format!(".{id}.txt"));
        let part = self.clips_dir.join(format!(".{id}.mp4.part"));
        let log = self.clips_dir.join(format!(".{id}.ffmpeg.log"));
        let final_path = clip_path(&self.clips_dir, id);
        // Se borran al salir, haya salido bien o mal. Primero se limpia lo que
        // haya dejado un corte anterior que se cayo.
        let _cleanup = TempFiles([list.clone(), part.clone(), log.clone()]);
        for stale in [&list, &part, &log] {
            let _ = std::fs::remove_file(stale);
        }

        let camera_dir = std::path::absolute(camera_dir).map_err(|err| {
            tracing::error!(%err, "no se pudo resolver la ruta absoluta de los segmentos");
            Reason::IoError
        })?;
        let list_text = concat_list(&camera_dir, &selection.names).ok_or_else(|| {
            tracing::error!(dir = %camera_dir.display(), "la ruta de los segmentos tiene un salto de linea");
            Reason::IoError
        })?;
        std::fs::write(&list, list_text).map_err(|err| {
            tracing::error!(%err, "no se pudo escribir la lista de segmentos");
            Reason::IoError
        })?;

        // 1. ffmpeg termina bien.
        self.run_ffmpeg(&list, &part, &log)?;

        // 2. El contenido en disco antes de que exista el nombre final.
        (self.sync_file)(&part).map_err(|err| {
            tracing::error!(%err, "no se pudo bajar a disco el clip cortado");
            Reason::IoError
        })?;
        // 3. El hash del archivo que se va a renombrar.
        let sha256 = hash_file(&part).map_err(|err| {
            tracing::error!(error = %format!("{err:#}"), "no se pudo leer el clip cortado");
            Reason::IoError
        })?;
        // 4. Recien ahora aparece `<id>.mp4`.
        std::fs::rename(&part, &final_path).map_err(|err| {
            tracing::error!(%err, "no se pudo renombrar el clip a su nombre final");
            Reason::IoError
        })?;
        // 5. El renombre en disco. Si falla, el nombre final no se puede dar
        // por durable: se borra, y el contrato "si existe, esta completo"
        // sigue valiendo.
        if let Err(err) = (self.sync_dir)(&self.clips_dir) {
            tracing::error!(%err, "no se pudo bajar a disco el directorio de clips");
            let _ = std::fs::remove_file(&final_path);
            return Err(Reason::IoError);
        }
        Ok(sha256)
    }

    /// Corre `ffmpeg` sin shell, con el timeout. Cualquier falla es
    /// `CutFailed`.
    ///
    /// `-xerror` es necesario: sin el, un segmento que el *concat demuxer* no
    /// puede abrir (corrupto, o borrado por el grabador entre la lista y el
    /// corte) hace que `ffmpeg` termine con codigo 0 y un MP4 mas corto, que
    /// BLACKBOX sellaria como si cubriera la ventana.
    ///
    /// `-xerror` es necesario: sin el, un segmento que el *concat demuxer* no
    /// puede abrir (corrupto, o borrado por el grabador entre la lista y el
    /// corte) hace que `ffmpeg` termine con codigo 0 y un MP4 mas corto, que
    /// BLACKBOX sellaria como si cubriera la ventana.
    fn run_ffmpeg(&self, list: &Path, part: &Path, log: &Path) -> Result<(), Reason> {
        let stderr = File::create(log).map_or_else(|_| Stdio::null(), Stdio::from);
        let spawned = Command::new(&self.ffmpeg)
            .args([
                "-nostdin",
                "-xerror",
                "-loglevel",
                "error",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
            ])
            .arg(list)
            .args(["-c", "copy", "-movflags", "+faststart", "-f", "mp4"])
            .arg(part)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => {
                tracing::error!(%err, ffmpeg = %self.ffmpeg.display(), "no se pudo lanzar ffmpeg: esta instalado?");
                return Err(Reason::CutFailed);
            }
        };

        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    tracing::error!(%status, salida = %ffmpeg_stderr(log), "ffmpeg fallo al cortar el clip");
                    return Err(Reason::CutFailed);
                }
                Ok(None) if started.elapsed() >= self.timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::error!(
                        timeout_s = self.timeout.as_secs(),
                        "ffmpeg tardo demasiado cortando el clip: se lo mato"
                    );
                    return Err(Reason::CutFailed);
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::error!(%err, "no se pudo esperar a ffmpeg");
                    return Err(Reason::CutFailed);
                }
            }
        }
    }
}

/// Borra sus archivos al salir de scope, sin quejarse de los que no existen.
struct TempFiles([PathBuf; 3]);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Los nombres de los archivos de `dir`. Un directorio que no existe es un
/// directorio sin segmentos: el grabador no escribio nunca para esa camara.
fn list_segment_names(dir: &Path) -> Result<Vec<String>, Reason> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            tracing::error!(%err, dir = %dir.display(), "no se pudo leer el directorio de segmentos");
            return Err(Reason::IoError);
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                if let Some(name) = entry.file_name().to_str() {
                    names.push(name.to_string());
                }
            }
            Err(err) => {
                tracing::error!(%err, dir = %dir.display(), "no se pudo leer una entrada del directorio de segmentos");
                return Err(Reason::IoError);
            }
        }
    }
    Ok(names)
}

/// La lista del *concat demuxer*: `file '<ruta absoluta>'` por segmento. Una
/// comilla simple en la ruta se escapa como `'\''`. `None` si la ruta tiene un
/// salto de linea, que no se puede escribir en la lista.
fn concat_list(camera_dir: &Path, names: &[String]) -> Option<String> {
    let mut text = String::new();
    for name in names {
        let path = camera_dir.join(name);
        let path = path.to_str()?;
        if path.contains(['\n', '\r']) {
            return None;
        }
        let _ = writeln!(text, "file '{}'", path.replace('\'', "'\\''"));
    }
    Some(text)
}

/// SHA-256 de un archivo, en hexadecimal minuscula, leido por partes.
fn hash_file(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("no se pudo abrir {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("no se pudo leer {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Los primeros bytes de lo que `ffmpeg` escribio por stderr, para el log.
fn ffmpeg_stderr(log: &Path) -> String {
    let mut text = String::new();
    if let Ok(file) = File::open(log) {
        let _ = file.take(2_000).read_to_string(&mut text);
    }
    text.trim().replace('\n', " | ")
}

// ---------------------------------------------------------------------------
// Firmar y procesar los vencidos
// ---------------------------------------------------------------------------

/// Firma el mensaje en el log y despues guarda su fila. El orden es el de
/// siempre: la linea firmada es la evidencia, la fila es para consultar, y un
/// error de la base se registra sin devolverse.
pub fn record(
    event: &ClipEvent,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
) -> Result<()> {
    let message =
        serde_json::to_value(event).context("no se pudo serializar el mensaje del clip")?;
    logger::append_message(log_path, &message, secret)?;
    if let Some(db) = db
        && let Err(err) = db.record_clip(event, now_ms())
    {
        tracing::error!(
            incident_id = event.incident_id(),
            error = %format!("{err:#}"),
            "no se pudo guardar el clip en la base; la linea firmada si quedo en el log"
        );
    }
    Ok(())
}

/// Corta y firma los incidentes cuyo corte esta vencido a `now_ms`. Devuelve
/// cuantos quedaron resueltos.
///
/// Un incidente sale de la cola recien cuando su mensaje quedo firmado. Si el
/// log no se puede escribir, sigue pendiente y se reintenta en la proxima
/// vuelta: si el clip ya estaba cortado, se lo sella sin cortar de nuevo.
pub fn process_due(
    queue: &mut ClipQueue,
    now_ms: u64,
    cutter: &Cutter,
    log_path: &Path,
    secret: &[u8],
    db: Option<&IncidentDb>,
) -> usize {
    let mut resolved = 0;
    for pending in queue.due(now_ms) {
        let event = cutter.resolve(&pending);
        match record(&event, log_path, secret, db) {
            Ok(()) => {
                queue.finish(&pending.incident_id);
                resolved += 1;
            }
            Err(err) => tracing::error!(
                incident_id = %pending.incident_id,
                error = %format!("{err:#}"),
                "no se pudo firmar el resultado del clip: sigue pendiente"
            ),
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPEN: u64 = 1_794_410_859_000; // 2026-11-11 15:27:39 UTC

    #[test]
    fn a_short_incident_gives_a_32_second_window() {
        let w = window(OPEN, Some(OPEN + 2_000));
        assert_eq!(w.from_ms, OPEN - 15_000);
        assert_eq!(w.to_ms, OPEN + 17_000);
        assert_eq!(w.to_ms - w.from_ms, 32_000);
    }

    #[test]
    fn a_long_incident_is_capped_at_120_seconds_from_the_start() {
        let w = window(OPEN, Some(OPEN + 5 * 60_000));
        assert_eq!(w.from_ms, OPEN - 15_000);
        assert_eq!(w.to_ms - w.from_ms, 120_000);
    }

    #[test]
    fn an_open_incident_is_cut_at_the_cap() {
        let w = window(OPEN, None);
        assert_eq!(w.to_ms, w.from_ms + 120_000);
    }

    #[test]
    fn a_close_before_the_open_never_inverts_the_window() {
        let w = window(OPEN, Some(OPEN - 60_000));
        assert_eq!(w.to_ms, OPEN + 15_000);
        assert!(w.to_ms > w.from_ms);
    }

    #[test]
    fn the_cut_is_due_10_seconds_after_the_end_of_the_window_and_not_before() {
        let close = Some(OPEN + 2_000);
        let due = due_at_ms(OPEN, close);
        assert_eq!(due, OPEN + 17_000 + 10_000);

        let pending = Pending {
            incident_id: "inc".into(),
            camera_id: "cam".into(),
            open_ms: OPEN,
            close_ms: close,
        };
        assert!(!pending.is_due(due - 1));
        assert!(pending.is_due(due));
        assert!(pending.is_due(due + 1));
    }

    #[test]
    fn an_open_incident_is_due_at_the_cap_plus_the_margin() {
        assert_eq!(due_at_ms(OPEN, None), OPEN - 15_000 + 120_000 + 10_000);
    }

    #[test]
    fn a_close_that_arrives_later_moves_the_due_time() {
        let mut queue = ClipQueue::new();
        queue
            .push(Pending {
                incident_id: "inc".into(),
                camera_id: "cam".into(),
                open_ms: OPEN,
                close_ms: None,
            })
            .expect("push");
        let before_close = OPEN + 17_000 + 10_000;
        assert!(queue.due(before_close).is_empty());

        queue.set_closed("inc", OPEN + 2_000);

        assert_eq!(queue.due(before_close).len(), 1);
        // Un segundo cierre no cambia el primero.
        queue.set_closed("inc", OPEN + 60_000);
        assert_eq!(queue.due(before_close).len(), 1);
    }

    // --- Elegir segmentos ---------------------------------------------------

    /// Nombre de segmento a `secs` segundos de 2026-11-11 15:00:00 UTC.
    fn seg(secs: u64) -> String {
        format!(
            "20261111T{:02}{:02}{:02}.ts",
            15 + secs / 3600,
            (secs / 60) % 60,
            secs % 60
        )
    }

    /// Milisegundos desde 1970 de `seg(secs)`.
    fn at(secs: u64) -> u64 {
        segment_time_ms(&seg(secs)).expect("hora")
    }

    fn names(secs: &[u64]) -> Vec<String> {
        secs.iter().map(|&s| seg(s)).collect()
    }

    #[test]
    fn a_complete_set_picks_from_the_segment_before_from_to_the_last_before_to() {
        let list = names(&[0, 4, 8, 12, 16, 20, 24, 28, 32, 36]);
        // Ventana 10..22 s: empieza en el de 8, termina en el de 20, y el de 24
        // es el posterior.
        let picked = select_segments(&list, at(10), at(22)).expect("completo");
        assert_eq!(picked.names, names(&[8, 12, 16, 20]));
        assert_eq!(picked.from_ms, at(8));
        assert_eq!(picked.to_ms, at(24));
    }

    #[test]
    fn a_segment_that_starts_exactly_at_from_is_the_first_and_one_at_to_is_included() {
        let list = names(&[10, 14, 18, 22, 26]);
        let picked = select_segments(&list, at(10), at(22)).expect("completo");
        assert_eq!(picked.names, names(&[10, 14, 18, 22]));
        assert_eq!(picked.to_ms, at(26));
    }

    #[test]
    fn unsorted_names_are_ordered_by_their_time() {
        let list = names(&[20, 8, 16, 12, 24]);
        let picked = select_segments(&list, at(10), at(22)).expect("completo");
        assert_eq!(picked.names, names(&[8, 12, 16, 20]));
    }

    #[test]
    fn if_the_start_is_missing_there_is_no_clip() {
        // Lo mas viejo empieza despues de `from`.
        let list = names(&[12, 16, 20, 24]);
        assert_eq!(
            select_segments(&list, at(10), at(22)),
            Err(Reason::MissingSegments)
        );
    }

    #[test]
    fn if_the_last_segment_has_no_later_one_it_is_still_being_written() {
        let list = names(&[8, 12, 16, 20]);
        assert_eq!(
            select_segments(&list, at(10), at(22)),
            Err(Reason::MissingSegments)
        );
    }

    #[test]
    fn a_gap_of_more_than_10_seconds_in_the_middle_is_a_missing_piece() {
        // 12 -> 23: 11 s.
        let list = names(&[8, 12, 23, 27, 31]);
        assert_eq!(
            select_segments(&list, at(10), at(25)),
            Err(Reason::MissingSegments)
        );
    }

    #[test]
    fn a_gap_of_exactly_10_seconds_is_accepted() {
        let list = names(&[8, 12, 22, 26]);
        let picked = select_segments(&list, at(10), at(24)).expect("10 s entra");
        assert_eq!(picked.names, names(&[8, 12, 22]));
    }

    #[test]
    fn a_gap_between_the_last_segment_and_the_next_one_is_a_missing_piece() {
        // El clip afirmaria cubrir hasta el segmento posterior, que empieza 30 s
        // despues del ultimo.
        let list = names(&[8, 12, 16, 46]);
        assert_eq!(
            select_segments(&list, at(10), at(20)),
            Err(Reason::MissingSegments)
        );
    }

    #[test]
    fn names_that_are_not_a_time_are_ignored() {
        let mut list = names(&[8, 12, 16, 20, 24]);
        list.extend(
            [
                "lista.txt",
                "20261111T152760.ts",
                ".20261111T150010.ts.tmp",
                "notes",
            ]
            .map(String::from),
        );
        let picked = select_segments(&list, at(10), at(22)).expect("completo");
        assert_eq!(picked.names, names(&[8, 12, 16, 20]));
    }

    #[test]
    fn without_any_segment_there_is_no_clip() {
        assert_eq!(
            select_segments(&[], at(10), at(22)),
            Err(Reason::MissingSegments)
        );
        assert_eq!(
            select_segments(&names(&[]), at(10), at(22)),
            Err(Reason::MissingSegments)
        );
    }

    // --- Nombres de afuera ----------------------------------------------------

    #[test]
    fn a_uuid_v7_and_the_names_of_the_cameras_are_valid() {
        for name in [
            "0192f0c4-7a3b-7c2d-9e1f-0123456789ab",
            "cam_industrial_01",
            "a",
            &"a".repeat(64),
        ] {
            assert!(is_valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn names_that_could_leave_the_directory_or_are_out_of_range_are_invalid() {
        for name in [
            "",
            &"a".repeat(65),
            "../x",
            "..",
            ".",
            "a/b",
            "a\\b",
            "a b",
            "a%2e",
            "a\0b",
            "a\nb",
            "camara_ñ",
        ] {
            assert!(!is_valid_name(name), "{name:?}");
        }
    }

    // --- Los mensajes -----------------------------------------------------------

    #[test]
    fn clip_sealed_serializes_with_its_fields_and_nothing_else() {
        let event = ClipEvent::ClipSealed(ClipSealed {
            incident_id: "inc".into(),
            camera_id: "cam".into(),
            path: "clips/inc.mp4".into(),
            sha256: "ab".repeat(32),
            from_ms: 1_700_000_000_000,
            to_ms: 1_700_000_030_000,
        });
        let value = serde_json::to_value(&event).expect("serializa");
        assert_eq!(
            value,
            json!({
                "type": "clip_sealed",
                "incident_id": "inc",
                "camera_id": "cam",
                "path": "clips/inc.mp4",
                "sha256": "ab".repeat(32),
                "from_ms": 1_700_000_000_000_u64,
                "to_ms": 1_700_000_030_000_u64,
            })
        );
        // Las claves salen ordenadas, como las del log firmado.
        assert_eq!(
            serde_json::to_string(&value).expect("texto"),
            format!(
                r#"{{"camera_id":"cam","from_ms":1700000000000,"incident_id":"inc","path":"clips/inc.mp4","sha256":"{}","to_ms":1700000030000,"type":"clip_sealed"}}"#,
                "ab".repeat(32)
            )
        );
    }

    #[test]
    fn clip_unavailable_serializes_with_its_fields_and_the_reason_in_snake_case() {
        let event = ClipEvent::ClipUnavailable(ClipUnavailable {
            incident_id: "inc".into(),
            camera_id: "cam".into(),
            reason: Reason::MissingSegments,
            from_ms: 1,
            to_ms: 2,
        });
        assert_eq!(
            serde_json::to_value(&event).expect("serializa"),
            json!({
                "type": "clip_unavailable",
                "incident_id": "inc",
                "camera_id": "cam",
                "reason": "missing_segments",
                "from_ms": 1,
                "to_ms": 2,
            })
        );
    }

    #[test]
    fn every_reason_serializes_in_snake_case() {
        let all = [
            (Reason::MissingSegments, "missing_segments"),
            (Reason::CutFailed, "cut_failed"),
            (Reason::InvalidId, "invalid_id"),
            (Reason::QueueFull, "queue_full"),
            (Reason::IoError, "io_error"),
        ];
        for (reason, text) in all {
            assert_eq!(reason.name().expect("nombre"), text);
        }
    }

    #[test]
    fn only_the_two_clip_types_are_blackbox_own() {
        assert!(is_own_type("clip_sealed"));
        assert!(is_own_type("clip_unavailable"));
        for other in [
            "incident_opened",
            "incident_closed",
            "engine_started",
            "",
            "clip",
        ] {
            assert!(!is_own_type(other), "{other:?}");
        }
    }

    // --- La cola ------------------------------------------------------------------

    fn pending(id: &str) -> Pending {
        Pending {
            incident_id: id.into(),
            camera_id: "cam".into(),
            open_ms: OPEN,
            close_ms: None,
        }
    }

    #[test]
    fn the_queue_holds_500_and_rejects_the_next_one() {
        let mut queue = ClipQueue::new();
        // El 500 es el del ticket: el test lo escribe a mano para que cambiar
        // la constante no lo acomode solo.
        for n in 0..500 {
            queue.push(pending(&format!("inc-{n}"))).expect("entra");
        }
        assert_eq!(queue.push(pending("inc-extra")), Err(PushRejected::Full));
        assert_eq!(queue.len(), 500);
    }

    #[test]
    fn an_incident_already_pending_or_finished_is_not_added_again() {
        let mut queue = ClipQueue::new();
        queue.push(pending("inc")).expect("primera");
        assert_eq!(queue.push(pending("inc")), Err(PushRejected::Duplicate));

        queue.finish("inc");
        assert!(queue.is_empty());
        assert_eq!(queue.push(pending("inc")), Err(PushRejected::Duplicate));
    }

    // --- El orden de escritura a disco ---------------------------------------

    /// Un `ffmpeg` falso que escribe "clip falso" en su ultimo argumento.
    fn fake_ffmpeg_script(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ffmpeg_falso.sh");
        std::fs::write(
            &path,
            "#!/bin/sh\nfor last; do :; done\nprintf 'clip falso' > \"$last\"\n",
        )
        .expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("permisos");
        path
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("leer directorio")
            .map(|e| {
                e.expect("entrada")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// Un cutter con `ffmpeg` falso y 10 segmentos de 4 s, listo para cortar
    /// `pending()`.
    fn durability_fixture(name: &str) -> (Cutter, PathBuf, Pending) {
        let root = std::env::temp_dir().join(format!(
            "blackbox_clips_durability_{}_{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let camera_dir = root.join("segments").join("cam");
        std::fs::create_dir_all(&camera_dir).expect("segmentos");
        // Segmentos con la hora de `seg(secs)`, cada 4 s, cubriendo la ventana.
        for secs in (0..80).step_by(4) {
            std::fs::write(camera_dir.join(seg(secs)), b"segmento").expect("segmento");
        }
        let mut cutter = Cutter::new(root.join("segments"), root.join("clips"));
        cutter.ffmpeg = fake_ffmpeg_script(&root);
        let pending = Pending {
            incident_id: "inc".into(),
            camera_id: "cam".into(),
            open_ms: at(30),
            close_ms: Some(at(32)),
        };
        (cutter, root.join("clips"), pending)
    }

    #[test]
    fn a_clip_that_reaches_disk_is_sealed_and_leaves_only_the_mp4() {
        let (cutter, clips, pending) = durability_fixture("ok");

        let event = cutter.resolve(&pending);

        assert!(matches!(event, ClipEvent::ClipSealed(_)), "{event:?}");
        assert_eq!(files_in(&clips), vec!["inc.mp4".to_string()]);
    }

    #[test]
    fn if_the_file_sync_fails_the_clip_is_unavailable_and_nothing_is_left() {
        let (mut cutter, clips, pending) = durability_fixture("sync_file");
        cutter.sync_file = |_| Err(std::io::Error::other("disco lleno"));

        let event = cutter.resolve(&pending);

        let ClipEvent::ClipUnavailable(unavailable) = event else {
            panic!("tenia que quedar sin clip: {event:?}");
        };
        assert_eq!(unavailable.reason, Reason::IoError);
        assert!(files_in(&clips).is_empty(), "{:?}", files_in(&clips));
    }

    #[test]
    fn if_the_directory_sync_fails_the_renamed_clip_is_deleted_too() {
        let (mut cutter, clips, pending) = durability_fixture("sync_dir");
        cutter.sync_dir = |_| Err(std::io::Error::other("disco lleno"));

        let event = cutter.resolve(&pending);

        let ClipEvent::ClipUnavailable(unavailable) = event else {
            panic!("tenia que quedar sin clip: {event:?}");
        };
        assert_eq!(unavailable.reason, Reason::IoError);
        assert!(files_in(&clips).is_empty(), "{:?}", files_in(&clips));
    }

    #[test]
    fn the_file_is_synced_before_the_rename_and_the_directory_after() {
        use std::sync::Mutex;
        // El orden se mira desde afuera: al bajar a disco el archivo todavia
        // no existe `inc.mp4`, y al bajar el directorio ya existe.
        static SEEN: Mutex<Vec<(&str, bool, bool)>> = Mutex::new(Vec::new());
        let (mut cutter, clips, pending) = durability_fixture("orden");
        cutter.sync_file = |part| {
            let dir = part.parent().expect("directorio");
            if let Ok(mut seen) = SEEN.lock() {
                seen.push(("file", dir.join("inc.mp4").exists(), part.exists()));
            }
            Ok(())
        };
        cutter.sync_dir = |dir| {
            if let Ok(mut seen) = SEEN.lock() {
                seen.push((
                    "dir",
                    dir.join("inc.mp4").exists(),
                    dir.join(".inc.mp4.part").exists(),
                ));
            }
            Ok(())
        };

        let event = cutter.resolve(&pending);

        assert!(matches!(event, ClipEvent::ClipSealed(_)), "{event:?}");
        assert!(clips.join("inc.mp4").exists());
        let seen = SEEN.lock().expect("lock").clone();
        assert_eq!(
            seen,
            vec![("file", false, true), ("dir", true, false)],
            "(paso, existe inc.mp4, existe el otro)"
        );
    }
}
