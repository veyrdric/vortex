use std::collections::VecDeque;

use crate::ppe::PpeMemory;

/// Capacidad inicial del historial de posicion, para evitar reallocs en el
/// hot path durante los primeros frames de una entidad recien detectada.
/// Alcanza para varios segundos de historial a la tasa de frames esperada;
/// el limite superior real lo debe imponer quien empuje posiciones (FSM),
/// no esta estructura.
const POSITION_HISTORY_INITIAL_CAPACITY: usize = 30;

/// Clases de entidad detectadas por el pipeline de vision.
/// Enum de tamaño fijo en vez de `String` para evitar allocs de heap
/// en el hot path del motor de decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityClass {
    Person,
    Helmet,
    NoHelmet,
    Vest,
    NoVest,
    Mask,
    NoMask,
    Coat,
    NoCoat,
}

impl EntityClass {
    /// Inversa de `as_str`: la clase que acepta el pipeline al leer una
    /// deteccion y la que acepta el motor de reglas al leer `rules.toml` salen
    /// de esta misma tabla, asi nunca divergen. `None` si el nombre no se conoce.
    pub fn from_name(name: &str) -> Option<EntityClass> {
        match name {
            "person" => Some(EntityClass::Person),
            "helmet" => Some(EntityClass::Helmet),
            "no_helmet" => Some(EntityClass::NoHelmet),
            "vest" => Some(EntityClass::Vest),
            "no_vest" => Some(EntityClass::NoVest),
            "mask" => Some(EntityClass::Mask),
            "no_mask" => Some(EntityClass::NoMask),
            "coat" => Some(EntityClass::Coat),
            "no_coat" => Some(EntityClass::NoCoat),
            _ => None,
        }
    }

    /// Nombre canonico de la clase: el mismo que envia el detector y que se
    /// escribe en `rules.toml`. El evento de alerta lo lleva tal cual, asi
    /// una linea del log se cruza directamente con la regla que la disparo.
    pub fn as_str(self) -> &'static str {
        match self {
            EntityClass::Person => "person",
            EntityClass::Helmet => "helmet",
            EntityClass::NoHelmet => "no_helmet",
            EntityClass::Vest => "vest",
            EntityClass::NoVest => "no_vest",
            EntityClass::Mask => "mask",
            EntityClass::NoMask => "no_mask",
            EntityClass::Coat => "coat",
            EntityClass::NoCoat => "no_coat",
        }
    }
}

/// Estado de riesgo de una entidad rastreada respecto a las zonas de riesgo.
/// Los timestamps son `since_ms`/`triggered_at_ms`: milisegundos tomados del
/// `timestamp_ms` del frame sensado (ver common::detection), NO del reloj de
/// la CPU receptora. Esto mantiene la histeresis determinista frente a
/// jitter de red, colas de ZeroMQ o pausas del pipeline Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskState {
    Safe,
    Approaching { since_ms: u64, zone_id: u32 },
    Warning { since_ms: u64, zone_id: u32 },
    Critical { since_ms: u64, zone_id: u32 },
    EmergencyStop { zone_id: u32, triggered_at_ms: u64 },
}

/// Entidad rastreada por el pipeline de vision (persona, track_id de ByteTrack)
/// junto con su historial de posiciones en el mundo (metros). El tercer valor
/// de cada tupla es el `timestamp_ms` del frame sensado, no un `Instant` local.
#[derive(Debug, Clone)]
pub struct TrackedEntity {
    pub track_id: u64,
    pub class: EntityClass,
    pub state: RiskState,
    /// Timestamp del primer cuadro de la bajada de riesgo en curso (ver
    /// `update_state`), o `None` si la entidad no esta bajando. Es privado: lo
    /// manejan solo `update_state` y `mark_absent`.
    pub(super) downgrading_since_ms: Option<u64>,
    /// Lo ultimo que se vio de cada prenda de la persona (ADR-16). Vive en la
    /// entidad para que la limpieza por camara la borre junto con ella. En las
    /// entidades que no son personas queda vacio.
    pub ppe: PpeMemory,
    position_history: VecDeque<(f64, f64, u64)>,
}

impl TrackedEntity {
    /// Crea una nueva entidad rastreada en estado `Safe`, sin historial de posicion.
    pub fn new(track_id: u64, class: EntityClass) -> Self {
        Self {
            track_id,
            class,
            state: RiskState::Safe,
            downgrading_since_ms: None,
            ppe: PpeMemory::default(),
            position_history: VecDeque::with_capacity(POSITION_HISTORY_INITIAL_CAPACITY),
        }
    }

    /// Empuja una nueva posicion al historial, garantizando que nunca supere
    /// `max_len` sin importar si `max_len` bajo respecto a la llamada anterior
    /// (p. ej. la entidad cruzo de una zona con histeresis larga a una corta).
    /// `max_len == 0` vacia el historial por completo.
    pub fn push_position(&mut self, x: f64, y: f64, timestamp_ms: u64, max_len: usize) {
        if max_len == 0 {
            self.position_history.clear();
            return;
        }

        while self.position_history.len() >= max_len {
            self.position_history.pop_front();
        }
        self.position_history.push_back((x, y, timestamp_ms));
    }

