//! El comando de `ffmpeg` que graba una camara y el filtro que saca las
//! credenciales de lo que `ffmpeg` imprime.
//!
//! El comando es el de ADR-10, Decision 1: copia el video tal como llega
//! (`-c copy`, sin decodificar) en segmentos de unos 2 s, cada uno con su
//! hora de inicio en el nombre. Se arma como lista de argumentos y se lanza
//! sin pasar por un shell, asi que nada de la URL se interpreta.

use std::ffi::OsString;
use std::path::Path;

use crate::segments::SEGMENT_NAME_PATTERN;

/// Duracion pedida para cada segmento, en segundos. `ffmpeg` solo puede
/// cortar en un keyframe, asi que el segmento real dura lo que haya hasta el
/// keyframe siguiente (ADR-10, requisitos de las camaras).
pub const SEGMENT_SECONDS: &str = "2";

/// `true` si la fuente es una camara por red. Cualquier otra cosa es un
/// archivo de video, que se lee en loop para desarrollar y probar sin
/// camaras.
pub fn is_network_source(input: &str) -> bool {
    let lower = input.get(..8).unwrap_or(input).to_ascii_lowercase();
    lower.starts_with("rtsp://") || lower.starts_with("rtsps://")
}

/// Los argumentos de `ffmpeg` para grabar `input` en `segments_dir`.
///
/// - Una camara RTSP va con `-rtsp_transport tcp`: sobre UDP, un paquete
///   perdido es un cuadro roto en la evidencia.
/// - Un archivo va con `-re -stream_loop -1`: se lee a velocidad real y en
///   loop, como si fuera una camara.
pub fn ffmpeg_args(input: &str, segments_dir: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-loglevel".into(), "error".into()];
    if is_network_source(input) {
        args.extend(["-rtsp_transport".into(), "tcp".into()]);
    } else {
        args.extend(["-re".into(), "-stream_loop".into(), "-1".into()]);
    }
    args.extend([
        "-i".into(),
        input.into(),
        "-map".into(),
        "0:v".into(),
        "-c".into(),
        "copy".into(),
        "-f".into(),
        "segment".into(),
        "-segment_time".into(),
        SEGMENT_SECONDS.into(),
        "-reset_timestamps".into(),
        "1".into(),
        "-strftime".into(),
        "1".into(),
        segments_dir.join(SEGMENT_NAME_PATTERN).into_os_string(),
    ]);
    args
}

/// Las partes secretas de la URL de una fuente: el `usuario:clave` completo y
/// la clave sola. Vacio si la URL no lleva credenciales.
pub fn secrets_of(input: &str) -> Vec<String> {
    let Some(userinfo) = userinfo_span(input, 0).map(|(from, to)| &input[from..to]) else {
        return Vec::new();
    };
    let mut secrets = vec![userinfo.to_string()];
    if let Some((_, password)) = userinfo.split_once(':')
        && password.len() >= MIN_MASKED_PASSWORD
    {
        secrets.push(password.to_string());
    }
    secrets
}

/// Una clave mas corta que esto no se busca suelta en las lineas: taparia
/// cualquier aparicion de esos caracteres. Igual se tapa dentro de la URL.
const MIN_MASKED_PASSWORD: usize = 4;

/// Una linea de `ffmpeg` sin credenciales.
///
/// - Toda URL con `esquema://usuario:clave@` queda `esquema://***@`.
///   `ffmpeg` imprime la URL de entrada al fallar al abrirla.
/// - Ademas, cada texto de `secrets` (ver `secrets_of`) que aparezca suelto
///   se tapa con `***`, por si `ffmpeg` cita la clave fuera de la URL.
pub fn redact(line: &str, secrets: &[String]) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = 0;
    while let Some((from, to)) = userinfo_span(line, rest) {
        out.push_str(&line[rest..from]);
        out.push_str("***");
        rest = to;
    }
    out.push_str(&line[rest..]);

    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

