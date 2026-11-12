//! Tests del binario `recorder` real, con `ffmpeg` de verdad. Los que lo
//! necesitan **fallan** con un mensaje claro si `ffmpeg` no esta instalado: un
//! test que sale sin probar nada no puede aparecer como pasado. Los que
//! comprueban un rechazo antes de lanzar nada no lo necesitan.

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

/// Falla el test, con un mensaje claro, si `ffmpeg` no esta instalado.
fn require_ffmpeg() {
    let available = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    assert!(
        available,
        "este test necesita ffmpeg y no esta instalado (o no esta en el PATH): instalalo para \
         correr los tests del grabador"
    );
}

/// Escribe `cameras.toml` con una camara y el archivo de fuentes con `input`.
fn configure(dir: &Path, input: &str, mode: u32) {
    configure_fields(dir, "\"cam_test\"", &format!("\"{input}\""), mode);
}

/// Como `configure`, pero `camera_id` e `input` son valores TOML ya escritos
/// (con sus comillas), para probar tal cual los casos del barrido.
fn configure_fields(dir: &Path, camera_id: &str, input: &str, mode: u32) {
    std::fs::write(
        dir.join("config/cameras.toml"),
        "[[cameras]]\ncamera_id = \"cam_test\"\nname = \"Camara de test\"\n",
    )
    .expect("escribir cameras.toml");
    let sources = dir.join("secrets/cameras.toml");
    std::fs::write(
        &sources,
        format!("[[sources]]\ncamera_id = {camera_id}\ninput = {input}\n"),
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
    require_ffmpeg();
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
    require_ffmpeg();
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
        logs.contains("Error opening input file ***."),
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
    require_ffmpeg();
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

    require_ffmpeg();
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
    require_ffmpeg();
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
        logs.contains("Error opening input file ***."),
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
        "no es una fuente valida",
    );
}

