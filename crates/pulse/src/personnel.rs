//! Padron de personal y de operadores: `GET /operators` y
//! `GET /people?q=&limit=`.
//!
//! Con esto el operador, en la revision de alertas del dashboard, elige quien
//! firma la atencion y a quien se le atribuye el incumplimiento. La
//! atribucion no es automatica: no hay reconocimiento facial. El operador
//! mira el clip y elige a la persona del padron.
//!
//! El padron es un archivo TOML local, `data/personnel.toml` (o el que diga
//! `PULSE_PERSONNEL_FILE`), con listas `[[operators]]` y `[[people]]` (ver
//! `config/personnel.example.toml`). Va en `data/`, que no se versiona,
//! porque son datos personales de gente real (ADR-13). Se relee en cada
//! pedido, como `cameras.toml`: cambiar el padron no obliga a reiniciar
//! PULSE.
//!
//! Sin archivo, o con un archivo invalido, la respuesta es `503` con
//! `{"error": ...}` y no una lista vacia: para el dashboard, "nadie coincide"
//! y "no hay padron" son cosas distintas. Un archivo invalido se rechaza
//! entero, y una clave que no es del padron, en la raiz o en una entrada, lo
//! invalida: asi `[[personas]]` en lugar de `[[people]]` no pasa por un padron
//! vacio. Cada recurso responde `503` tambien si su lista falta o esta vacia.
//!
//! El cuerpo del `503` solo dice que el padron no esta disponible. La ruta del
//! archivo y el motivo van al `warn!` del servidor, que lee quien instala.
//!
//! **Ningun texto del archivo va a un log ni a un mensaje de error**: ni
//! nombres, legajos o roles, ni `id`, ni claves. Cualquiera de ellos puede ser
//! un nombre (un padron armado pegando `"Nombre Apellido" = "1234"` desde una
//! planilla tiene nombres como claves). Los errores nombran la entrada solo
//! por su posicion ("people, entrada 3"). Por eso un error de sintaxis TOML
//! se informa solo con su linea: el mensaje de `toml` cita la linea del
//! archivo, y a veces el valor.
//!
//! Limitacion: no hay autenticacion de operadores. Quien firma elige su
//! nombre de la lista, sin contrasena.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::state::AppState;

/// Ruta del padron si `PERSONNEL_FILE_ENV` no esta definida. Relativa al
/// directorio de trabajo, igual que `config/`.
pub const DEFAULT_PERSONNEL_PATH: &str = "data/personnel.toml";

/// Variable de entorno con la ruta del padron.
pub const PERSONNEL_FILE_ENV: &str = "PULSE_PERSONNEL_FILE";

/// Cuantas personas devuelve `GET /people` si `limit` falta o no es un
/// numero, y cuantas como mucho.
pub const DEFAULT_LIMIT: usize = 5;
pub const MAX_LIMIT: usize = 50;

/// Las claves que puede tener el padron, en la raiz y en cada entrada.
const ROOT_KEYS: &[&str] = &["operators", "people"];
const OPERATOR_KEYS: &[&str] = &["id", "name", "role"];
const PERSON_KEYS: &[&str] = &["id", "name", "badge", "role", "area"];

/// Lo unico que dice el cuerpo de un `503`.
pub const UNAVAILABLE_MESSAGE: &str =
    "el padron no esta disponible; el motivo esta en el registro de PULSE";

/// Quien opera el tablero y puede firmar la atencion de una alerta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub id: String,
    pub name: String,
    pub role: String,
}

/// Persona vigilada: a quien se le puede atribuir un incumplimiento.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub name: String,
    /// Legajo.
    pub badge: String,
    pub role: String,
    pub area: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roster {
    pub operators: Vec<Operator>,
    pub people: Vec<Person>,
}

/// Aviso de permisos abiertos, uno por vez: el padron se relee en cada
/// pedido, y un aviso por pedido taparia el resto del log. Vuelve a avisar si
/// los permisos se corrigen y despues se abren otra vez.
pub struct PermissionWarning {
    warned: AtomicBool,
}

