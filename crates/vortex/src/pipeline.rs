//! Cadena de decision pura: homografia -> R-Tree -> SAT -> FSM -> reglas.
//! Deliberadamente sin I/O de red, para poder testear la logica de negocio
//! completa sin sockets reales (ver `crates/vortex/tests/integration.rs`).

use std::collections::{HashMap, HashSet};
use std::env::VarError;

use common::config::RiskLevel;
use common::detection::{BBox, Detection, Frame};
use common::homography::{self, Matrix3, QuadPoints};
use common::messages::EvidenceEvent;
use serde_json::{Map, Value, json};

use crate::config::watcher::SharedConfig;
use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};
use crate::fsm::transitions::RulesEngine as HysteresisRules;
#[cfg(test)]
use crate::geometry::rtree::ZonesByCamera;
use crate::geometry::rtree::{IndexedZone, ZoneIndex};
use crate::geometry::sat::polygons_intersect;
use crate::incidents::{Authorization, IncidentTracker};
use crate::ppe::{self, GARMENTS, PpeStatus, Role};
use crate::rules::engine::Command;

/// Una entidad es un track de UNA camara: `(camera_id, track_id)`. Cada
/// proceso de vision numera sus tracks desde 1, asi que el track 3 de la
/// camara 1 y el track 3 de la camara 2 son dos personas distintas. Con
/// SENTINEL el `track_id` ya es global y el par sigue valiendo igual (ADR-15).
pub type EntityKey = (String, u64);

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

/// Tiempo seguido que una entidad tiene que estar afuera de su zona (o en una
/// de menor riesgo) para que la FSM baje su estado. La caja de YOLO oscila
/// varios pixeles por cuadro: con el borde de la caja sobre el borde de la
/// zona, la persona esta adentro la mitad de los cuadros, y sin tolerancia el
/// reloj de permanencia se reinicia en cada cuadro de afuera y nunca madura.
/// Una persona que sale de verdad tarda mas que esto; equivocarse hacia
/// arriba solo mantiene el estado escalado un segundo mas, que es el lado
/// seguro. No aplica a la ausencia (`ABSENT_GRACE_MS`).
pub const EXIT_GRACE_MS: u64 = 1000;

/// Calibracion de camara por defecto: mapea el frame completo (1920x1080,
/// resolucion usada por `tools/vision-mock`) a un rectangulo de 10m x 5.625m
/// del piso de planta (mismo factor de escala que homography::tests).
/// Se reemplaza por la calibracion real una vez definido el procedimiento
/// de calibracion de camara en planta.
pub const CALIBRATION_PIXEL_POINTS: QuadPoints =
    [(0.0, 0.0), (1920.0, 0.0), (1920.0, 1080.0), (0.0, 1080.0)];
pub const CALIBRATION_WORLD_POINTS: QuadPoints =
    [(0.0, 0.0), (10.0, 0.0), (10.0, 5.625), (0.0, 5.625)];

/// Variable de entorno que elige el modo de `ZoneTest`.
pub const ZONE_TEST_ENV: &str = "VORTEX_ZONE_TEST";

/// Que parte de una deteccion se compara contra las zonas para decidir si la
/// entidad esta adentro.
///
/// Hay dos modos porque la respuesta correcta depende de la calibracion de la
/// camara. Con una escala fija (la de `CALIBRATION_*`, sin perspectiva) la
/// caja entera se proyecta sin deformarse y coincide con lo que el operador
/// dibujo sobre la imagen. Con una calibracion real contra el piso, solo el
/// borde de abajo de la caja esta sobre ese plano: la cabeza se proyecta
/// metros mas alla y toca zonas ajenas (ADR-07).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZoneTest {
    /// La caja entera de la deteccion, con sus cuatro esquinas proyectadas.
    /// La entidad esta adentro si cualquier parte de su cuerpo toca la zona,
    /// tambien si pasa POR DELANTE de ella sin pisarla: sin calibracion no
    /// hay forma de distinguir los dos casos.
    ///
    /// Es el modo por defecto mientras ninguna camara este calibrada
    /// (VORTEX-24): el operador dibuja las zonas sobre la imagen y espera que
    /// sean regiones de la imagen.
    #[default]
    Box,
    /// La huella sobre el piso (`floor_footprint`): la entidad esta adentro
    /// solo si la pisa. Es el modo correcto con una calibracion real con
    /// perspectiva; con la escala fija, una zona dibujada sobre una pared o
    /// lejos del borde de abajo de la imagen no recibe a nadie.
    Footprint,
}

