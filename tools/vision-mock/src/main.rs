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
//! ## Uso
//!
//! ```bash
//! # Instalar dependencia del sistema (una sola vez):
//! sudo apt install libzmq3-dev
//!
//! # Escenarios disponibles:
//! cargo run -p vision-mock                      # intruder (por defecto)
//! cargo run -p vision-mock -- intruder          # persona sin casco entra a zona → ALARMA
//! cargo run -p vision-mock -- compliant         # persona con casco → sin alarma
//! cargo run -p vision-mock -- flickering        # detección breve → prueba histéresis
//! cargo run -p vision-mock -- stress            # 20 entidades simultáneas → prueba rendimiento
//! ```
//!
//! ## Zona de riesgo simulada (en píxeles para frame 1920x1080)
//!
//! La zona de riesgo "Paletizadora A" ocupa aproximadamente:
//! X: 700–1200,  Y: 250–750
//! Esta coincide con la zona que debe estar definida en config/zones.toml.

use std::io::Write;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::detection::{Detection, Frame};

// ─── CONSTANTES ──────────────────────────────────────────────────────────────

/// Dirección donde el mock bindea. VORTEX debe conectarse a esta misma dirección.
/// Nota: tcp:// es más portable que ipc:// entre terminales distintas.
const SOCKET_ADDR: &str = "tcp://*:5557";

/// Dirección que VORTEX usa para conectarse (espejo de SOCKET_ADDR)
const VORTEX_CONNECT_ADDR: &str = "tcp://localhost:5557";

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
    fn actualizar(&mut self) {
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

    /// Centro horizontal del bbox (para determinar si está en zona)
    fn centro_x(&self) -> f64 {
        self.x + self.bbox_w / 2.0
    }

    /// Pie de la persona (punto inferior central del bbox)
    fn pie_y(&self) -> f64 {
        self.y + self.bbox_h
    }

    /// Verifica si la entidad está dentro de la zona de riesgo simulada
    fn esta_en_zona(&self) -> bool {
        let cx = self.centro_x();
        let py = self.pie_y();
        cx >= ZONE_X_MIN && cx <= ZONE_X_MAX && py >= ZONE_Y_MIN && py <= ZONE_Y_MAX
    }

    /// Indica si esta clase debería disparar una alarma
    fn es_peligrosa(&self) -> bool {
        matches!(self.class_name, "no_helmet" | "no_vest")
    }
}

// ─── HELPERS ─────────────────────────────────────────────────────────────────

/// Timestamp actual en milisegundos (Unix epoch)
fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("El reloj del sistema no puede estar antes de 1970")
        .as_millis() as u64
}

/// Pseudo-ruido mínimo para variar la confianza entre frames (sin deps externos)
fn tiny_noise() -> f32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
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

// ─── BANNER ──────────────────────────────────────────────────────────────────

fn imprimir_banner(scenario: &str) {
    println!("\n\x1b[1;36m╔══════════════════════════════════════════════╗\x1b[0m");
    println!("\x1b[1;36m║     VISION MOCK  —  Simulador de Pipeline    ║\x1b[0m");
    println!("\x1b[1;36m╚══════════════════════════════════════════════╝\x1b[0m");
    println!("  Escenario  : \x1b[1;33m{}\x1b[0m", scenario);
    println!("  Socket     : \x1b[1;33m{}\x1b[0m", SOCKET_ADDR);
    println!("  VORTEX en  : \x1b[1;33m{}\x1b[0m", VORTEX_CONNECT_ADDR);
    println!("  FPS        : \x1b[1;33m{}\x1b[0m", FPS);
    println!("  Resolución : \x1b[1;33m{}x{}\x1b[0m", FRAME_WIDTH, FRAME_HEIGHT);
    println!();
    println!("  Zona de riesgo simulada (píxeles):");
    println!(
        "  X: {:.0}–{:.0}   Y: {:.0}–{:.0}",
        ZONE_X_MIN, ZONE_X_MAX, ZONE_Y_MIN, ZONE_Y_MAX
    );
    println!();
    println!(
        "  \x1b[1;90mRecordatorio: VORTEX debe conectarse a {}\x1b[0m",
        VORTEX_CONNECT_ADDR
    );
    println!("  \x1b[1;90mPresioná Ctrl+C para detener.\x1b[0m");
    println!("\x1b[1;90m  ──────────────────────────────────────────────\x1b[0m\n");
}

