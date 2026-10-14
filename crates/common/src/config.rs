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

/// Una zona de riesgo del piso de planta.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskZone {
    pub id: u32,
    pub name: String,

    /// Vertices (X, Y) del poligono en METROS sobre el piso, no en pixeles:
    /// ya pasaron por la homografia de la camara. Es lo que permite que una
    /// misma zona sirva para varias camaras que miran el mismo piso.
    pub polygon: Vec<(f64, f64)>,
    pub risk: RiskLevel,

    /// Histeresis: cuanto tiempo debe permanecer una entidad dentro antes de
    /// que la FSM avance de estado. Filtra los falsos positivos por
    /// detecciones transitorias y por parpadeo del detector.
    pub dwell_time_ms: u64,
}
