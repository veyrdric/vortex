//! REST de zonas: `common::config::RiskZone` vive en METROS en disco
//! (`config/zones.toml`); esta API habla en PIXELES con el frontend,
//! convirtiendo con la homografia calibrada en `config/cameras.toml`.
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
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::config::{RiskLevel, RiskZone};
use common::messages::ZoneSnapshot;
use serde_json::{Value, json};

use crate::atomic_fs::atomic_write;
use crate::state::AppState;
use crate::toml_util::escape_toml_string;
use common::homography;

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
            "dwell_time_ms debe estar entre {MIN_DWELL_TIME_MS} y {MAX_DWELL_TIME_MS}, recibido {ms}"
        ))
    } else {
        Ok(())
    }
}

fn validate_vertex_count(count: usize) -> Result<(), String> {
    if count > MAX_POLYGON_VERTICES {
        Err(format!(
            "un poligono admite como maximo {MAX_POLYGON_VERTICES} vertices, recibido {count}"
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

fn parse_risk_level(raw: &str) -> Result<RiskLevel, String> {
    match raw {
        "green" => Ok(RiskLevel::Green),
        "yellow" => Ok(RiskLevel::Yellow),
        "red" => Ok(RiskLevel::Red),
        other => Err(format!("nivel de riesgo desconocido: {other}")),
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

fn parse_zone(value: &toml::Value) -> Result<RiskZone, String> {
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
        format!("zona invalida: 'id' ({id_raw}) debe ser un entero no negativo que entre en u32")
    })?;
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "zona invalida: falta 'name'".to_string())?
        .to_string();
    let risk = parse_risk_level(
        value
            .get("risk")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "zona invalida: falta 'risk'".to_string())?,
    )?;
    let tiempo_raw = value
        .get("dwell_time_ms")
        .and_then(|v| v.as_integer())
        .ok_or_else(|| "zona invalida: falta 'dwell_time_ms'".to_string())?;
    let dwell_time_ms = u64::try_from(tiempo_raw).map_err(|_| {
        format!("zona invalida: 'dwell_time_ms' ({tiempo_raw}) debe ser un entero no negativo")
    })?;
    validate_dwell_time_ms(dwell_time_ms)?;
    let polygon = value
        .get("polygon")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "zona invalida: falta 'polygon'".to_string())?
        .iter()
        .map(parse_point)
        .collect::<Result<Vec<_>, String>>()?;
    validate_vertex_count(polygon.len())?;

    Ok(RiskZone {
        id,
        name,
        polygon,
        risk,
        dwell_time_ms,
    })
}

pub fn load_zones(path: &Path) -> Result<Vec<RiskZone>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let value = toml::Value::from_str(&contents).map_err(|e| format!("TOML invalido: {e}"))?;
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
    zones.iter().map(parse_zone).collect()
}

