//! Tests E2E del pipeline completo (homografia -> R-Tree -> SAT -> FSM ->
//! reglas), consumiendo la libreria `vortex` externamente, sin sockets
//! ZeroMQ reales.

use std::collections::HashMap;
use std::sync::RwLock;

use common::homography::{Matrix3, compute};

use common::detection::{Detection, Frame};

use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::states::{RiskState, TrackedEntity};
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::rtree::ZonesByCamera;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::{
    self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS, EXIT_GRACE_MS,
    EntityKey, STALE_ENTITY_TIMEOUT_MS,
};
use vortex::rules::engine::RuleEngine;

const TEST_ZONES_TOML: &str = r#"
    [[zones]]
    id = 1
    name = "zona_test_rojo"
    risk = "red"
    dwell_time_ms = 500

    [[zones.views]]
    camera_id = "cam_test"
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]

    [[zones.views]]
    camera_id = "cam_industrial_01"
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]

    [[zones.views]]
    camera_id = "cam_industrial_02"
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

const TEST_CAMERAS: [&str; 3] = ["cam_test", "cam_industrial_01", "cam_industrial_02"];

fn test_cameras() -> Vec<String> {
    TEST_CAMERAS.iter().map(|c| c.to_string()).collect()
}

/// La clave de una entidad en el motor: `(camera_id, track_id)`.
fn key(camera_id: &str, track_id: u64) -> EntityKey {
    (camera_id.to_string(), track_id)
}

const TEST_RULES_TOML: &str = r#"
    [[rules]]
    name = "no_helmet_red_test"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "helmet_red_test"
    class = "helmet"
    zone_risk = "red"
    command = "ninguno"
"#;

fn test_shared_config() -> SharedConfig {
    shared_config_with_rules(TEST_RULES_TOML)
}

fn shared_config_with_rules(rules_toml: &str) -> SharedConfig {
    let cameras = test_cameras();
    let zones = load_zones_from_toml_str(TEST_ZONES_TOML, &cameras).expect("zonas de test validas");
    let rules = RuleEngine::from_toml_str(rules_toml).expect("reglas de test validas");
    SharedConfig {
        rules: RwLock::new(rules),
        zones: RwLock::new(ZonesByCamera::nuevo(&zones, &cameras)),
    }
}

fn test_homography() -> Matrix3 {
    compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
        .expect("calibracion de test valida")
}

/// bbox centrado en el mundo en (~4.95m, ~2.60m), dentro de la zona roja de
/// test ((2,1)-(6,3.5)) y de la zona de riesgo simulada por
/// `tools/vision-mock` (X:700-1200, Y:250-750 px).
fn frame_with_detection(
    frame_id: u64,
    timestamp_ms: u64,
    class_name: &str,
    track_id: u64,
) -> Frame {
    Frame {
        frame_id,
        timestamp_ms,
        camera_id: "cam_test".to_string(),
        frame_width: 1920,
        frame_height: 1080,
        detections: vec![Detection {
            track_id,
            class_id: 1,
            class_name: class_name.to_string(),
            confidence: 0.9,
            bbox: [910.0, 300.0, 990.0, 500.0],
        }],
    }
}

fn frame_without_detections(frame_id: u64, timestamp_ms: u64) -> Frame {
    Frame {
        frame_id,
        timestamp_ms,
        camera_id: "cam_test".to_string(),
        frame_width: 1920,
        frame_height: 1080,
        detections: vec![],
    }
}

#[test]
fn intruder_without_helmet_triggers_emergency_stop_end_to_end() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    let mut emergency_stop_emitted = false;
    // 20 frames a ~33ms (30fps) = ~660ms: suficiente para superar
    // CRITICAL_TIMEOUT_MS (500ms) desde que entra a la zona roja.
    for frame_id in 0..20u64 {
        let frame = frame_with_detection(frame_id, frame_id * 33, "no_helmet", 1);
        let events = pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
            &mut incidents,
        );
        if events
            .evidence_events
            .iter()
            .any(|e| e.contains("emergency_stop"))
        {
            emergency_stop_emitted = true;
        }
    }

    assert!(
        emergency_stop_emitted,
        "se esperaba un EmergencyStop cuando la persona sin casco permanece en la zona roja"
    );
}

