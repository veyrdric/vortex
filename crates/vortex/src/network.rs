//! I/O de red: sockets ZeroMQ de entrada (PULL) y salida (PUSH). Aislado del
//! `pipeline` para que la logica de negocio se pueda testear sin sockets.

use std::time::{SystemTime, UNIX_EPOCH};

use common::messages::{EngineStarted, EvidenceEvent};

/// Direccion donde el pipeline Python (o `tools/vision-mock`) publica los
/// frames. VORTEX se conecta como PULL, espejo de como el mock bindea.
pub const ZMQ_PULL_ADDR: &str = "tcp://localhost:5557";

/// Direcciones de despacho hacia PULSE (dashboard) y BLACKBOX (log forense).
/// PUSH conecta sin fallar aunque no haya nadie escuchando del otro lado.
pub const PULSE_PUSH_ADDR: &str = "tcp://localhost:5558";
pub const BLACKBOX_PUSH_ADDR: &str = "tcp://localhost:5559";

/// Canal SEPARADO del de alertas (`PULSE_PUSH_ADDR`) para el mensaje de
/// telemetria `"type":"frame"` que se publica en CADA frame procesado.
/// Compartir el socket de alertas seria incorrecto: el receptor ZMQ de
/// PULSE interpreta todo mensaje entrante ahi como una alerta (extrae
/// track_id/zone_id/command), asi que a 30fps cada frame de telemetria se
/// registraria como un incidente falso ("desconocido", track_id=0),
/// saturando el ring buffer de /incidents y el WebSocket del dashboard.
pub const TELEMETRY_PUSH_ADDR: &str = "tcp://localhost:5560";

/// Capacidad del canal entre el hilo de recepcion ZeroMQ y el loop principal.
/// ACOTADA a proposito: en control industrial, un frame viejo encolado es
/// peor que uno descartado. Un canal infinito podria crecer sin cota bajo
/// presion (OOM) y, peor, hacer que se procesen frames de hace varios
/// segundos como si fueran el presente. Con esta capacidad chica el backlog
/// maximo son unos pocos frames (~<100ms).
pub const FRAME_CHANNEL_CAPACITY: usize = 2;

pub fn create_push_socket(ctx: &zmq::Context, addr: &str, servicio: &str) -> Option<zmq::Socket> {
    let socket = match ctx.socket(zmq::PUSH) {
        Ok(socket) => socket,
        Err(err) => {
            tracing::error!(%err, servicio, "no se pudo crear el socket PUSH");
            return None;
        }
    };
    socket.set_sndhwm(1000).ok();
    if let Err(err) = socket.connect(addr) {
        tracing::error!(%err, servicio, addr, "no se pudo conectar el socket PUSH");
        return None;
    }
    Some(socket)
}

pub fn dispatch_event(socket: Option<&zmq::Socket>, event_json: &str, servicio: &str) {
    let Some(socket) = socket else {
        return;
    };
    match socket.send(event_json, zmq::DONTWAIT) {
        Ok(()) => tracing::info!(servicio, evento = event_json, "comando despachado"),
        // EAGAIN es el caso esperado cuando PULSE/BLACKBOX todavia no existen
        // como servicios (ver comentario de las constantes de arriba): no es
        // un error real, solo "nadie del otro lado leyendo ahora". Loguearlo
        // como error a 30fps inundaria la consola sin aportar nada.
        Err(zmq::Error::EAGAIN) => {
            tracing::debug!(
                servicio,
                "sin receptor conectado (EAGAIN), se descarta el envio"
            );
        }
        Err(err) => tracing::error!(%err, servicio, "fallo al despachar comando"),
    }
}

/// El mensaje `engine_started` con la hora del sistema, o `None` si no se
/// puede armar (un reloj anterior a 1970 o un JSON que no serializa).
pub fn engine_started_message() -> Option<String> {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())?;
    serde_json::to_string(&EvidenceEvent::EngineStarted(EngineStarted {
        timestamp_ms,
    }))
    .ok()
}

/// Avisa por los sockets de evidencia que VORTEX arranco, para que BLACKBOX y
/// PULSE cierren los incidentes que quedaron abiertos si VORTEX se cayo
/// (ver `common::messages::EngineStarted`). Se llama una vez, antes de
/// procesar el primer cuadro, asi es el primer mensaje de cada socket.
///
/// Llega aunque PULSE o BLACKBOX arranquen despues: estos PUSH se conectan, y
/// un PUSH conectado encola el mensaje hasta que el otro lado bindea (hasta
/// `set_sndhwm`). Por eso el envio es `DONTWAIT` y no espera a nadie.
///
/// Un envio que falla se avisa y no detiene el arranque: sin este mensaje
/// solo quedan sin cerrar los incidentes de antes de la caida, y VORTEX tiene
/// que vigilar igual.
pub fn announce_engine_started(sockets: &[(Option<&zmq::Socket>, &str)]) {
    let Some(message) = engine_started_message() else {
        tracing::warn!(
            "no se pudo armar engine_started: los incidentes que hayan quedado abiertos \
             antes de este arranque no se van a cerrar"
        );
        return;
    };
    for &(socket, servicio) in sockets {
        let Some(socket) = socket else {
            tracing::warn!(
                servicio,
                "sin socket: no se anuncia engine_started y los incidentes que hayan \
                 quedado abiertos no se cierran"
            );
            continue;
        };
        match socket.send(message.as_str(), zmq::DONTWAIT) {
            Ok(()) => tracing::info!(servicio, evento = %message, "arranque anunciado"),
            Err(err) => tracing::warn!(
                %err,
                servicio,
                "no se pudo anunciar engine_started: los incidentes que hayan quedado \
                 abiertos no se cierran"
            ),
        }
    }
}

