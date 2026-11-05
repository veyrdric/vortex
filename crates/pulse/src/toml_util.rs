//! Escapado de basic strings de TOML, compartido por `zones.rs` y `rules.rs`
//! (antes duplicado en ambos, con el mismo bug: no escapaba caracteres de
//! control fuera de `\n`/`\r`).

/// Escapa un string para insertarlo entre comillas dobles en TOML (basic
/// string, spec TOML 1.0 seccion 2.1). Ademas de backslash y comillas,
/// TODO caracter de control (U+0000-U+001F, U+007F) debe escaparse: un tab
/// literal (`\t`, U+0009) dentro de una basic string es TOML invalido y el
/// crate `toml` lo rechaza al releer. `\n`/`\r`/`\t` usan su forma corta;
/// el resto de los caracteres de control usan `\uXXXX`.
pub fn escape_toml_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_backslash_and_double_quote() {
        assert_eq!(escape_toml_string(r#"a\b"c"#), r#"a\\b\"c"#);
    }

    #[test]
    fn escapes_tab_and_other_control_characters() {
        // Antes del fix, un tab literal quedaba sin escapar y producia un
        // TOML invalido segun la spec (basic strings no admiten caracteres
        // de control sin escapar).
        assert_eq!(escape_toml_string("a\tb"), "a\\tb");
        assert_eq!(escape_toml_string("a\u{0007}b"), "a\\u0007b"); // BEL
    }

    #[test]
    fn round_trips_through_a_real_toml_parse() {
        let name_with_control = "Zona\tCon\u{0001}Control\"Y\\Comillas";
        let escaped = escape_toml_string(name_with_control);
        let toml_text = format!("name = \"{escaped}\"\n");

        let valor: toml::Value = toml_text.parse().expect("debe ser TOML valido");
        assert_eq!(
            valor.get("name").and_then(|v| v.as_str()),
            Some(name_with_control)
        );
    }
}
