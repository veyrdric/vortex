//! VORTEX-91 (ADR-16): la persona y su EPP son una sola entidad. Corre el
//! motor completo (`process_frame_with`, sin sockets) con cajas de persona,
//! de prenda y de falta, y mira los incidentes y el cuadro de telemetria.

use std::collections::HashMap;
use std::sync::RwLock;

use common::detection::{Detection, Frame};
use common::homography::compute;
use common::messages::{CloseReason, EvidenceEvent, IncidentClosed, IncidentOpened};
use serde_json::Value;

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

const CAMERA: &str = "cam_test";
const FRAME_MS: u64 = 33;

const RED_ZONE: &str = r#"
    [[zones]]
    id = 1
    name = "Campana"
    risk = "red"
    dwell_time_ms = 500
    polygon = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
"#;

/// Las reglas de `config/rules.toml` para casco y chaleco en zona roja, mas el
/// bloque de laboratorio de la entrega de VORTEX-93.
const RULES: &str = r#"
    [[rules]]
    name = "no_helmet_red_emergency"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "no_vest_red_emergency"
    class = "no_vest"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "no_mask_red_emergency"
    class = "no_mask"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "no_coat_red_emergency"
    class = "no_coat"
    zone_risk = "red"
    command = "emergency_stop"
"#;

/// Lo mismo mas una regla de `person` en zona roja, que NO tiene que aparecer
/// en `violations`.
const RULES_WITH_PERSON: &str = r#"
    [[rules]]
    name = "no_helmet_red_emergency"
    class = "no_helmet"
    zone_risk = "red"
    command = "emergency_stop"

    [[rules]]
    name = "person_red_warning"
    class = "person"
    zone_risk = "red"
    command = "warning"
"#;

// 192 px por metro: la zona (0,0)-(2,2) m ocupa los primeros 384 px.
const PERSON: [f64; 4] = [100.0, 100.0, 200.0, 300.0];
const HEAD: [f64; 4] = [120.0, 100.0, 180.0, 150.0];
const TORSO: [f64; 4] = [110.0, 150.0, 190.0, 230.0];

fn det(track_id: u64, class_name: &str, bbox: [f64; 4]) -> Detection {
    Detection {
        track_id,
        class_id: 0,
        class_name: class_name.to_string(),
        confidence: 0.9,
        bbox,
    }
}

struct Motor {
    config: SharedConfig,
    projection: FloorProjection,
    rules: HysteresisRules,
    entities: HashMap<EntityKey, TrackedEntity>,
    last_seen: HashMap<EntityKey, u64>,
    incidents: IncidentTracker,
    opened: Vec<IncidentOpened>,
    closed: Vec<IncidentClosed>,
    frame_id: u64,
    last_frame_message: Value,
}

