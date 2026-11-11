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

/// Patron de `strftime` que le pasa el grabador a `ffmpeg` para nombrar los
/// segmentos. `segment_time_ms` lee exactamente este formato.
pub const SEGMENT_NAME_PATTERN: &str = "%Y%m%dT%H%M%S.ts";

/// Cuanto video se conserva por camara (ADR-10, Decision 1). El clip mas
/// largo necesita 2 min 30 s hacia atras; el resto es margen.
pub const RETENTION: Duration = Duration::from_secs(5 * 60);

/// Sin un segmento nuevo en este lapso, la camara dejo de grabar.
pub const STALL_AFTER: Duration = Duration::from_secs(10);

/// La hora de inicio de un segmento, en milisegundos desde 1970 (UTC), leida
/// de su nombre. `None` si el nombre no es exactamente `AAAAMMDDTHHMMSS.ts`
/// con una fecha y una hora que existen.
pub fn segment_time_ms(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".ts")?;
    let bytes = stem.as_bytes();
    if bytes.len() != 15 || bytes[8] != b'T' {
        return None;
    }
    let digits = |from: usize, to: usize| -> Option<u32> {
        let part = stem.get(from..to)?;
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = digits(0, 4)?;
    let month = digits(4, 6)?;
    let day = digits(6, 8)?;
    let hour = digits(9, 11)?;
    let minute = digits(11, 13)?;
    let second = digits(13, 15)?;

    if year < 1970
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + u64::from(hour) * 3_600 + u64::from(minute) * 60;
    Some((seconds + u64::from(second)) * 1_000)
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        _ => 28,
    }
}

/// Dias desde el 1970-01-01 hasta la fecha dada, para fechas desde 1970
/// (algoritmo `days_from_civil` de Howard Hinnant, con el año empezando en
/// marzo para que el 29 de febrero quede al final).
fn days_from_civil(year: u32, month: u32, day: u32) -> u64 {
    let year = u64::from(if month <= 2 { year - 1 } else { year });
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_from_march = u64::from((month + 9) % 12);
    let day_of_year = (153 * month_from_march + 2) / 5 + u64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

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

    #[test]
    fn a_valid_name_gives_its_utc_time() {
        // Valores calculados aparte con `calendar.timegm` de Python.
        assert_eq!(
            segment_time_ms("20261111T152739.ts"),
            Some(1_794_410_859_000)
        );
        assert_eq!(segment_time_ms("19700101T000000.ts"), Some(0));
        assert_eq!(
            segment_time_ms("20240229T235959.ts"),
            Some(1_709_251_199_000)
        );
        assert_eq!(
            segment_time_ms("20261231T235959.ts"),
            Some(1_798_761_599_000)
        );
    }

    #[test]
    fn an_invalid_name_gives_none() {
        for name in [
            "20261111T152739",     // sin extension
            "20261111T152739.mp4", // otra extension
            "20261111 152739.ts",  // sin la T
            "2026111T152739.ts",   // un digito menos
            "20261111T1527390.ts", // un digito mas
            "2026111aT152739.ts",  // una letra
            "20261311T152739.ts",  // mes 13
            "20261100T152739.ts",  // dia 0
            "20260230T152739.ts",  // 30 de febrero
            "20250229T120000.ts",  // 29 de febrero de un año no bisiesto
            "20261111T242739.ts",  // hora 24
            "20261111T156039.ts",  // minuto 60
            "20261111T152760.ts",  // segundo 60
            "19691231T235959.ts",  // antes de 1970
            "+2026111T152739.ts",  // signo
            "lista.txt",
            ".20261111T152739.ts.tmp",
            "",
        ] {
            assert_eq!(segment_time_ms(name), None, "{name:?}");
        }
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
