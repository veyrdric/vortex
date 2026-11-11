//! RECORDER — mantiene en disco los ultimos 5 minutos de video de cada camara
//! (ADR-10, VORTEX-38).
//!
//! Lanza un `ffmpeg` por camara que copia el video sin decodificar en
//! segmentos de unos 2 s, `segments/<camera_id>/AAAAMMDDTHHMMSS.ts`, con la
//! hora de inicio en UTC. Cada 10 s borra los segmentos de mas de 5 minutos.
//! De ese material BLACKBOX corta el clip de cada incidente (VORTEX-32a).
//!
//! Es un proceso aparte de BLACKBOX a proposito: si un `ffmpeg` se cuelga o se
//! reinicia, eso no puede tocar al proceso que firma la evidencia.
//!
//! Configuracion (rutas relativas al directorio de trabajo):
//! - `config/cameras.toml`: que camaras hay. Solo se lee.
//! - `secrets/cameras.toml`, o `RECORDER_SOURCES_FILE`: la fuente de cada
//!   camara. Solo para su dueño (`chmod 600`), porque la URL RTSP lleva la
//!   contrasena (ADR-13).
//! - `segments/`, o `RECORDER_SEGMENTS_DIR`: donde quedan los segmentos.
//!
//! Limitacion: mientras graba, la URL con la contrasena es visible en la linea
//! de comando de cada `ffmpeg` (`ps`, `/proc/<pid>/cmdline`) para otros
//! usuarios de la misma maquina. En la MiniPC hay un solo usuario; aislarlo con
//! un usuario de servicio es de VORTEX-48.

mod config;
mod ffmpeg;
mod segments;
mod supervisor;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;

use config::{
    CAMERAS_PATH, DEFAULT_SEGMENTS_DIR, DEFAULT_SOURCES_PATH, SEGMENTS_DIR_ENV, SOURCES_FILE_ENV,
    Source,
};
use segments::{RETENTION, StallEvent, StallTracker, newest_segment, segments_to_delete};

/// Cada cuanto se revisan los segmentos de cada camara para ver si sigue
/// grabando.
const CHECK_EVERY: Duration = Duration::from_secs(2);

/// La rotacion corre una de cada tantas revisiones: cada 10 s.
const ROTATE_EVERY_CHECKS: u32 = 5;

/// Lo que el grabador necesita para arrancar.
struct Setup {
    sources: Vec<Source>,
    segments_dir: PathBuf,
}

fn main() {
    tracing_subscriber::fmt::init();

    // Antes de crear el runtime: la mascara de señales se hereda, y quien
    // lanza el grabador puede haber dejado SIGINT bloqueada (fish lo hace con
    // los procesos en segundo plano de un script). Bloqueada, Ctrl+C nunca
    // llega y los `ffmpeg` no se detienen.
    supervisor::unblock_all_signals();

    let setup = match load_setup() {
        Ok(setup) => setup,
        Err(err) => {
            tracing::error!(error = %err, "el grabador no arranca");
            std::process::exit(1);
        }
    };

    // Un solo hilo: el trabajo es poco (esperar procesos, leer su salida,
    // listar directorios), y asi el hilo que lanza cada `ffmpeg` es el del
    // proceso, que es lo que necesita `PR_SET_PDEATHSIG` (ver
    // `supervisor.rs`).
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "el grabador no arranca: no se pudo crear el runtime");
            std::process::exit(1);
        }
    };
    runtime.block_on(run(setup));
}

/// Lee la configuracion y crea el directorio de cada camara. Ningun error
/// lleva la URL de una fuente.
fn load_setup() -> Result<Setup, String> {
    let sources_path = std::env::var_os(SOURCES_FILE_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_SOURCES_PATH), PathBuf::from);
    let segments_dir = std::env::var_os(SEGMENTS_DIR_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_SEGMENTS_DIR), PathBuf::from);

    let cameras = std::fs::read_to_string(CAMERAS_PATH)
        .map_err(|err| format!("no se pudo leer {CAMERAS_PATH}: {err}"))
        .and_then(|contents| {
            config::camera_ids(&contents).map_err(|err| format!("{CAMERAS_PATH}: {err}"))
        })?;
    let sources = config::read_sources(&sources_path)?;
    let plan = config::plan(&cameras, sources);
    if plan.recorded.is_empty() {
        return Err(format!(
            "ninguna camara de {CAMERAS_PATH} tiene fuente en {}: no hay nada que grabar",
            sources_path.display()
        ));
    }

    for source in &plan.recorded {
        let dir = segments_dir.join(&source.camera_id);
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("no se pudo crear {}: {err}", dir.display()))?;
    }
    Ok(Setup {
        sources: plan.recorded,
        segments_dir,
    })
}

