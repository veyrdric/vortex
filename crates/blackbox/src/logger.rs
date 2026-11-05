//! Escritura append-only del log forense (`logs/incidents.jsonl`) y su
//! verificacion de integridad.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::integrity::{self, HMAC_FIELD, hmac_secret};

/// Comprueba que un mensaje recibido se pueda firmar: tiene que ser un objeto
/// JSON con un campo `type` de texto y sin campo `hmac`. Un `hmac` que llega
/// de afuera se rechaza porque se confundiria con la firma que agrega
/// BLACKBOX.
fn signable(message: &Value) -> Result<&Map<String, Value>> {
    let Some(object) = message.as_object() else {
        bail!("el mensaje no es un objeto JSON");
    };
    if !object.get("type").is_some_and(Value::is_string) {
        bail!("el mensaje no tiene un campo 'type' de texto");
    }
    if object.contains_key(HMAC_FIELD) {
        bail!("el mensaje ya trae un campo 'hmac'");
    }
    Ok(object)
}

/// Firma un mensaje y lo agrega al log como una linea: el objeto recibido mas
/// el campo `hmac`. Si el mensaje no se puede firmar (ver `signable`),
/// devuelve `Err` sin escribir nada.
///
/// `OpenOptions::append` asegura que cada llamada escribe al final del
/// archivo, sin sobreescribir ni truncar lo ya escrito.
pub fn append_message(path: &Path, message: &Value, secret: &[u8]) -> Result<()> {
    let object = signable(message)?;
    let hmac = integrity::compute_hmac(object, secret)?;

    let mut line = object.clone();
    line.insert(HMAC_FIELD.to_string(), Value::String(hmac));
    let line = serde_json::to_string(&line).context("no se pudo serializar la linea del log")?;

    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("no se pudo crear el directorio {}", dir.display()))?;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("no se pudo abrir {} para escritura", path.display()))?;

    writeln!(file, "{line}")
        .with_context(|| format!("no se pudo escribir en {}", path.display()))?;

    // fsync explicito: writeln! solo deja los bytes en el page cache del
    // kernel. BLACKBOX es el log forense de una planta industrial — un
    // EmergencyStop suele venir acompañado de un corte de energia real
    // (paro de emergencia, disparo de disyuntores). Si la maquina pierde
    // alimentacion antes de que el kernel decida volcar el page cache,
    // la linea nunca llega al disco fisico y la evidencia se pierde para
    // siempre. sync_data() fuerza esa escritura antes de devolver Ok.
    file.sync_data()
        .with_context(|| format!("no se pudo sincronizar a disco {}", path.display()))
}

