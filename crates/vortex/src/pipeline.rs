//! Cadena de decision pura: homografia -> R-Tree -> SAT -> FSM -> reglas.
//! Deliberadamente sin I/O de red, para poder testear la logica de negocio
//! completa sin sockets reales (ver `crates/vortex/tests/integration.rs`).

use std::collections::{HashMap, HashSet};

use nalgebra::Matrix3;

use common::config::{NivelDeRiesgo, ZonaDeRiesgo};
use common::detection::{BBox, Detection, Frame};
use serde_json::{json, Map, Value};

use crate::config::watcher::SharedConfig;
use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};
use crate::fsm::transitions::RulesEngine as HysteresisRules;
use crate::geometry::homography::pixel_to_world;
use crate::geometry::rtree::IndiceZonas;
use crate::geometry::sat::poligonos_se_intersectan;
use crate::rules::engine::Command;

/// Umbral de limpieza de entidades: si no se ve un track_id por mas de esto
/// (medido en timestamp_ms del propio frame sensado, no reloj de CPU), se
/// descarta su estado de la FSM.
const STALE_ENTITY_TIMEOUT_MS: u64 = 2000;

/// Tamaño maximo del historial de posicion por entidad.
const POSITION_HISTORY_MAX_LEN: usize = 30;

/// Timeout de la zona critica (Critical -> EmergencyStop). Configurado aca
/// hasta que `config/rules.toml` exponga un campo dedicado para esto (ver
/// `fsm::transitions::RulesEngine`).
pub const CRITICAL_TIMEOUT_MS: u64 = 500;

/// Calibracion de camara por defecto: mapea el frame completo (1920x1080,
/// resolucion usada por `tools/vision-mock`) a un rectangulo de 10m x 5.625m
/// del piso de planta (mismo factor de escala que homography::tests).
/// Se reemplaza por la calibracion real una vez definido el procedimiento
/// de calibracion de camara en planta.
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

fn risk_state_str(state: RiskState) -> &'static str {
    match state {
        RiskState::Safe => "safe",
        RiskState::Approaching { .. } => "approaching",
        RiskState::Warning { .. } => "warning",
        RiskState::Critical { .. } => "critical",
        RiskState::EmergencyStop { .. } => "emergency_stop",
    }
}

/// Snapshot de una entidad tal como aparecio en este frame, para el mensaje
/// `"type":"frame"` que se publica a PULSE (independiente de si dispara una
/// alerta o no).
struct TrackSnapshot {
    track_id: u64,
    /// `[x_norm, y_norm, w_norm, h_norm]`, normalizado por el ancho/alto del
    /// propio frame (no un valor fijo): así funciona igual sin importar la
    /// resolucion real de la camara.
    bbox_norm: [f64; 4],
    state: &'static str,
    class_name: String,
    en_zona: bool,
}

fn bbox_normalizado(detection: &Detection, frame: &Frame) -> [f64; 4] {
    let b = detection.bounding_box();
    // .max(1.0) blinda contra frame_width/frame_height = 0 (frame corrupto
    // o pipeline Python mal configurado): sin esto, la division por cero da
    // f64::INFINITY, que serde_json serializa como `null` (JSON no tiene
    // Infinity), rompiendo el bbox en el frontend con [null,null,null,null].
    let ancho = (frame.frame_width as f64).max(1.0);
    let alto = (frame.frame_height as f64).max(1.0);
    [b.x_min / ancho, b.y_min / alto, (b.x_max - b.x_min) / ancho, (b.y_max - b.y_min) / alto]
}

