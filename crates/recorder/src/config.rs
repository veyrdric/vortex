//! Que camaras graba el grabador y de donde lee cada una.
//!
//! - Las camaras son las de `config/cameras.toml` (`camera_id`), que el
//!   grabador solo lee.
//! - La fuente de cada una sale de un archivo de secretos aparte,
//!   `secrets/cameras.toml` (o el que diga `RECORDER_SOURCES_FILE`), porque la
//!   URL RTSP lleva la contrasena de la camara (ADR-13). Ese archivo solo lo
//!   puede leer su dueño: se exige lo mismo que con el secreto de BLACKBOX
//!   (`common::private_file`).
//!
//! **La URL nunca va a un mensaje.** Los errores nombran la fuente por su
//! posicion o por su `camera_id`, y un error de sintaxis TOML se informa solo
//! con su linea, porque el mensaje de `toml` cita la linea del archivo. `Source`
//! tiene un `Debug` propio que no muestra la URL.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use common::private_file::{PrivateFileError, read_private_file};

/// Ruta de `cameras.toml`, relativa al directorio de trabajo.
pub const CAMERAS_PATH: &str = "config/cameras.toml";

/// Variable de entorno con la ruta del archivo de fuentes.
pub const SOURCES_FILE_ENV: &str = "RECORDER_SOURCES_FILE";

/// Ruta del archivo de fuentes si `SOURCES_FILE_ENV` no esta definida.
pub const DEFAULT_SOURCES_PATH: &str = "secrets/cameras.toml";

/// Variable de entorno con el directorio de los segmentos.
pub const SEGMENTS_DIR_ENV: &str = "RECORDER_SEGMENTS_DIR";

/// Directorio de los segmentos si `SEGMENTS_DIR_ENV` no esta definida.
/// Relativo al directorio de trabajo, igual que `logs/` y `data/`.
pub const DEFAULT_SEGMENTS_DIR: &str = "segments";

/// De donde se graba una camara.
#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    pub camera_id: String,
    /// URL RTSP, con usuario y contrasena, o ruta de un archivo de video.
    /// Es un secreto: no se muestra en `Debug` ni en ningun mensaje.
    pub input: String,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("camera_id", &self.camera_id)
            .field("input", &"<oculta>")
            .finish()
    }
}

/// Los `camera_id` de `cameras.toml`, en su orden.
pub fn camera_ids(contents: &str) -> Result<Vec<String>, String> {
    let root = toml::Value::from_str(contents).map_err(|err| format!("TOML invalido: {err}"))?;
    let cameras = root
        .get("cameras")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "falta la lista [[cameras]]".to_string())?;
    cameras
        .iter()
        .enumerate()
        .map(|(n, camera)| {
            camera
                .get("camera_id")
                .and_then(toml::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("camara {}: falta 'camera_id'", n + 1))
        })
        .collect()
}

/// Valida el contenido del archivo de fuentes. Los errores no citan ninguna
/// `input`.
pub fn parse_sources(contents: &str) -> Result<Vec<Source>, String> {
    let root = toml::Value::from_str(contents).map_err(|err| match err.span() {
        Some(span) => format!(
            "no es TOML valido (linea {})",
            line_of(contents, span.start)
        ),
        None => "no es TOML valido".to_string(),
    })?;
    let Some(list) = root.get("sources") else {
        return Err("falta la lista [[sources]]".to_string());
    };
    let list = list
        .as_array()
        .ok_or_else(|| "'sources' tiene que ser una lista de tablas [[sources]]".to_string())?;

    let mut sources = Vec::with_capacity(list.len());
    let mut seen = HashSet::new();
    for (n, entry) in list.iter().enumerate() {
        let position = format!("sources, entrada {}", n + 1);
        let entry = entry
            .as_table()
            .ok_or_else(|| format!("{position}: no es una tabla"))?;
        let camera_id = match entry.get("camera_id") {
            None => return Err(format!("{position}: falta 'camera_id'")),
            Some(toml::Value::String(id)) if id.trim().is_empty() => {
                return Err(format!("{position}: 'camera_id' esta vacio"));
            }
            Some(toml::Value::String(id)) => id.clone(),
            Some(_) => return Err(format!("{position}: 'camera_id' tiene que ser texto")),
        };
        if !is_safe_dir_name(&camera_id) {
            return Err(format!(
                "{position}: el camera_id '{camera_id}' no sirve como nombre de directorio: \
                 solo letras, digitos, '-', '_' y '.', sin empezar con '.'"
            ));
        }
        let position = format!("{position} (camera_id '{camera_id}')");
        let input = match entry.get("input") {
            None => return Err(format!("{position}: falta 'input'")),
            Some(toml::Value::String(input)) if input.trim().is_empty() => {
                return Err(format!("{position}: 'input' esta vacio"));
            }
            Some(toml::Value::String(input)) => input.clone(),
            Some(_) => return Err(format!("{position}: 'input' tiene que ser texto")),
        };
        if !seen.insert(camera_id.clone()) {
            return Err(format!(
                "sources: el camera_id '{camera_id}' esta repetido (entrada {})",
                n + 1
            ));
        }
        sources.push(Source { camera_id, input });
    }
    Ok(sources)
}

