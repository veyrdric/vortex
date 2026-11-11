//! Tests del binario `recorder` real, con `ffmpeg` de verdad. Si `ffmpeg` no
//! esta instalado, los que lo necesitan se saltean y lo dicen.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PASSWORD: &str = "SuperSecreta123";

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Un directorio de trabajo propio de cada test, vacio.
fn work_dir(name: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("recorder_test_{name}_{}_{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).expect("crear config/");
    std::fs::create_dir_all(dir.join("secrets")).expect("crear secrets/");
    dir
}

fn ffmpeg_available() -> bool {
    let available = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("ffmpeg no esta instalado: se saltea este test");
    }
    available
}

/// Escribe `cameras.toml` con una camara y el archivo de fuentes con `input`.
fn configure(dir: &Path, input: &str, mode: u32) {
    std::fs::write(
        dir.join("config/cameras.toml"),
        "[[cameras]]\ncamera_id = \"cam_test\"\nname = \"Camara de test\"\n",
    )
    .expect("escribir cameras.toml");
    let sources = dir.join("secrets/cameras.toml");
    std::fs::write(
        &sources,
        format!("[[sources]]\ncamera_id = \"cam_test\"\ninput = \"{input}\"\n"),
    )
    .expect("escribir fuentes");
    std::fs::set_permissions(&sources, std::fs::Permissions::from_mode(mode)).expect("permisos");
}

/// Un video H.264 de 8 s a 10 cuadros por segundo, con un keyframe por
/// segundo (`-g 10`), como piden los requisitos de las camaras de ADR-10.
fn test_video(dir: &Path) -> PathBuf {
    let video = dir.join("prueba.mp4");
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=10")
        .args([
            "-t",
            "8",
            "-c:v",
            "libx264",
            "-g",
            "10",
            "-keyint_min",
            "10",
        ])
        .args(["-sc_threshold", "0", "-pix_fmt", "yuv420p"])
        .arg(&video)
        .stdin(Stdio::null())
        .status()
        .expect("lanzar ffmpeg para el video de prueba");
    assert!(status.success(), "no se pudo generar el video de prueba");
    video
}