impl ZoneTest {
    /// Los valores que acepta `VORTEX_ZONE_TEST`, para el mensaje de error.
    pub const ACCEPTED: &'static str = "box (por defecto), footprint";

    pub fn as_str(self) -> &'static str {
        match self {
            ZoneTest::Box => "box",
            ZoneTest::Footprint => "footprint",
        }
    }

    /// Interpreta el resultado de leer `VORTEX_ZONE_TEST`.
    ///
    /// Recibe el `Result` de `std::env::var` tal cual para que la ausencia de
    /// la variable (modo por defecto) y un valor invalido se distingan aca y
    /// se puedan testear sin tocar el entorno del proceso. Solo se aceptan los
    /// nombres exactos: un valor con espacios o en mayusculas se rechaza en
    /// vez de adivinar que quiso decir el operador.
    pub fn from_env(value: Result<String, VarError>) -> Result<Self, String> {
        match value {
            Err(VarError::NotPresent) => Ok(ZoneTest::default()),
            Err(VarError::NotUnicode(raw)) => Err(format!(
                "{ZONE_TEST_ENV}={raw:?} no es valido; valores aceptados: {}",
                Self::ACCEPTED
            )),
            Ok(text) => match text.as_str() {
                "box" => Ok(ZoneTest::Box),
                "footprint" => Ok(ZoneTest::Footprint),
                _ => Err(format!(
                    "{ZONE_TEST_ENV}={text:?} no es valido; valores aceptados: {}",
                    Self::ACCEPTED
                )),
            },
        }
    }
}

/// Tolerancia de los terminos de perspectiva de la homografia, en 1/pixel.
///
/// Con 1e-6, el factor `w` de la division perspectiva cambia menos de un
/// 0,2 % de punta a punta de un frame de 1920 px: a efectos del motor es una
/// escala. Una camara inclinada real da terminos del orden de 1e-4 o mas, y
/// la escala de `CALIBRATION_*` da cero salvo error de redondeo del DLT.
const PERSPECTIVE_TOLERANCE: f64 = 1e-6;

/// Si la homografia tiene perspectiva, es decir, si su tercera fila no es
/// `[0, 0, 1]` (normalizada por el ultimo termino, con tolerancia).
///
/// Es la situacion en la que `ZoneTest::Box` deja de ser exacto: las esquinas
/// de arriba de la caja se proyectan lejos de la persona.
pub fn has_perspective(homography: &Matrix3) -> bool {
    let [h20, h21, h22] = homography[2];
    if h22.abs() < f64::EPSILON {
        return true;
    }
    (h20 / h22).abs() > PERSPECTIVE_TOLERANCE || (h21 / h22).abs() > PERSPECTIVE_TOLERANCE
}

/// Como se ubica una deteccion sobre el piso: la calibracion de la camara y
/// el modo con el que se la compara contra las zonas. Van juntos porque el
/// modo correcto depende de la calibracion (ver `ZoneTest`).
#[derive(Debug, Clone, Copy)]
pub struct FloorProjection {
    pub homography: Matrix3,
    pub zone_test: ZoneTest,
}

