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
use vortex::geometry::rtree::ZoneIndex;
use vortex::pipeline::{self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS};
use vortex::rules::engine::RuleEngine;

const TEST_ZONES_TOML: &str = r#"
    [[zones]]
    id = 1
    name = "zona_test_rojo"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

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
    let zones = load_zones_from_toml_str(TEST_ZONES_TOML).expect("zonas de test validas");
    let rules = RuleEngine::from_toml_str(rules_toml).expect("reglas de test validas");
    SharedConfig {
        rules: RwLock::new(rules),
        zones: RwLock::new(ZoneIndex::nuevo(zones)),
    }
}

fn test_homography() -> Matrix3 {
    compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS).expect("calibracion de test valida")
}

/// bbox centrado en el mundo en (~4.95m, ~2.60m), dentro de la zona roja de
/// test ((2,1)-(6,3.5)) y de la zona de riesgo simulada por
/// `tools/vision-mock` (X:700-1200, Y:250-750 px).
fn frame_with_detection(frame_id: u64, timestamp_ms: u64, class_name: &str, track_id: u64) -> Frame {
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
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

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
        );
        if events.alert_events.iter().any(|e| e.contains("emergency_stop")) {
            emergency_stop_emitted = true;
        }
    }

    assert!(
        emergency_stop_emitted,
        "se esperaba un EmergencyStop cuando la persona sin casco permanece en la zona roja"
    );
}

/// Corre el escenario del intruso sin casco (20 frames quieto en la zona
/// roja) y devuelve el primer evento de `emergency_stop`, ya parseado.
fn first_emergency_stop_event(shared: &SharedConfig, camera_id: &str) -> serde_json::Value {
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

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
        );
        for raw in &result.alert_events {
            let event: serde_json::Value =
                serde_json::from_str(raw).expect("el evento de alerta debe ser JSON valido");
            if event["command"] == "emergency_stop" {
                return event;
            }
        }
    }
    panic!("el escenario del intruso no produjo ningun emergency_stop");
}

/// El contrato del evento de ADR-12: exactamente siete campos, con la clase,
/// la regla ganadora y la camara del cuadro que produjo la alerta.
#[test]
fn emergency_stop_event_carries_exactly_the_seven_adr12_fields() {
    let shared = test_shared_config();
    let event = first_emergency_stop_event(&shared, "cam_industrial_01");

    let object = event.as_object().expect("el evento debe ser un objeto JSON");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["camera_id", "class", "command", "rule", "timestamp_ms", "track_id", "zone_id"]
    );

    assert_eq!(event["track_id"], 1);
    assert_eq!(event["zone_id"], 1);
    assert_eq!(event["camera_id"], "cam_industrial_01");
    assert_eq!(event["class"], "no_helmet");
    assert_eq!(event["rule"], "no_helmet_red_test");
    assert_eq!(event["command"], "emergency_stop");
    assert!(event["timestamp_ms"].is_u64());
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
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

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
        );
        if !events.alert_events.is_empty() {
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
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    pipeline::process_frame(
        &frame_with_detection(0, 0, "no_helmet", 1),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );
    assert!(entities.contains_key(&1));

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
    );

    assert!(
        !entities.contains_key(&1),
        "la entidad 1 deberia haberse limpiado tras 2s de inactividad"
    );
    assert!(entities.contains_key(&2));
}

#[test]
fn an_absent_entity_de_escalates_once_it_exceeds_the_grace_but_not_before() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    // Frame 0: la entidad entra a la zona roja -> Critical.
    pipeline::process_frame(
        &frame_with_detection(0, 0, "no_helmet", 1),
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );
    assert!(matches!(
        entities.get(&1).map(|e| e.state),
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
    );

    assert!(
        entities.contains_key(&1),
        "la entidad no deberia haberse eliminado todavia (no pasaron los 2s de limpieza)"
    );
    assert!(
        matches!(entities.get(&1).map(|e| e.state), Some(RiskState::Critical { .. })),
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
    );

    assert!(
        !matches!(entities.get(&1).map(|e| e.state), Some(RiskState::Critical { .. })),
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
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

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
        );
        let mensaje: serde_json::Value =
            serde_json::from_str(&resultado.frame_message).expect("JSON valido");
        origenes.push(mensaje["camera_id"].as_str().unwrap_or("").to_string());
    }

    assert_eq!(origenes, vec!["cam_industrial_01", "cam_industrial_02"]);
}

