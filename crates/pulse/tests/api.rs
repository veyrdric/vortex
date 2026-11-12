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
