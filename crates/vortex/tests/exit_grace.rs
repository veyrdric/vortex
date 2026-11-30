//! VORTEX-73: la FSM tolera cuadros sueltos fuera de la zona. Corre el motor
//! completo (`process_frame_with`, sin sockets) en los dos modos de zona con
//! una persona cuya caja oscila sobre el borde de la zona, como la de YOLO.

use std::collections::HashMap;
use std::sync::RwLock;

use common::detection::{Detection, Frame};
use common::homography::compute;

use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::states::{RiskState, TrackedEntity};
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::rtree::ZonesByCamera;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::{
    self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS, EXIT_GRACE_MS,
    EntityKey, FloorProjection, ZoneTest,
};
use vortex::rules::engine::RuleEngine;

const YELLOW_ZONE: &str = r#"
    [[zones]]
    id = 1
    name = "amarilla"
    risk = "yellow"
    dwell_time_ms = 1000
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]
"#;

/// Una zona roja adentro de la amarilla: la roja ocupa x = 5 a 6 m.
const YELLOW_WITH_RED_ZONE: &str = r#"
    [[zones]]
    id = 1
    name = "amarilla"
    risk = "yellow"
    dwell_time_ms = 1000
    polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 3.5], [2.0, 3.5]]

    [[zones]]
    id = 2
    name = "roja"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[5.0, 1.0], [6.0, 1.0], [6.0, 3.5], [5.0, 3.5]]
"#;

const YELLOW_RULE: &str = r#"
    [[rules]]
    name = "person_yellow"
    class = "person"
    zone_risk = "yellow"
    command = "warning"
"#;

const RED_RULE: &str = r#"
    [[rules]]
    name = "no_helmet_red"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"
"#;

/// Borde derecho de la zona amarilla: x = 6 m = 1152 px. Esta caja lo cruza
/// por 2 px (adentro) y la otra empieza 4 px despues de el (afuera); en `footprint` la
/// huella tiene el mismo ancho, asi que el resultado es igual en los dos modos.
const EDGE_IN: [f64; 4] = [1150.0, 300.0, 1234.0, 500.0];
const EDGE_OUT: [f64; 4] = [1156.0, 300.0, 1240.0, 500.0];
/// Mismo juego sobre el borde izquierdo de la zona roja (x = 5 m = 960 px),
/// con la caja siempre dentro de la amarilla.
const RED_EDGE_IN: [f64; 4] = [880.0, 300.0, 962.0, 500.0];
const RED_EDGE_OUT: [f64; 4] = [876.0, 300.0, 958.0, 500.0];

fn shared(zones: &str, rules: &str) -> SharedConfig {
    SharedConfig {
        rules: RwLock::new(RuleEngine::from_toml_str(rules).expect("reglas validas")),
        zones: RwLock::new(ZonesByCamera::nuevo(
            &load_zones_from_toml_str(zones, &["cam_test".to_string()]).expect("zonas validas"),
            &["cam_test".to_string()],
        )),
    }
}

fn frame(index: u64, class: &str, bbox: Option<[f64; 4]>) -> Frame {
    Frame {
        frame_id: index,
        // 30 fps exactos, sin acumular el error de redondear a 33 ms.
        timestamp_ms: index * 1000 / 30,
        camera_id: "cam_test".to_string(),
        frame_width: 1920,
        frame_height: 1080,
        detections: bbox
            .map(|bbox| Detection {
                track_id: 1,
                class_id: 0,
                class_name: class.to_string(),
                confidence: 0.9,
                bbox,
            })
            .into_iter()
            .collect(),
    }
}

/// El estado del motor entre cuadros, lo que `main.rs` mantiene vivo.
struct Rig<'a> {
    config: &'a SharedConfig,
    projection: FloorProjection,
    rules: HysteresisRules,
    entities: HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: HashMap<EntityKey, u64>,
    incidents: IncidentTracker,
}

impl<'a> Rig<'a> {
    fn new(config: &'a SharedConfig, mode: ZoneTest) -> Self {
        Self {
            config,
            projection: FloorProjection {
                homography: compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
                    .expect("calibracion valida"),
                zone_test: mode,
            },
            rules: HysteresisRules {
                critical_timeout_ms: CRITICAL_TIMEOUT_MS,
                exit_grace_ms: EXIT_GRACE_MS,
            },
            entities: HashMap::new(),
            last_seen_ms: HashMap::new(),
            incidents: IncidentTracker::new(),
        }
    }

    fn step(&mut self, frame: &Frame) -> pipeline::FrameProcessingResult {
        pipeline::process_frame_with(
            frame,
            &self.projection,
            &mut self.entities,
            &mut self.last_seen_ms,
            self.config,
            &self.rules,
            &mut self.incidents,
        )
    }

