//! HMAC-SHA256 por entrada del log forense: prueba que una linea no fue
//! alterada despues de escrita.
//!
//! Se firma el mensaje completo tal como llega, un objeto JSON con un campo
//! `type` de texto (enmienda del 05-11 de ADR-12). La linea del log es ese
//! objeto mas el campo `hmac`. Firmar el objeto entero, en lugar de una lista
//! fija de campos por tipo, hace que un tipo de mensaje nuevo no requiera
//! codigo nuevo aca, y que un campo agregado a una linea ya escrita invalide
//! su firma.
//!
//! La clave es un secreto propio de cada instalacion, de al menos 32 bytes,
//! que se lee de un archivo protegido (ver `read_secret_file`). No hay clave por defecto: una clave escrita en el
//! codigo la conoce cualquiera que lo lea, y con ella se fabrican lineas que
//! verifican (ADR-13, la clave de firma es un activo).
//!
//! Pendiente: las claves repetidas dentro de una linea y la deteccion de
//! lineas borradas van con la cadena de hashes de VORTEX-46.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use common::private_file::{PrivateFileError, read_private_file};
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Nombre del campo que agrega BLACKBOX con la firma. Queda fuera del mensaje
/// canonico, porque firmarlo seria circular.
pub const HMAC_FIELD: &str = "hmac";

/// Largo minimo de la clave, en bytes: el de la salida de SHA-256. Con menos,
/// adivinar la clave puede ser mas facil que adivinar una firma. La clave se
/// usa tal cual, como texto: los 64 caracteres de `openssl rand -hex 32` son
/// 64 bytes.
pub const MIN_SECRET_BYTES: usize = 32;

/// Lee la clave HMAC del archivo `path`.
///
/// El secreto es uno por instalacion: se genera una sola vez al instalar y
/// cada arranque lee el mismo archivo. BLACKBOX nunca lo genera ni lo
/// escribe. Las lineas firmadas con una clave solo verifican con esa misma
/// clave, asi que cambiarla obliga a archivar el log.
///
/// Da error si el archivo no se puede leer, si el grupo u otros usuarios
/// tienen algun permiso sobre el (como `ssh` con las claves privadas), o si
/// el contenido no es una clave valida (ver `secret_from`). Ningun error lleva
/// el contenido del archivo.
pub fn read_secret_file(path: &Path) -> Result<Vec<u8>> {
    let generate = format!(
        "Generalo una sola vez al instalar, con `openssl rand -hex 32 > {p}` y \
         `chmod 600 {p}`, y guarda una copia fuera de la MiniPC",
        p = path.display()
    );
    // La comprobacion de permisos es la de `common::private_file`, que
    // comparte con el grabador. Aca solo se arma el mensaje de cada caso.
    let contents = read_private_file(path).map_err(|err| match err {
        PrivateFileError::Open(err) => anyhow::Error::new(err).context(format!(
            "no se pudo abrir el secreto de BLACKBOX en {}. {generate}",
            path.display()
        )),
        PrivateFileError::Metadata(err) => anyhow::Error::new(err).context(format!(
            "no se pudieron leer los permisos de {}",
            path.display()
        )),
        PrivateFileError::Shared { mode } => anyhow!(
            "el secreto de BLACKBOX en {p} tiene permisos {mode:03o}: el grupo u otros \
             usuarios pueden usarlo. Dejalo solo para su dueño con `chmod 600 {p}`",
            p = path.display()
        ),
        PrivateFileError::Read(err) => anyhow::Error::new(err)
            .context(format!("no se pudo leer el secreto de {}", path.display())),
    })?;
    secret_from(&contents)
        .with_context(|| format!("secreto de BLACKBOX en {}. {generate}", path.display()))
}

/// Valida el contenido del archivo del secreto y devuelve la clave: el
/// contenido sin los espacios y saltos de linea del final, porque
/// `openssl rand -hex 32 > archivo` termina en `\n`. Da error si queda vacio
/// o si tiene menos de `MIN_SECRET_BYTES` bytes. Los errores no dicen ni el
/// valor ni su largo.
pub fn secret_from(contents: &[u8]) -> Result<Vec<u8>> {
    let secret = contents.trim_ascii_end();
    if secret.is_empty() {
        bail!("el secreto esta vacio");
    }
    if secret.len() < MIN_SECRET_BYTES {
        bail!("el secreto es demasiado corto: necesita al menos {MIN_SECRET_BYTES} bytes");
    }
    Ok(secret.to_vec())
}