/// Corre el escenario del intruso sin casco (20 frames quieto en la zona
/// roja) y devuelve el `incident_opened` de `emergency_stop`, ya parseado.
fn first_emergency_stop_event(shared: &SharedConfig, camera_id: &str) -> serde_json::Value {
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    for frame_id in 0..20u64 {
        let mut frame = frame_with_detection(frame_id, frame_id * 33, "no_helmet", 1);
        frame.camera_id = camera_id.to_string();
        let result = pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            shared,
            &hysteresis_rules,
            &mut incidents,
        );
        for raw in &result.evidence_events {
            let event: serde_json::Value =
                serde_json::from_str(raw).expect("el evento de alerta debe ser JSON valido");
            if event["command"] == "emergency_stop" {
                return event;
            }
        }
    }
    panic!("el escenario del intruso no produjo ningun emergency_stop");
}

// --- Ciclo de vida de los incidentes (VORTEX-44, ADR-14 seccion 4 bis) ---

/// Estado del motor entre cuadros: lo que `main.rs` mantiene vivo en su loop.
struct Motor {
    shared: SharedConfig,
    homography: Matrix3,
    hysteresis_rules: HysteresisRules,
    entities: HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: HashMap<EntityKey, u64>,
    incidents: IncidentTracker,
}

impl Motor {
    fn new(shared: SharedConfig) -> Self {
        Self {
            shared,
            homography: test_homography(),
            hysteresis_rules: HysteresisRules {
                critical_timeout_ms: CRITICAL_TIMEOUT_MS,
                exit_grace_ms: EXIT_GRACE_MS,
            },
            entities: HashMap::new(),
            last_seen_ms: HashMap::new(),
            incidents: IncidentTracker::new(),
        }
    }

    /// Procesa un cuadro y devuelve sus mensajes de evidencia, ya parseados.
    fn step(&mut self, frame: &Frame) -> Vec<serde_json::Value> {
        pipeline::process_frame(
            frame,
            &self.homography,
            &mut self.entities,
            &mut self.last_seen_ms,
            &self.shared,
            &self.hysteresis_rules,
            &mut self.incidents,
        )
        .evidence_events
        .iter()
        .map(|raw| serde_json::from_str(raw).expect("el mensaje de evidencia debe ser JSON valido"))
        .collect()
    }

    /// Procesa varios cuadros y junta todos sus mensajes de evidencia.
    fn run(&mut self, frames: impl IntoIterator<Item = Frame>) -> Vec<serde_json::Value> {
        frames
            .into_iter()
            .flat_map(|frame| self.step(&frame))
            .collect()
    }
}

/// La persona sin casco, quieta dentro de la zona roja de test.
fn inside(frame_id: u64, timestamp_ms: u64) -> Frame {
    frame_with_detection(frame_id, timestamp_ms, "no_helmet", 1)
}

/// La misma persona, todavia rastreada pero fuera de la zona: el bbox cae en
/// x = 0,5 a 0,9 m del piso, y la zona empieza en x = 2 m.
fn outside(frame_id: u64, timestamp_ms: u64) -> Frame {
    let mut frame = inside(frame_id, timestamp_ms);
    frame.detections[0].bbox = [100.0, 300.0, 180.0, 500.0];
    frame
}

/// 150 cuadros a 33 ms dentro de la zona roja. Devuelve los mensajes y la
/// hora del ultimo cuadro, que es la de la ultima autorizacion: la FSM queda
/// enclavada en `EmergencyStop` y autoriza en cada cuadro desde que llega.
fn hold_inside_for_150_frames(motor: &mut Motor) -> (Vec<serde_json::Value>, u64) {
    let events = motor.run((0..150u64).map(|i| inside(i, i * 33)));
    (events, 149 * 33)
}

fn of_type<'a>(events: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
    events.iter().filter(|e| e["type"] == kind).collect()
}