    fn state(&self) -> RiskState {
        self.entities
            .get(&("cam_test".to_string(), 1))
            .map_or(RiskState::Safe, |e| e.state)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Outcome {
    opened: usize,
    closed: usize,
    in_zone_frames: usize,
    /// Veces que la entidad paso a `Safe` viniendo de otro estado.
    safe_entries: usize,
}

/// Corre `total` cuadros; `bbox_at` da la caja de cada uno.
fn run(
    config: &SharedConfig,
    mode: ZoneTest,
    class: &str,
    total: u64,
    bbox_at: impl Fn(u64) -> [f64; 4],
) -> Outcome {
    let mut rig = Rig::new(config, mode);
    let mut outcome = Outcome::default();
    let mut previous = RiskState::Safe;

    for index in 0..total {
        let result = rig.step(&frame(index, class, Some(bbox_at(index))));
        for raw in &result.evidence_events {
            let event: serde_json::Value = serde_json::from_str(raw).expect("JSON valido");
            match event["type"].as_str() {
                Some("incident_opened") => outcome.opened += 1,
                Some("incident_closed") => outcome.closed += 1,
                _ => {}
            }
        }
        let message: serde_json::Value =
            serde_json::from_str(&result.frame_message).expect("JSON valido");
        if message["tracks"][0]["epp"]["person"] == true {
            outcome.in_zone_frames += 1;
        }
        let now = rig.state();
        if now == RiskState::Safe && previous != RiskState::Safe {
            outcome.safe_entries += 1;
        }
        previous = now;
    }
    outcome
}

const BOTH_MODES: [ZoneTest; 2] = [ZoneTest::Box, ZoneTest::Footprint];

/// Persona adentro `period` cuadros, afuera `period` cuadros, y asi.
fn oscillating(period: u64) -> impl Fn(u64) -> [f64; 4] {
    move |i| {
        if (i / period).is_multiple_of(2) {
            EDGE_IN
        } else {
            EDGE_OUT
        }
    }
}

#[test]
fn standing_inside_opens_one_incident() {
    let config = shared(YELLOW_ZONE, YELLOW_RULE);
    for mode in BOTH_MODES {
        let out = run(&config, mode, "person", 300, |_| EDGE_IN);
        println!("quieto adentro [{}]: {out:?}", mode.as_str());
        assert_eq!((out.opened, out.closed, out.in_zone_frames), (1, 0, 300));
    }
}

#[test]
fn a_box_oscillating_every_1_5_and_15_frames_keeps_one_open_incident() {
    let config = shared(YELLOW_ZONE, YELLOW_RULE);
    for mode in BOTH_MODES {
        for period in [1, 5, 15] {
            let out = run(&config, mode, "person", 300, oscillating(period));
            println!("oscila cada {period} [{}]: {out:?}", mode.as_str());
            assert_eq!(
                (out.opened, out.closed),
                (1, 0),
                "modo {} periodo {period}: {out:?}",
                mode.as_str()
            );
            assert_eq!(out.in_zone_frames, 150, "in_zone dice la verdad del cuadro");
            assert_eq!(out.safe_entries, 0);
        }
    }
}

#[test]
fn a_person_who_really_leaves_for_1_5_seconds_goes_through_safe_each_time() {
    let config = shared(YELLOW_ZONE, YELLOW_RULE);
    for mode in BOTH_MODES {
        let out = run(&config, mode, "person", 300, oscillating(45));
        println!("oscila cada 45 [{}]: {out:?}", mode.as_str());
        // Tres salidas de 1,5 s en 300 cuadros: la tolerancia (1 s) no se
        // traga ninguna.
        assert_eq!(out.safe_entries, 3, "modo {}: {out:?}", mode.as_str());
        assert!(out.opened >= 1);
        assert_eq!(out.in_zone_frames, 165);
    }
}

#[test]
fn red_zone_inside_yellow_with_the_box_edge_flickering_reaches_emergency_stop() {
    let config = shared(YELLOW_WITH_RED_ZONE, RED_RULE);
    for mode in BOTH_MODES {
        let out = run(&config, mode, "no_helmet", 300, |i| {
            if i.is_multiple_of(2) {
                RED_EDGE_IN
            } else {
                RED_EDGE_OUT
            }
        });
        println!("roja dentro de amarilla [{}]: {out:?}", mode.as_str());
        assert_eq!(
            (out.opened, out.closed),
            (1, 0),
            "modo {}: se esperaba el incidente de emergency_stop: {out:?}",
            mode.as_str()
        );
    }
}

/// La ausencia conserva su tolerancia propia (`ABSENT_GRACE_MS`), no la de
/// salida: a los 300 ms sin verla vuelve a `Safe`, no a los 1300 ms.
#[test]
fn an_entity_that_stops_being_seen_goes_safe_after_the_absent_grace_not_the_exit_grace() {
    let config = shared(YELLOW_ZONE, YELLOW_RULE);
    for mode in BOTH_MODES {
        let mut rig = Rig::new(&config, mode);

        // 45 cuadros adentro (1,5 s): Warning.
        for i in 0..45 {
            rig.step(&frame(i, "person", Some(EDGE_IN)));
        }
        assert!(matches!(rig.state(), RiskState::Warning { .. }));
        let last_seen = 44 * 1000 / 30;

        let mut empty = frame(0, "person", None);
        empty.timestamp_ms = last_seen + 200;
        rig.step(&empty);
        assert!(
            matches!(rig.state(), RiskState::Warning { .. }),
            "modo {}: 200 ms de ausencia estan dentro de la gracia",
            mode.as_str()
        );

        empty.timestamp_ms = last_seen + 300;
        rig.step(&empty);
        assert_eq!(
            rig.state(),
            RiskState::Safe,
            "modo {}: 300 ms sin verla son Safe, no 1300 ms",
            mode.as_str()
        );
    }
}
