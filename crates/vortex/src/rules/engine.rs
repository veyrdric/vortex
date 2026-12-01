use std::fs;
use std::path::Path;
use std::str::FromStr;

use common::config::{RiskLevel, RiskZone};

use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};

/// Comando de accion disparado por una regla. `None` (fuera de este enum,
/// via `Option<Command>`) significa "sin accion".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    EmergencyStop,
    Warning,
}

/// Nombre que lleva el evento cuando la regla ganadora no declara `name`
/// (ADR-12, Decision 2). Es un valor explicito en lugar de un string vacio
/// para que en el log se distinga de un dato perdido.
pub const UNNAMED_RULE: &str = "sin_nombre";

/// Resultado de una evaluacion que autorizo un comando: que accion
/// corresponde y que regla la autorizo. El nombre de la regla viaja en el
/// evento de alerta, asi el log registra la causa de cada alerta y no solo
/// que ocurrio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision<'a> {
    pub command: Command,
    pub rule: &'a str,
}

struct Rule {
    /// `name` del TOML, o `UNNAMED_RULE` si no lo declara.
    name: String,

    class: EntityClass,

    /// Alcance por color de zona. `None` = la regla no discrimina por color
    /// y aplica a cualquier zona (siempre que el resto del alcance matchee).
    zone_risk: Option<RiskLevel>,

    /// Alcance por zona concreta. `None` = la regla aplica a todas las zonas
    /// que cumplan el resto del alcance. Es lo que permite que "casco
    /// obligatorio" valga en la zona de la prensa y no en el pasillo, aunque
    /// ambas esten pintadas de rojo.
    zone_id: Option<u32>,

    command: Option<Command>,

    /// Permite desactivar una regla en caliente (ej. desde el dashboard
    /// PULSE) sin borrarla del archivo. Default `true` si el campo falta,
    /// para no romper configs viejas que no lo tenian.
    enabled: bool,
}

impl Rule {
    /// Una regla matchea si esta activa, la clase coincide, y CADA criterio
    /// de alcance declarado coincide. Un criterio ausente (`None`) no
    /// restringe: es un comodin, no un "no matchea".
    fn matches(&self, class: EntityClass, zone: &RiskZone) -> bool {
        self.enabled
            && self.class == class
            && self.zone_risk.is_none_or(|risk| risk == zone.risk)
            && self.zone_id.is_none_or(|id| id == zone.id)
    }

    /// Cuan especifica es la regla: cuantos criterios de alcance declara, con
    /// `zone_id` pesando mas que `zone_risk`. Apuntar a una zona concreta es
    /// una decision deliberada del operador sobre ESA zona; el color es una
    /// generalizacion. Ante dos reglas que matchean, gana la mas especifica.
    fn specificity(&self) -> u8 {
        2 * u8::from(self.zone_id.is_some()) + u8::from(self.zone_risk.is_some())
    }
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
        let value = toml::Value::from_str(toml_str).map_err(|e| format!("TOML invalido: {e}"))?;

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

    /// Envoltorio de `evaluate_with_rule` que descarta el nombre de la regla
    /// y devuelve solo el comando.
    pub fn evaluate(&self, entity: &TrackedEntity, zone: &RiskZone) -> Option<Command> {
        self.evaluate_with_rule(entity, zone)
            .map(|decision| decision.command)
    }

