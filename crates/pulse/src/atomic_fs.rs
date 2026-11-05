//! Escritura atomica de archivos de configuracion: escribe a un temporal en
//! el mismo directorio y lo renombra sobre el destino. `rename(2)` es
//! atomico en el mismo filesystem en POSIX: un SIGKILL/OOM-kill a mitad de
//! camino deja el temporal a medio escribir, pero el archivo real
//! (`zones.toml`/`rules.toml`) nunca queda en un estado parcialmente
//! escrito e invalido para el hot-reload de VORTEX.
//!
//! Nota de arquitectura: el nombre del temporal combina `std::process::id()`
//! con un contador in-process, lo cual es suficiente para un unico proceso
//! PULSE (la arquitectura actual). Si en el futuro se corrieran multiples
//! instancias de PULSE compartiendo el mismo directorio de config bajo un
//! PID namespace donde los pids se reciclan (ej. multiples contenedores),
//! el nombre del temporal podria colisionar. Fuera de alcance mientras
//! solo exista una instancia por despliegue.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static CONTADOR: AtomicU64 = AtomicU64::new(0);

pub fn atomic_write(path: &Path, contents: &str) -> Result<(), String> {
    let n = CONTADOR.fetch_add(1, Ordering::Relaxed);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));

    // Chequeo temprano: sin esto, un directorio destino mal configurado
    // (ej. "config/" no existe donde corre el proceso) falla con ENOENT
    // mencionando la ruta del TEMPORAL, no la del archivo de configuracion
    // real que el operador esta tratando de escribir. Confuso a la hora
    // de diagnosticar.
    if !dir.exists() {
        return Err(format!(
            "el directorio destino '{}' no existe (al intentar escribir {})",
            dir.display(),
            path.display()
        ));
    }

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("atomic");
    let tmp_path = dir.join(format!(".{name}.tmp-{}-{n}", std::process::id()));

    fs::write(&tmp_path, contents)
        .map_err(|e| format!("no se pudo escribir temporal {}: {e}", tmp_path.display()))?;

    fs::rename(&tmp_path, path).map_err(|e| {
        // Si el rename falla, no dejar el temporal huerfano tirado en disco.
        let _ = fs::remove_file(&tmp_path);
        format!(
            "no se pudo mover {} a {}: {e}",
            tmp_path.display(),
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_replaces_existing_file_content() {
        let dir = std::env::temp_dir().join(format!("pulse_atomic_fs_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("archivo.toml");

        fs::write(&path, "contenido viejo").expect("escribir contenido inicial");
        atomic_write(&path, "contenido nuevo").expect("escritura atomica");

        assert_eq!(
            fs::read_to_string(&path).expect("leer archivo"),
            "contenido nuevo"
        );
    }

    #[test]
    fn does_not_leave_a_temp_file_behind_on_success() {
        let dir = std::env::temp_dir().join(format!(
            "pulse_atomic_fs_test_notemp_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("archivo.toml");

        atomic_write(&path, "contenido").expect("escritura atomica");

        let entries: Vec<_> = fs::read_dir(&dir)
            .expect("leer directorio")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["archivo.toml".to_string()]);
    }
}