impl Motor {
    fn new(rules_toml: &str) -> Self {
        let cameras = vec![CAMERA.to_string()];
        Self {
            config: SharedConfig {
                rules: RwLock::new(RuleEngine::from_toml_str(rules_toml).expect("reglas validas")),
                zones: RwLock::new(ZonesByCamera::nuevo(
                    &load_zones_from_toml_str(RED_ZONE, &cameras).expect("zonas validas"),
                    &cameras,
                )),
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
            last_seen: HashMap::new(),
            incidents: IncidentTracker::new(),
            opened: Vec::new(),
            closed: Vec::new(),
            frame_id: 0,
            last_frame_message: Value::Null,
        }
    }

    /// Procesa un cuadro en `timestamp_ms`; devuelve el mensaje de telemetria.
    fn step(&mut self, timestamp_ms: u64, detections: Vec<Detection>) -> Value {
        let frame = Frame {
            frame_id: self.frame_id,
            timestamp_ms,
            camera_id: CAMERA.to_string(),
            frame_width: 1920,
            frame_height: 1080,
            detections,
        };
        self.frame_id += 1;
        let result = pipeline::process_frame_with(
            &frame,
            &self.projection,
            &mut self.entities,
            &mut self.last_seen,
            &self.config,
            &self.rules,
            &mut self.incidents,
        );
        for raw in &result.evidence_events {
            match serde_json::from_str(raw).expect("evidencia valida") {
                EvidenceEvent::IncidentOpened(o) => self.opened.push(o),
                EvidenceEvent::IncidentClosed(c) => self.closed.push(c),
                other => panic!("evidencia inesperada: {other:?}"),
            }
        }
        self.last_frame_message = serde_json::from_str(&result.frame_message).expect("JSON");
        self.last_frame_message.clone()
    }

    /// `frames` cuadros seguidos con las mismas detecciones, desde `from_ms`.
    /// Devuelve la hora del ultimo.
    fn hold(&mut self, from_ms: u64, frames: u64, detections: impl Fn() -> Vec<Detection>) -> u64 {
        let mut last = from_ms;
        for i in 0..frames {
            last = from_ms + i * FRAME_MS;
            self.step(last, detections());
        }
        last
    }
}

fn names(violations: &[String]) -> Vec<&str> {
    violations.iter().map(String::as_str).collect()
}

#[test]
fn a_person_without_helmet_and_vest_in_a_red_zone_opens_one_incident() {
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(2, "no_helmet", HEAD),
            det(3, "no_vest", TORSO),
        ]
    });

    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    let incident = &motor.opened[0];
    assert_eq!(incident.track_id, 1, "el incidente es de la persona");
    assert_eq!(incident.class, "no_helmet");
    assert_eq!(incident.rule, "no_helmet_red_emergency");
    assert_eq!(incident.command, "emergency_stop");
    assert_eq!(names(&incident.violations), ["no_helmet", "no_vest"]);
    assert_eq!(motor.incidents.open_count(), 1);

    // Una sola caja en el cuadro: la persona, con su EPP. Las dos faltas no
    // salen como tracks propios.
    let tracks = motor.last_frame_message["tracks"]
        .as_array()
        .expect("tracks");
    assert_eq!(tracks.len(), 1, "{tracks:?}");
    assert_eq!(tracks[0]["id"], 1);
    assert_eq!(tracks[0]["class"], "person");
    assert_eq!(tracks[0]["ppe"]["helmet"], "missing");
    assert_eq!(tracks[0]["ppe"]["vest"], "missing");
    assert_eq!(tracks[0]["ppe"]["mask"], "unknown");
    assert_eq!(tracks[0]["ppe"]["coat"], "unknown");
    assert_eq!(tracks[0]["epp"]["person"], true, "epp sigue como hoy");
}

#[test]
fn the_close_lists_every_violation_seen_during_the_incident() {
    let mut motor = Motor::new(RULES);
    // Primero solo falta el casco; despues tambien el chaleco. Gana
    // `no_helmet` en los dos casos (primero del orden fijo): mismo incidente.
    let last = motor.hold(0, 60, || {
        vec![det(1, "person", PERSON), det(2, "no_helmet", HEAD)]
    });
    let last = motor.hold(last + FRAME_MS, 60, || {
        vec![
            det(1, "person", PERSON),
            det(2, "no_helmet", HEAD),
            det(3, "no_vest", TORSO),
        ]
    });
    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    assert_eq!(names(&motor.opened[0].violations), ["no_helmet"]);

    // La persona sale del cuadro: el incidente cierra a los 2 s.
    for i in 1..=100u64 {
        motor.step(last + i * FRAME_MS, vec![]);
    }
    assert_eq!(motor.closed.len(), 1, "{:?}", motor.closed);
    assert_eq!(motor.closed[0].incident_id, motor.opened[0].incident_id);
    assert_eq!(
        names(&motor.closed[0].violations),
        ["no_helmet", "no_vest"],
        "todas las faltas vistas, no solo las de la apertura"
    );
}

