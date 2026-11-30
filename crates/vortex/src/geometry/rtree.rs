use std::collections::HashMap;

use common::config::RiskZone;
use common::detection::BBox;
use rstar::{AABB, RTree, RTreeObject};

/// Una zona tal como la ve UNA camara: la zona y el poligono de su vista en
/// esa camara. Es lo que se indexa en el R-Tree: el `RiskZone` solo no alcanza
/// porque una zona compartida tiene un poligono distinto por camara.
pub struct IndexedZone {
    pub zone: RiskZone,
    pub polygon: Vec<(f64, f64)>,
}

impl RTreeObject for IndexedZone {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for &(x, y) in &self.polygon {
            if x < min_x {
                min_x = x;
            }
            if y < min_y {
                min_y = y;
            }
            if x > max_x {
                max_x = x;
            }
            if y > max_y {
                max_y = y;
            }
        }

        // Si la zona es degenerada sin puntos, devolvemos un punto en el infinito
        if min_x == f64::INFINITY {
            min_x = 0.0;
            min_y = 0.0;
            max_x = 0.0;
            max_y = 0.0;
        }

        AABB::from_corners([min_x, min_y], [max_x, max_y])
    }
}

/// Indice espacial de las zonas de UNA camara.
pub struct ZoneIndex {
    tree: RTree<IndexedZone>,
}

impl ZoneIndex {
    /// Construye el indice de `camera_id`: una entrada por cada zona que tiene
    /// vista en esa camara, con el poligono de esa vista. Las zonas sin vista
    /// en la camara no entran.
    pub fn for_camera(zones: &[RiskZone], camera_id: &str) -> Self {
        let indexed = zones
            .iter()
            .filter_map(|zone| {
                zone.view_for(camera_id).map(|view| IndexedZone {
                    zone: zone.clone(),
                    polygon: view.polygon.clone(),
                })
            })
            .collect();
        Self {
            tree: RTree::bulk_load(indexed),
        }
    }

    /// Indice sin zonas.
    pub fn empty() -> Self {
        Self { tree: RTree::new() }
    }

    /// Busca una zona por id.
    ///
    /// Recorre el indice entero: no hay indice secundario por id, y no hace
    /// falta. Las zonas son pocas (las dibuja un operador a mano) y esto se
    /// consulta solo para las entidades enclavadas en EmergencyStop, que son
    /// la excepcion — no por cada deteccion de cada frame.
    pub fn zone_by_id(&self, id: u32) -> Option<&RiskZone> {
        self.tree.iter().map(|z| &z.zone).find(|z| z.id == id)
    }

    /// Retorna las zonas cuyo "bounding box" (envelope) se solapa con el BBox dado
    pub fn nearby_zones(&self, bbox: &BBox) -> Vec<&IndexedZone> {
        let envelope = AABB::from_corners([bbox.x_min, bbox.y_min], [bbox.x_max, bbox.y_max]);

        self.tree
            .locate_in_envelope_intersecting(&envelope)
            .collect()
    }
}

/// Los indices de todas las camaras: lo que guarda `SharedConfig.zones`.
///
/// Se arma una vez por carga o recarga de zonas, fuera del lock, y un cuadro
/// consulta solo el indice de su camara. Una camara que no esta en
/// `cameras.toml` no tiene indice: sus vistas se cargan pero no se evaluan
/// (ADR-15, decision 6).
pub struct ZonesByCamera {
    by_camera: HashMap<String, ZoneIndex>,
    empty: ZoneIndex,
}

impl ZonesByCamera {
    /// `camera_ids` son las camaras de `cameras.toml`: solo ellas reciben
    /// indice.
    pub fn nuevo(zones: &[RiskZone], camera_ids: &[String]) -> Self {
        let by_camera = camera_ids
            .iter()
            .map(|id| (id.clone(), ZoneIndex::for_camera(zones, id)))
            .collect();
        Self {
            by_camera,
            empty: ZoneIndex::empty(),
        }
    }

