//! Lectura de archivos que solo puede leer su dueño: el secreto de firma de
//! BLACKBOX y las fuentes del grabador, que llevan la contraseña de cada
//! camara (ADR-13).
//!
//! Si el grupo u otros usuarios tienen algun permiso sobre el archivo, no se
//! lee: el secreto ya no es solo de quien lo instalo, se use o no. Es la misma
//! regla que aplica `ssh` a las claves privadas.
//!
//! Los errores no llevan el contenido del archivo ni la ruta: cada llamador
//! arma su propio mensaje con la ruta y como arreglarlo.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Bits de permiso del grupo y de otros usuarios. Con cualquiera de ellos en
/// uno, el archivo no se lee.
pub const SHARED_PERMISSION_BITS: u32 = 0o077;

/// Por que no se leyo un archivo privado.
#[derive(Debug)]
pub enum PrivateFileError {
    /// No se pudo abrir: no existe, o no hay permiso para leerlo.
    Open(io::Error),
    /// Se abrio, pero no se pudieron leer sus permisos.
    Metadata(io::Error),
    /// El grupo u otros usuarios tienen algun permiso. `mode` son los nueve
    /// bits de permiso, por ejemplo `0o644`.
    Shared { mode: u32 },
    /// Se abrio y tiene los permisos correctos, pero fallo la lectura.
    Read(io::Error),
}

impl fmt::Display for PrivateFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(_) => f.write_str("no se pudo abrir el archivo"),
            Self::Metadata(_) => f.write_str("no se pudieron leer los permisos del archivo"),
            Self::Shared { mode } => write!(
                f,
                "el archivo tiene permisos {mode:03o}: el grupo u otros usuarios pueden usarlo"
            ),
            Self::Read(_) => f.write_str("no se pudo leer el archivo"),
        }
    }
}

impl std::error::Error for PrivateFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(err) | Self::Metadata(err) | Self::Read(err) => Some(err),
            Self::Shared { .. } => None,
        }
    }
}

/// Lee el archivo `path` entero, solo si el grupo y otros usuarios no tienen
/// ningun permiso sobre el.
///
/// Los permisos se miran sobre el archivo ya abierto, y antes de leer: asi lo
/// que se comprueba es exactamente lo que se lee, aunque alguien cambie el
/// archivo en el medio.
pub fn read_private_file(path: &Path) -> Result<Vec<u8>, PrivateFileError> {
    let mut file = File::open(path).map_err(PrivateFileError::Open)?;
    let metadata = file.metadata().map_err(PrivateFileError::Metadata)?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & SHARED_PERMISSION_BITS != 0 {
        return Err(PrivateFileError::Shared { mode });
    }
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(PrivateFileError::Read)?;
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file_with_mode(name: &str, mode: u32) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("common_private_file_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        std::fs::write(&path, "contenido privado").expect("escribir");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("permisos");
        path
    }

    #[test]
    fn only_the_owner_may_have_permissions() {
        assert_eq!(
            read_private_file(&file_with_mode("600", 0o600)).expect("0600 se lee"),
            b"contenido privado"
        );
        assert!(read_private_file(&file_with_mode("400", 0o400)).is_ok());

        for mode in [0o644, 0o640, 0o604, 0o620, 0o602, 0o610, 0o601, 0o777] {
            match read_private_file(&file_with_mode(&format!("{mode:o}"), mode)) {
                Err(PrivateFileError::Shared { mode: found }) => assert_eq!(found, mode),
                other => panic!("{mode:o} no se tiene que leer: {other:?}"),
            }
        }
    }

    #[test]
    fn a_missing_file_is_an_open_error_without_the_path() {
        let missing = std::env::temp_dir().join("common_private_file_no_existe_xyz");
        let err = read_private_file(&missing).expect_err("no existe");
        assert!(matches!(err, PrivateFileError::Open(_)), "{err:?}");
        assert!(!err.to_string().contains("no_existe_xyz"), "{err}");
    }
}