/// Lee el archivo de fuentes, solo si su dueño es el unico con permisos.
pub fn read_sources(path: &Path) -> Result<Vec<Source>, String> {
    let p = path.display();
    let contents = read_private_file(path).map_err(|err| match err {
        PrivateFileError::Shared { mode } => format!(
            "el archivo de fuentes {p} tiene permisos {mode:03o}: el grupo u otros usuarios \
             pueden leer las contrasenas de las camaras. Dejalo solo para su dueño con \
             `chmod 600 {p}`"
        ),
        PrivateFileError::Open(err) => format!(
            "no se pudo abrir el archivo de fuentes {p}: {err}. Crealo con una entrada \
             [[sources]] por camara (camera_id e input) y `chmod 600 {p}`, o indica otra \
             ruta en {SOURCES_FILE_ENV}"
        ),
        PrivateFileError::Metadata(err) => {
            format!("no se pudieron leer los permisos de {p}: {err}")
        }
        PrivateFileError::Read(err) => format!("no se pudo leer el archivo de fuentes {p}: {err}"),
    })?;
    let contents = String::from_utf8(contents)
        .map_err(|_| format!("el archivo de fuentes {p} no es texto UTF-8"))?;
    parse_sources(&contents).map_err(|err| format!("archivo de fuentes {p}: {err}"))
}

/// Que se graba: las camaras de `cameras.toml` que tienen fuente.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Se graban, en el orden de `cameras.toml`.
    pub recorded: Vec<Source>,
    /// Estan en `cameras.toml` pero no tienen fuente: no se graban.
    pub without_source: Vec<String>,
    /// Tienen fuente pero no estan en `cameras.toml`: se ignoran.
    pub unknown: Vec<String>,
}

/// Cruza las camaras con las fuentes, y avisa lo que no se va a grabar: un
/// `info!` por camara sin fuente y un `warn!` por fuente de una camara que no
/// esta en `cameras.toml`.
pub fn plan(cameras: &[String], mut sources: Vec<Source>) -> Plan {
    let mut recorded = Vec::new();
    let mut without_source = Vec::new();
    for camera_id in cameras {
        match sources.iter().position(|s| &s.camera_id == camera_id) {
            Some(i) => recorded.push(sources.remove(i)),
            None => {
                tracing::info!(%camera_id, "la camara no tiene fuente: no se graba");
                without_source.push(camera_id.clone());
            }
        }
    }
    let unknown: Vec<String> = sources.into_iter().map(|s| s.camera_id).collect();
    for camera_id in &unknown {
        tracing::warn!(
            %camera_id,
            "hay una fuente para una camara que no esta en cameras.toml: se ignora"
        );
    }
    Plan {
        recorded,
        without_source,
        unknown,
    }
}