/// Verifica que TODAS las entradas del log tengan un HMAC valido para la
/// clave actual (`BLACKBOX_SECRET` o el default de desarrollo). Devuelve
/// `Ok(false)` ante la primera entrada cuyo HMAC no coincide (alterada);
/// `Err` si el archivo no se puede leer o alguna linea no tiene la forma de
/// una entrada del formato actual (ver `integrity::verify_entry`).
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
        let linea = linea_res
            .with_context(|| format!("{path}: error leyendo la linea {}", line_number + 1))?;
        if linea.trim().is_empty() {
            continue;
        }
        let entry: Value = serde_json::from_str(&linea)
            .with_context(|| format!("{path}: la linea {} no es JSON valido", line_number + 1))?;

        if !integrity::verify_entry(&entry, &secret).with_context(|| {
            format!(
                "{path}: la linea {} no tiene la forma esperada",
                line_number + 1
            )
        })? {
            return Ok(false);
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn opened(track_id: u64) -> Value {
        json!({
            "type": "incident_opened",
            "incident_id": format!("0192f0c4-7a3b-7c2d-9e1f-{track_id:012}"),
            "track_id": track_id,
            "zone_id": 3,
            "camera_id": "cam_industrial_01",
            "class": "no_helmet",
            "rule": "no_helmet_red_emergency",
            "command": "emergency_stop",
            "timestamp_ms": 1_700_000_000_000u64,
        })
    }

    fn closed(track_id: u64) -> Value {
        json!({
            "type": "incident_closed",
            "incident_id": format!("0192f0c4-7a3b-7c2d-9e1f-{track_id:012}"),
            "timestamp_ms": 1_700_000_002_000u64,
            "reason": "left_zone",
        })
    }

    /// Ruta de log propia de cada test, vacia al empezar.
    fn fresh_log_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_logger_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    fn lines(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .expect("leer log")
            .lines()
            .map(|l| serde_json::from_str(l).expect("JSON valido"))
            .collect()
    }

    #[test]
    fn an_opened_and_a_closed_are_one_line_each_and_verify() {
        let path = fresh_log_path("abierto_y_cerrado.jsonl");
        let secret = integrity::hmac_secret();

        append_message(&path, &opened(1), &secret).expect("escribir apertura");
        append_message(&path, &closed(1), &secret).expect("escribir cierre");

        let escritas = lines(&path);
        assert_eq!(escritas.len(), 2);
        assert_eq!(escritas[0]["type"], "incident_opened");
        assert_eq!(escritas[1]["type"], "incident_closed");

        let valido =
            verify_log_integrity(path.to_str().expect("ruta valida")).expect("archivo legible");
        assert!(valido);
    }

    #[test]
    fn the_line_is_the_received_object_plus_hmac() {
        let path = fresh_log_path("objeto_mas_hmac.jsonl");
        append_message(&path, &opened(1), b"clave-de-test").expect("escribir");

        let mut linea = lines(&path).remove(0);
        assert!(linea["hmac"].is_string());
        if let Some(object) = linea.as_object_mut() {
            object.remove("hmac");
        }
        assert_eq!(linea, opened(1));
    }

    #[test]
    fn verify_log_integrity_returns_false_if_a_line_is_tampered() {
        let path = fresh_log_path("linea_alterada.jsonl");
        let secret = integrity::hmac_secret();
        for track_id in 1..=3u64 {
            append_message(&path, &opened(track_id), &secret).expect("escribir");
        }

        // Edicion a mano de una linea: cambia track_id sin recalcular el hmac.
        let contenido = std::fs::read_to_string(&path).expect("leer log");
        std::fs::write(
            &path,
            contenido.replace("\"track_id\":2", "\"track_id\":999"),
        )
        .expect("escribir");

        let valido =
            verify_log_integrity(path.to_str().expect("ruta valida")).expect("archivo legible");
        assert!(
            !valido,
            "una linea modificada a mano debe fallar la verificacion"
        );
    }

    #[test]
    fn logger_is_append_only_two_calls_produce_two_lines() {
        let path = fresh_log_path("append_only.jsonl");
        append_message(&path, &opened(1), b"clave-de-test").expect("primera escritura");
        append_message(&path, &opened(2), b"clave-de-test").expect("segunda escritura");

        let escritas = lines(&path);
        assert_eq!(
            escritas.len(),
            2,
            "cada llamada agrega una linea, nunca sobreescribe"
        );
        assert_eq!(escritas[0]["track_id"], 1);
        assert_eq!(escritas[1]["track_id"], 2);
    }

    #[test]
    fn a_message_that_cannot_be_signed_writes_nothing() {
        let path = fresh_log_path("no_firmable.jsonl");
        let mut con_hmac = opened(1);
        con_hmac["hmac"] = json!("puesto por el emisor");

        for message in [
            json!([1, 2, 3]),
            json!("texto"),
            json!({"track_id": 1}),
            json!({"type": 5}),
            con_hmac,
        ] {
            assert!(
                append_message(&path, &message, b"clave-de-test").is_err(),
                "{message}"
            );
        }
        assert!(!path.exists(), "ningun mensaje rechazado debe crear el log");
    }

    #[test]
    fn an_unknown_type_is_written_and_verifies() {
        let path = fresh_log_path("tipo_nuevo.jsonl");
        let secret = integrity::hmac_secret();
        append_message(&path, &json!({"type": "heartbeat", "ts_ms": 1}), &secret)
            .expect("escribir");

        let valido =
            verify_log_integrity(path.to_str().expect("ruta valida")).expect("archivo legible");
        assert!(valido);
    }

    #[test]
    fn verify_log_integrity_errors_on_missing_file() {
        assert!(verify_log_integrity("/ruta/que/no/existe/incidents.jsonl").is_err());
    }
}
