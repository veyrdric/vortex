//! REST de zonas: `common::config::RiskZone` vive en METROS en disco
//! (`config/zones.toml`); esta API habla en PIXELES con el frontend,
//! convirtiendo con la homografia de cada camara (`config/cameras.toml`).
//!
//! Una zona tiene una vista por camara (ADR-15): el mismo lugar fisico dibujado
//! en cada camara que lo ve. Compartir una zona es agregarle la vista de otra
//! camara; dejar de compartirla, quitarla. Cada vista se convierte con la
//! calibracion de SU camara.
//!
//! Ninguna respuesta de error repite un valor que vino en el pedido o en el
//! archivo (ADR-13): nombran el id de la zona o la camara de `cameras.toml`.
//!
//! El parser/serializador de TOML es propio de PULSE (no reutiliza
//! `vortex::config::zones`): son dos servicios independientes que comparten
//! solo el contrato de datos (`common`), no implementacion — evita que
//! PULSE dependa del crate entero de VORTEX (nalgebra, rstar, notify...)
//! solo para leer un archivo.

use std::fs;
use std::path::Path;
use std::str::FromStr;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::config::{RiskLevel, RiskZone, ZoneView};
use common::messages::ZoneSnapshot;
use serde_json::{Value, json};

use crate::atomic_fs::atomic_write;
use crate::state::{AppState, Calibration, calibration_for};
use crate::toml_util::escape_toml_string;
use common::homography;
use std::collections::HashMap;

/// Un poligono con mas vertices que esto se persiste igual en TOML, pero
/// VORTEX lo evalua con SAT (O(n*m) contra cada zona candidata del R-Tree)
/// en su hot path de decision: sin este limite, un poligono absurdamente
/// grande (ingresado por error o con mala intencion) degrada la latencia
/// del motor completo.
const MAX_POLYGON_VERTICES: usize = 20;

/// Rango valido de `dwell_time_ms`. Por debajo del minimo, una sola
/// deteccion de un frame (ruido del modelo) dispararia la transicion de la
/// FSM de forma instantanea. Por encima del maximo, una zona quedaria con
/// histeresis "congelada" por mas de un minuto, indistinguible en la
/// practica de que la alarma esta rota.
const MIN_DWELL_TIME_MS: u64 = 100;
const MAX_DWELL_TIME_MS: u64 = 60_000;

fn validate_dwell_time_ms(ms: u64) -> Result<(), String> {
    if !(MIN_DWELL_TIME_MS..=MAX_DWELL_TIME_MS).contains(&ms) {
        Err(format!(
            "dwell_time_ms debe estar entre {MIN_DWELL_TIME_MS} y {MAX_DWELL_TIME_MS}"
        ))
    } else {
        Ok(())
    }
}

fn validate_vertex_count(count: usize) -> Result<(), String> {
    if count > MAX_POLYGON_VERTICES {
        Err(format!(
            "un poligono admite como maximo {MAX_POLYGON_VERTICES} vertices"
        ))
    } else {
        Ok(())
    }
}

fn risk_level_str(risk: RiskLevel) -> &'static str {
    match risk {
        RiskLevel::Green => "green",
        RiskLevel::Yellow => "yellow",
        RiskLevel::Red => "red",
    }
}

fn parse_risk_level(raw: &str) -> Option<RiskLevel> {
    match raw {
        "green" => Some(RiskLevel::Green),
        "yellow" => Some(RiskLevel::Yellow),
        "red" => Some(RiskLevel::Red),
        _ => None,
    }
}

fn parse_point(value: &toml::Value) -> Result<(f64, f64), String> {
    let coords = value
        .as_array()
        .ok_or_else(|| "punto de poligono invalido: se esperaba [x, y]".to_string())?;
    let x = coords
        .first()
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|n| n as f64)))
        .ok_or_else(|| "punto de poligono invalido: falta x".to_string())?;
    let y = coords
        .get(1)
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|n| n as f64)))
        .ok_or_else(|| "punto de poligono invalido: falta y".to_string())?;
    Ok((x, y))
}

