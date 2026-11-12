//! Donde esta el clip de cada incidente y que nombres se aceptan para
//! buscarlo.
//!
//! BLACKBOX escribe `clips/<incident_id>.mp4` (ADR-10) y PULSE lo sirve. Los
//! dos tienen que coincidir en el directorio, en que ids valen y en como se
//! arma la ruta, asi que la definicion vive aca y no en cada crate, igual que
//! los mensajes en `messages`.

use std::path::{Path, PathBuf};

/// Variable de entorno con el directorio de los clips. La leen BLACKBOX y
/// PULSE: se configura un solo lugar.
pub const CLIPS_DIR_ENV: &str = "BLACKBOX_CLIPS_DIR";

/// Directorio de los clips si `CLIPS_DIR_ENV` no esta definida. Relativo al
/// directorio de trabajo.
pub const DEFAULT_CLIPS_DIR: &str = "clips";

/// `true` si `name` sirve como parte de una ruta: entre 1 y 64 caracteres de
/// `[A-Za-z0-9_-]`. Un UUID v7 pasa; `..`, `/`, un espacio o `%` no.
///
/// Los ids llegan de afuera (VORTEX por ZeroMQ, el navegador por la URL) y
/// terminan en una ruta del disco: se valida antes de armarla.
pub fn is_valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// La ruta del clip de un incidente: `<dir>/<incident_id>.mp4`.
///
/// No valida: el llamador pasa un `incident_id` que ya paso por
/// `is_valid_name`. Si el archivo existe, esta completo (BLACKBOX lo escribe
/// con otro nombre y lo renombra al final).
pub fn clip_path(dir: &Path, incident_id: &str) -> PathBuf {
    dir.join(format!("{incident_id}.mp4"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uuid_v7_and_the_edges_of_the_length_are_valid() {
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
            "camara_ñ",
        ] {
            assert!(!is_valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn the_clip_lives_in_the_directory_with_the_mp4_extension() {
        assert_eq!(
            clip_path(Path::new("clips"), "abc-1"),
            PathBuf::from("clips/abc-1.mp4")
        );
    }
}
