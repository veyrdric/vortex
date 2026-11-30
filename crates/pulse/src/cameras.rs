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

/// La homografia de cada camara de `cameras.toml`, en el orden del archivo.
///
/// Es todo o nada: una camara sin homografia, con una mal formada o con un
/// `camera_id` repetido es un error que la nombra, porque PULSE no arranca
/// con una calibracion que no puede usar. Sin ninguna camara tambien falla:
/// no habria donde dibujar una zona.
pub fn load_homographies(path: &Path) -> Result<Vec<(String, Matrix3)>, String> {
    let cameras = read_cameras_array(path)?;
    if cameras.is_empty() {
        return Err(format!(
            "{} no declara ninguna camara ([[cameras]] con camera_id)",
            path.display()
        ));
    }

    let mut result: Vec<(String, Matrix3)> = Vec::with_capacity(cameras.len());
    for camara in &cameras {
        let camera_id = camara
            .get("camera_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "camara sin 'camera_id' en el archivo de camaras".to_string())?;
        if result.iter().any(|(id, _)| id == camera_id) {
            return Err(format!(
                "camara '{camera_id}' repetida en el archivo de camaras"
            ));
        }
        result.push((camera_id.to_string(), parse_homography(camara, camera_id)?));
    }
    Ok(result)
}

fn parse_homography(camara: &toml::Value, camera_id: &str) -> Result<Matrix3, String> {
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
            .ok_or_else(|| format!("fila {i} de la homografia de '{camera_id}' invalida"))?;
        if columnas.len() != 3 {
            return Err(format!(
                "fila {i} de la homografia de '{camera_id}' debe tener 3 columnas"
            ));
        }
        for (j, valor) in columnas.iter().enumerate() {
            matriz[i][j] = valor
                .as_float()
                .or_else(|| valor.as_integer().map(|n| n as f64))
                .filter(|n| n.is_finite())
                .ok_or_else(|| {
                    format!("valor invalido en homografia[{i}][{j}] de '{camera_id}'")
                })?;
        }
    }

    Ok(matriz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_the_homography_of_every_camera_of_the_real_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/cameras.toml");

        let homografias = load_homographies(&path).expect("config/cameras.toml valido");

        assert_eq!(
            homografias.len(),
            load_cameras(&path).expect("listado").len()
        );
        assert_eq!(homografias[0].0, "cam_industrial_01");
        assert_eq!(
            homografias[0].1,
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        );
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

    fn cameras_file(name: &str, contents: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pulse_cameras_{name}_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("cameras.toml");
        fs::write(&path, contents).expect("escribir config de test");
        path
    }

    #[test]
    fn every_camera_keeps_its_own_homography_in_file_order() {
        let path = cameras_file(
            "dos",
            "[[cameras]]\ncamera_id = \"cam_a\"\nhomography = [[1.0,0.0,0.0],[0.0,1.0,0.0],[0.0,0.0,1.0]]\n\
             [[cameras]]\ncamera_id = \"cam_b\"\nhomography = [[2.0,0.0,0.0],[0.0,2.0,0.0],[0.0,0.0,1.0]]\n",
        );

        let homografias = load_homographies(&path).expect("dos camaras validas");

        assert_eq!(homografias.len(), 2);
        assert_eq!(homografias[0].0, "cam_a");
        assert_eq!(homografias[1].0, "cam_b");
        assert_eq!(homografias[1].1[0][0], 2.0);
    }

    #[test]
    fn a_camera_without_homography_is_an_error_that_names_it() {
        let path = cameras_file("sin_h", "[[cameras]]\ncamera_id = \"cam_sin_h\"\n");

        let err = load_homographies(&path).expect_err("sin homografia");

        assert!(err.contains("cam_sin_h"), "{err}");
    }

    #[test]
    fn a_duplicated_camera_and_an_empty_file_are_errors() {
        let h = "homography = [[1.0,0.0,0.0],[0.0,1.0,0.0],[0.0,0.0,1.0]]\n";
        let repetida = cameras_file(
            "repetida",
            &format!(
                "[[cameras]]\ncamera_id = \"cam_a\"\n{h}[[cameras]]\ncamera_id = \"cam_a\"\n{h}"
            ),
        );
        let err = load_homographies(&repetida).expect_err("repetida");
        assert!(err.contains("cam_a"), "{err}");

        let vacia = cameras_file("vacia", "cameras = []\n");
        assert!(load_homographies(&vacia).is_err());
    }
}
