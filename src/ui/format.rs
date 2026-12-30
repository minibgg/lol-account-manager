//! Форматирование значений для интерфейса.

use crate::storage::unix_now;

/// «только что», «5 мин назад», «3 ч назад», «2 дн назад».
pub fn relative_time(unix_secs: i64) -> String {
    relative_to(unix_secs, unix_now())
}

fn relative_to(unix_secs: i64, now: i64) -> String {
    // max(0): если часы на компьютере перевели назад, не показываем «-5 мин».
    let secs = (now - unix_secs).max(0);
    match secs {
        0..=59 => "только что".to_string(),
        60..=3599 => format!("{} мин назад", secs / 60),
        3600..=86_399 => format!("{} ч назад", secs / 3600),
        _ => format!("{} дн назад", secs / 86_400),
    }
}

/// «через 12 мин», «через 5 ч», «через 2 дн.»; уже наступило — «сейчас».
pub fn until(unix_secs: i64, now: i64) -> String {
    match unix_secs - now {
        ..=59 => "сейчас".to_string(),
        secs @ 60..=3599 => format!("через {} мин", secs / 60),
        secs @ 3600..=86_399 => format!("через {} ч", secs / 3600),
        secs => format!("через {} дн.", secs / 86_400),
    }
}

/// «сб 29 нояб, 18:00» — по местному времени компьютера.
pub fn local_datetime(unix_secs: i64) -> String {
    wall_clock(to_local(unix_secs))
}

/// Номер дня по местному времени компьютера: у двух моментов одного дня он совпадает.
pub fn local_day(unix_secs: i64) -> i64 {
    to_local(unix_secs).div_euclid(86_400)
}

/// «сегодня», «вчера», «5 дн. назад» — по календарю: вчерашний вечер утром уже «вчера».
pub fn days_ago(unix_secs: i64, now: i64) -> String {
    match local_day(now) - local_day(unix_secs) {
        ..=0 => "сегодня".to_string(),
        1 => "вчера".to_string(),
        n => format!("{n} дн. назад"),
    }
}

/// Момент → секунды «по стенным часам» этого компьютера.
fn to_local(unix_secs: i64) -> i64 {
    unix_secs + local_offset_secs(unix_secs)
}

const WEEKDAYS: [&str; 7] = ["пн", "вт", "ср", "чт", "пт", "сб", "вс"];
const MONTHS: [&str; 12] = ["янв", "февр", "мар", "апр", "мая", "июн", "июл", "авг", "сент", "окт", "нояб", "дек"];

/// Секунды «по стенным часам» (unix-время уже со сдвигом часового пояса) →
/// «сб 29 нояб, 18:00».
fn wall_clock(local: i64) -> String {
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    // 1 января 1970 — четверг (в WEEKDAYS это индекс 3).
    let weekday = WEEKDAYS[(days + 3).rem_euclid(7) as usize];
    let (_, month, day) = civil(days);
    format!(
        "{weekday} {day} {}, {:02}:{:02}",
        MONTHS[(month - 1) as usize],
        secs / 3600,
        secs % 3600 / 60
    )
}

/// Номер дня от 1970-01-01 → (год, месяц, день). Алгоритм Говарда Хиннанта
/// (days_from_civil наоборот), без сторонних библиотек.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = z.div_euclid(146_097) * 400 + yoe + i64::from(month <= 2);
    (year, month, day)
}

/// (год, месяц, день) → номер дня от 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    y.div_euclid(400) * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// «01.01.2027 18:20» по местному времени — для поля ввода.
pub fn date_input(unix_secs: i64) -> String {
    date_text(to_local(unix_secs))
}

