//! Ciclo de vida de los incidentes: cuando abre y cuando cierra cada uno
//! (ADR-14, seccion 4 bis).
//!
//! Un incidente es una persona, en una zona, incumpliendo una regla. Se
//! identifica por `(camera_id, track_id, zone_id, regla)` y existe mientras la
//! regla siga autorizando un comando para esa combinacion. La camara es parte
//! de la clave porque una entidad es un track de una camara (ADR-15): una
//! persona vista por dos camaras en una zona compartida abre dos incidentes.
//!
//! - abre la primera vez que `RuleEngine::evaluate_with_rule` autoriza un
//!   comando para la combinacion;
//! - cada autorizacion siguiente lo mantiene abierto y actualiza la hora de
//!   la ultima autorizacion, sin emitir nada;
//! - cierra cuando pasan mas de `STALE_ENTITY_TIMEOUT_MS` desde la ultima
//!   autorizacion, medidos con el `timestamp_ms` de los cuadros. Es el mismo
//!   tiempo con el que el motor borra una entidad que no ve: una sola regla
//!   de tiempo en todo el motor.
//!
//! El cierre lleva la hora de la ultima autorizacion, no la del cuadro en que
//! se decide cerrar, para que la duracion registrada sea la real. El motivo
//! es `entity_lost` si el barrido de rancias ya borro la entidad, y
//! `left_zone` si sigue rastreada.
//!
//! Que la persona falte en un cuadro no cierra nada, y el cuadro de una camara
//! solo puede cerrar incidentes de esa camara: su `timestamp_ms` es el reloj
//! de esa camara y no dice nada de lo que ve la otra (VORTEX-26, VORTEX-89). Pasar de una
//! zona amarilla a una roja son dos incidentes, porque cambia la clave.
//!
//! Una persona sin casco y sin chaleco es UN incidente (ADR-16): la entidad es
//! la persona y la regla ganadora es una sola. Lo que le falta va en
//! `violations`. Si mientras el incidente esta abierto aparece otra falta que
//! no cambia la regla ganadora, el incidente sigue siendo el mismo y la falta
//! se suma a su lista, que sale en el cierre. Si la nueva falta SI cambia la
//! regla ganadora (por ejemplo, falta primero el chaleco y despues el casco, y
//! gana `no_helmet`), la clave cambia y es otro incidente: el motor ya se
//! comporta asi cuando cambia la regla ganadora, y no se inventa otro
//! comportamiento (VORTEX-91, hallazgo).
//!
//! Los incidentes viven solo en esta memoria. Si VORTEX se cae con uno
//! abierto, su cierre no lo manda VORTEX: al volver a arrancar anuncia
//! `engine_started` (ver `network::announce_engine_started`), y BLACKBOX y
//! PULSE cierran los que tenian abiertos con `engine_restarted` (VORTEX-63).
//!
//! Los motivos `config_changed` (VORTEX-50) y `engine_stopped` (VORTEX-49)
//! todavia no existen. Mientras tanto, borrar una zona o cambiar la regla
//! ganadora cierra el incidente con `left_zone` a los 2 s. El incidente de una
//! camara que deja de mandar cuadros es otro caso, de VORTEX-49.

use std::collections::HashMap;

use common::config::RiskZone;
use common::messages::{CloseReason, IncidentClosed, IncidentOpened, ZoneSnapshot};
use uuid::Uuid;

use crate::fsm::states::TrackedEntity;
use crate::pipeline::{EntityKey, STALE_ENTITY_TIMEOUT_MS};
use crate::ppe::violation_rank;

/// Lo que identifica a un incidente.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IncidentKey {
    camera_id: String,
    track_id: u64,
    zone_id: u32,
    rule: String,
}

#[derive(Debug, Clone)]
struct OpenIncident {
    incident_id: String,
    last_authorized_ms: u64,
    /// Todas las faltas vistas desde que abrio, sin repetir y en el orden
    /// fijo de ADR-16.
    violations: Vec<String>,
}

impl OpenIncident {
    fn add_violations(&mut self, seen: &[&str]) {
        for name in seen {
            if !self.violations.iter().any(|v| v == name) {
                self.violations.push((*name).to_string());
            }
        }
        self.violations.sort_by_key(|v| violation_rank(v));
    }
}