/// Donde esta el `usuario:clave` de la primera URL con credenciales a partir
/// del byte `start`: el rango entre `://` y la ultima `@` de la autoridad. La
/// autoridad termina en `/`, `?`, `#`, un espacio o una comilla.
fn userinfo_span(text: &str, start: usize) -> Option<(usize, usize)> {
    let mut search = start;
    while let Some(found) = text.get(search..)?.find("://") {
        let from = search + found + 3;
        let authority_end = text[from..]
            .find(|c: char| matches!(c, '/' | '?' | '#' | '"' | '\'') || c.is_whitespace())
            .map_or(text.len(), |end| from + end);
        if let Some(at) = text[from..authority_end].rfind('@') {
            return Some((from, from + at));
        }
        search = from;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn an_rtsp_source_gets_tcp_transport_and_no_loop() {
        let url = "rtsp://usuario:clave@192.168.1.108:554/cam/realmonitor?channel=1&subtype=0";
        let args = strings(&ffmpeg_args(url, &PathBuf::from("segments/cam_1")));
        assert_eq!(
            args,
            vec![
                "-loglevel",
                "error",
                "-rtsp_transport",
                "tcp",
                "-i",
                url,
                "-map",
                "0:v",
                "-c",
                "copy",
                "-f",
                "segment",
                "-segment_time",
                "2",
                "-reset_timestamps",
                "1",
                "-strftime",
                "1",
                "segments/cam_1/%Y%m%dT%H%M%S.ts",
            ]
        );
    }

    #[test]
    fn a_file_source_is_read_in_real_time_and_in_a_loop() {
        let args = strings(&ffmpeg_args(
            "/videos/9.mp4",
            &PathBuf::from("/tmp/segs/cam_1"),
        ));
        assert_eq!(
            args,
            vec![
                "-loglevel",
                "error",
                "-re",
                "-stream_loop",
                "-1",
                "-i",
                "/videos/9.mp4",
                "-map",
                "0:v",
                "-c",
                "copy",
                "-f",
                "segment",
                "-segment_time",
                "2",
                "-reset_timestamps",
                "1",
                "-strftime",
                "1",
                "/tmp/segs/cam_1/%Y%m%dT%H%M%S.ts",
            ]
        );
    }

    #[test]
    fn only_rtsp_and_rtsps_are_network_sources() {
        for input in ["rtsp://h/x", "rtsps://h/x", "RTSP://h/x"] {
            assert!(is_network_source(input), "{input}");
        }
        for input in [
            "/videos/9.mp4",
            "videos/rtsp.mp4",
            "http://h/x",
            "rtsp:/h",
            "",
            "ñ",
        ] {
            assert!(!is_network_source(input), "{input}");
        }
    }

    #[test]
    fn credentials_in_a_url_are_hidden() {
        assert_eq!(redact("rtsp://admin:abc@host/x", &[]), "rtsp://***@host/x");
        assert_eq!(
            redact(
                "Error opening input file rtsp://admin:SuperSecreta123@127.0.0.1:1/cam.",
                &[]
            ),
            "Error opening input file rtsp://***@127.0.0.1:1/cam."
        );
        assert_eq!(
            redact("dos: rtsp://a:b@h1/x y rtsps://c:d@h2/y", &[]),
            "dos: rtsp://***@h1/x y rtsps://***@h2/y"
        );
        assert_eq!(
            redact("rtsp://admin:p@ss@host:554/x", &[]),
            "rtsp://***@host:554/x",
            "una @ dentro de la clave tambien se tapa"
        );
    }

    #[test]
    fn a_line_without_credentials_does_not_change() {
        for line in [
            "[tcp @ 0x561deaa7f680] Connection to tcp://127.0.0.1:1?timeout=0 failed: Connection refused",
            "rtsp://host/x",
            "un mail como alguien@ejemplo.com no es una URL",
            "rtsp://host/x?user=a@b",
            "",
        ] {
            assert_eq!(redact(line, &[]), line);
        }
    }

    #[test]
    fn a_known_password_is_hidden_even_outside_a_url() {
        let secrets = secrets_of("rtsp://admin:SuperSecreta123@192.168.1.108:554/cam");
        assert_eq!(secrets, vec!["admin:SuperSecreta123", "SuperSecreta123"]);
        assert_eq!(
            redact(
                "auth failed for admin:SuperSecreta123 (SuperSecreta123)",
                &secrets
            ),
            "auth failed for *** (***)"
        );
        assert!(secrets_of("/videos/9.mp4").is_empty());
        assert!(secrets_of("rtsp://192.168.1.108/cam").is_empty());
        assert_eq!(
            secrets_of("rtsp://admin:abc@h/x"),
            vec!["admin:abc"],
            "una clave muy corta no se busca suelta"
        );
    }
}
