//! El corte de verdad, con `ffmpeg` y `ffprobe`: segmentos generados aca, el
//! mismo codigo que usa BLACKBOX. Si `ffmpeg` no esta instalado, los tests se
//! saltean y lo dicen.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use blackbox::clips::{ClipEvent, Cutter, Pending, Reason};
use sha2::{Digest, Sha256};

/// 2026-11-11 15:27:39 UTC.
const BASE_MS: u64 = 1_794_410_859_000;
const SEGMENT_SECS: u64 = 4;

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

macro_rules! require_ffmpeg {
    () => {
        if !(tool_available("ffmpeg") && tool_available("ffprobe")) {
            eprintln!("SALTEADO: ffmpeg o ffprobe no estan instalados");
            return;
        }
    };
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("blackbox_clip_cut_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("crear directorio");
    dir
}

/// Nombre del segmento que empieza `offset_secs` despues de `BASE_MS`.
fn segment_name(offset_secs: u64) -> String {
    let secs = 15 * 3_600 + 27 * 60 + 39 + offset_secs;
    format!(
        "20261111T{:02}{:02}{:02}.ts",
        secs / 3_600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Un video H.264 de 4 s con un keyframe por segundo, como los del grabador.
fn make_segment(path: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            "testsrc=size=160x120:rate=10:duration={SEGMENT_SECS}"
        ))
        .args([
            "-c:v", "libx264", "-g", "10", "-pix_fmt", "yuv420p", "-f", "mpegts",
        ])
        .arg(path)
        .status()
        .expect("lanzar ffmpeg");
    assert!(
        status.success(),
        "ffmpeg no pudo generar el segmento de prueba"
    );
}

fn duration_secs(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("lanzar ffprobe");
    assert!(
        out.status.success(),
        "ffprobe no pudo leer {}",
        path.display()
    );
    String::from_utf8(out.stdout)
        .expect("UTF-8")
        .trim()
        .parse()
        .expect("duracion")
}

fn sha256_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("leer");
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `count` segmentos seguidos de `camera` desde `BASE_MS`, copias del mismo
/// video. Devuelve la duracion de uno.
fn write_segments(segments: &Path, camera: &str, count: u64) -> f64 {
    let dir = segments.join(camera);
    std::fs::create_dir_all(&dir).expect("crear segmentos");
    let first = dir.join(segment_name(0));
    make_segment(&first);
    for n in 1..count {
        std::fs::copy(&first, dir.join(segment_name(n * SEGMENT_SECS))).expect("copiar");
    }
    duration_secs(&first)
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

/// Un incidente de 1 s cuya ventana arranca justo en el primer segmento
/// (`open = BASE + 15 s`, `close = open + 1 s`): `from = BASE`, `to = BASE + 31 s`.
fn pending(incident: &str, camera: &str) -> Pending {
    Pending {
        incident_id: incident.to_string(),
        camera_id: camera.to_string(),
        open_ms: BASE_MS + 15_000,
        close_ms: Some(BASE_MS + 16_000),
    }
}

#[test]
fn the_cut_gives_an_mp4_with_the_hash_of_the_message_and_the_sum_of_the_segments() {
    require_ffmpeg!();
    let root = fresh_dir("ok");
    // 10 segmentos de 4 s: la ventana (0 a 31 s) usa 8 y el noveno es el
    // posterior.
    let one = write_segments(&root.join("segments"), "cam_industrial_01", 10);
    let cutter = Cutter::new(root.join("segments"), root.join("clips"));

    let event = cutter.resolve(&pending("inc-ok", "cam_industrial_01"));

    let ClipEvent::ClipSealed(sealed) = event else {
        panic!("tenia que sellarse: {event:?}");
    };
    let clip = root.join("clips").join("inc-ok.mp4");
    assert_eq!(sealed.path, "clips/inc-ok.mp4");
    assert_eq!(sealed.sha256, sha256_hex(&clip));
    assert_eq!(sealed.from_ms, BASE_MS);
    assert_eq!(sealed.to_ms, BASE_MS + 32_000);
    let duration = duration_secs(&clip);
    assert!(
        (duration - 8.0 * one).abs() <= 0.5,
        "dura {duration} s y 8 segmentos suman {} s",
        8.0 * one
    );
    assert_eq!(
        files_in(&root.join("clips")),
        vec!["inc-ok.mp4".to_string()]
    );
}

#[test]
fn when_ffmpeg_fails_no_temporary_files_are_left_and_nothing_is_sealed() {
    require_ffmpeg!();
    let root = fresh_dir("falla");
    write_segments(&root.join("segments"), "cam_industrial_01", 10);
    // Un segmento que no es video, en el medio de la ventana.
    std::fs::write(
        root.join("segments")
            .join("cam_industrial_01")
            .join(segment_name(8)),
        b"esto no es video",
    )
    .expect("segmento roto");
    let cutter = Cutter::new(root.join("segments"), root.join("clips"));

    let event = cutter.resolve(&pending("inc-falla", "cam_industrial_01"));

    let ClipEvent::ClipUnavailable(unavailable) = event else {
        panic!("tenia que fallar: {event:?}");
    };
    assert_eq!(unavailable.reason, Reason::CutFailed);
    assert!(
        files_in(&root.join("clips")).is_empty(),
        "quedaron archivos: {:?}",
        files_in(&root.join("clips"))
    );
}