/// Una autorizacion de comando, tal como la resolvio el motor en un cuadro.
#[derive(Debug, Clone, Copy)]
pub struct Authorization<'a> {
    pub track_id: u64,
    pub zone_id: u32,
    /// La zona `zone_id` con la geometria con la que el motor evaluo ESTE
    /// cuadro. Tiene que salir de la misma instantanea de zonas que dio la
    /// autorizacion: si se releyera despues, una recarga en caliente
    /// intermedia haria que el incidente guarde una zona que no evaluo.
    pub zone: &'a RiskZone,
    /// El poligono de la vista de `zone` en la camara `camera_id`: el que el
    /// motor uso en este cuadro y el que se guarda en la copia del incidente.
    pub polygon: &'a [(f64, f64)],
    pub camera_id: &'a str,
    pub class: &'a str,
    pub rule: &'a str,
    pub command: &'a str,
    pub timestamp_ms: u64,
    /// Las faltas que tuvieron una regla con comando en ESTE cuadro (no solo
    /// la ganadora), en el orden fijo de ADR-16. Vacio si la ganadora no es
    /// una falta.
    pub violations: &'a [&'a str],
}

/// Incidentes abiertos del motor. Vive mientras vive el proceso de VORTEX.
#[derive(Debug, Default)]
pub struct IncidentTracker {
    open: HashMap<IncidentKey, OpenIncident>,

    /// Cierres decididos fuera del barrido, pendientes de entregar en el
    /// proximo `sweep`. Ver `on_authorized`.
    pending_closed: Vec<IncidentClosed>,
}

/// `true` si ya pasaron mas de `STALE_ENTITY_TIMEOUT_MS` desde la ultima
/// autorizacion. Exactamente 2000 ms todavia no vence.
fn expired(last_authorized_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_authorized_ms) > STALE_ENTITY_TIMEOUT_MS
}