fn date_text(local: i64) -> String {
    let (year, month, day) = civil(local.div_euclid(86_400));
    let secs = local.rem_euclid(86_400);
    format!("{day:02}.{month:02}.{year} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// Обратно: «01.01.2027 18:20» или «1.1.2027» (тогда 00:00) → unix-время. `None` — не дата.
pub fn parse_date_input(text: &str) -> Option<i64> {
    let local = parse_date(text)?;
    // Сдвиг зависит от самого момента, а его ещё только ищем: сначала берём примерный.
    let about = local - local_offset_secs(local);
    Some(local - local_offset_secs(about))
}

fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.split_whitespace();
    let date: Vec<i64> = parts.next()?.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let time: Vec<i64> = parts.next().unwrap_or("0:0").split(':').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let ([day, month, year], [hour, minute]) = (&date[..], &time[..]) else {
        return None;
    };
    let valid = (1970..=9999).contains(year) && (0..24).contains(hour) && (0..60).contains(minute);
    if !valid || parts.next().is_some() || !(1..=12).contains(month) {
        return None;
    }
    let days = days_from_civil(*year, *month, *day);
    // 31.02 «переехало» бы на март — такой даты нет.
    (civil(days) == (*year, *month, *day)).then_some(days * 86_400 + hour * 3600 + minute * 60)
}

/// Сдвиг местного времени от UTC в этот момент, в секундах, — по часовому поясу Windows. Летом и
/// зимой он бывает разным, поэтому спрашиваем про нужный момент, а не про нынешний.
#[cfg(windows)]
fn local_offset_secs(unix_secs: i64) -> i64 {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    let (year, month, day) = civil(unix_secs.div_euclid(86_400));
    let secs = unix_secs.rem_euclid(86_400);
    let utc = SYSTEMTIME {
        wYear: year as u16,
        wMonth: month as u16,
        wDay: day as u16,
        wHour: (secs / 3600) as u16,
        wMinute: (secs % 3600 / 60) as u16,
        wSecond: (secs % 60) as u16,
        ..Default::default()
    };
    let mut local = SYSTEMTIME::default();
    // SAFETY: функция читает `utc` и заполняет `local`; `None` — часовой пояс компьютера.
    if unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.is_err() {
        return 0; // такой даты для Windows нет
    }
    let days = days_from_civil(local.wYear.into(), local.wMonth.into(), local.wDay.into());
    let time = i64::from(local.wHour) * 3600 + i64::from(local.wMinute) * 60 + i64::from(local.wSecond);
    days * 86_400 + time - unix_secs
}

#[cfg(not(windows))]
fn local_offset_secs(_unix_secs: i64) -> i64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_dates() {
        assert_eq!(wall_clock(0), "чт 1 янв, 00:00");
        // 2026-11-28 18:00 — суббота.
        assert_eq!(wall_clock(1_795_888_800), "сб 28 нояб, 18:00");
        // 2024-02-29 — високосный год.
        assert_eq!(wall_clock(1_709_164_800 + 9 * 3600 + 5 * 60), "чт 29 февр, 09:05");
    }

    #[test]
    fn typed_dates() {
        for text in ["01.01.1970 00:00", "29.02.2024 09:05", "28.02.2026 23:59", "01.03.2026 00:00", "31.12.2027 18:20"] {
            assert_eq!(parse_date(text).map(date_text).as_deref(), Some(text));
        }
        assert_eq!(parse_date("28.11.2026 18:00"), Some(1_795_888_800));
        assert_eq!(parse_date(" 1.1.2027 "), parse_date("01.01.2027 00:00"));
        for bad in ["", "завтра", "31.02.2027", "00.01.2027", "1.13.2027", "1.1.27", "1.1.2027 24:00", "1.1.2027 5", "1.1.2027 1:2 3"] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
    }

    /// Местное время и обратно — и зимой, и летом, в любом часовом поясе.
    #[test]
    fn local_time_there_and_back() {
        for unix in [1_795_888_800, 1_783_000_800, 1_767_225_600, 1_000_000_020] {
            assert_eq!(parse_date_input(&date_input(unix)), Some(unix));
            let shift = to_local(unix) - unix;
            assert!(shift.abs() <= 14 * 3600 && shift % 900 == 0, "странный сдвиг: {shift}");
        }
    }

    #[test]
    fn days_by_the_calendar() {
        let midnight = parse_date_input("15.01.2027").unwrap();
        assert_eq!(days_ago(midnight + 60, midnight + 80_000), "сегодня");
        // Прошло две минуты, но день уже другой.
        assert_eq!(days_ago(midnight - 60, midnight + 60), "вчера");
        assert_eq!(days_ago(midnight - 5 * 86_400, midnight + 60), "5 дн. назад");
        assert_eq!(days_ago(midnight + 60, midnight - 60), "сегодня", "часы перевели назад");
    }

    #[test]
    fn until_times() {
        assert_eq!(until(100, 100), "сейчас");
        assert_eq!(until(100 + 12 * 60, 100), "через 12 мин");
        assert_eq!(until(100 + 5 * 3600, 100), "через 5 ч");
        assert_eq!(until(100 + 2 * 86_400 + 5, 100), "через 2 дн.");
    }

    #[test]
    fn relative_times() {
        assert_eq!(relative_to(1000, 1030), "только что");
        assert_eq!(relative_to(1000, 1000 + 5 * 60), "5 мин назад");
        assert_eq!(relative_to(1000, 1000 + 3 * 3600), "3 ч назад");
        assert_eq!(relative_to(1000, 1000 + 2 * 86_400), "2 дн назад");
        assert_eq!(relative_to(2000, 1000), "только что");
    }
}
