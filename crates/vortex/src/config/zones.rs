use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::config::{RiskLevel, RiskZone};

/// Carga las zonas de riesgo desde un archivo TOML (ver `config/zones.toml`).
pub fn load_zones_from_file(path: &Path) -> Result<Vec<RiskZone>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    load_zones_from_toml_str(&contents)
}

/// Carga las zonas de riesgo desde un string TOML ya leido (util para tests).
pub fn load_zones_from_toml_str(toml_str: &str) -> Result<Vec<RiskZone>, String> {
    let value = toml::Value::from_str(toml_str).map_err(|e| format!("TOML invalido: {e}"))?;

    // Un archivo SIN la clave [[zonas]] no esta roto: describe una planta sin
    // zonas configuradas (o a la que le borraron la ultima). Tratarlo como
    // error hacia que el hot-reload fallara y `reload_zones` conservara "la
    // configuracion anterior": el motor seguia evaluando para siempre las
    // zonas viejas que ya solo existian en RAM, mientras el dashboard mostraba
    // el archivo real —vacio—. Ausente => lista vacia; presente pero con el
    // tipo equivocado => si es un error de config.
    let Some(raw) = value.get("zones") else {
        return Ok(Vec::new());
    };
    let raw_zones = raw.as_array().ok_or_else(|| {
        "config de zonas invalida: 'zones' debe ser un array de tablas [[zones]]".to_string()
    })?;

    raw_zones.iter().map(parse_zone).collect()
}

fn parse_zone(value: &toml::Value) -> Result<RiskZone, String> {
    let id = value
        .get("id")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'id'".to_string())? as u32;

    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "zona invalida: falta 'name'".to_string())?
        .to_string();

    let risk_str = value
        .get("risk")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "zona invalida: falta 'risk'".to_string())?;
    let risk = parse_risk_level(risk_str)?;

    let dwell_time_ms = value
        .get("dwell_time_ms")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'dwell_time_ms'".to_string())?
        as u64;

    let polygon_raw = value
        .get("polygon")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "zona invalida: falta 'polygon'".to_string())?;

    let polygon = polygon_raw
        .iter()
        .map(parse_point)
        .collect::<Result<Vec<_>, String>>()?;

    Ok(RiskZone {
        id,
        name,
        polygon,
        risk,
        dwell_time_ms,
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

fn parse_risk_level(raw: &str) -> Result<RiskLevel, String> {
    match raw {
        "green" => Ok(RiskLevel::Green),
        "yellow" => Ok(RiskLevel::Yellow),
        "red" => Ok(RiskLevel::Red),
        other => Err(format!("nivel de riesgo desconocido: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_ZONES_TOML: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500
        polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
    "#;

    #[test]
    fn parses_valid_zones_toml() {
        let zones = load_zones_from_toml_str(VALID_ZONES_TOML).expect("TOML valido");

        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].id, 1);
        assert_eq!(zones[0].risk, RiskLevel::Red);
        assert_eq!(
            zones[0].polygon,
            vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
        );
    }

    #[test]
    fn rejects_malformed_toml() {
        let result = load_zones_from_toml_str("esto no es TOML valido [[[");

        assert!(result.is_err());
    }

    #[test]
    fn loads_the_real_config_zones_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/zones.toml");

        // Solo se exige que el archivo real sea PARSEABLE. Que tenga o no
        // zonas depende de lo que el operador haya dibujado en el dashboard:
        // cero zonas es un estado valido, no una config rota.
        load_zones_from_file(&path).expect("config/zones.toml debe ser valido");
    }

    #[test]
    fn a_file_without_the_zones_key_loads_as_an_empty_list() {
        // Es lo que PULSE escribe al borrar la ultima zona: solo el header de
        // comentarios. Si esto fuese un error, el hot-reload lo descartaria y
        // el motor se quedaria con las zonas viejas en memoria para siempre.
        let zones = load_zones_from_toml_str("# sin zonas todavia\n").expect("archivo valido");

        assert!(zones.is_empty());
    }

    #[test]
    fn rejects_a_zones_key_that_is_not_an_array() {
        assert!(load_zones_from_toml_str("zones = 42").is_err());
    }
}