/// Imprime el estado de una entidad en una línea con colores
fn imprimir_entidad(frame_id: u64, entidad: &Entidad) {
    let en_zona = entidad.esta_en_zona();
    let zona_str = if en_zona {
        "\x1b[1;31m[EN ZONA ⚠]\x1b[0m"
    } else {
        "\x1b[1;32m[fuera]     \x1b[0m"
    };

    let clase_color = if entidad.es_peligrosa() {
        "\x1b[1;31m"
    } else {
        "\x1b[1;32m"
    };

    println!(
        "  frame:{:>5} | id:{:>2} | {}{:<10}\x1b[0m | x:{:>6.0} y:{:>6.0} | {}",
        frame_id,
        entidad.track_id,
        clase_color,
        entidad.class_name,
        entidad.centro_x(),
        entidad.pie_y(),
        zona_str,
    );
}

// ─── ESCENARIOS ──────────────────────────────────────────────────────────────

/// INTRUDER — Persona sin casco entra a zona de riesgo.
///
/// Trayectoria: izquierda (x=100) → derecha (x=1400), pasando por la zona.
/// Comportamiento esperado en VORTEX:
///   - Frames 0-32   → Fuera de zona → estado SAFE
///   - Frames 32-82  → En zona → APPROACHING → WARNING (si dwell > tiempo_limite_ms)
///   - Frames 82-99  → Sigue en zona → CRITICAL → EMERGENCY_STOP
///   - Frames 99-117 → Sale de zona → reset a SAFE
fn escenario_intruder(socket: &zmq::Socket) {
    println!("\x1b[1;31m► INTRUDER\x1b[0m: Persona SIN casco entra a zona de riesgo.");
    println!("  Esperá CRITICAL/EMERGENCY_STOP cuando entre a la zona.\n");

    let frame_duration = Duration::from_millis(1000 / FPS);
    let mut frame_id: u64 = 0;

    // Velocidad: 6 px/frame a 30fps = 180 px/s
    // Recorre 1300px en ~7.2 segundos (de x=100 a x=1400)
    let mut entidad = Entidad::sin_casco(1, 100.0, 400.0, 6.0);

    loop {
        entidad.actualizar();

        // Al salir por la derecha, reinicia desde la izquierda
        if entidad.x > 1400.0 {
            entidad.x = 100.0;
            println!("\n  \x1b[1;90m[Ciclo completado — reiniciando en 2s]\x1b[0m\n");
            thread::sleep(Duration::from_secs(2));
        }

        let enviado = enviar_frame(socket, frame_id, vec![entidad.a_detection()]);
        if !enviado && frame_id == 0 {
            println!("  \x1b[1;33m⚠ Ningún receptor conectado aún (normal si VORTEX no está corriendo)\x1b[0m");
        }

        imprimir_entidad(frame_id, &entidad);

        frame_id += 1;
        thread::sleep(frame_duration);
    }
}

/// COMPLIANT — Persona CON casco recorre la misma trayectoria.
///
/// Comportamiento esperado: VORTEX nunca dispara alarma.
fn escenario_compliant(socket: &zmq::Socket) {
    println!("\x1b[1;32m► COMPLIANT\x1b[0m: Persona CON casco recorre la zona.");
    println!("  VORTEX NO debe disparar ninguna alarma.\n");

    let frame_duration = Duration::from_millis(1000 / FPS);
    let mut frame_id: u64 = 0;
    let mut entidad = Entidad::con_casco(1, 100.0, 400.0, 6.0);

    loop {
        entidad.actualizar();

        if entidad.x > 1400.0 {
            entidad.x = 100.0;
            println!("\n  \x1b[1;90m[Ciclo completado — reiniciando en 2s]\x1b[0m\n");
            thread::sleep(Duration::from_secs(2));
        }

        enviar_frame(socket, frame_id, vec![entidad.a_detection()]);
        imprimir_entidad(frame_id, &entidad);

        frame_id += 1;
        thread::sleep(frame_duration);
    }
}

