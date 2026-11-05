//! Lee `config/cameras.toml`: la homografia de una camara para la API de
//! zonas, y el listado completo para que el dashboard sepa que camaras hay.
//!
//! El listado existe para que el front NO tenga la lista escrita en el
//! codigo: agregar una camara es agregar una entrada en el TOML.

use std::fs;
use std::path::Path;
use std::str::FromStr;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use common::homography::Matrix3;

use crate::state::AppState;

/// Una camara tal como la ve el dashboard. Todo lo descriptivo es opcional:
/// una camara recien agregada puede tener solo `camera_id` y homografia, y
/// el front la muestra igual en vez de romperse.
pub struct CameraInfo {
    pub camera_id: String,
    pub name: Option<String>,
    pub site: Option<String>,
    pub site_name: Option<String>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    /// MJPEG que publica el pipeline de vision de esta camara. Sin esto el
    /// dashboard no intenta pedir video.
    pub stream_url: Option<String>,
}

fn read_cameras_array(path: &Path) -> Result<Vec<toml::Value>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let value = toml::Value::from_str(&contents).map_err(|e| format!("TOML invalido: {e}"))?;
    value
        .get("cameras")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| "config de camaras invalida: falta la clave [[cameras]]".to_string())
}

pub fn load_cameras(path: &Path) -> Result<Vec<CameraInfo>, String> {
    let texto =
        |c: &toml::Value, clave: &str| c.get(clave).and_then(|v| v.as_str()).map(str::to_string);

    read_cameras_array(path)?
        .iter()
        .map(|c| {
            let camera_id = texto(c, "camera_id")
                .ok_or_else(|| "camara sin 'camera_id' en el archivo de camaras".to_string())?;
            Ok(CameraInfo {
                camera_id,
                name: texto(c, "name"),
                site: texto(c, "site"),
                site_name: texto(c, "site_name"),
                width: c
                    .get("width")
                    .and_then(|v| v.as_integer())
                    .map(|n| n as u64),
                height: c
                    .get("height")
                    .and_then(|v| v.as_integer())
                    .map(|n| n as u64),
                stream_url: texto(c, "stream_url"),
            })
        })
        .collect()
}

fn camera_to_json(c: &CameraInfo) -> Value {
    json!({
        "camera_id": c.camera_id,
        "name": c.name,
        "site": c.site,
        "site_name": c.site_name,
        "width": c.width,
        "height": c.height,
        "stream_url": c.stream_url,
    })
}

pub async fn get_cameras(State(state): State<AppState>) -> Response {
    match load_cameras(&state.cameras_path) {
        Ok(camaras) => {
            let items: Vec<Value> = camaras.iter().map(camera_to_json).collect();
            Json(json!(items)).into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err })),
        )
            .into_response(),
    }
}

pub fn load_homography(path: &Path, camera_id: &str) -> Result<Matrix3, String> {
    let cameras = read_cameras_array(path)?;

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

        let matriz =
            load_homography(&path, "cam_industrial_01").expect("config/cameras.toml valido");

        assert_eq!(matriz, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
    }

    #[test]
    fn lists_every_camera_declared_in_the_real_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");

        let camaras = load_cameras(&path).expect("config/cameras.toml valido");

        assert!(
            camaras.iter().any(|c| c.camera_id == "cam_industrial_01"),
            "la camara de la configuracion real debe aparecer en el listado"
        );
        // Lo que el dashboard necesita para mostrar video sin tenerlo escrito
        // en el codigo.
        let primera = &camaras[0];
        assert!(primera.stream_url.is_some(), "deberia traer su MJPEG");
        assert!(
            primera.name.is_some(),
            "deberia traer un nombre para mostrar"
        );
    }

    #[test]
    fn a_camera_with_only_an_id_is_listed_instead_of_failing() {
        let dir = std::env::temp_dir().join(format!("pulse_cameras_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("cameras.toml");
        fs::write(
            &path,
            "[[cameras]]\ncamera_id = \"cam_sin_metadatos\"\nhomography = [[1.0,0.0,0.0],[0.0,1.0,0.0],[0.0,0.0,1.0]]\n",
        )
        .expect("escribir config de test");

        let camaras = load_cameras(&path).expect("una camara sin metadatos sigue siendo valida");

        assert_eq!(camaras.len(), 1);
        assert_eq!(camaras[0].camera_id, "cam_sin_metadatos");
        assert!(camaras[0].stream_url.is_none());
    }

    #[test]
    fn unknown_camera_id_returns_err() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");

        let result = load_homography(&path, "camara_que_no_existe");

        assert!(result.is_err());
    }
}
