//! Tests E2E del pipeline completo (homografia -> R-Tree -> SAT -> FSM ->
//! reglas), consumiendo la libreria `vortex` externamente, sin sockets
//! ZeroMQ reales.

use std::collections::HashMap;
use std::sync::RwLock;

use nalgebra::Matrix3;

use common::detection::{Detection, Frame};

use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::states::{RiskState, TrackedEntity};
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::homography::compute_homography;
use vortex::geometry::rtree::IndiceZonas;
use vortex::pipeline::{self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS};
use vortex::rules::engine::RuleEngine;

const TEST_ZONES_TOML: &str = r#"
    [[zonas]]
    id = 1
    nombre = "zona_test_rojo"
    riesgo = "rojo"
    tiempo_limite_ms = 500
    poligono = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

const TEST_RULES_TOML: &str = r#"
    [[rules]]
    class = "no_helmet"
    zona_riesgo = "rojo"
    comando = "emergency_stop"

    [[rules]]
    class = "helmet"
    zona_riesgo = "rojo"
    comando = "ninguno"
"#;

fn test_shared_config() -> SharedConfig {
    let zonas = load_zones_from_toml_str(TEST_ZONES_TOML).expect("zonas de test validas");
    let rules = RuleEngine::from_toml_str(TEST_RULES_TOML).expect("reglas de test validas");
    SharedConfig {
        rules: RwLock::new(rules),
        zones: RwLock::new(IndiceZonas::nuevo(zonas)),
    }
}

fn test_homography() -> Matrix3<f64> {
    compute_homography(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS).expect("calibracion de test valida")
}

/// bbox centrado en el mundo en (~4.95m, ~2.60m), dentro de la zona roja de
/// test ((2,1)-(6,3.5)) y de la zona de riesgo simulada por
/// `tools/vision-mock` (X:700-1200, Y:250-750 px).
fn frame_con_deteccion(frame_id: u64, timestamp_ms: u64, class_name: &str, track_id: u64) -> Frame {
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

fn frame_sin_detecciones(frame_id: u64, timestamp_ms: u64) -> Frame {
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
        let frame = frame_con_deteccion(frame_id, frame_id * 33, "no_helmet", 1);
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
        let frame = frame_con_deteccion(frame_id, frame_id * 33, "helmet", 1);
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
        &frame_con_deteccion(0, 0, "no_helmet", 1),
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
        &frame_con_deteccion(1, 2500, "no_helmet", 2),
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
fn undetected_entity_still_advances_its_fsm_clock_instead_of_freezing() {
    let shared = test_shared_config();
    let homography = test_homography();
    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
    };
    let mut entities: HashMap<u64, TrackedEntity> = HashMap::new();
    let mut last_seen_ms = HashMap::new();

    // Frame 0: la entidad entra a la zona roja -> Critical.
    pipeline::process_frame(
        &frame_con_deteccion(0, 0, "no_helmet", 1),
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

    // Frame 1: oclusion momentanea (la deteccion desaparece un solo frame).
    // La entidad sigue viva en el HashMap (no pasaron los 2s del barrido de
    // limpieza). Sin el fix del reloj FSM, entity.state se quedaria
    // congelado en Critical indefinidamente; con el fix, update_state se
    // llama igual con zone=None y la FSM re-evalua su estado.
    pipeline::process_frame(
        &frame_sin_detecciones(1, 33),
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
        !matches!(entities.get(&1).map(|e| e.state), Some(RiskState::Critical { .. })),
        "el reloj FSM no debe congelarse: al no detectarse este frame, el estado debe \
         re-evaluarse en vez de quedar frozen en Critical"
    );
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
    let frame = frame_con_deteccion(0, 0, "helmet", 1);
    let resultado = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );

    assert!(resultado.alert_events.is_empty(), "helmet en zona roja no deberia disparar alertas");

    let mensaje: serde_json::Value =
        serde_json::from_str(&resultado.frame_message).expect("frame_message debe ser JSON valido");

    assert_eq!(mensaje["type"], "frame");
    assert_eq!(mensaje["ts"], 0);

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

    let mut ultimo_resultado = None;
    for frame_id in 0..20u64 {
        let frame = frame_con_deteccion(frame_id, frame_id * 33, "no_helmet", 1);
        ultimo_resultado = Some(pipeline::process_frame(
            &frame,
            &homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
        ));
    }

    let resultado = ultimo_resultado.expect("al menos un frame procesado");
    let mensaje: serde_json::Value =
        serde_json::from_str(&resultado.frame_message).expect("frame_message debe ser JSON valido");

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

    let mut frame = frame_con_deteccion(0, 0, "helmet", 1);
    frame.frame_width = 0;
    frame.frame_height = 0;

    let resultado = pipeline::process_frame(
        &frame,
        &homography,
        &mut entities,
        &mut last_seen_ms,
        &shared,
        &hysteresis_rules,
    );

    let mensaje: serde_json::Value =
        serde_json::from_str(&resultado.frame_message).expect("frame_message debe ser JSON valido");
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
    [[zonas]]
    id = 1
    nombre = "zona_test_rojo"
    riesgo = "amarillo"
    tiempo_limite_ms = 500
    poligono = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

/// Corre `n` frames de 33ms con la entidad quieta dentro de la zona, a partir
/// de `desde_frame`, y devuelve el estado de la FSM al final.
fn correr_frames(
    desde_frame: u64,
    n: u64,
    shared: &SharedConfig,
    homography: &Matrix3<f64>,
    hysteresis_rules: &HysteresisRules,
    entities: &mut HashMap<u64, TrackedEntity>,
    last_seen_ms: &mut HashMap<u64, u64>,
) -> RiskState {
    for frame_id in desde_frame..desde_frame + n {
        let frame = frame_con_deteccion(frame_id, frame_id * 33, "no_helmet", 1);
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

    let estado = correr_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(
        matches!(estado, RiskState::EmergencyStop { .. }),
        "precondicion: la entidad debe quedar enclavada, estado={estado:?}"
    );

    // El operador borra la zona (equivale al DELETE /zones/:id de PULSE mas el
    // hot-reload del watcher).
    *shared.zones.write().expect("lock de zonas") = IndiceZonas::nuevo(Vec::new());

    // La entidad NO se mueve: sigue detectada en el mismo lugar, frame a frame.
    let estado = correr_frames(20, 5, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert_eq!(
        estado,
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

    let estado = correr_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(matches!(estado, RiskState::EmergencyStop { .. }), "precondicion");

    let zonas = load_zones_from_toml_str(TEST_ZONES_TOML_DEGRADADA_A_AMARILLA).expect("zonas validas");
    *shared.zones.write().expect("lock de zonas") = IndiceZonas::nuevo(zonas);

    // Se suelta el enclave y la FSM re-evalua desde Safe: como la entidad
    // sigue dentro de la (ahora) zona amarilla, arranca de nuevo en Approaching.
    let estado = correr_frames(20, 2, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(
        matches!(estado, RiskState::Approaching { .. }),
        "se esperaba re-evaluacion como zona amarilla, estado={estado:?}"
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

    let estado = correr_frames(0, 20, &shared, &homography, &hysteresis_rules, &mut entities, &mut last_seen_ms);
    assert!(matches!(estado, RiskState::EmergencyStop { .. }), "precondicion");

    // La entidad deja de detectarse (salio de la zona), pero sin llegar a los
    // 2s que disparan la limpieza de entidades rancias.
    for frame_id in 20..40u64 {
        let frame = frame_sin_detecciones(frame_id, frame_id * 33);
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
