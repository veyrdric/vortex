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
//! existen `incident_opened`, `incident_closed`, `engine_started` y
//! `attention_signed`. ADR-14 suma mas adelante `heartbeat` y `engine_stopped` (VORTEX-49) y
//! `config_changed` (VORTEX-50), que se agregan como variantes nuevas de
//! `EvidenceEvent`.

use serde::{Deserialize, Serialize};

use crate::config::RiskLevel;

/// Un mensaje de evidencia. El nombre de la variante, en snake_case, va en el
/// campo `type` del mismo objeto: `{"type":"incident_opened", ...}`.
// Sin `Eq`: `IncidentOpened` lleva el poligono de la zona, hecho de `f64`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EvidenceEvent {
    IncidentOpened(IncidentOpened),
    IncidentClosed(IncidentClosed),
    EngineStarted(EngineStarted),
    AttentionSigned(AttentionSigned),
}

/// Empezo un incidente: una persona, en una zona, incumpliendo una regla
/// (ADR-14, seccion 4 bis). Lleva los siete campos del evento de alerta de
/// ADR-12 mas el `incident_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// La zona tal como la dibujaba el motor en el cuadro que abrio el
    /// incidente. Las zonas se editan en vivo, asi que el `zone_id` solo no
    /// alcanza para mostrar lo que paso: la zona de hoy puede estar en otro
    /// lado. VORTEX lo manda siempre; es `Option` solo para leer las lineas
    /// de logs anteriores a VORTEX-85, que no lo tienen y siguen verificando.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<ZoneSnapshot>,
    /// Lo que le falta a la persona, con el nombre de la clase negativa de
    /// cada prenda (`no_helmet`, `no_vest`, `no_mask`, `no_coat`), en el orden
    /// fijo de ADR-16. Vacio si el incidente no es por una falta. Se omite si
    /// esta vacio para que las lineas de antes de VORTEX-91 sigan leyendose y
    /// verificandose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
}

/// Copia de una zona en el momento en que se abrio un incidente (VORTEX-85).
/// Sin `dwell_time_ms`: no hace falta para dibujarla.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZoneSnapshot {
    pub name: String,
    pub risk: RiskLevel,
    /// Vertices (X, Y) en METROS sobre el piso, igual que `RiskZone`. PULSE
    /// los pasa a pixeles al entregarlos al front.
    pub polygon: Vec<(f64, f64)>,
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
    /// Todas las faltas que se vieron durante el incidente, no solo las de la
    /// apertura: si mientras estaba abierto aparecio otra, esta aca (ADR-16).
    /// Vacio en los cierres que no decide VORTEX (`engine_restarted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
}

/// VORTEX arranco. Es el primer mensaje de cada socket de evidencia, antes
/// de procesar cualquier cuadro.
///
/// Los incidentes viven en la memoria de VORTEX: si se cae con uno abierto,
/// su `incident_closed` no llega nunca. Al recibir este mensaje, BLACKBOX y
/// PULSE cierran todos los incidentes que tenian abiertos con
/// `CloseReason::EngineRestarted` y este `timestamp_ms` (ADR-14, seccion 4
/// bis, tabla de motivos de cierre).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStarted {
    /// Reloj del sistema de VORTEX al arrancar, no el de los cuadros: todavia
    /// no llego ninguno. VORTEX perdio la ultima autorizacion de los
    /// incidentes que quedaron abiertos, asi que esta es la hora que llevan
    /// sus cierres, y la duracion que resulta es un tope: el incidente duro
    /// como mucho eso.
    pub timestamp_ms: u64,
}

/// El operador atendio un incidente (VORTEX-34, ADR-14). Lo origina PULSE, a
/// pedido del dashboard, y BLACKBOX lo firma como cualquier otro mensaje.
///
/// Lleva solo los `id` del padron, nunca los nombres: el nombre se resuelve al
/// mostrar, con el padron de ese momento (ADR-13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionSigned {
    pub incident_id: String,
    /// `id` del operador que firma, en `[[operators]]` del padron.
    pub operator_id: String,
    /// `id` de la persona a quien se le atribuye el incidente, en
    /// `[[people]]`. `null` si el operador atendio sin saber quien fue.
    pub person_id: Option<String>,
    /// Texto libre del operador. Queda firmado para siempre: lo que se
    /// escriba aca no se puede borrar de la evidencia. `null` si no hay nota.
    pub note: Option<String>,
    /// Hora de la firma, con el reloj del sistema de PULSE.
    pub timestamp_ms: u64,
}