impl PermissionWarning {
    pub const fn new() -> Self {
        Self {
            warned: AtomicBool::new(false),
        }
    }
}

impl Default for PermissionWarning {
    fn default() -> Self {
        Self::new()
    }
}

static PERMISSION_WARNING: PermissionWarning = PermissionWarning::new();

/// El operador con ese `id`, si esta en el padron.
pub fn find_operator<'a>(roster: &'a Roster, id: &str) -> Option<&'a Operator> {
    roster.operators.iter().find(|operator| operator.id == id)
}

/// La persona con ese `id`, si esta en el padron.
pub fn find_person<'a>(roster: &'a Roster, id: &str) -> Option<&'a Person> {
    roster.people.iter().find(|person| person.id == id)
}

/// Lee y valida el padron de `path`.
pub fn load_roster(path: &Path) -> Result<Roster, String> {
    load_roster_with(path, &PERMISSION_WARNING)
}

fn load_roster_with(path: &Path, warning: &PermissionWarning) -> Result<Roster, String> {
    let contents = std::fs::read_to_string(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            format!(
                "no hay padron en {}: crealo a partir de config/personnel.example.toml, o \
                 indica otra ruta en {PERSONNEL_FILE_ENV}",
                path.display()
            )
        } else {
            format!("no se pudo leer el padron {}: {err}", path.display())
        }
    })?;
    check_permissions(path, warning);
    parse_roster(&contents).map_err(|err| format!("padron {} invalido: {err}", path.display()))
}

/// Si el grupo u otros usuarios tienen algun permiso sobre el archivo, se
/// sirve igual y se avisa. No es un secreto de firma, asi que no se bloquea,
/// pero son datos personales.
fn check_permissions(path: &Path, warning: &PermissionWarning) {
    use std::os::unix::fs::PermissionsExt;

    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        warning.warned.store(false, Ordering::Relaxed);
        return;
    }
    if !warning.warned.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            padron = %path.display(),
            permisos = %format!("{mode:o}"),
            "el padron tiene datos personales y otros usuarios tienen permisos sobre el \
             archivo: conviene chmod 600"
        );
    }
}

/// Valida el contenido de un padron. Los errores no citan ningun texto del
/// archivo (ver el encabezado del modulo).
pub fn parse_roster(contents: &str) -> Result<Roster, String> {
    let root = toml::Value::from_str(contents).map_err(|err| match err.span() {
        Some(span) => format!(
            "no es TOML valido (linea {})",
            line_of(contents, span.start)
        ),
        None => "no es TOML valido".to_string(),
    })?;
    let root = root
        .as_table()
        .ok_or_else(|| "no es una tabla TOML".to_string())?;
    known_keys(root, ROOT_KEYS, "la raiz")?;

    let mut roster = Roster::default();
    for (n, entry) in entries(root, "operators")?.into_iter().enumerate() {
        let position = format!("operators, entrada {}", n + 1);
        let id = required(entry, &position, "id")?;
        known_keys(entry, OPERATOR_KEYS, &position)?;
        roster.operators.push(Operator {
            name: required(entry, &position, "name")?,
            role: optional(entry, &position, "role")?,
            id,
        });
    }
    for (n, entry) in entries(root, "people")?.into_iter().enumerate() {
        let position = format!("people, entrada {}", n + 1);
        let id = required(entry, &position, "id")?;
        known_keys(entry, PERSON_KEYS, &position)?;
        roster.people.push(Person {
            name: required(entry, &position, "name")?,
            badge: optional(entry, &position, "badge")?,
            role: optional(entry, &position, "role")?,
            area: optional(entry, &position, "area")?,
            id,
        });
    }

    unique_ids("operators", roster.operators.iter().map(|o| o.id.as_str()))?;
    unique_ids("people", roster.people.iter().map(|p| p.id.as_str()))?;
    Ok(roster)
}