#[test]
fn holding_150_frames_in_the_zone_opens_exactly_one_incident() {
    let mut motor = Motor::new(test_shared_config());
    let events = motor.run((0..150u64).map(|i| {
        let mut frame = inside(i, i * 33);
        frame.camera_id = "cam_industrial_01".to_string();
        frame
    }));

    let opened = of_type(&events, "incident_opened");
    assert_eq!(
        opened.len(),
        1,
        "150 autorizaciones seguidas son un solo incidente: {events:?}"
    );
    assert!(of_type(&events, "incident_closed").is_empty());

    let event = opened[0];
    let mut keys: Vec<&str> = event
        .as_object()
        .expect("objeto")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "camera_id",
            "class",
            "command",
            "incident_id",
            "rule",
            "timestamp_ms",
            "track_id",
            "type",
            "violations",
            "zone",
            "zone_id"
        ]
    );
    // Una falta suelta (sin persona) es su propia falta (ADR-16).
    assert_eq!(event["violations"], serde_json::json!(["no_helmet"]));
    assert_eq!(event["track_id"], 1);
    assert_eq!(event["zone_id"], 1);
    assert_eq!(event["camera_id"], "cam_industrial_01");
    assert_eq!(event["class"], "no_helmet");
    assert_eq!(event["rule"], "no_helmet_red_test");
    assert_eq!(event["command"], "emergency_stop");
    assert!(event["timestamp_ms"].is_u64());
    assert!(event["incident_id"].is_string());
}

#[test]
fn leaving_the_zone_closes_the_incident_2001_ms_after_the_last_authorization() {
    let mut motor = Motor::new(test_shared_config());
    let (events, last_auth) = hold_inside_for_150_frames(&mut motor);
    let incident_id = of_type(&events, "incident_opened")[0]["incident_id"].clone();

    // Sigue rastreada, fuera de la zona, un cuadro cada 100 ms hasta 1,9 s.
    let mut frame_id = 150;
    let mut later = Vec::new();
    for offset in (100..=1900).step_by(100) {
        later.extend(motor.step(&outside(frame_id, last_auth + offset)));
        frame_id += 1;
    }
    later.extend(motor.step(&outside(frame_id, last_auth + STALE_ENTITY_TIMEOUT_MS)));
    assert!(
        later.is_empty(),
        "a los 2000 ms todavia no cierra: {later:?}"
    );

    let closing = motor.step(&outside(
        frame_id + 1,
        last_auth + STALE_ENTITY_TIMEOUT_MS + 1,
    ));
    assert_eq!(
        closing.len(),
        1,
        "a los 2001 ms sale un solo cierre: {closing:?}"
    );
    assert_eq!(closing[0]["type"], "incident_closed");
    assert_eq!(closing[0]["incident_id"], incident_id);
    assert_eq!(closing[0]["reason"], "left_zone");
    assert_eq!(
        closing[0]["timestamp_ms"], last_auth,
        "la hora es la de la ultima autorizacion"
    );
}

#[test]
fn an_entity_that_stops_being_seen_closes_with_entity_lost() {
    let mut motor = Motor::new(test_shared_config());
    let (events, last_auth) = hold_inside_for_150_frames(&mut motor);
    let incident_id = of_type(&events, "incident_opened")[0]["incident_id"].clone();

    // La camara sigue mandando cuadros, pero ya no ve a nadie.
    let later =
        motor.run((1..=25u64).map(|i| frame_without_detections(150 + i, last_auth + i * 100)));

    let closed = of_type(&later, "incident_closed");
    assert_eq!(closed.len(), 1, "{later:?}");
    assert_eq!(closed[0]["incident_id"], incident_id);
    assert_eq!(closed[0]["reason"], "entity_lost");
    assert_eq!(closed[0]["timestamp_ms"], last_auth);
    assert!(
        !motor.entities.contains_key(&key("cam_test", 1)),
        "el barrido de rancias ya la borro"
    );
}