    /// El indice de la camara. Una camara desconocida, o sin vistas, da un
    /// indice vacio: no abre incidentes, pero su telemetria sigue saliendo.
    pub fn for_camera(&self, camera_id: &str) -> &ZoneIndex {
        self.by_camera.get(camera_id).unwrap_or(&self.empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::config::{RiskLevel, ZoneView};

    fn create_zone(id: u32, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> RiskZone {
        RiskZone {
            id,
            name: format!("Zona {}", id),
            views: vec![ZoneView {
                camera_id: "cam_a".to_string(),
                polygon: vec![
                    (min_x, min_y),
                    (max_x, min_y),
                    (max_x, max_y),
                    (min_x, max_y),
                ],
            }],
            risk: RiskLevel::Red,
            dwell_time_ms: 1000,
        }
    }

    #[test]
    fn test_50_zonas_encuentra_3() {
        let mut zones = Vec::new();
        // Crear 50 zonas alineadas en X
        for i in 0..50 {
            // Cada zona mide 10x10.
            // Zona 0: 0-10, Zona 1: 10-20, ..., Zona 10: 100-110
            let x = (i as f64) * 10.0;
            zones.push(create_zone(i, x, 0.0, x + 10.0, 10.0));
        }

        let indice = ZoneIndex::for_camera(&zones, "cam_a");

        // Creamos un BBox que vaya de X=105 a X=125
        // Chocará con:
        // Zona 10 (100 a 110) - en el rango 105-110
        // Zona 11 (110 a 120) - la cruza entera
        // Zona 12 (120 a 130) - en el rango 120-125
        let bbox = BBox {
            x_min: 105.0,
            y_min: 2.0,
            x_max: 125.0,
            y_max: 8.0,
        };

        let result = indice.nearby_zones(&bbox);

        assert_eq!(result.len(), 3, "Debería retornar exactamente 3 zonas");

        let mut ids: Vec<u32> = result.iter().map(|z| z.zone.id).collect();
        ids.sort();
        assert_eq!(ids, vec![10, 11, 12], "Los IDs deben ser 10, 11 y 12");
    }

    #[test]
    fn test_bbox_fuera_de_zonas_retorna_vacio() {
        let mut zones = Vec::new();
        for i in 0..10 {
            let x = (i as f64) * 10.0;
            zones.push(create_zone(i, x, 0.0, x + 10.0, 10.0));
        }

        let indice = ZoneIndex::for_camera(&zones, "cam_a");

        // BBox muy lejos en Y
        let bbox = BBox {
            x_min: 5.0,
            y_min: 100.0,
            x_max: 15.0,
            y_max: 110.0,
        };

        let result = indice.nearby_zones(&bbox);
        assert_eq!(result.len(), 0, "Debería retornar un vec vacío");
    }

    #[test]
    fn zones_by_camera_gives_each_camera_only_its_own_views() {
        let mut shared = create_zone(1, 0.0, 0.0, 10.0, 10.0);
        shared.views.push(ZoneView {
            camera_id: "cam_b".to_string(),
            polygon: vec![(50.0, 50.0), (60.0, 50.0), (60.0, 60.0), (50.0, 60.0)],
        });
        let only_a = create_zone(2, 20.0, 0.0, 30.0, 10.0);
        let cameras = vec!["cam_a".to_string(), "cam_b".to_string()];
        let index = ZonesByCamera::nuevo(&[shared, only_a], &cameras);

        let everywhere = BBox {
            x_min: -1.0,
            y_min: -1.0,
            x_max: 100.0,
            y_max: 100.0,
        };
        let ids_of = |camera: &str| {
            let mut ids: Vec<u32> = index
                .for_camera(camera)
                .nearby_zones(&everywhere)
                .iter()
                .map(|z| z.zone.id)
                .collect();
            ids.sort();
            ids
        };

        assert_eq!(ids_of("cam_a"), vec![1, 2]);
        assert_eq!(ids_of("cam_b"), vec![1]);
        // Cada camara devuelve el poligono de SU vista.
        let b_hits = index.for_camera("cam_b").nearby_zones(&everywhere);
        assert_eq!(b_hits[0].polygon[0], (50.0, 50.0));
    }

    #[test]
    fn a_camera_missing_from_cameras_toml_is_not_evaluated() {
        let mut zone = create_zone(1, 0.0, 0.0, 10.0, 10.0);
        zone.views[0].camera_id = "cam_borrada".to_string();
        let index = ZonesByCamera::nuevo(&[zone], &["cam_a".to_string()]);
        let bbox = BBox {
            x_min: 1.0,
            y_min: 1.0,
            x_max: 2.0,
            y_max: 2.0,
        };

        assert!(
            index
                .for_camera("cam_borrada")
                .nearby_zones(&bbox)
                .is_empty()
        );
        assert!(index.for_camera("cam_a").nearby_zones(&bbox).is_empty());
        assert!(index.for_camera("desconocida").zone_by_id(1).is_none());
    }
}