/// Una zona de `zones.toml`. Los errores nombran el id de la zona y que esta
/// mal, nunca el valor que hay en el archivo.
///
/// `first_camera` es la camara de una zona escrita con `polygon` y sin
/// `views` (la forma de antes de ADR-15): la primera de `cameras.toml`, el
/// mismo criterio que VORTEX.
fn parse_zone(value: &toml::Value, first_camera: Option<&str>) -> Result<RiskZone, String> {
    let id_raw = value
        .get("id")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'id'".to_string())?;
    // u32::try_from en vez de `as u32`: un id negativo (ej. -1 en un TOML
    // editado a mano o corrompido) NO debe wrappear silenciosamente a
    // u32::MAX. Ese id nunca coincidiria con nada real (ni con el R-Tree de
    // VORTEX ni con /zones/:id en la API), y se persistiria tal cual si
    // alguien hace un PUT sobre la zona.
    let id = u32::try_from(id_raw).map_err(|_| {
        "zona invalida: 'id' debe ser un entero no negativo que entre en u32".to_string()
    })?;
    let invalida = |detalle: &str| format!("zona {id} invalida: {detalle}");

    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalida("falta 'name'"))?
        .to_string();
    let risk = value
        .get("risk")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalida("falta 'risk'"))
        .and_then(|raw| parse_risk_level(raw).ok_or_else(|| invalida("'risk' desconocido")))?;
    let dwell_time_ms = value
        .get("dwell_time_ms")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| invalida("falta 'dwell_time_ms'"))
        .and_then(|raw| {
            u64::try_from(raw).map_err(|_| invalida("'dwell_time_ms' debe ser no negativo"))
        })?;
    validate_dwell_time_ms(dwell_time_ms).map_err(|e| invalida(&e))?;

    let views = match (value.get("polygon"), value.get("views")) {
        (Some(polygon), None) => {
            let camera_id = first_camera.ok_or_else(|| {
                invalida("'polygon' sin 'views' necesita una camara en cameras.toml")
            })?;
            tracing::warn!(
                zona = id,
                camara = camera_id,
                "zona escrita con 'polygon' y sin 'views': se carga como una vista en la primera camara de cameras.toml"
            );
            vec![ZoneView {
                camera_id: camera_id.to_string(),
                polygon: parse_polygon(polygon).map_err(|e| invalida(&e))?,
            }]
        }
        (None, Some(views)) => views
            .as_array()
            .ok_or_else(|| invalida("'views' debe ser un array"))?
            .iter()
            .map(|view| {
                Ok(ZoneView {
                    camera_id: view
                        .get("camera_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| invalida("una vista no tiene 'camera_id'"))?
                        .to_string(),
                    polygon: parse_polygon(
                        view.get("polygon")
                            .ok_or_else(|| invalida("una vista no tiene 'polygon'"))?,
                    )
                    .map_err(|e| invalida(&e))?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?,
        (Some(_), Some(_)) => return Err(invalida("tiene 'polygon' y 'views' a la vez")),
        (None, None) => return Err(invalida("no tiene 'views' (ni 'polygon')")),
    };
    if views.is_empty() {
        return Err(invalida("'views' esta vacio"));
    }
    for (i, view) in views.iter().enumerate() {
        if views[..i].iter().any(|v| v.camera_id == view.camera_id) {
            return Err(invalida("tiene dos vistas de la misma camara"));
        }
    }

    Ok(RiskZone {
        id,
        name,
        views,
        risk,
        dwell_time_ms,
    })
}

/// Las validaciones del poligono de disco, iguales para la forma vieja y para
/// cada vista.
fn parse_polygon(value: &toml::Value) -> Result<Vec<(f64, f64)>, String> {
    let polygon = value
        .as_array()
        .ok_or_else(|| "'polygon' debe ser un array".to_string())?
        .iter()
        .map(parse_point)
        .collect::<Result<Vec<_>, String>>()?;
    validate_vertex_count(polygon.len())?;
    Ok(polygon)
}

/// Lee `zones.toml`. `first_camera` es la primera de `cameras.toml`, para las
/// zonas escritas con `polygon` (ver `parse_zone`).
pub fn load_zones(path: &Path, first_camera: Option<&str>) -> Result<Vec<RiskZone>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    // `message()` y no el Display: este ultimo cita la linea del archivo.
    let value =
        toml::Value::from_str(&contents).map_err(|e| format!("TOML invalido: {}", e.message()))?;
    // `save_zones` con la lista vacia escribe solo el header de comentarios:
    // sin la clave [[zonas]]. Si eso fuese un error, borrar la ultima zona
    // dejaba TODA la API de zonas devolviendo 500 —incluido el POST que
    // crearia la siguiente—, y el dashboard sin forma de salir del pozo.
    let Some(raw) = value.get("zones") else {
        return Ok(Vec::new());
    };
    let zones = raw.as_array().ok_or_else(|| {
        "config de zonas invalida: 'zones' debe ser un array de tablas [[zones]]".to_string()
    })?;
    zones
        .iter()
        .map(|zone| parse_zone(zone, first_camera))
        .collect()
}

fn zone_to_toml_block(z: &RiskZone) -> String {
    // {:?} en vez de {} a proposito: Debug de f64 siempre imprime el punto
    // decimal (0.0, no 0), asi que TOML lo relee como float. Con {} un valor
    // entero como 0.0 se imprimiria "0" y TOML lo interpretaria como entero,
    // rompiendo `as_float()` al releer.
    let poligono_str = |polygon: &[(f64, f64)]| {
        polygon
            .iter()
            .map(|(x, y)| format!("  [{x:?}, {y:?}],"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let encabezado = format!(
        "[[zones]]\nid = {}\nname = \"{}\"\nrisk = \"{}\"\ndwell_time_ms = {}\n",
        z.id,
        escape_toml_string(&z.name),
        risk_level_str(z.risk),
        z.dwell_time_ms,
    );

    // Siempre con `views`, tambien una zona que se leyo con `polygon`: el
    // archivo queda en la forma de ADR-15 despues de cualquier escritura.
    let vistas: String = z
        .views
        .iter()
        .map(|v| {
            format!(
                "\n[[zones.views]]\ncamera_id = \"{}\"\npolygon = [\n{}\n]\n",
                escape_toml_string(&v.camera_id),
                poligono_str(&v.polygon)
            )
        })
        .collect();
    format!("{encabezado}{vistas}")
}

fn save_zones(path: &Path, zones: &[RiskZone]) -> Result<(), String> {
    let header = "# Zonas de riesgo del piso de planta.\n\
                  # Los poligonos se definen en METROS (coordenadas del mundo real).\n\
                  # Generado/editado por crates/pulse (API REST de zonas).\n\n";
    let cuerpo = zones
        .iter()
        .map(zone_to_toml_block)
        .collect::<Vec<_>>()
        .join("\n");
    atomic_write(path, &format!("{header}{cuerpo}"))
}

/// Busca el nombre de una zona por id, para el mensaje humano de WebSocket.
/// Relee el archivo cada vez: la frecuencia de eventos de VORTEX (alertas,
/// no frames) es baja, asi que no justifica cachear con invalidacion.
pub fn zone_name_by_id(path: &Path, first_camera: Option<&str>, zone_id: u32) -> Option<String> {
    load_zones(path, first_camera)
        .ok()?
        .into_iter()
        .find(|z| z.id == zone_id)
        .map(|z| z.name)
}

/// Convierte una zona (metros) a JSON en pixeles para el frontend: sus datos y
/// una vista por camara, cada una con la homografia de su camara. Si
/// CUALQUIER vertice se proyecta al horizonte, es un `Err` explicito en vez
/// de silenciarlo: entregar un poligono con menos vertices de los reales
/// (ej. un rectangulo que llega como triangulo) rompe la trazabilidad
/// visual que el operador usa para validar si una alarma es real, sin
/// ningun indicio de que algo se perdio en el camino.
///
/// Una vista de una camara que no esta en `cameras.toml` no se puede pasar a
/// pixeles (no hay homografia): se omite, con un aviso, y queda en el archivo.
pub fn zona_a_json_pixeles(z: &RiskZone, calibrations: &[Calibration]) -> Result<Value, String> {
    let mut views = Vec::with_capacity(z.views.len());
    for view in &z.views {
        let Some(calibration) = calibration_for(calibrations, &view.camera_id) else {
            tracing::warn!(
                zona = z.id,
                camara = %view.camera_id,
                "vista de una camara que no esta en cameras.toml: no se muestra"
            );
            continue;
        };
        let polygon_px =
            poligono_a_pixeles(&view.polygon, &calibration.homography_inv).map_err(|_| {
                format!(
                    "zona {}: un vertice de la vista de la camara '{}' se proyecta al horizonte al pasar a pixeles",
                    z.id, view.camera_id
                )
            })?;
        views.push(json!({"camera_id": view.camera_id, "polygon": polygon_px}));
    }

    Ok(json!({
        "id": z.id,
        "name": z.name,
        "risk": risk_level_str(z.risk),
        "dwell_time_ms": z.dwell_time_ms,
        "views": views,
    }))
}

/// Pasa un poligono de metros a pixeles. Si un vertice se proyecta al
/// horizonte devuelve ese vertice (en metros) como `Err`. Lo comparten
/// `GET /zones` y la copia de zona de un incidente, para que las dos salgan
/// con el mismo poligono.
fn poligono_a_pixeles(
    polygon: &[(f64, f64)],
    homography_inv: &homography::Matrix3,
) -> Result<Vec<Value>, (f64, f64)> {
    polygon
        .iter()
        .map(|&(x, y)| {
            homography::apply(homography_inv, x, y)
                .map(|(px, py)| json!([px, py]))
                .ok_or((x, y))
        })
        .collect()
}

/// La zona de un incidente (`zone` del `incident_opened`) en pixeles, con
/// las claves de una zona de `GET /zones` que sirven para dibujarla: `name`,
/// `risk` y `polygon`. El front la adapta con el mismo codigo que usa para
/// las zonas vivas. `Err` si un vertice se proyecta al horizonte.
///
/// `homography_inv` es la de la camara del incidente.
pub fn snapshot_a_json_pixeles(
    snapshot: &ZoneSnapshot,
    homography_inv: &homography::Matrix3,
) -> Result<Value, String> {
    let polygon_px = poligono_a_pixeles(&snapshot.polygon, homography_inv)
        .map_err(|_| "un vertice se proyecta al horizonte al pasar a pixeles".to_string())?;

    Ok(json!({
        "name": snapshot.name,
        "risk": risk_level_str(snapshot.risk),
        "polygon": polygon_px,
    }))
}

fn error_response(status: StatusCode, mensaje: String) -> Response {
    (status, Json(json!({"error": mensaje}))).into_response()
}

/// Cuerpo fijo de un error que no repite lo que mando el cliente.
fn fixed_error(status: StatusCode, mensaje: &str) -> Response {
    error_response(status, mensaje.to_string())
}

const MSG_ZONE_NOT_FOUND: &str = "zona no encontrada";
const MSG_CAMERA_NOT_FOUND: &str = "camara no encontrada";
const MSG_BAD_CAMERA: &str = "falta 'camera_id' o no es una camara de cameras.toml";
const MSG_DRAWINGS_BY_VIEW: &str = "el dibujo se cambia por vista: PUT /zones/:id/views/:camera_id";
const MSG_LAST_VIEW: &str = "es la ultima vista de la zona: para quitarla se borra la zona";
const MSG_NO_VIEW: &str = "la zona no tiene vista en esa camara";

/// Lee las zonas del archivo; el `Err` es el mensaje de un 500.
fn read_zones(state: &AppState) -> Result<Vec<RiskZone>, String> {
    load_zones(&state.zones_path, state.first_camera_id())
}

fn write_zones(state: &AppState, zones: &[RiskZone]) -> Result<(), String> {
    save_zones(&state.zones_path, zones)
}

fn zone_response(status: StatusCode, zone: &RiskZone, state: &AppState) -> Response {
    match zona_a_json_pixeles(zone, &state.calibrations) {
        Ok(json) => (status, Json(json)).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// `GET /zones`: cada zona con sus vistas en pixeles de su camara.
/// `?camera_id=` deja solo las zonas con vista en esa camara (con todas sus
/// vistas, para que el dashboard sepa si esta compartida).
pub async fn get_zones(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let camera_filter = match query.get("camera_id") {
        Some(camera_id) => {
            if state.calibration(camera_id).is_none() {
                return fixed_error(StatusCode::NOT_FOUND, MSG_CAMERA_NOT_FOUND);
            }
            Some(camera_id.as_str())
        }
        None => None,
    };

    let zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    match zones
        .iter()
        .filter(|z| camera_filter.is_none_or(|c| z.view_for(c).is_some()))
        .map(|z| zona_a_json_pixeles(z, &state.calibrations))
        .collect::<Result<Vec<_>, String>>()
    {
        Ok(items) => Json(json!(items)).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// Los datos de una zona que no son dibujo: `name`, `risk` y `dwell_time_ms`.
struct ZoneMetadata {
    name: String,
    risk: RiskLevel,
    dwell_time_ms: u64,
}

fn metadata_from_body(body: &Value) -> Result<ZoneMetadata, String> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "falta 'name'".to_string())?
        .to_string();
    let risk = body
        .get("risk")
        .and_then(Value::as_str)
        .ok_or_else(|| "falta 'risk'".to_string())
        .and_then(|raw| parse_risk_level(raw).ok_or_else(|| "'risk' desconocido".to_string()))?;
    let dwell_time_ms = body
        .get("dwell_time_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| "falta 'dwell_time_ms'".to_string())?;
    validate_dwell_time_ms(dwell_time_ms)?;
    Ok(ZoneMetadata {
        name,
        risk,
        dwell_time_ms,
    })
}

/// El poligono del cuerpo (`polygon`, en pixeles) en metros, con la homografia
/// de la camara de la vista. Son las validaciones de siempre, para cada vista.
fn polygon_from_body(
    body: &Value,
    homography: &homography::Matrix3,
) -> Result<Vec<(f64, f64)>, String> {
    let polygon_px = body
        .get("polygon")
        .and_then(Value::as_array)
        .ok_or_else(|| "falta 'polygon'".to_string())?;

    let mut poligono_mundo = Vec::with_capacity(polygon_px.len());
    for punto in polygon_px {
        let coords = punto
            .as_array()
            .ok_or_else(|| "punto de poligono invalido".to_string())?;
        let px = coords
            .first()
            .and_then(Value::as_f64)
            .ok_or_else(|| "falta x en poligono".to_string())?;
        let py = coords
            .get(1)
            .and_then(Value::as_f64)
            .ok_or_else(|| "falta y en poligono".to_string())?;
        let mundo = homography::apply(homography, px, py)
            .ok_or_else(|| "un punto del poligono se proyecta al horizonte".to_string())?;
        poligono_mundo.push(mundo);
    }
    if poligono_mundo.len() < 3 {
        return Err("un poligono necesita al menos 3 puntos".to_string());
    }
    validate_vertex_count(poligono_mundo.len())?;
    Ok(poligono_mundo)
}

/// `POST /zones`: crea una zona con UNA vista, en la camara `camera_id`.
pub async fn post_zone(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let Some(calibration) = body
        .get("camera_id")
        .and_then(Value::as_str)
        .and_then(|camera_id| state.calibration(camera_id))
    else {
        return fixed_error(StatusCode::BAD_REQUEST, MSG_BAD_CAMERA);
    };

    let _escritura = state.zones_write_lock.lock().await;
    let mut zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let id_maximo = zones.iter().map(|z| z.id).max().unwrap_or(0);
    let Some(nuevo_id) = id_maximo.checked_add(1) else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "no se puede generar un nuevo id de zona: se alcanzo el maximo de u32".to_string(),
        );
    };
    let metadata = match metadata_from_body(&body) {
        Ok(m) => m,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };
    let polygon = match polygon_from_body(&body, &calibration.homography) {
        Ok(p) => p,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };

    let new_zone = RiskZone {
        id: nuevo_id,
        name: metadata.name,
        views: vec![ZoneView {
            camera_id: calibration.camera_id.clone(),
            polygon,
        }],
        risk: metadata.risk,
        dwell_time_ms: metadata.dwell_time_ms,
    };

    zones.push(new_zone.clone());
    if let Err(err) = write_zones(&state, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    zone_response(StatusCode::CREATED, &new_zone, &state)
}

/// `PUT /zones/:id`: cambia `name`, `risk` y `dwell_time_ms`. El dibujo no
/// viaja aca: cada vista se cambia en su camara, con `PUT .../views/:camera_id`.
pub async fn put_zone(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<u32>,
    Json(body): Json<Value>,
) -> Response {
    let _escritura = state.zones_write_lock.lock().await;
    let mut zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let Some(indice) = zones.iter().position(|z| z.id == id) else {
        return fixed_error(StatusCode::NOT_FOUND, MSG_ZONE_NOT_FOUND);
    };

    if body.get("polygon").is_some() || body.get("views").is_some() {
        return fixed_error(StatusCode::BAD_REQUEST, MSG_DRAWINGS_BY_VIEW);
    }
    let metadata = match metadata_from_body(&body) {
        Ok(m) => m,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };

    let zone = &mut zones[indice];
    zone.name = metadata.name;
    zone.risk = metadata.risk;
    zone.dwell_time_ms = metadata.dwell_time_ms;
    let updated_zone = zone.clone();

    if let Err(err) = write_zones(&state, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    zone_response(StatusCode::OK, &updated_zone, &state)
}

/// `PUT /zones/:id/views/:camera_id`: crea la vista de esa camara (compartir la
/// zona) o reemplaza su poligono (editar el dibujo). Las otras vistas no se
/// tocan. 201 si la creo, 200 si la reemplazo.
pub async fn put_view(
    State(state): State<AppState>,
    AxumPath((id, camera_id)): AxumPath<(u32, String)>,
    Json(body): Json<Value>,
) -> Response {
    let _escritura = state.zones_write_lock.lock().await;
    let mut zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(indice) = zones.iter().position(|z| z.id == id) else {
        return fixed_error(StatusCode::NOT_FOUND, MSG_ZONE_NOT_FOUND);
    };
    let Some(calibration) = state.calibration(&camera_id) else {
        return fixed_error(StatusCode::NOT_FOUND, MSG_CAMERA_NOT_FOUND);
    };
    let polygon = match polygon_from_body(&body, &calibration.homography) {
        Ok(p) => p,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };

    let views = &mut zones[indice].views;
    let status = match views.iter_mut().find(|v| v.camera_id == camera_id) {
        Some(view) => {
            view.polygon = polygon;
            StatusCode::OK
        }
        None => {
            views.push(ZoneView { camera_id, polygon });
            StatusCode::CREATED
        }
    };
    let updated_zone = zones[indice].clone();

    if let Err(err) = write_zones(&state, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    zone_response(status, &updated_zone, &state)
}

/// `DELETE /zones/:id/views/:camera_id`: quita la vista (deja de compartir la
/// zona en esa camara). La ultima vista no se quita: 409, se borra la zona.
pub async fn delete_view(
    State(state): State<AppState>,
    AxumPath((id, camera_id)): AxumPath<(u32, String)>,
) -> Response {
    let _escritura = state.zones_write_lock.lock().await;
    let mut zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };
    let Some(indice) = zones.iter().position(|z| z.id == id) else {
        return fixed_error(StatusCode::NOT_FOUND, MSG_ZONE_NOT_FOUND);
    };
    let Some(posicion) = zones[indice]
        .views
        .iter()
        .position(|v| v.camera_id == camera_id)
    else {
        return fixed_error(StatusCode::NOT_FOUND, MSG_NO_VIEW);
    };
    if zones[indice].views.len() == 1 {
        return fixed_error(StatusCode::CONFLICT, MSG_LAST_VIEW);
    }

    zones[indice].views.remove(posicion);
    let updated_zone = zones[indice].clone();

    if let Err(err) = write_zones(&state, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }
    zone_response(StatusCode::OK, &updated_zone, &state)
}

pub async fn delete_zone(State(state): State<AppState>, AxumPath(id): AxumPath<u32>) -> Response {
    let _escritura = state.zones_write_lock.lock().await;
    let mut zones = match read_zones(&state) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let len_antes = zones.len();
    zones.retain(|z| z.id != id);
    if zones.len() == len_antes {
        return fixed_error(StatusCode::NOT_FOUND, MSG_ZONE_NOT_FOUND);
    }

    if let Err(err) = write_zones(&state, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: homography::Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    /// Una calibracion cuya inversa es `inv` (la homografia no se usa aca).
    fn calibration(camera_id: &str, inv: homography::Matrix3) -> Calibration {
        Calibration {
            camera_id: camera_id.to_string(),
            homography: inv,
            homography_inv: inv,
        }
    }

    fn identity_cameras() -> Vec<Calibration> {
        vec![
            calibration("cam_a", IDENTITY),
            calibration("cam_b", IDENTITY),
        ]
    }

    fn zone_fixture() -> RiskZone {
        RiskZone {
            id: 1,
            name: "Zona Test".to_string(),
            views: vec![ZoneView {
                camera_id: "cam_a".to_string(),
                polygon: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
            }],
            risk: RiskLevel::Red,
            dwell_time_ms: 500,
        }
    }

    #[test]
    fn deleting_the_last_zone_round_trips_as_an_empty_list() {
        // El caso que rompia todo: al borrar la ultima zona, `save_zones`
        // escribe solo el header (sin [[zonas]]) y a partir de ahi CUALQUIER
        // operacion sobre zonas —incluido crear una nueva— fallaba con 500.
        let dir =
            std::env::temp_dir().join(format!("pulse_zones_test_vacio_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");

        save_zones(&path, &[zone_fixture()]).expect("guardar una zona");
        save_zones(&path, &[]).expect("borrar la ultima zona");

        let releidas =
            load_zones(&path, Some("cam_a")).expect("un archivo sin zonas sigue siendo valido");
        assert!(releidas.is_empty());

        // Y se puede volver a crear una: el estado vacio no es un callejon sin salida.
        save_zones(&path, &[zone_fixture()]).expect("crear una zona nueva");
        assert_eq!(
            load_zones(&path, Some("cam_a")).expect("leer zonas").len(),
            1
        );
    }

    #[test]
    fn zone_round_trips_through_toml_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pulse_zones_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");

        let zones = vec![zone_fixture()];
        save_zones(&path, &zones).expect("guardar zonas");
        let releidas = load_zones(&path, Some("cam_a")).expect("leer zonas");

        assert_eq!(releidas.len(), 1);
        assert_eq!(releidas[0].id, 1);
        assert_eq!(releidas[0].name, "Zona Test");
        assert_eq!(releidas[0].risk, RiskLevel::Red);
        assert_eq!(
            releidas[0].views[0].polygon,
            vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)]
        );
    }

    #[test]
    fn a_zone_with_views_keeps_every_view_when_the_file_is_rewritten() {
        // Reescribir el archivo (por ejemplo al borrar OTRA zona) no puede
        // perder ninguna vista.
        let dir = std::env::temp_dir().join(format!("pulse_zones_views_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(
            &path,
            r#"
                [[zones]]
                id = 2
                name = "Compartida"
                risk = "yellow"
                dwell_time_ms = 500

                [[zones.views]]
                camera_id = "cam_a"
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]

                [[zones.views]]
                camera_id = "cam_b"
                polygon = [[5.0, 5.0], [6.0, 5.0], [6.0, 6.0]]
            "#,
        )
        .expect("escribir");

        let zones = load_zones(&path, Some("cam_a")).expect("leer zonas");
        let json = zona_a_json_pixeles(&zones[0], &identity_cameras()).expect("json");
        assert_eq!(json["views"][0]["polygon"][0], json!([0.0, 0.0]));
        assert_eq!(json["views"][1]["camera_id"], "cam_b");
        assert_eq!(json["views"][1]["polygon"][0], json!([5.0, 5.0]));

        save_zones(&path, &zones).expect("guardar");
        let releidas = load_zones(&path, Some("cam_a")).expect("releer");

        assert_eq!(releidas[0].views.len(), 2);
        assert_eq!(releidas[0].views[1].camera_id, "cam_b");
        assert_eq!(releidas[0].views[1].polygon[0], (5.0, 5.0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zone_name_with_quotes_is_escaped_and_round_trips() {
        let dir =
            std::env::temp_dir().join(format!("pulse_zones_test_quotes_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");

        let mut zone = zone_fixture();
        zone.name = "Zona \"Peligrosa\"".to_string();
        save_zones(&path, &[zone]).expect("guardar zonas");

        let releidas = load_zones(&path, Some("cam_a")).expect("leer zonas");
        assert_eq!(releidas[0].name, "Zona \"Peligrosa\"");
    }

    #[test]
    fn zone_name_with_tab_character_round_trips_through_real_toml() {
        // Antes del fix, un tab sin escapar producia una basic string TOML
        // invalida (spec 2.1) y `load_zones` fallaba al releer el archivo
        // que la propia API acababa de escribir.
        let dir = std::env::temp_dir().join(format!("pulse_zones_test_tab_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");

        let mut zone = zone_fixture();
        zone.name = "Zona\tCon Tab".to_string();
        save_zones(&path, &[zone]).expect("guardar zonas");

        let releidas =
            load_zones(&path, Some("cam_a")).expect("leer zonas (el TOML escrito debe ser valido)");
        assert_eq!(releidas[0].name, "Zona\tCon Tab");
    }

    #[test]
    fn zona_a_json_pixeles_uses_identity_matrix_unchanged() {
        let zone = zone_fixture();
        let json = zona_a_json_pixeles(&zone, &identity_cameras())
            .expect("homografia identidad nunca falla");

        assert_eq!(json["risk"], "red");
        assert_eq!(json["views"][0]["camera_id"], "cam_a");
        assert_eq!(json["views"][0]["polygon"][0], json!([0.0, 0.0]));
        assert_eq!(json["views"][0]["polygon"][2], json!([2.0, 2.0]));
    }

    #[test]
    fn every_view_is_converted_with_the_inverse_of_its_own_camera() {
        // Escalas distintas: si se usara siempre la primera camara, la vista
        // de `cam_b` saldria con la escala de `cam_a`.
        let mut zone = zone_fixture();
        zone.views.push(ZoneView {
            camera_id: "cam_b".to_string(),
            polygon: vec![(1.0, 1.0), (2.0, 1.0), (2.0, 2.0)],
        });
        let cameras = vec![
            calibration("cam_a", [[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]]),
            calibration(
                "cam_b",
                [[10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 1.0]],
            ),
        ];

        let json = zona_a_json_pixeles(&zone, &cameras).expect("json");

        assert_eq!(json["views"][0]["polygon"][2], json!([4.0, 4.0]));
        assert_eq!(json["views"][1]["polygon"][2], json!([20.0, 20.0]));
    }

    #[test]
    fn a_view_of_a_camera_that_is_not_in_cameras_toml_is_left_out_of_the_json() {
        let mut zone = zone_fixture();
        zone.views.push(ZoneView {
            camera_id: "cam_vieja".to_string(),
            polygon: vec![(1.0, 1.0), (2.0, 1.0), (2.0, 2.0)],
        });

        let json = zona_a_json_pixeles(&zone, &identity_cameras()).expect("json");

        assert_eq!(json["views"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn zona_a_json_pixeles_returns_err_instead_of_silently_dropping_a_vertex() {
        // Matriz que hace que el vertice (0,0) caiga exactamente en el
        // horizonte (w=0): w = m[2][0]*x + m[2][1]*y + m[2][2] = 0 en (0,0)
        // si m[2][2] = 0. El resto de los vertices de zone_fixture()
        // proyectan bien, asi que un filter_map silencioso devolveria un
        // poligono de 3 vertices en vez de 4, sin ningun error.
        let matriz_con_horizonte: homography::Matrix3 =
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.0]];
        let zone = zone_fixture();

        let result = zona_a_json_pixeles(&zone, &[calibration("cam_a", matriz_con_horizonte)]);

        let err = result.expect_err(
            "un vertice invalido debe fallar explicitamente, no producir un poligono truncado",
        );
        assert!(!err.contains("0.0"), "sin coordenadas en el error: {err}");
    }

    #[test]
    fn a_legacy_zone_loads_in_the_first_camera_and_is_written_back_with_views() {
        let dir = std::env::temp_dir().join(format!("pulse_zones_legacy_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(
            &path,
            r#"
                [[zones]]
                id = 4
                name = "Vieja"
                risk = "green"
                dwell_time_ms = 500
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
            "#,
        )
        .expect("escribir");

        let zones = load_zones(&path, Some("cam_a")).expect("leer zonas");
        assert_eq!(zones[0].views[0].camera_id, "cam_a");
        save_zones(&path, &zones).expect("guardar");

        let escrito = fs::read_to_string(&path).expect("leer");
        assert!(escrito.contains("[[zones.views]]"), "{escrito}");
        assert!(
            !escrito.contains("dwell_time_ms = 500\npolygon"),
            "sin polygon arriba: {escrito}"
        );
        let releidas = load_zones(&path, None).expect("ya no necesita camara");
        assert_eq!(releidas[0].views[0].camera_id, "cam_a");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_legacy_zone_without_any_camera_is_an_error_that_names_the_zone() {
        let toml = "[[zones]]\nid = 4\nname = \"x\"\nrisk = \"red\"\ndwell_time_ms = 500\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]\n";
        let dir = std::env::temp_dir().join(format!("pulse_zones_nocam_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(&path, toml).expect("escribir");

        let err = load_zones(&path, None).expect_err("sin camara");

        assert!(err.contains("zona 4"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_errors_name_the_zone_and_never_quote_the_file() {
        // Cada caso lleva un valor reconocible (SECRETO, 99999999): ningun
        // error puede repetirlo.
        let casos = [
            (
                "risk",
                "id = 7\nname = \"x\"\nrisk = \"SECRETO\"\ndwell_time_ms = 500\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]",
            ),
            (
                "dwell",
                "id = 7\nname = \"x\"\nrisk = \"red\"\ndwell_time_ms = 99999999\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]",
            ),
            (
                "negativo",
                "id = 7\nname = \"x\"\nrisk = \"red\"\ndwell_time_ms = -99999999\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]",
            ),
            (
                "id",
                "id = -99999999\nname = \"x\"\nrisk = \"red\"\ndwell_time_ms = 500\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]",
            ),
            (
                "ambas",
                "id = 7\nname = \"x\"\nrisk = \"red\"\ndwell_time_ms = 500\npolygon = [[0.0,0.0],[1.0,0.0],[1.0,1.0]]\nviews = []",
            ),
        ];
        for (nombre, zona) in casos {
            let dir = std::env::temp_dir()
                .join(format!("pulse_zones_err_{nombre}_{}", std::process::id()));
            let _ = fs::create_dir_all(&dir);
            let path = dir.join("zones.toml");
            fs::write(&path, format!("[[zones]]\n{zona}\n")).expect("escribir");

            let err = load_zones(&path, Some("cam_a")).expect_err(nombre);

            assert!(!err.contains("SECRETO"), "{nombre}: {err}");
            assert!(!err.contains("99999999"), "{nombre}: {err}");
            if nombre != "id" {
                assert!(err.contains("zona 7"), "{nombre}: {err}");
            }
            let _ = fs::remove_dir_all(&dir);
        }

        // Un TOML mal escrito: el Display del error cita la linea.
        let dir = std::env::temp_dir().join(format!("pulse_zones_err_toml_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(&path, "[[zones]]\nname = SECRETO sin comillas\n").expect("escribir");
        let err = load_zones(&path, Some("cam_a")).expect_err("TOML invalido");
        assert!(!err.contains("SECRETO"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_views_of_the_same_camera_are_an_error() {
        let dir = std::env::temp_dir().join(format!("pulse_zones_dup_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(
            &path,
            r#"
                [[zones]]
                id = 2
                name = "Doble"
                risk = "red"
                dwell_time_ms = 500
                [[zones.views]]
                camera_id = "cam_a"
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
                [[zones.views]]
                camera_id = "cam_a"
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
            "#,
        )
        .expect("escribir");

        assert!(load_zones(&path, Some("cam_a")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn polygon_from_body_converts_pixels_to_world_with_the_given_homography() {
        let body = json!({"polygon": [[0.0, 0.0], [5.0, 0.0], [5.0, 5.0], [0.0, 5.0]]});

        let world = polygon_from_body(&body, &[[0.5, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 1.0]])
            .expect("body valido");

        assert_eq!(world, vec![(0.0, 0.0), (2.5, 0.0), (2.5, 2.5), (0.0, 2.5)]);
    }

    #[test]
    fn polygon_from_body_rejects_polygon_with_fewer_than_3_points() {
        let body = json!({"polygon": [[0.0, 0.0], [1.0, 1.0]]});

        assert!(polygon_from_body(&body, &IDENTITY).is_err());
    }

    #[test]
    fn polygon_from_body_rejects_polygon_with_more_than_max_vertices() {
        let polygon: Vec<Value> = (0..(MAX_POLYGON_VERTICES + 1))
            .map(|i| json!([i as f64, i as f64]))
            .collect();

        assert!(polygon_from_body(&json!({ "polygon": polygon }), &IDENTITY).is_err());
    }

    #[test]
    fn polygon_from_body_rejects_a_vertex_on_the_horizon_without_quoting_it() {
        let horizon: homography::Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.0]];
        let body = json!({"polygon": [[123.0, 456.0], [1.0, 0.0], [1.0, 1.0]]});

        let err = polygon_from_body(&body, &horizon).expect_err("horizonte");

        assert!(!err.contains("123") && !err.contains("456"), "{err}");
    }

    #[test]
    fn metadata_rejects_dwell_time_ms_out_of_range() {
        for dwell in [json!(0), json!(u64::MAX)] {
            let body = json!({"name": "Z", "risk": "red", "dwell_time_ms": dwell});

            assert!(metadata_from_body(&body).is_err(), "{dwell}");
        }
    }

    #[test]
    fn metadata_rejects_an_unknown_risk_without_quoting_it() {
        let body = json!({"name": "Z", "risk": "SECRETO", "dwell_time_ms": 500});

        let err = metadata_from_body(&body).err().expect("riesgo desconocido");

        assert!(!err.contains("SECRETO"), "{err}");
    }

    #[test]
    fn load_zones_rejects_toml_with_out_of_range_dwell_time_ms() {
        let dir =
            std::env::temp_dir().join(format!("pulse_zones_test_rango_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");
        fs::write(
            &path,
            r#"
                [[zones]]
                id = 1
                name = "Zona Invalida"
                risk = "red"
                dwell_time_ms = 0
                polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
            "#,
        )
        .expect("escribir TOML de test");

        assert!(load_zones(&path, Some("cam_a")).is_err());
    }
}