    /// Evalua que comando corresponde a una entidad dentro de una zona de
    /// riesgo, y que regla lo autorizo. La tabla de reglas autoriza QUE
    /// comando corresponde segun clase + alcance de la regla; el estado de la
    /// FSM (`entity.state`) autoriza CUANDO: actua como interlock para que la
    /// regla espacial nunca puentee la histeresis temporal ya resuelta por
    /// `fsm::transitions`. Devuelve `None` si no hay regla, si la regla no
    /// dispara ninguna accion, o si la FSM todavia no maduro lo suficiente
    /// para autorizar el comando.
    ///
    /// Cuando varias reglas matchean gana UNA sola: la mas especifica (ver
    /// `Rule::specificity`), y su comando es final. No hay fallthrough hacia
    /// las mas generales, y eso es justamente lo que permite excluir una zona:
    /// una regla apuntada a esa zona con `command = "none"` apaga ahi la regla
    /// generica de su color, sin desactivarla en el resto de la planta. Ante
    /// un empate de especificidad gana la primera del archivo (ADR-08).
    ///
    /// La regla devuelta es esa ganadora, no la primera que matchea: es la
    /// que queda firmada en el log como causa de la alerta (ADR-12).
    pub fn evaluate_with_rule(
        &self,
        entity: &TrackedEntity,
        zone: &RiskZone,
    ) -> Option<Decision<'_>> {
        self.evaluate_class_with_rule(entity, entity.class, zone)
    }

    /// Lo mismo que `evaluate_with_rule`, pero con la clase que se pide y no
    /// la de la entidad. Una persona se evalua con varias clases a la vez
    /// (`person` y la falta de cada prenda, ADR-16) y el estado de la FSM es el
    /// de la persona. `evaluate_with_rule` y `evaluate` siguen con su firma.
    pub fn evaluate_class_with_rule(
        &self,
        entity: &TrackedEntity,
        class: EntityClass,
        zone: &RiskZone,
    ) -> Option<Decision<'_>> {
        let winner = self
            .rules
            .iter()
            .filter(|rule| rule.matches(class, zone))
            // `min_by_key` con la especificidad invertida devuelve el PRIMER
            // elemento de los maximos; `max_by_key` devolveria el ultimo. Ante
            // un empate de especificidad manda el orden del archivo, que es lo
            // que el operador ve al abrirlo.
            .min_by_key(|rule| std::cmp::Reverse(rule.specificity()))?;
        let command = winner.command?;

        let authorized = match (command, entity.state) {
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
        };

        authorized.map(|command| Decision {
            command,
            rule: &winner.name,
        })
    }
}

fn parse_rule(value: &toml::Value) -> Result<Rule, String> {
    // El `name` viaja en cada evento de alerta para identificar que regla la
    // autorizo (ADR-12). Es opcional en VORTEX: PULSE lo exige en todo
    // archivo que escribe, asi que en una configuracion real siempre esta, y
    // los fixtures de tests y benchmarks declaran reglas sin nombre.
    let name = parse_optional_name(value)?;
    let class_str = value
        .get("class")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "regla invalida: falta 'class'".to_string())?;
    let command_str = value.get("command").and_then(|v| v.as_str());
    // Default true si falta: no romper configs viejas sin este campo.
    let enabled = value
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    Ok(Rule {
        name,
        class: parse_entity_class(class_str)?,
        zone_risk: parse_optional_risk_level(value)?,
        zone_id: parse_optional_zone_id(value)?,
        command: parse_command(command_str)?,
        enabled,
    })
}

/// `name` ausente se reemplaza por `UNNAMED_RULE`. Presente pero de otro tipo
/// (por ejemplo `name = 5`) es un error de carga, con el mismo criterio que
/// `zone_risk`: un valor mal escrito no se convierte en otro que el operador
/// no puso.
fn parse_optional_name(value: &toml::Value) -> Result<String, String> {
    match value.get("name") {
        None => Ok(UNNAMED_RULE.to_string()),
        Some(raw) => raw
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "regla invalida: 'name' debe ser un string".to_string()),
    }
}

/// `zone_risk` ausente significa "cualquier color". Pero presente y mal
/// escrito es un error, no un comodin: tratar `zone_risk = "rojo"` como
/// ausente convertiria un typo en una regla que aplica a TODA la planta,
/// exactamente al reves de lo que el operador quiso.
fn parse_optional_risk_level(value: &toml::Value) -> Result<Option<RiskLevel>, String> {
    match value.get("zone_risk") {
        None => Ok(None),
        Some(raw) => {
            let s = raw
                .as_str()
                .ok_or_else(|| "regla invalida: 'zone_risk' debe ser un string".to_string())?;
            parse_risk_level(s).map(Some)
        }
    }
}

