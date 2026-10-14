use common::config::ZonaDeRiesgo;
use common::detection::BBox;
use rstar::{RTree, RTreeObject, AABB};

/// Wrapper de una ZonaDeRiesgo para poder indexarla en el R-Tree
pub struct ZonaIndexada {
    pub zona: ZonaDeRiesgo,
}

impl RTreeObject for ZonaIndexada {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for &(x, y) in &self.zona.poligono {
            if x < min_x { min_x = x; }
            if y < min_y { min_y = y; }
            if x > max_x { max_x = x; }
            if y > max_y { max_y = y; }
        }

        // Si la zona es degenerada sin puntos, devolvemos un punto en el infinito
        if min_x == f64::INFINITY {
            min_x = 0.0; min_y = 0.0; max_x = 0.0; max_y = 0.0;
        }

        AABB::from_corners([min_x, min_y], [max_x, max_y])
    }
}

/// Estructura principal que maneja el índice espacial de zonas
pub struct IndiceZonas {
    tree: RTree<ZonaIndexada>,
}

impl IndiceZonas {
    /// Construye un nuevo índice de zonas de forma optimizada
    pub fn nuevo(zonas: Vec<ZonaDeRiesgo>) -> Self {
        let indexadas = zonas.into_iter().map(|z| ZonaIndexada { zona: z }).collect();
        Self {
            tree: RTree::bulk_load(indexadas),
        }
    }

    /// Busca una zona por id.
    ///
    /// Recorre el indice entero: no hay indice secundario por id, y no hace
    /// falta. Las zonas son pocas (las dibuja un operador a mano) y esto se
    /// consulta solo para las entidades enclavadas en EmergencyStop, que son
    /// la excepcion — no por cada deteccion de cada frame.
    pub fn zona_por_id(&self, id: u32) -> Option<&ZonaDeRiesgo> {
        self.tree.iter().map(|z| &z.zona).find(|z| z.id == id)
    }

    /// Retorna las zonas cuyo "bounding box" (envelope) se solapa con el BBox dado
    pub fn zonas_cercanas(&self, bbox: &BBox) -> Vec<&ZonaDeRiesgo> {
        let envelope = AABB::from_corners(
            [bbox.x_min, bbox.y_min],
            [bbox.x_max, bbox.y_max]
        );

        self.tree
            .locate_in_envelope_intersecting(&envelope)
            .map(|z_idx| &z_idx.zona)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::config::NivelDeRiesgo;

    fn crear_zona(id: u32, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> ZonaDeRiesgo {
        ZonaDeRiesgo {
            id,
            nombre: format!("Zona {}", id),
            poligono: vec![
                (min_x, min_y),
                (max_x, min_y),
                (max_x, max_y),
                (min_x, max_y),
            ],
            riesgo: NivelDeRiesgo::Rojo,
            tiempo_limite_ms: 1000,
        }
    }

    #[test]
    fn test_50_zonas_encuentra_3() {
        let mut zonas = Vec::new();
        // Crear 50 zonas alineadas en X
        for i in 0..50 {
            // Cada zona mide 10x10. 
            // Zona 0: 0-10, Zona 1: 10-20, ..., Zona 10: 100-110
            let x = (i as f64) * 10.0;
            zonas.push(crear_zona(i, x, 0.0, x + 10.0, 10.0));
        }

        let indice = IndiceZonas::nuevo(zonas);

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

        let resultado = indice.zonas_cercanas(&bbox);
        
        assert_eq!(resultado.len(), 3, "Debería retornar exactamente 3 zonas");
        
        let mut ids: Vec<u32> = resultado.iter().map(|z| z.id).collect();
        ids.sort();
        assert_eq!(ids, vec![10, 11, 12], "Los IDs deben ser 10, 11 y 12");
    }

    #[test]
    fn test_bbox_fuera_de_zonas_retorna_vacio() {
        let mut zonas = Vec::new();
        for i in 0..10 {
            let x = (i as f64) * 10.0;
            zonas.push(crear_zona(i, x, 0.0, x + 10.0, 10.0));
        }

        let indice = IndiceZonas::nuevo(zonas);

        // BBox muy lejos en Y
        let bbox = BBox {
            x_min: 5.0,
            y_min: 100.0,
            x_max: 15.0,
            y_max: 110.0,
        };

        let resultado = indice.zonas_cercanas(&bbox);
        assert_eq!(resultado.len(), 0, "Debería retornar un vec vacío");
    }
}
