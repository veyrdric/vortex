use common::config::{NivelDeRiesgo, ZonaDeRiesgo};

use super::states::{RiskState, TrackedEntity};

/// Configuracion de histeresis del motor de reglas. Placeholder minimo:
/// el motor de reglas TOML real (con hot-reload) es una tarea posterior
/// del Sprint 2 (`rules/`). `tiempo_limite_ms` para la transicion
/// Approaching -> Warning ya vive en cada `ZonaDeRiesgo`; lo unico que
/// falta modelar aca es el timeout de la zona critica.
#[derive(Debug, Clone, Copy)]
pub struct RulesEngine {
    pub critical_timeout_ms: u64,
}

impl TrackedEntity {
    /// Actualiza el estado de riesgo de la entidad para el frame actual.
    ///
    /// `zone` es la zona de riesgo que contiene a la entidad en este frame
    /// (ya resuelta por el caller via R-Tree + SAT), o `None` si no esta
    /// dentro de ninguna zona. `now_ms` es el `timestamp_ms` del frame
    /// sensado, no el reloj de la CPU receptora (ver modulo `states`).
    pub fn update_state(&mut self, zone: Option<&ZonaDeRiesgo>, rules: &RulesEngine, now_ms: u64) {
        let current = self.state;

        self.state = match current {
            RiskState::Safe => match zone {
                Some(z) if z.riesgo == NivelDeRiesgo::Amarillo => RiskState::Approaching {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                // Entrada directa a zona roja sin pasar por amarilla no esta en los
                // criterios de aceptacion, pero quedarse en Safe aca seria un hueco
                // de seguridad: se escala directo a Critical con timer propio.
                Some(z) if z.riesgo == NivelDeRiesgo::Rojo => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                _ => RiskState::Safe,
            },

            RiskState::Approaching { since_ms, zone_id } => match zone {
                Some(z) if z.riesgo == NivelDeRiesgo::Rojo => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                Some(z) if z.id == zone_id && z.riesgo == NivelDeRiesgo::Amarillo => {
                    if now_ms.saturating_sub(since_ms) >= z.tiempo_limite_ms {
                        RiskState::Warning { since_ms, zone_id }
                    } else {
                        RiskState::Approaching { since_ms, zone_id }
                    }
                }
                // Cambio de zona amarilla a OTRA zona amarilla contigua (jitter de
                // bounding box en la frontera entre dos zonas): sigue Approaching
                // y HEREDA since_ms — la exposicion al riesgo es ininterrumpida,
                // resetear el timer aca anularia por completo el timeout.
                Some(z) if z.riesgo == NivelDeRiesgo::Amarillo => RiskState::Approaching {
                    since_ms,
                    zone_id: z.id,
                },
                // Genuinamente fuera de toda zona: vuelve a Safe.
                _ => RiskState::Safe,
            },

            RiskState::Warning { since_ms, zone_id } => match zone {
                Some(z) if z.riesgo == NivelDeRiesgo::Rojo => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                Some(z) if z.id == zone_id && z.riesgo == NivelDeRiesgo::Amarillo => {
                    RiskState::Warning { since_ms, zone_id }
                }
                // Cambio a OTRA zona amarilla contigua: ya estaba escalado a
                // Warning, se mantiene Warning en la nueva zona y HEREDA
                // since_ms (misma razon que en Approaching).
                Some(z) if z.riesgo == NivelDeRiesgo::Amarillo => RiskState::Warning {
                    since_ms,
                    zone_id: z.id,
                },
                // Genuinamente fuera de toda zona: vuelve a Safe.
                _ => RiskState::Safe,
            },

            RiskState::Critical { since_ms, zone_id } => match zone {
                Some(z) if z.id == zone_id && z.riesgo == NivelDeRiesgo::Rojo => {
                    if now_ms.saturating_sub(since_ms) >= rules.critical_timeout_ms {
                        RiskState::EmergencyStop {
                            zone_id,
                            triggered_at_ms: now_ms,
                        }
                    } else {
                        RiskState::Critical { since_ms, zone_id }
                    }
                }
                // Cambio a OTRA zona roja contigua: el peligro es continuo,
                // HEREDA since_ms — resetear aca haria que critical_timeout_ms
                // nunca se alcance mientras el operario oscile entre zonas
                // rojas contiguas por jitter de deteccion.
                Some(z) if z.riesgo == NivelDeRiesgo::Rojo => RiskState::Critical {
                    since_ms,
                    zone_id: z.id,
                },
                // Bajo a zona amarilla: refleja la realidad fisica actual con
                // timer propio, en vez de un Warning fantasma que en el proximo
                // frame (con zone = None) caeria a Safe de todas formas.
                Some(z) if z.riesgo == NivelDeRiesgo::Amarillo => RiskState::Approaching {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                // Salio a zona segura: transicion directa a Safe, sin estado
                // intermedio transitorio.
                _ => RiskState::Safe,
            },

            // Estado terminal: requiere reset manual/operador, fuera de alcance
            // de esta tarea (no se implementa recuperacion automatica).
            RiskState::EmergencyStop { .. } => current,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::states::EntityClass;

    fn yellow_zone(tiempo_limite_ms: u64) -> ZonaDeRiesgo {
        ZonaDeRiesgo {
            id: 1,
            nombre: "zona_amarilla_test".to_string(),
            poligono: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            riesgo: NivelDeRiesgo::Amarillo,
            tiempo_limite_ms,
        }
    }

    fn red_zone(tiempo_limite_ms: u64) -> ZonaDeRiesgo {
        ZonaDeRiesgo {
            id: 2,
            nombre: "zona_roja_test".to_string(),
            poligono: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            riesgo: NivelDeRiesgo::Rojo,
            tiempo_limite_ms,
        }
    }

    fn zone_with(id: u32, riesgo: NivelDeRiesgo, tiempo_limite_ms: u64) -> ZonaDeRiesgo {
        ZonaDeRiesgo {
            id,
            nombre: format!("zona_test_{id}"),
            poligono: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            riesgo,
            tiempo_limite_ms,
        }
    }

    fn rules(critical_timeout_ms: u64) -> RulesEngine {
        RulesEngine { critical_timeout_ms }
    }

    #[test]
    fn stays_approaching_under_tiempo_limite_ms() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone), &engine, 0);
        entity.update_state(Some(&zone), &engine, 300);

        assert!(matches!(entity.state, RiskState::Approaching { .. }));
    }

    #[test]
    fn escalates_to_warning_after_tiempo_limite_ms() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone), &engine, 0);
        entity.update_state(Some(&zone), &engine, 600);

        assert!(matches!(entity.state, RiskState::Warning { .. }));
    }

    #[test]
    fn brief_detection_returns_to_safe_after_disappearing() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        // 8 frames a ~33ms cada uno (267ms totales), por debajo de tiempo_limite_ms.
        let frame_ms = 33;
        for frame in 0..8u64 {
            entity.update_state(Some(&zone), &engine, frame * frame_ms);
        }
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // La entidad desaparece del frame (ya no hay deteccion en ninguna zona).
        // Se verifica en 2 frames consecutivos para descartar un estado
        // fantasma transitorio de 1 frame.
        entity.update_state(None, &engine, 8 * frame_ms);
        assert_eq!(entity.state, RiskState::Safe);

        entity.update_state(None, &engine, 9 * frame_ms);
        assert_eq!(entity.state, RiskState::Safe);
    }

    #[test]
    fn warning_escalates_to_critical_on_entering_red_zone() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };

        let red = red_zone(500);
        entity.update_state(Some(&red), &engine, 100);

        assert!(matches!(entity.state, RiskState::Critical { .. }));
    }

    #[test]
    fn critical_escalates_to_emergency_stop_after_critical_timeout_ms() {
        let red = red_zone(500);
        let engine = rules(1000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: red.id,
        };

        entity.update_state(Some(&red), &engine, 1500);

        assert!(matches!(entity.state, RiskState::EmergencyStop { .. }));
    }

    #[test]
    fn critical_downgrades_to_safe_and_stays_stable_after_leaving_all_zones() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        // 2 frames consecutivos en None: el downgrade debe ser directo y
        // estable, sin pasar por un Warning fantasma de 1 frame.
        entity.update_state(None, &engine, 100);
        assert_eq!(entity.state, RiskState::Safe);

        entity.update_state(None, &engine, 133);
        assert_eq!(entity.state, RiskState::Safe);
    }

    #[test]
    fn critical_downgrades_to_approaching_when_landing_in_yellow_zone() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        let yellow = zone_with(3, NivelDeRiesgo::Amarillo, 500);
        entity.update_state(Some(&yellow), &engine, 100);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // Estable en el siguiente frame, sigue en la misma zona amarilla.
        entity.update_state(Some(&yellow), &engine, 133);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));
    }

    #[test]
    fn approaching_crossing_into_contiguous_yellow_zone_inherits_timer_and_still_escalates() {
        let engine = rules(2000);
        let zone_a = zone_with(1, NivelDeRiesgo::Amarillo, 500);
        let zone_b = zone_with(2, NivelDeRiesgo::Amarillo, 500);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone_a), &engine, 0);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // Jitter de bounding box: en el frame siguiente la deteccion cae en la
        // zona amarilla contigua en vez de la original. No debe pasar por Safe
        // ni resetear el timer.
        entity.update_state(Some(&zone_b), &engine, 33);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // Avanza el reloj mas alla de tiempo_limite_ms (500) desde el t=0
        // original. Si el timer se hubiera reseteado en el cruce, esto
        // seguiria en Approaching en vez de escalar.
        entity.update_state(Some(&zone_b), &engine, 600);
        assert!(matches!(entity.state, RiskState::Warning { .. }));
    }

    #[test]
    fn warning_crossing_into_contiguous_yellow_zone_keeps_original_since_ms() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };

        let zone_b = zone_with(2, NivelDeRiesgo::Amarillo, 500);
        entity.update_state(Some(&zone_b), &engine, 33);

        assert_eq!(
            entity.state,
            RiskState::Warning {
                since_ms: 0,
                zone_id: 2,
            }
        );
    }

    #[test]
    fn critical_crossing_into_contiguous_red_zone_inherits_timer_and_still_reaches_emergency_stop() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        let zone_c = zone_with(3, NivelDeRiesgo::Rojo, 500);
        entity.update_state(Some(&zone_c), &engine, 33);
        assert!(matches!(entity.state, RiskState::Critical { .. }));

        // Avanza el reloj mas alla de critical_timeout_ms (2000) desde el t=0
        // original. Si el timer se hubiera reseteado en el cruce a zona_c
        // (en t=33), esto seguiria en Critical en vez de disparar el paro.
        entity.update_state(Some(&zone_c), &engine, 2500);
        assert!(matches!(entity.state, RiskState::EmergencyStop { .. }));
    }
}
