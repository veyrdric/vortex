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
//! entero.
//!
//! **Ningun nombre, legajo ni rol del archivo va a un log ni a un mensaje de
//! error.** Los errores nombran la entrada por su posicion o por su `id`. Por
//! eso un error de sintaxis TOML se informa solo con su linea: el mensaje de
//! `toml` cita la linea del archivo, y a veces el valor.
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

/// Valida el contenido de un padron. Los errores no citan ningun valor del
/// archivo salvo los `id` (ver el encabezado del modulo).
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

    let mut roster = Roster::default();
    for (n, entry) in entries(root, "operators")?.into_iter().enumerate() {
        let position = format!("operators, entrada {}", n + 1);
        let id = required(entry, &position, "id")?;
        let position = format!("{position} (id '{id}')");
        roster.operators.push(Operator {
            name: required(entry, &position, "name")?,
            role: optional(entry, &position, "role")?,
            id,
        });
    }
    for (n, entry) in entries(root, "people")?.into_iter().enumerate() {
        let position = format!("people, entrada {}", n + 1);
        let id = required(entry, &position, "id")?;
        let position = format!("{position} (id '{id}')");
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
                "{list}: el id '{id}' esta repetido en las entradas {first} y {}",
                n + 1
            ));
        }
    }
    Ok(())
}

/// Minusculas y sin tildes, para comparar: "Núñez" queda "nunez".
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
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

/// `503` con el motivo. El motivo no lleva datos personales, asi que tambien
/// va al log.
fn unavailable(err: String) -> (StatusCode, Value) {
    tracing::warn!(error = %err, "padron no disponible");
    (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": err }))
}

/// La respuesta de `GET /operators`, sin el envoltorio de axum.
pub fn operators_response(path: &Path) -> (StatusCode, Value) {
    match load_roster(path) {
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
                "people: el id 'p-1' esta repetido en las entradas 1 y 2",
            ),
            (
                "[[operators]]\nid = \"op-1\"\nname = \"  \"\n",
                "operators, entrada 1 (id 'op-1'): 'name' esta vacio",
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

    /// Lo que se escribe con `tracing` mientras corre `f`, en este hilo.
    fn capture_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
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
}
