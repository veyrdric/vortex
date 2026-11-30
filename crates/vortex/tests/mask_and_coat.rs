//! VORTEX-93: las clases `no_mask` y `no_coat` se comportan como las de casco
//! y chaleco. Corre el motor completo (`process_frame_with`, sin sockets): una
//! deteccion que permanece en una zona roja dispara el comando de su regla y
//! el `incident_opened` lleva la clase tal cual.

use std::collections::HashMap;
use std::sync::RwLock;

use common::detection::{Detection, Frame};
use common::homography::compute;
use common::messages::{EvidenceEvent, IncidentOpened};

use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::rtree::ZonesByCamera;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::{
    self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS, EXIT_GRACE_MS,
    FloorProjection, ZoneTest,
};
use vortex::rules::engine::RuleEngine;

const RED_ZONE: &str = r#"
    [[zones]]
    id = 1
    name = "Campana"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
"#;

const RULES: &str = r#"
    [[rules]]
    name = "no_mask_red"
    class = "no_mask"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "no_coat_red"
    class = "no_coat"
    zone_risk = "red"
    command = "emergency_stop"
"#;

// 192 px por metro: la zona (0,0)-(2,2) m ocupa los primeros 384 px.
const BOX_IN_ZONE: [f64; 4] = [100.0, 100.0, 200.0, 300.0];

fn cameras() -> Vec<String> {
    vec!["cam_test".to_string()]
}

/// Corre 90 cuadros (3 s) de una sola deteccion de `class_name` dentro de la
/// zona roja y devuelve las aperturas de incidente (cada una lleva el comando de su regla).
fn run_class(class_name: &str) -> Vec<IncidentOpened> {
    let config = SharedConfig {
        rules: RwLock::new(RuleEngine::from_toml_str(RULES).expect("reglas validas")),
        zones: RwLock::new(ZonesByCamera::nuevo(
            &load_zones_from_toml_str(RED_ZONE, &cameras()).expect("zonas validas"),
            &cameras(),
        )),
    };
    let projection = FloorProjection {
        homography: compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
            .expect("calibracion valida"),
        zone_test: ZoneTest::Box,
    };
    let rules = HysteresisRules {
        critical_timeout_ms: CRITICAL_TIMEOUT_MS,
        exit_grace_ms: EXIT_GRACE_MS,
    };
    let (mut entities, mut last_seen) = (HashMap::new(), HashMap::new());
    let mut incidents = IncidentTracker::new();
    let mut opened = Vec::new();

    for index in 0..90u64 {
        let frame = Frame {
            frame_id: index,
            timestamp_ms: index * 1000 / 30,
            camera_id: "cam_test".to_string(),
            frame_width: 1920,
            frame_height: 1080,
            detections: vec![Detection {
                track_id: 1,
                class_id: 0,
                class_name: class_name.to_string(),
                confidence: 0.9,
                bbox: BOX_IN_ZONE,
            }],
        };
        let result = pipeline::process_frame_with(
            &frame,
            &projection,
            &mut entities,
            &mut last_seen,
            &config,
            &rules,
            &mut incidents,
        );
        for raw in &result.evidence_events {
            if let EvidenceEvent::IncidentOpened(o) =
                serde_json::from_str(raw).expect("evidencia valida")
            {
                opened.push(o);
            }
        }
    }
    opened
}

#[test]
fn a_no_mask_entity_in_a_red_zone_opens_an_incident_with_its_class() {
    let opened = run_class("no_mask");
    assert_eq!(opened.len(), 1, "un incidente: {opened:?}");
    assert_eq!(opened[0].class, "no_mask");
    assert_eq!(opened[0].rule, "no_mask_red");
    assert_eq!(opened[0].command, "emergency_stop");
}

#[test]
fn a_no_coat_entity_in_a_red_zone_opens_an_incident_with_its_class() {
    let opened = run_class("no_coat");
    assert_eq!(opened.len(), 1, "un incidente: {opened:?}");
    assert_eq!(opened[0].class, "no_coat");
    assert_eq!(opened[0].rule, "no_coat_red");
}

#[test]
fn a_mask_entity_has_no_rule_and_opens_nothing() {
    assert!(run_class("mask").is_empty());
}
