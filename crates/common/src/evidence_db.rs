//! Donde esta la base de evidencia y que version del esquema tiene.
//!
//! BLACKBOX la escribe (`data/incidents.db`) y PULSE la lee, en solo lectura,
//! para el historial de cada persona. Los dos tienen que coincidir en la ruta
//! y en la version, asi que el contrato vive aca y no en cada crate, igual que
//! los mensajes en `messages` y los clips en `clips`.

/// Ruta de la base, relativa al directorio de trabajo: BLACKBOX y PULSE tienen
/// que correr en el mismo.
pub const DB_PATH: &str = "data/incidents.db";

/// Version del esquema, guardada en `PRAGMA user_version`. BLACKBOX la crea y
/// migra las anteriores; PULSE solo lee una base de esta version.
///
/// - 1: tabla `incidents`.
/// - 2: suma `clips` (VORTEX-32a).
/// - 3: suma `attentions` (VORTEX-34).
pub const SCHEMA_VERSION: i64 = 3;
