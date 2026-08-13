//! I/O de red: sockets ZeroMQ de entrada (PULL) y salida (PUSH). Aislado del
//! `pipeline` para que la logica de negocio se pueda testear sin sockets.

/// Direccion donde el pipeline Python (o `tools/vision-mock`) publica los
/// frames. VORTEX se conecta como PULL, espejo de como el mock bindea.
pub const ZMQ_PULL_ADDR: &str = "tcp://localhost:5557";

/// Direcciones de despacho hacia PULSE (dashboard) y BLACKBOX (log forense).
/// Ninguno de los dos servicios existe todavia (crates futuros del roadmap):
/// son placeholders de puerto para no bloquear esta tarea. PUSH conecta sin
/// fallar aunque no haya nadie escuchando todavia.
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
            tracing::debug!(servicio, "sin receptor conectado (EAGAIN), se descarta el envio");
        }
        Err(err) => tracing::error!(%err, servicio, "fallo al despachar comando"),
    }
}

/// Conecta un socket ZeroMQ PULL a `addr` y bombea cada mensaje recibido
/// hacia `sender`, en un hilo OS dedicado via `spawn_blocking`: el socket es
/// sincronico (bindings en C sobre libzmq), asi que no puede vivir en el
/// executor de Tokio sin bloquearlo.
pub fn spawn_pull_receiver(ctx: zmq::Context, addr: String, sender: tokio::sync::mpsc::Sender<String>) {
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
                            tracing::warn!("canal de frames lleno, se descarta este frame (backpressure)");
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
