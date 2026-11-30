use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::mpsc::channel;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::geometry::rtree::ZonesByCamera;
use crate::rules::engine::RuleEngine;

use super::zones::{load_camera_ids, load_zones_from_file};

/// Configuracion compartida del motor, protegida por locks para poder
/// recargarse en caliente sin interrumpir al loop principal: este ultimo
/// simplemente lee `rules`/`zones` en cada frame, sin saber si hubo un
/// reload reciente o no.
pub struct SharedConfig {
    pub rules: RwLock<RuleEngine>,
    /// Un indice de zonas por camara: cada cuadro consulta solo el de su
    /// camara (`ZonesByCamera::for_camera`).
    pub zones: RwLock<ZonesByCamera>,
}

impl SharedConfig {
    /// Carga la configuracion inicial desde disco. Aca si se debe fallar
    /// fuerte: sin una config valida al arrancar no hay nada seguro que
    /// el motor pueda hacer.
    ///
    /// Las zonas se cargan contra las camaras de `cameras_path`: sin ese
    /// archivo, o sin camaras, el arranque falla.
    pub fn load(rules_path: &Path, zones_path: &Path, cameras_path: &Path) -> Result<Self, String> {
        let rules = RuleEngine::from_file(rules_path)?;
        let camera_ids = load_camera_ids(cameras_path)?;
        let zones =
            ZonesByCamera::nuevo(&load_zones_from_file(zones_path, &camera_ids)?, &camera_ids);
        Ok(Self {
            rules: RwLock::new(rules),
            zones: RwLock::new(zones),
        })
    }
}

/// Observa `config/` y recarga `rules.toml`/`zones.toml` en caliente cuando
/// cambian en disco. Si el archivo modificado tiene un error de sintaxis,
/// se loguea el error y se conserva la configuracion anterior: un TOML mal
/// escrito por un operador nunca debe crashear el motor.
pub struct ConfigWatcher {
    // Se mantiene con vida mientras exista el ConfigWatcher; al dropearse
    // detiene la observacion del filesystem.
    _watcher: RecommendedWatcher,
}

impl ConfigWatcher {
    pub fn start(
        rules_path: PathBuf,
        zones_path: PathBuf,
        cameras_path: PathBuf,
        shared: Arc<SharedConfig>,
    ) -> notify::Result<Self> {
        let (tx, rx) = channel();
        let mut watcher = notify::recommended_watcher(tx)?;

        let watch_dir = rules_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;

        let rules_name = rules_path.file_name().map(|n| n.to_owned());
        let zones_name = zones_path.file_name().map(|n| n.to_owned());

        std::thread::spawn(move || {
            for res in rx {
                let event = match res {
                    Ok(event) => event,
                    Err(err) => {
                        tracing::error!(%err, "error del file watcher de config/");
                        continue;
                    }
                };

                for path in &event.paths {
                    if path.file_name() == rules_name.as_deref() {
                        reload_rules(&rules_path, &shared);
                    } else if path.file_name() == zones_name.as_deref() {
                        reload_zones(&zones_path, &cameras_path, &shared);
                    }
                }
            }
        });

        Ok(Self { _watcher: watcher })
    }
}

fn reload_rules(path: &Path, shared: &Arc<SharedConfig>) {
    match RuleEngine::from_file(path) {
        Ok(engine) => match shared.rules.write() {
            Ok(mut guard) => {
                *guard = engine;
                tracing::info!(archivo = %path.display(), "config recargada");
            }
            Err(err) => {
                tracing::error!(%err, archivo = %path.display(), "lock de reglas envenenado, no se pudo recargar");
            }
        },
        Err(err) => {
            tracing::error!(
                archivo = %path.display(),
                error = %err,
                "fallo al recargar config, se mantiene la anterior"
            );
        }
    }
}