/// La regresion de multicamara: medido en vivo, con dos camaras el motor
/// daba CERO alertas en cinco minutos, y apagando una aparecian 461 en
/// veinticinco segundos. La causa era tratar "no vino en este frame" como
/// "salio de la zona": el frame de cada camara des-escalaba a las entidades
/// de la otra, y ningun reloj de histeresis llegaba a madurar.
#[test]
fn interleaved_frames_from_two_cameras_do_not_reset_each_others_entities() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    let desde_camara = |frame_id: u64, timestamp_ms: u64, track_id: u64, camera_id: &str| {
        let mut frame = frame_with_detection(frame_id, timestamp_ms, "no_helmet", track_id);
        frame.camera_id = camera_id.to_string();
        frame
    };

    // Dos camaras alternandose cada 50 ms durante 1,2 s. Cada una ve a SU
    // persona y nunca a la de la otra, que es exactamente lo que pasa antes
    // de que SENTINEL fusione.
    let mut alertas = 0;
    for paso in 0..24u64 {
        let (track_id, camera_id) = if paso % 2 == 0 {
            (1, "cam_industrial_01")
        } else {
            (2, "cam_industrial_02")
        };
        let resultado = pipeline::process_frame(
            &desde_camara(paso, paso * 50, track_id, camera_id),
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
        );
        alertas += resultado.alert_events.len();
    }

    assert!(
        matches!(
            entities.get(&1).map(|e| e.state),
            Some(RiskState::EmergencyStop { .. })
        ),
        "la entidad de la camara 1 debe madurar hasta EmergencyStop pese a los frames \
         intercalados de la camara 2; quedo en {:?}",
        entities.get(&1).map(|e| e.state)
    );
    assert!(alertas > 0, "con dos camaras tiene que seguir habiendo alertas");
}

#[test]
fn frame_message_is_published_even_without_alerts_with_normalized_bbox_and_epp() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    // "helmet" en zona roja no dispara ninguna alerta (regla = "ninguno"),
    // pero el mensaje de frame debe publicarse de todas formas.
    let frame = frame_with_detection(0, 0, "helmet", 1);
    let result = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );

    assert!(result.alert_events.is_empty(), "helmet en zona roja no deberia disparar alertas");

    let mensaje: serde_json::Value =
        serde_json::from_str(&result.frame_message).expect("frame_message debe ser JSON valido");

    assert_eq!(mensaje["type"], "frame");
    assert_eq!(mensaje["ts"], 0);
    // Sin esto el dashboard no sabe sobre que imagen dibujar las cajas, y con
    // varias camaras pinta las detecciones de todas sobre una sola.
    assert_eq!(mensaje["camera_id"], "cam_test");

    let tracks = mensaje["tracks"].as_array().expect("tracks debe ser un array");
    assert_eq!(tracks.len(), 1);

    let track = &tracks[0];
    assert_eq!(track["id"], 1);
    // La FSM escala por ZONA, no por clase (ver fsm::transitions): entrar
    // directo a una zona roja desde Safe escala a "critical" sin importar
    // si la entidad lleva casco. Es la regla de reglas::engine (no la FSM)
    // la que filtra por clase y decide no disparar ningun comando para
    // "helmet"+"rojo".
    assert_eq!(track["state"], "critical");
    assert_eq!(track["epp"]["helmet"], true); // detection.bbox cae dentro de la zona roja de test

    // bbox = [910,300,990,500] px sobre un frame de 1920x1080 ->
    // x_norm=910/1920, y_norm=300/1080, w_norm=80/1920, h_norm=200/1080.
    let bbox = track["bbox"].as_array().expect("bbox debe ser un array de 4");
    assert_eq!(bbox.len(), 4);
    assert!((bbox[0].as_f64().unwrap() - 910.0 / 1920.0).abs() < 1e-9);
    assert!((bbox[1].as_f64().unwrap() - 300.0 / 1080.0).abs() < 1e-9);
    assert!((bbox[2].as_f64().unwrap() - 80.0 / 1920.0).abs() < 1e-9);
    assert!((bbox[3].as_f64().unwrap() - 200.0 / 1080.0).abs() < 1e-9);
}