#[test]
fn returning_before_2_s_keeps_the_incident_and_returning_after_opens_another() {
    let mut motor = Motor::new(test_shared_config());
    let (events, last_auth) = hold_inside_for_150_frames(&mut motor);
    let first_id = of_type(&events, "incident_opened")[0]["incident_id"].clone();

    // Sale 1,5 s y vuelve: la FSM sigue enclavada, asi que autoriza al
    // instante, dentro de los 2 s. Ni apertura ni cierre nuevos.
    let mut ts = last_auth;
    let mut frame_id = 150;
    let mut frames = Vec::new();
    for _ in 0..15 {
        ts += 100;
        frames.push(outside(frame_id, ts));
        frame_id += 1;
    }
    for _ in 0..10 {
        ts += 100;
        frames.push(inside(frame_id, ts));
        frame_id += 1;
    }
    let back_in_time = motor.run(frames);
    assert!(
        back_in_time.is_empty(),
        "volver antes de 2 s es el mismo incidente: {back_in_time:?}"
    );
    let second_last_auth = ts;

    // Sale de nuevo hasta que el incidente cierra.
    let mut frames = Vec::new();
    for _ in 0..21 {
        ts += 100;
        frames.push(outside(frame_id, ts));
        frame_id += 1;
    }
    let leaving = motor.run(frames);
    let closed = of_type(&leaving, "incident_closed");
    assert_eq!(closed.len(), 1, "{leaving:?}");
    assert_eq!(closed[0]["incident_id"], first_id);
    assert_eq!(closed[0]["timestamp_ms"], second_last_auth);

    // Vuelve despues del cierre: otro incidente, con otro id.
    let returning = motor.step(&inside(frame_id, ts + 100));
    let reopened = of_type(&returning, "incident_opened");
    assert_eq!(reopened.len(), 1, "{returning:?}");
    assert_ne!(reopened[0]["incident_id"], first_id);
}

#[test]
fn when_the_winning_rule_changes_a_new_incident_opens_and_the_old_one_closes() {
    const COLOR_AND_ZONE: &str = r#"
        [[rules]]
        name = "no_helmet_red_test"
        class = "no_helmet"
        zone_risk = "red"
        command = "emergency_stop"

        [[rules]]
        name = "no_helmet_zone_1_test"
        class = "no_helmet"
        zone_id = 1
        command = "emergency_stop"
    "#;
    let mut motor = Motor::new(shared_config_with_rules(COLOR_AND_ZONE));
    let (events, last_auth) = hold_inside_for_150_frames(&mut motor);

    let opened = of_type(&events, "incident_opened");
    assert_eq!(
        opened.len(),
        1,
        "dos reglas que matchean son un solo incidente: {events:?}"
    );
    assert_eq!(
        opened[0]["rule"], "no_helmet_zone_1_test",
        "con la regla ganadora (ADR-08)"
    );
    let old_id = opened[0]["incident_id"].clone();

    // Recarga de rules.toml sin la regla por zona: gana la de color.
    *motor.shared.rules.write().expect("lock de reglas") =
        RuleEngine::from_toml_str(TEST_RULES_TOML).expect("reglas validas");

    let after_reload = motor.run((1..=21u64).map(|i| inside(150 + i, last_auth + i * 100)));

    let reopened = of_type(&after_reload, "incident_opened");
    assert_eq!(reopened.len(), 1, "{after_reload:?}");
    assert_eq!(reopened[0]["rule"], "no_helmet_red_test");
    assert_ne!(reopened[0]["incident_id"], old_id);

    let closed = of_type(&after_reload, "incident_closed");
    assert_eq!(
        closed.len(),
        1,
        "solo cierra el incidente de la regla vieja: {after_reload:?}"
    );
    assert_eq!(closed[0]["incident_id"], old_id);
    assert_eq!(closed[0]["reason"], "left_zone");
    assert_eq!(closed[0]["timestamp_ms"], last_auth);
}

