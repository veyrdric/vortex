//! Escritura append-only del log forense (`logs/incidents.jsonl`) y su
//! verificacion de integridad.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::integrity::{self, SignedFields, hmac_secret};

/// Un evento critico ya normalizado, listo para firmarse y persistirse.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp_ns: u64,
    pub track_id: u64,
    pub zone_id: u64,
    pub camera_id: String,
    pub class: String,
    pub rule: String,
    pub action: String,
}

impl LogEntry {
    /// Vista de los campos que cubre la firma, en el orden del contrato.
    fn signed_fields(&self) -> SignedFields<'_> {
        SignedFields {
            timestamp_ns: self.timestamp_ns,
            track_id: self.track_id,
            zone_id: self.zone_id,
            camera_id: &self.camera_id,
            class: &self.class,
            rule: &self.rule,
            action: &self.action,
        }
    }
}

/// Agrega una entrada al log, firmada con HMAC-SHA256. `OpenOptions::append`
/// asegura que cada llamada escribe al final del archivo (nunca sobreescribe
/// ni trunca lo ya escrito) — append-only tal como pide la tarea.
pub fn append_entry(path: &Path, entry: &LogEntry, secret: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("no se pudo crear el directorio {}", dir.display()))?;
    }

    let hmac = integrity::compute_hmac(&entry.signed_fields(), secret)?;

    let linea = json!({
        "timestamp_ns": entry.timestamp_ns,
        "track_id": entry.track_id,
        "zone_id": entry.zone_id,
        "camera_id": entry.camera_id,
        "class": entry.class,
        "rule": entry.rule,
        "action": entry.action,
        "hmac": hmac,
    })
    .to_string();

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("no se pudo abrir {} para escritura", path.display()))?;

    writeln!(file, "{linea}").with_context(|| format!("no se pudo escribir en {}", path.display()))?;

    // fsync explicito: writeln! solo deja los bytes en el page cache del
    // kernel. BLACKBOX es el log forense de una planta industrial — un
    // EmergencyStop suele venir acompañado de un corte de energia real
    // (paro de emergencia, disparo de disyuntores). Si la maquina pierde
    // alimentacion antes de que el kernel decida volcar el page cache,
    // la linea nunca llega al disco fisico y la evidencia se pierde para
    // siempre. sync_data() fuerza esa escritura antes de devolver Ok.
    file.sync_data().with_context(|| format!("no se pudo sincronizar a disco {}", path.display()))
}