/// Los casos del barrido de la tercera auditoria de VORTEX-38: (id, `camera_id`
/// y `input` como valores TOML, `true` si el grabador tiene que arrancar). La
/// clave de prueba es `Zq…8Kv2024x`. Las filas `A` son URLs de red bien
/// escritas, las `R`, `C` y `D` son formas mal escritas.
#[rustfmt::skip]
const SWEEP: &[(&str, &str, &str, bool)] = &[
    ("A01_rtsp_plana", "'cam_test'", r#"'rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A02_RTSP_mayus", "'cam_test'", r#"'RTSP://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("A03_rtsps", "'cam_test'", r#"'rtsps://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A04_hash_cod", "'cam_test'", r#"'rtsp://admin:Zq%238Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A05_slash_cod", "'cam_test'", r#"'rtsp://admin:Zq%2F8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A06_quest_cod_min", "'cam_test'", r#"'rtsp://admin:Zq%3f8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A07_arroba_cruda", "'cam_test'", r#"'rtsp://admin:Zq@8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A08_arroba_cod", "'cam_test'", r#"'rtsp://admin:Zq%408Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A09_dospuntos_crudo", "'cam_test'", r#"'rtsp://admin:Zq:8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A10_pct_crudo", "'cam_test'", r#"'rtsp://admin:Zq%8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A11_pct_cod", "'cam_test'", r#"'rtsp://admin:Zq%258Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A12_espacio_medio", "'cam_test'", r#"'rtsp://admin:Zq 8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A13_comilla", "'cam_test'", r#""rtsp://admin:Zq'8Kv2024x@127.0.0.1:1/cam""#, true),
    ("A14_sin_usuario", "'cam_test'", r#"'rtsp://:Zq8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("A15_utf8", "'cam_test'", r#"'rtsp://admin:Zqñ8Kv2024x@127.0.0.1:1/cam'"#, true),
    ("R01_hash_crudo", "'cam_test'", r#"'rtsp://admin:Zq#8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R02_slash_crudo", "'cam_test'", r#"'rtsp://admin:Zq/8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R03_quest_crudo", "'cam_test'", r#"'rtsp://admin:Zq?8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R04_esp_delante", "'cam_test'", r#"' rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R05_esp_detras", "'cam_test'", r#"'rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam '"#, false),
    ("R06_tab_delante", "'cam_test'", r#""\trtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam""#, false),
    ("R07_http", "'cam_test'", r#"'http://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R08_HTTPS", "'cam_test'", r#"'HTTPS://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R09_rtsp_esp_esquema", "'cam_test'", r#"'rtsp ://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("R10_bom", "'cam_test'", r#""\uFEFFrtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam""#, false),
    ("R11_nbsp", "'cam_test'", r#""\u00A0rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam""#, false),
    ("R12_url_en_camera_id", r#"'rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, "'/nada.mp4'", false),
    ("C01_una_barra", "'cam_test'", r#"'rtsp:/admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C02_sin_barras", "'cam_test'", r#"'rtsp:admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C03_sin_dospuntos", "'cam_test'", r#"'rtsp//admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C04_sin_esquema", "'cam_test'", r#"'//admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C05_solo_userinfo", "'cam_test'", r#"'admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C06_contrabarras", "'cam_test'", r#"'rtsp:\\admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C07_tres_barras", "'cam_test'", r#"'rtsp:///admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("C08_http_una_barra", "'cam_test'", r#"'http:/admin:Zq8Kv2024x@127.0.0.1:1/cam'"#, false),
    ("D01_newline_medio", "'cam_test'", r#""rtsp://admin:Zq\n8Kv2024x@127.0.0.1:1/cam""#, false),
    ("D02_CR_medio", "'cam_test'", r#""rtsp://admin:Zq\r8Kv2024x@127.0.0.1:1/cam""#, false),
    // Archivos, que no estan en el barrido original: la ruta que no existe,
    // con `:` o con `//` no arranca.
    ("F02_no_existe", "'cam_test'", "'/nunca/existio.mp4'", false),
    ("F03_dospuntos", "'cam_test'", "'/tmp/a:b.mp4'", false),
    ("F04_dos_barras", "'cam_test'", "'//tmp/video.mp4'", false),
    ("F05_relativa", "'cam_test'", "'videos/9.mp4'", false),
];

/// Las partes de la clave de prueba que no pueden aparecer en la salida del
/// grabador, ni en ninguna forma reconocible.
const SWEEP_PIECES: &[&str] = &["Kv2024", "Zq", "8Kv", "admin", "%238", "%2F8", "%408"];

/// Cuantas veces aparece en `logs` alguna parte de la clave del barrido.
fn sweep_leaks(logs: &str) -> usize {
    SWEEP_PIECES.iter().map(|p| logs.matches(p).count()).sum()
}

#[test]
fn only_a_well_written_network_url_starts_and_no_input_ever_shows_the_password() {
    require_ffmpeg();
    // Un grabador por fila, todos a la vez: las que arrancan graban unos
    // segundos contra un puerto cerrado y se detienen con SIGTERM.
    let mut running = Vec::new();
    for (id, camera_id, input, starts) in SWEEP {
        let dir = work_dir(id);
        configure_fields(&dir, camera_id, input, 0o600);
        running.push((id, *starts, dir.clone(), spawn_recorder(&dir)));
    }
    std::thread::sleep(Duration::from_millis(4_000));

    let mut failures = Vec::new();
    for (id, starts, dir, recorder) in running {
        let alive = recorder.id();
        if starts {
            send_signal(&recorder, "TERM");
        }
        let output = wait_with_limit(recorder, Duration::from_secs(10));
        let logs = text(&output);
        let leaks = sweep_leaks(&logs);
        let ok = if starts {
            output.status.success() && logs.contains("grabador iniciado")
        } else {
            output.status.code() == Some(1)
                && !logs.contains("grabador iniciado")
                && !dir.join("segments").exists()
        };
        if !ok || leaks != 0 {
            failures.push(format!(
                "{id} (pid {alive}): arranco={}, esperado={starts}, apariciones={leaks}\n{logs}",
                output.status.code() != Some(1)
            ));
        } else {
            clean_up(&dir);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn an_existing_file_starts_and_a_missing_one_does_not() {
    require_ffmpeg();
    let dir = work_dir("archivo_existe");
    let video = test_video(&dir);
    configure(&dir, &video.display().to_string(), 0o600);
    let recorder = spawn_recorder(&dir);
    std::thread::sleep(Duration::from_millis(2_500));
    send_signal(&recorder, "TERM");
    let output = wait_with_limit(recorder, Duration::from_secs(10));
    let logs = text(&output);
    assert!(output.status.success(), "{logs}");
    assert!(logs.contains("grabador iniciado"), "{logs}");
    clean_up(&dir);

    let dir = work_dir("archivo_no_existe");
    configure(&dir, "/nunca/existio.mp4", 0o600);
    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);
    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("sources, entrada 1"), "{logs}");
    assert!(logs.contains("ese archivo no existe"), "{logs}");
    assert!(!logs.contains("nunca"), "no cita la ruta: {logs}");
    clean_up(&dir);
}

#[test]
fn a_toml_syntax_error_never_quotes_the_line_with_the_url() {
    // Sobre cameras.toml y sobre el archivo de fuentes, con una URL con
    // credenciales en la linea del error.
    let url = "rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam";

    let dir = work_dir("toml_cameras");
    configure(&dir, "/a.mp4", 0o600);
    std::fs::write(
        dir.join("config/cameras.toml"),
        format!("[[cameras]]\ncamera_id = \"cam_test\"\nname = {url} oops\n"),
    )
    .expect("escribir cameras.toml");
    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);
    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("linea 3, columna"), "{logs}");
    assert_eq!(sweep_leaks(&logs), 0, "{logs}");
    assert!(!logs.contains("rtsp://"), "{logs}");
    clean_up(&dir);

    let dir = work_dir("toml_fuentes");
    configure(&dir, "/a.mp4", 0o600);
    let sources = dir.join("secrets/cameras.toml");
    std::fs::write(
        &sources,
        format!("[[sources]]\ncamera_id = \"cam_test\"\ninput = {url} oops\n"),
    )
    .expect("escribir fuentes");
    std::fs::set_permissions(&sources, std::fs::Permissions::from_mode(0o600)).expect("permisos");
    let output = wait_with_limit(spawn_recorder(&dir), Duration::from_secs(10));
    let logs = text(&output);
    assert_eq!(output.status.code(), Some(1), "{logs}");
    assert!(logs.contains("linea 3, columna"), "{logs}");
    assert_eq!(sweep_leaks(&logs), 0, "{logs}");
    assert!(!logs.contains("rtsp://"), "{logs}");
    clean_up(&dir);
}