#[test]
fn an_alert_from_a_rule_without_name_is_tagged_as_unnamed() {
    const UNNAMED: &str = r#"
        [[rules]]
        class = "no_helmet"
        zone_risk = "red"
        command = "emergency_stop"
    "#;
    let shared = shared_config_with_rules(UNNAMED);
    let event = first_emergency_stop_event(&shared, "cam_test");

    assert_eq!(event["rule"], "sin_nombre");
}

/// El nombre de la regla es texto libre del operador: con comillas y barra
/// invertida el evento tiene que seguir siendo JSON valido y el nombre tiene
/// que llegar intacto.
#[test]
fn a_rule_name_with_quotes_and_backslash_produces_a_valid_event() {
    const TRICKY_NAME: &str = r#"
        [[rules]]
        name = "a\"b\\c"
        class = "no_helmet"
        zone_risk = "red"
        command = "emergency_stop"
    "#;
    let shared = shared_config_with_rules(TRICKY_NAME);
    let event = first_emergency_stop_event(&shared, "cam_test");

    assert_eq!(event["rule"], r#"a"b\c"#);
}

#[test]
fn compliant_worker_with_helmet_never_triggers_a_command() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    let mut any_event = false;
    for frame_id in 0..20u64 {
        let frame = frame_with_detection(frame_id, frame_id * 33, "helmet", 1);
        let events = pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
            &mut incidents,
        );
        if !events.evidence_events.is_empty() {
            any_event = true;
        }
    }

    assert!(
        !any_event,
        "un trabajador con casco no debe disparar ningun comando (regla 'helmet'+'rojo' = ninguno)"
    );
}

#[test]
fn stale_entity_is_removed_after_2_seconds_of_silence() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    pipeline::process_frame(
        &frame_with_detection(0, 0, "no_helmet", 1),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );
    assert!(entities.contains_key(&key("cam_test", 1)));

    // Otra entidad (track_id distinto) llega 2.5s despues, dandole al motor
    // un "ahora" mas alla del timeout de inactividad. La entidad 1 no vuelve
    // a aparecer en ningun frame intermedio.
    pipeline::process_frame(
        &frame_with_detection(1, 2500, "no_helmet", 2),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );

    assert!(
        !entities.contains_key(&key("cam_test", 1)),
        "la entidad 1 deberia haberse limpiado tras 2s de inactividad"
    );
    assert!(entities.contains_key(&key("cam_test", 2)));
}

#[test]
fn an_absent_entity_de_escalates_once_it_exceeds_the_grace_but_not_before() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    // Frame 0: la entidad entra a la zona roja -> Critical.
    pipeline::process_frame(
        &frame_with_detection(0, 0, "no_helmet", 1),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );
    assert!(matches!(
        entities.get(&key("cam_test", 1)).map(|e| e.state),
        Some(RiskState::Critical { .. })
    ));

    // Frame 1, a 33 ms: la deteccion falta UN frame. Dentro de la gracia de
    // ausencia no se des-escala, porque ese hueco es indistinguible del
    // frame de otra camara que no ve a esta entidad.
    pipeline::process_frame(
        &frame_without_detections(1, 33),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );

    assert!(
        entities.contains_key(&key("cam_test", 1)),
        "la entidad no deberia haberse eliminado todavia (no pasaron los 2s de limpieza)"
    );
    assert!(
        matches!(
            entities.get(&key("cam_test", 1)).map(|e| e.state),
            Some(RiskState::Critical { .. })
        ),
        "una ausencia de 33 ms esta dentro de la gracia: no corresponde des-escalar"
    );

    // Frame 2, a 400 ms sin verse: ahora si dejo de verse de verdad. El
    // reloj de la FSM no se congela — re-evalua con zone=None y baja.
    pipeline::process_frame(
        &frame_without_detections(2, 400),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );

    assert!(
        !matches!(
            entities.get(&key("cam_test", 1)).map(|e| e.state),
            Some(RiskState::Critical { .. })
        ),
        "pasada la gracia el estado debe re-evaluarse, no quedar congelado en Critical"
    );
}

