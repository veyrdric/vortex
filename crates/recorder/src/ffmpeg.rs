//! El comando de `ffmpeg` que graba una camara y el filtro que saca los
//! secretos de lo que `ffmpeg` imprime.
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

/// `true` si la fuente es una camara por red: empieza con `rtsp://` o
/// `rtsps://`, en minusculas. `ffmpeg` no reconoce `RTSP://` ("Protocol not
/// found"), asi que no se acepta como red. Cualquier otra cosa que pase la
/// validacion es un archivo de video, que se lee en loop para desarrollar y
/// probar sin camaras.
pub fn is_network_source(input: &str) -> bool {
    input.starts_with("rtsp://") || input.starts_with("rtsps://")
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

/// La parte de usuario y contrasena de una fuente de red: todo lo que esta
/// entre el `://` y la **ultima** `@` de la `input`, sin interpretar la URL.
/// `None` si no es una fuente de red o no lleva credenciales.
///
/// Se toma la ultima `@` y no se busca donde termina la "autoridad" de la URL
/// porque una contrasena puede tener `@`, `/`, `?` o `#` sin codificar, y
/// cualquier interpretacion de la URL la cortaria antes y dejaria la
/// contrasena a la vista.
pub fn credentials(input: &str) -> Option<&str> {
    let rest = input
        .strip_prefix("rtsps://")
        .or_else(|| input.strip_prefix("rtsp://"))?;
    let at = rest.rfind('@')?;
    (at > 0).then(|| &rest[..at])
}

/// `true` si las credenciales de la fuente tienen `/`, `?` o `#` sin
/// codificar. `ffmpeg` no las puede usar (con `#` dice "Port missing in uri"):
/// la camara no conectaria nunca, y el error se repetiria en cada
/// relanzamiento. Hay que codificarlos como `%2F`, `%3F` y `%23`.
pub fn has_unusable_credentials(input: &str) -> bool {
    credentials(input).is_some_and(|userinfo| userinfo.contains(['/', '?', '#']))
}

/// Los textos secretos de una fuente, que se tapan por valor en cada linea de
/// `ffmpeg` y en cada mensaje del grabador:
///
/// - la `input` entera, sea cual sea su forma;
/// - si es de red, el `usuario:clave` y la clave sola, cada uno tal como esta
///   en el archivo, decodificado (`%23` como `#`) y codificado (`#` como
///   `%23`).
///
/// Del mas largo al mas corto, para que un texto no deje a la vista el resto
/// de otro que lo contiene.
pub fn secrets_of(input: &str) -> Vec<String> {
    let mut secrets = Vec::new();
    let mut add = |text: String| {
        if !text.is_empty() && !secrets.contains(&text) {
            secrets.push(text);
        }
    };
    add(input.to_string());
    if let Some(userinfo) = credentials(input) {
        add_userinfo_forms(userinfo, &mut add);
    }
    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets
}

/// Las formas en que puede aparecer un `usuario:clave`.
fn add_userinfo_forms(userinfo: &str, add: &mut impl FnMut(String)) {
    add(userinfo.to_string());
    let decoded = percent_decode(userinfo);
    match decoded.split_once(':') {
        Some((user, password)) => {
            add(format!(
                "{}:{}",
                percent_encode(user),
                percent_encode(password)
            ));
            add(decoded.clone());
            if let Some((_, raw_password)) = userinfo.split_once(':')
                && password.chars().count() >= MIN_MASKED_PASSWORD
            {
                add(raw_password.to_string());
                add(password.to_string());
                add(percent_encode(password));
            }
        }
        None => {
            add(decoded.clone());
            add(percent_encode(&decoded));
        }
    }
}

/// `%XX` como el byte que representa. Un `%` que no va seguido de dos digitos
/// hexadecimales queda como esta, igual que lo deja `ffmpeg`.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            )
        {
            // Dos digitos hexadecimales siempre entran en un byte.
            out.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Cada byte fuera de los caracteres "no reservados" de una URL (letras,
/// digitos, `-`, `.`, `_` y `~`) como `%XX`.
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Una clave mas corta que esto no se busca suelta en las lineas: taparia
/// cualquier aparicion de esos caracteres. Igual se tapa dentro del
/// `usuario:clave`.
const MIN_MASKED_PASSWORD: usize = 4;

/// Una linea de `ffmpeg` (o un mensaje del grabador) sin secretos: cada texto
/// de `secrets` (ver `secrets_of`) se reemplaza por `***`, este donde este.
/// No se interpreta la URL: lo que cubre una contrasena con simbolos, o una
/// `input` mal escrita, es buscar el valor y nada mas.
pub fn redact(line: &str, secrets: &[String]) -> String {
    let mut masked = line.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        if masked.contains(secret.as_str()) {
            masked = masked.replace(secret.as_str(), "***");
        }
    }
    masked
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
        for input in ["rtsp://h/x", "rtsps://h/x"] {
            assert!(is_network_source(input), "{input}");
        }
        // `ffmpeg` no reconoce `RTSP://` ("Protocol not found").
        for input in [
            "RTSP://h/x",
            "Rtsps://h/x",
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
    fn credentials_in_a_url_are_hidden_by_value() {
        let input = "rtsp://admin:SuperSecreta123@127.0.0.1:1/cam";
        let secrets = secrets_of(input);
        assert_eq!(
            redact(
                "Error opening input file rtsp://admin:SuperSecreta123@127.0.0.1:1/cam.",
                &secrets
            ),
            "Error opening input file ***."
        );
        assert_eq!(
            redact("auth failed for admin:SuperSecreta123@host", &secrets),
            "auth failed for ***@host"
        );
        let with_at = secrets_of("rtsp://admin:p@ssw0rd@host:554/x");
        assert_eq!(
            redact("fallo con admin:p@ssw0rd en host", &with_at),
            "fallo con *** en host",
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
        assert_eq!(
            secrets,
            vec![
                "rtsp://admin:SuperSecreta123@192.168.1.108:554/cam",
                "admin:SuperSecreta123",
                "SuperSecreta123"
            ]
        );
        assert_eq!(
            redact(
                "auth failed for admin:SuperSecreta123 (SuperSecreta123)",
                &secrets
            ),
            "auth failed for *** (***)"
        );
        // Sin credenciales, el unico secreto es la `input` entera.
        assert_eq!(secrets_of("/videos/9.mp4"), vec!["/videos/9.mp4"]);
        assert_eq!(
            secrets_of("rtsp://192.168.1.108/cam"),
            vec!["rtsp://192.168.1.108/cam"]
        );
        assert_eq!(
            secrets_of("rtsp://admin:abc@h/x"),
            vec!["rtsp://admin:abc@h/x", "admin:abc"],
            "una clave muy corta no se busca suelta"
        );
    }

    // ── Correcciones del 11-11: contraseñas con simbolos ─────────────────

    /// Los pedazos de 3 caracteres de `text`: ninguno puede quedar a la vista.
    fn pieces(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars.windows(3).map(|w| w.iter().collect()).collect()
    }

    /// Las lineas que puede imprimir `ffmpeg` con una fuente: la URL tal cual
    /// (como en "Error opening input file"), y la clave sola en sus tres
    /// formas.
    fn lines_for(input: &str, raw: &str, decoded: &str, encoded: &str) -> Vec<String> {
        vec![
            format!("Error opening input file {input}."),
            format!("[rtsp @ 0x55] auth failed for {raw}"),
            format!("[rtsp @ 0x55] auth failed for {decoded}"),
            format!("[rtsp @ 0x55] auth failed for {encoded}"),
            format!("dos veces: {input} y {input}"),
        ]
    }

    #[test]
    fn passwords_with_symbols_never_survive_the_filter() {
        // (clave como esta en el archivo, decodificada, codificada)
        let cases = [
            ("Zq#8Wm4r", "Zq#8Wm4r", "Zq%238Wm4r"),
            ("Zq/8Wm4r", "Zq/8Wm4r", "Zq%2F8Wm4r"),
            ("Zq?8Wm4r", "Zq?8Wm4r", "Zq%3F8Wm4r"),
            ("Zq@8Wm4r", "Zq@8Wm4r", "Zq%408Wm4r"),
            ("Zq:8Wm4r", "Zq:8Wm4r", "Zq%3A8Wm4r"),
            ("Zq%8Wm4r", "Zq%8Wm4r", "Zq%258Wm4r"),
            ("Zq%238Wm4r", "Zq#8Wm4r", "Zq%238Wm4r"),
            ("Zq%2F8Wm4r", "Zq/8Wm4r", "Zq%2F8Wm4r"),
            ("Zq%3F8Wm4r", "Zq?8Wm4r", "Zq%3F8Wm4r"),
            ("Zq%408Wm4r", "Zq@8Wm4r", "Zq%408Wm4r"),
            ("Zq%3A8Wm4r", "Zq:8Wm4r", "Zq%3A8Wm4r"),
            ("Zq%258Wm4r", "Zq%8Wm4r", "Zq%258Wm4r"),
        ];
        for (raw, decoded, encoded) in cases {
            let input = format!("rtsp://admin:{raw}@192.168.1.108:554/cam/realmonitor?channel=1");
            let secrets = secrets_of(&input);
            for line in lines_for(&input, raw, decoded, encoded) {
                let masked = redact(&line, &secrets);
                for form in [raw, decoded, encoded] {
                    for piece in pieces(form) {
                        assert!(
                            !masked.contains(&piece),
                            "clave {raw}: queda '{piece}' en {masked:?} (linea {line:?})"
                        );
                    }
                }
                assert!(masked.contains("***"), "{masked}");
            }
        }
    }

    #[test]
    fn credentials_are_everything_up_to_the_last_at_sign() {
        assert_eq!(
            credentials("rtsp://admin:Zq@8W#m/4r?@192.168.1.108:554/cam?x=1"),
            Some("admin:Zq@8W#m/4r?")
        );
        assert_eq!(credentials("rtsp://192.168.1.108:554/cam"), None);
        assert_eq!(credentials("rtsp://@host/x"), None);
        assert_eq!(
            credentials("/videos/a@b.mp4"),
            None,
            "un archivo no tiene credenciales"
        );
    }

    #[test]
    fn only_slash_question_mark_and_hash_make_credentials_unusable() {
        for symbol in ['#', '/', '?'] {
            assert!(
                has_unusable_credentials(&format!("rtsp://admin:Zq{symbol}8@h:554/cam")),
                "{symbol}"
            );
        }
        for password in ["Zq@8", "Zq:8", "Zq%8", "Zq%238", "Zq%2F8", "Zq%3F8"] {
            assert!(
                !has_unusable_credentials(&format!("rtsp://admin:{password}@h:554/cam?x=1#y")),
                "{password}"
            );
        }
        assert!(
            !has_unusable_credentials("rtsp://h:554/cam?x=1#y"),
            "sin credenciales"
        );
        assert!(!has_unusable_credentials("/videos/a#b?.mp4"), "un archivo");
    }

    // ── Correccion 3 del 11-11: otros esquemas y espacios ─────────────────

    #[test]
    fn a_malformed_input_is_hidden_by_value_without_reading_the_url() {
        // `input` que la validacion rechaza: si llegaran a `ffmpeg` por otro
        // camino, la contrasena igual tiene que taparse. Nada de esto se
        // interpreta como URL, asi que se tapa la `input` entera.
        for input in [
            "RTSP://admin:Zq8Kv2024x@127.0.0.1:1/cam",
            "rtsp:/admin:Zq8Kv2024x@127.0.0.1:1/cam",
            "rtsp:admin:Zq8Kv2024x@127.0.0.1:1/cam",
            "//admin:Zq8Kv2024x@127.0.0.1:1/cam",
            "rtsp:\\\\admin:Zq8Kv2024x@127.0.0.1:1/cam",
            " rtsp://admin:Zq8Kv2024x@127.0.0.1:1/cam",
            "rtsp://admin:Zq\n8Kv2024x@127.0.0.1:1/cam",
            "http://admin:Zq#8Kv2024x@127.0.0.1:1/cam",
        ] {
            let secrets = secrets_of(input);
            for line in [
                format!("Error opening input file {input}."),
                format!("{input}: Invalid data found when processing input"),
                format!("dos veces: {input} y {input}"),
            ] {
                let masked = redact(&line, &secrets);
                for piece in ["Kv2024", "Zq", "admin"] {
                    assert!(
                        !masked.contains(piece),
                        "{input:?}: queda '{piece}' en {masked:?}"
                    );
                }
                assert!(masked.contains("***"), "{masked}");
            }
        }
    }

    #[test]
    fn percent_encoding_round_trips() {
        assert_eq!(percent_decode("Zq%238%2f%3A%25x"), "Zq#8/:%x");
        assert_eq!(
            percent_decode("Zq%8W%zz%"),
            "Zq%8W%zz%",
            "un % suelto queda"
        );
        assert_eq!(percent_encode("Zq#8/:%x-._~"), "Zq%238%2F%3A%25x-._~");
    }
}
