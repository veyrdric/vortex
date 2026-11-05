//! # vision-mock
//!
//! Simulador del pipeline Python (OpenVINO + ByteTrack).
//! Genera detecciones sintéticas de EPP y las envía por ZeroMQ,
//! permitiendo desarrollar y testear VORTEX sin depender del modelo de IA.
//!
//! ## Arquitectura ZeroMQ de este mock
//!
//! El mock BINDEA el socket y VORTEX se CONECTA a él.
//! Esto es al revés de la producción (donde VORTEX bindea),
//! pero facilita el desarrollo porque podés correr el mock solo.
//!
//! Producción:  Python  --PUSH-CONNECT-->  VORTEX (PULL-BIND)
//! Desarrollo:  Mock    --PUSH-BIND-->     VORTEX (PULL-CONNECT)  ← este archivo
//!
//! ## Control en caliente vía HTTP
//!
//! Además del socket ZeroMQ, el mock levanta un servidor HTTP (axum) en
//! `0.0.0.0:3001` que permite cambiar el escenario activo sin reiniciar
//! el proceso — pensado para que el dashboard PULSE controle la demo:
//!
//! ```text
//! GET  /scenario         -> {"scenario": "intruder", "active": true}
//! POST /scenario         body: {"scenario": "compliant"}
//! POST /scenario/stop    -> detiene el envio de detecciones (silencio total)
//! ```
//!
//! El escenario activo (`Arc<RwLock<Scenario>>`) se comparte entre el hilo
//! que envía frames por ZeroMQ y el servidor HTTP.
//!
//! ## Uso
//!
//! ```bash
//! # Instalar dependencia del sistema (una sola vez):
//! sudo apt install libzmq3-dev
//!
//! # Escenario inicial opcional (despues se puede cambiar via HTTP):
//! cargo run -p vision-mock                      # intruder (por defecto)
//! cargo run -p vision-mock -- compliant
//! cargo run -p vision-mock -- flickering
//! cargo run -p vision-mock -- stress
//! ```
//!
//! ## Zona de riesgo simulada (en píxeles para frame 1920x1080)
//!
//! La zona de riesgo "Paletizadora A" ocupa aproximadamente:
//! X: 700–1200,  Y: 250–750
//! Esta coincide con la zona que debe estar definida en config/zones.toml.

use std::io::Write;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use common::detection::{Detection, Frame};

// ─── CONSTANTES ──────────────────────────────────────────────────────────────

/// Dirección donde el mock bindea. VORTEX debe conectarse a esta misma dirección.
/// Nota: tcp:// es más portable que ipc:// entre terminales distintas.
const SOCKET_ADDR: &str = "tcp://*:5557";

/// Dirección que VORTEX usa para conectarse (espejo de SOCKET_ADDR)
const VORTEX_CONNECT_ADDR: &str = "tcp://localhost:5557";

/// Dirección donde escucha el servidor HTTP de control de escenarios.
const HTTP_ADDR: &str = "0.0.0.0:3001";

const FPS: u64 = 30;
const FRAME_WIDTH: u32 = 1920;
const FRAME_HEIGHT: u32 = 1080;
const CAMERA_ID: &str = "cam_industrial_01";

// Coordenadas de la zona de riesgo simulada en PÍXELES (antes de homografía)
// Debe coincidir con la zona definida en config/zones.toml
const ZONE_X_MIN: f64 = 700.0;
const ZONE_X_MAX: f64 = 1200.0;
const ZONE_Y_MIN: f64 = 250.0;
const ZONE_Y_MAX: f64 = 750.0;

// ─── ESCENARIO ACTIVO (compartido entre el hilo ZeroMQ y el servidor HTTP) ───

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Intruder,
    Compliant,
    Flickering,
    Stress,
    Stopped,
}

impl Scenario {
    fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "intruder" => Some(Scenario::Intruder),
            "compliant" => Some(Scenario::Compliant),
            "flickering" => Some(Scenario::Flickering),
            "stress" => Some(Scenario::Stress),
            "stop" => Some(Scenario::Stopped),
            _ => None,
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Scenario::Intruder => "intruder",
            Scenario::Compliant => "compliant",
            Scenario::Flickering => "flickering",
            Scenario::Stress => "stress",
            Scenario::Stopped => "stop",
        }
    }
}

