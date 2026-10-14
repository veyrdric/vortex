use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::config::{NivelDeRiesgo, ZonaDeRiesgo};

use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};

/// Comando de accion disparado por una regla. `None` (fuera de este enum,
/// via `Option<Command>`) significa "sin accion".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    EmergencyStop,
    Warning,
}

struct Rule {
    class: EntityClass,
    zone_risk: NivelDeRiesgo,
    command: Option<Command>,
    /// Permite desactivar una regla en caliente (ej. desde el dashboard
    /// PULSE) sin borrarla del archivo. Default `true` si el campo falta,
    /// para no romper configs viejas que no lo tenian.
    activa: bool,
}

/// Motor de reglas: mapea (clase de deteccion, nivel de riesgo de la zona)
/// a un comando de accion, cargando la tabla desde `config/rules.toml`.
/// No re-implementa histeresis (eso ya lo resuelve `fsm::transitions`); solo
/// decide que accion corresponde una vez que la FSM y la geometria ya
/// determinaron en que zona esta la entidad.
pub struct RuleEngine {
    rules: Vec<Rule>,
}

impl RuleEngine {
    /// Carga el motor de reglas desde un archivo TOML (ver `config/rules.toml`).
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let contents = fs::read_to_string(path)
            .map_err(|e| format!("no se pudo leer {}: {e}", path.display()))?;
        Self::from_toml_str(&contents)
    }

    /// Carga el motor de reglas desde un string TOML ya leido (util para tests).
    pub fn from_toml_str(toml_str: &str) -> Result<Self, String> {
        let value =
            toml::Value::from_str(toml_str).map_err(|e| format!("TOML invalido: {e}"))?;

        // Sin la clave [[rules]] el motor no tiene reglas: es una tabla vacia,
        // no un archivo corrupto. Mismo criterio que `config::zones`: si esto
        // fuese un error, borrar la ultima regla dejaria al motor recargando
        // para siempre la tabla anterior desde memoria.
        let Some(raw) = value.get("rules") else {
            return Ok(Self { rules: Vec::new() });
        };
        let raw_rules = raw.as_array().ok_or_else(|| {
            "config de reglas invalida: 'rules' debe ser un array de tablas [[rules]]".to_string()
        })?;

        let rules = raw_rules
            .iter()
            .map(parse_rule)
            .collect::<Result<Vec<_>, String>>()?;

        Ok(Self { rules })
    }

    /// Evalua que comando corresponde a una entidad dentro de una zona de
    /// riesgo. La tabla de reglas autoriza QUE comando corresponde segun
    /// clase + nivel de riesgo de la zona; el estado de la FSM (`entity.state`)
    /// autoriza CUANDO: actua como interlock para que la regla espacial nunca
    /// puentee la histeresis temporal ya resuelta por `fsm::transitions`.
    /// Devuelve `None` si no hay regla, si la regla no dispara ninguna accion,
    /// o si la FSM todavia no maduro lo suficiente para autorizar el comando.
    pub fn evaluate(&self, entity: &TrackedEntity, zone: &ZonaDeRiesgo) -> Option<Command> {
        let command = self
            .rules
            .iter()
            .find(|rule| rule.activa && rule.class == entity.class && rule.zone_risk == zone.riesgo)
            .and_then(|rule| rule.command)?;

        match (command, entity.state) {
            // Warning es valido una vez que la histeresis amarilla ya escalo
            // (Warning), o en cualquier fase de zona roja (Critical/EmergencyStop),
            // donde el riesgo es al menos tan alto como el de un Warning.
            (Command::Warning, RiskState::Warning { .. })
            | (Command::Warning, RiskState::Critical { .. })
            | (Command::Warning, RiskState::EmergencyStop { .. }) => Some(command),

            // El paro de emergencia solo se autoriza cuando la FSM ya agoto
            // el critical_timeout_ms y disparo EmergencyStop.
            (Command::EmergencyStop, RiskState::EmergencyStop { .. }) => Some(command),

            // Safe y Approaching son histeresis silenciosa: la regla espacial
            // matchea pero el tiempo requerido todavia no se cumplio.
            _ => None,
        }
    }
}

fn parse_rule(value: &toml::Value) -> Result<Rule, String> {
    // "nombre" (identificador para PUT /rules/:nombre en PULSE) es ignorado
    // aca a proposito: vortex solo necesita evaluar reglas por class+zona,
    // no identificarlas por nombre. Se tolera que este presente en el TOML.
    let class_str = value
        .get("class")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'class'".to_string())?;
    let zona_str = value
        .get("zona_riesgo")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'zona_riesgo'".to_string())?;
    let comando_str = value.get("comando").and_then(|v| v.as_str());
    // Default true si falta: no romper configs viejas sin este campo.
    let activa = value.get("activa").and_then(|v| v.as_bool()).unwrap_or(true);

    Ok(Rule {
        class: parse_entity_class(class_str)?,
        zone_risk: parse_nivel_de_riesgo(zona_str)?,
        command: parse_command(comando_str)?,
        activa,
    })
}

fn parse_entity_class(raw: &str) -> Result<EntityClass, String> {
    match raw {
        "person" => Ok(EntityClass::Person),
        "helmet" => Ok(EntityClass::Helmet),
        "no_helmet" => Ok(EntityClass::NoHelmet),
        "vest" => Ok(EntityClass::Vest),
        "no_vest" => Ok(EntityClass::NoVest),
        other => Err(format!("clase de deteccion desconocida: {other}")),
    }
}