/// FLICKERING — Persona sin casco aparece brevemente en zona (< tiempo_limite_ms).
///
/// Ciclo: 8 frames visible (≈267ms a 30fps) → 45 frames invisible → repite.
/// Si tiempo_limite_ms = 500ms en la regla, VORTEX NO debe disparar (histéresis).
/// Este escenario VALIDA que la histéresis funciona correctamente.
fn escenario_flickering(socket: &zmq::Socket) {
    println!("\x1b[1;35m► FLICKERING\x1b[0m: Prueba de histéresis.");
    println!("  Persona sin casco aparece ~267ms en zona, luego desaparece 1.5s.");
    println!("  Con tiempo_limite_ms=500 en rules.toml → NO debe alarmar.\n");

    let frame_duration = Duration::from_millis(1000 / FPS);
    let mut frame_id: u64 = 0;
    let mut ciclo: u64 = 0;

    // Persona posicionada dentro de la zona
    let entidad = Entidad::sin_casco(1, 920.0, 400.0, 0.0);

    // Ciclo: 8 frames visible + 45 frames invisible = 53 frames total (≈1.77s por ciclo)
    const FRAMES_VISIBLE: u64 = 8;
    const FRAMES_CICLO: u64 = 53;

    loop {
        let en_ciclo = ciclo % FRAMES_CICLO;
        let visible = en_ciclo < FRAMES_VISIBLE;

        let detections = if visible {
            vec![entidad.a_detection()]
        } else {
            vec![] // Frame vacío: ByteTrack perdió la detección
        };

        enviar_frame(socket, frame_id, detections);

        // Output en una sola línea que se sobreescribe
        if visible {
            print!(
                "\r  frame:{:>5} | \x1b[1;31mno_helmet VISIBLE [{:>2}/{:>2}]\x1b[0m | ciclo:{}    ",
                frame_id, en_ciclo + 1, FRAMES_VISIBLE, ciclo / FRAMES_CICLO
            );
        } else {
            print!(
                "\r  frame:{:>5} | \x1b[1;90m[invisible  {:.0}ms restantes]\x1b[0m          | ciclo:{}    ",
                frame_id,
                (FRAMES_CICLO - en_ciclo) as f64 * (1000.0 / FPS as f64),
                ciclo / FRAMES_CICLO,
            );
        }
        std::io::stdout().flush().ok();

        frame_id += 1;
        ciclo += 1;
        thread::sleep(frame_duration);
    }
}