/// Cada mensaje de frame declara su camara. Es lo que permite que el
/// dashboard separe las detecciones por cuadro en vez de amontonarlas.
#[test]
fn frame_messages_from_two_cameras_carry_their_own_camera_id() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    let mut origenes = Vec::new();
    for (track_id, camera_id) in [(1, "cam_industrial_01"), (2, "cam_industrial_02")] {
        let mut frame = frame_with_detection(0, 0, "no_helmet", track_id);
        frame.camera_id = camera_id.to_string();
        let resultado = pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
            &mut incidents,
        );
        let mensaje: serde_json::Value =
            serde_json::from_str(&resultado.frame_message).expect("JSON valido");
        origenes.push(mensaje["camera_id"].as_str().unwrap_or("").to_string());
    }

    assert_eq!(origenes, vec!["cam_industrial_01", "cam_industrial_02"]);
}

/// La regresion de multicamara: medido en vivo, con dos camaras el motor
/// daba cero alertas en cinco minutos, y apagando una aparecian 461 en
/// veinticinco segundos. La causa era tratar "no vino en este cuadro" como
/// "salio de la zona": los cuadros de una camara des-escalaban a las
/// entidades que solo veia la otra, y ningun reloj de histeresis maduraba.
///
/// Con incidentes, lo mismo aplica al cierre: los cuadros de la camara 2, que
/// no ve a la entidad, no pueden cerrar el incidente que abrio la camara 1.
#[test]
fn interleaved_frames_from_two_cameras_do_not_reset_each_others_entities() {
    let mut motor = Motor::new(test_shared_config());

    // Dos camaras alternandose cada 50 ms durante 4 s, el doble del tiempo de
    // cierre. Solo la camara 1 ve a la entidad; la camara 2 manda cuadros
    // vacios, que es lo que pasa antes de que SENTINEL fusione.
    let frames = (0..80u64).map(|paso| {
        if paso % 2 == 0 {
            let mut frame = inside(paso, paso * 50);
            frame.camera_id = "cam_industrial_01".to_string();
            frame
        } else {
            let mut frame = frame_without_detections(paso, paso * 50);
            frame.camera_id = "cam_industrial_02".to_string();
            frame
        }
    });
    let events = motor.run(frames);

    assert!(
        matches!(
            motor
                .entities
                .get(&key("cam_industrial_01", 1))
                .map(|e| e.state),
            Some(RiskState::EmergencyStop { .. })
        ),
        "la entidad de la camara 1 debe madurar hasta EmergencyStop pese a los cuadros \
         intercalados de la camara 2; quedo en {:?}",
        motor
            .entities
            .get(&key("cam_industrial_01", 1))
            .map(|e| e.state)
    );
    assert_eq!(of_type(&events, "incident_opened").len(), 1, "{events:?}");
    assert!(
        of_type(&events, "incident_closed").is_empty(),
        "los cuadros de la camara 2 no cierran el incidente de la camara 1: {events:?}"
    );
}