fn zone_to_toml_block(z: &RiskZone) -> String {
    // {:?} en vez de {} a proposito: Debug de f64 siempre imprime el punto
    // decimal (0.0, no 0), asi que TOML lo relee como float. Con {} un valor
    // entero como 0.0 se imprimiria "0" y TOML lo interpretaria como entero,
    // rompiendo `as_float()` al releer.
    let poligono_str = z
        .polygon
        .iter()
        .map(|(x, y)| format!("  [{x:?}, {y:?}],"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "[[zones]]\nid = {}\nname = \"{}\"\nrisk = \"{}\"\ndwell_time_ms = {}\npolygon = [\n{}\n]\n",
        z.id,
        escape_toml_string(&z.name),
        risk_level_str(z.risk),
        z.dwell_time_ms,
        poligono_str
    )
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
pub fn zone_name_by_id(path: &Path, zone_id: u32) -> Option<String> {
    load_zones(path)
        .ok()?
        .into_iter()
        .find(|z| z.id == zone_id)
        .map(|z| z.name)
}

/// Convierte una zona (metros) a JSON en pixeles para el frontend. Si
/// CUALQUIER vertice se proyecta al horizonte, es un `Err` explicito en vez
/// de silenciarlo: entregar un poligono con menos vertices de los reales
/// (ej. un rectangulo que llega como triangulo) rompe la trazabilidad
/// visual que el operador usa para validar si una alarma es real, sin
/// ningun indicio de que algo se perdio en el camino.
fn zona_a_json_pixeles(
    z: &RiskZone,
    homography_inv: &homography::Matrix3,
) -> Result<Value, String> {
    let polygon_px = poligono_a_pixeles(&z.polygon, homography_inv).map_err(|(x, y)| {
        format!(
            "zona {}: el vertice ({x}, {y}) se proyecta al horizonte al pasar a pixeles",
            z.id
        )
    })?;

    Ok(json!({
        "id": z.id,
        "name": z.name,
        "risk": risk_level_str(z.risk),
        "dwell_time_ms": z.dwell_time_ms,
        "polygon": polygon_px,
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
pub fn snapshot_a_json_pixeles(
    snapshot: &ZoneSnapshot,
    homography_inv: &homography::Matrix3,
) -> Result<Value, String> {
    let polygon_px = poligono_a_pixeles(&snapshot.polygon, homography_inv).map_err(|(x, y)| {
        format!("el vertice ({x}, {y}) se proyecta al horizonte al pasar a pixeles")
    })?;

    Ok(json!({
        "name": snapshot.name,
        "risk": risk_level_str(snapshot.risk),
        "polygon": polygon_px,
    }))
}

fn error_response(status: StatusCode, mensaje: String) -> Response {
    (status, Json(json!({"error": mensaje}))).into_response()
}

pub async fn get_zones(State(state): State<AppState>) -> Response {
    let zones = match load_zones(&state.zones_path) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    match zones
        .iter()
        .map(|z| zona_a_json_pixeles(z, &state.homography_inv))
        .collect::<Result<Vec<_>, String>>()
    {
        Ok(items) => Json(json!(items)).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// Convierte el cuerpo del request (poligono en pixeles + metadata) en una
/// `RiskZone` en metros, o `Err` con el mensaje a devolver al cliente.
fn zone_from_body(
    body: &Value,
    homography: &homography::Matrix3,
    id: u32,
) -> Result<RiskZone, String> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "falta 'name'".to_string())?
        .to_string();
    let risk = parse_risk_level(
        body.get("risk")
            .and_then(Value::as_str)
            .ok_or_else(|| "falta 'risk'".to_string())?,
    )?;
    let dwell_time_ms = body
        .get("dwell_time_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| "falta 'dwell_time_ms'".to_string())?;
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
            .ok_or_else(|| format!("punto de poligono ({px}, {py}) se proyecta al horizonte"))?;
        poligono_mundo.push(mundo);
    }
    if poligono_mundo.len() < 3 {
        return Err("un poligono necesita al menos 3 puntos".to_string());
    }
    validate_vertex_count(poligono_mundo.len())?;
    validate_dwell_time_ms(dwell_time_ms)?;

    Ok(RiskZone {
        id,
        name,
        polygon: poligono_mundo,
        risk,
        dwell_time_ms,
    })
}

pub async fn post_zone(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let mut zones = match load_zones(&state.zones_path) {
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
    let new_zone = match zone_from_body(&body, &state.homography, nuevo_id) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };

    zones.push(new_zone.clone());
    if let Err(err) = save_zones(&state.zones_path, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    match zona_a_json_pixeles(&new_zone, &state.homography_inv) {
        Ok(json) => (StatusCode::CREATED, Json(json)).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

pub async fn put_zone(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<u32>,
    Json(body): Json<Value>,
) -> Response {
    let mut zones = match load_zones(&state.zones_path) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let Some(indice) = zones.iter().position(|z| z.id == id) else {
        return error_response(StatusCode::NOT_FOUND, format!("zona {id} no encontrada"));
    };

    let updated_zone = match zone_from_body(&body, &state.homography, id) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err),
    };

    zones[indice] = updated_zone.clone();
    if let Err(err) = save_zones(&state.zones_path, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    match zona_a_json_pixeles(&updated_zone, &state.homography_inv) {
        Ok(json) => Json(json).into_response(),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

pub async fn delete_zone(State(state): State<AppState>, AxumPath(id): AxumPath<u32>) -> Response {
    let mut zones = match load_zones(&state.zones_path) {
        Ok(z) => z,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let len_antes = zones.len();
    zones.retain(|z| z.id != id);
    if zones.len() == len_antes {
        return error_response(StatusCode::NOT_FOUND, format!("zona {id} no encontrada"));
    }

    if let Err(err) = save_zones(&state.zones_path, &zones) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: homography::Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    fn zone_fixture() -> RiskZone {
        RiskZone {
            id: 1,
            name: "Zona Test".to_string(),
            polygon: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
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

        let releidas = load_zones(&path).expect("un archivo sin zonas sigue siendo valido");
        assert!(releidas.is_empty());

        // Y se puede volver a crear una: el estado vacio no es un callejon sin salida.
        save_zones(&path, &[zone_fixture()]).expect("crear una zona nueva");
        assert_eq!(load_zones(&path).expect("leer zonas").len(), 1);
    }

    #[test]
    fn zone_round_trips_through_toml_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pulse_zones_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("zones.toml");

        let zones = vec![zone_fixture()];
        save_zones(&path, &zones).expect("guardar zonas");
        let releidas = load_zones(&path).expect("leer zonas");

        assert_eq!(releidas.len(), 1);
        assert_eq!(releidas[0].id, 1);
        assert_eq!(releidas[0].name, "Zona Test");
        assert_eq!(releidas[0].risk, RiskLevel::Red);
        assert_eq!(
            releidas[0].polygon,
            vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)]
        );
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

        let releidas = load_zones(&path).expect("leer zonas");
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

        let releidas = load_zones(&path).expect("leer zonas (el TOML escrito debe ser valido)");
        assert_eq!(releidas[0].name, "Zona\tCon Tab");
    }

    #[test]
    fn zona_a_json_pixeles_uses_identity_matrix_unchanged() {
        let zone = zone_fixture();
        let json = zona_a_json_pixeles(&zone, &IDENTITY).expect("homografia identidad nunca falla");

        assert_eq!(json["risk"], "red");
        assert_eq!(json["polygon"][0], json!([0.0, 0.0]));
        assert_eq!(json["polygon"][2], json!([2.0, 2.0]));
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

        let result = zona_a_json_pixeles(&zone, &matriz_con_horizonte);

        assert!(
            result.is_err(),
            "un vertice invalido debe fallar explicitamente, no producir un poligono truncado"
        );
    }

    #[test]
    fn zone_from_body_converts_pixels_to_world_with_identity() {
        let body = json!({
            "name": "Nueva Zona",
            "risk": "yellow",
            "dwell_time_ms": 800,
            "polygon": [[0.0, 0.0], [5.0, 0.0], [5.0, 5.0], [0.0, 5.0]],
        });

        let zone = zone_from_body(&body, &IDENTITY, 9).expect("body valido");

        assert_eq!(zone.id, 9);
        assert_eq!(zone.risk, RiskLevel::Yellow);
        assert_eq!(
            zone.polygon,
            vec![(0.0, 0.0), (5.0, 0.0), (5.0, 5.0), (0.0, 5.0)]
        );
    }

    #[test]
    fn zone_from_body_rejects_polygon_with_fewer_than_3_points() {
        let body = json!({
            "name": "Zona Invalida",
            "risk": "red",
            "dwell_time_ms": 500,
            "polygon": [[0.0, 0.0], [1.0, 1.0]],
        });

        let result = zone_from_body(&body, &IDENTITY, 1);

        assert!(result.is_err());
    }

    #[test]
    fn zone_from_body_rejects_polygon_with_more_than_max_vertices() {
        let polygon: Vec<Value> = (0..(MAX_POLYGON_VERTICES + 1))
            .map(|i| json!([i as f64, i as f64]))
            .collect();
        let body = json!({
            "name": "Zona Con Demasiados Vertices",
            "risk": "red",
            "dwell_time_ms": 500,
            "polygon": polygon,
        });

        let result = zone_from_body(&body, &IDENTITY, 1);

        assert!(result.is_err());
    }

    #[test]
    fn zone_from_body_rejects_dwell_time_ms_below_minimum() {
        let body = json!({
            "name": "Zona Instantanea",
            "risk": "red",
            "dwell_time_ms": 0,
            "polygon": [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        });

        let result = zone_from_body(&body, &IDENTITY, 1);

        assert!(
            result.is_err(),
            "dwell_time_ms=0 dispararia la FSM de forma instantanea"
        );
    }

    #[test]
    fn zone_from_body_rejects_dwell_time_ms_above_maximum() {
        let body = json!({
            "name": "Zona Congelada",
            "risk": "red",
            "dwell_time_ms": u64::MAX,
            "polygon": [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        });

        let result = zone_from_body(&body, &IDENTITY, 1);

        assert!(
            result.is_err(),
            "dwell_time_ms=u64::MAX congelaria la histeresis para siempre"
        );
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

        assert!(load_zones(&path).is_err());
    }
}