/// Mensaje canonico sobre el que se firma: el objeto sin `hmac`, serializado
/// con las claves ordenadas alfabeticamente.
///
/// El orden lo da el `Map` de `serde_json`, que sin la feature
/// `preserve_order` es un `BTreeMap`, tambien en los objetos anidados. Asi la
/// firma no depende del orden en que llegaron las claves. Si alguna
/// dependencia activara `preserve_order`, el orden pasaria a ser el de
/// llegada; el test `the_same_line_with_keys_in_another_order_still_verifies`
/// lo detecta.
///
/// No es ambiguo: cada clave y cada string van entre comillas y escapados,
/// asi que no hay forma de mover contenido de un campo al vecino.
fn canonical_message(message: &Map<String, Value>) -> Result<String> {
    serde_json::to_string(message).context("no se pudo serializar el mensaje canonico")
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compara dos strings byte a byte en tiempo constante (no corta al primer
/// byte distinto). `==` sobre strings hace short-circuit y expone un canal
/// lateral de temporizacion (CWE-208): en una firma criptografica, jamas se
/// compara con `==`.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Calcula el HMAC-SHA256 (hex) de un mensaje sin `hmac`.
/// `Hmac::new_from_slice` solo falla con una clave de longitud invalida para
/// el tipo subyacente, lo cual HMAC no impone (acepta cualquier longitud de
/// clave por RFC 2104); el `Result` se propaga igual en lugar de asumirlo.
pub fn compute_hmac(message: &Map<String, Value>, secret: &[u8]) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(secret).context("clave HMAC invalida")?;
    mac.update(canonical_message(message)?.as_bytes());
    Ok(hex_encode(&mac.finalize().into_bytes()))
}

/// Verifica el HMAC de una linea ya parseada. Devuelve `Ok(false)` si la
/// firma no coincide (la linea fue alterada: un valor cambiado, un campo
/// agregado o un campo borrado), y `Err` si la linea esta mal formada: no es
/// un objeto, no tiene `type` de texto o no tiene `hmac`.
///
/// Las lineas de los formatos anteriores, sin `type`, dan `Err`: no estan
/// alteradas sino en otro formato, y quien verifica necesita distinguir los
/// dos casos. El verificador solo lee el formato actual; los logs anteriores
/// se archivan a mano antes de desplegar (ADR-12, Decision 5).
pub fn verify_entry(entry: &Value, secret: &[u8]) -> Result<bool> {
    let line = entry.as_object().context("la linea no es un objeto JSON")?;
    line.get("type")
        .and_then(Value::as_str)
        .context("falta 'type' de texto")?;
    let stored_hmac = line
        .get(HMAC_FIELD)
        .and_then(Value::as_str)
        .context("falta 'hmac'")?;

    let mut message = line.clone();
    message.remove(HMAC_FIELD);

    let expected_hmac = compute_hmac(&message, secret)?;
    Ok(constant_time_eq(
        expected_hmac.as_bytes(),
        stored_hmac.as_bytes(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    const SECRET: &[u8] = b"clave-de-test";

    fn opened() -> Map<String, Value> {
        let value = json!({
            "type": "incident_opened",
            "incident_id": "0192f0c4-7a3b-7c2d-9e1f-0123456789ab",
            "track_id": 7,
            "zone_id": 3,
            "camera_id": "cam_industrial_01",
            "class": "no_helmet",
            "rule": "no_helmet_red_emergency",
            "command": "emergency_stop",
            "timestamp_ms": 1_700_000_000_000u64,
        });
        match value {
            Value::Object(map) => map,
            _ => unreachable!("json! de un objeto siempre es un objeto"),
        }
    }

    /// Linea del log tal como la escribe `logger::append_message`.
    fn signed_line(message: &Map<String, Value>) -> Value {
        let mut line = message.clone();
        let hmac = compute_hmac(message, SECRET).expect("hmac valido");
        line.insert(HMAC_FIELD.to_string(), Value::String(hmac));
        Value::Object(line)
    }

    #[test]
    fn compute_hmac_is_deterministic_for_the_same_message() {
        assert_eq!(
            compute_hmac(&opened(), SECRET).expect("hmac valido"),
            compute_hmac(&opened(), SECRET).expect("hmac valido")
        );
    }

    #[test]
    fn the_canonical_message_has_its_keys_sorted() {
        let canonical = canonical_message(&opened()).expect("serializa");
        assert!(
            canonical
                .starts_with(r#"{"camera_id":"cam_industrial_01","class":"no_helmet","command""#),
            "{canonical}"
        );
        assert!(
            canonical.ends_with(r#""type":"incident_opened","zone_id":3}"#),
            "{canonical}"
        );
    }

    #[test]
    fn verify_entry_accepts_a_correctly_signed_line() {
        assert!(verify_entry(&signed_line(&opened()), SECRET).expect("linea bien formada"));
    }

    #[test]
    fn changing_any_value_invalidates_the_signature() {
        let original = signed_line(&opened());
        for key in opened().keys() {
            let mut tampered = original.clone();
            tampered[key] = json!("valor_alterado");
            assert!(
                !verify_entry(&tampered, SECRET).expect("linea bien formada"),
                "cambiar '{key}' debe invalidar la firma"
            );
        }
    }

    #[test]
    fn adding_a_field_invalidates_the_signature() {
        let mut tampered = signed_line(&opened());
        tampered["nota"] = json!("agregado despues de firmar");
        assert!(!verify_entry(&tampered, SECRET).expect("linea bien formada"));
    }

    #[test]
    fn removing_a_field_invalidates_the_signature() {
        let original = signed_line(&opened());
        for key in opened().keys().filter(|k| *k != "type") {
            let mut tampered = original.clone();
            if let Some(line) = tampered.as_object_mut() {
                line.remove(key);
            }
            assert!(
                !verify_entry(&tampered, SECRET).expect("linea bien formada"),
                "borrar '{key}' debe invalidar la firma"
            );
        }
    }

    /// Si alguna dependencia activa `preserve_order` de `serde_json`, el
    /// mensaje canonico pasa a depender del orden de llegada y este test falla.
    #[test]
    fn the_same_line_with_keys_in_another_order_still_verifies() {
        let hmac = compute_hmac(&opened(), SECRET).expect("hmac valido");
        let reordered = format!(
            r#"{{"hmac":"{hmac}","zone_id":3,"type":"incident_opened","track_id":7,"timestamp_ms":1700000000000,"rule":"no_helmet_red_emergency","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","command":"emergency_stop","class":"no_helmet","camera_id":"cam_industrial_01"}}"#
        );
        let entry: Value = serde_json::from_str(&reordered).expect("JSON valido");

        assert!(verify_entry(&entry, SECRET).expect("linea bien formada"));
    }

    /// Linea real del formato de VORTEX-30, sin `type`: esta en otro formato,
    /// no alterada.
    #[test]
    fn a_vortex_30_line_without_type_is_malformed_not_tampered() {
        let vieja = r#"{"action":"emergency_stop","camera_id":"cam_industrial_01","class":"no_helmet","hmac":"fd8e25a0765ba97ea6b34619537934f6109af09edac50642d6ffdf183f7de2ce","rule":"no_helmet_red_emergency","timestamp_ns":1793886410209000000,"track_id":1,"zone_id":3}"#;
        let entry: Value = serde_json::from_str(vieja).expect("JSON valido");

        assert!(verify_entry(&entry, SECRET).is_err());
    }

    #[test]
    fn a_line_that_is_not_an_object_or_has_no_hmac_is_malformed() {
        assert!(verify_entry(&json!([1, 2, 3]), SECRET).is_err());
        assert!(verify_entry(&Value::Object(opened()), SECRET).is_err());
        let mut type_not_text = signed_line(&opened());
        type_not_text["type"] = json!(5);
        assert!(verify_entry(&type_not_text, SECRET).is_err());
    }

    #[test]
    fn constant_time_eq_matches_normal_equality_semantics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    /// Falla si `text` contiene `secret`, cualquier pedazo suyo de 4 bytes o
    /// su largo.
    fn assert_does_not_leak(text: &str, secret: &str) {
        for piece in secret.as_bytes().windows(4) {
            let piece = std::str::from_utf8(piece).expect("secreto ASCII");
            assert!(!text.contains(piece), "'{piece}' aparece en: {text}");
        }
        let len = secret.trim_end().len().to_string();
        assert!(
            !text.split(|c: char| !c.is_ascii_digit()).any(|n| n == len),
            "el largo {len} aparece en: {text}"
        );
    }

    /// Archivo de secreto propio de cada test, con `contents` y `mode`.
    fn secret_file(name: &str, contents: &[u8], mode: u32) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blackbox_secret_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("crear directorio");
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("escribir secreto");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .expect("fijar permisos");
        path
    }

    const HEX_64: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    #[test]
    fn an_empty_secret_is_an_error() {
        assert!(secret_from(b"").is_err());
    }

    #[test]
    fn a_secret_that_is_only_a_newline_is_an_error() {
        assert!(secret_from(b"\n").is_err());
    }

    #[test]
    fn a_secret_of_31_bytes_is_an_error() {
        let value = "Qz9#Wv2!Kp4$Mx7&Rb3*Tn8@Hj5%Lc6";
        assert_eq!(value.len(), 31);
        assert!(secret_from(value.as_bytes()).is_err());
    }

    #[test]
    fn a_secret_of_32_bytes_is_the_key_with_those_same_bytes() {
        let value = "Qz9#Wv2!Kp4$Mx7&Rb3*Tn8@Hj5%Lc6^";
        assert_eq!(value.len(), 32);
        assert_eq!(
            secret_from(value.as_bytes()).expect("32 bytes alcanzan"),
            value.as_bytes()
        );
    }

    #[test]
    fn the_newline_that_openssl_leaves_is_not_part_of_the_key() {
        let contents = format!("{HEX_64}\n");
        assert_eq!(
            secret_from(contents.as_bytes()).expect("clave valida"),
            HEX_64.as_bytes()
        );
    }

    #[test]
    fn a_secret_file_that_others_can_read_is_an_error_and_with_0600_it_is_accepted() {
        let contents = format!("{HEX_64}\n");
        for mode in [0o644, 0o640, 0o604, 0o620, 0o601, 0o660] {
            let path = secret_file(&format!("abierto_{mode:o}"), contents.as_bytes(), mode);
            let err = read_secret_file(&path).expect_err("permisos abiertos");
            let text = format!("{err:#}");
            assert!(text.contains("chmod 600"), "{text}");
            assert_does_not_leak(&text, HEX_64);
        }
        let path = secret_file("cerrado", contents.as_bytes(), 0o600);
        assert_eq!(
            read_secret_file(&path).expect("0600 es valido"),
            HEX_64.as_bytes()
        );
    }

    #[test]
    fn a_missing_secret_file_is_an_error_that_says_how_to_generate_it() {
        let path = std::env::temp_dir().join("blackbox_secret_que_no_existe/blackbox.secret");
        let text = format!("{:#}", read_secret_file(&path).expect_err("no existe"));
        assert!(text.contains("openssl rand -hex 32"), "{text}");
        assert!(text.contains("chmod 600"), "{text}");
    }

    #[test]
    fn no_error_shows_the_secret_nor_its_length() {
        // Valores sin palabras ni numeros que puedan aparecer en el mensaje o en
        // la ruta del archivo.
        let short = "Qz9#Wv2!Xq\n";
        let thirty_one = "Qz9#Wv2!Kp4$Mx7&Rb3*Tn8@Hj5%Lc6";
        for (name, value) in [("a", "\n"), ("b", short), ("c", thirty_one)] {
            let path = secret_file(name, value.as_bytes(), 0o600);
            let err = read_secret_file(&path).expect_err("no es una clave valida");
            for text in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
                assert!(text.contains("openssl rand -hex 32"), "{text}");
                assert_does_not_leak(&text, value);
            }
        }
    }

    #[test]
    fn verify_entry_rejects_wrong_secret() {
        let line = signed_line(&opened());
        assert!(!verify_entry(&line, b"clave-incorrecta").expect("linea bien formada"));
    }
}
