use serde::{Deserialize, Serialize};

/// Nivel de gravedad de una zona de riesgo.
///
/// Decide hasta donde puede escalar la FSM: rojo llega hasta paro de
/// emergencia, amarillo solo hasta advertencia, y verde nunca autoriza un
/// comando (una entidad en zona verde se queda en Safe).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    /// Zona segura.
    Green,
    /// Preocupacion / advertencia.
    Yellow,
    /// Peligro inminente / paro de maquina.
    Red,
}

/// Un dibujo de una zona en una camara: el poligono vive en el plano de ESA
/// camara (ADR-15, enmienda a ADR-07).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ZoneView {
    pub camera_id: String,

    /// Vertices (X, Y) del poligono en el sistema de coordenadas de la camara
    /// `camera_id`, ya pasado por la homografia de esa camara. Mientras todas
    /// las camaras usen la calibracion de prueba (VORTEX-24) son metros de la
    /// escala fija, no un plano de piso comun a todas.
    pub polygon: Vec<(f64, f64)>,
}

/// Una zona de riesgo del piso de planta.
///
/// Es una sola zona aunque la vean varias camaras: el nombre, el riesgo y la
/// permanencia son de la zona, y cada camara que la comparte aporta su propio
/// dibujo en `views`. Nunca hay dos vistas de la misma camara (ADR-15).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskZone {
    pub id: u32,
    pub name: String,

    /// Una vista por camara que ve la zona. Una sola vista es una zona
    /// independiente de esa camara; varias, una zona compartida.
    pub views: Vec<ZoneView>,
    pub risk: RiskLevel,

    /// Histeresis: cuanto tiempo debe permanecer una entidad dentro antes de
    /// que la FSM avance de estado. Filtra los falsos positivos por
    /// detecciones transitorias y por parpadeo del detector.
    pub dwell_time_ms: u64,
}

impl RiskZone {
    /// La vista de la zona en la camara `camera_id`, si la zona la tiene.
    pub fn view_for(&self, camera_id: &str) -> Option<&ZoneView> {
        self.views.iter().find(|v| v.camera_id == camera_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone_with_views(cameras: &[&str]) -> RiskZone {
        RiskZone {
            id: 1,
            name: "z".to_string(),
            views: cameras
                .iter()
                .enumerate()
                .map(|(i, c)| ZoneView {
                    camera_id: (*c).to_string(),
                    polygon: vec![(i as f64, 0.0), (i as f64 + 1.0, 1.0)],
                })
                .collect(),
            risk: RiskLevel::Red,
            dwell_time_ms: 0,
        }
    }

    #[test]
    fn view_for_returns_the_view_of_that_camera_only() {
        let zone = zone_with_views(&["a", "b"]);

        assert_eq!(zone.view_for("b").map(|v| v.polygon[0]), Some((1.0, 0.0)));
        assert_eq!(zone.view_for("a").map(|v| v.polygon[0]), Some((0.0, 0.0)));
    }

    #[test]
    fn view_for_is_none_for_a_camera_without_a_view() {
        assert!(zone_with_views(&["a"]).view_for("b").is_none());
    }
}