/// Lanza el grabador en `dir`, con una zona horaria que no es UTC: si los
/// nombres de los segmentos salieran en hora local, quedarian 3 h corridos.
fn spawn_recorder(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_recorder"))
        .current_dir(dir)
        .env("TZ", "America/Argentina/Buenos_Aires")
        .env("NO_COLOR", "1")
        .env_remove("RECORDER_SOURCES_FILE")
        .env_remove("RECORDER_SEGMENTS_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("lanzar el grabador")
}

fn send_signal(child: &Child, signal: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(child.id().to_string())
        .status()
        .expect("lanzar kill");
    assert!(status.success(), "kill -{signal}");
}

/// Espera a que el grabador termine, como mucho `limit`.
fn wait_with_limit(mut child: Child, limit: Duration) -> Output {
    let start = Instant::now();
    while start.elapsed() < limit {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("salida del grabador");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    panic!("el grabador no termino en {limit:?}");
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Los procesos cuya linea de comando menciona `dir`: los `ffmpeg` de este
/// test, que graban ahi.
fn processes_using(dir: &Path) -> String {
    let output = Command::new("pgrep")
        .arg("-af")
        .arg(dir.as_os_str())
        .output()
        .expect("lanzar pgrep");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn segment_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("segments/cam_test"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .filter(|name| name.ends_with(".ts"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Borra el directorio de un test que paso. Si falla, queda para mirarlo.
fn clean_up(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// La hora UTC actual con el formato de los nombres, `AAAAMMDDTHHMMSS`.
fn utc_now_name() -> String {
    let output = Command::new("date")
        .args(["-u", "+%Y%m%dT%H%M%S"])
        .output()
        .expect("lanzar date");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn records_segments_named_in_utc_and_stops_its_ffmpeg_on_sigterm() {
    if !ffmpeg_available() {
        return;
    }
    let dir = work_dir("utc");
    let video = test_video(&dir);
    configure(&dir, &video.display().to_string(), 0o600);

    let before = utc_now_name();
    let recorder = spawn_recorder(&dir);
    std::thread::sleep(Duration::from_secs(7));
    let names = segment_names(&dir);
    let after = utc_now_name();
    assert!(
        !processes_using(&dir).is_empty(),
        "mientras graba, hay un ffmpeg en {}",
        dir.display()
    );

    send_signal(&recorder, "TERM");
    let output = wait_with_limit(recorder, Duration::from_secs(10));
    let logs = text(&output);

    assert!(output.status.success(), "{logs}");
    assert!(
        names.len() >= 2,
        "varios segmentos en 7 s: {names:?}\n{logs}"
    );
    for name in &names {
        let stem = name.trim_end_matches(".ts");
        // El primer segmento puede empezar en el segundo anterior a `before`.
        assert!(
            stem.len() == 15 && stem >= &before[..14] && stem <= after.as_str(),
            "{name} tiene que estar entre {before} y {after} (UTC)\n{logs}"
        );
    }
    assert_eq!(
        processes_using(&dir),
        "",
        "despues de SIGTERM no queda ningun ffmpeg"
    );
    assert!(logs.contains("ffmpeg detenido"), "{logs}");
    clean_up(&dir);
}

#[test]
fn a_failing_rtsp_source_is_relaunched_with_backoff_and_never_shows_the_password() {
    if !ffmpeg_available() {
        return;
    }
    let dir = work_dir("rtsp");
    // Puerto 1 de loopback: la conexion se rechaza al instante, y ffmpeg
    // imprime la URL completa en su error.
    configure(
        &dir,
        &format!("rtsp://admin:{PASSWORD}@127.0.0.1:1/cam"),
        0o600,
    );

    let recorder = spawn_recorder(&dir);
    std::thread::sleep(Duration::from_millis(5_500));
    send_signal(&recorder, "TERM");
    let output = wait_with_limit(recorder, Duration::from_secs(10));
    let logs = text(&output);

    assert!(!logs.contains(PASSWORD), "la contrasena aparece:\n{logs}");
    assert!(
        logs.contains("rtsp://***@127.0.0.1:1/cam"),
        "la salida de ffmpeg llega, sin credenciales:\n{logs}"
    );

    // Lanzamientos en 0 s, ~1 s y ~3 s, y el siguiente recien a los ~7 s: en
    // 5,5 s, tres lanzamientos y tres relanzamientos anunciados, no decenas.
    let restarts: Vec<&str> = logs
        .lines()
        .filter(|l| l.contains("ffmpeg termino: se relanza"))
        .collect();
    assert_eq!(restarts.len(), 3, "{logs}");
    for (line, wait) in restarts
        .iter()
        .zip(["espera_s=1", "espera_s=2", "espera_s=4"])
    {
        assert!(line.contains(wait), "{line}");
        assert!(line.contains("camera_id=cam_test"), "{line}");
    }
    clean_up(&dir);
}

#[test]
fn if_the_recorder_is_killed_its_ffmpeg_dies_too() {
    if !ffmpeg_available() {
        return;
    }
    let dir = work_dir("kill9");
    let video = test_video(&dir);
    configure(&dir, &video.display().to_string(), 0o600);

    let recorder = spawn_recorder(&dir);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!processes_using(&dir).is_empty(), "hay un ffmpeg grabando");

    // SIGKILL: el grabador no llega a detener nada.
    send_signal(&recorder, "KILL");
    let _ = wait_with_limit(recorder, Duration::from_secs(5));

    let start = Instant::now();
    while !processes_using(&dir).is_empty() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let left = processes_using(&dir);
    if !left.is_empty() {
        // Si el test falla, no deja un ffmpeg grabando para siempre.
        let _ = Command::new("pkill")
            .arg("-KILL")
            .arg("-f")
            .arg(dir.as_os_str())
            .status();
    }
    assert_eq!(left, "", "PR_SET_PDEATHSIG termina el ffmpeg");
    clean_up(&dir);
}

#[test]
fn a_sources_file_others_can_read_stops_the_recorder() {
    let dir = work_dir("permisos");
    configure(
        &dir,
        &format!("rtsp://admin:{PASSWORD}@127.0.0.1:1/cam"),
        0o644,
    );

    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);

    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("chmod 600"), "{logs}");
    assert!(logs.contains("permisos 644"), "{logs}");
    assert!(!logs.contains(PASSWORD), "{logs}");
    assert!(
        !dir.join("segments").exists(),
        "no crea nada antes de fallar"
    );
    clean_up(&dir);
}

/// Como en la prueba manual: lanzado en segundo plano por un script de fish,
/// el grabador hereda SIGINT bloqueada. Ctrl+C tiene que detenerlo igual.
#[test]
fn ctrl_c_stops_the_recorder_even_if_it_inherited_sigint_blocked() {
    use std::os::unix::process::CommandExt;

    if !ffmpeg_available() {
        return;
    }
    let dir = work_dir("sigint");
    let video = test_video(&dir);
    configure(&dir, &video.display().to_string(), 0o600);

    let mut command = Command::new(env!("CARGO_BIN_EXE_recorder"));
    command
        .current_dir(&dir)
        .env("NO_COLOR", "1")
        .env_remove("RECORDER_SOURCES_FILE")
        .env_remove("RECORDER_SEGMENTS_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: entre `fork` y `exec` solo se llama a funciones
    // async-signal-safe para bloquear SIGINT en el hijo.
    unsafe {
        command.pre_exec(|| {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Ok(())
        });
    }
    let recorder = command.spawn().expect("lanzar el grabador");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!processes_using(&dir).is_empty(), "hay un ffmpeg grabando");

    send_signal(&recorder, "INT");
    let start = Instant::now();
    let mut recorder = recorder;
    while start.elapsed() < Duration::from_secs(10) {
        if recorder.try_wait().expect("try_wait").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let exited = recorder.try_wait().expect("try_wait").is_some();
    if !exited {
        // Si el test falla, no deja el grabador ni su ffmpeg corriendo.
        let _ = recorder.kill();
        let _ = Command::new("pkill")
            .arg("-KILL")
            .arg("-f")
            .arg(dir.as_os_str())
            .status();
    }
    assert!(
        exited,
        "Ctrl+C con SIGINT heredada bloqueada no detuvo el grabador"
    );
    let output = recorder.wait_with_output().expect("salida del grabador");
    let logs = text(&output);
    assert!(output.status.success(), "{logs}");
    assert!(logs.contains("ffmpeg detenido"), "{logs}");
    assert_eq!(processes_using(&dir), "", "no queda ningun ffmpeg");
    clean_up(&dir);
}

/// Las formas de `Clave#2024x` que no pueden aparecer en ningun log: la clave
/// sin codificar, codificada, y sus pedazos reconocibles.
const SYMBOL_PASSWORD_PIECES: &[&str] = &["Clave", "#2024x", "%232024x", "2024x", "e#2", "e%23"];

#[test]
fn a_password_with_an_unencoded_hash_stops_the_recorder_without_showing_it() {
    let dir = work_dir("clave_hash");
    configure(&dir, "rtsp://admin:Clave#2024x@127.0.0.1:1/cam", 0o600);

    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);

    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("sources, entrada 1"), "{logs}");
    assert!(logs.contains("%23"), "dice como codificarla: {logs}");
    for piece in SYMBOL_PASSWORD_PIECES {
        assert!(!logs.contains(piece), "aparece '{piece}':\n{logs}");
    }
    assert!(!dir.join("segments").exists(), "no lanza nada");
    clean_up(&dir);
}

#[test]
fn a_password_with_an_encoded_hash_records_and_never_shows_it() {
    if !ffmpeg_available() {
        return;
    }
    let dir = work_dir("clave_hash_codificada");
    configure(&dir, "rtsp://admin:Clave%232024x@127.0.0.1:1/cam", 0o600);

    let recorder = spawn_recorder(&dir);
    std::thread::sleep(Duration::from_millis(3_500));
    send_signal(&recorder, "TERM");
    let output = wait_with_limit(recorder, Duration::from_secs(10));
    let logs = text(&output);

    assert!(
        output.status.success(),
        "arranca y se detiene bien:\n{logs}"
    );
    assert!(
        logs.contains("rtsp://***@127.0.0.1:1/cam"),
        "la salida de ffmpeg llega, tapada:\n{logs}"
    );
    for piece in SYMBOL_PASSWORD_PIECES {
        assert!(!logs.contains(piece), "aparece '{piece}':\n{logs}");
    }
    clean_up(&dir);
}

/// Las formas de `Cl#ave2024x` que no pueden aparecer en ningun log.
const OTHER_SCHEME_PASSWORD_PIECES: &[&str] = &["Cl#", "ave2024x", "%23ave", "l#a"];

/// Arranca el grabador con `input` y comprueba que no arranca, que nombra la
/// fuente por su posicion y que la clave no aparece en el log.
fn assert_rejected_without_password(name: &str, input: &str, reason: &str) {
    let dir = work_dir(name);
    configure(&dir, input, 0o600);

    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);

    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("sources, entrada 1"), "{logs}");
    assert!(logs.contains(reason), "dice que esta mal: {logs}");
    for piece in OTHER_SCHEME_PASSWORD_PIECES {
        assert!(!logs.contains(piece), "aparece '{piece}':\n{logs}");
    }
    assert!(!dir.join("segments").exists(), "no lanza nada");
    clean_up(&dir);
}

#[test]
fn a_source_with_a_leading_space_stops_the_recorder_without_showing_the_password() {
    assert_rejected_without_password(
        "espacio_delante",
        " rtsp://admin:Cl#ave2024x@127.0.0.1:1/cam",
        "espacios al principio o al final",
    );
}

#[test]
fn an_http_source_stops_the_recorder_without_showing_the_password() {
    assert_rejected_without_password(
        "esquema_http",
        "http://admin:Cl#ave2024x@127.0.0.1:1/cam",
        "esquema que el grabador no usa",
    );
}
