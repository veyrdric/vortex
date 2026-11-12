//! Los segmentos en disco: la hora de cada uno, que sale de su nombre, cuales
//! se borran y como darse cuenta de que una camara dejo de grabar.
//!
//! Cada segmento se llama con su hora de inicio en UTC,
//! `AAAAMMDDTHHMMSS.ts` (ADR-10, Decision 1). El corte del clip de VORTEX-32a
//! compara esa hora con el `timestamp_ms` de los incidentes, que tambien es
//! UTC. Por eso la edad de un segmento sale siempre de su nombre y nunca de la
//! fecha de modificacion del archivo: la de modificacion es la del final del
//! segmento, cambia si alguien copia el archivo y no es la que usa el corte.

use std::time::{Duration, Instant};

pub use common::segments::{SEGMENT_NAME_PATTERN, segment_time_ms};

/// Cuanto video se conserva por camara (ADR-10, Decision 1). El clip mas
/// largo necesita 2 min 30 s hacia atras; el resto es margen.
pub const RETENTION: Duration = Duration::from_secs(5 * 60);

/// Sin un segmento nuevo en este lapso, la camara dejo de grabar.
pub const STALL_AFTER: Duration = Duration::from_secs(10);

/// El segmento mas nuevo de una camara, por la hora de su nombre. Es el que
/// `ffmpeg` esta escribiendo. Los nombres que no son una hora no cuentan.
pub fn newest_segment(names: &[String]) -> Option<&str> {
    names
        .iter()
        .filter_map(|name| segment_time_ms(name).map(|time| (time, name.as_str())))
        .max()
        .map(|(_, name)| name)
}

/// Los segmentos que se borran: los que empezaron hace mas de `retention`.
///
/// Nunca se borra:
/// - el mas nuevo, aunque sea viejo: es el que se esta escribiendo, y si la
///   camara dejo de grabar es lo ultimo que se tiene de ella;
/// - un archivo cuyo nombre no es una hora, porque no se sabe que es.
pub fn segments_to_delete(names: &[String], now_ms: u64, retention: Duration) -> Vec<&str> {
    let newest = newest_segment(names);
    let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
    let Some(oldest_kept_ms) = now_ms.checked_sub(retention_ms) else {
        return Vec::new();
    };
    names
        .iter()
        .map(String::as_str)
        .filter(|&name| Some(name) != newest)
        .filter(|&name| segment_time_ms(name).is_some_and(|time| time < oldest_kept_ms))
        .collect()
}

/// Que paso con la produccion de segmentos de una camara.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallEvent {
    /// No aparecio ningun segmento nuevo en `STALL_AFTER`.
    Stalled,
    /// Volvio a aparecer un segmento nuevo despues de `Stalled`.
    Resumed,
}

/// Sigue el segmento mas nuevo de una camara para avisar una sola vez cuando
/// deja de grabar, y otra cuando vuelve.
#[derive(Debug)]
pub struct StallTracker {
    newest: Option<String>,
    since: Instant,
    stalled: bool,
}

impl StallTracker {
    pub fn new(now: Instant) -> Self {
        Self {
            newest: None,
            since: now,
            stalled: false,
        }
    }

    /// Registra el segmento mas nuevo que hay ahora en disco.
    pub fn observe(&mut self, newest: Option<&str>, now: Instant) -> Option<StallEvent> {
        if newest.is_some() && newest != self.newest.as_deref() {
            self.newest = newest.map(str::to_string);
            self.since = now;
            if self.stalled {
                self.stalled = false;
                return Some(StallEvent::Resumed);
            }
            return None;
        }
        if !self.stalled && now.duration_since(self.since) >= STALL_AFTER {
            self.stalled = true;
            return Some(StallEvent::Stalled);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    const NOW: u64 = 1_794_410_859_000; // 2026-11-11 15:27:39 UTC

    #[test]
    fn deletes_what_is_older_than_five_minutes() {
        let list = names(&[
            "20261111T152035.ts", // 7 min 4 s antes
            "20261111T152238.ts", // 5 min 1 s antes
            "20261111T152239.ts", // exactamente 5 min antes: se queda
            "20261111T152500.ts",
            "20261111T152737.ts", // el mas nuevo
        ]);
        let mut deleted = segments_to_delete(&list, NOW, RETENTION);
        deleted.sort_unstable();
        assert_eq!(deleted, vec!["20261111T152035.ts", "20261111T152238.ts"]);
    }

    #[test]
    fn never_deletes_the_newest_even_if_it_is_old() {
        // La camara dejo de grabar hace una hora: todo es viejo, pero el
        // ultimo segmento se queda.
        let list = names(&[
            "20261111T142000.ts",
            "20261111T142002.ts",
            "20261111T142004.ts",
        ]);
        let mut deleted = segments_to_delete(&list, NOW, RETENTION);
        deleted.sort_unstable();
        assert_eq!(deleted, vec!["20261111T142000.ts", "20261111T142002.ts"]);
        assert_eq!(newest_segment(&list), Some("20261111T142004.ts"));
    }

    #[test]
    fn never_deletes_a_name_that_is_not_a_time() {
        let list = names(&[
            "notas.txt",
            "20261111T142000.ts.bak",
            "2026-11-11T14:20:00.ts",
            "20261311T142000.ts",
            "20261111T142000.ts",
            "20261111T152737.ts",
        ]);
        assert_eq!(
            segments_to_delete(&list, NOW, RETENTION),
            vec!["20261111T142000.ts"]
        );
    }

    #[test]
    fn the_newest_is_chosen_by_the_time_in_the_name() {
        let list = names(&["20261111T152737.ts", "zzz.ts", "20261111T152735.ts"]);
        assert_eq!(newest_segment(&list), Some("20261111T152737.ts"));
        assert_eq!(newest_segment(&names(&["zzz.ts", "a.txt"])), None);
        assert!(segments_to_delete(&[], NOW, RETENTION).is_empty());
    }

    #[test]
    fn a_stalled_camera_is_reported_once_until_it_resumes() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut tracker = StallTracker::new(start);

        assert_eq!(tracker.observe(Some("a.ts"), at(2)), None);
        assert_eq!(tracker.observe(Some("b.ts"), at(4)), None);
        assert_eq!(
            tracker.observe(Some("b.ts"), at(13)),
            None,
            "9 s sin uno nuevo"
        );
        assert_eq!(
            tracker.observe(Some("b.ts"), at(14)),
            Some(StallEvent::Stalled)
        );
        assert_eq!(tracker.observe(Some("b.ts"), at(30)), None, "una sola vez");
        assert_eq!(
            tracker.observe(Some("c.ts"), at(32)),
            Some(StallEvent::Resumed)
        );
        assert_eq!(tracker.observe(Some("c.ts"), at(40)), None);
        assert_eq!(
            tracker.observe(Some("c.ts"), at(42)),
            Some(StallEvent::Stalled),
            "vuelve a avisar si se cuelga otra vez"
        );
    }

    #[test]
    fn a_camera_that_never_records_is_reported_after_ten_seconds() {
        let start = Instant::now();
        let mut tracker = StallTracker::new(start);
        assert_eq!(tracker.observe(None, start + Duration::from_secs(9)), None);
        assert_eq!(
            tracker.observe(None, start + Duration::from_secs(10)),
            Some(StallEvent::Stalled)
        );
    }
}
