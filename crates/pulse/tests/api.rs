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
    spawn_test_server_with(|state| state).await
}

/// Como `spawn_test_server`, con un ultimo ajuste del estado antes de armar
/// el router (por ejemplo, la ruta del padron).
async fn spawn_test_server_with(
    configure: impl FnOnce(AppState) -> AppState,
) -> std::net::SocketAddr {
    captured_logs();
    let dir = unique_test_dir("pulse_api_test");
    let (zones_path, rules_path, cameras_path) = write_fixture_configs(&dir);

    let state = configure(
        AppState::new(
            zones_path,
            rules_path,
            cameras_path,
            identity(),
            "http://localhost:3001".to_string(),
        )
        .expect("estado valido"),
    );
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

// ─── Padron: GET /operators y GET /people (VORTEX-33) ───────────────────

/// Padron de test con permisos `0600`, en un directorio propio.
fn personnel_file(contents: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = unique_test_dir("pulse_api_padron").join("personnel.toml");
    std::fs::write(&path, contents).expect("escribir padron de test");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("permisos");
    path
}

async fn spawn_with_personnel(path: PathBuf) -> std::net::SocketAddr {
    spawn_test_server_with(move |state| state.with_personnel_path(path)).await
}

async fn get_json(url: String) -> (u16, serde_json::Value) {
    let respuesta = reqwest::get(url).await.expect("request exitoso");
    let status = respuesta.status().as_u16();
    let body = respuesta.json().await.expect("JSON valido");
    (status, body)
}

fn sorted_keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().expect("objeto").keys().cloned().collect();
    keys.sort_unstable();
    keys
}

const ROSTER: &str = r#"
    [[operators]]
    id = "op-01"
    name = "Operadora Uno"
    role = "Supervisora de seguridad"

    [[operators]]
    id = "op-02"
    name = "Operador Dos"

    [[people]]
    id = "p-01"
    name = "Lucía Núñez"
    badge = "1234"
    role = "Operaria"
    area = "Taller"

    [[people]]
    id = "p-02"
    name = "Bruno Díaz"
"#;

/// Es el contrato con `adaptOperator` y `adaptPerson` del front: ni una clave
/// de mas ni una de menos, y las opcionales que faltan van como `""`.
#[tokio::test]
async fn operators_and_people_have_exactly_the_keys_the_dashboard_reads() {
    let addr = spawn_with_personnel(personnel_file(ROSTER)).await;

    let (status, operators) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(status, 200);
    let operators = operators.as_array().expect("lista");
    assert_eq!(operators.len(), 2);
    for operator in operators {
        assert_eq!(sorted_keys(operator), vec!["id", "name", "role"]);
    }
    assert_eq!(operators[0]["name"], "Operadora Uno");
    assert_eq!(operators[1]["role"], "", "rol que falta");

    let (status, people) = get_json(format!("http://{addr}/people")).await;
    assert_eq!(status, 200);
    let people = people.as_array().expect("lista");
    assert_eq!(people.len(), 2);
    for person in people {
        assert_eq!(
            sorted_keys(person),
            vec!["area", "badge", "id", "name", "role"]
        );
    }
    // Ordenadas por nombre: Bruno antes que Lucia.
    assert_eq!(people[0]["id"], "p-02");
    assert_eq!(people[0]["badge"], "");
    assert_eq!(people[0]["area"], "");
    assert_eq!(people[1]["badge"], "1234");
}

#[tokio::test]
async fn people_search_by_query_and_limit() {
    let addr = spawn_with_personnel(personnel_file(ROSTER)).await;

    let (status, found) = get_json(format!("http://{addr}/people?q=nunez&limit=3")).await;
    assert_eq!(status, 200);
    let found = found.as_array().expect("lista");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["name"], "Lucía Núñez");

    let (status, none) = get_json(format!("http://{addr}/people?q=nadie")).await;
    assert_eq!(status, 200);
    assert_eq!(
        none,
        serde_json::json!([]),
        "nadie coincide: 200 y lista vacia"
    );

    let (_, one) = get_json(format!("http://{addr}/people?limit=1")).await;
    assert_eq!(one.as_array().expect("lista").len(), 1);
}

/// Sin padron o con uno invalido, `503` con `error`, nunca una lista vacia:
/// para el dashboard, "nadie coincide" y "no hay padron" son distintos.
#[tokio::test]
async fn a_missing_or_invalid_roster_is_503_and_never_an_empty_list() {
    let missing = unique_test_dir("pulse_api_padron").join("no-existe.toml");
    let duplicated = personnel_file(
        "[[people]]\nid = \"p-1\"\nname = \"A\"\n[[people]]\nid = \"p-1\"\nname = \"B\"\n",
    );
    let empty_name = personnel_file("[[operators]]\nid = \"op-1\"\nname = \"\"\n");
    let empty_file = personnel_file("");
    let misspelled = personnel_file(
        "[[operators]]\nid = \"op-1\"\nname = \"Uno\"\n[[personas]]\nid = \"p-1\"\nname = \"A\"\n",
    );

    for (case, path) in [
        ("sin archivo", missing),
        ("id repetido", duplicated),
        ("name vacio", empty_name),
        ("archivo vacio", empty_file),
        ("[[personas]] en vez de [[people]]", misspelled),
    ] {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("nombre de archivo")
            .to_string();
        let addr = spawn_with_personnel(path).await;
        for resource in ["operators", "people", "people?q=x"] {
            let (status, body) = get_json(format!("http://{addr}/{resource}")).await;
            assert_eq!(status, 503, "{case}, /{resource}: {body}");
            assert!(!body.is_array(), "{case}, /{resource}: {body}");
            assert_eq!(
                body,
                serde_json::json!({ "error": pulse::personnel::UNAVAILABLE_MESSAGE }),
                "{case}, /{resource}: el cuerpo no dice la ruta ni el motivo"
            );
            assert!(!body.to_string().contains(&file_name), "{case}: {body}");
        }
    }
}

#[tokio::test]
async fn a_roster_with_operators_and_no_people_serves_only_operators() {
    let addr = spawn_with_personnel(personnel_file(
        "[[operators]]\nid = \"op-1\"\nname = \"Operador Uno\"\n",
    ))
    .await;

    let (status, operators) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(status, 200);
    assert_eq!(operators.as_array().expect("lista").len(), 1);

    let (status, body) = get_json(format!("http://{addr}/people?q=uno")).await;
    assert_eq!(status, 503, "sin [[people]] no hay a quien buscar: {body}");
}

#[tokio::test]
async fn changing_the_file_between_two_requests_changes_the_answer() {
    let path = personnel_file("[[operators]]\nid = \"op-1\"\nname = \"Primera\"\n");
    let addr = spawn_with_personnel(path.clone()).await;

    let (_, before) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(before[0]["name"], "Primera");

    std::fs::write(
        &path,
        "[[operators]]\nid = \"op-1\"\nname = \"Segunda\"\n[[operators]]\nid = \"op-2\"\nname = \"Tercera\"\n",
    )
    .expect("reescribir padron");
    let (_, after) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(after.as_array().expect("lista").len(), 2);
    assert_eq!(after[0]["name"], "Segunda");

    std::fs::remove_file(&path).expect("borrar padron");
    let (status, _) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(status, 503, "sin el archivo deja de servirlo");
}

/// El ejemplo versionado tiene que ser un padron valido: es lo que se copia
/// a `data/personnel.toml` al instalar.
#[tokio::test]
async fn the_versioned_example_is_a_valid_roster() {
    let example =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/personnel.example.toml");
    let addr = spawn_with_personnel(example).await;

    let (status, operators) = get_json(format!("http://{addr}/operators")).await;
    assert_eq!(status, 200, "{operators}");
    assert!(!operators.as_array().expect("lista").is_empty());

    let (status, found) = get_json(format!("http://{addr}/people?q=nunez")).await;
    assert_eq!(status, 200);
    assert_eq!(found.as_array().expect("lista").len(), 1);
}

