use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use common::clips::{CLIPS_DIR_ENV, DEFAULT_CLIPS_DIR};
use pulse::cameras::load_homographies;
use pulse::personnel::{self, DEFAULT_PERSONNEL_PATH, PERSONNEL_FILE_ENV};
use pulse::state::AppState;
use pulse::zmq_receiver;

/// Direccion HTTP donde PULSE expone su API REST + WebSocket si
/// `HTTP_ADDR_ENV` no esta definida: solo la propia MiniPC.
///
/// La API no tiene autenticacion: sirve el padron de personal (VORTEX-33) y
/// deja cambiar reglas y zonas. El dashboard se abre en la misma MiniPC y le
/// habla a PULSE a traves del proxy de Vite, asi que alcanza con loopback
/// (ADR-13, punto 3). Es el mismo criterio que los sockets de ZeroMQ
/// (VORTEX-47): solo local, salvo decision explicita.
const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8080";

/// Variable de entorno para escuchar en otra direccion, por ejemplo
/// `0.0.0.0:8080` para atender a otros equipos de la red.
const HTTP_ADDR_ENV: &str = "PULSE_HTTP_ADDR";

/// Donde escucha la API HTTP, ya validado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HttpAddr {
    addr: SocketAddr,
    /// `true` si solo la propia maquina puede conectarse (loopback).
    local_only: bool,
}

/// Interpreta el valor de `PULSE_HTTP_ADDR` (`None` si no esta definida).
///
/// Tiene que ser una IP con puerto (`127.0.0.1:8080`, `[::1]:8080`,
/// `0.0.0.0:8080`). Un nombre como `localhost`, o un puerto solo, es un error:
/// un nombre puede resolverse a mas de una direccion, y aca tiene que quedar
/// claro en cual se escucha.
fn http_addr(value: Option<&str>) -> Result<HttpAddr, String> {
    let raw = value.unwrap_or(DEFAULT_HTTP_ADDR);
    let addr: SocketAddr = raw.parse().map_err(|_| {
        format!(
            "{HTTP_ADDR_ENV}={raw:?} no es una direccion valida: tiene que ser una IP con \
             puerto, por ejemplo {DEFAULT_HTTP_ADDR} (solo esta maquina) o 0.0.0.0:8080 \
             (toda la red). Un nombre como localhost no sirve"
        )
    })?;
    Ok(HttpAddr {
        addr,
        local_only: addr.ip().is_loopback(),
    })
}