/// Una clave que no esta en `allowed` invalida el padron. El error dice donde
/// esta y cuales son las validas, pero no cita la clave: tambien es texto del
/// archivo, y puede ser un nombre.
fn known_keys(table: &toml::Table, allowed: &[&str], position: &str) -> Result<(), String> {
    if table.keys().all(|key| allowed.contains(&key.as_str())) {
        return Ok(());
    }
    Err(format!(
        "clave desconocida en {position} (las validas son: {})",
        allowed.join(", ")
    ))
}

/// Numero de linea (desde 1) del byte `offset` de `contents`.
fn line_of(contents: &str, offset: usize) -> usize {
    let end = offset.min(contents.len());
    contents.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Las tablas de la lista `key`. Si la clave no esta, la lista esta vacia.
fn entries<'a>(root: &'a toml::Table, key: &str) -> Result<Vec<&'a toml::Table>, String> {
    let Some(value) = root.get(key) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| format!("'{key}' tiene que ser una lista de tablas [[{key}]]"))?;
    items
        .iter()
        .enumerate()
        .map(|(n, item)| {
            item.as_table()
                .ok_or_else(|| format!("{key}, entrada {}: no es una tabla", n + 1))
        })
        .collect()
}

/// Un campo de texto obligatorio y no vacio.
fn required(entry: &toml::Table, position: &str, field: &str) -> Result<String, String> {
    match entry.get(field) {
        None => Err(format!("{position}: falta '{field}'")),
        Some(toml::Value::String(text)) if text.trim().is_empty() => {
            Err(format!("{position}: '{field}' esta vacio"))
        }
        Some(toml::Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!(
            "{position}: '{field}' tiene que ser texto entre comillas"
        )),
    }
}

/// Un campo de texto opcional: si falta, `""`, que es lo que el dashboard ya
/// tolera.
fn optional(entry: &toml::Table, position: &str, field: &str) -> Result<String, String> {
    match entry.get(field) {
        None => Ok(String::new()),
        Some(toml::Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!(
            "{position}: '{field}' tiene que ser texto entre comillas"
        )),
    }
}

fn unique_ids<'a>(list: &str, ids: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (n, id) in ids.enumerate() {
        if let Some(first) = seen.insert(id, n + 1) {
            return Err(format!(
                "{list}: las entradas {first} y {} tienen el mismo id",
                n + 1
            ));
        }
    }
    Ok(())
}

/// Minusculas y sin tildes, para comparar: "Núñez" queda "nunez".
///
/// Cubre las dos formas en que puede venir una letra con tilde: precompuesta
/// (NFC, "ú" es un solo caracter) o descompuesta (NFD, "u" seguida de la
/// tilde como marca combinable, U+0300 a U+036F). Las marcas se descartan, y
/// las letras precompuestas se cambian por su base.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            'ý' | 'ÿ' => 'y',
            other => other,
        })
        .collect()
}

/// Las personas cuyo nombre, legajo o rol contienen `query`, sin distinguir
/// mayusculas ni tildes, ordenadas por nombre, como mucho `limit`. Una
/// `query` vacia devuelve las primeras `limit`.
pub fn search_people<'a>(people: &'a [Person], query: &str, limit: usize) -> Vec<&'a Person> {
    let needle = fold(query.trim());
    let mut found: Vec<(String, &Person)> = people
        .iter()
        .filter(|p| {
            needle.is_empty()
                || [&p.name, &p.badge, &p.role]
                    .iter()
                    .any(|field| fold(field).contains(&needle))
        })
        .map(|p| (fold(&p.name), p))
        .collect();
    found.sort_by(|(a_key, a), (b_key, b)| {
        a_key
            .cmp(b_key)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    found.into_iter().take(limit).map(|(_, p)| p).collect()
}

/// `limit` de `GET /people`: por defecto `DEFAULT_LIMIT` si falta o no es un
/// numero, y nunca mas de `MAX_LIMIT`. Igual que `limit` de `/incidents`.
pub fn parse_limit(raw: Option<&str>) -> usize {
    raw.and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT)
}

fn operator_json(o: &Operator) -> Value {
    json!({ "id": o.id, "name": o.name, "role": o.role })
}

