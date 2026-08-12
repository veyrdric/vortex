//! Cadena de decision pura: homografia -> R-Tree -> SAT -> FSM -> reglas.
//! Deliberadamente sin I/O de red, para poder testear la logica de negocio
//! completa sin sockets reales (ver `crates/vortex/tests/integration.rs`).

use std::collections::{HashMap, HashSet};

use nalgebra::Matrix3;

use common::config::{NivelDeRiesgo, ZonaDeRiesgo};
use common::detection::{BBox, Frame};

use crate::config::watcher::SharedConfig;
use crate::fsm::states::{EntityClass, TrackedEntity};
use crate::fsm::transitions::RulesEngine as HysteresisRules;
use crate::geometry::homography::pixel_to_world;
use crate::geometry::sat::poligonos_se_intersectan;
use crate::rules::engine::Command;

/// Umbral de limpieza de entidades: si no se ve un track_id por mas de esto
/// (medido en timestamp_ms del propio frame sensado, no reloj de CPU), se
/// descarta su estado de la FSM.
const STALE_ENTITY_TIMEOUT_MS: u64 = 2000;

/// Tamaño maximo del historial de posicion por entidad.
const POSITION_HISTORY_MAX_LEN: usize = 30;

/// Timeout de la zona critica (Critical -> EmergencyStop). Placeholder
/// hardcodeado: `config/rules.toml` todavia no tiene un campo dedicado para
/// esto (ver `fsm::transitions::RulesEngine`).
pub const CRITICAL_TIMEOUT_MS: u64 = 500;

/// Calibracion de camara placeholder: mapea el frame completo (1920x1080,
/// resolucion usada por `tools/vision-mock`) a un rectangulo de 10m x 5.625m
/// del piso de planta (mismo factor de escala que homography::tests). No
/// existe todavia una tarea/config dedicada de calibracion de camara.
pub const CALIBRATION_PIXEL_POINTS: [(f64, f64); 4] = [
    (0.0, 0.0),
    (1920.0, 0.0),
    (1920.0, 1080.0),
    (0.0, 1080.0),
];
pub const CALIBRATION_WORLD_POINTS: [(f64, f64); 4] =
    [(0.0, 0.0), (10.0, 0.0), (10.0, 5.625), (0.0, 5.625)];

fn parse_entity_class(class_name: &str) -> Option<EntityClass> {
    match class_name {
        "person" => Some(EntityClass::Person),
        "helmet" => Some(EntityClass::Helmet),
        "no_helmet" => Some(EntityClass::NoHelmet),
        "vest" => Some(EntityClass::Vest),
        "no_vest" => Some(EntityClass::NoVest),
        _ => None,
    }
}

fn command_to_str(command: Command) -> &'static str {
    match command {
        Command::EmergencyStop => "emergency_stop",
        Command::Warning => "warning",
    }
}

/// Serializa el evento a despachar. Formato manual (no serde) porque todos
/// los campos son valores controlados internamente (no texto arbitrario de
/// entrada), asi que no hace falta un serializador JSON completo para esto.
fn build_event_json(track_id: u64, zone: &ZonaDeRiesgo, command: Command, timestamp_ms: u64) -> String {
    format!(
        r#"{{"track_id":{},"zone_id":{},"command":"{}","timestamp_ms":{}}}"#,
        track_id,
        zone.id,
        command_to_str(command),
        timestamp_ms
    )
}

fn severidad(riesgo: NivelDeRiesgo) -> u8 {
    match riesgo {
        NivelDeRiesgo::Rojo => 2,
        NivelDeRiesgo::Amarillo => 1,
        NivelDeRiesgo::Verde => 0,
    }
}

/// Entre las zonas cuyo poligono realmente intersecta (confirmado por SAT),
/// elige la de mayor severidad. Una zona roja anidada dentro de un perimetro
/// amarillo siempre prevalece sobre el perimetro que la contiene.
fn zona_mas_severa(zonas: Vec<&ZonaDeRiesgo>) -> Option<&ZonaDeRiesgo> {
    zonas.into_iter().max_by_key(|z| severidad(z.riesgo))
}

fn bounding_box_of(polygon: &[(f64, f64)]) -> BBox {
    let mut x_min = f64::INFINITY;
    let mut y_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_max = f64::NEG_INFINITY;

    for &(x, y) in polygon {
        if x < x_min {
            x_min = x;
        }
        if y < y_min {
            y_min = y;
        }
        if x > x_max {
            x_max = x;
        }
        if y > y_max {
            y_max = y;
        }
    }

    BBox { x_min, y_min, x_max, y_max }
}