#[test]
fn frame_message_is_published_even_without_alerts_with_normalized_bbox_and_epp() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    // Una persona en zona roja sin regla de `person` no dispara ninguna
    // alerta, pero el mensaje de frame debe publicarse de todas formas.
    let frame = frame_with_detection(0, 0, "person", 1);
    let result = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );

    assert!(
        result.evidence_events.is_empty(),
        "person en zona roja no deberia disparar alertas"
    );

    let mensaje: serde_json::Value =
        serde_json::from_str(&result.frame_message).expect("frame_message debe ser JSON valido");

    assert_eq!(mensaje["type"], "frame");
    assert_eq!(mensaje["ts"], 0);
    // Sin esto el dashboard no sabe sobre que imagen dibujar las cajas, y con
    // varias camaras pinta las detecciones de todas sobre una sola.
    assert_eq!(mensaje["camera_id"], "cam_test");

    let tracks = mensaje["tracks"]
        .as_array()
        .expect("tracks debe ser un array");
    assert_eq!(tracks.len(), 1);

    let track = &tracks[0];
    assert_eq!(track["id"], 1);
    // La FSM escala por ZONA, no por clase (ver fsm::transitions): entrar
    // directo a una zona roja desde Safe escala a "critical" sin importar
    // si la entidad lleva casco. Es la regla de reglas::engine (no la FSM)
    // la que filtra por clase y decide no disparar ningun comando para
    // "person"+"rojo".
    assert_eq!(track["state"], "critical");
    assert_eq!(track["epp"]["person"], true); // detection.bbox cae dentro de la zona roja de test
    // ADR-16: una caja por entidad, con su clase y, la persona, su `ppe` con
    // las cuatro prendas siempre (ninguna se vio: `unknown`).
    assert_eq!(track["class"], "person");
    assert_eq!(
        track["ppe"],
        serde_json::json!({
            "helmet": "unknown",
            "vest": "unknown",
            "mask": "unknown",
            "coat": "unknown"
        })
    );

    // bbox = [910,300,990,500] px sobre un frame de 1920x1080 ->
    // x_norm=910/1920, y_norm=300/1080, w_norm=80/1920, h_norm=200/1080.
    let bbox = track["bbox"]
        .as_array()
        .expect("bbox debe ser un array de 4");
    assert_eq!(bbox.len(), 4);
    assert!((bbox[0].as_f64().unwrap() - 910.0 / 1920.0).abs() < 1e-9);
    assert!((bbox[1].as_f64().unwrap() - 300.0 / 1080.0).abs() < 1e-9);
    assert!((bbox[2].as_f64().unwrap() - 80.0 / 1920.0).abs() < 1e-9);
    assert!((bbox[3].as_f64().unwrap() - 200.0 / 1080.0).abs() < 1e-9);
}

#[test]
fn frame_message_reflects_emergency_stop_state_and_is_still_distinct_from_evidence_events() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    let mut last_result = None;
    for frame_id in 0..20u64 {
        let frame = frame_with_detection(frame_id, frame_id * 33, "no_helmet", 1);
        last_result = Some(pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
            &mut incidents,
        ));
    }

    let result = last_result.expect("al menos un frame procesado");
    let mensaje: serde_json::Value =
        serde_json::from_str(&result.frame_message).expect("frame_message debe ser JSON valido");

    assert_eq!(mensaje["tracks"][0]["state"], "emergency_stop");
    assert_eq!(mensaje["tracks"][0]["epp"]["no_helmet"], true);
}

#[test]
fn frame_message_bbox_stays_finite_even_with_corrupt_zero_dimensions() {
    // frame_width/frame_height = 0 (frame corrupto o pipeline Python mal
    // configurado) no debe producir una division por cero: f64::INFINITY
    // no es representable en JSON, y serde_json lo serializaria como
    // `null`, rompiendo el bbox en el frontend.
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();
    let mut incidents = IncidentTracker::new();

    let mut frame = frame_with_detection(0, 0, "person", 1);
    frame.frame_width = 0;
    frame.frame_height = 0;

    let result = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
        &mut incidents,
    );

    let mensaje: serde_json::Value =
        serde_json::from_str(&result.frame_message).expect("frame_message debe ser JSON valido");
    let bbox = mensaje["tracks"][0]["bbox"]
        .as_array()
        .expect("bbox debe ser un array");

    for valor in bbox {
        assert!(
            valor.is_number(),
            "bbox no debe convertirse en null (Infinity no serializable): {valor:?}"
        );
        assert!(
            valor.as_f64().expect("es numero").is_finite(),
            "bbox debe quedar finito aunque frame_width/height sean 0"
        );
    }
}

/// Zona con la MISMA geometria que `TEST_ZONES_TOML` pero degradada a
/// amarilla: sirve para probar que el enclavamiento tambien se suelta cuando
/// la zona sigue existiendo pero ya no es roja.
const TEST_ZONES_TOML_DEGRADADA_A_AMARILLA: &str = r#"
    [[zones]]
    id = 1
    name = "zona_test_rojo"
    risk = "yellow"
    dwell_time_ms = 500

    [[zones.views]]
    camera_id = "cam_test"
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