fn person_json(p: &Person) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "badge": p.badge,
        "role": p.role,
        "area": p.area,
    })
}

/// `503` con `UNAVAILABLE_MESSAGE`. El motivo, que puede llevar la ruta del
/// archivo, va solo al log: no lleva datos personales, y el dashboard no
/// tiene por que saber donde esta el padron en el servidor.
fn unavailable(reason: String) -> (StatusCode, Value) {
    tracing::warn!(motivo = %reason, "padron no disponible");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "error": UNAVAILABLE_MESSAGE }),
    )
}

/// Motivo de un padron valido al que le falta la lista de un recurso.
fn missing_list(path: &Path, list: &str) -> String {
    format!(
        "el padron {} no tiene [[{list}]], o la tiene vacia",
        path.display()
    )
}

/// La respuesta de `GET /operators`, sin el envoltorio de axum.
pub fn operators_response(path: &Path) -> (StatusCode, Value) {
    match load_roster(path) {
        Ok(roster) if roster.operators.is_empty() => unavailable(missing_list(path, "operators")),
        Ok(roster) => (
            StatusCode::OK,
            Value::Array(roster.operators.iter().map(operator_json).collect()),
        ),
        Err(err) => unavailable(err),
    }
}

/// La respuesta de `GET /people?q=&limit=`, sin el envoltorio de axum.
pub fn people_response(path: &Path, query: &str, limit: usize) -> (StatusCode, Value) {
    match load_roster(path) {
        Ok(roster) if roster.people.is_empty() => unavailable(missing_list(path, "people")),
        Ok(roster) => (
            StatusCode::OK,
            Value::Array(
                search_people(&roster.people, query, limit)
                    .into_iter()
                    .map(person_json)
                    .collect(),
            ),
        ),
        Err(err) => unavailable(err),
    }
}

/// `GET /operators`: `[{"id", "name", "role"}]`, en el orden del archivo.
pub async fn get_operators(State(state): State<AppState>) -> Response {
    let (status, body) = operators_response(&state.personnel_path);
    (status, Json(body)).into_response()
}

