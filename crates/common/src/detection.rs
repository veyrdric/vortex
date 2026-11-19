use serde::{Deserialize, Serialize};

/// Paquete completo de un frame enviado desde el pipeline de visión.
/// Es la unidad de trabajo principal que VORTEX consume por ZeroMQ.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    /// Contador secuencial de frames desde que arrancó el pipeline
    pub frame_id: u64,
    /// Timestamp en milisegundos (Unix epoch) del momento de captura
    pub timestamp_ms: u64,
    /// Identificador de la cámara que generó este frame
    pub camera_id: String,
    /// Resolución del frame (necesaria para la homografía)
    pub frame_width: u32,
    pub frame_height: u32,
    /// Lista de entidades detectadas y rastreadas en este frame
    pub detections: Vec<Detection>,
}

/// Una detección individual con tracking ID asignado por ByteTrack.
/// track_id es OBLIGATORIO — ByteTrack siempre lo provee.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Detection {
    /// ID único y persistente por entidad. Asignado por ByteTrack.
    /// La FSM de VORTEX usa este ID para mantener el estado de cada persona.
    pub track_id: u64,
    pub class_id: u32,
    /// Clase detectada. Para EPP: "person", "helmet", "no_helmet", "vest", "no_vest",
    /// "mask", "no_mask", "coat", "no_coat"
    pub class_name: String,
    pub confidence: f32,
    /// Bounding box en píxeles: [x_min, y_min, x_max, y_max]
    pub bbox: [f64; 4],
}

/// Representación con nombres para facilitar cálculos geométricos en VORTEX.
/// Evita acceder al array por índice ([0], [1]...) y hace el código más legible.
#[derive(Debug, Clone, Copy)]
pub struct BBox {
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

impl Detection {
    /// Convierte el array bbox a la estructura con nombres para cálculos geométricos.
    /// Usado por el motor SAT y R-Tree de VORTEX.
    pub fn bounding_box(&self) -> BBox {
        BBox {
            x_min: self.bbox[0],
            y_min: self.bbox[1],
            x_max: self.bbox[2],
            y_max: self.bbox[3],
        }
    }

    /// Retorna el punto inferior central del bounding box.
    /// Representa los "pies" de la persona — el punto que determina
    /// en qué parte del suelo está parada.
    pub fn center_bottom(&self) -> (f64, f64) {
        let b = self.bounding_box();
        ((b.x_min + b.x_max) / 2.0, b.y_max)
    }

    /// Las dos esquinas INFERIORES del bounding box, de izquierda a derecha.
    ///
    /// Es el único borde del bbox que está sobre el piso, y por lo tanto el
    /// único que una homografía del piso puede proyectar correctamente. Las
    /// esquinas superiores están a la altura de la cabeza: proyectarlas con
    /// esa misma matriz devuelve la posición que tendrían si estuvieran
    /// acostadas en el suelo, varios metros más lejos y hacia el horizonte.
    ///
    /// Reemplaza a un `as_polygon()` que entregaba las cuatro esquinas. Esa
    /// API invitaba justamente al error que documenta ADR-07: la entidad se
    /// evaluaba como un cuadrilátero estirado e intersectaba zonas donde la
    /// persona no estaba parada.
    pub fn bottom_edge(&self) -> ((f64, f64), (f64, f64)) {
        let b = self.bounding_box();
        ((b.x_min, b.y_max), (b.x_max, b.y_max))
    }
}

impl BBox {
    /// Retorna el área del bounding box en píxeles cuadrados.
    pub fn area(&self) -> f64 {
        (self.x_max - self.x_min) * (self.y_max - self.y_min)
    }
}