// ---------------------------------------------------------------------------
// Clips (VORTEX-32b)
// ---------------------------------------------------------------------------

const CLIP_ID: &str = "0192f0c4-7a3b-7c2d-9e1f-0123456789ab";

/// Un "mp4" de 64 bytes distintos entre si, para que un Range se note.
fn fake_clip_bytes() -> Vec<u8> {
    (0u8..64).collect()
}

/// `<tmp>/clips` con `<id>.mp4` adentro, y `<tmp>/secreto.mp4` afuera.
fn clips_fixture(name: &str) -> (PathBuf, PathBuf) {
    let root = unique_test_dir(name);
    let clips = root.join("clips");
    std::fs::create_dir_all(&clips).expect("crear clips");
    std::fs::write(clips.join(format!("{CLIP_ID}.mp4")), fake_clip_bytes()).expect("clip");
    std::fs::write(root.join("secreto.mp4"), b"NO DEBE SALIR").expect("secreto");
    (root, clips)
}

async fn spawn_with_clips(clips: PathBuf) -> std::net::SocketAddr {
    spawn_test_server_with(|state| state.with_clips_dir(clips)).await
}

/// Un pedido HTTP/1.1 a mano, sin que el cliente normalice la ruta: reqwest
/// resuelve `..` y `%2e%2e` antes de enviarlos y el test no probaria nada.
/// Devuelve la linea de estado, los encabezados y el cuerpo.
async fn raw_request(
    addr: std::net::SocketAddr,
    method: &str,
    target: &str,
    extra: &str,
) -> (u16, String, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("conectar");
    let request =
        format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{extra}\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("enviar pedido");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("leer respuesta");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("fin de los encabezados");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("codigo de estado");
    (status, head, raw[split + 4..].to_vec())
}

#[tokio::test]
async fn get_clip_serves_the_file_as_video_mp4() {
    let (_root, clips) = clips_fixture("pulse_clip_get");
    let addr = spawn_with_clips(clips).await;

    let respuesta = reqwest::get(format!("http://{addr}/clips/{CLIP_ID}"))
        .await
        .expect("request exitoso");

    assert_eq!(respuesta.status(), 200);
    assert_eq!(respuesta.headers()["content-type"], "video/mp4");
    assert_eq!(respuesta.headers()["accept-ranges"], "bytes");
    assert_eq!(
        respuesta.bytes().await.expect("cuerpo").to_vec(),
        fake_clip_bytes()
    );
}