/// Conecta un socket ZeroMQ PULL a `addr` y bombea cada mensaje recibido
/// hacia `sender`, en un hilo OS dedicado via `spawn_blocking`: el socket es
/// sincronico (bindings en C sobre libzmq), asi que no puede vivir en el
/// executor de Tokio sin bloquearlo.
pub fn spawn_pull_receiver(
    ctx: zmq::Context,
    addr: String,
    sender: tokio::sync::mpsc::Sender<String>,
) {
    tokio::task::spawn_blocking(move || {
        let socket = match ctx.socket(zmq::PULL) {
            Ok(socket) => socket,
            Err(err) => {
                tracing::error!(%err, "no se pudo crear el socket ZeroMQ PULL");
                return;
            }
        };
        if let Err(err) = socket.connect(&addr) {
            tracing::error!(%err, addr, "no se pudo conectar el socket ZeroMQ PULL");
            return;
        }

        loop {
            match socket.recv_string(0) {
                Ok(Ok(json)) => {
                    // Backpressure explicito: si el consumidor no llega a
                    // procesar a tiempo, se descarta el frame nuevo (drop
                    // tail) en vez de encolarlo indefinidamente.
                    match sender.try_send(json) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            tracing::warn!(
                                "canal de frames lleno, se descarta este frame (backpressure)"
                            );
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                    }
                }
                Ok(Err(_)) => {
                    tracing::warn!("mensaje ZeroMQ recibido no es UTF-8 valido, se descarta");
                }
                Err(err) => {
                    tracing::error!(%err, "error recibiendo del socket ZeroMQ, se detiene la ingesta");
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un puerto libre de loopback: se pide uno al sistema y se suelta.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bindear puerto efimero")
            .local_addr()
            .expect("direccion local")
            .port()
    }

    #[test]
    fn engine_started_carries_the_system_clock() {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("reloj")
            .as_millis() as u64;
        let message = engine_started_message().expect("se arma");
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("reloj")
            .as_millis() as u64;

        let event: EvidenceEvent = serde_json::from_str(&message).expect("es un EvidenceEvent");
        let EvidenceEvent::EngineStarted(started) = event else {
            panic!("se esperaba engine_started: {message}");
        };
        assert!(
            (before..=after).contains(&started.timestamp_ms),
            "{before} <= {} <= {after}",
            started.timestamp_ms
        );
    }

    #[test]
    fn a_pull_that_binds_after_the_announcement_still_gets_it_first() {
        let addr = format!("tcp://127.0.0.1:{}", free_port());
        let ctx = zmq::Context::new();

        // Como en `main`: VORTEX conecta su PUSH y anuncia el arranque cuando
        // del otro lado todavia no hay nadie.
        let push = create_push_socket(&ctx, &addr, "TEST").expect("socket PUSH");
        announce_engine_started(&[(Some(&push), "TEST")]);
        dispatch_event(Some(&push), r#"{"type":"incident_opened"}"#, "TEST");

        // Recien ahora aparece el receptor, como un BLACKBOX o un PULSE que
        // arrancan despues de VORTEX. La espera asegura que el primer intento
        // de conexion del PUSH ya fallo: el mensaje tiene que haber quedado
        // encolado, y no solo enviado a una conexion que ya existia.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let pull = ctx.socket(zmq::PULL).expect("socket PULL");
        pull.set_rcvtimeo(5_000).expect("timeout de recepcion");
        pull.bind(&addr).expect("bindear PULL");

        let first = pull
            .recv_string(0)
            .expect("llega el primer mensaje")
            .expect("UTF-8");
        let event: EvidenceEvent = serde_json::from_str(&first).expect("es un EvidenceEvent");
        assert!(
            matches!(event, EvidenceEvent::EngineStarted(_)),
            "el primer mensaje tiene que ser engine_started: {first}"
        );
        let second = pull
            .recv_string(0)
            .expect("llega el segundo mensaje")
            .expect("UTF-8");
        assert_eq!(second, r#"{"type":"incident_opened"}"#);
    }

    #[test]
    fn announcing_without_a_socket_does_not_stop_the_engine() {
        announce_engine_started(&[(None, "PULSE"), (None, "BLACKBOX")]);
    }
}
