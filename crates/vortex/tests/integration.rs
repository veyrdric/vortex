//! Tests E2E del pipeline completo (homografia -> R-Tree -> SAT -> FSM ->
//! reglas), consumiendo la libreria `vortex` externamente, sin sockets
//! ZeroMQ reales. Migrados desde `main.rs` en VORTEX-11.5.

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
        if events.iter().any(|e| e.contains("emergency_stop")) {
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
        if !events.is_empty() {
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
