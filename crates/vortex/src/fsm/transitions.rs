use common::config::{RiskLevel, RiskZone};

use super::states::{RiskState, TrackedEntity};

/// Configuracion de histeresis del motor de reglas. Placeholder minimo:
/// el motor de reglas TOML real (con hot-reload) es una tarea posterior
/// del Sprint 2 (`rules/`). `dwell_time_ms` para la transicion
/// Approaching -> Warning ya vive en cada `RiskZone`; lo unico que
/// falta modelar aca es el timeout de la zona critica.
#[derive(Debug, Clone, Copy)]
pub struct RulesEngine {
    pub critical_timeout_ms: u64,
    /// Cuanto tiempo seguido tiene que bajar el riesgo de una entidad (ver
    /// `lowers_risk`) para que el estado baje de verdad. Absorbe la
    /// oscilacion del borde de la caja sobre el borde de la zona.
    pub exit_grace_ms: u64,
}

/// `true` si el cuadro deja a la entidad en una situacion de menos riesgo que
/// la de su estado actual. `Safe` y `EmergencyStop` nunca bajan.
fn lowers_risk(state: RiskState, zone: Option<&RiskZone>) -> bool {
    let risk = zone.map(|z| z.risk);
    match state {
        RiskState::Approaching { .. } | RiskState::Warning { .. } => {
            !matches!(risk, Some(RiskLevel::Yellow | RiskLevel::Red))
        }
        RiskState::Critical { .. } => risk != Some(RiskLevel::Red),
        RiskState::Safe | RiskState::EmergencyStop { .. } => false,
    }
}

impl TrackedEntity {
    /// Actualiza el estado de riesgo de la entidad para el frame actual.
    ///
    /// `zone` es la zona de riesgo que contiene a la entidad en este frame
    /// (ya resuelta por el caller via R-Tree + SAT), o `None` si no esta
    /// dentro de ninguna zona. `now_ms` es el `timestamp_ms` del frame
    /// sensado, no el reloj de la CPU receptora (ver modulo `states`).
    ///
    /// Un cuadro que baja el riesgo no cambia el estado hasta que la bajada
    /// lleva `exit_grace_ms` seguidos: un cuadro suelto afuera de la zona (la
    /// caja de YOLO oscila varios pixeles) no puede reiniciar la permanencia.
    /// `since_ms` y `zone_id` no se tocan durante la tolerancia, asi que el
    /// tiempo pasado afuera cuenta como permanencia, igual que al cruzar entre
    /// zonas contiguas del mismo color.
    pub fn update_state(&mut self, zone: Option<&RiskZone>, rules: &RulesEngine, now_ms: u64) {
        if lowers_risk(self.state, zone) {
            let since_ms = *self.downgrading_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since_ms) < rules.exit_grace_ms {
                return;
            }
        }
        self.downgrading_since_ms = None;

        let current = self.state;

