//! ADR-15: cada cuadro se evalua solo contra las zonas con vista en SU camara,
//! y una entidad es `(camera_id, track_id)`. Corre el motor completo
//! (`process_frame_with`, sin sockets) con dos camaras.

use std::collections::HashMap;
use std::sync::RwLock;

use common::detection::{Detection, Frame};
use common::homography::compute;
use common::messages::{EvidenceEvent, IncidentOpened};
use vortex::config::watcher::SharedConfig;
use vortex::config::zones::load_zones_from_toml_str;
use vortex::fsm::states::{RiskState, TrackedEntity};
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::geometry::rtree::ZonesByCamera;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::{
    self, CALIBRATION_PIXEL_POINTS, CALIBRATION_WORLD_POINTS, CRITICAL_TIMEOUT_MS, EXIT_GRACE_MS,
    EntityKey, FloorProjection, STALE_ENTITY_TIMEOUT_MS, ZoneTest,
};
use vortex::rules::engine::RuleEngine;

const A: &str = "cam_a";
const B: &str = "cam_b";

const RULES: &str = r#"
    [[rules]]
    name = "no_helmet_red"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"
"#;

/// Zona 1: solo en A. Zona 2: compartida, con un dibujo distinto en cada
/// camara. La calibracion por defecto da 192 px por metro: el dibujo de A
/// ocupa los pixeles x 0..384, y 0..384, y el de B, x 960..1344, y 192..576.
const ZONES: &str = r#"
    [[zones]]
    id = 1
    name = "Solo en A"
    risk = "red"
    dwell_time_ms = 500

    [[zones.views]]
    camera_id = "cam_a"
    polygon = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]

    [[zones]]
    id = 2
    name = "Compartida"
    risk = "red"
    dwell_time_ms = 500

    [[zones.views]]
    camera_id = "cam_a"
    polygon = [[2.5, 3.0], [4.5, 3.0], [4.5, 5.0], [2.5, 5.0]]

    [[zones.views]]
    camera_id = "cam_b"
    polygon = [[5.0, 1.0], [7.0, 1.0], [7.0, 3.0], [5.0, 3.0]]
"#;

/// Dentro de la zona 1 (solo en A).
const IN_ZONE_1: [f64; 4] = [100.0, 100.0, 200.0, 300.0];
/// Dentro del dibujo de la zona 2 en A (x 480..864, y 576..960).
const IN_ZONE_2_AS_SEEN_BY_A: [f64; 4] = [600.0, 650.0, 700.0, 850.0];
/// Dentro del dibujo de la zona 2 en B (x 960..1344, y 192..576).
const IN_ZONE_2_AS_SEEN_BY_B: [f64; 4] = [1000.0, 250.0, 1100.0, 450.0];

fn cameras() -> Vec<String> {
    vec![A.to_string(), B.to_string()]
}

struct Motor {
    shared: SharedConfig,
    projection: FloorProjection,
    rules: HysteresisRules,
    entities: HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: HashMap<EntityKey, u64>,
    incidents: IncidentTracker,
}