/// Verifica que TODAS las entradas del log tengan un HMAC valido para la
/// clave actual (`BLACKBOX_SECRET` o el default de desarrollo). Devuelve
/// `Ok(false)` ante la primera entrada cuyo HMAC no coincide (alterada);
/// `Err` solo si el archivo no se puede leer o alguna linea ni siquiera es
/// un JSON con la forma esperada (corrupcion mas alla de "HMAC invalido").
pub fn verify_log_integrity(path: &str) -> Result<bool> {
    let secret = hmac_secret();
    // Streaming linea por linea (BufReader) en vez de read_to_string: un
    // log de auditoria 24/7 en produccion puede crecer a cientos de MB o
    // GB. Cargarlo entero en un String contiguo del heap arriesga un OOM
    // en una PC industrial o nodo embebido con memoria acotada; esto
    // mantiene la complejidad espacial en O(1) sin importar el tamaño del
    // archivo.
    let file = File::open(path).with_context(|| format!("no se pudo leer {path}"))?;
    let reader = BufReader::new(file);

    for (line_number, linea_res) in reader.lines().enumerate() {
        let linea =
            linea_res.with_context(|| format!("{path}: error leyendo la linea {}", line_number + 1))?;
        if linea.trim().is_empty() {
            continue;
        }
        let entry: Value = serde_json::from_str(&linea)
            .with_context(|| format!("{path}: la linea {} no es JSON valido", line_number + 1))?;

        if !integrity::verify_entry(&entry, &secret)
            .with_context(|| format!("{path}: la linea {} no tiene la forma esperada", line_number + 1))?
        {
            return Ok(false);
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entry(track_id: u64) -> LogEntry {
        LogEntry {
            timestamp_ns: 1_700_000_000_000_000_000 + track_id,
            track_id,
            zone_id: 1,
            camera_id: "cam_industrial_01".to_string(),
            class: "no_helmet".to_string(),
            rule: "no_helmet_red_emergency".to_string(),
            action: "emergency_stop".to_string(),
        }
    }

    fn test_log_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_logger_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join(name)
    }

    #[test]
    fn three_entries_written_then_verified_are_valid() {
        let path = test_log_path("tres_entradas.jsonl");
        let secret = b"clave-de-test";

        for track_id in 1..=3u64 {
            append_entry(&path, &test_entry(track_id), secret).expect("escribir entrada");
        }

        // verify_log_integrity usa BLACKBOX_SECRET/default, no el `secret`
        // de este test: para probar el flujo end-to-end con una clave
        // conocida, verificamos directamente entrada por entrada.
        let contenido = std::fs::read_to_string(&path).expect("leer log");
        let lineas: Vec<&str> = contenido.lines().collect();
        assert_eq!(lineas.len(), 3);
        for linea in lineas {
            let entry: serde_json::Value = serde_json::from_str(linea).expect("JSON valido");
            assert!(integrity::verify_entry(&entry, secret).expect("entrada bien formada"));
        }
    }

    #[test]
    fn verify_log_integrity_returns_true_for_untampered_log_with_default_secret() {
        // Sin BLACKBOX_SECRET seteada, hmac_secret() usa el default de
        // desarrollo: append_entry con ese mismo secret debe verificar ok.
        let path = test_log_path("integridad_default.jsonl");
        let secret = integrity::hmac_secret();

        for track_id in 1..=3u64 {
            append_entry(&path, &test_entry(track_id), &secret).expect("escribir entrada");
        }

        let valido = verify_log_integrity(path.to_str().expect("ruta valida")).expect("archivo legible");
        assert!(valido);
    }

    #[test]
    fn verify_log_integrity_returns_false_if_an_entry_is_tampered() {
        let path = test_log_path("entrada_alterada.jsonl");
        let secret = integrity::hmac_secret();

        for track_id in 1..=3u64 {
            append_entry(&path, &test_entry(track_id), &secret).expect("escribir entrada");
        }

        // Simula la edicion manual de una linea: cambia track_id sin
        // recalcular el hmac.
        let contenido = std::fs::read_to_string(&path).expect("leer log");
        let tampered = contenido.replace("\"track_id\":2", "\"track_id\":999");
        std::fs::write(&path, tampered).expect("escribir log alterado");

        let valido = verify_log_integrity(path.to_str().expect("ruta valida")).expect("archivo legible");
        assert!(!valido, "una entrada modificada a mano debe fallar la verificacion");
    }

    #[test]
    fn logger_is_append_only_two_calls_produce_two_lines() {
        let path = test_log_path("append_only.jsonl");
        let secret = b"clave-de-test";

        append_entry(&path, &test_entry(1), secret).expect("primera escritura");
        append_entry(&path, &test_entry(2), secret).expect("segunda escritura");

        let contenido = std::fs::read_to_string(&path).expect("leer log");
        let lineas: Vec<&str> = contenido.lines().collect();
        assert_eq!(lineas.len(), 2, "cada llamada debe agregar una linea, nunca sobreescribir");

        let primera: serde_json::Value = serde_json::from_str(lineas[0]).expect("JSON valido");
        let segunda: serde_json::Value = serde_json::from_str(lineas[1]).expect("JSON valido");
        assert_eq!(primera["track_id"], 1);
        assert_eq!(segunda["track_id"], 2);
    }

    #[test]
    fn written_line_includes_camera_and_rule() {
        let path = test_log_path("camara_y_regla.jsonl");
        append_entry(&path, &test_entry(1), b"clave-de-test").expect("escribir entrada");

        let contenido = std::fs::read_to_string(&path).expect("leer log");
        let linea: serde_json::Value =
            serde_json::from_str(contenido.lines().next().expect("una linea")).expect("JSON valido");

        assert_eq!(linea["camera_id"], "cam_industrial_01");
        assert_eq!(linea["class"], "no_helmet");
        assert_eq!(linea["rule"], "no_helmet_red_emergency");
    }

    #[test]
    fn verify_log_integrity_errors_on_missing_file() {
        let result = verify_log_integrity("/ruta/que/no/existe/incidents.jsonl");
        assert!(result.is_err());
    }
}