/// `http_addr` con el valor de la variable de entorno.
fn http_addr_from_env() -> Result<HttpAddr, String> {
    match std::env::var(HTTP_ADDR_ENV) {
        Ok(value) => http_addr(Some(&value)),
        Err(std::env::VarError::NotPresent) => http_addr(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{HTTP_ADDR_ENV} no es texto")),
    }
}

/// Direccion del servidor de control HTTP de `tools/vision-mock`.
const MOCK_BASE_URL: &str = "http://localhost:3001";

/// Origenes permitidos para CORS: lista separada por comas en
/// `PULSE_ALLOWED_ORIGINS`, o `pulse::DEFAULT_ALLOWED_ORIGIN` si no esta
/// configurada. Restringe el origen (no es autenticacion real, ver
/// `lib.rs::build_cors_layer`) para que PUT /rules y DELETE /zones no
/// queden abiertos a cualquier maquina de la LAN.
fn allowed_origins_from_env() -> Vec<String> {
    match std::env::var("PULSE_ALLOWED_ORIGINS") {
        Ok(valor) => valor
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => vec![pulse::DEFAULT_ALLOWED_ORIGIN.to_string()],
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    // Antes que nada: con una direccion invalida, PULSE no arranca ni ocupa
    // los puertos de ZeroMQ.
    let http = match http_addr_from_env() {
        Ok(http) => http,
        Err(err) => {
            tracing::error!(error = %err, "PULSE no arranca");
            std::process::exit(1);
        }
    };
    if !http.local_only {
        tracing::warn!(
            addr = %http.addr,
            "la API de PULSE queda abierta a la red sin autenticacion: cualquier equipo \
             que llegue a esta direccion puede leer el padron de personal, ver los clips
             de los incidentes y cambiar \
             reglas y zonas (ADR-13). Para atender solo a esta maquina, sacar \
             PULSE_HTTP_ADDR o usar 127.0.0.1"
        );
    }

    let config_dir = Path::new("config");
    let zones_path = config_dir.join("zones.toml");
    let rules_path = config_dir.join("rules.toml");
    let cameras_path = config_dir.join("cameras.toml");

    // Una homografia por camara de cameras.toml: cada vista de una zona se
    // convierte con la de su camara. Si una falta o es singular, el error la
    // nombra y PULSE no arranca.
    let homographies = match load_homographies(&cameras_path) {
        Ok(h) => h,
        Err(err) => {
            tracing::error!(error = %err, "no se pudieron cargar las homografias de camaras.toml");
            std::process::exit(1);
        }
    };

    // Padron de personal y de operadores. Sin padron, PULSE arranca igual:
    // /operators y /people responden 503 hasta que el archivo exista.
    let personnel_path = std::env::var_os(PERSONNEL_FILE_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_PERSONNEL_PATH), PathBuf::from);
    match personnel::load_roster(&personnel_path) {
        Ok(roster) if roster.operators.is_empty() || roster.people.is_empty() => {
            for (list, resource, count) in [
                ("operators", "/operators", roster.operators.len()),
                ("people", "/people", roster.people.len()),
            ] {
                if count == 0 {
                    tracing::warn!(
                        padron = %personnel_path.display(),
                        "el padron no tiene [[{list}]], o la tiene vacia: {resource} \
                         responde 503 hasta que se complete"
                    );
                }
            }
        }
        Ok(roster) => tracing::info!(
            padron = %personnel_path.display(),
            operadores = roster.operators.len(),
            personas = roster.people.len(),
            "padron cargado"
        ),
        Err(err) => tracing::warn!(
            error = %err,
            "padron no disponible: /operators y /people responden 503 hasta que se arregle"
        ),
    }

    // La misma variable que BLACKBOX: el directorio se configura en un solo
    // lugar. Los dos tienen que correr con el mismo valor (o el mismo
    // directorio de trabajo).
    let clips_dir = std::env::var_os(CLIPS_DIR_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_CLIPS_DIR), PathBuf::from);

    let state = match AppState::new(
        zones_path.clone(),
        rules_path,
        cameras_path.clone(),
        homographies,
        MOCK_BASE_URL.to_string(),
    ) {
        Ok(state) => state
            .with_personnel_path(personnel_path)
            .with_clips_dir(clips_dir),
        Err(err) => {
            tracing::error!(error = %err, "no se pudo inicializar el estado de PULSE");
            std::process::exit(1);
        }
    };

    // El hilo que manda las atenciones firmadas a BLACKBOX. Sin el, PULSE
    // arranca igual y `POST /incidents/:id/attention` responde 503.
    let state = match pulse::attention::spawn_blackbox_sender(pulse::attention::BLACKBOX_PUSH_ADDR)
    {
        Some(tx) => state.with_attention_sender(tx),
        None => {
            tracing::error!("sin hilo hacia BLACKBOX: las atenciones responden 503");
            state
        }
    };

    zmq_receiver::spawn(
        zmq_receiver::VORTEX_EVENTS_BIND_ADDR.to_string(),
        zones_path,
        state.ws_tx.clone(),
        state.clone(),
    );
    pulse::clips::spawn_scanner(state.clone());
    zmq_receiver::spawn_telemetry(
        zmq_receiver::VORTEX_TELEMETRY_BIND_ADDR.to_string(),
        state.ws_tx.clone(),
    );

    let allowed_origins = allowed_origins_from_env();
    let app = match pulse::build_router(state, &allowed_origins) {
        Ok(app) => {
            tracing::info!(origenes = ?allowed_origins, "CORS restringido a estos origenes");
            app
        }
        Err(err) => {
            // Falla fuerte en el arranque: un origen mal configurado no
            // debe dejar a PULSE corriendo con CORS silenciosamente vacio
            // (bloqueando al dashboard legitimo sin ningun indicio).
            tracing::error!(error = %err, "configuracion de CORS invalida (revisar PULSE_ALLOWED_ORIGINS)");
            std::process::exit(1);
        }
    };

    let listener = match tokio::net::TcpListener::bind(http.addr).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(error = %err, addr = %http.addr, "no se pudo bindear el servidor HTTP de PULSE");
            std::process::exit(1);
        }
    };

    tracing::info!(addr = %http.addr, solo_local = http.local_only, "PULSE iniciado");
    if let Err(err) = axum::serve(listener, app).await {
        tracing::error!(error = %err, "error en el servidor HTTP de PULSE");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_loopback_port_8080() {
        let http = http_addr(None).expect("el valor por defecto es valido");
        assert_eq!(
            http.addr,
            "127.0.0.1:8080".parse::<SocketAddr>().expect("addr")
        );
        assert!(http.local_only);
    }

    #[test]
    fn addresses_other_machines_can_reach_are_not_local() {
        for value in ["0.0.0.0:8080", "192.168.1.10:8080", "[::]:8080"] {
            let http = http_addr(Some(value)).expect("direccion valida");
            assert!(!http.local_only, "{value}");
        }
    }

    #[test]
    fn loopback_addresses_are_local() {
        for value in ["127.0.0.1:9000", "[::1]:8080", "127.0.0.2:8080"] {
            let http = http_addr(Some(value)).expect("direccion valida");
            assert!(http.local_only, "{value}");
        }
    }

    #[test]
    fn names_bare_ports_and_empty_values_are_invalid() {
        for value in [
            "localhost",
            "localhost:8080",
            "8080",
            "",
            "127.0.0.1",
            "0.0.0.0:http",
        ] {
            let err = http_addr(Some(value)).expect_err("tiene que ser invalido");
            assert!(err.contains(HTTP_ADDR_ENV), "{value}: {err}");
            assert!(
                err.contains("127.0.0.1:8080"),
                "{value}: dice como arreglarlo: {err}"
            );
        }
    }
}