/// Corre `n` frames de 33ms con la entidad quieta dentro de la zona, a partir
/// de `desde_frame`, y devuelve el estado de la FSM al final.
fn run_frames(motor: &mut Motor, desde_frame: u64, n: u64) -> RiskState {
    for frame_id in desde_frame..desde_frame + n {
        motor.step(&inside(frame_id, frame_id * 33));
    }
    motor
        .entities
        .get(&key("cam_test", 1))
        .expect("la entidad sigue viva")
        .state
}

/// El bug: borrar la zona desde el dashboard dejaba a la entidad marcada como
/// en zona de riesgo para siempre. `EmergencyStop` es terminal y la FSM nunca
/// lo revisa, asi que con la persona quieta frente a la camara —sin salir del
/// frame los 2s que activan el barrido de entidades rancias— el estado quedaba
/// pegado aunque ya no quedara ni una sola zona configurada.
#[test]
fn deleting_the_zone_releases_an_entity_already_latched_in_emergency_stop() {
    let mut motor = Motor::new(test_shared_config());

    let state = run_frames(&mut motor, 0, 20);
    assert!(
        matches!(state, RiskState::EmergencyStop { .. }),
        "precondicion: la entidad debe quedar enclavada, estado={state:?}"
    );

    // El operador borra la zona (equivale al DELETE /zones/:id de PULSE mas el
    // hot-reload del watcher).
    *motor.shared.zones.write().expect("lock de zonas") =
        ZonesByCamera::nuevo(&[], &test_cameras());

    // La entidad NO se mueve: sigue detectada en el mismo lugar, frame a frame.
    let state = run_frames(&mut motor, 20, 5);
    assert_eq!(
        state,
        RiskState::Safe,
        "al borrar la zona que lo justificaba, el enclavamiento debe soltarse"
    );
}

/// Misma liberacion, pero cuando la zona sigue existiendo y solo se le baja el
/// nivel de riesgo: la premisa del enclave ("la zona 1 es roja") tambien murio.
#[test]
fn downgrading_the_zone_to_yellow_also_releases_the_latch() {
    let mut motor = Motor::new(test_shared_config());

    let state = run_frames(&mut motor, 0, 20);
    assert!(
        matches!(state, RiskState::EmergencyStop { .. }),
        "precondicion"
    );

    let zones = load_zones_from_toml_str(TEST_ZONES_TOML_DEGRADADA_A_AMARILLA, &test_cameras())
        .expect("zonas validas");
    *motor.shared.zones.write().expect("lock de zonas") =
        ZonesByCamera::nuevo(&zones, &test_cameras());

    // Se suelta el enclave y la FSM re-evalua desde Safe: como la entidad
    // sigue dentro de la (ahora) zona amarilla, arranca de nuevo en Approaching.
    let state = run_frames(&mut motor, 20, 2);
    assert!(
        matches!(state, RiskState::Approaching { .. }),
        "se esperaba re-evaluacion como zona amarilla, estado={state:?}"
    );
}

/// El contrapeso del test anterior: mientras la zona roja SIGA existiendo, el
/// enclavamiento no se toca. Que el operario salga caminando no rearma la
/// maquina — para eso `EmergencyStop` es terminal.
#[test]
fn latch_is_not_released_while_its_red_zone_still_exists() {
    let mut motor = Motor::new(test_shared_config());

    let state = run_frames(&mut motor, 0, 20);
    assert!(
        matches!(state, RiskState::EmergencyStop { .. }),
        "precondicion"
    );

    // La entidad deja de detectarse (salio de la zona), pero sin llegar a los
    // 2s que disparan la limpieza de entidades rancias.
    motor.run((20..40u64).map(|frame_id| frame_without_detections(frame_id, frame_id * 33)));

    assert!(
        matches!(
            motor
                .entities
                .get(&key("cam_test", 1))
                .expect("la entidad sigue viva")
                .state,
            RiskState::EmergencyStop { .. }
        ),
        "el paro de emergencia no debe rearmarse solo porque la entidad se fue"
    );
}