/// `GET /people?q=&limit=`: `[{"id", "name", "badge", "role", "area"}]`.
pub async fn get_people(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let query = params.get("q").map(String::as_str).unwrap_or_default();
    let limit = parse_limit(params.get("limit").map(String::as_str));
    let (status, body) = people_response(&state.personnel_path, query, limit);
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    fn person(id: &str, name: &str, badge: &str, role: &str) -> Person {
        Person {
            id: id.to_string(),
            name: name.to_string(),
            badge: badge.to_string(),
            role: role.to_string(),
            area: "Taller de ejemplo".to_string(),
        }
    }

    fn people() -> Vec<Person> {
        vec![
            person("p-1", "Lucía Núñez", "1234", "Operario"),
            person("p-2", "Martín Martínez", "5678", "Soldador"),
            person("p-3", "Ana Álvarez", "123", "Supervisora de turno"),
            person("p-4", "Bruno Díaz", "9012", "Operario"),
        ]
    }

    fn ids(found: &[&Person]) -> Vec<String> {
        found.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn an_operator_or_a_person_is_found_by_its_exact_id() {
        let roster = Roster {
            operators: vec![Operator {
                id: "op-1".to_string(),
                name: "Operadora".to_string(),
                role: String::new(),
            }],
            people: people(),
        };
        assert_eq!(
            find_operator(&roster, "op-1").map(|o| o.name.as_str()),
            Some("Operadora")
        );
        assert!(find_operator(&roster, "op-2").is_none());
        assert!(find_operator(&roster, "OP-1").is_none(), "el id es exacto");
        assert_eq!(
            find_person(&roster, "p-3").map(|p| p.name.as_str()),
            Some("Ana Álvarez")
        );
        assert!(find_person(&roster, "p-").is_none());
        assert!(find_person(&roster, "").is_none());
    }

    #[test]
    fn search_by_name_ignores_case_and_accents() {
        let people = people();
        assert_eq!(ids(&search_people(&people, "nunez", 5)), vec!["p-1"]);
        assert_eq!(ids(&search_people(&people, "MARTINEZ", 5)), vec!["p-2"]);
        assert_eq!(ids(&search_people(&people, "álvarez", 5)), vec!["p-3"]);
        assert_eq!(ids(&search_people(&people, "  luCIA ", 5)), vec!["p-1"]);
    }

    #[test]
    fn search_by_whole_or_partial_badge() {
        let people = people();
        assert_eq!(ids(&search_people(&people, "5678", 5)), vec!["p-2"]);
        assert_eq!(
            ids(&search_people(&people, "123", 5)),
            vec!["p-3", "p-1"],
            "'123' es el legajo de Ana y parte del de Lucia; por nombre, Ana primero"
        );
        assert_eq!(ids(&search_people(&people, "01", 5)), vec!["p-4"]);
    }

    #[test]
    fn search_by_role() {
        let people = people();
        assert_eq!(
            ids(&search_people(&people, "operario", 5)),
            vec!["p-4", "p-1"]
        );
        assert_eq!(ids(&search_people(&people, "supervisora", 5)), vec!["p-3"]);
    }

    #[test]
    fn search_does_not_look_at_the_area() {
        let people = people();
        assert!(search_people(&people, "taller", 5).is_empty());
    }

    #[test]
    fn an_empty_query_returns_the_first_limit_by_name() {
        let people = people();
        assert_eq!(
            ids(&search_people(&people, "", 3)),
            vec!["p-3", "p-4", "p-1"]
        );
        assert_eq!(ids(&search_people(&people, "   ", 2)), vec!["p-3", "p-4"]);
    }

    #[test]
    fn limit_defaults_to_5_and_caps_at_50() {
        assert_eq!(parse_limit(None), 5);
        assert_eq!(parse_limit(Some("abc")), 5);
        assert_eq!(parse_limit(Some("-3")), 5);
        assert_eq!(parse_limit(Some("7")), 7);
        assert_eq!(parse_limit(Some("50")), 50);
        assert_eq!(parse_limit(Some("51")), 50);
        assert_eq!(parse_limit(Some("100000")), 50);

        let many: Vec<Person> = (0..80)
            .map(|n| person(&format!("p-{n:02}"), &format!("Persona {n:02}"), "", ""))
            .collect();
        assert_eq!(search_people(&many, "", parse_limit(Some("100"))).len(), 50);
    }

    #[test]
    fn a_valid_roster_fills_missing_optional_fields_with_empty_text() {
        let roster = parse_roster(
            r#"
                [[operators]]
                id = "op-01"
                name = "Operador Uno"

                [[people]]
                id = "p-01"
                name = "Persona Uno"
            "#,
        )
        .expect("padron valido");

        assert_eq!(
            roster.operators,
            vec![Operator {
                id: "op-01".to_string(),
                name: "Operador Uno".to_string(),
                role: String::new(),
            }]
        );
        assert_eq!(roster.people[0].badge, "");
        assert_eq!(roster.people[0].role, "");
        assert_eq!(roster.people[0].area, "");
    }

    #[test]
    fn invalid_rosters_are_rejected_whole() {
        for (contents, expected) in [
            (
                "[[people]]\nid = \"p-1\"\nname = \"A\"\n[[people]]\nid = \"p-1\"\nname = \"B\"\n",
                "people: las entradas 1 y 2 tienen el mismo id",
            ),
            (
                "[[operators]]\nid = \"op-1\"\nname = \"  \"\n",
                "operators, entrada 1: 'name' esta vacio",
            ),
            (
                "[[people]]\nname = \"A\"\n",
                "people, entrada 1: falta 'id'",
            ),
            (
                "[[people]]\nid = \"\"\nname = \"A\"\n",
                "people, entrada 1: 'id' esta vacio",
            ),
            (
                "[[people]]\nid = 7\nname = \"A\"\n",
                "people, entrada 1: 'id' tiene que ser texto entre comillas",
            ),
            (
                "people = \"todos\"\n",
                "'people' tiene que ser una lista de tablas [[people]]",
            ),
        ] {
            assert_eq!(
                parse_roster(contents),
                Err(expected.to_string()),
                "{contents}"
            );
        }
    }

    #[test]
    fn the_operators_and_people_lists_may_repeat_an_id_between_them() {
        let roster = parse_roster(
            "[[operators]]\nid = \"x\"\nname = \"A\"\n[[people]]\nid = \"x\"\nname = \"B\"\n",
        )
        .expect("el id es unico dentro de cada lista");
        assert_eq!(roster.operators.len(), 1);
        assert_eq!(roster.people.len(), 1);
    }

    // ── Ningun nombre ni legajo en logs ni errores ───────────────────────

    const KNOWN_NAME: &str = "Zoe Kowalski Prueba";
    const KNOWN_BADGE: &str = "987654";

    fn temp_file(name: &str, contents: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("pulse_personnel_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("escribir padron de test");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("permisos");
        path
    }

    /// Los tests que pasan por un `tracing::warn!` de este modulo corren de a
    /// uno, cada uno con su subscriber (`capture_logs`). `tracing` guarda por
    /// cada punto de log, una vez y para todo el proceso, si a algun
    /// subscriber le interesa. Si un test en paralelo llega primero sin
    /// subscriber, el de al lado puede capturar un log vacio.
    static TRACING: Mutex<()> = Mutex::new(());

    /// Lo que se escribe con `tracing` mientras corre `f`, en este hilo.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        let _turn = TRACING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[derive(Clone, Default)]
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

        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, f);
        let logs = String::from_utf8(buffer.0.lock().expect("buffer").clone()).expect("UTF-8");
        (result, logs)
    }

    #[test]
    fn errors_and_logs_never_show_a_name_or_a_badge_from_the_file() {
        let cases = [
            // Un id repetido, con el nombre y el legajo en las dos entradas.
            format!(
                "[[people]]\nid = \"p-1\"\nname = \"{KNOWN_NAME}\"\nbadge = \"{KNOWN_BADGE}\"\n\
                 [[people]]\nid = \"p-1\"\nname = \"{KNOWN_NAME}\"\nbadge = \"{KNOWN_BADGE}\"\n"
            ),
            // TOML roto en la linea del nombre: el error de `toml` citaria la linea.
            format!("[[people]]\nid = \"p-1\"\nname = \"{KNOWN_NAME}\nbadge = \"{KNOWN_BADGE}\"\n"),
            // Un legajo sin comillas: el error de tipo de `toml` citaria el valor.
            format!("[[people]]\nid = \"p-1\"\nname = \"{KNOWN_NAME}\"\nbadge = {KNOWN_BADGE}\n"),
            // Un rol que no es texto, despues de un nombre valido.
            format!(
                "[[operators]]\nid = \"op-1\"\nname = \"{KNOWN_NAME}\"\nrole = [\"{KNOWN_BADGE}\"]\n"
            ),
        ];

        for (n, contents) in cases.iter().enumerate() {
            let path = temp_file(&format!("invalido_{n}.toml"), contents);
            let ((status, body), logs) = capture_logs(|| operators_response(&path));

            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{contents}");
            let error = body["error"].as_str().expect("trae error");
            for text in [error, logs.as_str()] {
                assert!(!text.contains(KNOWN_NAME), "caso {n}: {text}");
                assert!(!text.contains(KNOWN_BADGE), "caso {n}: {text}");
                assert!(!text.contains("Kowalski"), "caso {n}: {text}");
            }
            assert!(logs.contains("padron no disponible"), "caso {n}: {logs}");
        }
    }

    #[test]
    fn a_toml_syntax_error_says_only_its_line() {
        let contents = format!("[[people]]\nid = \"p-1\"\nname = \"{KNOWN_NAME}\n");
        assert_eq!(
            parse_roster(&contents),
            Err("no es TOML valido (linea 3)".to_string())
        );
    }

    #[test]
    fn a_roster_readable_by_others_is_served_with_one_warning() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file(
            "abierto.toml",
            "[[operators]]\nid = \"op-1\"\nname = \"Operador Uno\"\n",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("permisos");
        let warning = PermissionWarning::new();

        let (results, logs) = capture_logs(|| {
            (0..3)
                .map(|_| load_roster_with(&path, &warning))
                .collect::<Vec<_>>()
        });

        assert!(results.iter().all(Result::is_ok), "se sirve igual");
        let warnings = logs
            .lines()
            .filter(|l| l.contains("WARN") && l.contains("chmod 600"))
            .count();
        assert_eq!(warnings, 1, "un solo aviso para tres lecturas: {logs}");
        assert!(logs.contains("644"), "{logs}");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("permisos");
        let (_, logs) = capture_logs(|| load_roster_with(&path, &warning));
        assert!(!logs.contains("WARN"), "con 600 no avisa: {logs}");
    }

    // ── Correcciones del 11-11 ───────────────────────────────────────────

    #[test]
    fn an_unknown_key_at_the_root_or_in_an_entry_invalidates_the_roster() {
        assert_eq!(
            parse_roster("[[personas]]\nid = \"p-1\"\nname = \"A\"\n"),
            Err("clave desconocida en la raiz (las validas son: operators, people)".to_string())
        );
        assert_eq!(
            parse_roster("[[people]]\nid = \"p-1\"\nname = \"A\"\nlegajo = \"1\"\n"),
            Err(
                "clave desconocida en people, entrada 1 (las validas son: id, name, badge, \
                 role, area)"
                    .to_string()
            )
        );
        assert_eq!(
            parse_roster("[[operators]]\nid = \"op-1\"\nname = \"A\"\narea = \"x\"\n"),
            Err(
                "clave desconocida en operators, entrada 1 (las validas son: id, name, role)"
                    .to_string()
            ),
            "un operador no tiene area"
        );
    }

    #[test]
    fn an_empty_roster_answers_503_on_both_resources() {
        for (name, contents) in [
            ("vacio.toml", ""),
            ("listas_vacias.toml", "operators = []\npeople = []\n"),
        ] {
            let path = temp_file(name, contents);
            let ((operators, people), logs) = capture_logs(|| {
                (
                    operators_response(&path).0,
                    people_response(&path, "", DEFAULT_LIMIT).0,
                )
            });
            assert_eq!(operators, StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(people, StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert!(logs.contains("no tiene [[operators]]"), "{name}: {logs}");
            assert!(logs.contains("no tiene [[people]]"), "{name}: {logs}");
        }
    }

    #[test]
    fn each_resource_is_503_only_when_its_own_list_is_missing() {
        let only_operators = temp_file(
            "solo_operadores.toml",
            "[[operators]]\nid = \"op-1\"\nname = \"Operador Uno\"\n",
        );
        let only_people = temp_file(
            "solo_personas.toml",
            "[[people]]\nid = \"p-1\"\nname = \"Persona Uno\"\n",
        );
        let (statuses, _) = capture_logs(|| {
            [
                operators_response(&only_operators).0,
                people_response(&only_operators, "", DEFAULT_LIMIT).0,
                operators_response(&only_people).0,
                people_response(&only_people, "", DEFAULT_LIMIT).0,
            ]
        });
        assert_eq!(
            statuses,
            [
                StatusCode::OK,
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::OK,
            ]
        );
    }

    #[test]
    fn search_ignores_accents_written_as_combining_marks() {
        // "Núñez" en NFD: cada tilde es un caracter aparte despues de la letra.
        let nfd = person("p-nfd", "Nu\u{301}n\u{303}ez", "", "");
        let nfc = person("p-nfc", "Núñez", "", "");
        let people = vec![nfd, nfc];

        let mut found = ids(&search_people(&people, "nunez", 5));
        found.sort();
        assert_eq!(
            found,
            vec!["p-nfc", "p-nfd"],
            "q=nunez encuentra las dos formas"
        );
        assert_eq!(
            ids(&search_people(&people, "Nu\u{301}n\u{303}ez", 5)).len(),
            2,
            "y una q en NFD tambien"
        );
    }

    #[test]
    fn people_are_sorted_by_name_ignoring_case_and_accents() {
        let people = vec![
            person("p-z", "zapata", "", ""),
            person("p-zr", "Zapata Ruiz", "", ""),
            person("p-b", "Báez", "", ""),
            person("p-a", "Álvarez", "", ""),
        ];
        let names: Vec<&str> = search_people(&people, "", 10)
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["Álvarez", "Báez", "zapata", "Zapata Ruiz"]);
    }

    #[test]
    fn the_503_body_never_says_where_the_roster_is() {
        let dir = std::env::temp_dir().join(format!("pulse_personnel_test_{}", std::process::id()));
        let missing = dir.join("padron-que-no-existe.toml");
        let invalid = temp_file("ruta_invalido.toml", "[[personas]]\n");

        for path in [&missing, &invalid] {
            let ((status, body), logs) = capture_logs(|| operators_response(path));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body, json!({ "error": UNAVAILABLE_MESSAGE }));
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("nombre de archivo");
            assert!(
                logs.contains(file_name),
                "la ruta va al log del servidor: {logs}"
            );
        }
    }

    // ── VORTEX-66: ningun texto del archivo en errores ni logs ───────────

    const SECRET_NAME: &str = "Nombre Secreto Perez";

    #[test]
    fn an_unknown_key_that_looks_like_a_name_never_reaches_the_error_or_the_log() {
        let cases = [
            // Pegado de una planilla: el nombre quedo como clave, en la raiz.
            format!("\"{SECRET_NAME}\" = \"1234\"\n[[people]]\nid = \"p-1\"\nname = \"A\"\n"),
            // El nombre como clave dentro de una entrada.
            format!("[[people]]\nid = \"p-1\"\nname = \"A\"\n\"{SECRET_NAME}\" = \"1234\"\n"),
            // Y dentro de un operador.
            format!("[[operators]]\nid = \"op-1\"\nname = \"A\"\n\"{SECRET_NAME}\" = \"x\"\n"),
        ];
        for (n, contents) in cases.iter().enumerate() {
            let error = parse_roster(contents).expect_err("clave desconocida");
            assert!(
                error.starts_with("clave desconocida en "),
                "caso {n}: {error}"
            );

            let path = temp_file(&format!("clave_nombre_{n}.toml"), contents);
            let ((status, body), logs) = capture_logs(|| operators_response(&path));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(logs.contains("clave desconocida"), "caso {n}: {logs}");
            for text in [error.as_str(), &body.to_string(), logs.as_str()] {
                assert!(!text.contains(SECRET_NAME), "caso {n}: {text}");
                assert!(!text.contains("Secreto"), "caso {n}: {text}");
            }
        }
    }

    #[test]
    fn an_id_that_looks_like_a_name_never_reaches_the_error_or_the_log() {
        let cases = [
            // Repetido.
            format!(
                "[[people]]\nid = \"{SECRET_NAME}\"\nname = \"A\"\n\
                 [[people]]\nid = \"{SECRET_NAME}\"\nname = \"B\"\n"
            ),
            // Con un error en otro campo de la misma entrada.
            format!("[[operators]]\nid = \"{SECRET_NAME}\"\nname = \"\"\n"),
            format!("[[people]]\nid = \"{SECRET_NAME}\"\nname = \"A\"\nbadge = 7\n"),
        ];
        for (n, contents) in cases.iter().enumerate() {
            let path = temp_file(&format!("id_nombre_{n}.toml"), contents);
            let ((status, _), logs) = capture_logs(|| operators_response(&path));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            let error = parse_roster(contents).expect_err("padron invalido");
            for text in [error.as_str(), logs.as_str()] {
                assert!(!text.contains(SECRET_NAME), "caso {n}: {text}");
                assert!(!text.contains("Secreto"), "caso {n}: {text}");
            }
        }
    }
}
