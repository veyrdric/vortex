use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::config::{RiskLevel, RiskZone, ZoneView};

/// Lee los `camera_id` de `config/cameras.toml`.
///
/// Las zonas se cargan contra esta lista: decide a que camara va una zona
/// escrita sin `views` y cuales vistas se evaluan. Sin el archivo, o sin
/// ninguna camara, no hay contra que validar y se devuelve error.
pub fn load_camera_ids(path: &Path) -> Result<Vec<String>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let value = toml::Value::from_str(&contents)
        .map_err(|e| format!("{} no es TOML valido: {}", path.display(), e.message()))?;

    let ids: Vec<String> = value
        .get("cameras")
        .and_then(|v| v.as_array())
        .map(|cameras| {
            cameras
                .iter()
                .filter_map(|c| c.get("camera_id").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    if ids.is_empty() {
        return Err(format!(
            "{} no declara ninguna camara ([[cameras]] con camera_id)",
            path.display()
        ));
    }
    Ok(ids)
}

/// Carga las zonas de riesgo desde un archivo TOML (ver `config/zones.toml`).
/// `camera_ids` son las camaras de `cameras.toml`, en su orden.
pub fn load_zones_from_file(path: &Path, camera_ids: &[String]) -> Result<Vec<RiskZone>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    load_zones_from_toml_str(&contents, camera_ids)
}

/// Carga las zonas de riesgo desde un string TOML ya leido (util para tests).
///
/// Los errores dicen QUE esta mal, nunca citan el contenido del archivo.
pub fn load_zones_from_toml_str(
    toml_str: &str,
    camera_ids: &[String],
) -> Result<Vec<RiskZone>, String> {
    let value =
        toml::Value::from_str(toml_str).map_err(|e| format!("TOML invalido: {}", e.message()))?;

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

    raw_zones
        .iter()
        .map(|zone| parse_zone(zone, camera_ids))
        .collect()
}

fn parse_zone(value: &toml::Value, camera_ids: &[String]) -> Result<RiskZone, String> {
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

    let views = parse_views(value, id, camera_ids)?;

    Ok(RiskZone {
        id,
        name,
        views,
        risk,
        dwell_time_ms,
    })
}

/// Las vistas de una zona (ADR-15, decision 5): `[[zones.views]]`, o la forma
/// vieja con `polygon` arriba, que es una vista en la primera camara.
fn parse_views(
    value: &toml::Value,
    zone_id: u32,
    camera_ids: &[String],
) -> Result<Vec<ZoneView>, String> {
    let legacy_polygon = value.get("polygon");
    let raw_views = value.get("views");

    let views = match (legacy_polygon, raw_views) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "zona {zone_id} invalida: tiene 'polygon' y 'views' a la vez"
            ));
        }
        (None, None) => {
            return Err(format!(
                "zona {zone_id} invalida: no tiene 'views' (ni 'polygon')"
            ));
        }
        (Some(polygon), None) => {
            let first = camera_ids.first().ok_or_else(|| {
                format!(
                    "zona {zone_id} invalida: 'polygon' sin 'views' necesita al menos una camara en cameras.toml"
                )
            })?;
            tracing::warn!(
                zona = zone_id,
                camara = %first,
                "zona escrita con 'polygon' y sin 'views': se carga como una vista en la primera camara de cameras.toml"
            );
            vec![ZoneView {
                camera_id: first.clone(),
                polygon: parse_polygon(polygon)?,
            }]
        }
        (None, Some(raw)) => {
            let raw = raw.as_array().ok_or_else(|| {
                format!(
                    "zona {zone_id} invalida: 'views' debe ser un array de tablas [[zones.views]]"
                )
            })?;
            raw.iter()
                .map(|view| parse_view(view, zone_id))
                .collect::<Result<Vec<_>, String>>()?
        }
    };

    if views.is_empty() {
        return Err(format!("zona {zone_id} invalida: 'views' esta vacio"));
    }

    let mut seen = HashSet::new();
    for view in &views {
        if !seen.insert(view.camera_id.as_str()) {
            return Err(format!(
                "zona {zone_id} invalida: tiene dos vistas de la misma camara"
            ));
        }
        if !camera_ids.contains(&view.camera_id) {
            tracing::warn!(
                zona = zone_id,
                camara = %view.camera_id,
                "vista de una camara que no esta en cameras.toml: se carga pero no se evalua"
            );
        }
    }

    Ok(views)
}

