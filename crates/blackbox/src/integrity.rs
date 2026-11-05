//! HMAC-SHA256 por entrada del log forense: prueba que una linea no fue
//! alterada despues de escrita.

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Clave de desarrollo. NUNCA usar en produccion — ver `hmac_secret()`.
const DEFAULT_SECRET: &str = "vortex-blackbox-dev-secret-DO-NOT-USE-IN-PRODUCTION";

/// Clave HMAC: `BLACKBOX_SECRET` si esta seteada, o el default de
/// desarrollo. Un operador que arranca blackbox en produccion sin setear
/// esta variable tiene un log firmado con una clave publica en este mismo
/// archivo fuente — no aporta integridad real contra alguien que lee el
/// codigo. Es responsabilidad del despliegue configurar `BLACKBOX_SECRET`.
pub fn hmac_secret() -> Vec<u8> {
    std::env::var("BLACKBOX_SECRET").unwrap_or_else(|_| DEFAULT_SECRET.to_string()).into_bytes()
}

/// Los siete campos de negocio que cubre la firma (ADR-12, Decision 3).
///
/// Se agrupan en un struct con campos nombrados porque cuatro de ellos son
/// `&str` consecutivos: como argumentos posicionales, dos intercambiados
/// compilarian igual y producirian una firma distinta.
#[derive(Debug, Clone, Copy)]
pub struct SignedFields<'a> {
    pub timestamp_ns: u64,
    pub track_id: u64,
    pub zone_id: u64,
    pub camera_id: &'a str,
    pub class: &'a str,
    pub rule: &'a str,
    pub action: &'a str,
}

