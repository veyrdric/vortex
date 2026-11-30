//! REST de reglas: lee/escribe `config/rules.toml`. PULSE trata `class`,
//! `zone_risk` y `comando` como strings opacos (no reutiliza los enums de
//! `vortex::fsm`/`vortex::rules`, para no depender del crate de VORTEX):
//! solo necesita mostrarlas y togglear `activa`, no interpretarlas.

use std::fs;
use std::path::Path;
use std::str::FromStr;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::atomic_fs::atomic_write;
use crate::state::AppState;
use crate::toml_util::escape_toml_string;

#[derive(Clone)]
struct RuleEntry {
    name: String,
    class: String,
    /// Alcance de la regla. Ambos son opcionales desde VORTEX-23: una regla
    /// puede apuntar a un color, a una zona concreta, o a ambos. PULSE no los
    /// interpreta, pero SI tiene que conservarlos: togglear `enabled` reescribe
    /// el archivo entero, y un campo que no se re-serializa se pierde en
    /// silencio y cambia el alcance de la regla.
    zone_risk: Option<String>,
    zone_id: Option<u32>,
    command: Option<String>,
    enabled: bool,
}

fn parse_rule(value: &toml::Value) -> Result<RuleEntry, String> {
    let name = value
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'name'".to_string())?
        .to_string();
    let class = value
        .get("class")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'class'".to_string())?
        .to_string();
    let zone_risk = value
        .get("zone_risk")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let zone_id = match value.get("zone_id") {
        None => None,
        Some(raw) => {
            let n = raw
                .as_integer()
                .ok_or_else(|| "regla invalida: 'zone_id' debe ser un entero".to_string())?;
            Some(
                u32::try_from(n)
                    .map_err(|_| format!("regla invalida: zone_id fuera de rango: {n}"))?,
            )
        }
    };
    let command = value
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let enabled = value
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    Ok(RuleEntry {
        name,
        class,
        zone_risk,
        zone_id,
        command,
        enabled,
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
    // Los campos opcionales se omiten cuando faltan en vez de escribirse
    // vacios: `zone_risk = ""` no es un comodin para el motor, es un error
    // de parseo.
    let zone_risk_line = match &r.zone_risk {
        Some(z) => format!("zone_risk = \"{}\"\n", escape_toml_string(z)),
        None => String::new(),
    };
    let zone_id_line = match r.zone_id {
        Some(id) => format!("zone_id = {id}\n"),
        None => String::new(),
    };
    let command_line = match &r.command {
        Some(c) => format!("command = \"{}\"\n", escape_toml_string(c)),
        None => String::new(),
    };
    format!(
        "[[rules]]\nname = \"{}\"\nclass = \"{}\"\n{}{}{}enabled = {}\n",
        escape_toml_string(&r.name),
        escape_toml_string(&r.class),
        zone_risk_line,
        zone_id_line,
        command_line,
        r.enabled
    )
}

fn save_rules(path: &Path, reglas: &[RuleEntry]) -> Result<(), String> {
    let header = "# Motor de reglas: mapea clase de deteccion + nivel de riesgo de zona -> comando.\n\
                  # \"enabled\" permite desactivar una regla en caliente sin borrarla del archivo.\n\
                  # Generado/editado por crates/pulse (API REST de reglas).\n\n";
    let cuerpo = reglas
        .iter()
        .map(rule_to_toml_block)
        .collect::<Vec<_>>()
        .join("\n");
    atomic_write(path, &format!("{header}{cuerpo}"))
}

fn rule_to_json(r: &RuleEntry) -> Value {
    json!({
        "name": r.name,
        "class": r.class,
        "zone_risk": r.zone_risk,
        "zone_id": r.zone_id,
        "command": r.command,
        "enabled": r.enabled,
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
    AxumPath(name): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "falta 'enabled' (bool) en el body".to_string(),
        );
    };

    let mut reglas = match load_rules(&state.rules_path) {
        Ok(r) => r,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    };

    let Some(regla) = reglas.iter_mut().find(|r| r.name == name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            format!("regla '{name}' no encontrada"),
        );
    };
    regla.enabled = enabled;
    let updated = regla.clone();

    if let Err(err) = save_rules(&state.rules_path, &reglas) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    Json(rule_to_json(&updated)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_fixture() -> Vec<RuleEntry> {
        vec![
            RuleEntry {
                name: "no_helmet_rojo".to_string(),
                class: "no_helmet".to_string(),
                zone_risk: Some("red".to_string()),
                zone_id: None,
                command: Some("emergency_stop".to_string()),
                enabled: true,
            },
            RuleEntry {
                name: "person_amarillo".to_string(),
                class: "person".to_string(),
                zone_risk: Some("yellow".to_string()),
                zone_id: None,
                command: Some("warning".to_string()),
                enabled: true,
            },
            // Excepcion por zona (VORTEX-23): sin color, apuntada a la zona 7.
            RuleEntry {
                name: "no_helmet_pasillo_exento".to_string(),
                class: "no_helmet".to_string(),
                zone_risk: None,
                zone_id: Some(7),
                command: Some("none".to_string()),
                enabled: true,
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

        assert_eq!(releidas.len(), 3);
        assert_eq!(releidas[0].name, "no_helmet_rojo");
        assert_eq!(releidas[0].command, Some("emergency_stop".to_string()));
        assert!(releidas[0].enabled);

        // El alcance por zona tiene que sobrevivir al round-trip: si se
        // perdiera, la excepcion pasaria a aplicar a toda la planta.
        let exempt = &releidas[2];
        assert_eq!(exempt.zone_id, Some(7));
        assert_eq!(exempt.zone_risk, None);
    }

    #[test]
    fn toggling_a_rule_preserves_the_scope_of_every_other_rule() {
        let dir =
            std::env::temp_dir().join(format!("pulse_rules_test_scope_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("rules.toml");
        save_rules(&path, &rules_fixture()).expect("guardar reglas");

        // Simula lo que hace `put_rule`: cargar, tocar UNA regla, reescribir todo.
        let mut reglas = load_rules(&path).expect("leer reglas");
        reglas[0].enabled = false;
        save_rules(&path, &reglas).expect("reescribir reglas");

        let releidas = load_rules(&path).expect("releer reglas");
        let exempt = releidas
            .iter()
            .find(|r| r.zone_id == Some(7))
            .expect("la excepcion sigue ahi");
        assert_eq!(exempt.zone_risk, None);
        assert_eq!(exempt.command, Some("none".to_string()));
        assert!(!releidas[0].enabled);
    }

    #[tokio::test]
    async fn put_rule_flips_enabled_to_false_and_persists_it_to_disk() {
        let dir = std::env::temp_dir().join(format!("pulse_rules_test_put_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rules_path = dir.join("rules.toml");
        save_rules(&rules_path, &rules_fixture()).expect("guardar reglas iniciales");

        let state = AppState::new(
            dir.join("zones.toml"),
            rules_path.clone(),
            dir.join("cameras.toml"),
            vec![(
                "cam_industrial_01".to_string(),
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido");

        let response = put_rule(
            State(state),
            AxumPath("no_helmet_rojo".to_string()),
            Json(json!({"enabled": false})),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);

        // Verifica que el archivo en disco realmente se actualizo, no solo
        // la respuesta HTTP.
        let releidas = load_rules(&rules_path).expect("leer reglas tras el PUT");
        let regla = releidas
            .iter()
            .find(|r| r.name == "no_helmet_rojo")
            .expect("regla presente");
        assert!(
            !regla.enabled,
            "enabled deberia haber quedado en false en el archivo"
        );

        // La otra regla no debe haberse tocado.
        let otra = releidas
            .iter()
            .find(|r| r.name == "person_amarillo")
            .expect("otra regla presente");
        assert!(otra.enabled);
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
            dir.join("cameras.toml"),
            vec![(
                "cam_industrial_01".to_string(),
                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            )],
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido");

        let response = put_rule(
            State(state),
            AxumPath("no_existe".to_string()),
            Json(json!({"enabled": false})),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
