use std::path::Path;
use std::sync::Arc;

use vortex::config::watcher::{ConfigWatcher, SharedConfig};

fn main() {
    tracing_subscriber::fmt::init();

    let config_dir = Path::new("config");
    let rules_path = config_dir.join("rules.toml");
    let zones_path = config_dir.join("zones.toml");

    let shared = match SharedConfig::load(&rules_path, &zones_path) {
        Ok(shared) => Arc::new(shared),
        Err(err) => {
            tracing::error!(error = %err, "no se pudo cargar la configuracion inicial");
            std::process::exit(1);
        }
    };

    let _watcher = match ConfigWatcher::start(rules_path, zones_path, shared) {
        Ok(watcher) => watcher,
        Err(err) => {
            tracing::error!(%err, "no se pudo iniciar el file watcher de config/");
            std::process::exit(1);
        }
    };

    tracing::info!("motor VORTEX iniciado, observando config/ para hot-reload");

    // Placeholder hasta que el loop principal de ingesta ZeroMQ (Sprint 3)
    // tome este lugar. El hilo principal solo espera, sin busy-waiting,
    // mientras el watcher sigue vivo en su propio hilo en background.
    loop {
        std::thread::park();
    }
}