#[test]
fn frame_message_reflects_emergency_stop_state_and_is_still_distinct_from_alert_events() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();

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
    };
    let mut entities = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    let mut frame = frame_with_detection(0, 0, "helmet", 1);
    frame.frame_width = 0;
    frame.frame_height = 0;

    let result = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );

    let mensaje: serde_json::Value =
        serde_json::from_str(&result.frame_message).expect("frame_message debe ser JSON valido");
    let bbox = mensaje["tracks"][0]["bbox"].as_array().expect("bbox debe ser un array");

    for valor in bbox {
        assert!(valor.is_number(), "bbox no debe convertirse en null (Infinity no serializable): {valor:?}");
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
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

/// Corre `n` frames de 33ms con la entidad quieta dentro de la zona, a partir
/// de `desde_frame`, y devuelve el estado de la FSM al final.
fn run_frames(
    desde_frame: u64,
    n: u64,
    shared: &SharedConfig,
    homography: &Matrix3,
    hysteresis_rules: &HysteresisRules,
    entities: &mut HashMap<u64, TrackedEntity>,
    last_seen_ms: &mut HashMap<u64, u64>,
) -> RiskState {
    for frame_id in desde_frame..desde_frame + n {
        let frame = frame_with_detection(frame_id, frame_id * 33, "no_helmet", 1);
        pipeline::process_frame(&frame, homography, entities, last_seen_ms, shared, hysteresis_rules);
    }
    entities.get(&1).expect("la entidad sigue viva").state
}

/// El bug: borrar la zona desde el dashboard dejaba a la entidad marcada como
/// en zona de riesgo para siempre. `EmergencyStop` es terminal y la FSM nunca
/// lo revisa, asi que con la persona quieta frente a la camara —sin salir del
/// frame los 2s que activan el barrido de entidades rancias— el estado quedaba
/// pegado aunque ya no quedara ni una sola zona configurada.
#[test]
fn deleting_the_zone_releases_an_entity_already_latched_in_emergency_stop() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    let state = run_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(
        matches!(state, RiskState::EmergencyStop { .. }),
        "precondicion: la entidad debe quedar enclavada, estado={state:?}"
    );

    // El operador borra la zona (equivale al DELETE /zones/:id de PULSE mas el
    // hot-reload del watcher).
    *shared.zones.write().expect("lock de zonas") = ZoneIndex::nuevo(Vec::new());

    // La entidad NO se mueve: sigue detectada en el mismo lugar, frame a frame.
    let state = run_frames(20, 5, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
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
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    let state = run_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(matches!(state, RiskState::EmergencyStop { .. }), "precondicion");

    let zones = load_zones_from_toml_str(TEST_ZONES_TOML_DEGRADADA_A_AMARILLA).expect("zonas validas");
    *shared.zones.write().expect("lock de zonas") = ZoneIndex::nuevo(zones);

    // Se suelta el enclave y la FSM re-evalua desde Safe: como la entidad
    // sigue dentro de la (ahora) zona amarilla, arranca de nuevo en Approaching.
    let state = run_frames(20, 2, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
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
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    let state = run_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(matches!(state, RiskState::EmergencyStop { .. }), "precondicion");

    // La entidad deja de detectarse (salio de la zona), pero sin llegar a los
    // 2s que disparan la limpieza de entidades rancias.
    for frame_id in 20..40u64 {
        let frame = frame_without_detections(frame_id, frame_id * 33);
        pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
        );
    }

    assert!(
        matches!(
            entities.get(&1).expect("la entidad sigue viva").state,
            RiskState::EmergencyStop { .. }
        ),
        "el paro de emergencia no debe rearmarse solo porque la entidad se fue"
    );
}