#[test]
fn the_most_severe_command_wins_and_ties_follow_the_fixed_order() {
    // `no_vest` pide paro y `no_helmet` solo aviso: gana `no_vest`.
    const RULES_VEST_WINS: &str = r#"
        [[rules]]
        name = "no_helmet_red_warning"
        class = "no_helmet"
        zone_risk = "red"
        command = "warning"

        [[rules]]
        name = "no_vest_red_emergency"
        class = "no_vest"
        zone_risk = "red"
        command = "emergency_stop"
    "#;
    let mut motor = Motor::new(RULES_VEST_WINS);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(2, "no_helmet", HEAD),
            det(3, "no_vest", TORSO),
        ]
    });
    // El aviso autoriza apenas la FSM llega a `Critical`; el paro, 500 ms
    // despues. Cambia la regla ganadora y por eso son dos incidentes: es lo
    // que hace hoy el motor (ADR-14, seccion 4 bis) y se aplica igual.
    assert_eq!(motor.opened.len(), 2, "{:?}", motor.opened);
    assert_eq!(motor.opened[0].class, "no_helmet");
    assert_eq!(motor.opened[0].command, "warning");
    assert_eq!(motor.opened[1].class, "no_vest");
    assert_eq!(motor.opened[1].command, "emergency_stop");
    assert_eq!(names(&motor.opened[1].violations), ["no_helmet", "no_vest"]);

    // Con el mismo comando, el orden fijo: `no_mask` antes que `no_coat`.
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(3_000_001, "no_coat", PERSON),
            det(2_000_001, "no_mask", PERSON),
        ]
    });
    assert_eq!(motor.opened.len(), 1);
    assert_eq!(motor.opened[0].class, "no_mask");
}

#[test]
fn the_person_rule_alone_does_not_list_a_violation() {
    // Persona con casco puesto: gana la regla de `person` (aviso), que no es
    // una falta.
    let mut motor = Motor::new(RULES_WITH_PERSON);
    motor.hold(0, 90, || {
        vec![det(1, "person", PERSON), det(2, "helmet", HEAD)]
    });
    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    assert_eq!(motor.opened[0].class, "person");
    assert!(motor.opened[0].violations.is_empty());
    assert!(motor.opened[0].zone.is_some());
    let json = serde_json::to_string(&motor.opened[0]).expect("serializa");
    assert!(!json.contains("violations"), "{json}");
}

#[test]
fn a_person_without_mask_and_coat_as_vis_01_sends_it_opens_one_incident() {
    // VIS-01 manda la falta deducida con la caja de la persona y un track
    // propio (`2_000_000 + id`, `3_000_000 + id`).
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(2_000_001, "no_mask", PERSON),
            det(3_000_001, "no_coat", PERSON),
        ]
    });

    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    assert_eq!(motor.opened[0].track_id, 1);
    assert_eq!(names(&motor.opened[0].violations), ["no_mask", "no_coat"]);
    let tracks = motor.last_frame_message["tracks"]
        .as_array()
        .expect("tracks");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["ppe"]["mask"], "missing");
    assert_eq!(tracks[0]["ppe"]["coat"], "missing");
    assert_eq!(tracks[0]["ppe"]["helmet"], "unknown");
}

#[test]
fn with_the_coat_on_and_no_mask_only_the_mask_is_listed() {
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(10, "coat", TORSO),
            det(2_000_001, "no_mask", PERSON),
        ]
    });

    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    assert_eq!(names(&motor.opened[0].violations), ["no_mask"]);
    assert_eq!(motor.opened[0].class, "no_mask");
    let tracks = motor.last_frame_message["tracks"]
        .as_array()
        .expect("tracks");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["ppe"]["coat"], "present");
    assert_eq!(tracks[0]["ppe"]["mask"], "missing");
}

#[test]
fn a_mask_and_a_coat_worn_do_not_come_out_as_tracks_nor_with_a_risk_state() {
    // Auditoria de VORTEX-93, #4: una mascarilla quieta en zona roja no se
    // publica como `critical`.
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || {
        vec![
            det(1, "person", PERSON),
            det(2, "mask", HEAD),
            det(3, "coat", TORSO),
        ]
    });

    let tracks = motor.last_frame_message["tracks"]
        .as_array()
        .expect("tracks");
    assert_eq!(tracks.len(), 1, "solo la persona: {tracks:?}");
    assert_eq!(tracks[0]["class"], "person");
    assert_eq!(tracks[0]["ppe"]["mask"], "present");
    assert_eq!(tracks[0]["ppe"]["coat"], "present");
    for track in tracks {
        assert_ne!(track["class"], "mask");
        assert_ne!(track["class"], "coat");
    }
    assert_eq!(
        motor.entities.len(),
        1,
        "las prendas no tienen estado propio"
    );
}