/// Procesa un frame completo: homografia -> R-Tree -> SAT -> FSM -> reglas.
/// Devuelve los eventos ya serializados listos para despachar a PULSE/BLACKBOX.
pub fn process_frame(
    frame: &Frame,
    homography: &Matrix3<f64>,
    entities: &mut HashMap<u64, TrackedEntity>,
    last_seen_ms: &mut HashMap<u64, u64>,
    shared: &SharedConfig,
    hysteresis_rules: &HysteresisRules,
) -> Vec<String> {
    let mut events = Vec::new();
    let mut detected_ids: HashSet<u64> = HashSet::new();

    let zones = match shared.zones.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de zonas envenenado, se descarta el frame");
            return events;
        }
    };
    let rule_engine = match shared.rules.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de reglas envenenado, se descarta el frame");
            return events;
        }
    };

    for detection in &frame.detections {
        let Some(class) = parse_entity_class(&detection.class_name) else {
            tracing::warn!(clase = %detection.class_name, "clase de deteccion desconocida, se ignora");
            continue;
        };

        let (feet_px, feet_py) = detection.center_bottom();
        let Some(feet_world) = pixel_to_world(feet_px, feet_py, homography) else {
            tracing::warn!(
                track_id = detection.track_id,
                "punto de pies proyectado al horizonte, se ignora esta deteccion"
            );
            continue;
        };

        let corners_px = detection.as_polygon();
        let mut polygon_world = Vec::with_capacity(corners_px.len());
        let mut corners_ok = true;
        for (px, py) in &corners_px {
            match pixel_to_world(*px, *py, homography) {
                Some(point) => polygon_world.push(point),
                None => {
                    corners_ok = false;
                    break;
                }
            }
        }
        if !corners_ok {
            tracing::warn!(
                track_id = detection.track_id,
                "poligono proyectado al horizonte, se ignora esta deteccion"
            );
            continue;
        }

        last_seen_ms.insert(detection.track_id, frame.timestamp_ms);
        detected_ids.insert(detection.track_id);
        let entity = entities
            .entry(detection.track_id)
            .or_insert_with(|| TrackedEntity::new(detection.track_id, class));
        entity.class = class;
        entity.push_position(feet_world.0, feet_world.1, frame.timestamp_ms, POSITION_HISTORY_MAX_LEN);

        let world_bbox = bounding_box_of(&polygon_world);
        let candidatas = zones.zonas_cercanas(&world_bbox);
        let confirmadas: Vec<&ZonaDeRiesgo> = candidatas
            .into_iter()
            .filter(|zona| poligonos_se_intersectan(&polygon_world, &zona.poligono))
            .collect();
        let zona_activa = zona_mas_severa(confirmadas);

        entity.update_state(zona_activa, hysteresis_rules, frame.timestamp_ms);

        if let Some(zona) = zona_activa {
            if let Some(command) = rule_engine.evaluate(entity, zona) {
                tracing::info!(
                    "[ALERTA] track_id={} en zone={} -> accion={}",
                    entity.track_id,
                    zona.id,
                    command_to_str(command)
                );
                events.push(build_event_json(entity.track_id, zona, command, frame.timestamp_ms));
            }
        }
    }

    // El reloj de histeresis de una entidad NUNCA debe congelarse por un
    // frame sin detecciones (oclusion, falso negativo momentaneo del
    // modelo). Toda entidad viva que no aparecio en este frame igual
    // avanza su FSM con zone=None, para que su estado pueda madurar
    // (o des-escalar) respecto al timestamp_ms real, en vez de quedar
    // pausada indefinidamente hasta el barrido de limpieza de 2s.
    for (track_id, entity) in entities.iter_mut() {
        if !detected_ids.contains(track_id) {
            entity.update_state(None, hysteresis_rules, frame.timestamp_ms);
        }
    }

    let stale: Vec<u64> = last_seen_ms
        .iter()
        .filter(|&(_, &seen)| frame.timestamp_ms.saturating_sub(seen) > STALE_ENTITY_TIMEOUT_MS)
        .map(|(&track_id, _)| track_id)
        .collect();
    for track_id in stale {
        entities.remove(&track_id);
        last_seen_ms.remove(&track_id);
        tracing::info!(track_id, "entidad limpiada por inactividad (>2s sin verse)");
    }

    events
}
