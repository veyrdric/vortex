//! Escritura append-only del log forense (`logs/incidents.jsonl`) y su
//! verificacion de integridad.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::integrity::{self, HMAC_FIELD};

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

/// Verifica que TODAS las entradas del log tengan un HMAC valido para
/// `secret`, que tiene que ser la clave con la que se escribio el log.
/// Devuelve `Ok(false)` ante la primera entrada cuyo HMAC no coincide
/// (alterada, o firmada con otra clave); `Err` si el archivo no se puede leer
/// o alguna linea no tiene la forma de una entrada del formato actual (ver
/// `integrity::verify_entry`).
pub fn verify_log_integrity(path: &str, secret: &[u8]) -> Result<bool> {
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

        if !integrity::verify_entry(&entry, secret).with_context(|| {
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

/// Que se encontro al comparar el log existente con la clave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastLine {
    /// No hay log: se va a crear con esta clave.
    Missing,
    /// El log existe pero no tiene ninguna linea.
    Empty,
    /// La ultima linea verifica con la clave.
    Matches,
    /// La ultima linea tiene la forma actual pero no verifica: el log se firmo
    /// con otra clave, o esa linea se altero.
    OtherSecret,
    /// La ultima linea no es una entrada del formato actual (no es JSON, o
    /// `integrity::verify_entry` la rechaza, por ejemplo por no tener `type`).
    OtherFormat,
}

/// Compara la ultima linea del log en `path` con `secret`, antes de agregarle
/// nada. Si BLACKBOX siguiera escribiendo con otra clave, el log quedaria con
/// firmas de dos claves y la verificacion fallaria sin que nadie haya
/// alterado nada; eso se descubriria recien en una auditoria.
///
/// Solo se mira la ultima linea: alcanza para saber con que clave y en que
/// formato se esta escribiendo. Las lineas en blanco del final se saltean.
/// `Err` solo si el archivo existe y no se puede leer.
pub fn check_last_line(path: &Path, secret: &[u8]) -> Result<LastLine> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(LastLine::Missing),
        Err(err) => {
            return Err(err).with_context(|| format!("no se pudo leer {}", path.display()));
        }
    };

    // El log de incidentes es chico (dos lineas por incidente): recorrerlo
    // entero para quedarse con la ultima es mas simple que leerlo desde el
    // final.
    let mut last = None;
    for line in BufReader::new(file).lines() {
        let line = line.with_context(|| format!("no se pudo leer {}", path.display()))?;
        if !line.trim().is_empty() {
            last = Some(line);
        }
    }
    let Some(last) = last else {
        return Ok(LastLine::Empty);
    };

    let Ok(entry) = serde_json::from_str::<Value>(&last) else {
        return Ok(LastLine::OtherFormat);
    };
    Ok(match integrity::verify_entry(&entry, secret) {
        Ok(true) => LastLine::Matches,
        Ok(false) => LastLine::OtherSecret,
        Err(_) => LastLine::OtherFormat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Clave de los tests, del largo minimo que exige `integrity::secret_from`.
    const SECRET: &[u8] = b"clave-de-test-de-32-bytes-o-mas!";
    const OTHER_SECRET: &[u8] = b"otra-clave-de-test-de-32-bytes!!";
    const _: () = assert!(SECRET.len() >= integrity::MIN_SECRET_BYTES);
    const _: () = assert!(OTHER_SECRET.len() >= integrity::MIN_SECRET_BYTES);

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

    #[test]
    fn a_polygon_vertex_is_signed_with_the_digits_it_arrived_with() {
        // 17 cifras que `serde_json` sin `float_roundtrip` relee 1 ulp distintas:
        // lo firmado tiene que ser lo que llego, no su version redondeada.
        let raw = r#"{"type":"incident_opened","zone":{"polygon":[[2.3675310036283594,4.2608398360635436]]}}"#;
        let message: Value = serde_json::from_str(raw).expect("JSON valido");
        let path = fresh_log_path("float_exact.log");

        append_message(&path, &message, SECRET).expect("firma");

        let line = &lines(&path)[0];
        assert_eq!(
            line["zone"]["polygon"][0],
            json!([2.3675310036283594, 4.2608398360635436])
        );
        let text = std::fs::read_to_string(&path).expect("leer log");
        assert!(text.contains("[2.3675310036283594,4.2608398360635436]"));
        assert!(verify_log_integrity(path.to_str().expect("utf8"), SECRET).expect("verifica"));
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

        append_message(&path, &opened(1), SECRET).expect("escribir apertura");
        append_message(&path, &closed(1), SECRET).expect("escribir cierre");

        let escritas = lines(&path);
        assert_eq!(escritas.len(), 2);
        assert_eq!(escritas[0]["type"], "incident_opened");
        assert_eq!(escritas[1]["type"], "incident_closed");

        let valido = verify_log_integrity(path.to_str().expect("ruta valida"), SECRET)
            .expect("archivo legible");
        assert!(valido);
    }

    #[test]
    fn the_line_is_the_received_object_plus_hmac() {
        let path = fresh_log_path("objeto_mas_hmac.jsonl");
        append_message(&path, &opened(1), SECRET).expect("escribir");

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
        for track_id in 1..=3u64 {
            append_message(&path, &opened(track_id), SECRET).expect("escribir");
        }

        // Edicion a mano de una linea: cambia track_id sin recalcular el hmac.
        let contenido = std::fs::read_to_string(&path).expect("leer log");
        std::fs::write(
            &path,
            contenido.replace("\"track_id\":2", "\"track_id\":999"),
        )
        .expect("escribir");

        let valido = verify_log_integrity(path.to_str().expect("ruta valida"), SECRET)
            .expect("archivo legible");
        assert!(
            !valido,
            "una linea modificada a mano debe fallar la verificacion"
        );
    }

    #[test]
    fn logger_is_append_only_two_calls_produce_two_lines() {
        let path = fresh_log_path("append_only.jsonl");
        append_message(&path, &opened(1), SECRET).expect("primera escritura");
        append_message(&path, &opened(2), SECRET).expect("segunda escritura");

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
                append_message(&path, &message, SECRET).is_err(),
                "{message}"
            );
        }
        assert!(!path.exists(), "ningun mensaje rechazado debe crear el log");
    }

    #[test]
    fn an_unknown_type_is_written_and_verifies() {
        let path = fresh_log_path("tipo_nuevo.jsonl");
        append_message(&path, &json!({"type": "heartbeat", "ts_ms": 1}), SECRET).expect("escribir");

        let valido = verify_log_integrity(path.to_str().expect("ruta valida"), SECRET)
            .expect("archivo legible");
        assert!(valido);
    }

    #[test]
    fn verify_log_integrity_errors_on_missing_file() {
        assert!(verify_log_integrity("/ruta/que/no/existe/incidents.jsonl", SECRET).is_err());
    }

    #[test]
    fn check_last_line_without_a_log_or_with_an_empty_one_lets_blackbox_start() {
        let path = fresh_log_path("no_existe.jsonl");
        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::Missing
        );

        std::fs::write(&path, "").expect("crear vacio");
        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::Empty
        );

        std::fs::write(&path, "\n\n").expect("solo lineas en blanco");
        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::Empty
        );
    }

    #[test]
    fn check_last_line_compares_the_last_line_with_the_secret() {
        let path = fresh_log_path("ultima_linea.jsonl");
        append_message(&path, &opened(1), SECRET).expect("escribir apertura");
        append_message(&path, &closed(1), SECRET).expect("escribir cierre");

        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::Matches
        );
        assert_eq!(
            check_last_line(&path, OTHER_SECRET).expect("legible"),
            LastLine::OtherSecret
        );
    }

    #[test]
    fn check_last_line_looks_at_the_last_line_not_the_first() {
        let path = fresh_log_path("dos_claves.jsonl");
        append_message(&path, &opened(1), OTHER_SECRET).expect("primera, con otra clave");
        append_message(&path, &closed(1), SECRET).expect("ultima, con la clave");
        let mut contents = std::fs::read_to_string(&path).expect("leer");
        contents.push('\n');
        std::fs::write(&path, contents).expect("linea en blanco al final");

        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::Matches
        );
    }

    #[test]
    fn check_last_line_reports_a_line_of_another_format() {
        let path = fresh_log_path("otro_formato.jsonl");
        // Linea real del formato de VORTEX-30, sin `type`.
        std::fs::write(
            &path,
            r#"{"action":"emergency_stop","camera_id":"cam_industrial_01","class":"no_helmet","hmac":"fd8e25a0765ba97ea6b34619537934f6109af09edac50642d6ffdf183f7de2ce","rule":"no_helmet_red_emergency","timestamp_ns":1793886410209000000,"track_id":1,"zone_id":3}"#,
        )
        .expect("escribir");
        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::OtherFormat
        );

        std::fs::write(&path, "{\"type\":\"incident_opened\",\"incid").expect("cortada");
        assert_eq!(
            check_last_line(&path, SECRET).expect("legible"),
            LastLine::OtherFormat
        );
    }

    #[test]
    fn verify_log_integrity_only_accepts_the_secret_the_log_was_written_with() {
        let path = fresh_log_path("otra_clave.jsonl");
        append_message(&path, &opened(1), SECRET).expect("escribir apertura");
        append_message(&path, &closed(1), SECRET).expect("escribir cierre");
        let path = path.to_str().expect("ruta valida");

        assert!(verify_log_integrity(path, SECRET).expect("archivo legible"));
        assert!(!verify_log_integrity(path, OTHER_SECRET).expect("archivo legible"));
    }
}