#[test]
fn a_loose_mask_in_a_red_zone_is_not_published_either() {
    let mut motor = Motor::new(RULES);
    let message = motor.step(0, vec![det(2, "mask", HEAD)]);
    assert!(message["tracks"].as_array().expect("tracks").is_empty());
    assert!(motor.entities.is_empty());
}

#[test]
fn a_loose_missing_box_without_its_person_is_still_an_entity_and_an_incident() {
    // Si el modelo pierde a la persona, la falta no desaparece.
    let mut motor = Motor::new(RULES);
    motor.hold(0, 90, || vec![det(2, "no_helmet", HEAD)]);

    assert_eq!(motor.opened.len(), 1, "{:?}", motor.opened);
    assert_eq!(motor.opened[0].class, "no_helmet");
    assert_eq!(motor.opened[0].track_id, 2);
    let tracks = motor.last_frame_message["tracks"]
        .as_array()
        .expect("tracks");
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0]["class"], "no_helmet");
    assert!(
        tracks[0].get("ppe").is_none(),
        "solo las personas llevan ppe"
    );
}

#[test]
fn a_missing_helmet_is_held_for_a_second_without_its_box_and_then_stops_firing() {
    let mut motor = Motor::new(RULES);
    let seen_until = motor.hold(0, 60, || {
        vec![det(1, "person", PERSON), det(2, "no_helmet", HEAD)]
    });
    assert_eq!(motor.opened.len(), 1);

    // Sin la caja: a 999 ms todavia `missing`, a 1001 ms ya `unknown`.
    let held = motor.step(seen_until + 999, vec![det(1, "person", PERSON)]);
    assert_eq!(held["tracks"][0]["ppe"]["helmet"], "missing");
    let expired = motor.step(seen_until + 1_001, vec![det(1, "person", PERSON)]);
    assert_eq!(expired["tracks"][0]["ppe"]["helmet"], "unknown");

    // `unknown` no es una falta: la regla de `no_helmet` ya no autoriza, y el
    // incidente cierra a los 2 s de la ultima autorizacion (la de 999 ms).
    let mut now = seen_until + 1_001;
    for _ in 0..100 {
        now += FRAME_MS;
        motor.step(now, vec![det(1, "person", PERSON)]);
    }
    assert_eq!(motor.closed.len(), 1, "{:?}", motor.closed);
    assert_eq!(motor.closed[0].reason, CloseReason::LeftZone);
    assert_eq!(names(&motor.closed[0].violations), ["no_helmet"]);
    assert!(
        motor.closed[0].timestamp_ms <= seen_until + 1_000,
        "la ultima autorizacion de la falta es de dentro de la retencion"
    );
    // Lo que sigue autorizando es la regla de `person`, que es otro incidente.
    assert!(motor.opened.iter().skip(1).all(|o| o.class == "person"));
}

#[test]
fn leaving_the_frame_removes_the_person_and_her_ppe_with_the_camera_sweep() {
    let mut motor = Motor::new(RULES);
    let last = motor.hold(0, 10, || {
        vec![det(1, "person", PERSON), det(2, "no_helmet", HEAD)]
    });
    assert_eq!(motor.entities.len(), 1);
    motor.step(last + 2_500, vec![]);
    assert!(motor.entities.is_empty(), "la barrida limpia a la persona");

    // Cuando vuelve con el mismo track no arrastra el EPP de antes.
    let back = motor.step(last + 3_000, vec![det(1, "person", PERSON)]);
    assert_eq!(back["tracks"][0]["ppe"]["helmet"], "unknown");
}