/// Mismo criterio que `zone_risk`: ausente es comodin, presente debe ser un
/// entero valido que entre en `u32` (el tipo de `RiskZone::id`).
fn parse_optional_zone_id(value: &toml::Value) -> Result<Option<u32>, String> {
    match value.get("zone_id") {
        None => Ok(None),
        Some(raw) => {
            let n = raw
                .as_integer()
                .ok_or_else(|| "regla invalida: 'zone_id' debe ser un entero".to_string())?;
            u32::try_from(n)
                .map(Some)
                .map_err(|_| format!("regla invalida: zone_id fuera de rango: {n}"))
        }
    }
}

pub(crate) fn parse_entity_class(raw: &str) -> Result<EntityClass, String> {
    EntityClass::from_name(raw).ok_or_else(|| format!("clase de deteccion desconocida: {raw}"))
}

fn parse_risk_level(raw: &str) -> Result<RiskLevel, String> {
    match raw {
        "green" => Ok(RiskLevel::Green),
        "yellow" => Ok(RiskLevel::Yellow),
        "red" => Ok(RiskLevel::Red),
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

    #[test]
    fn rules_for_no_mask_and_no_coat_load_and_fire_their_command() {
        const RULES: &str = r#"
            [[rules]]
            name = "no_mask_red"
            class = "no_mask"
            zone_risk = "red"
            command = "emergency_stop"

            [[rules]]
            name = "no_coat_yellow"
            class = "no_coat"
            zone_risk = "yellow"
            command = "warning"
        "#;
        let engine = RuleEngine::from_toml_str(RULES).expect("reglas validas");

        let mut no_mask = TrackedEntity::new(1, EntityClass::NoMask);
        no_mask.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };
        assert_eq!(
            engine.evaluate(&no_mask, &zone(RiskLevel::Red)),
            Some(Command::EmergencyStop)
        );

        let mut no_coat = TrackedEntity::new(2, EntityClass::NoCoat);
        no_coat.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };
        assert_eq!(
            engine.evaluate(&no_coat, &zone(RiskLevel::Yellow)),
            Some(Command::Warning)
        );
    }

    const TEST_RULES_TOML: &str = r#"
        [[rules]]
        name = "no_helmet_rojo"
        class = "no_helmet"
        zone_risk = "red"
        command = "emergency_stop"
        enabled = true

        [[rules]]
        name = "helmet_rojo"
        class = "helmet"
        zone_risk = "red"
        command = "ninguno"
        enabled = true

        [[rules]]
        name = "person_amarillo"
        class = "person"
        zone_risk = "yellow"
        command = "warning"
        enabled = true
    "#;

    fn zone(risk: RiskLevel) -> RiskZone {
        zone_with_id(1, risk)
    }

    fn zone_with_id(id: u32, risk: RiskLevel) -> RiskZone {
        RiskZone {
            id,
            name: "zona_test".to_string(),
            views: vec![common::config::ZoneView {
                camera_id: "cam_test".to_string(),
                polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            }],
            risk,
            dwell_time_ms: 500,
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

        let command = engine.evaluate(&entity, &zone(RiskLevel::Red));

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

        let command = engine.evaluate(&entity, &zone(RiskLevel::Yellow));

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

        let command = engine.evaluate(&entity, &zone(RiskLevel::Red));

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

        let command = engine.evaluate(&entity, &zone(RiskLevel::Red));

        assert_eq!(command, None);
    }

    #[test]
    fn matching_rule_is_interlocked_by_fsm_state_not_bypassed() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");

        // La regla no_helmet+rojo matchea desde el frame 0, pero la FSM
        // recien instanciada esta en Safe: el interlock debe bloquear el
        // EmergencyStop hasta que la histeresis realmente escale.
        let entity_safe = TrackedEntity::new(1, EntityClass::NoHelmet);
        assert_eq!(engine.evaluate(&entity_safe, &zone(RiskLevel::Red)), None);

        // Tampoco alcanza con estar en Critical (rojo, pero critical_timeout_ms
        // todavia no se agoto): el freno solo se autoriza en EmergencyStop.
        let mut entity_critical = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity_critical.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 1,
        };
        assert_eq!(
            engine.evaluate(&entity_critical, &zone(RiskLevel::Red)),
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

        let command = engine.evaluate(&entity, &zone(RiskLevel::Yellow));

        assert_eq!(command, None);
    }

    #[test]
    fn inactive_rule_never_authorizes_a_command_even_if_fsm_matured() {
        const RULES_WITH_INACTIVE: &str = r#"
            [[rules]]
            name = "no_helmet_rojo"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
            enabled = false
        "#;
        let engine = RuleEngine::from_toml_str(RULES_WITH_INACTIVE).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(RiskLevel::Red));

        assert_eq!(
            command, None,
            "una regla desactivada nunca debe autorizar un comando, aunque la FSM ya haya madurado"
        );
    }

    #[test]
    fn rule_without_enabled_field_defaults_to_enabled() {
        const RULES_WITHOUT_ACTIVA_FIELD: &str = r#"
            [[rules]]
            name = "no_helmet_rojo"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
        "#;
        let engine = RuleEngine::from_toml_str(RULES_WITHOUT_ACTIVA_FIELD).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoHelmet);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };

        let command = engine.evaluate(&entity, &zone(RiskLevel::Red));

        assert_eq!(
            command,
            Some(Command::EmergencyStop),
            "sin el campo 'enabled' en el TOML, la regla debe comportarse como activa (default true)"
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

        assert_eq!(engine.evaluate(&entity, &zone(RiskLevel::Red)), None);
    }

    #[test]
    fn rejects_a_rules_key_that_is_not_an_array() {
        assert!(RuleEngine::from_toml_str("rules = 42").is_err());
    }

    // --- Alcance por zona (VORTEX-23) ---

    /// La regla generica de casco en rojo, mas una excepcion apuntada a la
    /// zona 7: mismo color, distinta obligacion.
    const RULES_WITH_ZONE_EXCEPTION: &str = r#"
        [[rules]]
        name = "no_helmet_red_emergency"
        class = "no_helmet"
        zone_risk = "red"
        command = "emergency_stop"

        [[rules]]
        name = "no_helmet_hallway_exempt"
        class = "no_helmet"
        zone_id = 7
        command = "none"
    "#;

    fn matured_entity(class: EntityClass) -> TrackedEntity {
        let mut entity = TrackedEntity::new(1, class);
        entity.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };
        entity
    }

    #[test]
    fn a_zone_scoped_exception_silences_the_generic_rule_only_in_that_zone() {
        // El bug que motivo VORTEX-23: una zona roja donde el casco no era
        // obligatorio disparaba igual, porque la regla solo miraba el color.
        let engine = RuleEngine::from_toml_str(RULES_WITH_ZONE_EXCEPTION).expect("valid rules");
        let entity = matured_entity(EntityClass::NoHelmet);

        assert_eq!(
            engine.evaluate(&entity, &zone_with_id(1, RiskLevel::Red)),
            Some(Command::EmergencyStop),
            "en la zona sin excepcion la regla generica debe seguir frenando"
        );
        assert_eq!(
            engine.evaluate(&entity, &zone_with_id(7, RiskLevel::Red)),
            None,
            "la zona exenta no debe disparar aunque sea roja y la FSM haya madurado"
        );
    }

    #[test]
    fn the_more_specific_rule_wins_regardless_of_its_position_in_the_file() {
        // La especificidad no puede depender del orden en que el operador
        // agrego las reglas al archivo: con la excepcion escrita DESPUES de
        // la generica el resultado tiene que ser el mismo.
        const EXCEPTION_FIRST: &str = r#"
            [[rules]]
            name = "no_helmet_hallway_exempt"
            class = "no_helmet"
            zone_id = 7
            command = "none"

            [[rules]]
            name = "no_helmet_red_emergency"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
        "#;

        let entity = matured_entity(EntityClass::NoHelmet);
        let hallway = zone_with_id(7, RiskLevel::Red);

        for toml_str in [RULES_WITH_ZONE_EXCEPTION, EXCEPTION_FIRST] {
            let engine = RuleEngine::from_toml_str(toml_str).expect("valid rules");
            assert_eq!(engine.evaluate(&entity, &hallway), None);
        }
    }

    #[test]
    fn a_zone_scoped_rule_can_add_an_action_where_no_generic_rule_exists() {
        const ONLY_ONE_ZONE: &str = r#"
            [[rules]]
            name = "person_near_press"
            class = "person"
            zone_id = 3
            command = "warning"
        "#;
        let engine = RuleEngine::from_toml_str(ONLY_ONE_ZONE).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 3,
        };

        assert_eq!(
            engine.evaluate(&entity, &zone_with_id(3, RiskLevel::Green)),
            Some(Command::Warning),
            "una regla por zona vale por si misma, sin depender del color"
        );
        assert_eq!(
            engine.evaluate(&entity, &zone_with_id(4, RiskLevel::Green)),
            None,
            "y no debe alcanzar a ninguna otra zona"
        );
    }

    #[test]
    fn a_rule_without_zone_risk_applies_to_any_color() {
        const NO_SCOPE: &str = r#"
            [[rules]]
            name = "no_vest_anywhere"
            class = "no_vest"
            command = "warning"
        "#;
        let engine = RuleEngine::from_toml_str(NO_SCOPE).expect("valid rules");
        let mut entity = TrackedEntity::new(1, EntityClass::NoVest);
        entity.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };

        for risk in [RiskLevel::Green, RiskLevel::Yellow, RiskLevel::Red] {
            assert_eq!(
                engine.evaluate(&entity, &zone(risk)),
                Some(Command::Warning)
            );
        }
    }

    #[test]
    fn a_misspelled_zone_risk_is_rejected_instead_of_becoming_a_wildcard() {
        // Si un typo se leyera como "campo ausente", la regla pasaria de
        // aplicar a las zonas rojas a aplicar a TODA la planta. Debe fallar.
        const TYPO: &str = r#"
            [[rules]]
            name = "no_helmet_rojo"
            class = "no_helmet"
            zone_risk = "rojo"
            command = "emergency_stop"
        "#;
        assert!(RuleEngine::from_toml_str(TYPO).is_err());
    }

    #[test]
    fn rejects_a_zone_id_that_is_not_a_valid_u32() {
        const AS_STRING: &str = r#"
            [[rules]]
            name = "mal_tipada"
            class = "no_helmet"
            zone_id = "7"
            command = "emergency_stop"
        "#;
        const NEGATIVE: &str = r#"
            [[rules]]
            name = "negativa"
            class = "no_helmet"
            zone_id = -1
            command = "emergency_stop"
        "#;
        assert!(RuleEngine::from_toml_str(AS_STRING).is_err());
        assert!(RuleEngine::from_toml_str(NEGATIVE).is_err());
    }

    #[test]
    fn a_disabled_specific_rule_falls_back_to_the_generic_one() {
        // Desactivar la excepcion desde el dashboard debe devolver la zona al
        // comportamiento generico de su color, no dejarla sin regla.
        const DISABLED_EXCEPTION: &str = r#"
            [[rules]]
            name = "no_helmet_red_emergency"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"

            [[rules]]
            name = "no_helmet_hallway_exempt"
            class = "no_helmet"
            zone_id = 7
            command = "none"
            enabled = false
        "#;
        let engine = RuleEngine::from_toml_str(DISABLED_EXCEPTION).expect("valid rules");
        let entity = matured_entity(EntityClass::NoHelmet);

        assert_eq!(
            engine.evaluate(&entity, &zone_with_id(7, RiskLevel::Red)),
            Some(Command::EmergencyStop)
        );
    }

    // --- Nombre de la regla en la decision (VORTEX-30) ---

    #[test]
    fn evaluate_with_rule_reports_the_winning_rule_not_the_first_in_the_file() {
        // Las dos matchean y las dos tienen comando. El nombre es el de la
        // ganadora por especificidad (zone_id) aunque este despues en el
        // archivo; reportar la primera que matchea atribuiria la alerta a una
        // regla que perdio.
        const COLOR_THEN_ZONE: &str = r#"
            [[rules]]
            name = "no_helmet_red_emergency"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"

            [[rules]]
            name = "no_helmet_press_warning"
            class = "no_helmet"
            zone_id = 7
            command = "warning"
        "#;
        let engine = RuleEngine::from_toml_str(COLOR_THEN_ZONE).expect("valid rules");
        let entity = matured_entity(EntityClass::NoHelmet);

        assert_eq!(
            engine.evaluate_with_rule(&entity, &zone_with_id(7, RiskLevel::Red)),
            Some(Decision {
                command: Command::Warning,
                rule: "no_helmet_press_warning",
            })
        );
        assert_eq!(
            engine.evaluate_with_rule(&entity, &zone_with_id(1, RiskLevel::Red)),
            Some(Decision {
                command: Command::EmergencyStop,
                rule: "no_helmet_red_emergency",
            }),
            "en otra zona roja solo matchea la regla por color"
        );
    }

    #[test]
    fn on_a_specificity_tie_the_first_rule_in_the_file_wins() {
        // Dos reglas por color, misma especificidad, comandos distintos. Gana
        // la primera del archivo (ADR-08) y su nombre es el que se firma; con
        // el desempate invertido, el log atribuiria la alerta a la segunda.
        const TIE: &str = r#"
            [[rules]]
            name = "no_helmet_red_first"
            class = "no_helmet"
            zone_risk = "red"
            command = "warning"

            [[rules]]
            name = "no_helmet_red_second"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
        "#;
        let engine = RuleEngine::from_toml_str(TIE).expect("valid rules");
        let entity = matured_entity(EntityClass::NoHelmet);

        assert_eq!(
            engine.evaluate_with_rule(&entity, &zone(RiskLevel::Red)),
            Some(Decision {
                command: Command::Warning,
                rule: "no_helmet_red_first",
            })
        );
    }

    #[test]
    fn a_rule_without_name_loads_and_is_reported_as_unnamed() {
        const NO_NAME: &str = r#"
            [[rules]]
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
        "#;
        let engine = RuleEngine::from_toml_str(NO_NAME).expect("una regla sin name debe cargar");
        let entity = matured_entity(EntityClass::NoHelmet);

        let decision = engine
            .evaluate_with_rule(&entity, &zone(RiskLevel::Red))
            .expect("la regla dispara");
        assert_eq!(decision.rule, "sin_nombre");
        assert_eq!(decision.rule, UNNAMED_RULE);
    }

    #[test]
    fn rejects_a_name_that_is_not_a_string() {
        const NAME_AS_NUMBER: &str = r#"
            [[rules]]
            name = 5
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
        "#;
        assert!(RuleEngine::from_toml_str(NAME_AS_NUMBER).is_err());
    }

    #[test]
    fn evaluate_with_rule_respects_the_fsm_interlock_like_evaluate() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("valid rules");
        let entity_safe = TrackedEntity::new(1, EntityClass::NoHelmet);

        assert_eq!(
            engine.evaluate_with_rule(&entity_safe, &zone(RiskLevel::Red)),
            None
        );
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

    #[test]
    fn evaluating_another_class_uses_that_class_rules_and_the_entity_state() {
        let engine = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("reglas validas");
        let mut person = TrackedEntity::new(1, EntityClass::Person);
        person.state = RiskState::EmergencyStop {
            zone_id: 1,
            triggered_at_ms: 1000,
        };
        let red = zone(RiskLevel::Red);

        // La entidad es `person`, pero se pide la regla de `no_helmet`.
        let decision = engine
            .evaluate_class_with_rule(&person, EntityClass::NoHelmet, &red)
            .expect("la regla de no_helmet autoriza");
        assert_eq!(decision.command, Command::EmergencyStop);
        assert_eq!(decision.rule, "no_helmet_rojo");

        // `evaluate_with_rule` sigue usando la clase de la entidad.
        assert!(engine.evaluate_with_rule(&person, &red).is_none());
        assert!(engine.evaluate(&person, &red).is_none());

        // El estado de la FSM sigue mandando sobre el CUANDO.
        person.state = RiskState::Safe;
        assert!(
            engine
                .evaluate_class_with_rule(&person, EntityClass::NoHelmet, &red)
                .is_none()
        );
    }
}
