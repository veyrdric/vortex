//! Tests de integracion contra un servidor PULSE real, levantado en un
//! puerto efimero con el router completo de `pulse::build_router`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use pulse::state::AppState;

/// Todos los tests de este archivo corren en paralelo (comportamiento por
/// defecto de `cargo test`) y varios llaman a `spawn_test_server`. Sin este
/// contador, todos compartirian el mismo directorio `pulse_api_test_{pid}`
/// (un solo pid para todo el binario de tests): un test que escribe
/// rules.toml podria pisar el fixture que otro test acaba de escribir.
static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_test_dir(prefix: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}_{}_{n}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn identity() -> common::homography::Matrix3 {
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
}

fn write_fixture_configs(dir: &std::path::Path) -> (PathBuf, PathBuf, PathBuf) {
    let zones_path = dir.join("zones.toml");
    let rules_path = dir.join("rules.toml");

    std::fs::write(
        &zones_path,
        r#"
            [[zones]]
            id = 1
            name = "Zona Test"
            risk = "red"
            dwell_time_ms = 500
            polygon = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
        "#,
    )
    .expect("escribir zones.toml de fixture");

    std::fs::write(
        &rules_path,
        r#"
            [[rules]]
            name = "no_helmet_rojo"
            class = "no_helmet"
            zone_risk = "red"
            command = "emergency_stop"
            enabled = true
        "#,
    )
    .expect("escribir rules.toml de fixture");

    let cameras_path = dir.join("cameras.toml");
    std::fs::write(
        &cameras_path,
        r#"
            [[cameras]]
            camera_id = "cam_fixture_01"
            name = "Camara de fixture"
            site = "planta"
            site_name = "Planta de prueba"
            width = 1920
            height = 1080
            stream_url = "http://localhost:9088/stream"
            homography = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        "#,
    )
    .expect("escribir cameras.toml de fixture");

    (zones_path, rules_path, cameras_path)
}

async fn spawn_test_server() -> std::net::SocketAddr {
    let dir = unique_test_dir("pulse_api_test");
    let (zones_path, rules_path, cameras_path) = write_fixture_configs(&dir);

    let state = AppState::new(
        zones_path,
        rules_path,
        cameras_path,
        identity(),
        "http://localhost:3001".to_string(),
    )
    .expect("estado valido");
    let app = pulse::build_router(state, &[pulse::DEFAULT_ALLOWED_ORIGIN.to_string()])
        .expect("router valido en test");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bindear puerto efimero");
    let addr = listener.local_addr().expect("direccion local");

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Le da tiempo al servidor a aceptar conexiones antes de que el test
    // dispare el primer request.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    addr
}

#[tokio::test]
async fn get_zones_returns_valid_json_with_pixel_coordinates() {
    let addr = spawn_test_server().await;

    let respuesta = reqwest::get(format!("http://{addr}/zones"))
        .await
        .expect("request exitoso");
    assert_eq!(respuesta.status(), 200);

    let body: serde_json::Value = respuesta.json().await.expect("JSON valido");
    let zones = body.as_array().expect("la respuesta es un array");
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0]["name"], "Zona Test");
    assert_eq!(zones[0]["risk"], "red");
    // Con homografia identidad, el poligono en pixeles es igual al de metros.
    assert_eq!(zones[0]["polygon"][2], serde_json::json!([2.0, 2.0]));
}

/// El dashboard arma su lista de camaras con esto. Si el endpoint no
/// devuelve `stream_url`, el front no tiene de donde sacar el video salvo
/// escribiendolo en el codigo, que es justo lo que se quiere evitar.
#[tokio::test]
async fn get_cameras_lists_the_configured_cameras_with_their_stream() {
    let addr = spawn_test_server().await;

    let respuesta = reqwest::get(format!("http://{addr}/cameras"))
        .await
        .expect("request exitoso");
    assert_eq!(respuesta.status(), 200);

    let body: serde_json::Value = respuesta.json().await.expect("JSON valido");
    let camaras = body.as_array().expect("la respuesta es un array");
    assert_eq!(camaras.len(), 1);
    assert_eq!(camaras[0]["camera_id"], "cam_fixture_01");
    assert_eq!(camaras[0]["name"], "Camara de fixture");
    assert_eq!(camaras[0]["site"], "planta");
    assert_eq!(camaras[0]["stream_url"], "http://localhost:9088/stream");
}

#[tokio::test]
async fn put_rules_with_enabled_false_updates_the_file_on_disk() {
    let addr = spawn_test_server().await;
    let client = reqwest::Client::new();

    let respuesta = client
        .put(format!("http://{addr}/rules/no_helmet_rojo"))
        .json(&serde_json::json!({"enabled": false}))
        .send()
        .await
        .expect("request exitoso");

    assert_eq!(respuesta.status(), 200);
    let body: serde_json::Value = respuesta.json().await.expect("JSON valido");
    assert_eq!(body["enabled"], false);

    // GET /rules debe reflejar el cambio persistido, no solo la respuesta
    // del PUT (verifica que realmente se escribio el archivo).
    let respuesta_get = reqwest::get(format!("http://{addr}/rules"))
        .await
        .expect("request exitoso");
    let reglas: serde_json::Value = respuesta_get.json().await.expect("JSON valido");
    assert_eq!(reglas[0]["name"], "no_helmet_rojo");
    assert_eq!(reglas[0]["enabled"], false);
}

