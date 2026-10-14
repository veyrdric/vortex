//! REST de reglas: lee/escribe `config/rules.toml`. PULSE trata `class`,
//! `zona_riesgo` y `comando` como strings opacos (no reutiliza los enums de
//! `vortex::fsm`/`vortex::rules`, para no depender del crate de VORTEX):
//! solo necesita mostrarlas y togglear `activa`, no interpretarlas.

use std::fs;
use std::path::Path;
use std::str::FromStr;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::atomic_fs::atomic_write;
use crate::state::AppState;
use crate::toml_util::escape_toml_string;

#[derive(Clone)]
struct RuleEntry {
    nombre: String,
    class: String,
    zona_riesgo: String,
    comando: Option<String>,
    activa: bool,
}

fn parse_rule(value: &toml::Value) -> Result<RuleEntry, String> {
    let nombre = value
        .get("nombre")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'nombre'".to_string())?
        .to_string();
    let class = value
        .get("class")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'class'".to_string())?
        .to_string();
    let zona_riesgo = value
        .get("zona_riesgo")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'zona_riesgo'".to_string())?
        .to_string();
    let comando = value.get("comando").and_then(|v| v.as_str()).map(str::to_string);
    let activa = value.get("activa").and_then(|v| v.as_bool()).unwrap_or(true);

    Ok(RuleEntry {
        nombre,
        class,
        zona_riesgo,
        comando,
        activa,
    })
}

fn load_rules(path: &Path) -> Result<Vec<RuleEntry>, String> {
    let contents =
        fs::read_to_string(path).map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
    let value = toml::Value::from_str(&contents).map_err(|e| format!("TOML invalido: {e}"))?;
    // Igual que en `zones`: una tabla de reglas vacia se escribe sin la clave
    // [[rules]], y eso es un estado valido, no un archivo corrupto.
    let Some(raw) = value.get("rules") else {
        return Ok(Vec::new());
    };
    let reglas = raw.as_array().ok_or_else(|| {
        "config de reglas invalida: 'rules' debe ser un array de tablas [[rules]]".to_string()
    })?;
    reglas.iter().map(parse_rule).collect()
}

fn rule_to_toml_block(r: &RuleEntry) -> String {
    let comando_linea = match &r.comando {
        Some(c) => format!("comando = \"{}\"\n", escape_toml_string(c)),
        None => String::new(),
    };
    format!(
        "[[rules]]\nnombre = \"{}\"\nclass = \"{}\"\nzona_riesgo = \"{}\"\n{}activa = {}\n",
        escape_toml_string(&r.nombre),
        escape_toml_string(&r.class),
        escape_toml_string(&r.zona_riesgo),
        comando_linea,
        r.activa
    )
}

fn save_rules(path: &Path, reglas: &[RuleEntry]) -> Result<(), String> {
    let header = "# Motor de reglas: mapea clase de deteccion + nivel de riesgo de zona -> comando.\n\
                  # \"activa\" permite desactivar una regla en caliente sin borrarla del archivo.\n\
                  # Generado/editado por crates/pulse (API REST de reglas).\n\n";
    let cuerpo = reglas.iter().map(rule_to_toml_block).collect::<Vec<_>>().join("\n");
    atomic_write(path, &format!("{header}{cuerpo}"))
}

fn rule_to_json(r: &RuleEntry) -> Value {
    json!({
        "nombre": r.nombre,
        "class": r.class,
        "zona_riesgo": r.zona_riesgo,
        "comando": r.comando,
        "activa": r.activa,
    })
}

fn error_response(status: StatusCode, mensaje: String) -> Response {
    (status, Json(json!({"error": mensaje}))).into_response()
}

pub async fn get_rules(State(state): State<AppState>) -> Response {
    match load_rules(&state.rules_path) {
        Ok(reglas) => {
            let items: Vec<Value> = reglas.iter().map(rule_to_json).collect();
            Json(json!(items)).into_response()
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

pub async fn put_rule(
    State(state): State<AppState>,
    AxumPath(nombre): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(activa) = body.get("activa").and_then(Value::as_bool) else {
        return error_response(StatusCode::BAD_REQUEST, "falta 'activa' (bool) en el body".to_string());
    };

    let mut reglas = match load_rules(&state.rules_path) {
        Ok(r) => r,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let Some(regla) = reglas.iter_mut().find(|r| r.nombre == nombre) else {
        return error_response(StatusCode::NOT_FOUND, format!("regla '{nombre}' no encontrada"));
    };
    regla.activa = activa;
    let actualizada = regla.clone();

    if let Err(err) = save_rules(&state.rules_path, &reglas) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    Json(rule_to_json(&actualizada)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_fixture() -> Vec<RuleEntry> {
        vec![
            RuleEntry {
                nombre: "no_helmet_rojo".to_string(),
                class: "no_helmet".to_string(),
                zona_riesgo: "rojo".to_string(),
                comando: Some("emergency_stop".to_string()),
                activa: true,
            },
            RuleEntry {
                nombre: "person_amarillo".to_string(),
                class: "person".to_string(),
                zona_riesgo: "amarillo".to_string(),
                comando: Some("warning".to_string()),
                activa: true,
            },
        ]
    }

    #[test]
    fn rules_round_trip_through_toml_save_and_load() {
        let dir = std::env::temp_dir().join(format!("pulse_rules_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("rules.toml");

        save_rules(&path, &rules_fixture()).expect("guardar reglas");
        let releidas = load_rules(&path).expect("leer reglas");

        assert_eq!(releidas.len(), 2);
        assert_eq!(releidas[0].nombre, "no_helmet_rojo");
        assert_eq!(releidas[0].comando, Some("emergency_stop".to_string()));
        assert!(releidas[0].activa);
    }

    #[tokio::test]
    async fn put_rule_flips_activa_to_false_and_persists_it_to_disk() {
        let dir = std::env::temp_dir().join(format!("pulse_rules_test_put_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rules_path = dir.join("rules.toml");
        save_rules(&rules_path, &rules_fixture()).expect("guardar reglas iniciales");

        let state = AppState::new(
            dir.join("zones.toml"),
            rules_path.clone(),
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido");

        let response = put_rule(
            State(state),
            AxumPath("no_helmet_rojo".to_string()),
            Json(json!({"activa": false})),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);

        // Verifica que el archivo en disco realmente se actualizo, no solo
        // la respuesta HTTP.
        let releidas = load_rules(&rules_path).expect("leer reglas tras el PUT");
        let regla = releidas.iter().find(|r| r.nombre == "no_helmet_rojo").expect("regla presente");
        assert!(!regla.activa, "activa deberia haber quedado en false en el archivo");

        // La otra regla no debe haberse tocado.
        let otra = releidas.iter().find(|r| r.nombre == "person_amarillo").expect("otra regla presente");
        assert!(otra.activa);
    }

    #[tokio::test]
    async fn put_rule_on_unknown_name_returns_404() {
        let dir = std::env::temp_dir().join(format!("pulse_rules_test_404_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rules_path = dir.join("rules.toml");
        save_rules(&rules_path, &rules_fixture()).expect("guardar reglas iniciales");

        let state = AppState::new(
            dir.join("zones.toml"),
            rules_path,
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido");

        let response = put_rule(
            State(state),
            AxumPath("no_existe".to_string()),
            Json(json!({"activa": false})),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
