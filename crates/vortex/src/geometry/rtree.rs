use common::config::RiskZone;
use common::detection::BBox;
use rstar::{AABB, RTree, RTreeObject};

/// Wrapper de una RiskZone para poder indexarla en el R-Tree
pub struct IndexedZone {
    pub zone: RiskZone,
}

impl RTreeObject for IndexedZone {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for &(x, y) in &self.zone.polygon {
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

/// Estructura principal que maneja el índice espacial de zonas
pub struct ZoneIndex {
    tree: RTree<IndexedZone>,
}

impl ZoneIndex {
    /// Construye un nuevo índice de zonas de forma optimizada
    pub fn nuevo(zones: Vec<RiskZone>) -> Self {
        let indexed = zones.into_iter().map(|z| IndexedZone { zone: z }).collect();
        Self {
            tree: RTree::bulk_load(indexed),
        }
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
    pub fn nearby_zones(&self, bbox: &BBox) -> Vec<&RiskZone> {
        let envelope = AABB::from_corners([bbox.x_min, bbox.y_min], [bbox.x_max, bbox.y_max]);

        self.tree
            .locate_in_envelope_intersecting(&envelope)
            .map(|z_idx| &z_idx.zone)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::config::RiskLevel;

    fn create_zone(id: u32, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> RiskZone {
        RiskZone {
            id,
            name: format!("Zona {}", id),
            polygon: vec![
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ],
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

        let indice = ZoneIndex::nuevo(zones);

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

        let mut ids: Vec<u32> = result.iter().map(|z| z.id).collect();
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

        let indice = ZoneIndex::nuevo(zones);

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
}