/// `camera_id` es el nombre del directorio de sus segmentos: no puede
/// escaparse de `segments/` ni ser oculto.
fn is_safe_dir_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Numero de linea (desde 1) del byte `offset` de `contents`.
fn line_of(contents: &str, offset: usize) -> usize {
    let end = offset.min(contents.len());
    contents.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    const PASSWORD: &str = "SuperSecreta123";
    const URL: &str = "rtsp://admin:SuperSecreta123@192.168.1.108:554/cam/realmonitor?channel=1";

    fn sources_file(name: &str, contents: &str, mode: u32) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("recorder_config_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("escribir fuentes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("permisos");
        path
    }

    fn one_source() -> String {
        format!("[[sources]]\ncamera_id = \"cam_industrial_01\"\ninput = \"{URL}\"\n")
    }

    /// Los tests que pasan por un `tracing` de este modulo corren de a uno,
    /// cada uno con su subscriber: `tracing` guarda por proceso si a alguien
    /// le interesa cada punto de log, y un test en paralelo sin subscriber
    /// puede dejar vacia la captura del de al lado.
    static TRACING: Mutex<()> = Mutex::new(());

    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("buffer").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
            type Writer = Buffer;
            fn make_writer(&'a self) -> Buffer {
                self.clone()
            }
        }

        let _turn = TRACING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, f);
        let logs = String::from_utf8(buffer.0.lock().expect("buffer").clone()).expect("UTF-8");
        (result, logs)
    }

    #[test]
    fn a_sources_file_others_can_read_is_rejected() {
        let open = sources_file("abierto.toml", &one_source(), 0o644);
        let err = read_sources(&open).expect_err("0644 no se acepta");
        assert!(err.contains("permisos 644"), "{err}");
        assert!(err.contains("chmod 600"), "{err}");

        let private = sources_file("privado.toml", &one_source(), 0o600);
        let sources = read_sources(&private).expect("0600 se acepta");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].camera_id, "cam_industrial_01");
        assert_eq!(sources[0].input, URL);
    }

    #[test]
    fn a_repeated_or_empty_camera_id_is_an_error() {
        let repeated = "[[sources]]\ncamera_id = \"cam_1\"\ninput = \"/a.mp4\"\n\
                        [[sources]]\ncamera_id = \"cam_1\"\ninput = \"/b.mp4\"\n";
        assert_eq!(
            parse_sources(repeated),
            Err("sources: el camera_id 'cam_1' esta repetido (entrada 2)".to_string())
        );
        assert_eq!(
            parse_sources("[[sources]]\ncamera_id = \"\"\ninput = \"/a.mp4\"\n"),
            Err("sources, entrada 1: 'camera_id' esta vacio".to_string())
        );
        assert_eq!(
            parse_sources("[[sources]]\ninput = \"/a.mp4\"\n"),
            Err("sources, entrada 1: falta 'camera_id'".to_string())
        );
    }

    #[test]
    fn other_invalid_sources_files() {
        for (contents, expected) in [
            ("", "falta la lista [[sources]]"),
            (
                "[[sources]]\ncamera_id = \"cam_1\"\n",
                "sources, entrada 1 (camera_id 'cam_1'): falta 'input'",
            ),
            (
                "[[sources]]\ncamera_id = \"cam_1\"\ninput = 7\n",
                "sources, entrada 1 (camera_id 'cam_1'): 'input' tiene que ser texto",
            ),
            (
                "[[sources]]\ncamera_id = \"../etc\"\ninput = \"/a.mp4\"\n",
                "sources, entrada 1: el camera_id '../etc' no sirve como nombre de directorio: solo letras, digitos, '-', '_' y '.', sin empezar con '.'",
            ),
        ] {
            assert_eq!(
                parse_sources(contents),
                Err(expected.to_string()),
                "{contents:?}"
            );
        }
    }

    #[test]
    fn a_source_for_an_unknown_camera_is_ignored_with_a_warning() {
        let cameras = vec!["cam_1".to_string(), "cam_2".to_string()];
        let sources = vec![
            Source {
                camera_id: "cam_2".to_string(),
                input: "/b.mp4".to_string(),
            },
            Source {
                camera_id: "cam_9".to_string(),
                input: URL.to_string(),
            },
        ];

        let (plan, logs) = capture_logs(|| plan(&cameras, sources));

        assert_eq!(plan.recorded.len(), 1);
        assert_eq!(plan.recorded[0].camera_id, "cam_2");
        assert_eq!(plan.without_source, vec!["cam_1"]);
        assert_eq!(plan.unknown, vec!["cam_9"]);
        assert!(
            logs.lines()
                .any(|l| l.contains("WARN") && l.contains("cam_9") && l.contains("se ignora")),
            "{logs}"
        );
        assert!(
            logs.lines()
                .any(|l| l.contains("INFO") && l.contains("cam_1") && l.contains("no se graba")),
            "{logs}"
        );
        assert!(!logs.contains(PASSWORD), "{logs}");
    }

    #[test]
    fn no_error_or_debug_output_contains_the_password() {
        // Errores con la URL en el archivo: de sintaxis en la linea de la URL,
        // de tipo, repetido, y con permisos abiertos.
        let cases = [
            format!("[[sources]]\ncamera_id = \"cam_1\"\ninput = \"{URL}\n"),
            format!("[[sources]]\ncamera_id = \"cam_1\"\ninput = [\"{URL}\"]\n"),
            format!(
                "[[sources]]\ncamera_id = \"cam_1\"\ninput = \"{URL}\"\n\
                 [[sources]]\ncamera_id = \"cam_1\"\ninput = \"{URL}\"\n"
            ),
            format!("input = \"{URL}\"\n"),
        ];
        for (n, contents) in cases.iter().enumerate() {
            let err = parse_sources(contents).expect_err("invalido");
            assert!(!err.contains(PASSWORD), "caso {n}: {err}");
            assert!(!err.contains("admin"), "caso {n}: {err}");

            let path = sources_file(&format!("invalido_{n}.toml"), contents, 0o600);
            let err = read_sources(&path).expect_err("invalido");
            assert!(!err.contains(PASSWORD), "caso {n}: {err}");
        }
        assert_eq!(
            parse_sources(&cases[0]),
            Err("no es TOML valido (linea 3)".to_string())
        );

        let open = sources_file("abierto_con_url.toml", &one_source(), 0o640);
        let err = read_sources(&open).expect_err("0640");
        assert!(!err.contains(PASSWORD), "{err}");

        let source = Source {
            camera_id: "cam_1".to_string(),
            input: URL.to_string(),
        };
        let debug = format!("{source:?} {:?}", vec![source.clone()]);
        assert!(!debug.contains(PASSWORD), "{debug}");
        assert!(debug.contains("cam_1"), "{debug}");
    }

    #[test]
    fn camera_ids_are_read_from_cameras_toml() {
        assert_eq!(
            camera_ids(
                "[[cameras]]\ncamera_id = \"a\"\n[[cameras]]\ncamera_id = \"b\"\nname = \"B\"\n"
            ),
            Ok(vec!["a".to_string(), "b".to_string()])
        );
        assert!(camera_ids("[[cameras]]\nname = \"sin id\"\n").is_err());

        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");
        let ids = camera_ids(&std::fs::read_to_string(real).expect("leer cameras.toml"))
            .expect("cameras.toml del repo");
        assert!(ids.contains(&"cam_industrial_01".to_string()));
    }
}
