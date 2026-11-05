//! Contrato de los mensajes de evidencia que VORTEX emite hacia PULSE y
//! BLACKBOX (ADR-14, seccion 2).
//!
//! Es la unica definicion de los nombres de los campos: VORTEX serializa con
//! estos structs y PULSE deserializa con los mismos, asi un campo renombrado
//! de un lado deja de compilar o de deserializar del otro, en lugar de llegar
//! vacio sin aviso. BLACKBOX no los usa para leer: firma el objeto completo
//! que recibe, sea del tipo que sea (enmienda del 05-11 de ADR-12).
//!
//! Cada mensaje es un objeto JSON con un campo `type` que dice que es. Hoy
//! existen `incident_opened` e `incident_closed`. ADR-14 suma mas adelante
//! `heartbeat` (VORTEX-49) y `config_changed` (VORTEX-50), que se agregan
//! como variantes nuevas de `EvidenceEvent`.

use serde::{Deserialize, Serialize};

/// Un mensaje de evidencia. El nombre de la variante, en snake_case, va en el
/// campo `type` del mismo objeto: `{"type":"incident_opened", ...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EvidenceEvent {
    IncidentOpened(IncidentOpened),
    IncidentClosed(IncidentClosed),
}

/// Empezo un incidente: una persona, en una zona, incumpliendo una regla
/// (ADR-14, seccion 4 bis). Lleva los siete campos del evento de alerta de
/// ADR-12 mas el `incident_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentOpened {
    /// UUID v7 en texto. Lo asigna VORTEX al abrir el incidente y lo repite
    /// el `IncidentClosed` correspondiente.
    pub incident_id: String,
    pub track_id: u64,
    pub zone_id: u32,
    pub camera_id: String,
    /// Nombre canonico de la clase EPP, el mismo de `rules.toml`.
    pub class: String,
    /// Nombre de la regla ganadora por especificidad (ADR-08).
    pub rule: String,
    /// Comando que autorizo la regla: `warning` o `emergency_stop`.
    pub command: String,
    /// Hora del cuadro en que se autorizo el comando por primera vez.
    pub timestamp_ms: u64,
}

/// Termino un incidente. "Cerrado" quiere decir que la condicion dejo de
/// observarse, no que alguien lo atendio (ADR-14, seccion 4 bis).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentClosed {
    pub incident_id: String,
    /// Hora de la ultima autorizacion del incidente, no la del cuadro en que
    /// se decidio cerrarlo: asi la duracion registrada es la real.
    pub timestamp_ms: u64,
    pub reason: CloseReason,
}

/// Por que se cerro un incidente.
///
/// Hoy existen los dos que decide VORTEX con el reloj de los cuadros.
/// ADR-14 agrega `config_changed` (VORTEX-50) y `engine_stopped` /
/// `engine_restarted` (VORTEX-49).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// La regla dejo de autorizar durante 2 s con la persona todavia rastreada.
    LeftZone,
    /// La persona no se vio durante 2 s y el motor borro la entidad.
    EntityLost,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened() -> EvidenceEvent {
        EvidenceEvent::IncidentOpened(IncidentOpened {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            track_id: 7,
            zone_id: 3,
            camera_id: "cam_industrial_01".to_string(),
            class: "no_helmet".to_string(),
            rule: "no_helmet_red_emergency".to_string(),
            command: "emergency_stop".to_string(),
            timestamp_ms: 1_700_000_000_000,
        })
    }

    fn closed(reason: CloseReason) -> EvidenceEvent {
        EvidenceEvent::IncidentClosed(IncidentClosed {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            timestamp_ms: 1_700_000_002_000,
            reason,
        })
    }

    #[test]
    fn each_variant_serializes_with_its_type_tag_and_round_trips() {
        for (event, expected_type) in [
            (opened(), "incident_opened"),
            (closed(CloseReason::LeftZone), "incident_closed"),
        ] {
            let json = serde_json::to_string(&event).expect("serializa");
            let value: serde_json::Value = serde_json::from_str(&json).expect("JSON valido");
            assert_eq!(value["type"], expected_type);

            let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
            assert_eq!(back, event);
        }
    }

    #[test]
    fn incident_opened_has_the_eight_contract_fields_plus_type() {
        let value = serde_json::to_value(opened()).expect("serializa");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("objeto")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "camera_id",
                "class",
                "command",
                "incident_id",
                "rule",
                "timestamp_ms",
                "track_id",
                "type",
                "zone_id"
            ]
        );
    }

    #[test]
    fn close_reasons_serialize_in_snake_case_and_round_trip() {
        for (reason, expected) in [
            (CloseReason::LeftZone, "left_zone"),
            (CloseReason::EntityLost, "entity_lost"),
        ] {
            let event = closed(reason);
            let json = serde_json::to_string(&event).expect("serializa");
            let value: serde_json::Value = serde_json::from_str(&json).expect("JSON valido");
            assert_eq!(value["reason"], expected);

            let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
            assert_eq!(back, event);
        }
    }

    #[test]
    fn a_message_with_an_unknown_type_is_not_an_evidence_event() {
        let raw = r#"{"type":"heartbeat","ts_ms":1}"#;
        assert!(serde_json::from_str::<EvidenceEvent>(raw).is_err());
    }
}
