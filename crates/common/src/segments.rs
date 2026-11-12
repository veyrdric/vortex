//! Lo que el grabador y BLACKBOX comparten de los segmentos en disco: donde
//! estan y como se lee la hora de cada uno.
//!
//! El grabador (`crates/recorder`) los escribe y BLACKBOX los junta para cortar
//! el clip de cada incidente (ADR-10). Los dos tienen que estar de acuerdo en
//! el patron del nombre y en el directorio, asi que viven en un solo lugar.

/// Variable de entorno con el directorio de los segmentos. La leen el grabador
/// y BLACKBOX: se configura un solo lugar.
pub const SEGMENTS_DIR_ENV: &str = "RECORDER_SEGMENTS_DIR";

/// Directorio de los segmentos si `SEGMENTS_DIR_ENV` no esta definida. Relativo
/// al directorio de trabajo.
pub const DEFAULT_SEGMENTS_DIR: &str = "segments";

/// Patron de `strftime` que le pasa el grabador a `ffmpeg` para nombrar los
/// segmentos. `segment_time_ms` lee exactamente este formato.
pub const SEGMENT_NAME_PATTERN: &str = "%Y%m%dT%H%M%S.ts";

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
