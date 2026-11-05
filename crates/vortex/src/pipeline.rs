//! Cadena de decision pura: homografia -> R-Tree -> SAT -> FSM -> reglas.
//! Deliberadamente sin I/O de red, para poder testear la logica de negocio
//! completa sin sockets reales (ver `crates/vortex/tests/integration.rs`).

use std::collections::{HashMap, HashSet};

use common::config::{RiskLevel, RiskZone};
use common::detection::{BBox, Detection, Frame};
use common::homography::{self, Matrix3, QuadPoints};
use common::messages::EvidenceEvent;
use serde_json::{Map, Value, json};

use crate::config::watcher::SharedConfig;
use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};
use crate::fsm::transitions::RulesEngine as HysteresisRules;
use crate::geometry::rtree::ZoneIndex;
use crate::geometry::sat::polygons_intersect;
use crate::incidents::{Authorization, IncidentTracker};
use crate::rules::engine::Command;

/// Umbral de limpieza de entidades: si no se ve un track_id por mas de esto
/// (medido en timestamp_ms del propio frame sensado, no reloj de CPU), se
/// descarta su estado de la FSM.
///
/// Es tambien el tiempo sin autorizaciones tras el cual se cierra un
/// incidente (`incidents::IncidentTracker`): una sola regla de tiempo en todo
/// el motor (ADR-14, seccion 4 bis).
pub const STALE_ENTITY_TIMEOUT_MS: u64 = 2000;

/// Cuanto puede faltar una entidad antes de que su FSM avance con `zone=None`
/// (es decir, antes de empezar a des-escalar).
///
/// NO puede ser cero. Con varias camaras los frames llegan intercalados, y
/// una entidad que solo ve la camara 1 esta ausente de TODOS los frames de la
/// camara 2. Tratar esa ausencia como "salio de la zona" des-escala la
/// entidad a Safe cada ~50 ms y su reloj de histeresis nunca madura: medido
/// con dos camaras, cero alertas en cinco minutos; apagando una, 461 alertas
/// en veinticinco segundos.
///
/// El valor supera el periodo de una camara (66 ms a 15 FPS) con margen para
/// jitter de red y para que el modelo pierda una deteccion suelta. Por encima
/// de esto si corresponde des-escalar: la entidad dejo de verse de verdad.
const ABSENT_GRACE_MS: u64 = 250;

/// Profundidad de la huella de una entidad sobre el piso, en metros.
///
/// El borde inferior del bounding box entrega el ANCHO real de la persona,
/// pero una sola camara no puede medir su PROFUNDIDAD: la dimension que se
/// aleja del lente queda comprimida en la imagen y no hay forma de
/// recuperarla sin una segunda vista. 0.35 m es la profundidad tipica del
/// cuerpo de un adulto de pie.
pub const FOOTPRINT_DEPTH_M: f64 = 0.35;

/// Ancho minimo de la huella, en metros.
///
/// Un bounding box degenerado (ancho cero, por una deteccion rota o un
/// recorte en el borde del frame) produciria un poligono sin area, que para
/// SAT no intersecta nada: la entidad se volveria invisible para el motor.
/// Fallar hacia una huella pequeña pero real es mas seguro que fallar hacia
/// ninguna.
pub const FOOTPRINT_MIN_WIDTH_M: f64 = 0.20;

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
pub const CALIBRATION_PIXEL_POINTS: QuadPoints =
    [(0.0, 0.0), (1920.0, 0.0), (1920.0, 1080.0), (0.0, 1080.0)];
pub const CALIBRATION_WORLD_POINTS: QuadPoints =
    [(0.0, 0.0), (10.0, 0.0), (10.0, 5.625), (0.0, 5.625)];