#[tokio::test]
async fn a_range_request_gets_206_with_the_piece_and_content_range() {
    let (_root, clips) = clips_fixture("pulse_clip_range");
    let addr = spawn_with_clips(clips).await;

    let respuesta = reqwest::Client::new()
        .get(format!("http://{addr}/clips/{CLIP_ID}"))
        .header("Range", "bytes=0-9")
        .send()
        .await
        .expect("request exitoso");

    assert_eq!(respuesta.status(), 206);
    assert_eq!(respuesta.headers()["content-range"], "bytes 0-9/64");
    assert_eq!(respuesta.headers()["content-type"], "video/mp4");
    assert_eq!(
        respuesta.bytes().await.expect("cuerpo").to_vec(),
        (0u8..10).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_range_in_the_middle_and_an_open_ended_range_work() {
    let (_root, clips) = clips_fixture("pulse_clip_range2");
    let addr = spawn_with_clips(clips).await;
    let client = reqwest::Client::new();

    let middle = client
        .get(format!("http://{addr}/clips/{CLIP_ID}"))
        .header("Range", "bytes=20-29")
        .send()
        .await
        .expect("request exitoso");
    assert_eq!(middle.status(), 206);
    assert_eq!(middle.headers()["content-range"], "bytes 20-29/64");
    assert_eq!(
        middle.bytes().await.expect("cuerpo").to_vec(),
        (20u8..30).collect::<Vec<_>>()
    );

    let tail = client
        .get(format!("http://{addr}/clips/{CLIP_ID}"))
        .header("Range", "bytes=60-")
        .send()
        .await
        .expect("request exitoso");
    assert_eq!(tail.status(), 206);
    assert_eq!(
        tail.bytes().await.expect("cuerpo").to_vec(),
        vec![60, 61, 62, 63]
    );
}

#[tokio::test]
async fn head_answers_like_get_without_a_body() {
    let (_root, clips) = clips_fixture("pulse_clip_head");
    let addr = spawn_with_clips(clips).await;

    let (status, head, body) = raw_request(addr, "HEAD", &format!("/clips/{CLIP_ID}"), "").await;

    assert_eq!(status, 200);
    let head = head.to_lowercase();
    assert!(head.contains("content-type: video/mp4"), "{head}");
    assert!(head.contains("content-length: 64"), "{head}");
    assert!(body.is_empty(), "HEAD no lleva cuerpo");
}

#[tokio::test]
async fn a_valid_id_without_a_file_is_404_with_the_json_error() {
    let (_root, clips) = clips_fixture("pulse_clip_missing");
    let addr = spawn_with_clips(clips).await;

    let (status, body) = get_json(format!("http://{addr}/clips/otro-incidente")).await;

    assert_eq!(status, 404);
    assert!(body["error"].is_string(), "{body}");
}

#[tokio::test]
async fn an_id_that_could_leave_the_directory_is_404_and_never_returns_the_planted_file() {
    // `<tmp>/secreto.mp4` existe afuera de `<tmp>/clips`: ninguna ruta lo
    // alcanza.
    let (_root, clips) = clips_fixture("pulse_clip_traversal");
    let addr = spawn_with_clips(clips).await;
    let long = "a".repeat(65);

    for target in [
        "/clips/..".to_string(),
        "/clips/../secreto".to_string(),
        "/clips/..%2Fsecreto".to_string(),
        "/clips/%2e%2e".to_string(),
        "/clips/%2e%2e%2fsecreto".to_string(),
        "/clips/a%2Fb".to_string(),
        "/clips/a%5Cb".to_string(),
        "/clips/.".to_string(),
        "/clips/".to_string(),
        "/clips".to_string(),
        format!("/clips/{long}"),
        format!("/clips/{CLIP_ID}.mp4"),
        format!("/clips/{CLIP_ID}/"),
        format!("/clips/{CLIP_ID}/x"),
    ] {
        let (status, _, body) = raw_request(addr, "GET", &target, "").await;
        assert_eq!(status, 404, "{target}");
        assert!(
            !String::from_utf8_lossy(&body).contains("NO DEBE SALIR"),
            "{target} devolvio el archivo de afuera"
        );
    }
}

#[tokio::test]
async fn clips_has_no_listing_and_only_get_and_head() {
    let (_root, clips) = clips_fixture("pulse_clip_methods");
    let addr = spawn_with_clips(clips.clone()).await;

    let (status, _, body) = raw_request(addr, "GET", "/clips/", "").await;
    assert_eq!(status, 404);
    assert!(!String::from_utf8_lossy(&body).contains(".mp4"));

    for method in ["DELETE", "PUT", "POST"] {
        let (status, _, _) = raw_request(
            addr,
            method,
            &format!("/clips/{CLIP_ID}"),
            "Content-Length: 0\r\n",
        )
        .await;
        assert_eq!(status, 405, "{method}");
    }
    assert!(clips.join(format!("{CLIP_ID}.mp4")).exists());
}

// --- La zona del incidente (VORTEX-85) --------------------------------------

/// Un servidor con una homografia que NO es la identidad (los pixeles son el
/// doble de los metros), y el estado para alimentarlo como lo hace el
/// receptor de ZeroMQ.
async fn zone_snapshot_rig() -> (std::net::SocketAddr, AppState) {
    let dir = unique_test_dir("pulse_zone_snapshot");
    let (zones, rules, cameras) = write_fixture_configs(&dir);
    let state = AppState::new(
        zones,
        rules,
        cameras,
        [[0.5, 0.0, 0.0], [0.0, 0.5, 0.0], [0.0, 0.0, 1.0]],
        "http://localhost:3001".to_string(),
    )
    .expect("estado valido");
    let app = pulse::build_router(state.clone(), &[pulse::DEFAULT_ALLOWED_ORIGIN.to_string()])
        .expect("router valido en test");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("puerto efimero");
    let addr = listener.local_addr().expect("direccion local");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, state)
}

fn deliver(state: &AppState, event: &common::messages::EvidenceEvent) {
    pulse::zmq_receiver::handle_message(
        &serde_json::to_string(event).expect("serializa"),
        &state.zones_path,
        &state.ws_tx,
        state,
    );
}

#[tokio::test]
async fn incidents_and_the_alert_carry_the_zone_snapshot_equal_to_get_zones() {
    use common::messages::{EvidenceEvent, ZoneSnapshot};
    let (addr, state) = zone_snapshot_rig().await;
    let mut rx = state.ws_tx.subscribe();

    let mut opened = incident_opened("0192f0c4-7a3b-7c2d-9e1f-0123456789ab", 1_700_000_000_000);
    opened.zone_id = 1;
    opened.zone = Some(ZoneSnapshot {
        name: "Zona Test".to_string(),
        risk: common::config::RiskLevel::Red,
        polygon: vec![(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
    });
    deliver(&state, &EvidenceEvent::IncidentOpened(opened));

    let (_, zones) = get_json(format!("http://{addr}/zones")).await;
    let live = &zones[0];
    let (status, incidents) = get_json(format!("http://{addr}/incidents")).await;
    assert_eq!(status, 200);
    let in_incidents = &incidents["incidents"][0]["zone_snapshot"];
    let alert = next_message(&mut rx, std::time::Duration::from_secs(2))
        .await
        .expect("el alert llega al WebSocket");

    for snapshot in [in_incidents, &alert["zone_snapshot"]] {
        assert_eq!(snapshot["name"], live["name"]);
        assert_eq!(snapshot["risk"], live["risk"]);
        assert_eq!(snapshot["polygon"], live["polygon"]);
        assert_eq!(sorted_keys(snapshot), vec!["name", "polygon", "risk"]);
    }
    // Con la homografia de este rig, los pixeles no son los metros.
    assert_eq!(
        in_incidents["polygon"],
        serde_json::json!([[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]])
    );
    assert_eq!(alert["zone"], "Zona Test", "el nombre del alert no cambia");
}

#[tokio::test]
async fn an_opening_without_zone_shows_a_null_snapshot_in_incidents() {
    use common::messages::EvidenceEvent;
    let (addr, state) = zone_snapshot_rig().await;

    let mut opened = incident_opened("0192f0c4-7a3b-7c2d-9e1f-0123456789ac", 1_700_000_000_000);
    opened.zone = None;
    deliver(&state, &EvidenceEvent::IncidentOpened(opened));

    let (_, incidents) = get_json(format!("http://{addr}/incidents")).await;
    let row = &incidents["incidents"][0];
    assert!(row["zone_snapshot"].is_null());
    assert!(row.get("zone_snapshot").is_some(), "la clave esta, en null");
}

// --- El barrido ------------------------------------------------------------

fn opening_now(incident_id: &str, timestamp_ms: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "alert",
        "track_id": 7,
        "zone": "Zona Test",
        "action": "emergency_stop",
        "timestamp_ms": timestamp_ms,
        "incident_id": incident_id,
    })
}

fn state_with_clips(clips: PathBuf) -> AppState {
    let dir = unique_test_dir("pulse_scan_cfg");
    let (zones, rules, cameras) = write_fixture_configs(&dir);
    AppState::new(
        zones,
        rules,
        cameras,
        identity(),
        "http://localhost:3001".to_string(),
    )
    .expect("estado valido")
    .with_clips_dir(clips)
}

async fn next_message(
    rx: &mut tokio::sync::broadcast::Receiver<String>,
    within: std::time::Duration,
) -> Option<serde_json::Value> {
    let text = tokio::time::timeout(within, rx.recv()).await.ok()?.ok()?;
    serde_json::from_str(&text).ok()
}

#[tokio::test]
async fn the_scanner_adds_clip_url_and_sends_one_clip_ready_when_the_file_appears() {
    use std::time::Duration;
    let root = unique_test_dir("pulse_scan_e2e");
    let clips = root.join("clips");
    std::fs::create_dir_all(&clips).expect("clips");
    let state = state_with_clips(clips.clone());
    let mut rx = state.ws_tx.subscribe();
    state.push_incident(opening_now(CLIP_ID, pulse::clips::now_ms()));
    let interval = Duration::from_millis(50);
    let scanner = pulse::clips::spawn_scanner_every(state.clone(), interval);

    // Sin archivo no pasa nada, por varios barridos.
    assert!(next_message(&mut rx, interval * 6).await.is_none());
    assert!(state.recent_incidents(10)[0].get("clip_url").is_none());

    std::fs::write(clips.join(format!("{CLIP_ID}.mp4")), fake_clip_bytes()).expect("clip");

    // Llega un clip_ready, y a lo sumo en 2 barridos (con holgura de CI).
    let ready = next_message(&mut rx, interval * 8)
        .await
        .expect("clip_ready");
    assert_eq!(
        ready,
        serde_json::json!({
            "type": "clip_ready",
            "incident_id": CLIP_ID,
            "clip_url": format!("/clips/{CLIP_ID}"),
        })
    );
    assert_eq!(
        state.recent_incidents(10)[0]["clip_url"],
        format!("/clips/{CLIP_ID}")
    );

    // En los barridos siguientes no llega otro.
    assert!(
        next_message(&mut rx, interval * 10).await.is_none(),
        "clip_ready se avisa una sola vez"
    );
    scanner.abort();
}

#[tokio::test]
async fn incidents_shows_the_clip_url_once_the_scanner_found_the_file() {
    let (_root, clips) = clips_fixture("pulse_scan_incidents");
    let state = state_with_clips(clips);
    state.push_incident(opening_now(CLIP_ID, pulse::clips::now_ms()));
    let marked = pulse::clips::scan_once(&state, pulse::clips::now_ms()).await;
    assert_eq!(marked, vec![CLIP_ID.to_string()]);

    let app = pulse::build_router(state, &[pulse::DEFAULT_ALLOWED_ORIGIN.to_string()])
        .expect("router valido");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (status, body) = get_json(format!("http://{addr}/incidents")).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["incidents"][0]["clip_url"],
        format!("/clips/{CLIP_ID}")
    );
}

#[tokio::test]
async fn an_opening_older_than_10_minutes_gets_no_clip_url_even_if_the_file_exists() {
    let (_root, clips) = clips_fixture("pulse_scan_old");
    let state = state_with_clips(clips);
    let mut rx = state.ws_tx.subscribe();
    let now = pulse::clips::now_ms();
    state.push_incident(opening_now(CLIP_ID, now - 600_001));

    let marked = pulse::clips::scan_once(&state, now).await;

    assert!(marked.is_empty());
    assert!(state.recent_incidents(10)[0].get("clip_url").is_none());
    assert!(rx.try_recv().is_err(), "no se avisa");
}