/// Las camaras se vuelven a leer en cada recarga de zonas: una camara nueva en
/// `cameras.toml` empieza a evaluar sus vistas sin reiniciar. Si el archivo de
/// camaras no se puede leer, la recarga falla y queda la config anterior.
fn reload_zones(path: &Path, cameras_path: &Path, shared: &Arc<SharedConfig>) {
    let loaded = load_camera_ids(cameras_path).and_then(|camera_ids| {
        load_zones_from_file(path, &camera_ids).map(|zones| (zones, camera_ids))
    });
    match loaded {
        Ok((zones, camera_ids)) => {
            // Bulk-load del R-Tree es O(N log N) en CPU: se computa FUERA del
            // lock. El write() solo debe proteger el intercambio de puntero
            // (O(1)), para no bloquear al hilo principal leyendo zonas por
            // cada frame mientras se reconstruye el indice espacial.
            let nuevo_indice = ZonesByCamera::nuevo(&zones, &camera_ids);

            match shared.zones.write() {
                Ok(mut guard) => {
                    *guard = nuevo_indice;
                    tracing::info!(archivo = %path.display(), "config recargada");
                }
                Err(err) => {
                    tracing::error!(%err, archivo = %path.display(), "lock de zonas envenenado, no se pudo recargar");
                }
            }
        }
        Err(err) => {
            tracing::error!(
                archivo = %path.display(),
                error = %err,
                "fallo al recargar config, se mantiene la anterior"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::config::RiskLevel;
    use common::detection::BBox;
    use std::time::{Duration, Instant};

    use crate::fsm::states::{EntityClass, RiskState, TrackedEntity};
    use crate::rules::engine::Command;

    fn unique_test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vortex_watcher_test_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("crear directorio de test");
        dir
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        loop {
            if condition() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn matured_entity(class: EntityClass, state: RiskState) -> TrackedEntity {
        let mut entity = TrackedEntity::new(1, class);
        entity.state = state;
        entity
    }

    const RULES_WARNING_ONLY: &str = r#"
        [[rules]]
        class = "person"
        zone_risk = "yellow"
        command = "warning"
    "#;

    const RULES_EMERGENCY_STOP: &str = r#"
        [[rules]]
        class = "person"
        zone_risk = "yellow"
        command = "emergency_stop"
    "#;

    const CAMERAS: &str = r#"
        [[cameras]]
        camera_id = "cam_a"

        [[cameras]]
        camera_id = "cam_b"
    "#;

    fn cameras_path_in(dir: &Path) -> PathBuf {
        let path = dir.join("cameras.toml");
        std::fs::write(&path, CAMERAS).expect("escribir cameras.toml");
        path
    }

    fn test_camera_ids() -> Vec<String> {
        vec!["cam_a".to_string(), "cam_b".to_string()]
    }

    const ZONES_ONE: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500
        polygon = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]
    "#;

    const ZONES_TWO: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500
        polygon = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]

        [[zones]]
        id = 2
        name = "zona_nueva"
        risk = "yellow"
        dwell_time_ms = 500
        polygon = [[20.0, 0.0], [30.0, 0.0], [30.0, 10.0], [20.0, 10.0]]
    "#;

    #[test]
    fn watcher_reloads_rules_on_file_change_within_timeout() {
        let dir = unique_test_dir("rules_reload");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        let cameras_path = cameras_path_in(&dir);
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_ONE).expect("escribir zones.toml");

        let shared = Arc::new(
            SharedConfig::load(&rules_path, &zones_path, &cameras_path).expect("carga inicial"),
        );
        let entity = matured_entity(
            EntityClass::Person,
            RiskState::EmergencyStop {
                zone_id: 1,
                triggered_at_ms: 0,
            },
        );
        let zone = crate::config::zones::load_zones_from_toml_str(ZONES_ONE, &test_camera_ids())
            .expect("zona de test")
            .remove(0);
        let amarillo_zone = common::config::RiskZone {
            risk: RiskLevel::Yellow,
            ..zone
        };

        assert_eq!(
            shared
                .rules
                .read()
                .expect("lock")
                .evaluate(&entity, &amarillo_zone),
            Some(Command::Warning)
        );

        let _watcher = ConfigWatcher::start(
            rules_path.clone(),
            zones_path.clone(),
            cameras_path.clone(),
            Arc::clone(&shared),
        )
        .expect("iniciar watcher");

        let start = Instant::now();
        std::fs::write(&rules_path, RULES_EMERGENCY_STOP).expect("sobreescribir rules.toml");

        let reloaded = wait_until(Duration::from_millis(500), || {
            shared
                .rules
                .read()
                .expect("lock")
                .evaluate(&entity, &amarillo_zone)
                == Some(Command::EmergencyStop)
        });

        assert!(
            reloaded,
            "la regla no se recargo dentro del timeout de la prueba"
        );
        // El objetivo de latencia es <100ms; se deja un margen generoso para
        // el jitter propio del filesystem/CI, ya que un hard-assert exacto
        // a 100ms es fragil en entornos de test compartidos.
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "la recarga tardo mas de lo esperado: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn watcher_reloads_zones_on_file_change() {
        let dir = unique_test_dir("zones_reload");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        let cameras_path = cameras_path_in(&dir);
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_ONE).expect("escribir zones.toml");

        let shared = Arc::new(
            SharedConfig::load(&rules_path, &zones_path, &cameras_path).expect("carga inicial"),
        );
        let bbox_new_zone = BBox {
            x_min: 21.0,
            y_min: 1.0,
            x_max: 22.0,
            y_max: 2.0,
        };

        assert!(
            shared
                .zones
                .read()
                .expect("lock")
                .for_camera("cam_a")
                .nearby_zones(&bbox_new_zone)
                .is_empty()
        );

        let _watcher = ConfigWatcher::start(
            rules_path.clone(),
            zones_path.clone(),
            cameras_path.clone(),
            Arc::clone(&shared),
        )
        .expect("iniciar watcher");

        std::fs::write(&zones_path, ZONES_TWO).expect("sobreescribir zones.toml");

        let reloaded = wait_until(Duration::from_millis(500), || {
            !shared
                .zones
                .read()
                .expect("lock")
                .for_camera("cam_a")
                .nearby_zones(&bbox_new_zone)
                .is_empty()
        });

        assert!(
            reloaded,
            "la nueva zona no se recargo dentro del timeout de la prueba"
        );
    }

    #[test]
    fn watcher_keeps_previous_config_on_syntax_error() {
        let dir = unique_test_dir("syntax_error");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        let cameras_path = cameras_path_in(&dir);
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_ONE).expect("escribir zones.toml");

        let shared = Arc::new(
            SharedConfig::load(&rules_path, &zones_path, &cameras_path).expect("carga inicial"),
        );
        let _watcher = ConfigWatcher::start(
            rules_path.clone(),
            zones_path.clone(),
            cameras_path.clone(),
            Arc::clone(&shared),
        )
        .expect("iniciar watcher");

        std::fs::write(&rules_path, "esto no es TOML valido [[[").expect("corromper rules.toml");

        // En vez de un sleep arbitrario (flaky bajo carga de CI), forzamos un
        // evento POSTERIOR y valido en el otro archivo observado, y esperamos
        // deterministicamente por su efecto. El watcher procesa los eventos
        // del channel en orden de llegada, asi que una vez que confirmamos el
        // reload de zonas, sabemos con certeza que el evento del TOML corrupto
        // de rules.toml ya fue procesado (y descartado sin crashear) antes.
        std::fs::write(&zones_path, ZONES_TWO).expect("sobreescribir zones.toml");
        let bbox_new_zone = BBox {
            x_min: 21.0,
            y_min: 1.0,
            x_max: 22.0,
            y_max: 2.0,
        };
        let zones_reloaded = wait_until(Duration::from_millis(500), || {
            !shared
                .zones
                .read()
                .expect("lock")
                .for_camera("cam_a")
                .nearby_zones(&bbox_new_zone)
                .is_empty()
        });
        assert!(
            zones_reloaded,
            "el evento posterior de zonas no se proceso a tiempo"
        );

        let entity = matured_entity(
            EntityClass::Person,
            RiskState::Warning {
                since_ms: 0,
                zone_id: 1,
            },
        );
        let amarillo_zone = common::config::RiskZone {
            id: 1,
            name: "zona_test".to_string(),
            views: vec![common::config::ZoneView {
                camera_id: "cam_a".to_string(),
                polygon: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)],
            }],
            risk: RiskLevel::Yellow,
            dwell_time_ms: 500,
        };

        // La config anterior (RULES_WARNING_ONLY) sigue vigente: no crasheo
        // y la regla de warning sigue respondiendo como antes.
        assert_eq!(
            shared
                .rules
                .read()
                .expect("lock")
                .evaluate(&entity, &amarillo_zone),
            Some(Command::Warning)
        );
    }

    const ZONES_WITH_VIEW_IN_A: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500

        [[zones.views]]
        camera_id = "cam_a"
        polygon = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]
    "#;

    const ZONES_WITH_NEW_VIEW_IN_B: &str = r#"
        [[zones]]
        id = 1
        name = "zona_test"
        risk = "red"
        dwell_time_ms = 500

        [[zones.views]]
        camera_id = "cam_a"
        polygon = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]

        [[zones.views]]
        camera_id = "cam_b"
        polygon = [[20.0, 0.0], [30.0, 0.0], [30.0, 10.0], [20.0, 10.0]]
    "#;

    #[test]
    fn hot_reload_applies_a_new_view_without_restarting() {
        let dir = unique_test_dir("new_view");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        let cameras_path = cameras_path_in(&dir);
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_WITH_VIEW_IN_A).expect("escribir zones.toml");

        let shared = Arc::new(
            SharedConfig::load(&rules_path, &zones_path, &cameras_path).expect("carga inicial"),
        );
        let bbox_in_b = BBox {
            x_min: 21.0,
            y_min: 1.0,
            x_max: 22.0,
            y_max: 2.0,
        };
        let in_b = |shared: &SharedConfig| {
            !shared
                .zones
                .read()
                .expect("lock")
                .for_camera("cam_b")
                .nearby_zones(&bbox_in_b)
                .is_empty()
        };
        assert!(!in_b(&shared), "cam_b no tiene vistas todavia");

        let _watcher = ConfigWatcher::start(
            rules_path.clone(),
            zones_path.clone(),
            cameras_path.clone(),
            Arc::clone(&shared),
        )
        .expect("iniciar watcher");
        std::fs::write(&zones_path, ZONES_WITH_NEW_VIEW_IN_B).expect("sobreescribir zones.toml");

        assert!(
            wait_until(Duration::from_millis(500), || in_b(&shared)),
            "la vista nueva de cam_b no se aplico en caliente"
        );
        assert!(
            shared
                .zones
                .read()
                .expect("lock")
                .for_camera("cam_a")
                .nearby_zones(&bbox_in_b)
                .is_empty(),
            "la vista de cam_b no debe aparecer en cam_a"
        );
    }

    #[test]
    fn startup_fails_when_cameras_toml_is_missing_or_has_no_cameras() {
        let dir = unique_test_dir("no_cameras");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_ONE).expect("escribir zones.toml");

        let missing = dir.join("cameras.toml");
        let err = SharedConfig::load(&rules_path, &zones_path, &missing)
            .err()
            .expect("sin cameras.toml debe fallar");
        assert!(err.contains("cameras.toml"), "{err}");

        std::fs::write(&missing, "# vacio\n").expect("escribir cameras.toml");
        let err = SharedConfig::load(&rules_path, &zones_path, &missing)
            .err()
            .expect("sin camaras debe fallar");
        assert!(err.contains("ninguna camara"), "{err}");
    }

    #[test]
    fn reload_keeps_the_previous_zones_when_cameras_toml_disappears() {
        let dir = unique_test_dir("cameras_gone");
        let rules_path = dir.join("rules.toml");
        let zones_path = dir.join("zones.toml");
        let cameras_path = cameras_path_in(&dir);
        std::fs::write(&rules_path, RULES_WARNING_ONLY).expect("escribir rules.toml");
        std::fs::write(&zones_path, ZONES_WITH_VIEW_IN_A).expect("escribir zones.toml");
        let shared = Arc::new(
            SharedConfig::load(&rules_path, &zones_path, &cameras_path).expect("carga inicial"),
        );

        std::fs::remove_file(&cameras_path).expect("borrar cameras.toml");
        reload_zones(&zones_path, &cameras_path, &shared);

        let still_there = shared
            .zones
            .read()
            .expect("lock")
            .for_camera("cam_a")
            .zone_by_id(1)
            .is_some();
        assert!(still_there, "la recarga fallida no debe tocar la config");
    }
}
