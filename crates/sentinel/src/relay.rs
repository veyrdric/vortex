//! Transformacion de un frame entrante en el que se reenvia a VORTEX.
//!
//! Separada del loop de sockets de `main.rs` para poder testear la logica sin
//! levantar ZeroMQ, igual que `vortex::pipeline` respecto de `vortex::network`.

use common::detection::Frame;

use crate::identity::GlobalIdRegistry;

/// Reescribe los `track_id` locales de un frame a ids globales y lo devuelve
/// serializado. `None` si el JSON no es un frame valido: un productor que
/// manda basura no puede tumbar la fusion de los demas.
pub fn rewrite_track_ids(raw: &str, registry: &mut GlobalIdRegistry) -> Option<String> {
    let mut frame: Frame = serde_json::from_str(raw).ok()?;

    for detection in &mut frame.detections {
        detection.track_id =
            registry.global_id(&frame.camera_id, detection.track_id, frame.timestamp_ms);
    }

    serde_json::to_string(&frame).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_json(camera_id: &str, track_id: u64, timestamp_ms: u64) -> String {
        format!(
            r#"{{"frame_id":1,"timestamp_ms":{timestamp_ms},"camera_id":"{camera_id}",
               "frame_width":1920,"frame_height":1080,
               "detections":[{{"track_id":{track_id},"class_id":0,"class_name":"person",
                              "confidence":0.9,"bbox":[100.0,200.0,180.0,500.0]}}]}}"#
        )
    }

    fn track_ids(json: &str) -> Vec<u64> {
        let frame: Frame = serde_json::from_str(json).expect("frame valido");
        frame.detections.iter().map(|d| d.track_id).collect()
    }

    #[test]
    fn two_cameras_sending_track_1_come_out_with_different_ids() {
        let mut registry = GlobalIdRegistry::new();

        let cam1 = rewrite_track_ids(&frame_json("cam_industrial_01", 1, 1000), &mut registry)
            .expect("frame valido");
        let cam2 = rewrite_track_ids(&frame_json("cam_industrial_02", 1, 1000), &mut registry)
            .expect("frame valido");

        assert_ne!(
            track_ids(&cam1),
            track_ids(&cam2),
            "sin esto VORTEX funde las dos personas en una sola FSM"
        );
    }

    #[test]
    fn the_rest_of_the_frame_travels_untouched() {
        let mut registry = GlobalIdRegistry::new();

        let salida = rewrite_track_ids(&frame_json("cam_industrial_01", 4, 1700), &mut registry)
            .expect("frame valido");
        let frame: Frame = serde_json::from_str(&salida).expect("frame valido");

        assert_eq!(frame.camera_id, "cam_industrial_01");
        assert_eq!(frame.timestamp_ms, 1700);
        assert_eq!(frame.frame_width, 1920);
        assert_eq!(frame.detections[0].class_name, "person");
        assert_eq!(frame.detections[0].bbox, [100.0, 200.0, 180.0, 500.0]);
    }

    #[test]
    fn a_producer_sending_garbage_does_not_take_the_relay_down() {
        let mut registry = GlobalIdRegistry::new();

        assert!(rewrite_track_ids("no soy json", &mut registry).is_none());
        assert!(rewrite_track_ids(r#"{"frame_id":1}"#, &mut registry).is_none());

        // Y el frame siguiente, valido, se sigue procesando.
        assert!(
            rewrite_track_ids(&frame_json("cam_industrial_01", 1, 1000), &mut registry).is_some()
        );
    }
}