#[tokio::test]
async fn put_rules_on_unknown_name_returns_404_and_does_not_error_the_server() {
    let addr = spawn_test_server().await;
    let client = reqwest::Client::new();

    let respuesta = client
        .put(format!("http://{addr}/rules/regla_que_no_existe"))
        .json(&serde_json::json!({"enabled": false}))
        .send()
        .await
        .expect("request exitoso");

    assert_eq!(respuesta.status(), 404);
}

/// Realiza a mano el handshake HTTP/1.1 de upgrade a WebSocket (RFC 6455)
/// sobre un TcpStream crudo, sin agregar un crate de cliente WebSocket:
/// alcanza con verificar la linea de estado de la respuesta (101 Switching
/// Protocols) para confirmar que /ws acepta la conexion.
// Runtime multi-hilo a proposito: el test hace I/O bloqueante (std::net::
// TcpStream) desde el mismo test async. Con el runtime single-threaded por
// defecto, ese bloqueo le roba el unico hilo al executor y el servidor axum
// (spawneado en la misma runtime) nunca llega a atender la conexion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_endpoint_accepts_the_upgrade_handshake() {
    let addr = spawn_test_server().await;

    let mut stream = TcpStream::connect(addr).expect("conectar al servidor de test");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    let request = format!(
        "GET /ws HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         \r\n"
    );
    stream
        .write_all(request.as_bytes())
        .expect("enviar handshake");

    let mut buf = [0u8; 512];
    let n = stream
        .read(&mut buf)
        .expect("leer respuesta del servidor (timeout de 5s)");
    let respuesta = String::from_utf8_lossy(&buf[..n]);

    assert!(
        respuesta.starts_with("HTTP/1.1 101"),
        "se esperaba un 101 Switching Protocols, se recibio: {respuesta}"
    );
}

/// Complementa el test anterior verificando que, una vez aceptada la
/// conexion, un evento publicado en el broadcast de `AppState` efectivamente
/// llega al cliente conectado.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_client_receives_broadcast_messages_end_to_end() {
    let dir = unique_test_dir("pulse_ws_e2e_test");
    let (zones_path, rules_path, cameras_path) = write_fixture_configs(&dir);

    let state = AppState::new(
        zones_path,
        rules_path,
        cameras_path,
        identity(),
        "http://localhost:3001".to_string(),
    )
    .expect("estado valido");
    let ws_tx = state.ws_tx.clone();
    let app = pulse::build_router(state, &[pulse::DEFAULT_ALLOWED_ORIGIN.to_string()])
        .expect("router valido en test");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bindear puerto efimero");
    let addr = listener.local_addr().expect("direccion local");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut stream = TcpStream::connect(addr).expect("conectar al servidor de test");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    let request = format!(
        "GET /ws HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         \r\n"
    );
    stream
        .write_all(request.as_bytes())
        .expect("enviar handshake");

    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).expect("leer respuesta de upgrade");
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 101"));

    // Le da tiempo al servidor a completar la suscripcion al broadcast
    // (el upgrade ya respondio, pero el handler async recien arranca).
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let published = ws_tx.send("{\"type\":\"alert\",\"track_id\":7}".to_string());
    assert!(
        published.is_ok(),
        "deberia haber al menos un suscriptor (este cliente WS)"
    );

    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok();
    let mut frame_buf = [0u8; 512];
    let n = stream
        .read(&mut frame_buf)
        .expect("leer el frame de WebSocket con el evento");

    // No decodificamos el frame WS completo (evita implementar el parser
    // binario de RFC 6455 solo para un test): alcanza con confirmar que el
    // payload JSON viajo dentro de los bytes crudos del frame.
    let crudo = String::from_utf8_lossy(&frame_buf[..n]);
    assert!(
        crudo.contains("track_id") && crudo.contains('7'),
        "el frame de WebSocket deberia contener el evento publicado, se recibio: {crudo:?}"
    );
}

#[tokio::test]
async fn cors_only_echoes_back_an_explicitly_allowed_origin() {
    let dir = unique_test_dir("pulse_cors_test");
    let (zones_path, rules_path, cameras_path) = write_fixture_configs(&dir);

    let state = AppState::new(
        zones_path,
        rules_path,
        cameras_path,
        identity(),
        "http://localhost:3001".to_string(),
    )
    .expect("estado valido");
    let app = pulse::build_router(state, &["http://localhost:3000".to_string()])
        .expect("router valido en test");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bindear puerto efimero");
    let addr = listener.local_addr().expect("direccion local");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let client = reqwest::Client::new();

    let respuesta_permitida = client
        .get(format!("http://{addr}/zones"))
        .header("Origin", "http://localhost:3000")
        .send()
        .await
        .expect("request exitoso");
    assert_eq!(
        respuesta_permitida
            .headers()
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap_or("")),
        Some("http://localhost:3000"),
        "el origen configurado debe ser reflejado en la respuesta"
    );

    let respuesta_no_permitida = client
        .get(format!("http://{addr}/zones"))
        .header("Origin", "http://atacante.example")
        .send()
        .await
        .expect("request exitoso");
    assert!(
        respuesta_no_permitida
            .headers()
            .get("access-control-allow-origin")
            .is_none(),
        "un origen no configurado no debe recibir el header de CORS"
    );
}