        self.state = match current {
            RiskState::Safe => match zone {
                Some(z) if z.risk == RiskLevel::Yellow => RiskState::Approaching {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                // Entrada directa a zona roja sin pasar por amarilla no esta en los
                // criterios de aceptacion, pero quedarse en Safe aca seria un hueco
                // de seguridad: se escala directo a Critical con timer propio.
                Some(z) if z.risk == RiskLevel::Red => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                _ => RiskState::Safe,
            },

            RiskState::Approaching { since_ms, zone_id } => match zone {
                Some(z) if z.risk == RiskLevel::Red => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                Some(z) if z.id == zone_id && z.risk == RiskLevel::Yellow => {
                    if now_ms.saturating_sub(since_ms) >= z.dwell_time_ms {
                        RiskState::Warning { since_ms, zone_id }
                    } else {
                        RiskState::Approaching { since_ms, zone_id }
                    }
                }
                // Cambio de zona amarilla a OTRA zona amarilla contigua (jitter de
                // bounding box en la frontera entre dos zonas): sigue Approaching
                // y HEREDA since_ms — la exposicion al riesgo es ininterrumpida,
                // resetear el timer aca anularia por completo el timeout.
                Some(z) if z.risk == RiskLevel::Yellow => RiskState::Approaching {
                    since_ms,
                    zone_id: z.id,
                },
                // Genuinamente fuera de toda zona: vuelve a Safe.
                _ => RiskState::Safe,
            },

            RiskState::Warning { since_ms, zone_id } => match zone {
                Some(z) if z.risk == RiskLevel::Red => RiskState::Critical {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                Some(z) if z.id == zone_id && z.risk == RiskLevel::Yellow => {
                    RiskState::Warning { since_ms, zone_id }
                }
                // Cambio a OTRA zona amarilla contigua: ya estaba escalado a
                // Warning, se mantiene Warning en la nueva zona y HEREDA
                // since_ms (misma razon que en Approaching).
                Some(z) if z.risk == RiskLevel::Yellow => RiskState::Warning {
                    since_ms,
                    zone_id: z.id,
                },
                // Genuinamente fuera de toda zona: vuelve a Safe.
                _ => RiskState::Safe,
            },

            RiskState::Critical { since_ms, zone_id } => match zone {
                Some(z) if z.id == zone_id && z.risk == RiskLevel::Red => {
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
                Some(z) if z.risk == RiskLevel::Red => RiskState::Critical {
                    since_ms,
                    zone_id: z.id,
                },
                // Bajo a zona amarilla: refleja la realidad fisica actual con
                // timer propio, en vez de un Warning fantasma que en el proximo
                // frame (con zone = None) caeria a Safe de todas formas.
                Some(z) if z.risk == RiskLevel::Yellow => RiskState::Approaching {
                    since_ms: now_ms,
                    zone_id: z.id,
                },
                // Salio a zona segura: transicion directa a Safe, sin estado
                // intermedio transitorio.
                _ => RiskState::Safe,
            },

            // Estado terminal: requiere reset manual/operador; no hay
            // recuperacion automatica.
            RiskState::EmergencyStop { .. } => current,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::states::EntityClass;
    use super::*;

    fn yellow_zone(dwell_time_ms: u64) -> RiskZone {
        RiskZone {
            id: 1,
            name: "zona_amarilla_test".to_string(),
            views: vec![common::config::ZoneView {
                camera_id: "cam_test".to_string(),
                polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            }],
            risk: RiskLevel::Yellow,
            dwell_time_ms,
        }
    }

    fn red_zone(dwell_time_ms: u64) -> RiskZone {
        RiskZone {
            id: 2,
            name: "zona_roja_test".to_string(),
            views: vec![common::config::ZoneView {
                camera_id: "cam_test".to_string(),
                polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            }],
            risk: RiskLevel::Red,
            dwell_time_ms,
        }
    }

    fn zone_with(id: u32, risk: RiskLevel, dwell_time_ms: u64) -> RiskZone {
        RiskZone {
            id,
            name: format!("zona_test_{id}"),
            views: vec![common::config::ZoneView {
                camera_id: "cam_test".to_string(),
                polygon: vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            }],
            risk,
            dwell_time_ms,
        }
    }

    /// Tolerancia de salida de los tests; el mismo valor que `EXIT_GRACE_MS`
    /// del pipeline, fijo aca para que los tiempos de los casos se lean solos.
    const EXIT_GRACE: u64 = 1000;

    fn rules(critical_timeout_ms: u64) -> RulesEngine {
        RulesEngine {
            critical_timeout_ms,
            exit_grace_ms: EXIT_GRACE,
        }
    }

    #[test]
    fn stays_approaching_under_dwell_time_ms() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone), &engine, 0);
        entity.update_state(Some(&zone), &engine, 300);

        assert!(matches!(entity.state, RiskState::Approaching { .. }));
    }

    #[test]
    fn escalates_to_warning_after_dwell_time_ms() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone), &engine, 0);
        entity.update_state(Some(&zone), &engine, 600);

        assert!(matches!(entity.state, RiskState::Warning { .. }));
    }

    #[test]
    fn brief_detection_returns_to_safe_when_it_stops_being_seen() {
        let zone = yellow_zone(500);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        // 8 frames a ~33ms cada uno (267ms totales), por debajo de dwell_time_ms.
        let frame_ms = 33;
        for frame in 0..8u64 {
            entity.update_state(Some(&zone), &engine, frame * frame_ms);
        }
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // La entidad deja de verse: el pipeline llama a `mark_absent`, que
        // baja en el acto y de forma estable (verificado en 2 llamadas).
        entity.mark_absent();
        assert_eq!(entity.state, RiskState::Safe);

        entity.mark_absent();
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
    fn critical_downgrades_to_safe_and_stays_stable_after_the_grace_outside_all_zones() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        // Afuera de toda zona: durante la tolerancia sigue Critical; cumplida,
        // el downgrade es directo y estable, sin un Warning fantasma.
        entity.update_state(None, &engine, 100);
        assert!(matches!(entity.state, RiskState::Critical { .. }));

        entity.update_state(None, &engine, 100 + EXIT_GRACE);
        assert_eq!(entity.state, RiskState::Safe);

        entity.update_state(None, &engine, 100 + EXIT_GRACE + 33);
        assert_eq!(entity.state, RiskState::Safe);
    }

    #[test]
    fn critical_downgrades_to_approaching_after_the_grace_in_yellow_zone() {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        let yellow = zone_with(3, RiskLevel::Yellow, 500);
        entity.update_state(Some(&yellow), &engine, 100);
        assert!(matches!(entity.state, RiskState::Critical { .. }));

        let landed_at = 100 + EXIT_GRACE;
        entity.update_state(Some(&yellow), &engine, landed_at);
        assert_eq!(
            entity.state,
            RiskState::Approaching {
                since_ms: landed_at,
                zone_id: 3,
            }
        );

        // Estable en el siguiente frame, sigue en la misma zona amarilla.
        entity.update_state(Some(&yellow), &engine, landed_at + 33);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));
    }

    #[test]
    fn approaching_crossing_into_contiguous_yellow_zone_inherits_timer_and_still_escalates() {
        let engine = rules(2000);
        let zone_a = zone_with(1, RiskLevel::Yellow, 500);
        let zone_b = zone_with(2, RiskLevel::Yellow, 500);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&zone_a), &engine, 0);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // Jitter de bounding box: en el frame siguiente la deteccion cae en la
        // zona amarilla contigua en vez de la original. No debe pasar por Safe
        // ni resetear el timer.
        entity.update_state(Some(&zone_b), &engine, 33);
        assert!(matches!(entity.state, RiskState::Approaching { .. }));

        // Avanza el reloj mas alla de dwell_time_ms (500) desde el t=0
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

        let zone_b = zone_with(2, RiskLevel::Yellow, 500);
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
    fn critical_crossing_into_contiguous_red_zone_inherits_timer_and_still_reaches_emergency_stop()
    {
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = RiskState::Critical {
            since_ms: 0,
            zone_id: 2,
        };

        let zone_c = zone_with(3, RiskLevel::Red, 500);
        entity.update_state(Some(&zone_c), &engine, 33);
        assert!(matches!(entity.state, RiskState::Critical { .. }));

        // Avanza el reloj mas alla de critical_timeout_ms (2000) desde el t=0
        // original. Si el timer se hubiera reseteado en el cruce a zona_c
        // (en t=33), esto seguiria en Critical en vez de disparar el paro.
        entity.update_state(Some(&zone_c), &engine, 2500);
        assert!(matches!(entity.state, RiskState::EmergencyStop { .. }));
    }

    // --- Tolerancia de salida (VORTEX-73) ---

    fn entity_in(state: RiskState) -> TrackedEntity {
        let mut entity = TrackedEntity::new(1, EntityClass::Person);
        entity.state = state;
        entity
    }

    #[test]
    fn approaching_and_warning_survive_a_gap_shorter_than_the_grace() {
        let zone = yellow_zone(5000);
        let engine = rules(2000);
        for state in [
            RiskState::Approaching {
                since_ms: 100,
                zone_id: 1,
            },
            RiskState::Warning {
                since_ms: 100,
                zone_id: 1,
            },
        ] {
            let mut entity = entity_in(state);

            entity.update_state(None, &engine, 1000);
            entity.update_state(None, &engine, 1000 + EXIT_GRACE - 1);
            assert_eq!(entity.state, state, "durante la tolerancia no cambia nada");

            entity.update_state(Some(&zone), &engine, 1000 + EXIT_GRACE);
            assert_eq!(entity.state, state, "vuelve a la zona: mismo estado");
        }
    }

    #[test]
    fn approaching_and_warning_go_safe_after_exactly_the_grace() {
        let engine = rules(2000);
        for state in [
            RiskState::Approaching {
                since_ms: 100,
                zone_id: 1,
            },
            RiskState::Warning {
                since_ms: 100,
                zone_id: 1,
            },
        ] {
            // Un milisegundo antes del borde: todavia tolera.
            let mut entity = entity_in(state);
            entity.update_state(None, &engine, 1000);
            entity.update_state(None, &engine, 1000 + EXIT_GRACE - 1);
            assert_eq!(entity.state, state);

            // En el borde exacto: baja.
            entity.update_state(None, &engine, 1000 + EXIT_GRACE);
            assert_eq!(entity.state, RiskState::Safe);
        }
    }

    #[test]
    fn approaching_that_flickers_every_other_frame_still_reaches_warning() {
        let zone = yellow_zone(1000);
        let engine = rules(2000);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        for frame in 0..60u64 {
            let now = frame * 33;
            let inside = frame.is_multiple_of(2);
            entity.update_state(inside.then_some(&zone), &engine, now);
            if now >= 1000 + 33 {
                break;
            }
        }

        // Entro en t=0 (since_ms de la primera entrada) y el ultimo cuadro
        // adentro cumplio el dwell: madura aunque la mitad de los cuadros
        // estuvieran afuera.
        assert!(
            matches!(
                entity.state,
                RiskState::Warning {
                    since_ms: 0,
                    zone_id: 1
                }
            ),
            "estado: {:?}",
            entity.state
        );
    }

    #[test]
    fn critical_that_flickers_between_red_and_outside_reaches_emergency_stop() {
        let red = red_zone(500);
        let engine = rules(500);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&red), &engine, 0);
        for frame in 1..=40u64 {
            let now = frame * 33;
            let inside = frame.is_multiple_of(2);
            entity.update_state(inside.then_some(&red), &engine, now);
        }

        assert!(
            matches!(entity.state, RiskState::EmergencyStop { .. }),
            "estado: {:?}",
            entity.state
        );
    }

    #[test]
    fn critical_that_flickers_between_red_and_yellow_reaches_emergency_stop() {
        let red = red_zone(500);
        let yellow = zone_with(3, RiskLevel::Yellow, 500);
        let engine = rules(500);
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        entity.update_state(Some(&red), &engine, 0);
        for frame in 1..=40u64 {
            let zone = if frame.is_multiple_of(2) {
                &red
            } else {
                &yellow
            };
            entity.update_state(Some(zone), &engine, frame * 33);
        }

        assert!(
            matches!(entity.state, RiskState::EmergencyStop { .. }),
            "estado: {:?}",
            entity.state
        );
    }

    #[test]
    fn critical_keeps_its_timer_through_a_gap_and_stops_at_the_first_entry_time() {
        let red = red_zone(500);
        let engine = rules(1000);
        let mut entity = entity_in(RiskState::Critical {
            since_ms: 0,
            zone_id: red.id,
        });

        entity.update_state(None, &engine, 400);
        entity.update_state(Some(&red), &engine, 1000);

        assert_eq!(
            entity.state,
            RiskState::EmergencyStop {
                zone_id: red.id,
                triggered_at_ms: 1000,
            }
        );
    }

    #[test]
    fn an_interrupted_downgrade_restarts_its_count() {
        let zone = yellow_zone(5000);
        let engine = rules(2000);
        let state = RiskState::Warning {
            since_ms: 0,
            zone_id: 1,
        };
        let mut entity = entity_in(state);

        entity.update_state(None, &engine, 0);
        entity.update_state(None, &engine, 900);
        entity.update_state(Some(&zone), &engine, 933);
        entity.update_state(None, &engine, 966);
        entity.update_state(None, &engine, 966 + 900);

        assert_eq!(entity.state, state, "900 ms + 900 ms no suman 1000 ms");
    }

    #[test]
    fn a_downgrade_that_lands_in_a_lower_zone_keeps_counting_across_zones() {
        let red = red_zone(500);
        let yellow_a = zone_with(3, RiskLevel::Yellow, 500);
        let yellow_b = zone_with(4, RiskLevel::Yellow, 500);
        let engine = rules(5000);
        let mut entity = entity_in(RiskState::Critical {
            since_ms: 0,
            zone_id: red.id,
        });

        entity.update_state(Some(&yellow_a), &engine, 100);
        entity.update_state(Some(&yellow_b), &engine, 100 + EXIT_GRACE);

        assert_eq!(
            entity.state,
            RiskState::Approaching {
                since_ms: 100 + EXIT_GRACE,
                zone_id: 4,
            }
        );
    }

    #[test]
    fn mark_absent_goes_safe_at_once_and_clears_the_count() {
        let engine = rules(2000);
        for state in [
            RiskState::Approaching {
                since_ms: 0,
                zone_id: 1,
            },
            RiskState::Warning {
                since_ms: 0,
                zone_id: 1,
            },
            RiskState::Critical {
                since_ms: 0,
                zone_id: 2,
            },
        ] {
            let mut entity = entity_in(state);
            entity.update_state(None, &engine, 100);
            assert!(entity.downgrading_since_ms.is_some());

            entity.mark_absent();

            assert_eq!(entity.state, RiskState::Safe);
            assert_eq!(entity.downgrading_since_ms, None);
        }
    }

    #[test]
    fn mark_absent_leaves_emergency_stop_untouched() {
        let state = RiskState::EmergencyStop {
            zone_id: 2,
            triggered_at_ms: 10,
        };
        let mut entity = entity_in(state);

        entity.mark_absent();

        assert_eq!(entity.state, state);
    }

    #[test]
    fn safe_and_emergency_stop_never_start_a_downgrade() {
        let engine = rules(2000);
        let stop = RiskState::EmergencyStop {
            zone_id: 2,
            triggered_at_ms: 10,
        };
        for state in [RiskState::Safe, stop] {
            let mut entity = entity_in(state);
            entity.update_state(None, &engine, 5000);
            assert_eq!(entity.state, state);
            assert_eq!(entity.downgrading_since_ms, None);
        }
    }
}