/// Mensaje canonico sobre el que se firma: un arreglo JSON con los siete
/// campos en este orden fijo, que es parte del contrato (ADR-12, Decision 4):
/// `[timestamp_ns, track_id, zone_id, camera_id, class, rule, action]`.
///
/// Se usa un arreglo JSON y no una concatenacion con separador porque `rule`
/// es texto libre que escribe el operador y `camera_id` llega del pipeline de
/// vision. Con un separador como `|`, las entradas `camera_id="a|b",
/// class="c"` y `camera_id="a", class="b|c"` producirian el mismo mensaje y
/// la misma firma. En el arreglo cada string va entre comillas y escapado, asi
/// que el limite entre dos campos no se puede mover.
///
/// No incluye el `hmac`, que seria circular. Cambiar el formato o el orden
/// invalida todos los logs firmados antes del cambio.
fn canonical_message(fields: &SignedFields<'_>) -> String {
    json!([
        fields.timestamp_ns,
        fields.track_id,
        fields.zone_id,
        fields.camera_id,
        fields.class,
        fields.rule,
        fields.action,
    ])
    .to_string()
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

/// Calcula el HMAC-SHA256 (hex) de una entrada, dado el orden canonico de
/// campos. `Hmac::new_from_slice` solo falla con una clave de longitud
/// invalida para el tipo subyacente, lo cual HMAC no impone (acepta
/// cualquier longitud de clave por RFC 2104) — el `Result` se propaga
/// igual en vez de `expect`earlo, para no asumir eso silenciosamente.
pub fn compute_hmac(fields: &SignedFields<'_>, secret: &[u8]) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(secret).context("clave HMAC invalida")?;
    mac.update(canonical_message(fields).as_bytes());
    Ok(hex_encode(&mac.finalize().into_bytes()))
}

/// Verifica el HMAC de una entrada ya parseada (un objeto JSON con los 7
/// campos de negocio + `hmac`). Devuelve `Ok(false)` si el HMAC no coincide
/// (entrada alterada), y `Err` solo si la entrada esta mal formada (no es
/// un log valido en absoluto, mas alla de si fue alterado o no).
///
/// Una linea del formato anterior a ADR-12 (sin `camera_id` ni `rule`)
/// devuelve `Err`, no `Ok(false)`: no esta alterada sino en otro formato, y
/// quien verifica necesita distinguir los dos casos. El verificador solo lee
/// el formato actual; los logs anteriores se archivan a mano antes de
/// desplegar (ADR-12, Decision 5).
pub fn verify_entry(entry: &Value, secret: &[u8]) -> Result<bool> {
    let fields = SignedFields {
        timestamp_ns: entry.get("timestamp_ns").and_then(Value::as_u64).context("falta 'timestamp_ns'")?,
        track_id: entry.get("track_id").and_then(Value::as_u64).context("falta 'track_id'")?,
        zone_id: entry.get("zone_id").and_then(Value::as_u64).context("falta 'zone_id'")?,
        camera_id: entry.get("camera_id").and_then(Value::as_str).context("falta 'camera_id'")?,
        class: entry.get("class").and_then(Value::as_str).context("falta 'class'")?,
        rule: entry.get("rule").and_then(Value::as_str).context("falta 'rule'")?,
        action: entry.get("action").and_then(Value::as_str).context("falta 'action'")?,
    };
    let stored_hmac = entry.get("hmac").and_then(Value::as_str).context("falta 'hmac'")?;

    let expected_hmac = compute_hmac(&fields, secret)?;
    Ok(constant_time_eq(expected_hmac.as_bytes(), stored_hmac.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGINAL: SignedFields<'static> = SignedFields {
        timestamp_ns: 1,
        track_id: 7,
        zone_id: 1,
        camera_id: "cam_industrial_01",
        class: "no_helmet",
        rule: "no_helmet_red_emergency",
        action: "emergency_stop",
    };

    /// Entrada del log tal como la escribe `logger::append_entry`.
    fn signed_entry(fields: &SignedFields<'_>, hmac: &str) -> Value {
        json!({
            "timestamp_ns": fields.timestamp_ns,
            "track_id": fields.track_id,
            "zone_id": fields.zone_id,
            "camera_id": fields.camera_id,
            "class": fields.class,
            "rule": fields.rule,
            "action": fields.action,
            "hmac": hmac,
        })
    }

    #[test]
    fn compute_hmac_is_deterministic_for_the_same_fields() {
        let secret = b"clave-de-test";
        let a = compute_hmac(&ORIGINAL, secret).expect("hmac valido");
        let b = compute_hmac(&ORIGINAL, secret).expect("hmac valido");
        assert_eq!(a, b);
    }

    #[test]
    fn canonical_message_is_the_adr12_json_array_in_fixed_order() {
        assert_eq!(
            canonical_message(&ORIGINAL),
            r#"[1,7,1,"cam_industrial_01","no_helmet","no_helmet_red_emergency","emergency_stop"]"#
        );
    }

    #[test]
    fn compute_hmac_changes_if_any_field_changes() {
        let secret = b"clave-de-test";
        let original = compute_hmac(&ORIGINAL, secret).expect("hmac valido");

        let variantes = [
            ("timestamp_ns", SignedFields { timestamp_ns: 2, ..ORIGINAL }),
            ("track_id", SignedFields { track_id: 8, ..ORIGINAL }),
            ("zone_id", SignedFields { zone_id: 2, ..ORIGINAL }),
            ("camera_id", SignedFields { camera_id: "cam_industrial_02", ..ORIGINAL }),
            ("class", SignedFields { class: "no_vest", ..ORIGINAL }),
            ("rule", SignedFields { rule: "otra_regla", ..ORIGINAL }),
            ("action", SignedFields { action: "warning", ..ORIGINAL }),
        ];

        for (campo, variante) in variantes {
            let firma = compute_hmac(&variante, secret).expect("hmac valido");
            assert_ne!(original, firma, "cambiar '{campo}' debe cambiar la firma");
        }
    }

    /// Con un separador `|`, estas dos entradas darian el mismo mensaje
    /// canonico y la misma firma. El arreglo JSON las distingue.
    #[test]
    fn moving_a_pipe_between_neighbouring_fields_changes_the_signature() {
        let secret = b"clave-de-test";
        let a = SignedFields { camera_id: "a|b", class: "c", ..ORIGINAL };
        let b = SignedFields { camera_id: "a", class: "b|c", ..ORIGINAL };

        assert_ne!(
            compute_hmac(&a, secret).expect("hmac valido"),
            compute_hmac(&b, secret).expect("hmac valido")
        );
    }

    #[test]
    fn verify_entry_accepts_a_correctly_signed_entry() {
        let secret = b"clave-de-test";
        let hmac = compute_hmac(&ORIGINAL, secret).expect("hmac valido");
        let entry = signed_entry(&ORIGINAL, &hmac);

        assert!(verify_entry(&entry, secret).expect("entrada bien formada"));
    }

    #[test]
    fn verify_entry_rejects_a_tampered_field() {
        let secret = b"clave-de-test";
        let hmac = compute_hmac(&ORIGINAL, secret).expect("hmac valido");
        // El HMAC quedo calculado sobre track_id=7, pero la entrada dice 999:
        // exactamente lo que pasaria si alguien edita el .jsonl a mano.
        let entry = signed_entry(&SignedFields { track_id: 999, ..ORIGINAL }, &hmac);

        assert!(!verify_entry(&entry, secret).expect("entrada bien formada"));
    }

    #[test]
    fn verify_entry_rejects_a_tampered_rule_or_camera() {
        let secret = b"clave-de-test";
        let hmac = compute_hmac(&ORIGINAL, secret).expect("hmac valido");

        let otra_regla = signed_entry(&SignedFields { rule: "regla_inventada", ..ORIGINAL }, &hmac);
        let otra_camara = signed_entry(&SignedFields { camera_id: "cam_industrial_02", ..ORIGINAL }, &hmac);

        assert!(!verify_entry(&otra_regla, secret).expect("entrada bien formada"));
        assert!(!verify_entry(&otra_camara, secret).expect("entrada bien formada"));
    }

    /// Una linea del formato anterior a ADR-12 esta mal formada, no alterada:
    /// son dos diagnosticos distintos.
    #[test]
    fn an_old_format_line_is_malformed_not_tampered() {
        let linea_vieja = json!({
            "timestamp_ns": 1, "track_id": 7, "zone_id": 1,
            "class": "desconocido", "action": "emergency_stop", "hmac": "a3f9",
        });

        assert!(verify_entry(&linea_vieja, b"clave-de-test").is_err());
    }

    #[test]
    fn constant_time_eq_matches_normal_equality_semantics() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn verify_entry_rejects_wrong_secret() {
        let hmac = compute_hmac(&ORIGINAL, b"clave-correcta").expect("hmac valido");
        let entry = signed_entry(&ORIGINAL, &hmac);

        assert!(!verify_entry(&entry, b"clave-incorrecta").expect("entrada bien formada"));
    }
}