pub(crate) fn parse_entity_class(class_name: &str) -> Option<EntityClass> {
    EntityClass::from_name(class_name)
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
    /// Solo las personas: el estado de cada prenda de `GARMENTS` (ADR-16).
    ppe: Option<[PpeStatus; ppe::GARMENT_COUNT]>,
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

/// La caja entera de la deteccion proyectada al piso: sus cuatro esquinas,
/// en el mismo orden que en la imagen.
///
/// Con una calibracion sin perspectiva el resultado es exactamente la region
/// de la imagen que ocupa la persona, en metros. Con perspectiva, las
/// esquinas de arriba caen lejos (ver `ZoneTest`).
///
/// Devuelve `None` si alguna esquina se proyecta al horizonte.
fn box_polygon(detection: &Detection, homography: &Matrix3) -> Option<Vec<(f64, f64)>> {
    let b = detection.bounding_box();
    [
        (b.x_min, b.y_min),
        (b.x_max, b.y_min),
        (b.x_max, b.y_max),
        (b.x_min, b.y_max),
    ]
    .into_iter()
    .map(|(x, y)| homography::apply(homography, x, y))
    .collect()
}

/// El poligono de la deteccion que se compara contra las zonas, segun el modo.
fn detection_polygon(
    detection: &Detection,
    projection: &FloorProjection,
) -> Option<Vec<(f64, f64)>> {
    match projection.zone_test {
        ZoneTest::Box => box_polygon(detection, &projection.homography),
        ZoneTest::Footprint => floor_footprint(detection, &projection.homography),
    }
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

/// Entre las decisiones de las clases de una entidad, la que gana: la del
/// comando mas grave. `decisions` viene en el orden fijo de ADR-16, asi que en
/// un empate gana la primera.
fn command_severity(command: Command) -> u8 {
    match command {
        Command::EmergencyStop => 2,
        Command::Warning => 1,
    }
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
            let mut track = json!({
                "id": t.track_id,
                "bbox": t.bbox_norm,
                "state": t.state,
                "class": t.class_name,
                "epp": Value::Object(epp),
            });
            // Las cuatro claves siempre, una por fila de la tabla de prendas.
            if let (Some(statuses), Some(object)) = (&t.ppe, track.as_object_mut()) {
                let ppe: Map<String, Value> = GARMENTS
                    .iter()
                    .zip(statuses)
                    .map(|(garment, status)| (garment.name.to_string(), json!(status.as_str())))
                    .collect();
                object.insert("ppe".to_string(), Value::Object(ppe));
            }
            track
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
fn most_severe_zone(zones: Vec<&IndexedZone>) -> Option<&IndexedZone> {
    zones.into_iter().max_by_key(|z| severity(z.zone.risk))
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

/// Procesa un frame con el modo de zona por defecto (`ZoneTest::Box`), el
/// mismo con el que arranca el binario si no se define `VORTEX_ZONE_TEST`.
/// Ver `process_frame_with`.
pub fn process_frame(
    frame: &Frame,
    homography: &Matrix3,
    entities: &mut HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: &mut HashMap<EntityKey, u64>,
    shared: &SharedConfig,
    hysteresis_rules: &HysteresisRules,
    incidents: &mut IncidentTracker,
) -> FrameProcessingResult {
    let projection = FloorProjection {
        homography: *homography,
        zone_test: ZoneTest::default(),
    };
    process_frame_with(
        frame,
        &projection,
        entities,
        last_seen_ms,
        shared,
        hysteresis_rules,
        incidents,
    )
}

/// Procesa un frame completo: homografia -> R-Tree -> SAT -> FSM -> reglas
/// -> incidentes. Devuelve los mensajes de evidencia ya serializados y el
/// mensaje de frame completo, listos para despachar a PULSE/BLACKBOX.
pub fn process_frame_with(
    frame: &Frame,
    projection: &FloorProjection,
    entities: &mut HashMap<EntityKey, TrackedEntity>,
    last_seen_ms: &mut HashMap<EntityKey, u64>,
    shared: &SharedConfig,
    hysteresis_rules: &HysteresisRules,
    incidents: &mut IncidentTracker,
) -> FrameProcessingResult {
    let homography = &projection.homography;
    let mut events = Vec::new();
    let mut tracks = Vec::new();
    let mut detected_ids: HashSet<EntityKey> = HashSet::new();

    let all_zones = match shared.zones.read() {
        Ok(guard) => guard,
        Err(err) => {
            tracing::error!(%err, "lock de zonas envenenado, se descarta el frame");
            return FrameProcessingResult {
                evidence_events: events,
                frame_message: build_frame_message(frame, &tracks),
            };
        }
    };
    // Un cuadro se evalua solo contra las zonas con vista en SU camara.
    let zones = all_zones.for_camera(&frame.camera_id);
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

    // Que es cada caja del cuadro: una persona con su EPP, una falta suelta,
    // o una prenda que ya es de una persona y no es una entidad (ADR-16).
    let roles = ppe::associate(&frame.detections);

    for (detection, role) in frame.detections.iter().zip(&roles) {
        let observed = match role {
            Role::Person(observed) => Some(observed),
            Role::Loose => None,
            Role::Assigned | Role::Ignored => continue,
            Role::Other => {
                tracing::warn!(clase = %detection.class_name, "clase de deteccion desconocida, se ignora");
                continue;
            }
        };
        let Some(class) = parse_entity_class(&detection.class_name) else {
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

        // El punto de los pies alimenta el historial de posiciones en los dos
        // modos: el modo cambia que se compara contra las zonas, no donde se
        // considera que esta parada la entidad.
        let Some(polygon_world) = detection_polygon(detection, projection) else {
            tracing::warn!(
                track_id = detection.track_id,
                modo = projection.zone_test.as_str(),
                "poligono de la deteccion proyectado al horizonte, se ignora esta deteccion"
            );
            continue;
        };

        let key: EntityKey = (frame.camera_id.clone(), detection.track_id);
        last_seen_ms.insert(key.clone(), frame.timestamp_ms);
        detected_ids.insert(key.clone());
        let entity = entities
            .entry(key)
            .or_insert_with(|| TrackedEntity::new(detection.track_id, class));
        entity.class = class;
        entity.push_position(
            feet_world.0,
            feet_world.1,
            frame.timestamp_ms,
            POSITION_HISTORY_MAX_LEN,
        );
        release_orphaned_latch(entity, zones);

        // El EPP de la persona: lo que dice este cuadro se anota, y lo que no
        // dice se conserva `PPE_HOLD_MS` (las faltas no parpadean).
        let statuses = observed.map(|observed| {
            for (garment, status) in observed.iter().enumerate() {
                if let Some(status) = status {
                    entity.ppe.observe(garment, *status, frame.timestamp_ms);
                }
            }
            entity.ppe.statuses(frame.timestamp_ms)
        });

        let world_bbox = bounding_box_of(&polygon_world);
        let candidates = zones.nearby_zones(&world_bbox);
        let confirmed: Vec<&IndexedZone> = candidates
            .into_iter()
            .filter(|hit| polygons_intersect(&polygon_world, &hit.polygon))
            .collect();
        let active_zone = most_severe_zone(confirmed);

        entity.update_state(
            active_zone.map(|hit| &hit.zone),
            hysteresis_rules,
            frame.timestamp_ms,
        );

        tracks.push(TrackSnapshot {
            track_id: entity.track_id,
            bbox_norm: normalized_bbox(detection, frame),
            state: risk_state_str(entity.state),
            class_name: detection.class_name.clone(),
            in_zone: active_zone.is_some(),
            ppe: statuses,
        });

        let Some(hit) = active_zone else {
            continue;
        };
        let zone = &hit.zone;

        // Una persona se evalua con `person` y con la falta de cada prenda
        // `missing`; una falta suelta, solo con su clase. Gana el comando mas
        // grave y en empate el primero del orden fijo.
        let classes = match &statuses {
            Some(statuses) => ppe::evaluation_classes(statuses),
            None => vec![entity.class],
        };
        let decisions: Vec<_> = classes
            .into_iter()
            .filter_map(|class| {
                rule_engine
                    .evaluate_class_with_rule(entity, class, zone)
                    .map(|decision| (class, decision))
            })
            .collect();
        let Some(winner) = decisions.iter().reduce(|best, next| {
            if command_severity(next.1.command) > command_severity(best.1.command) {
                next
            } else {
                best
            }
        }) else {
            continue;
        };
        let violations: Vec<&str> = decisions
            .iter()
            .filter(|(class, _)| ppe::is_violation(*class))
            .map(|(class, _)| class.as_str())
            .collect();

        if let Some(opened) = incidents.on_authorized(Authorization {
            track_id: entity.track_id,
            zone_id: zone.id,
            zone,
            polygon: &hit.polygon,
            camera_id: &frame.camera_id,
            class: winner.0.as_str(),
            rule: winner.1.rule,
            command: command_to_str(winner.1.command),
            timestamp_ms: frame.timestamp_ms,
            violations: &violations,
        }) {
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
    // modelo). Toda entidad viva que dejo de verse (pasada la gracia de
    // ausencia) vuelve a Safe, en vez de quedar pausada indefinidamente hasta
    // el barrido de limpieza de 2s. No usa la tolerancia de salida de
    // `update_state`: "no se la ve" no es "se la ve afuera".
    //
    // Los tres barridos recorren SOLO las entidades de la camara de este
    // cuadro. El `timestamp_ms` de un cuadro es el reloj de su camara: medir
    // contra el con la hora de otra camara marcaria ausente, limpiaria o
    // cerraria a una persona que su propia camara sigue viendo.
    for (key, entity) in entities.iter_mut() {
        if key.0 != frame.camera_id || detected_ids.contains(key) {
            continue;
        }
        // "No vino en ESTE frame" no es "no se la ve": decide hace cuanto se
        // la vio por ultima vez, en el reloj de esta misma camara.
        let absent_ms = last_seen_ms
            .get(key)
            .map_or(u64::MAX, |seen| frame.timestamp_ms.saturating_sub(*seen));
        if absent_ms <= ABSENT_GRACE_MS {
            continue;
        }
        release_orphaned_latch(entity, zones);
        entity.mark_absent();
    }

    let stale: Vec<EntityKey> = last_seen_ms
        .iter()
        .filter(|&(key, &seen)| {
            key.0 == frame.camera_id
                && frame.timestamp_ms.saturating_sub(seen) > STALE_ENTITY_TIMEOUT_MS
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale {
        entities.remove(&key);
        last_seen_ms.remove(&key);
        tracing::info!(
            camera_id = %key.0,
            track_id = key.1,
            "entidad limpiada por inactividad (>2s sin verse)"
        );
    }

    // Despues del barrido de rancias, no antes: el motivo de cierre depende
    // de si la entidad sigue en `entities` (`left_zone`) o ya se borro
    // (`entity_lost`).
    for closed in incidents.sweep(frame.timestamp_ms, &frame.camera_id, entities) {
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

    #[test]
    fn parse_entity_class_knows_mask_and_coat_and_rejects_unknown() {
        assert_eq!(parse_entity_class("mask"), Some(EntityClass::Mask));
        assert_eq!(parse_entity_class("no_mask"), Some(EntityClass::NoMask));
        assert_eq!(parse_entity_class("coat"), Some(EntityClass::Coat));
        assert_eq!(parse_entity_class("no_coat"), Some(EntityClass::NoCoat));
        assert_eq!(parse_entity_class("gloves"), None);
    }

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

    // ---- Modo de prueba de zona (`ZoneTest`) ----
    //
    // Los tests de abajo usan la calibracion por defecto (`CALIBRATION_*`):
    // 192 px por metro en los dos ejes, sin perspectiva. Es la que corre hoy
    // en todas las camaras y la que hace exacto al modo `box`.

    /// Zona amarilla del piso entre (2; 1) y (6; 2,5) m, es decir, los pixeles
    /// x 384..1152, y 192..480 de un frame de 1920x1080.
    const ZONA_MODO_TOML: &str = r#"
        [[zones]]
        id = 7
        name = "zona_modo"
        risk = "yellow"
        dwell_time_ms = 500
        polygon = [[2.0, 1.0], [6.0, 1.0], [6.0, 2.5], [2.0, 2.5]]
    "#;

    fn config_con_zona_modo() -> SharedConfig {
        use crate::config::zones::load_zones_from_toml_str;
        use crate::rules::engine::RuleEngine;
        use std::sync::RwLock;

        let camaras = vec!["cam_modo".to_string()];
        let zonas =
            load_zones_from_toml_str(ZONA_MODO_TOML, &camaras).expect("zona de test valida");
        let reglas = RuleEngine::from_toml_str("").expect("tabla de reglas vacia valida");
        SharedConfig {
            rules: RwLock::new(reglas),
            zones: RwLock::new(ZonesByCamera::nuevo(&zonas, &camaras)),
        }
    }

    fn proyeccion(zone_test: ZoneTest) -> FloorProjection {
        FloorProjection {
            homography: compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
                .expect("calibracion por defecto valida"),
            zone_test,
        }
    }

    fn frame_con_persona(bbox: [f64; 4]) -> Frame {
        Frame {
            frame_id: 1,
            timestamp_ms: 1_000,
            camera_id: "cam_modo".to_string(),
            frame_width: 1920,
            frame_height: 1080,
            detections: vec![Detection {
                track_id: 42,
                class_id: 0,
                class_name: "person".to_string(),
                confidence: 0.9,
                bbox,
            }],
        }
    }

    /// Corre un frame con una persona en `bbox` y devuelve lo que el motor
    /// publica como `in_zone` para ella (el valor de `epp.person` del mensaje
    /// de frame) y la entidad que quedo en el estado del motor.
    fn procesar_en_modo(bbox: [f64; 4], zone_test: ZoneTest) -> (bool, TrackedEntity) {
        let shared = config_con_zona_modo();
        let reglas = HysteresisRules {
            critical_timeout_ms: CRITICAL_TIMEOUT_MS,
            exit_grace_ms: EXIT_GRACE_MS,
        };
        let mut entities = HashMap::new();
        let mut last_seen_ms = HashMap::new();
        let mut incidents = IncidentTracker::new();

        let result = process_frame_with(
            &frame_con_persona(bbox),
            &proyeccion(zone_test),
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &reglas,
            &mut incidents,
        );

        let mensaje: Value =
            serde_json::from_str(&result.frame_message).expect("mensaje de frame valido");
        let in_zone = mensaje["tracks"][0]["epp"]["person"]
            .as_bool()
            .expect("el track de la persona trae su in_zone");
        let entidad = entities
            .remove(&("cam_modo".to_string(), 42))
            .expect("la persona quedo registrada");
        (in_zone, entidad)
    }

    /// Caja de y 400..800 px (2,08..4,17 m): la parte de arriba entra en la
    /// zona (que llega hasta 2,5 m), los pies quedan 1,5 m mas abajo.
    const CAJA_TOCA_POR_ARRIBA: [f64; 4] = [700.0, 400.0, 780.0, 800.0];
    /// Caja de y 100..400 px: los pies, a 2,08 m, estan dentro de la zona.
    const PIES_ADENTRO: [f64; 4] = [700.0, 100.0, 780.0, 400.0];
    /// Caja en x 1500..1580 px (7,8..8,2 m): a la derecha de la zona (hasta 6 m).
    const LEJOS: [f64; 4] = [1500.0, 600.0, 1580.0, 1000.0];

    /// El caso por el que existe el modo `box`: la zona dibujada sobre la
    /// imagen toca el cuerpo de la persona pero no sus pies.
    #[test]
    fn una_caja_que_toca_la_zona_por_arriba_esta_adentro_en_box_y_afuera_en_footprint() {
        let (en_box, _) = procesar_en_modo(CAJA_TOCA_POR_ARRIBA, ZoneTest::Box);
        let (en_footprint, _) = procesar_en_modo(CAJA_TOCA_POR_ARRIBA, ZoneTest::Footprint);

        assert!(
            en_box,
            "en box la caja toca la zona: la persona esta adentro"
        );
        assert!(
            !en_footprint,
            "en footprint los pies estan a 4,17 m y la zona termina en 2,5 m: afuera"
        );
    }

    #[test]
    fn con_los_pies_dentro_de_la_zona_esta_adentro_en_los_dos_modos() {
        let (en_box, _) = procesar_en_modo(PIES_ADENTRO, ZoneTest::Box);
        let (en_footprint, _) = procesar_en_modo(PIES_ADENTRO, ZoneTest::Footprint);

        assert!(en_box, "box: los pies estan dentro de la zona");
        assert!(en_footprint, "footprint: los pies estan dentro de la zona");
    }

    #[test]
    fn lejos_de_la_zona_esta_afuera_en_los_dos_modos() {
        let (en_box, _) = procesar_en_modo(LEJOS, ZoneTest::Box);
        let (en_footprint, _) = procesar_en_modo(LEJOS, ZoneTest::Footprint);

        assert!(!en_box, "box: la caja esta a la derecha de la zona");
        assert!(
            !en_footprint,
            "footprint: los pies estan a la derecha de la zona"
        );
    }

    /// El modo cambia que se compara contra las zonas, no el seguimiento: la
    /// posicion que se guarda es la de los pies en los dos.
    #[test]
    fn el_historial_guarda_los_pies_en_los_dos_modos() {
        // Centro del borde de abajo: (740; 800) px = (3,854; 4,167) m.
        let pies = (740.0 / 192.0, 800.0 / 192.0);
        for modo in [ZoneTest::Box, ZoneTest::Footprint] {
            let (_, entidad) = procesar_en_modo(CAJA_TOCA_POR_ARRIBA, modo);
            let &(x, y, _) = entidad
                .position_history()
                .back()
                .expect("hay una posicion registrada");
            assert!(
                (x - pies.0).abs() < 1e-9 && (y - pies.1).abs() < 1e-9,
                "modo {}: se esperaba la posicion de los pies {pies:?}, quedo ({x}, {y})",
                modo.as_str()
            );
        }
    }

    /// `process_frame` sin modo explicito corre en `box`, igual que el binario
    /// sin `VORTEX_ZONE_TEST`.
    #[test]
    fn process_frame_usa_el_modo_por_defecto_box() {
        let shared = config_con_zona_modo();
        let reglas = HysteresisRules {
            critical_timeout_ms: CRITICAL_TIMEOUT_MS,
            exit_grace_ms: EXIT_GRACE_MS,
        };
        let mut entities = HashMap::new();
        let mut last_seen_ms = HashMap::new();
        let mut incidents = IncidentTracker::new();

        let result = process_frame(
            &frame_con_persona(CAJA_TOCA_POR_ARRIBA),
            &proyeccion(ZoneTest::Box).homography,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &reglas,
            &mut incidents,
        );
        let mensaje: Value =
            serde_json::from_str(&result.frame_message).expect("mensaje de frame valido");
        assert_eq!(mensaje["tracks"][0]["epp"]["person"], Value::Bool(true));
    }

    #[test]
    fn sin_la_variable_el_modo_es_box() {
        assert_eq!(
            ZoneTest::from_env(Err(VarError::NotPresent)),
            Ok(ZoneTest::Box)
        );
        assert_eq!(ZoneTest::default(), ZoneTest::Box);
    }

    #[test]
    fn los_valores_validos_eligen_su_modo() {
        assert_eq!(ZoneTest::from_env(Ok("box".to_string())), Ok(ZoneTest::Box));
        assert_eq!(
            ZoneTest::from_env(Ok("footprint".to_string())),
            Ok(ZoneTest::Footprint)
        );
    }

    /// Cualquier otro valor es un error que nombra los validos; `main` sale
    /// con codigo 1 ante ese error.
    #[test]
    fn cualquier_otro_valor_es_un_error_que_dice_cuales_valen() {
        for invalido in ["", "Box", "FOOTPRINT", " box", "box ", "huella", "1"] {
            let err = ZoneTest::from_env(Ok(invalido.to_string()))
                .expect_err(&format!("{invalido:?} no deberia aceptarse"));
            assert!(
                err.contains(ZONE_TEST_ENV) && err.contains("box") && err.contains("footprint"),
                "el error deberia nombrar la variable y los valores validos: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn un_valor_que_no_es_unicode_es_un_error() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![b'b', 0xff, b'x']);
        assert!(ZoneTest::from_env(Err(VarError::NotUnicode(raw))).is_err());
    }

    #[test]
    fn la_calibracion_por_defecto_no_tiene_perspectiva() {
        let h = compute(&CALIBRATION_PIXEL_POINTS, &CALIBRATION_WORLD_POINTS)
            .expect("calibracion por defecto valida");
        assert!(!has_perspective(&h), "tercera fila: {:?}", h[2]);
    }

    #[test]
    fn una_camara_inclinada_tiene_perspectiva() {
        let h = compute(&PISO_PIXEL, &PISO_MUNDO).expect("homografia valida");
        assert!(has_perspective(&h), "tercera fila: {:?}", h[2]);
    }

    #[test]
    fn una_tercera_fila_degenerada_cuenta_como_perspectiva() {
        let h: Matrix3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.0]];
        assert!(has_perspective(&h));
    }
}