/// STRESS — 20 entidades simultáneas con distintos niveles de EPP.
///
/// Mix: 10 sin casco, 5 con casco, 5 sin chaleco.
/// Mide la latencia real de serialización JSON + envío ZeroMQ por frame.
/// Cuando VORTEX esté conectado, esta latencia más la de VORTEX = latencia total.
/// Objetivo del mock: < 500μs por frame. Objetivo de VORTEX: < 20μs de procesamiento.
fn escenario_stress(socket: &zmq::Socket) {
    println!("\x1b[1;31m► STRESS\x1b[0m: 20 entidades simultáneas + medición de latencia.");
    println!("  Mix: 10 sin casco | 5 con casco | 5 sin chaleco.");
    println!();
    println!("  \x1b[1;33mColumnas:\x1b[0m frame | dets | en zona | peligrosas | latencia_frame | promedio");
    println!("  \x1b[1;90mLatencia = tiempo de serializar JSON + enviar por ZeroMQ (no incluye VORTEX aún)\x1b[0m\n");

    let frame_duration = Duration::from_millis(1000 / FPS);
    let mut frame_id: u64 = 0;

    // Acumulador para calcular latencia promedio (ventana deslizante de 30 frames)
    let mut latencias_us: Vec<u64> = Vec::with_capacity(30);

    // Generar 20 entidades con distintas posiciones y velocidades
    let mut entidades: Vec<Entidad> = (0u64..20)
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
        .collect();

    loop {
        for entidad in entidades.iter_mut() {
            entidad.actualizar();
            if entidad.x > 1500.0 {
                entidad.x = 0.0;
            }
        }

        let detections: Vec<Detection> = entidades.iter().map(|e| e.a_detection()).collect();

        // ── Medir latencia de serialización + envío ───────────────────────────
        let t_inicio = std::time::Instant::now();
        enviar_frame(socket, frame_id, detections);
        let latencia_us = t_inicio.elapsed().as_micros() as u64;
        // ─────────────────────────────────────────────────────────────────────

        // Ventana deslizante de 30 frames para el promedio
        if latencias_us.len() >= 30 {
            latencias_us.remove(0);
        }
        latencias_us.push(latencia_us);
        let promedio_us: u64 = latencias_us.iter().sum::<u64>() / latencias_us.len() as u64;

        let en_zona = entidades.iter().filter(|e| e.esta_en_zona()).count();
        let peligrosas = entidades
            .iter()
            .filter(|e| e.esta_en_zona() && e.es_peligrosa())
            .count();

        // Color de la latencia: verde < 200μs, amarillo < 1000μs, rojo >= 1000μs
        let color_lat = if latencia_us < 200 {
            "\x1b[1;32m"
        } else if latencia_us < 1000 {
            "\x1b[1;33m"
        } else {
            "\x1b[1;31m"
        };

        print!(
            "\r  frame:{:>5} | dets:{:>2} | zona:{} | \x1b[1;31m⚠:{}\x1b[0m | {}{}μs\x1b[0m | avg:{:>4}μs   ",
            frame_id,
            entidades.len(),
            en_zona,
            peligrosas,
            color_lat,
            latencia_us,
            promedio_us,
        );
        std::io::stdout().flush().ok();

        // Cada 150 frames (≈5 segundos) imprime un resumen en nueva línea
        if frame_id > 0 && frame_id % 150 == 0 {
            let max_us = latencias_us.iter().copied().max().unwrap_or(0);
            let min_us = latencias_us.iter().copied().min().unwrap_or(0);
            println!(
                "\n  \x1b[1;90m[Resumen últimos 30 frames] min:{}μs  avg:{}μs  max:{}μs\x1b[0m",
                min_us, promedio_us, max_us
            );
        }

        frame_id += 1;
        thread::sleep(frame_duration);
    }
}

// ─── MAIN ─────────────────────────────────────────────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scenario = args.get(1).map(String::as_str).unwrap_or("intruder");

    // ── Configurar ZeroMQ ────────────────────────────────────────────────────
    let ctx = zmq::Context::new();
    let socket = ctx
        .socket(zmq::PUSH)
        .expect("No se pudo crear el socket ZeroMQ. ¿Está instalado libzmq?");

    // High-water mark: si no hay receptor, bufferear hasta 1000 mensajes
    socket.set_sndhwm(1000).ok();

    socket.bind(SOCKET_ADDR).unwrap_or_else(|e| {
        eprintln!("\x1b[1;31m✗ Error al bindear en {}: {}\x1b[0m", SOCKET_ADDR, e);
        eprintln!("  Posible causa: otro proceso ya está usando ese puerto.");
        eprintln!("  Intentá: lsof -i :5557");
        std::process::exit(1);
    });

    imprimir_banner(scenario);

    // ── Ejecutar escenario ───────────────────────────────────────────────────
    match scenario {
        "intruder"   => escenario_intruder(&socket),
        "compliant"  => escenario_compliant(&socket),
        "flickering" => escenario_flickering(&socket),
        "stress"     => escenario_stress(&socket),
        desconocido => {
            eprintln!("\x1b[1;31m✗ Escenario desconocido: '{}'\x1b[0m", desconocido);
            eprintln!();
            eprintln!("  Opciones disponibles:");
            eprintln!("    intruder   — Persona sin casco entra a zona (escenario principal)");
            eprintln!("    compliant  — Persona con casco (no debe alarmar)");
            eprintln!("    flickering — Detección breve (prueba histéresis de VORTEX)");
            eprintln!("    stress     — 20 entidades (prueba rendimiento de VORTEX)");
            std::process::exit(1);
        }
    }
}
