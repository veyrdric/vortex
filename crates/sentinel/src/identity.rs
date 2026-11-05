//! Identidad global de entidades vistas por varias camaras.
//!
//! El `track_id` que entrega ByteTrack es local a su proceso: la camara 1 y la
//! camara 2 numeran sus tracks desde 1 cada una. VORTEX indexa su FSM con
//! `HashMap<u64, TrackedEntity>`, asi que dos personas distintas con el mismo
//! `track_id` compartirian una sola maquina de estados: el enclavamiento de
//! una liberaria el de la otra. Este registro traduce `(camera_id, track_id)`
//! a un id global antes de que VORTEX vea nada.
//!
//! Es un CONTADOR, no un hash de la clave. Un hash seria apatrida y comodo,
//! pero colisiona sin aviso y produce ids enormes y no reproducibles; un
//! contador deja el mapa completo a la vista para auditar, que es lo que se
//! quiere cuando hay que explicar por que se freno una maquina.

use std::collections::HashMap;

/// Cuanto tiempo se conserva la equivalencia de un track que dejo de verse.
/// Espeja el timeout de entidades de VORTEX: si el motor ya olvido la entidad,
/// mantener su id global solo sirve para que un `track_id` reciclado herede
/// una identidad ajena.
pub const TRACK_TIMEOUT_MS: u64 = 2000;

struct Entry {
    global_id: u64,
    last_seen_ms: u64,
}

#[derive(Default)]
pub struct GlobalIdRegistry {
    entries: HashMap<(String, u64), Entry>,
    next_id: u64,
}

impl GlobalIdRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Devuelve el id global de `(camera_id, track_id)`, creandolo si es la
    /// primera vez que se ve. `timestamp_ms` es el del frame sensado, no el
    /// reloj local: misma razon que en la FSM de VORTEX, mantener el
    /// comportamiento determinista frente a jitter de red.
    pub fn global_id(&mut self, camera_id: &str, track_id: u64, timestamp_ms: u64) -> u64 {
        // `entry` requiere construir la clave (y por lo tanto clonar el
        // camera_id) incluso cuando ya existe, que es el caso del 99% de los
        // frames. Se busca primero y recien se clona al dar de alta.
        if let Some(entry) = self.entries.get_mut(&(camera_id.to_string(), track_id)) {
            entry.last_seen_ms = entry.last_seen_ms.max(timestamp_ms);
            return entry.global_id;
        }

        self.next_id += 1;
        self.entries.insert(
            (camera_id.to_string(), track_id),
            Entry {
                global_id: self.next_id,
                last_seen_ms: timestamp_ms,
            },
        );
        self.next_id
    }

    /// Olvida los tracks que no se ven hace mas de `TRACK_TIMEOUT_MS`.
    /// Sin esto el mapa crece para siempre: una planta que corre en turnos de
    /// 24 h acumula un par de entradas por persona y por reaparicion.
    /// Devuelve cuantas equivalencias se liberaron.
    pub fn expire(&mut self, now_ms: u64) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now_ms.saturating_sub(entry.last_seen_ms) <= TRACK_TIMEOUT_MS);
        before - self.entries.len()
    }

    /// Cuantas equivalencias activas hay. Util para telemetria y tests.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// El defecto que motiva el modulo: sin traduccion, el track 1 de cada
    /// camara entra a VORTEX como la misma entidad.
    #[test]
    fn the_same_track_id_from_two_cameras_gets_two_different_global_ids() {
        let mut registry = GlobalIdRegistry::new();

        let cam1 = registry.global_id("cam_industrial_01", 1, 1000);
        let cam2 = registry.global_id("cam_industrial_02", 1, 1000);

        assert_ne!(
            cam1, cam2,
            "dos camaras distintas no pueden compartir identidad"
        );
    }

    #[test]
    fn the_same_track_keeps_its_global_id_across_frames() {
        let mut registry = GlobalIdRegistry::new();

        let first = registry.global_id("cam_industrial_01", 7, 1000);
        let second = registry.global_id("cam_industrial_01", 7, 1066);
        let third = registry.global_id("cam_industrial_01", 7, 1133);

        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(
            registry.len(),
            1,
            "no deberia dar de alta una entrada por frame"
        );
    }

    #[test]
    fn a_track_still_being_seen_is_never_expired() {
        let mut registry = GlobalIdRegistry::new();
        let id = registry.global_id("cam_industrial_01", 1, 1000);

        // Se lo sigue viendo bien pasado el timeout.
        for t in (1000..10_000).step_by(100) {
            registry.global_id("cam_industrial_01", 1, t);
            registry.expire(t);
        }

        assert_eq!(registry.global_id("cam_industrial_01", 1, 10_000), id);
    }

    /// ByteTrack recicla `track_id` despues de un hueco. Esa segunda persona
    /// NO es la primera, y sin ReID no hay forma de saber que lo fuera: tiene
    /// que recibir una identidad nueva.
    #[test]
    fn a_recycled_track_id_after_the_timeout_gets_a_new_identity() {
        let mut registry = GlobalIdRegistry::new();
        let original = registry.global_id("cam_industrial_01", 1, 1000);

        let liberadas = registry.expire(1000 + TRACK_TIMEOUT_MS + 1);
        assert_eq!(liberadas, 1);

        let recycled = registry.global_id("cam_industrial_01", 1, 1000 + TRACK_TIMEOUT_MS + 2);
        assert_ne!(original, recycled);
    }

    #[test]
    fn expiring_one_camera_does_not_disturb_the_other() {
        let mut registry = GlobalIdRegistry::new();
        registry.global_id("cam_industrial_01", 1, 1000);
        let activa = registry.global_id("cam_industrial_02", 1, 1000);

        // La camara 2 sigue reportando; la 1 se quedo muda.
        let ahora = 1000 + TRACK_TIMEOUT_MS + 1;
        registry.global_id("cam_industrial_02", 1, ahora);
        registry.expire(ahora);

        assert_eq!(registry.len(), 1);
        assert_eq!(registry.global_id("cam_industrial_02", 1, ahora), activa);
    }
}