    /// La entidad dejo de verse (pasada la gracia de ausencia del pipeline):
    /// vuelve a `Safe` en el acto y olvida la bajada en curso. No pasa por la
    /// tolerancia de salida de `update_state`: "no se la ve" y "se la ve
    /// afuera" son cosas distintas, y la ausencia ya tiene su propia gracia.
    /// `EmergencyStop` es terminal y no cambia.
    pub fn mark_absent(&mut self) {
        self.downgrading_since_ms = None;
        if !matches!(self.state, RiskState::EmergencyStop { .. }) {
            self.state = RiskState::Safe;
        }
    }

    /// Acceso de solo lectura al historial de posicion, para evaluacion de
    /// reglas o tests.
    pub fn position_history(&self) -> &VecDeque<(f64, f64, u64)> {
        &self.position_history
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_entity_starts_in_safe_state_with_empty_history() {
        let entity = TrackedEntity::new(7, EntityClass::NoHelmet);

        assert_eq!(entity.track_id, 7);
        assert_eq!(entity.class, EntityClass::NoHelmet);
        assert_eq!(entity.state, RiskState::Safe);
        assert!(entity.position_history().is_empty());
    }

    /// Todas las variantes de `EntityClass`, en el orden de `class_index`.
    const ALL_CLASSES: [EntityClass; 9] = [
        EntityClass::Person,
        EntityClass::Helmet,
        EntityClass::NoHelmet,
        EntityClass::Vest,
        EntityClass::NoVest,
        EntityClass::Mask,
        EntityClass::NoMask,
        EntityClass::Coat,
        EntityClass::NoCoat,
    ];

    /// Indice de cada variante en `ALL_CLASSES`. El match es exhaustivo y sin
    /// comodin: al agregar una variante a `EntityClass`, este modulo deja de
    /// compilar hasta asignarle un indice, y el test exige que ese indice
    /// coincida con su posicion en `ALL_CLASSES`.
    fn class_index(class: EntityClass) -> usize {
        match class {
            EntityClass::Person => 0,
            EntityClass::Helmet => 1,
            EntityClass::NoHelmet => 2,
            EntityClass::Vest => 3,
            EntityClass::NoVest => 4,
            EntityClass::Mask => 5,
            EntityClass::NoMask => 6,
            EntityClass::Coat => 7,
            EntityClass::NoCoat => 8,
        }
    }

    /// El nombre de cada clase tiene que ser reconocido por los dos parsers:
    /// el de vision (lo que envia el detector) y el de `rules.toml` (lo que
    /// escribe el operador). Si divergen, el log firma una clase que no
    /// coincide con ninguna regla.
    #[test]
    fn as_str_round_trips_through_the_vision_and_rules_parsers() {
        for (position, class) in ALL_CLASSES.into_iter().enumerate() {
            assert_eq!(
                class_index(class),
                position,
                "ALL_CLASSES desalineado con class_index"
            );

            let name = class.as_str();
            assert_eq!(
                crate::pipeline::parse_entity_class(name),
                Some(class),
                "el parser de vision no reconoce '{name}'"
            );
            assert_eq!(
                crate::rules::engine::parse_entity_class(name),
                Ok(class),
                "el parser de rules.toml no reconoce '{name}'"
            );
        }
    }

    #[test]
    fn new_entity_preallocates_position_history_capacity() {
        let entity = TrackedEntity::new(1, EntityClass::Person);

        assert!(entity.position_history().capacity() >= POSITION_HISTORY_INITIAL_CAPACITY);
    }

    #[test]
    fn push_position_never_exceeds_max_len() {
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        for i in 0..10u64 {
            entity.push_position(i as f64, i as f64, i, 3);
        }

        assert_eq!(entity.position_history().len(), 3);
        // Debe conservar las 3 mas recientes, descartando las viejas.
        assert_eq!(entity.position_history().back(), Some(&(9.0, 9.0, 9)));
    }

    #[test]
    fn push_position_handles_dynamic_shrink_and_zero_capacity() {
        let mut entity = TrackedEntity::new(1, EntityClass::Person);

        // Simula zona de histeresis larga.
        for i in 0..10u64 {
            entity.push_position(0.0, 0.0, i, 10);
        }
        assert_eq!(entity.position_history().len(), 10);

        // Cruza a zona de histeresis corta: debe encogerse, no solo perder 1.
        entity.push_position(1.0, 1.0, 99, 3);
        assert_eq!(entity.position_history().len(), 3);

        // Cruza a zona de alarma inmediata (max_len = 0): debe vaciarse por completo.
        entity.push_position(2.0, 2.0, 100, 0);
        assert!(entity.position_history().is_empty());
    }
}