async fn run(setup: Setup) {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = JoinSet::new();

    let camera_ids: Vec<String> = setup.sources.iter().map(|s| s.camera_id.clone()).collect();
    for source in setup.sources {
        tracing::info!(camera_id = %source.camera_id, "grabando");
        let dir = setup.segments_dir.join(&source.camera_id);
        tasks.spawn(supervisor::supervise(source, dir, shutdown_rx.clone()));
    }
    tasks.spawn(maintain(
        camera_ids,
        setup.segments_dir.clone(),
        shutdown_rx.clone(),
    ));
    tracing::info!(
        segmentos = %setup.segments_dir.display(),
        "grabador iniciado: conserva los ultimos 5 minutos de cada camara"
    );

    wait_for_stop_signal().await;
    tracing::info!("deteniendo el grabador y sus ffmpeg");
    let _ = shutdown_tx.send(true);
    while let Some(result) = tasks.join_next().await {
        if let Err(err) = result {
            tracing::error!(error = %err, "una tarea del grabador termino con error");
        }
    }
    tracing::info!("grabador detenido");
}

/// Espera Ctrl+C (SIGINT) o SIGTERM, lo que llegue primero.
async fn wait_for_stop_signal() {
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(terminate) => terminate,
        Err(err) => {
            tracing::error!(error = %err, "no se pudo escuchar SIGTERM: solo se detiene con Ctrl+C");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

/// Revisa los segmentos de cada camara: avisa si una deja de producir y, cada
/// 10 s, borra los de mas de 5 minutos.
async fn maintain(
    cameras: Vec<String>,
    segments_dir: PathBuf,
    mut shutdown: watch::Receiver<bool>,
) {
    let start = tokio::time::Instant::now().into_std();
    let mut trackers: HashMap<String, StallTracker> = cameras
        .iter()
        .map(|camera_id| (camera_id.clone(), StallTracker::new(start)))
        .collect();
    let mut tick = tokio::time::interval(CHECK_EVERY);
    let mut checks: u32 = 0;

    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.changed() => return,
        }
        checks = checks.wrapping_add(1);
        let rotate = checks.is_multiple_of(ROTATE_EVERY_CHECKS);

        for camera_id in &cameras {
            let dir = segments_dir.join(camera_id);
            let names = match segment_names(&dir) {
                Ok(names) => names,
                Err(err) => {
                    tracing::warn!(%camera_id, error = %err, "no se pudo listar los segmentos");
                    continue;
                }
            };

            if let Some(tracker) = trackers.get_mut(camera_id) {
                match tracker.observe(newest_segment(&names), std::time::Instant::now()) {
                    Some(StallEvent::Stalled) => tracing::warn!(
                        %camera_id,
                        "la camara no produjo un segmento nuevo en 10 s"
                    ),
                    Some(StallEvent::Resumed) => {
                        tracing::info!(%camera_id, "la camara volvio a producir segmentos")
                    }
                    None => {}
                }
            }

            if rotate {
                rotate_camera(camera_id, &dir, &names);
            }
        }
    }
}

/// Borra los segmentos viejos de una camara (ver `segments_to_delete`).
fn rotate_camera(camera_id: &str, dir: &Path, names: &[String]) {
    let Some(now_ms) = now_ms() else {
        tracing::warn!(%camera_id, "el reloj del sistema es anterior a 1970: no se rota");
        return;
    };
    for name in segments_to_delete(names, now_ms, RETENTION) {
        if let Err(err) = std::fs::remove_file(dir.join(name)) {
            tracing::warn!(%camera_id, segmento = name, error = %err, "no se pudo borrar");
        }
    }
}

/// Los nombres de los archivos del directorio de una camara.
fn segment_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// La hora actual en milisegundos desde 1970 (UTC).
fn now_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
}
