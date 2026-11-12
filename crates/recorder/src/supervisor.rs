//! Un `ffmpeg` por camara: lo lanza, pasa su salida de error a `tracing` sin
//! credenciales, lo relanza si termina y lo detiene cuando el grabador se
//! apaga.
//!
//! Ningun `ffmpeg` sobrevive al grabador:
//! - al apagar con Ctrl+C o SIGTERM, cada supervisor le manda SIGTERM a su
//!   `ffmpeg` y lo espera (SIGKILL si no termina en `STOP_TIMEOUT`);
//! - si el grabador se cae sin apagar (un `panic`, o un `kill -9`), cada
//!   `ffmpeg` se lanzo con `PR_SET_PDEATHSIG`: el kernel le manda SIGTERM
//!   cuando muere el hilo que lo lanzo. El grabador corre en un solo hilo
//!   (`main.rs`), asi que ese hilo es el del proceso.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use crate::config::Source;
use crate::ffmpeg::{ffmpeg_args, redact, secrets_of};

/// Espera antes del primer relanzamiento, y despues de un `ffmpeg` que duro
/// mas de `HEALTHY_RUN`.
pub const FIRST_DELAY: Duration = Duration::from_secs(1);
/// Tope de la espera entre relanzamientos.
pub const MAX_DELAY: Duration = Duration::from_secs(30);
/// Un `ffmpeg` que duro mas que esto estaba funcionando: la espera vuelve a
/// empezar.
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);
/// Cuanto se espera a que `ffmpeg` cierre su segmento despues de SIGTERM.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Desbloquea todas las señales del hilo que llama. Ver `main`: la mascara
/// heredada puede tener SIGINT bloqueada.
pub fn unblock_all_signals() {
    // SAFETY: `sigemptyset` inicializa `set` antes de usarlo, y
    // `pthread_sigmask` solo cambia la mascara de este hilo.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut set);
        libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
    }
}

/// La espera antes de relanzar un `ffmpeg` que termino despues de correr
/// `ran_for`. `previous` es la espera anterior, o `None` si es el primer
/// relanzamiento: 1 s, 2 s, 4 s y asi, hasta `MAX_DELAY`. Vuelve a 1 s si el
/// `ffmpeg` duro mas de `HEALTHY_RUN`. Asi una fuente que falla al instante
/// no se relanza en un loop sin espera.
pub fn restart_delay(previous: Option<Duration>, ran_for: Duration) -> Duration {
    match previous {
        Some(previous) if ran_for <= HEALTHY_RUN => (previous * 2).min(MAX_DELAY),
        _ => FIRST_DELAY,
    }
}