pub(crate) fn parse_entity_class(class_name: &str) -> Option<EntityClass> {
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

/// Serializa un mensaje de evidencia con el contrato de `common::messages` y
/// lo agrega a `events`. Si la serializacion falla, el mensaje se pierde pero
/// el cuadro se sigue procesando: un error aca no puede frenar el motor.
fn push_evidence(events: &mut Vec<String>, event: &EvidenceEvent) {
    match serde_json::to_string(event) {
        Ok(json) => events.push(json),
        Err(err) => tracing::error!(%err, ?event, "no se pudo serializar el mensaje de evidencia"),
    }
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
    in_zone: bool,
}

/// Construye la HUELLA de una entidad sobre el piso de planta.
///
/// Proyecta unicamente el borde inferior del bounding box —el unico que esta
/// sobre el plano calibrado— y le da profundidad perpendicular para formar un
/// rectangulo. El resultado refleja el ancho verdadero de la persona: si
/// extiende los brazos, el bbox se ensancha, el borde inferior se ensancha y
/// la huella crece.
///
/// Devuelve `None` si alguno de los dos extremos se proyecta al horizonte, que
/// es como la homografia expresa "ese pixel no corresponde a ningun punto del
/// piso" (ver `geometry::homography`).
fn floor_footprint(detection: &Detection, homography: &Matrix3) -> Option<Vec<(f64, f64)>> {
    let ((left_px, left_py), (right_px, right_py)) = detection.bottom_edge();
    let left = homography::apply(homography, left_px, left_py)?;
    let right = homography::apply(homography, right_px, right_py)?;

    let (dx, dy) = (right.0 - left.0, right.1 - left.1);
    let width = dx.hypot(dy);

    // Direccion del ancho y su perpendicular (la profundidad). Con un ancho
    // degenerado no hay perpendicular definida: se toman ejes arbitrarios, que
    // para un rectangulo centrado dan el mismo resultado.
    let (ux, uy, px, py) = if width > f64::EPSILON {
        (dx / width, dy / width, -dy / width, dx / width)
    } else {
        (1.0, 0.0, 0.0, 1.0)
    };

    // Se ensancha simetricamente hasta el minimo, sin mover el centro.
    let grow = ((FOOTPRINT_MIN_WIDTH_M - width) / 2.0).max(0.0);
    let (ax, ay) = (left.0 - ux * grow, left.1 - uy * grow);
    let (bx, by) = (right.0 + ux * grow, right.1 + uy * grow);

    let half = FOOTPRINT_DEPTH_M / 2.0;
    Some(vec![
        (ax - px * half, ay - py * half),
        (bx - px * half, by - py * half),
        (bx + px * half, by + py * half),
        (ax + px * half, ay + py * half),
    ])
}

fn normalized_bbox(detection: &Detection, frame: &Frame) -> [f64; 4] {
    let b = detection.bounding_box();
    // .max(1.0) blinda contra frame_width/frame_height = 0 (frame corrupto
    // o pipeline Python mal configurado): sin esto, la division por cero da
    // f64::INFINITY, que serde_json serializa como `null` (JSON no tiene
    // Infinity), rompiendo el bbox en el frontend con [null,null,null,null].
    let ancho = (frame.frame_width as f64).max(1.0);
    let alto = (frame.frame_height as f64).max(1.0);
    [
        b.x_min / ancho,
        b.y_min / alto,
        (b.x_max - b.x_min) / ancho,
        (b.y_max - b.y_min) / alto,
    ]
}

/// Arma el mensaje `{"type":"frame", "ts", "camera_id", "tracks":[...]}` que
/// se publica a PULSE en CADA frame procesado, tenga o no alertas: representa
/// el estado completo de todas las entidades detectadas en ese frame, no solo
/// las que dispararon un comando.
///
/// `camera_id` va en el mensaje y no en cada track porque un frame viene de
/// UNA sola camara: todos sus tracks comparten origen. Sin ese campo el
/// dashboard no puede saber sobre que imagen dibujar cada caja, y con varias
/// camaras termina pintando las detecciones de todas sobre una sola.
fn build_frame_message(frame: &Frame, tracks: &[TrackSnapshot]) -> String {
    let tracks_json: Vec<Value> = tracks
        .iter()
        .map(|t| {
            let mut epp = Map::new();
            epp.insert(t.class_name.clone(), Value::Bool(t.in_zone));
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
        "camera_id": frame.camera_id,
        "tracks": tracks_json,
    })
    .to_string()
}

fn severity(risk: RiskLevel) -> u8 {
    match risk {
        RiskLevel::Red => 2,
        RiskLevel::Yellow => 1,
        RiskLevel::Green => 0,
    }
}

/// Entre las zonas cuyo poligono realmente intersecta (confirmado por SAT),
/// elige la de mayor severidad. Una zona roja anidada dentro de un perimetro
/// amarillo siempre prevalece sobre el perimetro que la contiene.
fn most_severe_zone(zones: Vec<&RiskZone>) -> Option<&RiskZone> {
    zones.into_iter().max_by_key(|z| severity(z.risk))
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

    BBox {
        x_min,
        y_min,
        x_max,
        y_max,
    }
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
fn release_orphaned_latch(entity: &mut TrackedEntity, zones: &ZoneIndex) {
    let RiskState::EmergencyStop { zone_id, .. } = entity.state else {
        return;
    };

    let premisa_vigente = zones
        .zone_by_id(zone_id)
        .is_some_and(|z| z.risk == RiskLevel::Red);

    if !premisa_vigente {
        tracing::info!(
            track_id = entity.track_id,
            zone_id,
            "enclavamiento de emergency_stop liberado: su zona ya no existe en la config"
        );
        entity.state = RiskState::Safe;
    }
}

/// Resultado de procesar un frame: los mensajes de evidencia ya serializados
/// (`incident_opened` al abrir un incidente e `incident_closed` al cerrarlo,
/// ver `common::messages`) y el mensaje de frame completo, que se produce
/// siempre y representa el estado de todas las entidades detectadas.
pub struct FrameProcessingResult {
    pub evidence_events: Vec<String>,
    pub frame_message: String,
}

/// Procesa un frame completo: homografia -> R-Tree -> SAT -> FSM -> reglas
/// -> incidentes. Devuelve los mensajes de evidencia ya serializados y el
/// mensaje de frame completo, listos para despachar a PULSE/BLACKBOX.
pub fn process_frame(
    frame: &Frame,
    homography: &Matrix3,
    entities: &mut HashMap<u64, TrackedEntity>,
    last_seen_ms: &mut HashMap<u64, u64>,
    shared: &SharedConfig,
    hysteresis_rules: &HysteresisRules,
    incidents: &mut IncidentTracker,
) -> FrameProcessingResult {
    let mut events = Vec::new();
    let mut tracks = Vec::new();
    let mut detected_ids: HashSet<u64> = HashSet::new();

    let zones = match shared.zones.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de zonas envenenado, se descarta el frame");
            return FrameProcessingResult {
                evidence_events: events,
                frame_message: build_frame_message(frame, &tracks),
            };
        }
    };
    let rule_engine = match shared.rules.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de reglas envenenado, se descarta el frame");
            return FrameProcessingResult {
                evidence_events: events,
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
        let Some(feet_world) = homography::apply(homography, feet_px, feet_py) else {
            tracing::warn!(
                track_id = detection.track_id,
                "punto de pies proyectado al horizonte, se ignora esta deteccion"
            );
            continue;
        };

        let Some(polygon_world) = floor_footprint(detection, homography) else {
            tracing::warn!(
                track_id = detection.track_id,
                "huella proyectada al horizonte, se ignora esta deteccion"
            );
            continue;
        };

        last_seen_ms.insert(detection.track_id, frame.timestamp_ms);
        detected_ids.insert(detection.track_id);
        let entity = entities
            .entry(detection.track_id)
            .or_insert_with(|| TrackedEntity::new(detection.track_id, class));
        entity.class = class;
        entity.push_position(
            feet_world.0,
            feet_world.1,
            frame.timestamp_ms,
            POSITION_HISTORY_MAX_LEN,
        );
        release_orphaned_latch(entity, &zones);

        let world_bbox = bounding_box_of(&polygon_world);
        let candidates = zones.nearby_zones(&world_bbox);
        let confirmed: Vec<&RiskZone> = candidates
            .into_iter()
            .filter(|zone| polygons_intersect(&polygon_world, &zone.polygon))
            .collect();
        let active_zone = most_severe_zone(confirmed);

        entity.update_state(active_zone, hysteresis_rules, frame.timestamp_ms);

        tracks.push(TrackSnapshot {
            track_id: entity.track_id,
            bbox_norm: normalized_bbox(detection, frame),
            state: risk_state_str(entity.state),
            class_name: detection.class_name.clone(),
            in_zone: active_zone.is_some(),
        });

        if let Some(zone) = active_zone
            && let Some(decision) = rule_engine.evaluate_with_rule(entity, zone)
            && let Some(opened) = incidents.on_authorized(Authorization {
                track_id: entity.track_id,
                zone_id: zone.id,
                camera_id: &frame.camera_id,
                class: entity.class.as_str(),
                rule: decision.rule,
                command: command_to_str(decision.command),
                timestamp_ms: frame.timestamp_ms,
            })
        {
            tracing::info!(
                "[ALERTA] incidente {} abierto: track_id={} en zone={} -> accion={}",
                opened.incident_id,
                entity.track_id,
                zone.id,
                opened.command
            );
            push_evidence(&mut events, &EvidenceEvent::IncidentOpened(opened));
        }
    }

    // El reloj de histeresis de una entidad NUNCA debe congelarse por un
    // frame sin detecciones (oclusion, falso negativo momentaneo del
    // modelo). Toda entidad viva que no aparecio en este frame igual
    // avanza su FSM con zone=None, para que su estado pueda madurar
    // (o des-escalar) respecto al timestamp_ms real, en vez de quedar
    // pausada indefinidamente hasta el barrido de limpieza de 2s.
    for (track_id, entity) in entities.iter_mut() {
        if detected_ids.contains(track_id) {
            continue;
        }
        // "No vino en ESTE frame" no es "no se la ve": con varias camaras el
        // frame de una no dice nada sobre lo que ve la otra. Lo que decide es
        // hace cuanto se la vio por ultima vez, venga de donde venga.
        let absent_ms = last_seen_ms
            .get(track_id)
            .map_or(u64::MAX, |seen| frame.timestamp_ms.saturating_sub(*seen));
        if absent_ms <= ABSENT_GRACE_MS {
            continue;
        }
        release_orphaned_latch(entity, &zones);
        entity.update_state(None, hysteresis_rules, frame.timestamp_ms);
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

    // Despues del barrido de rancias, no antes: el motivo de cierre depende
    // de si la entidad sigue en `entities` (`left_zone`) o ya se borro
    // (`entity_lost`).
    for closed in incidents.sweep(frame.timestamp_ms, entities) {
        tracing::info!(
            "[ALERTA] incidente {} cerrado: motivo={:?}, ultima autorizacion={}",
            closed.incident_id,
            closed.reason,
            closed.timestamp_ms
        );
        push_evidence(&mut events, &EvidenceEvent::IncidentClosed(closed));
    }

    FrameProcessingResult {
        frame_message: build_frame_message(frame, &tracks),
        evidence_events: events,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::homography::compute;

    /// Camara inclinada mirando el piso: el rectangulo del piso se ve como un
    /// TRAPECIO (borde cercano ancho abajo, borde lejano angosto arriba). Es la
    /// unica forma de exponer el defecto: la calibracion de referencia del
    /// modulo mapea rectangulo a rectangulo y no tiene perspectiva.
    const PISO_PIXEL: QuadPoints = [
        (200.0, 1000.0),
        (1720.0, 1000.0),
        (1200.0, 400.0),
        (720.0, 400.0),
    ];
    const PISO_MUNDO: QuadPoints = [(0.0, 0.0), (10.0, 0.0), (10.0, 8.0), (0.0, 8.0)];

    fn persona_en(x: f64, y: f64) -> (Detection, Matrix3) {
        let p2w = compute(&PISO_PIXEL, &PISO_MUNDO).expect("homografia valida");
        let w2p = compute(&PISO_MUNDO, &PISO_PIXEL).expect("inversa valida");
        let pies = homography::apply(&w2p, x, y).expect("el punto cae en el frame");
        let det = Detection {
            track_id: 1,
            class_id: 0,
            class_name: "person".to_string(),
            confidence: 0.9,
            bbox: [pies.0 - 40.0, pies.1 - 300.0, pies.0 + 40.0, pies.1],
        };
        (det, p2w)
    }

    fn extremos(poly: &[(f64, f64)]) -> (f64, f64, f64, f64) {
        let xs: Vec<f64> = poly.iter().map(|p| p.0).collect();
        let ys: Vec<f64> = poly.iter().map(|p| p.1).collect();
        (
            xs.iter().cloned().fold(f64::INFINITY, f64::min),
            xs.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            ys.iter().cloned().fold(f64::INFINITY, f64::min),
            ys.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
        )
    }

    /// La huella queda donde la persona esta PARADA y con tamaño de persona.
    #[test]
    fn la_huella_queda_a_los_pies_bajo_perspectiva_real() {
        let (det, h) = persona_en(3.0, 2.0);
        let huella = floor_footprint(&det, &h).expect("la huella cae dentro del piso");

        let (x_min, x_max, y_min, y_max) = extremos(&huella);
        let centro = ((x_min + x_max) / 2.0, (y_min + y_max) / 2.0);

        assert!(
            (centro.0 - 3.0).abs() < 0.05 && (centro.1 - 2.0).abs() < 0.05,
            "la huella deberia centrarse en los pies (3.0, 2.0), quedo en {centro:?}"
        );
        assert!(
            x_max - x_min < 1.0 && y_max - y_min < 1.0,
            "una persona no mide mas de un metro de huella: {:.2} x {:.2}",
            x_max - x_min,
            y_max - y_min
        );
    }

    /// El porque del cambio, dejado como test para que no se reintroduzca:
    /// la homografia del piso solo vale para puntos DEL piso.
    #[test]
    fn proyectar_el_techo_del_bbox_aterriza_metros_lejos_de_la_persona() {
        let (det, h) = persona_en(3.0, 2.0);
        let b = det.bounding_box();

        // Esquina superior izquierda: la cabeza, a ~1.75 m del suelo.
        let techo = homography::apply(&h, b.x_min, b.y_min).expect("se proyecta a algun lado");
        let lejania = (techo.1 - 2.0).abs();

        assert!(
            lejania > 5.0,
            "se esperaba que el techo del bbox cayera lejos de los pies, cayo a {lejania:.2} m"
        );
    }

    /// La regresion que importa: antes, el cuadrilatero estirado hacia el
    /// horizonte intersectaba zonas donde la persona NO estaba parada.
    #[test]
    fn una_persona_fuera_de_la_zona_ya_no_la_intersecta() {
        use crate::geometry::sat::polygons_intersect;

        let (det, h) = persona_en(3.0, 2.0);
        let huella = floor_footprint(&det, &h).expect("huella valida");

        // Franja del piso entre 4 m y 7 m: la persona esta a 2 m, fuera de ella.
        let zona = vec![(0.0, 4.0), (10.0, 4.0), (10.0, 7.0), (0.0, 7.0)];

        assert!(
            !polygons_intersect(&huella, &zona),
            "la persona esta parada a 2 m y la zona empieza a 4 m: no deberia intersectar"
        );

        // Y el metodo viejo si la intersectaba: se deja asentado el defecto.
        let b = det.bounding_box();
        let estirado = vec![
            homography::apply(&h, b.x_min, b.y_min).unwrap(),
            homography::apply(&h, b.x_max, b.y_min).unwrap(),
            homography::apply(&h, b.x_max, b.y_max).unwrap(),
            homography::apply(&h, b.x_min, b.y_max).unwrap(),
        ];
        assert!(
            polygons_intersect(&estirado, &zona),
            "precondicion del test: el metodo viejo SI cruzaba la zona"
        );
    }

    /// Un bbox degenerado no puede volver invisible a la entidad.
    #[test]
    fn un_bbox_sin_ancho_igual_produce_una_huella_con_area() {
        let (mut det, h) = persona_en(5.0, 3.0);
        det.bbox[2] = det.bbox[0]; // ancho cero

        let huella = floor_footprint(&det, &h).expect("huella valida");
        let (x_min, x_max, y_min, y_max) = extremos(&huella);

        assert!(
            x_max - x_min >= FOOTPRINT_MIN_WIDTH_M - 1e-9 && y_max - y_min > 0.0,
            "se esperaba una huella con area, quedo {:.3} x {:.3}",
            x_max - x_min,
            y_max - y_min
        );
    }
}