/// Por que se cerro un incidente.
///
/// `left_zone` y `entity_lost` los decide VORTEX con el reloj de los
/// cuadros. `engine_restarted` lo deciden BLACKBOX y PULSE al recibir un
/// `engine_started`. ADR-14 agrega `config_changed` (VORTEX-50) y
/// `engine_stopped` (VORTEX-49).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// La regla dejo de autorizar durante 2 s con la persona todavia rastreada.
    LeftZone,
    /// La persona no se vio durante 2 s y el motor borro la entidad.
    EntityLost,
    /// VORTEX volvio a arrancar con el incidente abierto. Lo cierran BLACKBOX
    /// y PULSE, no VORTEX, que lo perdio al caerse. La hora es la del
    /// `engine_started` (ver `EngineStarted::timestamp_ms`).
    EngineRestarted,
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
            zone: Some(zone_snapshot()),
            violations: Vec::new(),
        })
    }

    fn zone_snapshot() -> ZoneSnapshot {
        ZoneSnapshot {
            name: "Prensa 3".to_string(),
            risk: RiskLevel::Red,
            polygon: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
        }
    }

    fn closed(reason: CloseReason) -> EvidenceEvent {
        EvidenceEvent::IncidentClosed(IncidentClosed {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            timestamp_ms: 1_700_000_002_000,
            reason,
            violations: Vec::new(),
        })
    }

    fn started() -> EvidenceEvent {
        EvidenceEvent::EngineStarted(EngineStarted {
            timestamp_ms: 1_793_888_662_151,
        })
    }

    #[test]
    fn each_variant_serializes_with_its_type_tag_and_round_trips() {
        for (event, expected_type) in [
            (opened(), "incident_opened"),
            (closed(CloseReason::LeftZone), "incident_closed"),
            (started(), "engine_started"),
            (attention(None, None), "attention_signed"),
        ] {
            let json = serde_json::to_string(&event).expect("serializa");
            let value: serde_json::Value = serde_json::from_str(&json).expect("JSON valido");
            assert_eq!(value["type"], expected_type);

            let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
            assert_eq!(back, event);
        }
    }

    #[test]
    fn incident_opened_has_the_nine_contract_fields_plus_type() {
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
                "zone",
                "zone_id"
            ]
        );
    }

    #[test]
    fn violations_are_written_only_when_there_are_some_and_round_trip() {
        let mut event = opened();
        if let EvidenceEvent::IncidentOpened(o) = &mut event {
            o.violations = vec!["no_helmet".to_string(), "no_vest".to_string()];
        }
        let json = serde_json::to_string(&event).expect("serializa");
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSON valido");
        assert_eq!(
            value["violations"],
            serde_json::json!(["no_helmet", "no_vest"])
        );
        let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
        assert_eq!(back, event);

        let mut event = closed(CloseReason::LeftZone);
        if let EvidenceEvent::IncidentClosed(c) = &mut event {
            c.violations = vec!["no_mask".to_string()];
        }
        let json = serde_json::to_string(&event).expect("serializa");
        assert!(json.contains(r#""violations":["no_mask"]"#), "{json}");
        let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
        assert_eq!(back, event);
    }

    #[test]
    fn without_violations_the_key_is_not_written() {
        for event in [opened(), closed(CloseReason::EntityLost)] {
            let json = serde_json::to_string(&event).expect("serializa");
            assert!(!json.contains("violations"), "{json}");
        }
    }

    #[test]
    fn a_line_from_before_violations_still_deserializes_with_an_empty_list() {
        let opened_raw = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":3,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
        let EvidenceEvent::IncidentOpened(o) =
            serde_json::from_str(opened_raw).expect("deserializa")
        else {
            panic!("no es una apertura");
        };
        assert!(o.violations.is_empty());

        let closed_raw = r#"{"type":"incident_closed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","timestamp_ms":1700000002000,"reason":"left_zone"}"#;
        let EvidenceEvent::IncidentClosed(c) =
            serde_json::from_str(closed_raw).expect("deserializa")
        else {
            panic!("no es un cierre");
        };
        assert!(c.violations.is_empty());
    }

    #[test]
    fn the_zone_snapshot_serializes_with_name_risk_and_polygon_in_meters() {
        let value = serde_json::to_value(opened()).expect("serializa");
        assert_eq!(
            value["zone"],
            serde_json::json!({
                "name": "Prensa 3",
                "risk": "red",
                "polygon": [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]],
            })
        );
    }

    #[test]
    fn an_opening_without_zone_does_not_write_the_key_and_reads_back() {
        let mut event = opened();
        if let EvidenceEvent::IncidentOpened(o) = &mut event {
            o.zone = None;
        }
        let json = serde_json::to_string(&event).expect("serializa");
        assert!(!json.contains("zone\":"), "sin zone no hay clave: {json}");
        let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
        assert_eq!(back, event);
    }

    #[test]
    fn a_line_from_before_the_zone_field_still_deserializes() {
        // Formato exacto de un `incident_opened` anterior a VORTEX-85.
        let raw = r#"{"type":"incident_opened","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","track_id":7,"zone_id":3,"camera_id":"cam_industrial_01","class":"no_helmet","rule":"no_helmet_red_emergency","command":"emergency_stop","timestamp_ms":1700000000000}"#;
        let EvidenceEvent::IncidentOpened(o) = serde_json::from_str(raw).expect("deserializa")
        else {
            panic!("no es una apertura");
        };
        assert_eq!(o.zone, None);
        assert_eq!(o.zone_id, 3);
    }

    #[test]
    fn close_reasons_serialize_in_snake_case_and_round_trip() {
        for (reason, expected) in [
            (CloseReason::LeftZone, "left_zone"),
            (CloseReason::EntityLost, "entity_lost"),
            (CloseReason::EngineRestarted, "engine_restarted"),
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
    fn engine_started_is_exactly_its_type_and_timestamp() {
        let json = serde_json::to_string(&started()).expect("serializa");
        assert_eq!(
            json,
            r#"{"type":"engine_started","timestamp_ms":1793888662151}"#
        );

        let back: EvidenceEvent =
            serde_json::from_str(r#"{"type":"engine_started","timestamp_ms":1793888662151}"#)
                .expect("deserializa");
        assert_eq!(back, started());
    }

    fn attention(person_id: Option<&str>, note: Option<&str>) -> EvidenceEvent {
        EvidenceEvent::AttentionSigned(AttentionSigned {
            incident_id: "0192f0c4-7a3b-7c2d-9e1f-0123456789ab".to_string(),
            operator_id: "op-01".to_string(),
            person_id: person_id.map(str::to_string),
            note: note.map(str::to_string),
            timestamp_ms: 1_794_500_000_000,
        })
    }

    #[test]
    fn attention_signed_is_exactly_the_keys_of_the_contract() {
        let json = serde_json::to_string(&attention(Some("p-17"), Some("Se le entrego casco")))
            .expect("serializa");
        assert_eq!(
            json,
            r#"{"type":"attention_signed","incident_id":"0192f0c4-7a3b-7c2d-9e1f-0123456789ab","operator_id":"op-01","person_id":"p-17","note":"Se le entrego casco","timestamp_ms":1794500000000}"#
        );
        let back: EvidenceEvent = serde_json::from_str(&json).expect("deserializa");
        assert_eq!(back, attention(Some("p-17"), Some("Se le entrego casco")));
    }

    #[test]
    fn attention_signed_without_person_or_note_serializes_them_as_null() {
        let value = serde_json::to_value(attention(None, None)).expect("serializa");
        assert_eq!(value["person_id"], serde_json::Value::Null);
        assert_eq!(value["note"], serde_json::Value::Null);
        let keys: Vec<&String> = value.as_object().expect("objeto").keys().collect();
        assert!(keys.contains(&&"person_id".to_string()), "la clave esta");
        assert!(keys.contains(&&"note".to_string()), "la clave esta");

        let back: EvidenceEvent = serde_json::from_value(value).expect("el null se lee como None");
        assert_eq!(back, attention(None, None));
    }

    #[test]
    fn a_message_with_an_unknown_type_is_not_an_evidence_event() {
        let raw = r#"{"type":"heartbeat","ts_ms":1}"#;
        assert!(serde_json::from_str::<EvidenceEvent>(raw).is_err());
    }
}