impl Motor {
    fn new() -> Self {
        let zones = load_zones_from_toml_str(ZONES, &cameras()).expect("zonas validas");
        Self {
            shared: SharedConfig {
                rules: RwLock::new(RuleEngine::from_toml_str(RULES).expect("reglas validas")),
                zones: RwLock::new(ZonesByCamera::nuevo(&zones, &cameras())),
            },
            projection: FloorProjection {
                homography: compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
                    .expect("calibracion valida"),
                zone_test: ZoneTest::Box,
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

    /// Procesa un cuadro y devuelve los eventos de evidencia ya leidos.
    fn step(&mut self, frame: &Frame) -> Vec<EvidenceEvent> {
        pipeline::process_frame_with(
            frame,
            &self.projection,
            &mut self.entities,
            &mut self.last_seen_ms,
            &self.shared,
            &self.rules,
            &mut self.incidents,
        )
        .evidence_events
        .iter()
        .map(|raw| serde_json::from_str(raw).expect("evidencia valida"))
        .collect()
    }

    fn state(&self, camera_id: &str, track_id: u64) -> Option<RiskState> {
        self.entities
            .get(&(camera_id.to_string(), track_id))
            .map(|e| e.state)
    }
}

fn frame(camera_id: &str, index: u64, timestamp_ms: u64, people: &[(u64, [f64; 4])]) -> Frame {
    Frame {
        frame_id: index,
        timestamp_ms,
        camera_id: camera_id.to_string(),
        frame_width: 1920,
        frame_height: 1080,
        detections: people
            .iter()
            .map(|&(track_id, bbox)| Detection {
                track_id,
                class_id: 0,
                class_name: "no_helmet".to_string(),
                confidence: 0.9,
                bbox,
            })
            .collect(),
    }
}

fn opened(events: Vec<EvidenceEvent>) -> Vec<IncidentOpened> {
    events
        .into_iter()
        .filter_map(|e| match e {
            EvidenceEvent::IncidentOpened(o) => Some(o),
            _ => None,
        })
        .collect()
}

fn closed_count(events: &[EvidenceEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, EvidenceEvent::IncidentClosed(_)))
        .count()
}

/// Cuadros de `camera_id` cada 33 ms durante 3 s, con las mismas personas.
fn run_camera(
    motor: &mut Motor,
    camera_id: &str,
    people: &[(u64, [f64; 4])],
    start_ms: u64,
) -> Vec<EvidenceEvent> {
    let mut events = Vec::new();
    for index in 0..90u64 {
        events.extend(motor.step(&frame(camera_id, index, start_ms + index * 33, people)));
    }
    events
}

#[test]
fn a_person_in_cam_b_inside_a_zone_that_only_has_a_view_in_a_opens_nothing() {
    let mut motor = Motor::new();

    // En el plano de B, el pixel del dibujo de la zona 1 (solo de A).
    let events = run_camera(&mut motor, B, &[(1, IN_ZONE_1)], 1_000);

    assert!(opened(events).is_empty());
    assert_eq!(motor.incidents.open_count(), 0);
    // La entidad existe y se rastrea, y su cuadro igual sale con telemetria.
    assert!(motor.state(B, 1).is_some());
    assert_eq!(motor.state(B, 1), Some(RiskState::Safe));
}

#[test]
fn the_same_person_in_cam_a_does_open_in_the_zone_that_has_a_view_there() {
    let mut motor = Motor::new();

    let opened = opened(run_camera(&mut motor, A, &[(1, IN_ZONE_1)], 1_000));

    assert_eq!(opened.len(), 1);
    assert_eq!((opened[0].zone_id, opened[0].camera_id.as_str()), (1, A));
}

#[test]
fn a_shared_zone_fires_with_the_polygon_of_each_camera_and_not_the_other() {
    // En A: el dibujo de A dispara, el de B no.
    let mut motor = Motor::new();
    let in_a_drawing = opened(run_camera(
        &mut motor,
        A,
        &[(1, IN_ZONE_2_AS_SEEN_BY_A)],
        1_000,
    ));
    assert_eq!(in_a_drawing.len(), 1);
    assert_eq!(in_a_drawing[0].zone_id, 2);

    let mut motor = Motor::new();
    let in_b_drawing_seen_by_a = opened(run_camera(
        &mut motor,
        A,
        &[(1, IN_ZONE_2_AS_SEEN_BY_B)],
        1_000,
    ));
    assert!(
        in_b_drawing_seen_by_a.is_empty(),
        "el dibujo de B no vale en A: {in_b_drawing_seen_by_a:?}"
    );

    // En B, al reves.
    let mut motor = Motor::new();
    let in_b_drawing = opened(run_camera(
        &mut motor,
        B,
        &[(1, IN_ZONE_2_AS_SEEN_BY_B)],
        1_000,
    ));
    assert_eq!(in_b_drawing.len(), 1);
    assert_eq!(in_b_drawing[0].zone_id, 2);

    let mut motor = Motor::new();
    let in_a_drawing_seen_by_b = opened(run_camera(
        &mut motor,
        B,
        &[(1, IN_ZONE_2_AS_SEEN_BY_A)],
        1_000,
    ));
    assert!(
        in_a_drawing_seen_by_b.is_empty(),
        "el dibujo de A no vale en B: {in_a_drawing_seen_by_b:?}"
    );
}

#[test]
fn a_person_seen_by_both_cameras_in_a_shared_zone_opens_two_incidents() {
    let mut motor = Motor::new();

    // Intercalados, con el mismo track_id en las dos camaras.
    let mut events = Vec::new();
    for index in 0..90u64 {
        let ts = 1_000 + index * 33;
        events.extend(motor.step(&frame(A, index, ts, &[(1, IN_ZONE_2_AS_SEEN_BY_A)])));
        events.extend(motor.step(&frame(B, index, ts, &[(1, IN_ZONE_2_AS_SEEN_BY_B)])));
    }
    let mut opened = opened(events);
    opened.sort_by(|x, y| x.camera_id.cmp(&y.camera_id));

    assert_eq!(opened.len(), 2, "{opened:?}");
    assert_eq!((opened[0].zone_id, opened[1].zone_id), (2, 2));
    assert_eq!(
        (opened[0].camera_id.as_str(), opened[1].camera_id.as_str()),
        (A, B)
    );
    assert_ne!(opened[0].incident_id, opened[1].incident_id);
    assert_eq!(motor.incidents.open_count(), 2);
}

#[test]
fn the_same_track_id_in_two_cameras_is_two_entities() {
    let mut motor = Motor::new();

    motor.step(&frame(A, 0, 1_000, &[(7, IN_ZONE_1)]));
    motor.step(&frame(B, 0, 1_000, &[(7, IN_ZONE_2_AS_SEEN_BY_B)]));

    assert_eq!(motor.entities.len(), 2);
    assert!(motor.state(A, 7).is_some());
    assert!(motor.state(B, 7).is_some());
}

#[test]
fn the_incident_zone_copy_carries_the_polygon_of_the_incident_camera() {
    let mut motor = Motor::new();
    let mut events = Vec::new();
    for index in 0..90u64 {
        let ts = 1_000 + index * 33;
        events.extend(motor.step(&frame(A, index, ts, &[(1, IN_ZONE_2_AS_SEEN_BY_A)])));
        events.extend(motor.step(&frame(B, index, ts, &[(1, IN_ZONE_2_AS_SEEN_BY_B)])));
    }
    let opened = opened(events);
    let of = |camera: &str| {
        opened
            .iter()
            .find(|o| o.camera_id == camera)
            .and_then(|o| o.zone.clone())
            .expect("el incidente trae la copia de la zona")
    };

    assert_eq!(
        of(B).polygon,
        vec![(5.0, 1.0), (7.0, 1.0), (7.0, 3.0), (5.0, 3.0)]
    );
    assert_eq!(
        of(A).polygon,
        vec![(2.5, 3.0), (4.5, 3.0), (4.5, 5.0), (2.5, 5.0)]
    );
    assert_eq!(of(B).name, "Compartida");
}

/// Los cuadros de A, que van durante mas de `STALE_ENTITY_TIMEOUT_MS`, no
/// pueden marcar ausente, limpiar ni cerrar nada de B. Los relojes de las dos
/// camaras no coinciden: A va `skew_ms` por delante (o por detras) de B.
fn frames_of_a_leave_cam_b_untouched(skew_ms: i64) {
    let mut motor = Motor::new();
    let b_start = 100_000u64;
    let events = run_camera(&mut motor, B, &[(1, IN_ZONE_2_AS_SEEN_BY_B)], b_start);
    assert_eq!(opened(events).len(), 1, "precondicion: B abre su incidente");
    let b_last_ms = b_start + 89 * 33;
    let before = motor.state(B, 1);
    assert!(
        matches!(before, Some(RiskState::EmergencyStop { .. })),
        "precondicion: la entidad de B esta enclavada, estado={before:?}"
    );

    // Solo cuadros de A, vacios, durante mas que el tiempo de limpieza, con
    // el reloj de A corrido.
    let a_start = (b_last_ms as i64 + skew_ms) as u64;
    for index in 0..(STALE_ENTITY_TIMEOUT_MS + 1_000) / 100 {
        let events = motor.step(&frame(A, index, a_start + index * 100, &[]));
        assert_eq!(
            closed_count(&events),
            0,
            "A cerro algo de B (desfase {skew_ms})"
        );
    }

    assert_eq!(
        motor.state(B, 1),
        before,
        "A no puede marcar ausente ni limpiar a la entidad de B (desfase {skew_ms})"
    );
    assert!(motor.last_seen_ms.contains_key(&(B.to_string(), 1)));
    assert_eq!(motor.incidents.open_count(), 1);
}

#[test]
fn frames_of_a_do_not_touch_cam_b_with_aligned_clocks() {
    frames_of_a_leave_cam_b_untouched(0);
}

#[test]
fn frames_of_a_do_not_touch_cam_b_when_a_clock_is_10_s_ahead() {
    frames_of_a_leave_cam_b_untouched(10_000);
}

#[test]
fn frames_of_a_do_not_touch_cam_b_when_a_clock_is_10_s_behind() {
    frames_of_a_leave_cam_b_untouched(-10_000);
}

/// Lo mismo para una entidad de B que todavia NO esta enclavada: es la que
/// `mark_absent` puede devolver a `Safe` (el enclavamiento es terminal y no
/// cambia), asi que es la que delata un barrido de ausencia que mira otra camara.
fn frames_of_a_do_not_mark_cam_b_absent(skew_ms: i64) {
    let mut motor = Motor::new();
    let b_start = 100_000u64;
    let mut index = 0;
    // Hasta que la entidad de B salga de Safe, sin llegar a EmergencyStop.
    let before = loop {
        motor.step(&frame(
            B,
            index,
            b_start + index * 33,
            &[(1, IN_ZONE_2_AS_SEEN_BY_B)],
        ));
        index += 1;
        let state = motor.state(B, 1).expect("la entidad existe");
        if !matches!(state, RiskState::Safe) {
            break state;
        }
        assert!(index < 60, "la entidad nunca salio de Safe");
    };
    assert!(
        !matches!(before, RiskState::EmergencyStop { .. }),
        "precondicion: la entidad de B no esta enclavada, estado={before:?}"
    );
    let b_last_ms = b_start + (index - 1) * 33;

    let a_start = (b_last_ms as i64 + skew_ms) as u64;
    for i in 0..10u64 {
        motor.step(&frame(A, i, a_start + 100 + i * 100, &[]));
    }

    assert_eq!(
        motor.state(B, 1),
        Some(before),
        "A no puede marcar ausente a una entidad de B (desfase {skew_ms})"
    );
}

#[test]
fn frames_of_a_do_not_mark_cam_b_absent_with_aligned_clocks() {
    frames_of_a_do_not_mark_cam_b_absent(0);
}

#[test]
fn frames_of_a_do_not_mark_cam_b_absent_when_a_clock_is_10_s_ahead() {
    frames_of_a_do_not_mark_cam_b_absent(10_000);
}

#[test]
fn b_still_cleans_and_closes_its_own_entities_with_its_own_clock() {
    // El contrapeso: lo que A no puede hacer, B si lo hace con SU reloj.
    let mut motor = Motor::new();
    run_camera(&mut motor, B, &[(1, IN_ZONE_2_AS_SEEN_BY_B)], 100_000);
    let b_last_ms = 100_000 + 89 * 33;

    let mut closed = 0;
    for index in 0..30u64 {
        let events = motor.step(&frame(B, index, b_last_ms + (index + 1) * 100, &[]));
        closed += closed_count(&events);
    }

    assert_eq!(closed, 1, "B cierra su incidente al pasar el tiempo");
    assert!(motor.state(B, 1).is_none(), "y limpia su entidad");
}
