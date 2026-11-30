use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use common::detection::Frame;

use common::homography::compute;
use vortex::config::watcher::{ConfigWatcher, SharedConfig};
use vortex::fsm::states::TrackedEntity;
use vortex::fsm::transitions::RulesEngine as HysteresisRules;
use vortex::incidents::IncidentTracker;
use vortex::pipeline::EntityKey;
use vortex::{network, pipeline};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Se lee antes que todo lo demas: un valor mal escrito tiene que frenar el
    // arranque, no dejar un motor corriendo con un modo que nadie eligio.
    let zone_test = match pipeline::ZoneTest::from_env(std::env::var(pipeline::ZONE_TEST_ENV)) {
        Ok(zone_test) => zone_test,
        Err(err) => {
            tracing::error!(error = %err, "modo de prueba de zona invalido");
            std::process::exit(1);
        }
    };
    tracing::info!(
        modo = zone_test.as_str(),
        "prueba de zona: {}",
        match zone_test {
            pipeline::ZoneTest::Box => "la caja entera de la deteccion",
            pipeline::ZoneTest::Footprint => "la huella de los pies sobre el piso",
        }
    );

    let config_dir = Path::new("config");
    let rules_path = config_dir.join("rules.toml");
    let zones_path = config_dir.join("zones.toml");
    let cameras_path = config_dir.join("cameras.toml");

    let shared = match SharedConfig::load(&rules_path, &zones_path, &cameras_path) {
        Ok(shared) => Arc::new(shared),
        Err(err) => {
            tracing::error!(error = %err, "no se pudo cargar la configuracion inicial");
            std::process::exit(1);
        }
    };

    let _watcher =
        match ConfigWatcher::start(rules_path, zones_path, cameras_path, Arc::clone(&shared)) {
            Ok(watcher) => watcher,
            Err(err) => {
                tracing::error!(%err, "no se pudo iniciar el file watcher de config/");
                std::process::exit(1);
            }
        };

    let homography = match compute(
        &pipeline::CALIBRATION_PIXEL_POINTS,
        &pipeline::CALIBRATION_WORLD_POINTS,
    ) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(error = %err, "calibracion de camara invalida");
            std::process::exit(1);
        }
    };

    // `box` proyecta tambien las esquinas de arriba de la caja, que con
    // perspectiva caen metros mas alla de la persona (el defecto que corrigio
    // VORTEX-22). Con la escala fija de hoy no pasa; el aviso es para cuando
    // VORTEX-24 cargue una calibracion real y nadie cambie el modo.
    if zone_test == pipeline::ZoneTest::Box && pipeline::has_perspective(&homography) {
        tracing::warn!(
            "la calibracion de camara tiene perspectiva y el modo de zona es box: \
             la cabeza de una persona puede tocar zonas lejanas; con una camara \
             calibrada contra el piso corresponde {}=footprint",
            pipeline::ZONE_TEST_ENV
        );
    }
    let projection = pipeline::FloorProjection {
        homography,
        zone_test,
    };

    let hysteresis_rules = HysteresisRules {
        critical_timeout_ms: pipeline::CRITICAL_TIMEOUT_MS,
        exit_grace_ms: pipeline::EXIT_GRACE_MS,
    };

    let ctx = zmq::Context::new();
    let pulse_socket = network::create_push_socket(&ctx, network::PULSE_PUSH_ADDR, "PULSE");
    let blackbox_socket =
        network::create_push_socket(&ctx, network::BLACKBOX_PUSH_ADDR, "BLACKBOX");
    let telemetry_socket =
        network::create_push_socket(&ctx, network::TELEMETRY_PUSH_ADDR, "PULSE_TELEMETRY");

    // Primer mensaje de cada socket de evidencia, antes de recibir cuadros:
    // BLACKBOX y PULSE cierran los incidentes que quedaron abiertos si este
    // VORTEX reemplaza a uno que se cayo. La telemetria no lo recibe.
    network::announce_engine_started(&[
        (pulse_socket.as_ref(), "PULSE"),
        (blackbox_socket.as_ref(), "BLACKBOX"),
    ]);

    // De donde entran los frames. Por defecto, directo del pipeline Python
    // (una camara). Con SENTINEL en el medio se apunta a su salida:
    //   VORTEX_INGEST_ADDR=tcp://localhost:5561
    // En los dos casos VORTEX se conecta; el que bindea es el productor.
    let ingest_addr =
        std::env::var("VORTEX_INGEST_ADDR").unwrap_or_else(|_| network::ZMQ_PULL_ADDR.to_string());

    let (frame_tx, mut frame_rx) =
        tokio::sync::mpsc::channel::<String>(network::FRAME_CHANNEL_CAPACITY);
    network::spawn_pull_receiver(ctx.clone(), ingest_addr.clone(), frame_tx);

    let mut entities: HashMap<EntityKey, TrackedEntity> = HashMap::new();
    let mut last_seen_ms: HashMap<EntityKey, u64> = HashMap::new();
    let mut incidents = IncidentTracker::new();

    tracing::info!(addr = %ingest_addr, "motor VORTEX iniciado, esperando frames");

    while let Some(json) = frame_rx.recv().await {
        let frame: Frame = match serde_json::from_str(&json) {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(error = %err, "frame JSON invalido, se descarta");
                continue;
            }
        };

        let inicio = Instant::now();
        let result = pipeline::process_frame_with(
            &frame,
            &projection,
            &mut entities,
            &mut last_seen_ms,
            &shared,
            &hysteresis_rules,
            &mut incidents,
        );
        let latencia = inicio.elapsed();

        tracing::info!(
            "Frame {} procesado en {:?} | Detecciones: {} | Eventos de evidencia: {} | Incidentes abiertos: {}",
            frame.frame_id,
            latencia,
            frame.detections.len(),
            result.evidence_events.len(),
            incidents.open_count()
        );

        for event in &result.evidence_events {
            network::dispatch_event(pulse_socket.as_ref(), event, "PULSE");
            network::dispatch_event(blackbox_socket.as_ref(), event, "BLACKBOX");
        }

        // El mensaje de frame completo se publica en cada cuadro, haya o no
        // incidentes, por un socket separado del de evidencia: el receptor de
        // PULSE en PULSE_PUSH_ADDR solo acepta mensajes de evidencia
        // (`common::messages::EvidenceEvent`) y descartaria la telemetria con
        // un aviso por cuadro. BLACKBOX tampoco la recibe: firma hechos con
        // valor de auditoria, no el estado de cada cuadro.
        network::dispatch_event(
            telemetry_socket.as_ref(),
            &result.frame_message,
            "PULSE_TELEMETRY",
        );
    }

    tracing::error!("el canal de ingesta ZeroMQ se cerro, deteniendo el motor");
}