fn parse_nivel_de_riesgo(raw: &str) -> Result<NivelDeRiesgo, String> {
    match raw {
        "verde" => Ok(NivelDeRiesgo::Verde),
        "amarillo" => Ok(NivelDeRiesgo::Amarillo),
        "rojo" => Ok(NivelDeRiesgo::Rojo),
        other => Err(format!("nivel de riesgo desconocido: {other}")),
    }
}

fn parse_command(raw: Option<&str>) -> Result<Option<Command>, String> {
    match raw {
        None | Some("ninguno") | Some("none") => Ok(None),
        Some("emergency_stop") => Ok(Some(Command::EmergencyStop)),
        Some("warning") => Ok(Some(Command::Warning)),
        Some(other) => Err(format!("comando desconocido: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_RULES_TOML: &str = r#"
        [[rules]]
        nombre = "no_helmet_rojo"
        class = "no_helmet"
        zona_riesgo = "rojo"
        comando = "emergency_stop"
        activa = true

        [[rules]]
        nombre = "helmet_rojo"
        class = "helmet"
        zona_riesgo = "rojo"
        comando = "ninguno"
        activa = true

        [[rules]]
        nombre = "person_amarillo"
        class = "person"
        zona_riesgo = "amarillo"
        comando = "warning"
        activa = true
    "#;

    fn zone(riesgo: NivelDeRiesgo) -> ZonaDeRiesgo {
        ZonaDeRiesgo {
            id: 1,
            nombre: "zona_test".to_string(),
            poligono: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            riesgo,
            tiempo_limite_ms: 500,
        }
    }

    #[test]
    fn no_helmet_in_red_zone_triggers_emergency_stop_once_fsm_matured() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo));

        assert_eq!(command, Some(Command::EmergencyStop));
    }

    #[test]
    fn person_in_yellow_zone_triggers_warning_once_fsm_matured() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Amarillo));

        assert_eq!(command, Some(Command::Warning));
    }

    #[test]
    fn helmet_in_red_zone_has_explicit_no_action_rule() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::Helmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo));

        assert_eq!(command, None);
    }

    #[test]
    fn class_not_listed_in_rules_returns_none() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoVest);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo));

        assert_eq!(command, None);
    }

    #[test]
    fn matching_rule_is_interlocked_by_fsm_state_not_bypassed() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");

        // La regla no_helmet+rojo matchea desde el frame 0, pero la FSM
        // recien instanciada esta en Safe: el interlock debe bloquear el
        // EmergencyStop hasta que la histeresis realmente escale.
        let entity_safe = TrackedEntity::new(1, EntityClass::NoHelmet);
        assert_eq!(
            engine.evaluate(&entity_safe, &zone(NivelDeRiesgo::Rojo)),
            None
        );

        // Tampoco alcanza con estar en Critical (rojo, pero critical_timeout_ms
        // todavia no se agoto): el freno solo se autoriza en EmergencyStop.
        let mut entity_critical = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity_critical.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 1,
        };
        assert_eq!(
            engine.evaluate(&entity_critical, &zone(NivelDeRiesgo::Rojo)),
            None
        );
    }

    #[test]
    fn approaching_state_does_not_authorize_warning() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Approaching {
            since_ms: 0,
            zone_id: 1,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Amarillo));

        assert_eq!(command, None);
    }

    #[test]
    fn inactive_rule_never_authorizes_a_command_even_if_fsm_matured() {
        const RULES_WITH_INACTIVE: &str = r#"
            [[rules]]
            nombre = "no_helmet_rojo"
            class = "no_helmet"
            zona_riesgo = "rojo"
            comando = "emergency_stop"
            activa = false
        "#;
        let engine = RuleEngine::from_toml_str(RULES_WITH_INACTIVE).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo));

        assert_eq!(
            command, None,
            "una regla desactivada nunca debe autorizar un comando, aunque la FSM ya haya madurado"
        );
    }

    #[test]
    fn rule_without_activa_field_defaults_to_active() {
        const RULES_WITHOUT_ACTIVA_FIELD: &str = r#"
            [[rules]]
            nombre = "no_helmet_rojo"
            class = "no_helmet"
            zona_riesgo = "rojo"
            comando = "emergency_stop"
        "#;
        let engine = RuleEngine::from_toml_str(RULES_WITHOUT_ACTIVA_FIELD).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo));

        assert_eq!(
            command,
            Some(Command::EmergencyStop),
            "sin el campo 'activa' en el TOML, la regla debe comportarse como activa (default true)"
        );
    }

    #[test]
    fn a_file_without_the_rules_key_loads_an_empty_table() {
        let engine = RuleEngine::from_toml_str("# sin reglas\n").expect("archivo valido");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        assert_eq!(engine.evaluate(&entity, &zone(NivelDeRiesgo::Rojo)), None);
    }

    #[test]
    fn rejects_a_rules_key_that_is_not_an_array() {
        assert!(RuleEngine::from_toml_str("rules = 42").is_err());
    }

    #[test]
    fn from_file_loads_the_real_config_rules_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/rules.toml");

        // Solo se exige que el archivo real sea PARSEABLE. Que una regla
        // concreta dispare o no depende de su `activa`, que el operador
        // togglea en caliente desde el dashboard: afirmar aca que
        // no_helmet+rojo frena la maquina ata el test al estado operativo
        // del momento y lo hace fallar apenas alguien pausa esa regla.
        RuleEngine::from_file(&path).expect("config/rules.toml debe ser valido");
    }
}
