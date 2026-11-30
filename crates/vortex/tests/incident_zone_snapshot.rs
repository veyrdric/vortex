//! VORTEX-85: el `incident_opened` lleva una copia de la zona tal como la
//! evaluo el motor en ese cuadro. Corre el motor completo
//! (`process_frame_with`, sin sockets) y recarga las zonas en caliente de la
//! misma forma que lo hace el watcher: reemplazando el `ZoneIndex`.

use std::collections::HashMap;
use std::sync::RwLock;

use common::config::RiskLevel;
use common::detection::{Detection, Frame};
use common::homography::compute;
use common::messages::{EvidenceEvent, IncidentOpened};

use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::states::TrackedEntity;
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::rtree::ZonesByCamera;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::{
    self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS, EXIT_GRACE_MS,
    EntityKey, FloorProjection, ZoneTest,
};
use vortex::rules::engine::RuleEngine;

const ZONE_AT_ORIGIN: &str = r#"
    [[zones]]
    id = 1
    name = "Prensa 3"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
"#;

/// La misma zona (mismo `id`) despues de que el dueno la arrastro desde el
/// dashboard y el watcher recargo el archivo.
const ZONE_MOVED: &str = r#"
    [[zones]]
    id = 1
    name = "Prensa 3 (movida)"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[5.0, 5.0], [7.0, 5.0], [7.0, 7.0], [5.0, 7.0]]
"#;

const RED_RULE: &str = r#"
    [[rules]]
    name = "no_helmet_red"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"
"#;

// La calibracion por defecto es 192 px por metro: la zona en (0,0)-(2,2) m
// ocupa los primeros 384 px, y la movida, de 960 a 1344 px.
const BOX_IN_ORIGIN_ZONE: [f64; 4] = [100.0, 100.0, 200.0, 300.0];
const BOX_IN_MOVED_ZONE: [f64; 4] = [1000.0, 1000.0, 1100.0, 1070.0];

fn cameras() -> Vec<String> {
    vec!["cam_test".to_string()]
}

fn zones_of(toml: &str) -> ZonesByCamera {
    ZonesByCamera::nuevo(
        &load_zones_from_toml_str(toml, &cameras()).expect("zonas validas"),
        &cameras(),
    )
}

fn frame(index: u64, track_id: u64, bbox: [f64; 4]) -> Frame {
    Frame {
        frame_id: index,
        timestamp_ms: index * 1000 / 30,
        camera_id: "cam_test".to_string(),
        frame_width: 1920,
        frame_height: 1080,
        detections: vec![Detection {
            track_id,
            class_id: 0,
            class_name: "no_helmet".to_string(),
            confidence: 0.9,
            bbox,
        }],
    }
}

/// Corre cuadros de `track_id` con `bbox` entre `from` y `to` (exclusivo) y
/// devuelve las aperturas que emitio el motor, ya leidas con el contrato.
#[allow(clippy::too_many_arguments)]
fn run(
    config: &SharedConfig,
    projection: &FloorProjection,
    rules: &HysteresisRules,
    entities: &mut HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: &mut HashMap<EntityKey, u64>,
    incidents: &mut IncidentTracker,
    (track_id, bbox): (u64, [f64; 4]),
    (from, to): (u64, u64),
) -> Vec<IncidentOpened> {
    let mut opened = Vec::new();
    for index in from..to {
        let result = pipeline::process_frame_with(
            &frame(index, track_id, bbox),
            projection,
            entities,
            last_seen_ms,
            config,
            rules,
            incidents,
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
fn the_incident_keeps_the_zone_of_its_frame_after_a_reload_moves_it() {
    let config = SharedConfig {
        rules: RwLock::new(RuleEngine::from_toml_str(RED_RULE).expect("reglas validas")),
        zones: RwLock::new(zones_of(ZONE_AT_ORIGIN)),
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

    // Persona 1, en la zona original.
    let first = run(
        &config,
        &projection,
        &rules,
        &mut entities,
        &mut last_seen,
        &mut incidents,
        (1, BOX_IN_ORIGIN_ZONE),
        (0, 90),
    );
    assert_eq!(first.len(), 1, "un incidente: {first:?}");
    let zone = first[0]
        .zone
        .as_ref()
        .expect("VORTEX siempre manda la zona");
    assert_eq!(zone.name, "Prensa 3");
    assert_eq!(zone.risk, RiskLevel::Red);
    assert_eq!(
        zone.polygon,
        vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)]
    );

    // Recarga en caliente: la zona queda en otro lado, con el mismo id.
    *config.zones.write().expect("lock") = zones_of(ZONE_MOVED);

    // Persona 2 (otra clave de incidente) en la zona nueva.
    let second = run(
        &config,
        &projection,
        &rules,
        &mut entities,
        &mut last_seen,
        &mut incidents,
        (2, BOX_IN_MOVED_ZONE),
        (90, 180),
    );
    assert_eq!(second.len(), 1, "un incidente nuevo: {second:?}");
    let moved = second[0]
        .zone
        .as_ref()
        .expect("VORTEX siempre manda la zona");
    assert_eq!(moved.name, "Prensa 3 (movida)");
    assert_eq!(
        moved.polygon,
        vec![(5.0, 5.0), (7.0, 5.0), (7.0, 7.0), (5.0, 7.0)]
    );

    // El primero ya se habia emitido con la zona vieja y no cambia: es un
    // valor que salio, no una referencia a la configuracion.
    assert_eq!(first[0].zone.as_ref().expect("zona").name, "Prensa 3");
    assert_ne!(first[0].incident_id, second[0].incident_id);
}

#[test]
fn every_serialized_incident_opened_has_a_zone() {
    let config = SharedConfig {
        rules: RwLock::new(RuleEngine::from_toml_str(RED_RULE).expect("reglas validas")),
        zones: RwLock::new(zones_of(ZONE_AT_ORIGIN)),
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

    let mut raw_openings = Vec::new();
    for index in 0..90 {
        let result = pipeline::process_frame_with(
            &frame(index, 1, BOX_IN_ORIGIN_ZONE),
            &projection,
            &mut entities,
            &mut last_seen,
            &config,
            &rules,
            &mut incidents,
        );
        raw_openings.extend(
            result
                .evidence_events
                .into_iter()
                .filter(|raw| raw.contains("\"incident_opened\"")),
        );
    }

    assert_eq!(raw_openings.len(), 1);
    let value: serde_json::Value = serde_json::from_str(&raw_openings[0]).expect("JSON");
    assert_eq!(value["zone"]["name"], "Prensa 3");
    assert_eq!(value["zone"]["risk"], "red");
    assert_eq!(
        value["zone"]["polygon"],
        serde_json::json!([[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]])
    );
}
