//! HMAC-SHA256 por entrada del log forense: prueba que una linea no fue
//! alterada despues de escrita.

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use serde_json::Value;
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

/// Mensaje canonico sobre el que se firma: los 5 campos de negocio, en un
/// orden fijo, separados por `|`. Deliberadamente NO incluye el campo
/// `hmac` (seria circular). Cambiar este formato invalida todos los logs
/// firmados con la version anterior.
fn canonical_message(timestamp_ns: u64, track_id: u64, zone_id: u64, class: &str, action: &str) -> String {
    format!("{timestamp_ns}|{track_id}|{zone_id}|{class}|{action}")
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
pub fn compute_hmac(timestamp_ns: u64, track_id: u64, zone_id: u64, class: &str, action: &str, secret: &[u8]) -> Result<String> {
    let mut mac = HmacSha256::new_from_slice(secret).context("clave HMAC invalida")?;
    mac.update(canonical_message(timestamp_ns, track_id, zone_id, class, action).as_bytes());
    Ok(hex_encode(&mac.finalize().into_bytes()))
}

/// Verifica el HMAC de una entrada ya parseada (un objeto JSON con los 5
/// campos de negocio + `hmac`). Devuelve `Ok(false)` si el HMAC no coincide
/// (entrada alterada), y `Err` solo si la entrada esta mal formada (no es
/// un log valido en absoluto, mas alla de si fue alterado o no).
pub fn verify_entry(entry: &Value, secret: &[u8]) -> Result<bool> {
    let timestamp_ns = entry.get("timestamp_ns").and_then(Value::as_u64).context("falta 'timestamp_ns'")?;
    let track_id = entry.get("track_id").and_then(Value::as_u64).context("falta 'track_id'")?;
    let zone_id = entry.get("zone_id").and_then(Value::as_u64).context("falta 'zone_id'")?;
    let class = entry.get("class").and_then(Value::as_str).context("falta 'class'")?;
    let action = entry.get("action").and_then(Value::as_str).context("falta 'action'")?;
    let hmac_guardado = entry.get("hmac").and_then(Value::as_str).context("falta 'hmac'")?;

    let hmac_esperado = compute_hmac(timestamp_ns, track_id, zone_id, class, action, secret)?;
    Ok(constant_time_eq(hmac_esperado.as_bytes(), hmac_guardado.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compute_hmac_is_deterministic_for_the_same_fields() {
        let secret = b"clave-de-test";
        let a = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        let b = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        assert_eq!(a, b);
    }

    #[test]
    fn compute_hmac_changes_if_any_field_changes() {
        let secret = b"clave-de-test";
        let original = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        let track_id_distinto = compute_hmac(1, 8, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        let action_distinta = compute_hmac(1, 7, 1, "no_helmet", "warning", secret).expect("hmac valido");

        assert_ne!(original, track_id_distinto);
        assert_ne!(original, action_distinta);
    }

    #[test]
    fn verify_entry_accepts_a_correctly_signed_entry() {
        let secret = b"clave-de-test";
        let hmac = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        let entry = json!({
            "timestamp_ns": 1, "track_id": 7, "zone_id": 1,
            "class": "no_helmet", "action": "emergency_stop", "hmac": hmac,
        });

        assert!(verify_entry(&entry, secret).expect("entrada bien formada"));
    }

    #[test]
    fn verify_entry_rejects_a_tampered_field() {
        let secret = b"clave-de-test";
        let hmac = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", secret).expect("hmac valido");
        // El HMAC quedo calculado sobre track_id=7, pero la entrada dice 999:
        // exactamente lo que pasaria si alguien edita el .jsonl a mano.
        let entry = json!({
            "timestamp_ns": 1, "track_id": 999, "zone_id": 1,
            "class": "no_helmet", "action": "emergency_stop", "hmac": hmac,
        });

        assert!(!verify_entry(&entry, secret).expect("entrada bien formada"));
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
        let hmac = compute_hmac(1, 7, 1, "no_helmet", "emergency_stop", b"clave-correcta").expect("hmac valido");
        let entry = json!({
            "timestamp_ns": 1, "track_id": 7, "zone_id": 1,
            "class": "no_helmet", "action": "emergency_stop", "hmac": hmac,
        });

        assert!(!verify_entry(&entry, b"clave-incorrecta").expect("entrada bien formada"));
    }
}