#[tokio::test]
async fn a_directory_or_a_symlink_named_like_a_clip_does_not_count_as_one() {
    let root = unique_test_dir("pulse_scan_nonfile");
    let clips = root.join("clips");
    std::fs::create_dir_all(clips.join(format!("{CLIP_ID}.mp4"))).expect("directorio");
    let other = "0192f0c4-7a3b-7c2d-9e1f-0123456789ac";
    std::fs::write(root.join("secreto.mp4"), b"x").expect("secreto");
    std::os::unix::fs::symlink(root.join("secreto.mp4"), clips.join(format!("{other}.mp4")))
        .expect("symlink");
    let state = state_with_clips(clips);
    let now = pulse::clips::now_ms();
    state.push_incident(opening_now(CLIP_ID, now));
    state.push_incident(opening_now(other, now));

    assert!(pulse::clips::scan_once(&state, now).await.is_empty());
}

// ─── La atencion de los incidentes (VORTEX-34) ──────────────────────────

use blackbox::db::IncidentDb;
use common::messages::{AttentionSigned, IncidentOpened};

const ATTENTION_INCIDENT: &str = "0192f0c4-7a3b-7c2d-9e1f-0123456789ab";

const MSG_NOT_FOUND: &str = r#"{"error":"incidente no encontrado"}"#;
const MSG_BAD_BODY: &str = r#"{"error":"el cuerpo tiene que ser un objeto JSON con operator_id (texto) y, opcionales, person_id y note (texto o null), sin otras claves"}"#;
const MSG_EMPTY_ID: &str =
    r#"{"error":"operator_id y person_id no pueden ser texto vacio (sin persona va null)"}"#;
const MSG_BAD_NOTE: &str =
    r#"{"error":"la nota tiene mas de 500 caracteres o un caracter de control"}"#;
const MSG_ROSTER_UNAVAILABLE: &str =
    r#"{"error":"el padron no esta disponible; el motivo esta en el registro de PULSE"}"#;
const MSG_UNKNOWN_OPERATOR: &str = r#"{"error":"el operador no esta en el padron"}"#;
const MSG_UNKNOWN_PERSON: &str = r#"{"error":"la persona no esta en el padron"}"#;
const MSG_ATTENDED: &str = r#"{"error":"el incidente ya tiene una atencion"}"#;
const MSG_DB_UNAVAILABLE: &str = r#"{"error":"la base de evidencia no esta disponible; el motivo esta en el registro de PULSE"}"#;
const MSG_QUEUE: &str =
    r#"{"error":"no se pudo enviar la atencion a BLACKBOX; reintentar en un momento"}"#;

/// Todo lo que un test de atencion necesita: el servidor, su estado (para
/// cargar el buffer y mirar el canal) y el receptor del canal hacia BLACKBOX.
struct AttentionRig {
    addr: std::net::SocketAddr,
    state: AppState,
    queue: std::sync::mpsc::Receiver<String>,
    db_path: PathBuf,
}

impl AttentionRig {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

/// Base de BLACKBOX de test, armada con el mismo codigo que la escribe.
fn evidence_db(name: &str) -> (IncidentDb, PathBuf) {
    let path = unique_test_dir(name).join("incidents.db");
    (IncidentDb::open(&path).expect("crear base"), path)
}

fn incident_opened(incident_id: &str, timestamp_ms: u64) -> IncidentOpened {
    IncidentOpened {
        incident_id: incident_id.to_string(),
        track_id: 7,
        zone_id: 3,
        camera_id: "cam_industrial_01".to_string(),
        class: "no_helmet".to_string(),
        rule: "no_helmet_red_emergency".to_string(),
        command: "emergency_stop".to_string(),
        timestamp_ms,
        zone: None,
        violations: Vec::new(),
    }
}

fn signed(incident_id: &str, operator: &str, person: Option<&str>, at: u64) -> AttentionSigned {
    AttentionSigned {
        incident_id: incident_id.to_string(),
        operator_id: operator.to_string(),
        person_id: person.map(str::to_string),
        note: Some("nota".to_string()),
        timestamp_ms: at,
    }
}

async fn attention_rig(
    roster: Option<&str>,
    db_path: PathBuf,
    queue_capacity: usize,
) -> AttentionRig {
    let roster_path = match roster {
        Some(contents) => personnel_file(contents),
        None => unique_test_dir("pulse_api_sin_padron").join("no-existe.toml"),
    };
    let (tx, queue) = std::sync::mpsc::sync_channel(queue_capacity);
    let state_cell = std::sync::Mutex::new(None);
    let path_for_state = db_path.clone();
    let addr = spawn_test_server_with(|state| {
        let state = state
            .with_personnel_path(roster_path)
            .with_evidence_db_path(path_for_state)
            .with_attention_sender(tx);
        *state_cell.lock().expect("celda") = Some(state.clone());
        state
    })
    .await;
    let state = state_cell
        .into_inner()
        .expect("celda")
        .expect("estado guardado");
    AttentionRig {
        addr,
        state,
        queue,
        db_path,
    }
}

/// Un rig con padron valido, buffer con `ATTENTION_INCIDENT` y una base que
/// aun no existe.
async fn default_rig() -> AttentionRig {
    let rig = attention_rig(
        Some(ROSTER),
        unique_test_dir("pulse_api_sin_base").join("incidents.db"),
        64,
    )
    .await;
    rig.state
        .push_incident(opening_now(ATTENTION_INCIDENT, pulse::clips::now_ms()));
    rig
}

async fn post_raw(url: String, body: Vec<u8>) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("request exitoso");
    let status = response.status().as_u16();
    (status, response.text().await.expect("cuerpo"))
}

async fn post_attention(rig: &AttentionRig, incident_id: &str, body: &str) -> (u16, String) {
    post_raw(
        rig.url(&format!("/incidents/{incident_id}/attention")),
        body.as_bytes().to_vec(),
    )
    .await
}

fn buffer_has_attention(state: &AppState) -> bool {
    state
        .recent_incidents(usize::MAX)
        .iter()
        .any(|i| i.get("attention").is_some())
}

