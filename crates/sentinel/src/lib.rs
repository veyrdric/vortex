//! SENTINEL — fusion multicamara. Ocupa el lugar donde hoy esta el pipeline
//! Python frente a VORTEX: bindea el puerto de ingesta, cada proceso de vision
//! se conecta, y emite un unico flujo de entidades con identidad global.
//!
//! Ver `docs/rust-vortex/decisiones/ADR-09_sentinel_fusion.md` para las
//! decisiones de diseño y el orden de las fases.

pub mod identity;
pub mod relay;
