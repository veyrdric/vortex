use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::config::{NivelDeRiesgo, ZonaDeRiesgo};

/// Carga las zonas de riesgo desde un archivo TOML (ver `config/zones.toml`).
pub fn load_zones_from_file(path: &Path) -> Result<Vec<ZonaDeRiesgo>, String> {
    let contents = fs::read_to_string(path)
        .map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    load_zones_from_toml_str(&contents)
}

/// Carga las zonas de riesgo desde un string TOML ya leido (util para tests).
pub fn load_zones_from_toml_str(toml_str: &str) -> Result<Vec<ZonaDeRiesgo>, String> {
    let value = toml::Value::from_str(toml_str).map_err(|e| format!("TOML invalido: {e}"))?;

    let raw_zonas = value
        .get("zonas")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "config de zonas invalida: falta la clave [[zonas]]".to_string())?;

    raw_zonas.iter().map(parse_zone).collect()
}

fn parse_zone(value: &toml::Value) -> Result<ZonaDeRiesgo, String> {
    let id = value
        .get("id")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'id'".to_string())? as u32;

    let nombre = value
        .get("nombre")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "zona invalida: falta 'nombre'".to_string())?
        .to_string();

    let riesgo_str = value
        .get("riesgo")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "zona invalida: falta 'riesgo'".to_string())?;
    let riesgo = parse_nivel_de_riesgo(riesgo_str)?;

    let tiempo_limite_ms = value
        .get("tiempo_limite_ms")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'tiempo_limite_ms'".to_string())? as u64;

    let poligono_raw = value
        .get("poligono")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "zona invalida: falta 'poligono'".to_string())?;

    let poligono = poligono_raw
        .iter()
        .map(parse_point)
        .collect::<Result<Vec<_>, String>>()?;

    Ok(ZonaDeRiesgo {
        id,
        nombre,
        poligono,
        riesgo,
        tiempo_limite_ms,
    })
}

fn parse_point(value: &toml::Value) -> Result<(f64, f64), String> {
    let coords = value
        .as_array()
        .ok_or_else(|| "punto de poligono invalido: se esperaba [x, y]".to_string())?;

    let x = coords
        .first()
        .and_then(|v| v.as_float())
        .ok_or_else(|| "punto de poligono invalido: falta x".to_string())?;
    let y = coords
        .get(1)
        .and_then(|v| v.as_float())
        .ok_or_else(|| "punto de poligono invalido: falta y".to_string())?;

    Ok((x, y))
}

fn parse_nivel_de_riesgo(raw: &str) -> Result<NivelDeRiesgo, String> {
    match raw {
        "verde" => Ok(NivelDeRiesgo::Verde),
        "amarillo" => Ok(NivelDeRiesgo::Amarillo),
        "rojo" => Ok(NivelDeRiesgo::Rojo),
        other => Err(format!("nivel de riesgo desconocido: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_ZONES_TOML: &str = r#"
        [[zonas]]
        id = 1
        nombre = "zona_test"
        riesgo = "rojo"
        tiempo_limite_ms = 500
        poligono = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
    "#;

    #[test]
    fn parses_valid_zones_toml() {
        let zonas = load_zones_from_toml_str(VALID_ZONES_TOML).expect("TOML valido");

        assert_eq!(zonas.len(), 1);
        assert_eq!(zonas[0].id, 1);
        assert_eq!(zonas[0].riesgo, NivelDeRiesgo::Rojo);
        assert_eq!(zonas[0].poligono, vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]);
    }

    #[test]
    fn rejects_malformed_toml() {
        let result = load_zones_from_toml_str("esto no es TOML valido [[[");

        assert!(result.is_err());
    }

    #[test]
    fn loads_the_real_config_zones_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/zones.toml");

        let zonas = load_zones_from_file(&path).expect("config/zones.toml debe ser valido");

        assert!(!zonas.is_empty());
    }
}