impl IncidentTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cantidad de incidentes abiertos. El latido de VORTEX-49 la va a
    /// informar como `incidents_open`.
    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Registra una autorizacion. Devuelve el `IncidentOpened` solo cuando la
    /// autorizacion abre un incidente nuevo; si ya habia uno abierto para la
    /// misma clave, lo mantiene abierto y devuelve `None`.
    ///
    /// Caso borde: si el incidente existente ya vencio pero no hubo ningun
    /// cuadro que corriera el barrido (por ejemplo, el pipeline de vision
    /// estuvo trabado mas de 2 s), se cierra aca con `left_zone`, porque la
    /// entidad sigue en el motor, y se abre uno nuevo. El cierre se entrega
    /// en el proximo `sweep`, que `process_frame` corre al final del mismo
    /// cuadro.
    pub fn on_authorized(&mut self, auth: Authorization<'_>) -> Option<IncidentOpened> {
        let key = IncidentKey {
            camera_id: auth.camera_id.to_string(),
            track_id: auth.track_id,
            zone_id: auth.zone_id,
            rule: auth.rule.to_string(),
        };

        if let Some(incident) = self.open.get_mut(&key) {
            if !expired(incident.last_authorized_ms, auth.timestamp_ms) {
                // `max` y no asignacion directa: con varias camaras los
                // cuadros pueden llegar con relojes levemente desfasados, y la
                // ultima autorizacion no puede retroceder.
                incident.last_authorized_ms = incident.last_authorized_ms.max(auth.timestamp_ms);
                incident.add_violations(auth.violations);
                return None;
            }
            self.pending_closed.push(IncidentClosed {
                incident_id: incident.incident_id.clone(),
                timestamp_ms: incident.last_authorized_ms,
                reason: CloseReason::LeftZone,
                violations: incident.violations.clone(),
            });
        }

        // UUID v7: unico aunque VORTEX se reinicie (los track_id vuelven a
        // empezar de 1 en cada arranque) y ordenable por tiempo.
        let incident_id = Uuid::now_v7().to_string();
        let mut incident = OpenIncident {
            incident_id: incident_id.clone(),
            last_authorized_ms: auth.timestamp_ms,
            violations: Vec::new(),
        };
        incident.add_violations(auth.violations);
        let violations = incident.violations.clone();
        self.open.insert(key, incident);

        Some(IncidentOpened {
            incident_id,
            track_id: auth.track_id,
            zone_id: auth.zone_id,
            camera_id: auth.camera_id.to_string(),
            class: auth.class.to_string(),
            rule: auth.rule.to_string(),
            command: auth.command.to_string(),
            timestamp_ms: auth.timestamp_ms,
            zone: Some(ZoneSnapshot {
                name: auth.zone.name.clone(),
                risk: auth.zone.risk,
                polygon: auth.polygon.to_vec(),
            }),
            violations,
        })
    }

    /// Cierra los incidentes vencidos a la hora `now_ms` del cuadro actual.
    ///
    /// `entities` tiene que ser el mapa ya barrido de entidades rancias: si la
    /// entidad de un incidente ya no esta, el motivo es `entity_lost`. Por eso
    /// `process_frame` llama a esta funcion despues de ese barrido.
    ///
    /// Los cierres salen ordenados por hora y despues por `incident_id`, para
    /// que el orden del log no dependa del orden interno del `HashMap`.
    pub fn sweep(
        &mut self,
        now_ms: u64,
        camera_id: &str,
        entities: &HashMap<EntityKey, TrackedEntity>,
    ) -> Vec<IncidentClosed> {
        let mut closed = std::mem::take(&mut self.pending_closed);

        self.open.retain(|key, incident| {
            // `now_ms` es el reloj de la camara del cuadro: no dice nada de
            // los incidentes de otra camara.
            if key.camera_id != camera_id {
                return true;
            }
            if !expired(incident.last_authorized_ms, now_ms) {
                return true;
            }
            let reason = if entities.contains_key(&(key.camera_id.clone(), key.track_id)) {
                CloseReason::LeftZone
            } else {
                CloseReason::EntityLost
            };
            closed.push(IncidentClosed {
                incident_id: incident.incident_id.clone(),
                timestamp_ms: incident.last_authorized_ms,
                reason,
                violations: incident.violations.clone(),
            });
            false
        });

        closed.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| a.incident_id.cmp(&b.incident_id))
        });
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsm::states::EntityClass;

    const CAM: &str = "cam_industrial_01";
    const TEST_POLYGON: [(f64, f64); 4] = [(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)];

    /// La zona que las autorizaciones de estos tests dicen haber evaluado.
    fn test_zone() -> &'static RiskZone {
        static ZONE: std::sync::OnceLock<RiskZone> = std::sync::OnceLock::new();
        ZONE.get_or_init(|| RiskZone {
            id: 3,
            name: "Prensa 3".to_string(),
            views: vec![common::config::ZoneView {
                camera_id: CAM.to_string(),
                polygon: TEST_POLYGON.to_vec(),
            }],
            risk: common::config::RiskLevel::Red,
            dwell_time_ms: 1000,
        })
    }

    fn auth(track_id: u64, zone_id: u32, rule: &str, timestamp_ms: u64) -> Authorization<'_> {
        Authorization {
            track_id,
            zone_id,
            zone: test_zone(),
            polygon: &TEST_POLYGON,
            camera_id: CAM,
            class: "no_helmet",
            rule,
            command: "emergency_stop",
            timestamp_ms,
            violations: &[],
        }
    }

    fn alive(track_ids: &[u64]) -> HashMap<EntityKey, TrackedEntity> {
        alive_in(CAM, track_ids)
    }

    fn alive_in(camera_id: &str, track_ids: &[u64]) -> HashMap<EntityKey, TrackedEntity> {
        track_ids
            .iter()
            .map(|&id| {
                (
                    (camera_id.to_string(), id),
                    TrackedEntity::new(id, EntityClass::NoHelmet),
                )
            })
            .collect()
    }

    fn auth_in<'a>(camera_id: &'a str, track_id: u64, timestamp_ms: u64) -> Authorization<'a> {
        Authorization {
            camera_id,
            ..auth(track_id, 3, "no_helmet_red_emergency", timestamp_ms)
        }
    }

    #[test]
    fn the_same_track_and_zone_in_two_cameras_are_two_incidents() {
        let mut tracker = IncidentTracker::new();

        let a = tracker
            .on_authorized(auth_in("cam_a", 1, 1000))
            .expect("abre en A");
        let b = tracker
            .on_authorized(auth_in("cam_b", 1, 1000))
            .expect("abre en B");

        assert_ne!(a.incident_id, b.incident_id);
        assert_eq!((a.zone_id, b.zone_id), (3, 3));
        assert_eq!(
            (a.camera_id.as_str(), b.camera_id.as_str()),
            ("cam_a", "cam_b")
        );
        assert_eq!(tracker.open_count(), 2);
        // Una autorizacion nueva de A mantiene el de A y no abre otro.
        assert!(tracker.on_authorized(auth_in("cam_a", 1, 1100)).is_none());
        assert_eq!(tracker.open_count(), 2);
    }

    #[test]
    fn a_sweep_of_one_camera_never_closes_the_incident_of_another() {
        for skew in [-10_000i64, 0, 10_000] {
            let mut tracker = IncidentTracker::new();
            tracker
                .on_authorized(auth_in("cam_b", 1, 100_000))
                .expect("abre en B");

            // Los cuadros de A van muy por delante (o por detras) del reloj de B.
            let now_a = (100_000 + STALE_ENTITY_TIMEOUT_MS * 5) as i64 + skew;
            let closed = tracker.sweep(now_a as u64, "cam_a", &alive_in("cam_a", &[]));

            assert!(closed.is_empty(), "desfase {skew}: cerro algo de B");
            assert_eq!(tracker.open_count(), 1);
        }
    }

    #[test]
    fn the_close_reason_looks_for_the_entity_in_its_own_camera() {
        let mut tracker = IncidentTracker::new();
        tracker
            .on_authorized(auth_in("cam_a", 1, 1000))
            .expect("abre");

        // El track 1 existe, pero en la camara B: para A la entidad se perdio.
        let closed = tracker.sweep(
            1000 + STALE_ENTITY_TIMEOUT_MS + 1,
            "cam_a",
            &alive_in("cam_b", &[1]),
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].reason, CloseReason::EntityLost);
    }

    #[test]
    fn opens_on_the_first_authorization_with_all_fields() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker
            .on_authorized(auth(7, 3, "no_helmet_red_emergency", 1000))
            .expect("la primera autorizacion abre");

        assert_eq!(opened.track_id, 7);
        assert_eq!(opened.zone_id, 3);
        assert_eq!(opened.camera_id, "cam_industrial_01");
        assert_eq!(opened.class, "no_helmet");
        assert_eq!(opened.rule, "no_helmet_red_emergency");
        assert_eq!(opened.command, "emergency_stop");
        assert_eq!(opened.timestamp_ms, 1000);
        let zone = opened.zone.expect("VORTEX siempre manda la zona");
        assert_eq!(zone.name, "Prensa 3");
        assert_eq!(zone.risk, common::config::RiskLevel::Red);
        assert_eq!(zone.polygon, TEST_POLYGON.to_vec());
        assert_eq!(tracker.open_count(), 1);
    }

    #[test]
    fn incident_id_is_a_uuid_v7() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker.on_authorized(auth(1, 1, "r", 0)).expect("abre");

        let uuid = Uuid::parse_str(&opened.incident_id).expect("UUID valido");
        assert_eq!(uuid.get_version_num(), 7);
    }

    #[test]
    fn repeated_authorizations_keep_one_incident_and_emit_nothing() {
        let mut tracker = IncidentTracker::new();
        assert!(tracker.on_authorized(auth(1, 1, "r", 0)).is_some());

        for frame in 1..150u64 {
            assert!(tracker.on_authorized(auth(1, 1, "r", frame * 33)).is_none());
        }
        assert_eq!(tracker.open_count(), 1);
        assert!(tracker.sweep(149 * 33, CAM, &alive(&[1])).is_empty());
    }

    #[test]
    fn closes_after_more_than_2000_ms_with_the_last_authorization_time() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker.on_authorized(auth(1, 1, "r", 0)).expect("abre");
        tracker.on_authorized(auth(1, 1, "r", 500));

        assert!(
            tracker
                .sweep(500 + STALE_ENTITY_TIMEOUT_MS, CAM, &alive(&[1]))
                .is_empty(),
            "a los 2000 ms exactos todavia no cierra"
        );

        let closed = tracker.sweep(500 + STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert_eq!(
            closed,
            vec![IncidentClosed {
                incident_id: opened.incident_id,
                timestamp_ms: 500,
                reason: CloseReason::LeftZone,
                violations: Vec::new(),
            }]
        );
        assert_eq!(tracker.open_count(), 0);
    }

    #[test]
    fn the_reason_is_entity_lost_when_the_entity_was_removed() {
        let mut tracker = IncidentTracker::new();
        tracker.on_authorized(auth(1, 1, "r", 0));

        let closed = tracker.sweep(STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[]));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].reason, CloseReason::EntityLost);
    }

    #[test]
    fn returning_before_2_s_is_the_same_incident() {
        let mut tracker = IncidentTracker::new();
        tracker.on_authorized(auth(1, 1, "r", 0));

        // Sale de la zona: los cuadros siguen llegando pero sin autorizar.
        assert!(tracker.sweep(1500, CAM, &alive(&[1])).is_empty());
        // Vuelve a los 1,9 s de la ultima autorizacion.
        assert!(tracker.on_authorized(auth(1, 1, "r", 1900)).is_none());
        assert!(
            tracker
                .sweep(1900 + STALE_ENTITY_TIMEOUT_MS, CAM, &alive(&[1]))
                .is_empty()
        );
        assert_eq!(tracker.open_count(), 1);
    }

    #[test]
    fn returning_after_the_close_opens_a_new_incident_with_another_id() {
        let mut tracker = IncidentTracker::new();
        let first = tracker.on_authorized(auth(1, 1, "r", 0)).expect("abre");
        let closed = tracker.sweep(STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert_eq!(closed.len(), 1);

        let second = tracker
            .on_authorized(auth(1, 1, "r", STALE_ENTITY_TIMEOUT_MS + 100))
            .expect("vuelve despues del cierre: abre uno nuevo");
        assert_ne!(first.incident_id, second.incident_id);
    }

    #[test]
    fn an_expired_incident_without_any_sweep_is_closed_and_replaced() {
        // Sin cuadros intermedios no corrio ningun barrido: la autorizacion
        // siguiente encuentra el incidente viejo ya vencido.
        let mut tracker = IncidentTracker::new();
        let first = tracker.on_authorized(auth(1, 1, "r", 0)).expect("abre");

        let second = tracker
            .on_authorized(auth(1, 1, "r", 2500))
            .expect("pasaron mas de 2 s: es otro incidente");
        assert_ne!(first.incident_id, second.incident_id);

        let closed = tracker.sweep(2500, CAM, &alive(&[1]));
        assert_eq!(
            closed,
            vec![IncidentClosed {
                incident_id: first.incident_id,
                timestamp_ms: 0,
                reason: CloseReason::LeftZone,
                violations: Vec::new(),
            }]
        );
        assert_eq!(tracker.open_count(), 1, "el incidente nuevo sigue abierto");
    }

    #[test]
    fn another_zone_or_another_rule_is_another_incident() {
        let mut tracker = IncidentTracker::new();
        let yellow = tracker
            .on_authorized(auth(1, 1, "person_yellow_warning", 0))
            .expect("abre");
        let red = tracker
            .on_authorized(auth(1, 2, "no_helmet_red_emergency", 100))
            .expect("otra zona");
        let other_rule = tracker
            .on_authorized(auth(1, 2, "no_helmet_zone_2", 200))
            .expect("otra regla");

        assert_ne!(yellow.incident_id, red.incident_id);
        assert_ne!(red.incident_id, other_rule.incident_id);
        assert_eq!(tracker.open_count(), 3);
    }

    #[test]
    fn another_track_in_the_same_zone_is_another_incident() {
        let mut tracker = IncidentTracker::new();
        assert!(tracker.on_authorized(auth(1, 1, "r", 0)).is_some());
        assert!(tracker.on_authorized(auth(2, 1, "r", 0)).is_some());
        assert_eq!(tracker.open_count(), 2);
    }

    #[test]
    fn an_out_of_order_frame_does_not_move_the_last_authorization_back() {
        let mut tracker = IncidentTracker::new();
        tracker.on_authorized(auth(1, 1, "r", 0));
        tracker.on_authorized(auth(1, 1, "r", 1000));
        // Cuadro de otra camara con el reloj levemente atrasado.
        tracker.on_authorized(auth(1, 1, "r", 950));

        let closed = tracker.sweep(1000 + STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert_eq!(closed[0].timestamp_ms, 1000);
    }

    #[test]
    fn closes_come_out_sorted_by_time() {
        let mut tracker = IncidentTracker::new();
        tracker.on_authorized(auth(1, 1, "r", 300));
        tracker.on_authorized(auth(2, 1, "r", 100));
        tracker.on_authorized(auth(3, 1, "r", 200));

        let closed = tracker.sweep(10_000, CAM, &alive(&[1, 2, 3]));
        let times: Vec<u64> = closed.iter().map(|c| c.timestamp_ms).collect();
        assert_eq!(times, vec![100, 200, 300]);
    }

    fn auth_with<'a>(timestamp_ms: u64, violations: &'a [&'a str]) -> Authorization<'a> {
        Authorization {
            violations,
            ..auth(1, 1, "no_helmet_red_emergency", timestamp_ms)
        }
    }

    #[test]
    fn the_opening_carries_the_violations_of_its_frame() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker
            .on_authorized(auth_with(0, &["no_helmet", "no_vest"]))
            .expect("abre");
        assert_eq!(opened.violations, vec!["no_helmet", "no_vest"]);
    }

    #[test]
    fn a_new_violation_with_the_incident_open_is_added_without_opening_another() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker
            .on_authorized(auth_with(0, &["no_helmet"]))
            .expect("abre");
        // Una falta nueva no abre otro incidente mientras la regla ganadora
        // sea la misma.
        assert!(
            tracker
                .on_authorized(auth_with(100, &["no_helmet"]))
                .is_none()
        );
        assert!(
            tracker
                .on_authorized(auth_with(200, &["no_helmet", "no_coat"]))
                .is_none()
        );
        assert!(
            tracker
                .on_authorized(auth_with(300, &["no_helmet", "no_mask"]))
                .is_none()
        );

        let closed = tracker.sweep(300 + STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].incident_id, opened.incident_id);
        assert_eq!(
            closed[0].violations,
            vec!["no_helmet", "no_mask", "no_coat"],
            "todas las faltas vistas, sin repetir y en el orden fijo"
        );
    }

    #[test]
    fn a_violation_that_stops_is_still_in_the_close() {
        let mut tracker = IncidentTracker::new();
        tracker.on_authorized(auth_with(0, &["no_helmet", "no_vest"]));
        tracker.on_authorized(auth_with(100, &["no_helmet"]));

        let closed = tracker.sweep(100 + STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert_eq!(closed[0].violations, vec!["no_helmet", "no_vest"]);
    }

    #[test]
    fn a_change_of_winning_rule_is_another_incident_with_its_own_violations() {
        // Comportamiento de hoy (ADR-14, seccion 4 bis): la regla es parte de
        // la clave, asi que otra regla ganadora es otro incidente.
        let mut tracker = IncidentTracker::new();
        let first = tracker
            .on_authorized(Authorization {
                violations: &["no_vest"],
                ..auth(1, 1, "no_vest_red_emergency", 0)
            })
            .expect("abre por el chaleco");
        let second = tracker
            .on_authorized(Authorization {
                violations: &["no_helmet", "no_vest"],
                ..auth(1, 1, "no_helmet_red_emergency", 500)
            })
            .expect("la regla ganadora cambio: otro incidente");
        assert_ne!(first.incident_id, second.incident_id);
        assert_eq!(second.violations, vec!["no_helmet", "no_vest"]);

        let closed = tracker.sweep(500 + STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        let old = closed
            .iter()
            .find(|c| c.incident_id == first.incident_id)
            .expect("el viejo cierra");
        assert_eq!(old.violations, vec!["no_vest"]);
    }

    #[test]
    fn an_incident_without_violations_closes_with_an_empty_list() {
        let mut tracker = IncidentTracker::new();
        let opened = tracker.on_authorized(auth(1, 1, "r", 0)).expect("abre");
        assert!(opened.violations.is_empty());
        let closed = tracker.sweep(STALE_ENTITY_TIMEOUT_MS + 1, CAM, &alive(&[1]));
        assert!(closed[0].violations.is_empty());
    }
}
