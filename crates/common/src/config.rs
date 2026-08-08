use serde::{Deserialize, Serialize};

// Nivel de gravedad de la zona de riesgo
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum NivelDeRiesgo {
  Verde, // Zona segura
  Amarillo, // Preocupación / Advertencia
  Rojo // Peligro inminente / paro de Máquina
}

// Representa una zona de riesgo en la máquina de producción
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZonaDeRiesgo {
  pub id: u32,
  pub nombre: String,

  // Los vertices (X, Y) del polígono en la imagen
  pub poligono: Vec<(f64, f64)>,
  pub riesgo: NivelDeRiesgo,

  // Histéresis: Tiempo en milisegundos que un objeto debe permanecer
  // en la zona antes de que se dispare una alerta (evita falsos positivos porparpadeos)
  pub tiempo_limite_ms: u64,
}