/// Lee el escenario activo. Si el lock esta envenenado (un hilo paniqueo
/// mientras lo tenia tomado), recupera el valor igual en vez de propagar
/// el panic — este mock nunca debe caerse por eso.
fn read_scenario(lock: &RwLock<Scenario>) -> Scenario {
    match lock.read() {
        Ok(guard) => *guard,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

fn write_scenario(lock: &RwLock<Scenario>, value: Scenario) {
    match lock.write() {
        Ok(mut guard) => *guard = value,
        Err(poisoned) => *poisoned.into_inner() = value,
    }
}

// ─── ENTIDAD SIMULADA ────────────────────────────────────────────────────────

/// Representa a una persona siendo rastreada en la simulación.
/// Tiene posición, velocidad, clase EPP y track_id persistente.
#[derive(Clone)]
struct Entidad {
    track_id: u64,
    class_name: &'static str,
    class_id: u32,
    confidence: f32,
    /// Ancho del bounding box en píxeles (persona ≈ 80px a 4m de cámara)
    bbox_w: f64,
    /// Alto del bounding box en píxeles (persona ≈ 200px)
    bbox_h: f64,
    /// Posición actual de la esquina superior izquierda del bbox
    x: f64,
    y: f64,
    /// Velocidad en píxeles por frame
    vx: f64,
    vy: f64,
}

impl Entidad {
    fn sin_casco(track_id: u64, x: f64, y: f64, vx: f64) -> Self {
        Self {
            track_id,
            class_name: "no_helmet",
            class_id: 1,
            confidence: 0.91,
            bbox_w: 80.0,
            bbox_h: 200.0,
            x,
            y,
            vx,
            vy: 0.0,
        }
    }

    fn con_casco(track_id: u64, x: f64, y: f64, vx: f64) -> Self {
        Self {
            track_id,
            class_name: "helmet",
            class_id: 2,
            confidence: 0.94,
            bbox_w: 80.0,
            bbox_h: 200.0,
            x,
            y,
            vx,
            vy: 0.0,
        }
    }

    fn sin_chaleco(track_id: u64, x: f64, y: f64, vx: f64) -> Self {
        Self {
            track_id,
            class_name: "no_vest",
            class_id: 3,
            confidence: 0.87,
            bbox_w: 90.0,
            bbox_h: 210.0,
            x,
            y,
            vx,
            vy: 0.0,
        }
    }

    /// Actualiza la posición según la velocidad
    fn update(&mut self) {
        self.x += self.vx;
        self.y += self.vy;
    }

    /// Convierte la entidad simulada al tipo Detection del contrato ZeroMQ
    fn a_detection(&self) -> Detection {
        // Pequeño ruido en la confianza para simular variación real del modelo
        let ruido = tiny_noise() * 0.03;
        Detection {
            track_id: self.track_id,
            class_id: self.class_id,
            class_name: self.class_name.to_string(),
            confidence: (self.confidence + ruido).clamp(0.5, 0.99),
            bbox: [self.x, self.y, self.x + self.bbox_w, self.y + self.bbox_h],
        }
    }
}

// ─── ESTADO DE SIMULACION (steppable, un tick por frame) ─────────────────────

/// Mantiene el estado persistente de los 4 escenarios simultaneamente, para
/// que cambiar de escenario via HTTP no reinicie la posicion de los demas.
/// Cada llamada a `tick` avanza SOLO el escenario actualmente activo.
struct SimulationState {
    intruder: Entidad,
    compliant: Entidad,
    flickering: Entidad,
    flickering_ciclo: u64,
    stress: Vec<Entidad>,
}

impl SimulationState {
    fn new() -> Self {
        Self {
            intruder: Entidad::sin_casco(1, 100.0, 400.0, 6.0),
            compliant: Entidad::con_casco(1, 100.0, 400.0, 6.0),
            flickering: Entidad::sin_casco(1, 920.0, 400.0, 0.0),
            flickering_ciclo: 0,
            stress: construir_entidades_stress(),
        }
    }

    /// Avanza un frame del escenario activo y devuelve las detecciones a
    /// enviar (puede ser una lista vacia: flickering "invisible" o Stopped).
    fn tick(&mut self, activo: Scenario) -> Vec<Detection> {
        match activo {
            Scenario::Stopped => Vec::new(),
            Scenario::Intruder => step_linear_path(&mut self.intruder),
            Scenario::Compliant => step_linear_path(&mut self.compliant),
            Scenario::Flickering => {
                step_flickering(&mut self.flickering, &mut self.flickering_ciclo)
            }
            Scenario::Stress => step_stress(&mut self.stress),
        }
    }
}

/// INTRUDER / COMPLIANT — trayectoria: izquierda (x=100) -> derecha (x=1400),
/// pasando por la zona de riesgo, con reinicio al llegar al borde derecho.
fn step_linear_path(entidad: &mut Entidad) -> Vec<Detection> {
    entidad.update();
    if entidad.x > 1400.0 {
        entidad.x = 100.0;
    }
    vec![entidad.a_detection()]
}

/// FLICKERING — Persona sin casco aparece brevemente en zona (< dwell_time_ms).
/// Ciclo: 8 frames visible (≈267ms a 30fps) + 45 frames invisible = 53 frames.
/// Prueba de histéresis: con dwell_time_ms=500 en rules.toml, VORTEX NO
/// debe disparar alarma.
fn step_flickering(entidad: &mut Entidad, ciclo: &mut u64) -> Vec<Detection> {
    const FRAMES_VISIBLE: u64 = 8;
    const FRAMES_CICLO: u64 = 53;

    let en_ciclo = *ciclo % FRAMES_CICLO;
    let visible = en_ciclo < FRAMES_VISIBLE;
    *ciclo += 1;

    if visible {
        vec![entidad.a_detection()]
    } else {
        Vec::new()
    }
}

/// STRESS — 20 entidades simultáneas con distintos niveles de EPP.
fn step_stress(entidades: &mut [Entidad]) -> Vec<Detection> {
    for entidad in entidades.iter_mut() {
        entidad.update();
        if entidad.x > 1500.0 {
            entidad.x = 0.0;
        }
    }
    entidades.iter().map(Entidad::a_detection).collect()
}

/// Mix inicial de STRESS: 10 sin casco, 5 con casco, 5 sin chaleco.
fn construir_entidades_stress() -> Vec<Entidad> {
    (0u64..20)
        .map(|i| {
            let y = 200.0 + (i as f64 * 40.0);
            let x_inicio = 50.0 + (i as f64 * 60.0) % 500.0;
            let velocidad = 3.0 + (i as f64 * 0.4);

            if i < 10 {
                Entidad::sin_casco(i + 1, x_inicio, y, velocidad)
            } else if i < 15 {
                Entidad::con_casco(i + 1, x_inicio, y, velocidad)
            } else {
                Entidad::sin_chaleco(i + 1, x_inicio, y, velocidad)
            }
        })
        .collect()
}

// ─── HELPERS ─────────────────────────────────────────────────────────────────

/// Timestamp actual en milisegundos (Unix epoch)
fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pseudo-ruido mínimo para variar la confianza entre frames (sin deps externos)
fn tiny_noise() -> f32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    ((nanos % 200) as f32 - 100.0) / 1000.0
}

/// Construye y envía un Frame por ZeroMQ.
/// Retorna false si el envío falla.
fn enviar_frame(socket: &zmq::Socket, frame_id: u64, detections: Vec<Detection>) -> bool {
    let frame = Frame {
        frame_id,
        timestamp_ms: timestamp_ms(),
        camera_id: CAMERA_ID.to_string(),
        frame_width: FRAME_WIDTH,
        frame_height: FRAME_HEIGHT,
        detections,
    };

    match serde_json::to_string(&frame) {
        Ok(json) => socket.send(&json, zmq::DONTWAIT).is_ok(),
        Err(e) => {
            eprintln!("Error serializando frame {}: {}", frame_id, e);
            false
        }
    }
}

fn detection_in_zone(d: &Detection) -> bool {
    let cx = (d.bbox[0] + d.bbox[2]) / 2.0;
    let py = d.bbox[3];
    (ZONE_X_MIN..=ZONE_X_MAX).contains(&cx) && (ZONE_Y_MIN..=ZONE_Y_MAX).contains(&py)
}

fn imprimir_banner(scenario_inicial: Scenario) {
    println!("\n\x1b[1;36m╔══════════════════════════════════════════════╗\x1b[0m");
    println!("\x1b[1;36m║     VISION MOCK  —  Simulador de Pipeline    ║\x1b[0m");
    println!("\x1b[1;36m╚══════════════════════════════════════════════╝\x1b[0m");
    println!(
        "  Escenario inicial : \x1b[1;33m{}\x1b[0m",
        scenario_inicial.as_str()
    );
    println!("  Socket ZeroMQ     : \x1b[1;33m{}\x1b[0m", SOCKET_ADDR);
    println!(
        "  VORTEX en         : \x1b[1;33m{}\x1b[0m",
        VORTEX_CONNECT_ADDR
    );
    println!(
        "  Control HTTP      : \x1b[1;33mhttp://{}\x1b[0m",
        HTTP_ADDR
    );
    println!("  FPS               : \x1b[1;33m{}\x1b[0m", FPS);
    println!();
    println!("  Endpoints de control:");
    println!("    GET  /scenario       -> escenario activo");
    println!(
        "    POST /scenario       body: {{\"scenario\": \"intruder\"|\"compliant\"|\"flickering\"|\"stress\"|\"stop\"}}"
    );
    println!("    POST /scenario/stop  -> silencio total (sin enviar detecciones)");
    println!();
    println!("  \x1b[1;90mPresioná Ctrl+C para detener.\x1b[0m");
    println!("\x1b[1;90m  ──────────────────────────────────────────────\x1b[0m\n");
}

/// Imprime el estado del frame actual en una sola línea (se sobreescribe).
fn print_status(frame_id: u64, activo: Scenario, detections: &[Detection]) {
    if activo == Scenario::Stopped {
        print!(
            "\r  frame:{:>6} | \x1b[1;90m[STOPPED — sin envio de detecciones]\x1b[0m                    ",
            frame_id
        );
    } else {
        let in_zone = detections.iter().filter(|d| detection_in_zone(d)).count();
        let zone_str = if in_zone > 0 {
            "\x1b[1;31m[EN ZONA ⚠]\x1b[0m"
        } else {
            "\x1b[1;32m[fuera]     \x1b[0m"
        };
        print!(
            "\r  frame:{:>6} | escenario:\x1b[1;33m{:<10}\x1b[0m | dets:{:>2} | {}          ",
            frame_id,
            activo.as_str(),
            detections.len(),
            zone_str
        );
    }
    std::io::stdout().flush().ok();
}

// ─── HILO ZEROMQ ─────────────────────────────────────────────────────────────

/// Bindea el socket PUSH y corre el loop de envio de frames para siempre,
/// re-leyendo el escenario activo compartido en cada tick. Bloqueante a
/// proposito (usa `thread::sleep` para el pacing de FPS): este es un hilo OS
/// dedicado, no el hot path de decision de VORTEX, asi que no aplica la
/// regla de "siempre tokio::time" del motor de produccion.
fn run_zmq_loop(shared_scenario: Arc<RwLock<Scenario>>) {
    let ctx = zmq::Context::new();
    let socket = match ctx.socket(zmq::PUSH) {
        Ok(socket) => socket,
        Err(err) => {
            eprintln!(
                "\x1b[1;31m✗ No se pudo crear el socket ZeroMQ. ¿Está instalado libzmq? ({err})\x1b[0m"
            );
            std::process::exit(1);
        }
    };

    // High-water mark: si no hay receptor, bufferear hasta 1000 mensajes
    socket.set_sndhwm(1000).ok();

    if let Err(err) = socket.bind(SOCKET_ADDR) {
        eprintln!(
            "\x1b[1;31m✗ Error al bindear en {}: {}\x1b[0m",
            SOCKET_ADDR, err
        );
        eprintln!("  Posible causa: otro proceso ya está usando ese puerto.");
        eprintln!("  Intentá: lsof -i :5557");
        std::process::exit(1);
    }

    let frame_duration = Duration::from_millis(1000 / FPS);
    let mut sim = SimulationState::new();
    let mut frame_id: u64 = 0;
    let mut missing_receiver_warned = false;

    loop {
        let activo = read_scenario(&shared_scenario);
        let detections = sim.tick(activo);

        if activo != Scenario::Stopped {
            let sent = enviar_frame(&socket, frame_id, detections.clone());
            if !sent && !missing_receiver_warned {
                println!(
                    "\n  \x1b[1;33m⚠ Ningún receptor conectado aún (normal si VORTEX no está corriendo)\x1b[0m"
                );
                missing_receiver_warned = true;
            }
        }

        print_status(frame_id, activo, &detections);

        frame_id += 1;
        thread::sleep(frame_duration);
    }
}

// ─── SERVIDOR HTTP DE CONTROL ────────────────────────────────────────────────

#[derive(Clone)]
struct AppState {
    scenario: Arc<RwLock<Scenario>>,
}

fn scenario_status_json(activo: Scenario) -> Value {
    json!({
        "scenario": activo.as_str(),
        "active": activo != Scenario::Stopped,
    })
}

async fn get_scenario(State(state): State<AppState>) -> Json<Value> {
    Json(scenario_status_json(read_scenario(&state.scenario)))
}

async fn set_scenario(State(state): State<AppState>, Json(body): Json<Value>) -> impl IntoResponse {
    let Some(requested) = body
        .get("scenario")
        .and_then(Value::as_str)
        .and_then(Scenario::from_str_opt)
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "escenario invalido, esperaba uno de: intruder, compliant, flickering, stress, stop"})),
        )
            .into_response();
    };

    write_scenario(&state.scenario, requested);
    (StatusCode::OK, Json(scenario_status_json(requested))).into_response()
}

