//! SENTINEL — proceso de fusion multicamara.
//!
//! ## Topologia
//!
//! ```text
//!   [vision cam_01] ──connect──┐
//!   [vision cam_02] ──connect──┤ PULL bind 127.0.0.1:5557  SENTINEL  PUSH bind 127.0.0.1:5561 ──► VORTEX (connect)
//!   [vision cam_NN] ──connect──┘
//! ```
//!
//! Es la inversion que exige el contrato multicamara: hoy el pipeline Python
//! bindea y VORTEX se conecta, y dos procesos no pueden bindear el mismo
//! puerto. Con SENTINEL en el medio, el que bindea es uno solo y los
//! productores se conectan, que es la topologia natural de PUSH/PULL.
//!
//! Los dos sockets escuchan solo en `127.0.0.1`: la vision, SENTINEL y VORTEX
//! corren en la misma MiniPC. Escuchando en todas las interfaces, cualquier
//! equipo de la red podria inyectar personas inexistentes por la ingesta, o
//! conectarse a la salida y quedarse con parte de los cuadros: ZeroMQ reparte
//! los mensajes de un PUSH por turnos entre los receptores conectados, asi
//! que VORTEX dejaria de ver detecciones sin ningun error (ADR-13, hallazgo
//! 1). Las variables `SENTINEL_INGEST_ADDR` y `SENTINEL_OUTPUT_ADDR` permiten
//! cambiar las direcciones; si alguna no es local, SENTINEL arranca igual y
//! emite un aviso que nombra el socket expuesto.
//!
//! ## Fase 1 (lo que hace este binario hoy)
//!
//! Recibe de N camaras y reescribe cada `track_id` local a un id global antes
//! de reenviar. Con eso dos camaras pueden convivir sin que VORTEX funda sus
//! maquinas de estado.
//!
//! **Lo que todavia NO hace**: proyectar cada camara con SU homografia. VORTEX
//! sigue aplicando una sola calibracion a todo lo que entra, asi que las
//! posiciones de la segunda camara no son correctas hasta que exista el
//! `cameras.toml` con los pares medidos por camara (VORTEX-24). Las fases
//! siguientes —ventana temporal, Hungaro, fusion— estan en ADR-09.

use std::env;

use sentinel::identity::GlobalIdRegistry;
use sentinel::relay::rewrite_track_ids;

/// SENTINEL bindea: los procesos de vision se conectan aca. Solo loopback
/// (ver el encabezado del modulo); el pipeline Python se conecta a
/// `tcp://localhost:5557`, que con IPv6 desactivado, el valor por defecto de
/// ZeroMQ, se resuelve a `127.0.0.1`.
const DEFAULT_INGEST_BIND_ADDR: &str = "tcp://127.0.0.1:5557";

/// Salida hacia VORTEX. Puerto nuevo para no pisar 5558 (alertas a PULSE),
/// 5559 (BLACKBOX) ni 5560 (telemetria). VORTEX se conecta como PULL. Solo
/// loopback, igual que la ingesta.
const DEFAULT_OUTPUT_BIND_ADDR: &str = "tcp://127.0.0.1:5561";

/// Prefijos de las direcciones que solo aceptan conexiones desde la propia
/// maquina. `ipc://` es un socket de archivo local: no tiene interfaz de red.
const LOCAL_ADDR_PREFIXES: [&str; 3] = ["tcp://127.0.0.1:", "tcp://localhost:", "ipc://"];

/// Cada cuantos frames se barren las equivalencias vencidas. No hace falta en
/// cada frame: el registro solo crece cuando aparece un track nuevo.
const EXPIRY_INTERVAL_FRAMES: u64 = 150;