/// Arma el mensaje `{"type":"frame", "ts", "tracks":[...]}` que se publica a
/// PULSE en CADA frame procesado, tenga o no alertas: representa el estado
/// completo de todas las entidades detectadas en ese frame, no solo las que
/// dispararon un comando.
fn build_frame_message(frame: &Frame, tracks: &[TrackSnapshot]) -> String {
    let tracks_json: Vec<Value> = tracks
        .iter()
        .map(|t| {
            let mut epp = Map::new();
            epp.insert(t.class_name.clone(), Value::Bool(t.en_zona));
            json!({
                "id": t.track_id,
                "bbox": t.bbox_norm,
                "state": t.state,
                "epp": Value::Object(epp),
            })
        })
        .collect();

    json!({
        "type": "frame",
        "ts": frame.timestamp_ms,
        "tracks": tracks_json,
    })
    .to_string()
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

/// Libera el enclavamiento de `EmergencyStop` cuando la zona que lo justifico
/// dejo de existir en la config (o dejo de ser roja).
///
/// `EmergencyStop` es un estado TERMINAL a proposito: que el operario salga
/// caminando de la zona no puede rearmar la maquina sola. Pero ese enclave se
/// sostiene sobre una premisa —"la zona `zone_id` es una zona roja"— y cuando
/// el operador BORRA esa zona del dashboard, la premisa desaparece.
///
/// Sin esto, borrar la zona dejaba a toda entidad ya enclavada marcada como en
/// zona de riesgo para siempre: la FSM nunca revisa `EmergencyStop`, asi que el
/// unico escape era que la persona desapareciera del frame >2s y el barrido de
/// entidades rancias la borrara. Con la persona quieta frente a la camara, el
/// estado quedaba pegado aunque ya no hubiera ni una sola zona configurada.
///
/// Esto NO es recuperacion automatica de un paro de emergencia: es soltar un
/// enclave huerfano. La liberacion la dispara una accion explicita del
/// operador sobre la config, no el mero paso del tiempo ni el movimiento de la
/// entidad. Si sigue dentro de OTRA zona roja, `update_state` la vuelve a
/// escalar en este mismo frame.
fn liberar_enclavamiento_huerfano(entity: &mut TrackedEntity, zonas: &IndiceZonas) {
    let RiskState::EmergencyStop { zone_id, .. } = entity.state else {
        return;
    };

    let premisa_vigente = zonas
        .zona_por_id(zone_id)
        .is_some_and(|z| z.riesgo == NivelDeRiesgo::Rojo);

    if !premisa_vigente {
        tracing::info!(
            track_id = entity.track_id,
            zone_id,
            "enclavamiento de emergency_stop liberado: su zona ya no existe en la config"
        );
        entity.state = RiskState::Safe;
    }
}

/// Resultado de procesar un frame: los eventos de alerta (solo cuando una
/// regla dispara un comando) y el mensaje de frame completo (siempre se
/// produce, tenga o no alertas — representa el estado de todas las
/// entidades detectadas en este frame).
pub struct FrameProcessingResult {
    pub alert_events: Vec<String>,
    pub frame_message: String,
}

/// Procesa un frame completo: homografia -> R-Tree -> SAT -> FSM -> reglas.
/// Devuelve los eventos de alerta ya serializados y el mensaje de frame
/// completo, listos para despachar a PULSE/BLACKBOX.
pub fn process_frame(
    frame: &Frame,
    homography: &Matrix3<f64>,
    entities: &mut HashMap<u64, TrackedEntity>,
    last_seen_ms: &mut HashMap<u64, u64>,
    shared: &SharedConfig,
    hysteresis_rules: &HysteresisRules,
) -> FrameProcessingResult {
    let mut events = Vec::new();
    let mut tracks = Vec::new();
    let mut detected_ids: HashSet<u64> = HashSet::new();

    let zones = match shared.zones.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de zonas envenenado, se descarta el frame");
            return FrameProcessingResult {
                alert_events: events,
                frame_message: build_frame_message(frame, &tracks),
            };
        }
    };
    let rule_engine = match shared.rules.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de reglas envenenado, se descarta el frame");
            return FrameProcessingResult {
                alert_events: events,
                frame_message: build_frame_message(frame, &tracks),
            };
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
        liberar_enclavamiento_huerfano(entity, &zones);

        let world_bbox = bounding_box_of(&polygon_world);
        let candidatas = zones.zonas_cercanas(&world_bbox);
        let confirmadas: Vec<&ZonaDeRiesgo> = candidatas
            .into_iter()
            .filter(|zona| poligonos_se_intersectan(&polygon_world, &zona.poligono))
            .collect();
        let zona_activa = zona_mas_severa(confirmadas);

        entity.update_state(zona_activa, hysteresis_rules, frame.timestamp_ms);

        tracks.push(TrackSnapshot {
            track_id: entity.track_id,
            bbox_norm: bbox_normalizado(detection, frame),
            state: risk_state_str(entity.state),
            class_name: detection.class_name.clone(),
            en_zona: zona_activa.is_some(),
        });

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
            liberar_enclavamiento_huerfano(entity, &zones);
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

    FrameProcessingResult {
        frame_message: build_frame_message(frame, &tracks),
        alert_events: events,
    }
}