/// Graba `source` hasta que `shutdown` pase a `true`.
pub async fn supervise(source: Source, segments_dir: PathBuf, mut shutdown: watch::Receiver<bool>) {
    let camera_id = source.camera_id.as_str();
    let secrets = secrets_of(&source.input);
    let mut delay: Option<Duration> = None;

    loop {
        if *shutdown.borrow() {
            return;
        }
        let started = Instant::now();
        let outcome = match spawn_ffmpeg(&source.input, &segments_dir) {
            Ok(mut child) => {
                tracing::info!(%camera_id, pid = child.id(), "ffmpeg grabando");
                if let Some(stderr) = child.stderr.take() {
                    tokio::spawn(forward_stderr(
                        stderr,
                        source.camera_id.clone(),
                        secrets.clone(),
                    ));
                }
                tokio::select! {
                    status = child.wait() => status.map_err(|err| redact(&err.to_string(), &secrets)),
                    _ = shutdown.changed() => {
                        stop(&mut child, camera_id).await;
                        return;
                    }
                }
            }
            // El error de `spawn` no lleva los argumentos, asi que no lleva
            // la URL.
            Err(err) => Err(redact(
                &format!("no se pudo lanzar ffmpeg: {err}"),
                &secrets,
            )),
        };

        let wait = restart_delay(delay, started.elapsed());
        delay = Some(wait);
        match outcome {
            Ok(status) => tracing::warn!(
                %camera_id,
                codigo = ?status.code(),
                senal = ?status.signal(),
                espera_s = wait.as_secs(),
                "ffmpeg termino: se relanza"
            ),
            Err(err) => tracing::warn!(
                %camera_id,
                error = %err,
                espera_s = wait.as_secs(),
                "ffmpeg no esta grabando: se relanza"
            ),
        }

        tokio::select! {
            _ = sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Lanza `ffmpeg` para grabar `input` en `segments_dir`, sin shell.
///
/// - `TZ=UTC`: `-strftime` usa la zona horaria del proceso, y los nombres
///   tienen que estar en UTC como los `timestamp_ms` de los incidentes.
/// - Sin entrada estandar: `ffmpeg` lee comandos del teclado, y en segundo
///   plano eso puede detenerlo.
fn spawn_ffmpeg(input: &str, segments_dir: &Path) -> io::Result<Child> {
    let mut command = Command::new("ffmpeg");
    command
        .args(ffmpeg_args(input, segments_dir))
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let parent = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
    // SAFETY: el closure corre en el hijo entre `fork` y `exec`, y solo llama
    // a `sigemptyset`, `sigprocmask`, `prctl` y `getppid`, que son
    // async-signal-safe. No toma locks ni reserva memoria.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            // `ffmpeg` arranca sin señales bloqueadas, sea cual sea la mascara
            // con que se lanzo el grabador: tiene que recibir el SIGTERM.
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            // Si el grabador murio antes del `prctl`, la señal ya no va a
            // llegar: mejor no arrancar.
            if libc::getppid() != parent {
                return Err(io::Error::other(
                    "el grabador termino mientras se lanzaba ffmpeg",
                ));
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Pasa cada linea de la salida de error de `ffmpeg` a un `warn!`, sin
/// credenciales. Se lee por bytes y no por texto: una linea que no es UTF-8
/// no puede cortar la lectura, porque con la tuberia llena `ffmpeg` se
/// bloquearia y dejaria de grabar.
async fn forward_stderr(stderr: ChildStderr, camera_id: String, secrets: Vec<String>) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim_end();
                if !text.is_empty() {
                    tracing::warn!(%camera_id, ffmpeg = %redact(text, &secrets), "salida de ffmpeg");
                }
            }
        }
    }
}

/// Detiene un `ffmpeg`: SIGTERM, para que cierre el segmento que esta
/// escribiendo, y SIGKILL si no termina en `STOP_TIMEOUT`.
async fn stop(child: &mut Child, camera_id: &str) {
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: `kill` no toca memoria del proceso; `pid` es el de un hijo
        // que todavia no se espero, asi que no pudo reusarse.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    match timeout(STOP_TIMEOUT, child.wait()).await {
        Ok(_) => tracing::info!(%camera_id, "ffmpeg detenido"),
        Err(_) => {
            tracing::warn!(%camera_id, "ffmpeg no termino con SIGTERM: se mata");
            if let Err(err) = child.kill().await {
                tracing::error!(%camera_id, error = %err, "no se pudo matar ffmpeg");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn the_delay_doubles_from_one_second_up_to_thirty() {
        let mut delay = None;
        let mut seen = Vec::new();
        for _ in 0..8 {
            let next = restart_delay(delay, secs(0));
            seen.push(next.as_secs());
            delay = Some(next);
        }
        assert_eq!(seen, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn the_delay_starts_over_after_a_run_longer_than_a_minute() {
        assert_eq!(restart_delay(Some(secs(16)), secs(61)), secs(1));
        assert_eq!(
            restart_delay(Some(secs(16)), secs(60)),
            secs(30),
            "un minuto justo no alcanza"
        );
        assert_eq!(restart_delay(Some(secs(2)), secs(59)), secs(4));
    }
}
