//! Carga la matriz de homografia de una camara desde `config/cameras.toml`.

use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::homography::Matrix3;

pub fn load_homography(path: &Path, camera_id: &str) -> Result<Matrix3, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let value = toml::Value::from_str(&contents).map_err(|e| format!("TOML invalido: {e}"))?;

    let cameras = value
        .get("cameras")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "config de camaras invalida: falta la clave [[cameras]]".to_string())?;

    let camara = cameras
        .iter()
        .find(|c| c.get("camera_id").and_then(|v| v.as_str()) == Some(camera_id))
        .ok_or_else(|| format!("camara '{camera_id}' no encontrada en {}", path.display()))?;

    let filas = camara
        .get("homography")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("camara '{camera_id}' no tiene 'homography'"))?;

    if filas.len() != 3 {
        return Err(format!(
            "homografia de '{camera_id}' debe tener 3 filas, tiene {}",
            filas.len()
        ));
    }

    let mut matriz: Matrix3 = [[0.0; 3]; 3];
    for (i, fila) in filas.iter().enumerate() {
        let columnas = fila
            .as_array()
            .ok_or_else(|| format!("fila {i} de la homografia invalida"))?;
        if columnas.len() != 3 {
            return Err(format!("fila {i} de la homografia debe tener 3 columnas"));
        }
        for (j, valor) in columnas.iter().enumerate() {
            matriz[i][j] = valor
                .as_float()
                .or_else(|| valor.as_integer().map(|n| n as f64))
                .ok_or_else(|| format!("valor invalido en homografia[{i}][{j}]"))?;
        }
    }

    Ok(matriz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_identity_homography_from_real_config_cameras_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");

        let matriz = load_homography(&path, "cam_industrial_01").expect("config/cameras.toml valido");

        assert_eq!(matriz, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    }

    #[test]
    fn unknown_camera_id_returns_err() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");

        let result = load_homography(&path, "camara_que_no_existe");

        assert!(result.is_err());
    }
}