fn main() {
    tracing_subscriber::fmt::init();

    let ingest_addr =
        env::var("SENTINEL_INGEST_ADDR").unwrap_or_else(|_| DEFAULT_INGEST_BIND_ADDR.to_string());
    let output_addr =
        env::var("SENTINEL_OUTPUT_ADDR").unwrap_or_else(|_| DEFAULT_OUTPUT_BIND_ADDR.to_string());
    warn_if_exposed(&ingest_addr, "ingesta", "SENTINEL_INGEST_ADDR");
    warn_if_exposed(&output_addr, "salida", "SENTINEL_OUTPUT_ADDR");

    let ctx = zmq::Context::new();

    let ingest = match bind_socket(&ctx, zmq::PULL, &ingest_addr, "ingesta") {
        Some(socket) => socket,
        None => return,
    };
    let output = match bind_socket(&ctx, zmq::PUSH, &output_addr, "salida") {
        Some(socket) => socket,
        None => return,
    };
    output.set_sndhwm(1000).ok();

    tracing::info!(ingest = %ingest_addr, output = %output_addr, "SENTINEL iniciado");

    let mut registry = GlobalIdRegistry::new();
    let mut frames_seen: u64 = 0;
    // El "ahora" sale del frame sensado, no del reloj local, por la misma
    // razon que en la FSM de VORTEX: determinismo frente a jitter de red.
    // Se toma el maximo visto para que una camara con el reloj atrasado no
    // haga retroceder el tiempo del registro.
    let mut latest_timestamp_ms: u64 = 0;

    loop {
        let raw = match ingest.recv_string(0) {
            Ok(Ok(raw)) => raw,
            Ok(Err(_)) => {
                tracing::warn!("mensaje recibido que no es UTF-8 valido, se descarta");
                continue;
            }
            Err(err) => {
                tracing::error!(%err, "error recibiendo del socket de ingesta, se detiene");
                break;
            }
        };

        let Some(json) = rewrite_track_ids(&raw, &mut registry) else {
            tracing::warn!("frame descartado: JSON invalido o esquema inesperado");
            continue;
        };

        latest_timestamp_ms = latest_timestamp_ms.max(frame_timestamp(&json));

        if let Err(err) = output.send(&json, 0) {
            tracing::error!(%err, "no se pudo reenviar el frame a VORTEX");
        }

        frames_seen += 1;
        if frames_seen.is_multiple_of(EXPIRY_INTERVAL_FRAMES) {
            let liberadas = registry.expire(latest_timestamp_ms);
            tracing::debug!(
                frames_seen,
                activas = registry.len(),
                liberadas,
                "barrido de equivalencias"
            );
        }
    }
}

/// El timestamp ya validado por `rewrite_track_ids`: si el frame llego hasta
/// aca, parsea. Se relee en vez de propagarlo para no devolver una tupla.
fn frame_timestamp(json: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("timestamp_ms").and_then(serde_json::Value::as_u64))
        .unwrap_or(0)
}

/// `true` si la direccion solo acepta conexiones desde la propia maquina.
fn is_local_addr(addr: &str) -> bool {
    LOCAL_ADDR_PREFIXES
        .iter()
        .any(|prefix| addr.starts_with(prefix))
}

/// Avisa cuando una direccion configurada deja un socket accesible desde la
/// red. No impide el arranque: puede haber un despliegue repartido en varias
/// maquinas a proposito, y ese caso necesita autenticacion CURVE de ZeroMQ,
/// que hoy no existe (ADR-13, alternativas descartadas).
fn warn_if_exposed(addr: &str, role: &str, env_var: &str) {
    if !is_local_addr(addr) {
        tracing::warn!(
            socket = role,
            addr,
            variable = env_var,
            "el socket de {role} escucha en una direccion que no es local: \
             cualquier equipo de la red puede conectarse a el"
        );
    }
}

fn bind_socket(
    ctx: &zmq::Context,
    kind: zmq::SocketType,
    addr: &str,
    role: &str,
) -> Option<zmq::Socket> {
    let socket = match ctx.socket(kind) {
        Ok(socket) => socket,
        Err(err) => {
            tracing::error!(%err, role, "no se pudo crear el socket");
            return None;
        }
    };
    if let Err(err) = socket.bind(addr) {
        // Causa tipica: quedo el pipeline Python bindeando el 5557 en modo
        // directo. Los dos no pueden tener el puerto a la vez.
        tracing::error!(%err, role, addr, "no se pudo bindear; verificar que nadie mas tenga el puerto");
        return None;
    }
    Some(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bind_addresses_are_loopback_only() {
        for addr in [DEFAULT_INGEST_BIND_ADDR, DEFAULT_OUTPUT_BIND_ADDR] {
            assert!(
                addr.starts_with("tcp://127.0.0.1:"),
                "SENTINEL no debe escuchar fuera de la MiniPC por defecto: {addr}"
            );
        }
    }

    #[test]
    fn loopback_and_ipc_addresses_are_local() {
        for addr in [
            "tcp://127.0.0.1:5557",
            "tcp://localhost:5557",
            "ipc:///tmp/x",
        ] {
            assert!(is_local_addr(addr), "{addr} deberia considerarse local");
        }
    }

    #[test]
    fn wildcard_and_lan_addresses_are_not_local() {
        for addr in [
            "tcp://*:5557",
            "tcp://0.0.0.0:5557",
            "tcp://192.168.1.50:5557",
        ] {
            assert!(!is_local_addr(addr), "{addr} no deberia considerarse local");
        }
    }
}