async fn stop_scenario(State(state): State<AppState>) -> impl IntoResponse {
    write_scenario(&state.scenario, Scenario::Stopped);
    (
        StatusCode::OK,
        Json(scenario_status_json(Scenario::Stopped)),
    )
}

// ─── MAIN ─────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scenario_inicial = match args.get(1) {
        Some(arg) => Scenario::from_str_opt(arg).unwrap_or_else(|| {
            eprintln!(
                "\x1b[1;33m⚠ Escenario desconocido: '{}', arrancando en 'intruder'\x1b[0m",
                arg
            );
            Scenario::Intruder
        }),
        None => Scenario::Intruder,
    };

    let shared_scenario = Arc::new(RwLock::new(scenario_inicial));

    imprimir_banner(scenario_inicial);

    // El socket ZeroMQ es sincronico/bloqueante (bindings en C sobre libzmq)
    // y corre para siempre: vive en su propio hilo OS, no en el executor de
    // Tokio (que queda libre para el servidor HTTP).
    let zmq_scenario = Arc::clone(&shared_scenario);
    thread::spawn(move || run_zmq_loop(zmq_scenario));

    let app_state = AppState {
        scenario: shared_scenario,
    };
    let app = Router::new()
        .route("/scenario", get(get_scenario).post(set_scenario))
        .route("/scenario/stop", post(stop_scenario))
        .with_state(app_state);

    let listener = match tokio::net::TcpListener::bind(HTTP_ADDR).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!(
                "\x1b[1;31m✗ No se pudo bindear el servidor HTTP en {}: {}\x1b[0m",
                HTTP_ADDR, err
            );
            std::process::exit(1);
        }
    };

    if let Err(err) = axum::serve(listener, app).await {
        eprintln!(
            "\x1b[1;31m✗ Error en el servidor HTTP de control: {}\x1b[0m",
            err
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> AppState {
        AppState {
            scenario: Arc::new(RwLock::new(Scenario::Intruder)),
        }
    }

    #[test]
    fn scenario_str_round_trip_for_all_variants() {
        for scenario in [
            Scenario::Intruder,
            Scenario::Compliant,
            Scenario::Flickering,
            Scenario::Stress,
            Scenario::Stopped,
        ] {
            assert_eq!(Scenario::from_str_opt(scenario.as_str()), Some(scenario));
        }
        assert_eq!(Scenario::from_str_opt("no_existe"), None);
    }

    #[tokio::test]
    async fn post_scenario_updates_the_shared_state() {
        let state = test_state();

        let _ = set_scenario(
            State(state.clone()),
            Json(json!({"scenario": "flickering"})),
        )
        .await;

        assert_eq!(read_scenario(&state.scenario), Scenario::Flickering);
    }

    #[tokio::test]
    async fn stop_endpoint_sets_stopped_and_get_scenario_reflects_it() {
        let state = test_state();

        let _ = stop_scenario(State(state.clone())).await;
        assert_eq!(read_scenario(&state.scenario), Scenario::Stopped);

        let Json(body) = get_scenario(State(state.clone())).await;
        assert_eq!(body["scenario"], "stop");
        assert_eq!(body["active"], false);
    }

    #[tokio::test]
    async fn post_scenario_with_invalid_value_rejects_and_does_not_change_state() {
        let state = test_state();

        let response = set_scenario(State(state.clone()), Json(json!({"scenario": "no_existe"})))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // El estado no debe haber cambiado: sigue en el valor inicial.
        assert_eq!(read_scenario(&state.scenario), Scenario::Intruder);
    }

    #[tokio::test]
    async fn get_scenario_reports_active_true_for_running_scenarios() {
        let state = test_state();
        write_scenario(&state.scenario, Scenario::Stress);

        let Json(body) = get_scenario(State(state.clone())).await;

        assert_eq!(body["scenario"], "stress");
        assert_eq!(body["active"], true);
    }
}