/// Una fila de la tabla de validacion: cada una con su codigo y su cuerpo
/// exactos, y sin dejar marca en el buffer ni mensaje en el canal.
#[tokio::test]
async fn every_validation_row_answers_its_exact_code_and_body_and_leaves_no_trace() {
    let long_note = "x".repeat(501);
    let long_note_body = format!(r#"{{"operator_id":"op-01","note":"{long_note}"}}"#);
    let cases: Vec<(&str, String, String, u16, &str)> = vec![
        // (descripcion, incident_id, cuerpo, codigo, cuerpo esperado)
        (
            "id con punto",
            "a.b".into(),
            r#"{"operator_id":"op-01"}"#.into(),
            404,
            MSG_NOT_FOUND,
        ),
        (
            "id de 65",
            "a".repeat(65),
            r#"{"operator_id":"op-01"}"#.into(),
            404,
            MSG_NOT_FOUND,
        ),
        (
            "id invalido gana al cuerpo roto",
            "a.b".into(),
            "no es json".into(),
            404,
            MSG_NOT_FOUND,
        ),
        (
            "no es JSON",
            ATTENTION_INCIDENT.into(),
            "no es json".into(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "cuerpo vacio",
            ATTENTION_INCIDENT.into(),
            String::new(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "no es un objeto",
            ATTENTION_INCIDENT.into(),
            r#"["op-01"]"#.into(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "clave de mas",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-01","extra":1}"#.into(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "tipo equivocado",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":7}"#.into(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "persona de otro tipo",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-01","person_id":5}"#.into(),
            400,
            MSG_BAD_BODY,
        ),
        (
            "operator_id vacio",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":""}"#.into(),
            400,
            MSG_EMPTY_ID,
        ),
        (
            "person_id vacio",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-01","person_id":""}"#.into(),
            400,
            MSG_EMPTY_ID,
        ),
        (
            "nota de 501",
            ATTENTION_INCIDENT.into(),
            long_note_body,
            400,
            MSG_BAD_NOTE,
        ),
        (
            "nota con tabulacion",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-01","note":"a\tb"}"#.into(),
            400,
            MSG_BAD_NOTE,
        ),
        (
            "operador desconocido",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-99"}"#.into(),
            422,
            MSG_UNKNOWN_OPERATOR,
        ),
        (
            "persona desconocida",
            ATTENTION_INCIDENT.into(),
            r#"{"operator_id":"op-01","person_id":"p-99"}"#.into(),
            422,
            MSG_UNKNOWN_PERSON,
        ),
        (
            "sin base ni buffer",
            "otro-incidente".into(),
            r#"{"operator_id":"op-01"}"#.into(),
            503,
            MSG_DB_UNAVAILABLE,
        ),
    ];

    for (what, incident_id, body, status, expected) in cases {
        let rig = default_rig().await;
        let (got_status, got_body) = post_attention(&rig, &incident_id, &body).await;
        assert_eq!(
            (got_status, got_body.as_str()),
            (status, expected),
            "{what}"
        );
        assert!(
            !buffer_has_attention(&rig.state),
            "{what}: marca en el buffer"
        );
        assert!(rig.queue.try_recv().is_err(), "{what}: mensaje en el canal");
        assert!(!rig.db_path.exists(), "{what}: PULSE creo la base");
    }
}

#[tokio::test]
async fn an_unavailable_roster_is_503_and_marks_nothing() {
    let no_operators = "[[people]]\nid = \"p-01\"\nname = \"Persona\"\n";
    let no_people = "[[operators]]\nid = \"op-01\"\nname = \"Operadora\"\n";
    for (what, roster, body) in [
        ("sin archivo", None, r#"{"operator_id":"op-01"}"#),
        (
            "archivo invalido",
            Some("esto no es toml ["),
            r#"{"operator_id":"op-01"}"#,
        ),
        (
            "sin operadores",
            Some(no_operators),
            r#"{"operator_id":"op-01"}"#,
        ),
        (
            "sin personas y con person_id",
            Some(no_people),
            r#"{"operator_id":"op-01","person_id":"p-01"}"#,
        ),
    ] {
        let rig = attention_rig(
            roster,
            unique_test_dir("pulse_api_sin_base").join("incidents.db"),
            64,
        )
        .await;
        rig.state
            .push_incident(opening_now(ATTENTION_INCIDENT, pulse::clips::now_ms()));

        let (status, text) = post_attention(&rig, ATTENTION_INCIDENT, body).await;

        assert_eq!(
            (status, text.as_str()),
            (503, MSG_ROSTER_UNAVAILABLE),
            "{what}"
        );
        assert!(!buffer_has_attention(&rig.state), "{what}");
        assert!(rig.queue.try_recv().is_err(), "{what}");
    }
}

/// POST con un Content-Type dado (o ninguno) y un Origin de otra pagina.
async fn post_with_content_type(rig: &AttentionRig, content_type: Option<&str>) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(rig.url(&format!("/incidents/{ATTENTION_INCIDENT}/attention")))
        .header("origin", "https://evil.example")
        .body(r#"{"operator_id":"op-01","person_id":"p-01","note":"CSRF_MARCA"}"#);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let response = request.send().await.expect("request exitoso");
    let status = response.status().as_u16();
    (status, response.text().await.expect("cuerpo"))
}

#[tokio::test]
async fn a_post_that_is_not_declared_json_is_415_and_changes_nothing() {
    let rig = default_rig().await;
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        Some("multipart/form-data; boundary=x"),
        Some("application/jsonx"),
        Some("text/json"),
        Some("json"),
    ] {
        let (status, text) = post_with_content_type(&rig, content_type).await;
        assert_eq!(status, 415, "{content_type:?}: {text}");
        assert!(!text.contains("CSRF_MARCA"), "{text}");
    }
    assert!(!buffer_has_attention(&rig.state), "el buffer no se marco");
    assert!(rig.queue.try_recv().is_err(), "no se envio nada a BLACKBOX");
    // Y el pedido legitimo sigue siendo el primero.
    let (status, text) = post_attention(
        &rig,
        ATTENTION_INCIDENT,
        r#"{"operator_id":"op-01","person_id":"p-01"}"#,
    )
    .await;
    assert_eq!(status, 202, "{text}");
}

#[tokio::test]
async fn a_post_with_a_json_content_type_variant_is_accepted() {
    for content_type in [
        "application/json",
        "Application/JSON",
        "application/json; charset=utf-8",
        "application/vnd.api+json",
    ] {
        let rig = default_rig().await;
        let (status, text) = post_with_content_type(&rig, Some(content_type)).await;
        assert_eq!(status, 202, "{content_type}: {text}");
    }
}

#[tokio::test]
async fn a_valid_post_is_202_with_the_signed_message_and_shows_in_incidents() {
    let rig = default_rig().await;
    let mut ws = rig.state.ws_tx.subscribe();
    let before = pulse::clips::now_ms();

    let (status, text) = post_attention(
        &rig,
        ATTENTION_INCIDENT,
        r#"{"operator_id":"op-01","person_id":"p-01","note":"Se le entrego casco"}"#,
    )
    .await;

    assert_eq!(status, 202, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(
        sorted_keys(&body),
        [
            "incident_id",
            "note",
            "operator_id",
            "person_id",
            "timestamp_ms",
            "type"
        ]
    );
    assert_eq!(body["type"], "attention_signed");
    assert_eq!(body["incident_id"], ATTENTION_INCIDENT);
    assert_eq!(body["operator_id"], "op-01");
    assert_eq!(body["person_id"], "p-01");
    assert_eq!(body["note"], "Se le entrego casco");
    assert!(body["timestamp_ms"].as_u64().expect("hora") >= before);

    // Lo mismo sale por el canal hacia BLACKBOX y por el WebSocket.
    let queued = rig.queue.try_recv().expect("un mensaje en el canal");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&queued).expect("JSON"),
        body
    );
    assert!(rig.queue.try_recv().is_err(), "uno solo");
    let on_ws = next_message(&mut ws, std::time::Duration::from_secs(2))
        .await
        .expect("mensaje por el WebSocket");
    assert_eq!(on_ws, body);

    let (_, incidents) = get_json(rig.url("/incidents")).await;
    let attention = &incidents["incidents"][0]["attention"];
    assert_eq!(
        sorted_keys(attention),
        ["note", "operator_id", "person_id", "timestamp_ms"]
    );
    assert_eq!(attention["operator_id"], "op-01");
    assert_eq!(attention["person_id"], "p-01");
    assert_eq!(attention["note"], "Se le entrego casco");
    assert_eq!(attention["timestamp_ms"], body["timestamp_ms"]);
}

#[tokio::test]
async fn an_attention_without_person_and_with_a_blank_note_signs_nulls() {
    let rig = default_rig().await;

    let (status, text) = post_attention(
        &rig,
        ATTENTION_INCIDENT,
        r#"{"operator_id":"op-02","note":"  \n "}"#,
    )
    .await;

    assert_eq!(status, 202, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(body["person_id"], serde_json::Value::Null);
    assert_eq!(body["note"], serde_json::Value::Null);
    let queued = rig.queue.try_recv().expect("mensaje");
    assert!(
        queued.contains(r#""person_id":null,"note":null"#),
        "{queued}"
    );
}

#[tokio::test]
async fn a_second_post_of_the_same_incident_is_409_and_sends_nothing() {
    let rig = default_rig().await;
    let first = post_attention(&rig, ATTENTION_INCIDENT, r#"{"operator_id":"op-01"}"#).await;
    assert_eq!(first.0, 202);
    rig.queue.try_recv().expect("el primero");

    let (status, text) = post_attention(
        &rig,
        ATTENTION_INCIDENT,
        r#"{"operator_id":"op-02","note":"otra"}"#,
    )
    .await;

    assert_eq!((status, text.as_str()), (409, MSG_ATTENDED));
    assert!(rig.queue.try_recv().is_err());
    let incidents = rig.state.recent_incidents(1);
    assert_eq!(
        incidents[0]["attention"]["operator_id"], "op-01",
        "vale la primera"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_simultaneous_posts_of_the_same_incident_give_one_202_and_one_409() {
    // Se repite con incidentes distintos: una sola vez podria salir bien por
    // suerte de planificacion.
    for round in 0..25 {
        let rig = default_rig().await;
        let incident_id = format!("carrera-{round}");
        rig.state
            .push_incident(opening_now(&incident_id, pulse::clips::now_ms()));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

        let post = |operator: &'static str| {
            let url = rig.url(&format!("/incidents/{incident_id}/attention"));
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                post_raw(
                    url,
                    format!(r#"{{"operator_id":"{operator}"}}"#).into_bytes(),
                )
                .await
                .0
            })
        };
        let (a, b) = (post("op-01"), post("op-02"));
        let mut statuses = vec![a.await.expect("tarea"), b.await.expect("tarea")];
        statuses.sort_unstable();

        assert_eq!(statuses, vec![202, 409], "ronda {round}");
        assert_eq!(
            rig.queue.try_iter().count(),
            1,
            "ronda {round}: un solo mensaje"
        );
    }
}

#[tokio::test]
async fn with_a_full_queue_the_answer_is_503_and_the_incident_stays_unattended() {
    // Capacidad 1, ocupada: nadie la consume.
    let rig = attention_rig(
        Some(ROSTER),
        unique_test_dir("pulse_api_sin_base").join("incidents.db"),
        1,
    )
    .await;
    rig.state
        .push_incident(opening_now(ATTENTION_INCIDENT, pulse::clips::now_ms()));
    rig.state
        .enqueue_for_blackbox("relleno".to_string())
        .expect("llenar la cola");

    let (status, text) =
        post_attention(&rig, ATTENTION_INCIDENT, r#"{"operator_id":"op-01"}"#).await;

    assert_eq!((status, text.as_str()), (503, MSG_QUEUE));
    assert!(!buffer_has_attention(&rig.state), "la marca se deshace");

    // Cuando la cola se libera, se puede atender.
    rig.queue.try_recv().expect("vaciar");
    let (status, _) = post_attention(&rig, ATTENTION_INCIDENT, r#"{"operator_id":"op-01"}"#).await;
    assert_eq!(status, 202);
}

#[tokio::test]
async fn with_the_sender_thread_gone_the_answer_is_503_and_the_incident_stays_unattended() {
    let rig = default_rig().await;
    let AttentionRig {
        addr,
        state,
        queue,
        db_path,
    } = rig;
    drop(queue);
    let rig = AttentionRig {
        addr,
        state,
        queue: std::sync::mpsc::sync_channel(1).1,
        db_path,
    };

    let (status, text) =
        post_attention(&rig, ATTENTION_INCIDENT, r#"{"operator_id":"op-01"}"#).await;

    assert_eq!((status, text.as_str()), (503, MSG_QUEUE));
    assert!(!buffer_has_attention(&rig.state));
}

#[tokio::test]
async fn without_a_sender_at_all_the_answer_is_503() {
    let dir = unique_test_dir("pulse_api_sin_emisor");
    let (zones, rules, cameras) = write_fixture_configs(&dir);
    let state = AppState::new(
        zones,
        rules,
        cameras,
        identity(),
        "http://localhost:3001".into(),
    )
    .expect("estado")
    .with_personnel_path(personnel_file(ROSTER));
    state.push_incident(opening_now(ATTENTION_INCIDENT, pulse::clips::now_ms()));
    let app = pulse::build_router(state.clone(), &[]).expect("router");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (status, text) = post_raw(
        format!("http://{addr}/incidents/{ATTENTION_INCIDENT}/attention"),
        br#"{"operator_id":"op-01"}"#.to_vec(),
    )
    .await;

    assert_eq!((status, text.as_str()), (503, MSG_QUEUE));
    assert!(!buffer_has_attention(&state));
}

#[tokio::test]
async fn an_incident_outside_the_buffer_is_looked_up_in_the_database() {
    let (db, db_path) = evidence_db("pulse_api_base");
    db.record_opened(&incident_opened("en-la-base", 1_000))
        .expect("abrir");
    db.record_opened(&incident_opened("ya-atendido", 2_000))
        .expect("abrir");
    db.record_attention(&signed("ya-atendido", "op-01", None, 3_000))
        .expect("atencion");
    db.record_attention(&signed("solo-atencion", "op-01", None, 4_000))
        .expect("atencion");
    let rig = attention_rig(Some(ROSTER), db_path, 64).await;
    let body = r#"{"operator_id":"op-01","person_id":"p-01"}"#;

    let (status, text) = post_attention(&rig, "en-la-base", body).await;
    assert_eq!(status, 202, "{text}");
    assert!(rig.queue.try_recv().is_ok());
    assert!(
        !buffer_has_attention(&rig.state),
        "no esta en el buffer: no se marca"
    );

    for already in ["ya-atendido", "solo-atencion"] {
        let (status, text) = post_attention(&rig, already, body).await;
        assert_eq!((status, text.as_str()), (409, MSG_ATTENDED), "{already}");
    }
    let (status, text) = post_attention(&rig, "no-existe", body).await;
    assert_eq!((status, text.as_str()), (404, MSG_NOT_FOUND));
    assert!(rig.queue.try_recv().is_err(), "solo la primera salio");
}

#[tokio::test]
async fn a_database_of_another_version_or_that_is_not_sqlite_is_503_for_an_unbuffered_incident() {
    let dir = unique_test_dir("pulse_api_base_ajena");
    let other_version = dir.join("version2.db");
    rusqlite::Connection::open(&other_version)
        .expect("crear")
        .pragma_update(None, "user_version", 2)
        .expect("version");
    let not_sqlite = dir.join("texto.db");
    std::fs::write(&not_sqlite, "esto no es SQLite\n".repeat(100)).expect("escribir");

    for path in [other_version, not_sqlite] {
        let rig = attention_rig(Some(ROSTER), path, 64).await;
        let (status, text) = post_attention(&rig, "otro", r#"{"operator_id":"op-01"}"#).await;
        assert_eq!((status, text.as_str()), (503, MSG_DB_UNAVAILABLE));
        assert!(rig.queue.try_recv().is_err());
    }
}

// --- Ni un valor recibido en una respuesta de error ni en un log ----------

/// Captura **todo** lo que este binario de tests escribe con `tracing`, a nivel
/// `debug`, con un subscriber global. Uno por hilo (`set_default`) no sirve
/// aca: los tests corren en paralelo y el `tracing` de otro hilo, sin
/// subscriber, deja callsites en "sin interes" y el log sale vacio.
///
/// Se instala la primera vez que se levanta un servidor de test, asi que cubre
/// todos los tests. Ninguno otro usa las marcas `*_MARCA`.
fn captured_logs() -> &'static std::sync::Mutex<Vec<u8>> {
    use std::sync::{Arc, Mutex, OnceLock};

    #[derive(Clone)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buffer").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;
        fn make_writer(&'a self) -> Buffer {
            self.clone()
        }
    }

    static CAPTURED: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    CAPTURED.get_or_init(|| {
        let shared = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Buffer(shared.clone()))
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        // Si otro subscriber global ya estaba, el test de abajo lo avisa: sin
        // avisos de PULSE en el buffer, no da por buena la comprobacion.
        let _ = tracing::subscriber::set_global_default(subscriber);
        shared
    })
}

fn logs_text() -> String {
    String::from_utf8(captured_logs().lock().expect("buffer").clone()).expect("UTF-8")
}

#[tokio::test]
async fn no_error_body_and_no_log_line_contains_a_received_value() {
    const MARKS: [&str; 6] = [
        "OP_MARCA",
        "PERSONA_MARCA",
        "NOTA_MARCA",
        "INCIDENTE_MARCA",
        "CLAVE_MARCA",
        "TIPO_MARCA",
    ];
    let (_, unreachable_db) = evidence_db("pulse_api_marcas");
    let rig = attention_rig(Some(ROSTER), unreachable_db.with_file_name("falta.db"), 64).await;
    rig.state
        .push_incident(opening_now(ATTENTION_INCIDENT, pulse::clips::now_ms()));

    let long_note = format!("NOTA_MARCA{}", "x".repeat(600));
    let bodies = [
        r#"{"operator_id":"OP_MARCA","person_id":"PERSONA_MARCA","note":"NOTA_MARCA"}"#.to_string(),
        r#"{"operator_id":"op-01","person_id":"PERSONA_MARCA","note":"NOTA_MARCA"}"#.to_string(),
        r#"{"operator_id":"OP_MARCA","CLAVE_MARCA":"NOTA_MARCA"}"#.to_string(),
        r#"{"operator_id":{"x":"TIPO_MARCA"},"note":"NOTA_MARCA"}"#.to_string(),
        r#"{"operator_id":"op-01","person_id":["TIPO_MARCA"]}"#.to_string(),
        r#"{"operator_id":"op-01","note":7,"person_id":"PERSONA_MARCA","extra":"TIPO_MARCA"}"#
            .to_string(),
        r#"{"operator_id":"","person_id":"PERSONA_MARCA","note":"NOTA_MARCA"}"#.to_string(),
        format!(r#"{{"operator_id":"op-01","note":"{long_note}"}}"#),
        "TIPO_MARCA no es json".to_string(),
        r#"{"operator_id":"OP_MARCA","note":"NOTA_MARCA""#.to_string(),
    ];
    let mut bodies_seen = String::new();
    for body in &bodies {
        for incident_id in [ATTENTION_INCIDENT, "INCIDENTE_MARCA", "INCIDENTE_MARCA.x"] {
            let (_, text) = post_attention(&rig, incident_id, body).await;
            bodies_seen.push_str(&text);
        }
    }
    // Casos que llegan a la base y al padron: tambien con valores marcados.
    for body in [
        r#"{"operator_id":"op-01","person_id":"PERSONA_MARCA","note":"NOTA_MARCA"}"#,
        r#"{"operator_id":"op-01","note":"NOTA_MARCA"}"#,
    ] {
        let (_, text) = post_attention(&rig, "INCIDENTE_MARCA", body).await;
        bodies_seen.push_str(&text);
    }
    let roster_less = attention_rig(None, rig.db_path.clone(), 64).await;
    let (_, text) = post_attention(
        &roster_less,
        "INCIDENTE_MARCA",
        r#"{"operator_id":"OP_MARCA","person_id":"PERSONA_MARCA","note":"NOTA_MARCA"}"#,
    )
    .await;
    bodies_seen.push_str(&text);
    // La cola llena, con una atencion valida.
    let full = attention_rig(Some(ROSTER), rig.db_path.clone(), 1).await;
    full.state
        .push_incident(opening_now("INCIDENTE_MARCA", pulse::clips::now_ms()));
    full.state
        .enqueue_for_blackbox("relleno".into())
        .expect("llenar");
    let (_, text) = post_attention(
        &full,
        "INCIDENTE_MARCA",
        r#"{"operator_id":"op-01","note":"NOTA_MARCA"}"#,
    )
    .await;
    bodies_seen.push_str(&text);
    // Y el historial con una persona marcada.
    let (_, history) = get_json(rig.url("/people/PERSONA_MARCA/incidents")).await;
    bodies_seen.push_str(&history.to_string());

    let captured = logs_text();
    assert!(
        captured.contains("padron no disponible") && captured.contains("atencion no enviada"),
        "el test tiene que producir avisos de PULSE para que la comprobacion valga:\n{captured}"
    );
    for mark in MARKS {
        assert!(
            !bodies_seen.contains(mark),
            "{mark} en una respuesta:\n{bodies_seen}"
        );
        assert!(!captured.contains(mark), "{mark} en el log:\n{captured}");
    }
}

// --- GET /people/:id/incidents --------------------------------------------

async fn history_rig(db_path: PathBuf) -> AttentionRig {
    attention_rig(Some(ROSTER), db_path, 64).await
}

#[tokio::test]
async fn the_history_of_a_person_comes_newest_first_with_the_incident_and_the_operator_name() {
    let (db, db_path) = evidence_db("pulse_api_historial");
    db.record_opened(&incident_opened("inc-viejo", 1_000))
        .expect("abrir");
    db.record_opened(&incident_opened("inc-nuevo", 2_000))
        .expect("abrir");
    db.record_attention(&signed("inc-viejo", "op-01", Some("p-01"), 10_000))
        .expect("a");
    db.record_attention(&AttentionSigned {
        note: None,
        ..signed("inc-nuevo", "op-02", Some("p-01"), 20_000)
    })
    .expect("a");
    // De otra persona y sin persona: no salen.
    db.record_opened(&incident_opened("inc-otro", 3_000))
        .expect("abrir");
    db.record_attention(&signed("inc-otro", "op-01", Some("p-02"), 30_000))
        .expect("a");
    db.record_attention(&signed("inc-sin", "op-01", None, 40_000))
        .expect("a");
    let rig = history_rig(db_path).await;

    let (status, body) = get_json(rig.url("/people/p-01/incidents")).await;

    assert_eq!(status, 200);
    let list = body.as_array().expect("lista");
    assert_eq!(list.len(), 2);
    assert_eq!(
        sorted_keys(&list[0]),
        [
            "camera_id",
            "class",
            "handled_at_ms",
            "handled_by",
            "handled_by_id",
            "incident_id",
            "note",
            "rule",
            "timestamp_ms",
            "zone"
        ]
    );
    assert_eq!(
        list[0],
        serde_json::json!({
            "incident_id": "inc-nuevo",
            "timestamp_ms": 2_000,
            "camera_id": "cam_industrial_01",
            "zone": 3,
            "class": "no_helmet",
            "rule": "no_helmet_red_emergency",
            "handled_by": "Operador Dos",
            "handled_by_id": "op-02",
            "handled_at_ms": 20_000,
            "note": null,
        })
    );
    assert_eq!(list[1]["incident_id"], "inc-viejo");
    assert_eq!(list[1]["handled_by"], "Operadora Uno");
    assert_eq!(list[1]["note"], "nota");
}

#[tokio::test]
async fn the_history_is_capped_at_200_and_keeps_the_newest() {
    let (db, db_path) = evidence_db("pulse_api_tope");
    for n in 0..205u64 {
        db.record_attention(&signed(
            &format!("inc-{n:03}"),
            "op-01",
            Some("p-01"),
            1_000 + n,
        ))
        .expect("atencion");
    }
    let rig = history_rig(db_path).await;

    let (_, body) = get_json(rig.url("/people/p-01/incidents")).await;

    let list = body.as_array().expect("lista");
    assert_eq!(list.len(), 200);
    assert_eq!(list[0]["incident_id"], "inc-204");
    assert_eq!(
        list[199]["incident_id"], "inc-005",
        "las 5 mas viejas quedan fuera"
    );
}

#[tokio::test]
async fn an_attention_of_an_incident_the_database_lacks_has_nulls_from_the_join() {
    let (db, db_path) = evidence_db("pulse_api_join");
    db.record_attention(&signed("inc-sin-fila", "op-01", Some("p-01"), 5_000))
        .expect("a");
    let rig = history_rig(db_path).await;

    let (_, body) = get_json(rig.url("/people/p-01/incidents")).await;

    let row = &body[0];
    assert_eq!(row["incident_id"], "inc-sin-fila");
    for key in ["timestamp_ms", "camera_id", "zone", "class", "rule"] {
        assert_eq!(row[key], serde_json::Value::Null, "{key}");
    }
    assert_eq!(row["handled_at_ms"], 5_000);
}

#[tokio::test]
async fn the_operator_falls_back_to_its_id_when_the_roster_lacks_it_or_is_gone() {
    let (db, db_path) = evidence_db("pulse_api_respaldo");
    db.record_attention(&signed("inc-a", "op-que-salio", Some("p-01"), 5_000))
        .expect("a");

    let rig = history_rig(db_path.clone()).await;
    let (status, body) = get_json(rig.url("/people/p-01/incidents")).await;
    assert_eq!(status, 200);
    assert_eq!(body[0]["handled_by"], "op-que-salio");
    assert_eq!(body[0]["handled_by_id"], "op-que-salio");

    // Sin padron no se sabe si la persona existe: se consulta igual y el
    // nombre es el id.
    let no_roster = attention_rig(None, db_path, 64).await;
    let (status, body) = get_json(no_roster.url("/people/p-01/incidents")).await;
    assert_eq!(status, 200);
    assert_eq!(body[0]["handled_by"], "op-que-salio");
}

#[tokio::test]
async fn an_id_that_is_not_in_the_roster_or_is_too_long_gives_an_empty_list() {
    let (db, db_path) = evidence_db("pulse_api_desconocido");
    db.record_attention(&signed("inc-a", "op-01", Some("p-que-salio"), 5_000))
        .expect("a");
    let rig = history_rig(db_path).await;

    let long = "a".repeat(65);
    for id in ["p-que-salio", "p-99", long.as_str()] {
        let (status, body) = get_json(rig.url(&format!("/people/{id}/incidents"))).await;
        assert_eq!((status, body), (200, serde_json::json!([])), "{id}");
    }

    // Un id largo ni siquiera consulta la base: responde igual sin ella.
    let no_db = history_rig(unique_test_dir("pulse_api_sin_base").join("incidents.db")).await;
    let (status, body) = get_json(no_db.url(&format!("/people/{long}/incidents"))).await;
    assert_eq!((status, body), (200, serde_json::json!([])));
}

#[tokio::test]
async fn the_history_without_a_usable_database_is_503_with_a_fixed_text() {
    let missing = history_rig(unique_test_dir("pulse_api_sin_base").join("incidents.db")).await;
    let (status, body) = get_json(missing.url("/people/p-01/incidents")).await;
    assert_eq!(status, 503);
    assert_eq!(body.to_string(), MSG_DB_UNAVAILABLE);

    let dir = unique_test_dir("pulse_api_base_v2");
    let old = dir.join("incidents.db");
    rusqlite::Connection::open(&old)
        .expect("crear")
        .pragma_update(None, "user_version", 2)
        .expect("version");
    let rig = history_rig(old).await;
    let (status, body) = get_json(rig.url("/people/p-01/incidents")).await;
    assert_eq!(status, 503);
    assert_eq!(body.to_string(), MSG_DB_UNAVAILABLE);
}

#[tokio::test]
async fn a_database_with_the_right_tables_but_another_version_is_not_read() {
    // Las tablas estan: solo la version dice que no es de este PULSE. Sin la
    // comprobacion, la consulta funcionaria y PULSE leeria un esquema ajeno.
    for version in [2, 4] {
        let (db, db_path) = evidence_db("pulse_api_otra_version");
        db.record_attention(&signed("inc-a", "op-01", Some("p-01"), 5_000))
            .expect("a");
        rusqlite::Connection::open(&db_path)
            .expect("otra conexion")
            .pragma_update(None, "user_version", version)
            .expect("version");
        let rig = history_rig(db_path).await;

        let (status, body) = get_json(rig.url("/people/p-01/incidents")).await;
        let (post, _) = post_attention(&rig, "inc-b", r#"{"operator_id":"op-01"}"#).await;

        assert_eq!((status, post), (503, 503), "version {version}");
        assert_eq!(body.to_string(), MSG_DB_UNAVAILABLE);
    }
}

// --- PULSE nunca escribe la base ------------------------------------------

/// Version, filas y bytes del archivo principal.
fn database_snapshot(path: &std::path::Path) -> (i64, Vec<String>, Vec<u8>) {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("abrir para leer");
    let version = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .expect("version");
    let mut rows = Vec::new();
    for sql in [
        "SELECT incident_id || '|' || opened_at_ms FROM incidents ORDER BY 1",
        "SELECT incident_id || '|' || operator_id || '|' || ifnull(person_id, '') || '|' || ifnull(note, '') FROM attentions ORDER BY 1",
        "SELECT incident_id FROM clips ORDER BY 1",
    ] {
        let mut stmt = conn.prepare(sql).expect("preparar");
        let found: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .expect("consultar")
            .collect::<rusqlite::Result<_>>()
            .expect("filas");
        rows.extend(found);
    }
    (version, rows, std::fs::read(path).expect("bytes"))
}

#[tokio::test]
async fn pulse_reads_the_database_without_changing_its_version_content_or_bytes() {
    let (db, db_path) = evidence_db("pulse_api_solo_lectura");
    db.record_opened(&incident_opened("inc-a", 1_000))
        .expect("abrir");
    db.record_opened(&incident_opened("inc-b", 2_000))
        .expect("abrir");
    db.record_attention(&signed("inc-a", "op-01", Some("p-01"), 5_000))
        .expect("a");
    let before = database_snapshot(&db_path);
    let rig = history_rig(db_path.clone()).await;

    // Todo lo que PULSE hace con la base: el historial, y el POST de un
    // incidente que no esta en el buffer (incluso el que se acepta).
    get_json(rig.url("/people/p-01/incidents")).await;
    let (accepted, _) = post_attention(
        &rig,
        "inc-b",
        r#"{"operator_id":"op-01","person_id":"p-02"}"#,
    )
    .await;
    let (attended, _) = post_attention(&rig, "inc-a", r#"{"operator_id":"op-01"}"#).await;
    let (unknown, _) = post_attention(&rig, "inc-c", r#"{"operator_id":"op-01"}"#).await;

    assert_eq!((accepted, attended, unknown), (202, 409, 404));
    assert_eq!(database_snapshot(&db_path), before);
    assert_eq!(before.0, common::evidence_db::SCHEMA_VERSION);
    drop(db);
}

#[tokio::test]
async fn pulse_never_creates_the_database_or_its_directory() {
    let dir = unique_test_dir("pulse_api_no_crea");
    let db_path = dir.join("datos").join("incidents.db");
    let rig = history_rig(db_path.clone()).await;

    let (history, _) = get_json(rig.url("/people/p-01/incidents")).await;
    let (post, _) = post_attention(&rig, "inc-a", r#"{"operator_id":"op-01"}"#).await;

    assert_eq!((history, post), (503, 503));
    assert!(!db_path.exists());
    assert!(!db_path.with_extension("db-wal").exists());
    assert!(!db_path.with_extension("db-shm").exists());
    assert!(!dir.join("datos").exists(), "ni el directorio");
}
