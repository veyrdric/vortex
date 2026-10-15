use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::broadcast;

use common::homography::{self, Matrix3};

/// Cantidad maxima de incidentes retenidos en memoria. PULSE no tiene un
/// store persistente (eso le corresponderia a BLACKBOX, que todavia no
/// existe como servicio): esto es un ring buffer en RAM, se pierde al
/// reiniciar el proceso.
pub const INCIDENTS_MAX: usize = 500;

/// Estado compartido entre todos los handlers HTTP y el receptor ZeroMQ.
#[derive(Clone)]
pub struct AppState {
    pub zones_path: PathBuf,
    pub rules_path: PathBuf,
    /// `config/cameras.toml`: se relee en cada GET /cameras, igual que zonas
    /// y reglas, para que agregar una camara no obligue a reiniciar PULSE.
    pub cameras_path: PathBuf,

    /// Homografia pixel -> mundo (metros), calibrada en `config/cameras.toml`.
    pub homography: Matrix3,
    /// Inversa precomputada: mundo (metros) -> pixel, para exponerle al
    /// frontend las zonas en las mismas coordenadas que ve la camara.
    pub homography_inv: Matrix3,

    /// Emisor de broadcast: cada evento recibido de VORTEX por ZeroMQ se
    /// publica aca: todo cliente WebSocket conectado a /ws se suscribe y
    /// recibe una copia.
    pub ws_tx: broadcast::Sender<String>,

    /// Ring buffer en memoria de los ultimos incidentes, para GET /incidents.
    pub incidents: Arc<Mutex<VecDeque<Value>>>,

    /// Cliente HTTP para el proxy hacia el servidor de control de vision-mock.
    pub http_client: reqwest::Client,
    pub mock_base_url: String,
}

impl AppState {
    pub fn new(
        zones_path: PathBuf,
        rules_path: PathBuf,
        cameras_path: PathBuf,
        homography: Matrix3,
        mock_base_url: String,
    ) -> Result<Self, String> {
        let homography_inv = homography::invert(&homography)
            .ok_or_else(|| "la homografia calibrada en config/cameras.toml es singular (no invertible)".to_string())?;

        let (ws_tx, _rx) = broadcast::channel(256);

        Ok(Self {
            zones_path,
            rules_path,
            cameras_path,
            homography,
            homography_inv,
            ws_tx,
            incidents: Arc::new(Mutex::new(VecDeque::with_capacity(INCIDENTS_MAX))),
            http_client: reqwest::Client::new(),
            mock_base_url,
        })
    }

    /// Registra un incidente en el ring buffer, descartando el mas viejo si
    /// se alcanza `INCIDENTS_MAX`. Si el lock esta envenenado, se ignora el
    /// registro en vez de propagar el panic — nunca debe caerse por esto.
    pub fn push_incident(&self, incidente: Value) {
        let mut guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() >= INCIDENTS_MAX {
            guard.pop_front();
        }
        guard.push_back(incidente);
    }

    /// Ultimos `limit` incidentes, mas reciente primero.
    pub fn recent_incidents(&self, limit: usize) -> Vec<Value> {
        let guard = match self.incidents.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.iter().rev().take(limit).cloned().collect()
    }
}