fn parse_view(value: &toml::Value, zone_id: u32) -> Result<ZoneView, String> {
    let camera_id = value
        .get("camera_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("zona {zone_id} invalida: una vista no tiene 'camera_id'"))?
        .to_string();
    let polygon = value
        .get("polygon")
        .ok_or_else(|| format!("zona {zone_id} invalida: una vista no tiene 'polygon'"))?;

    Ok(ZoneView {
        camera_id,
        polygon: parse_polygon(polygon)?,
    })
}

/// Las validaciones del poligono, iguales para la forma vieja y para cada
/// vista.
fn parse_polygon(value: &toml::Value) -> Result<Vec<(f64, f64)>, String> {
    value
        .as_array()
        .ok_or_else(|| "poligono invalido: se esperaba un array de puntos".to_string())?
        .iter()
        .map(parse_point)
        .collect()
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
        _ => Err("nivel de riesgo desconocido (se espera green, yellow o red)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cameras() -> Vec<String> {
        vec!["cam_a".to_string(), "cam_b".to_string()]
    }

    /// Una zona escrita como antes de ADR-15: `polygon` arriba, sin `views`.
    const LEGACY_ZONES_TOML: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500
        polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]

        [[zones]]
        id = 2
        name = "otra"
        risk = "yellow"
        dwell_time_ms = 500
        polygon = [[2.0, 2.0], [3.0, 2.0], [3.0, 3.0]]
    "#;

    const SHARED_ZONE_TOML: &str = r#"
        [[zones]]
        id = 7
        name = "compartida"
        risk = "red"
        dwell_time_ms = 500

        [[zones.views]]
        camera_id = "cam_a"
        polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]

        [[zones.views]]
        camera_id = "cam_b"
        polygon = [[5.0, 5.0], [6.0, 5.0], [6.0, 6.0]]
    "#;

    #[test]
    fn a_legacy_file_loads_every_zone_in_the_first_camera() {
        let zones = load_zones_from_toml_str(LEGACY_ZONES_TOML, &cameras()).expect("TOML valido");

        assert_eq!(zones.len(), 2);
        assert_eq!(zones[0].id, 1);
        assert_eq!(zones[0].risk, RiskLevel::Red);
        for zone in &zones {
            assert_eq!(zone.views.len(), 1);
            assert_eq!(zone.views[0].camera_id, "cam_a");
        }
        assert_eq!(
            zones[0].views[0].polygon,
            vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
        );
    }

    #[test]
    fn a_legacy_zone_warns_once_naming_its_id() {
        // `tracing_test` no esta en el proyecto: se captura con un subscriber
        // propio que acumula los mensajes de nivel WARN.
        let logs = capture_warnings(|| {
            load_zones_from_toml_str(LEGACY_ZONES_TOML, &cameras()).expect("TOML valido");
        });

        let legacy: Vec<&String> = logs.iter().filter(|l| l.contains("polygon")).collect();
        assert_eq!(legacy.len(), 2, "un warn por zona: {logs:?}");
        assert!(legacy[0].contains("zona=1"), "{legacy:?}");
        assert!(legacy[1].contains("zona=2"), "{legacy:?}");
    }

    #[test]
    fn loads_a_shared_zone_with_one_polygon_per_camera() {
        let zones = load_zones_from_toml_str(SHARED_ZONE_TOML, &cameras()).expect("TOML valido");

        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].views.len(), 2);
        assert_eq!(
            zones[0].view_for("cam_a").map(|v| v.polygon[0]),
            Some((0.0, 0.0))
        );
        assert_eq!(
            zones[0].view_for("cam_b").map(|v| v.polygon[0]),
            Some((5.0, 5.0))
        );
    }

    #[test]
    fn a_view_of_an_unknown_camera_loads_and_warns() {
        let toml = r#"
            [[zones]]
            id = 4
            name = "z"
            risk = "red"
            dwell_time_ms = 0

            [[zones.views]]
            camera_id = "cam_borrada"
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
        "#;
        let mut zones = Vec::new();
        let logs = capture_warnings(|| {
            zones = load_zones_from_toml_str(toml, &cameras()).expect("no invalida el archivo");
        });

        assert_eq!(zones[0].views[0].camera_id, "cam_borrada");
        assert!(
            logs.iter()
                .any(|l| l.contains("no esta en cameras.toml") && l.contains("zona=4")),
            "{logs:?}"
        );
    }

    #[test]
    fn polygon_and_views_together_are_an_error() {
        let toml = r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]

            [[zones.views]]
            camera_id = "cam_a"
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
        "#;

        let err = load_zones_from_toml_str(toml, &cameras()).expect_err("debe fallar");
        assert!(err.contains("a la vez"), "{err}");
    }

    #[test]
    fn two_views_of_the_same_camera_are_an_error() {
        let toml = r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0

            [[zones.views]]
            camera_id = "cam_a"
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]

            [[zones.views]]
            camera_id = "cam_a"
            polygon = [[2.0, 2.0], [3.0, 2.0], [3.0, 3.0]]
        "#;

        let err = load_zones_from_toml_str(toml, &cameras()).expect_err("debe fallar");
        assert!(err.contains("misma camara"), "{err}");
    }

    #[test]
    fn a_zone_without_views_is_an_error() {
        let no_views = r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0
        "#;
        let empty_views = r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0
            views = []
        "#;

        assert!(load_zones_from_toml_str(no_views, &cameras()).is_err());
        assert!(load_zones_from_toml_str(empty_views, &cameras()).is_err());
    }

    #[test]
    fn the_polygon_checks_apply_to_every_view() {
        let toml = r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0

            [[zones.views]]
            camera_id = "cam_a"
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]

            [[zones.views]]
            camera_id = "cam_b"
            polygon = [[0.0, 0.0], [1.0]]
        "#;

        assert!(load_zones_from_toml_str(toml, &cameras()).is_err());
    }

    #[test]
    fn a_legacy_zone_without_any_camera_is_an_error() {
        let err = load_zones_from_toml_str(LEGACY_ZONES_TOML, &[]).expect_err("debe fallar");
        assert!(err.contains("cameras.toml"), "{err}");
    }

    #[test]
    fn errors_do_not_quote_the_file_content() {
        let secret = "SECRETO_DEL_ARCHIVO";
        let bad_risk = format!(
            r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "{secret}"
            dwell_time_ms = 0
            polygon = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]]
        "#
        );
        let bad_camera_field = format!(
            r#"
            [[zones]]
            id = 1
            name = "z"
            risk = "red"
            dwell_time_ms = 0

            [[zones.views]]
            camera_id = 5
            polygon = "{secret}"
        "#
        );
        let bad_toml = format!("clave = {secret} [[[");

        for toml in [bad_risk, bad_camera_field, bad_toml] {
            let err = load_zones_from_toml_str(&toml, &cameras()).expect_err("debe fallar");
            assert!(!err.contains(secret), "el error cita el archivo: {err}");
        }
    }

    #[test]
    fn rejects_malformed_toml() {
        let result = load_zones_from_toml_str("esto no es TOML valido [[[", &cameras());

        assert!(result.is_err());
    }

    #[test]
    fn loads_the_real_config_zones_toml() {
        let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let cameras = load_camera_ids(&config.join("cameras.toml")).expect("cameras.toml");

        // Solo se exige que el archivo real sea PARSEABLE. Que tenga o no
        // zonas depende de lo que el operador haya dibujado en el dashboard:
        // cero zonas es un estado valido, no una config rota.
        load_zones_from_file(&config.join("zones.toml"), &cameras)
            .expect("config/zones.toml debe ser valido");
    }

    #[test]
    fn a_file_without_the_zones_key_loads_as_an_empty_list() {
        // Es lo que PULSE escribe al borrar la ultima zona: solo el header de
        // comentarios. Si esto fuese un error, el hot-reload lo descartaria y
        // el motor se quedaria con las zonas viejas en memoria para siempre.
        let zones =
            load_zones_from_toml_str("# sin zonas todavia\n", &cameras()).expect("archivo valido");

        assert!(zones.is_empty());
    }

    #[test]
    fn rejects_a_zones_key_that_is_not_an_array() {
        assert!(load_zones_from_toml_str("zones = 42", &cameras()).is_err());
    }

    #[test]
    fn camera_ids_come_from_cameras_toml_in_order() {
        let dir = std::env::temp_dir().join(format!("vortex89_cams_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("cameras.toml");
        std::fs::write(
            &path,
            "[[cameras]]\ncamera_id = \"x\"\n[[cameras]]\ncamera_id = \"y\"\n",
        )
        .expect("escribir");

        assert_eq!(load_camera_ids(&path).expect("ids"), vec!["x", "y"]);

        std::fs::write(&path, "# sin camaras\n").expect("escribir");
        assert!(load_camera_ids(&path).is_err());
        assert!(load_camera_ids(&dir.join("no_existe.toml")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Corre `f` y devuelve los eventos WARN que emitio, como texto con sus
    /// campos (`zona=1 ...`).
    fn capture_warnings(f: impl FnOnce()) -> Vec<String> {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::{Event, Level, Subscriber};
        use tracing_subscriber::layer::{Context, Layer};
        use tracing_subscriber::prelude::*;

        struct Collect(Arc<Mutex<Vec<String>>>);
        struct Text(String);
        impl Visit for Text {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={:?} ", field.name(), value));
            }
        }
        impl<S: Subscriber> Layer<S> for Collect {
            fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
                if *event.metadata().level() == Level::WARN {
                    let mut text = Text(String::new());
                    event.record(&mut text);
                    self.0.lock().expect("lock").push(text.0);
                }
            }
        }

        let logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Collect(Arc::clone(&logs)));
        tracing::subscriber::with_default(subscriber, f);
        logs.lock().expect("lock").clone()
    }
}
