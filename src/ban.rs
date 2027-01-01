//! Бан аккаунта: до какого времени в него не зайти.
//!
//! Riot API о банах не сообщает. Зато они есть в данных входа (`userinfo`), которые отдают
//! локальные API клиента League и Riot Client, — но только для аккаунта, в который вошли на
//! этом компьютере. Поэтому бан запоминаем в базе и дальше отсчитываем срок сами; если клиент
//! о бане не сказал, срок вписывают вручную в форме «Изменить».
//!
//! В `userinfo` лежат баны во всех играх Riot сразу, у каждого — своя область (`scope`):
//! `ares` — это VALORANT. Нас касаются только League и баны на все игры.
//!
//! В том же ответе есть личные данные владельца. Берём из него только PUUID, Riot ID и баны,
//! сам ответ никуда не записываем.
//!
//! Чистые функции без базы и сети — их легко проверить тестами.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Deserializer, Serialize};

use crate::riot::RiotId;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Вечный бан приходит со сроком «до 3000 года». Всё, что дольше 50 лет, — навсегда.
const FOREVER: i64 = 50 * 365 * DAY;
/// Тот же бан перезаписываем (чтобы обновить «проверено …») не чаще этого.
const RECHECK: i64 = 10 * MINUTE;
/// Области, баны в которых закрывают вход в League.
const SCOPES: [&str; 3] = ["lol", "riot", ""];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ban {
    /// Когда закончится (unix-время, секунды); `None` — навсегда.
    pub until: Option<i64>,
    /// Код причины от Riot («UNSUPPORTED_THIRD_PARTY_TOOLS»); пусто — неизвестна.
    #[serde(default)]
    pub reason: String,
    /// Когда о бане узнали или проверили его последний раз.
    pub checked_at: i64,
    /// Вписан вручную, а не прочитан из клиента.
    #[serde(default)]
    pub manual: bool,
}

/// Что сделать с баном при сохранении формы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BanChange {
    /// Не трогать.
    Keep,
    /// Записать этот (`None` — бана нет).
    Set(Option<Ban>),
}

impl Ban {
    pub fn is_active(&self, now: i64) -> bool {
        self.until.is_none_or(|until| until > now)
    }

    /// Для плашки в списке: «бан 6д 4ч», «бан 40м», «бан навсегда».
    pub fn short_label(&self, now: i64) -> String {
        match self.until {
            None => "бан навсегда".into(),
            Some(until) => format!("бан {}", left(until - now, ["д", "ч", "м"], "")),
        }
    }

    /// Для панели: «ещё 6 дн 4 ч», «навсегда».
    pub fn long_label(&self, now: i64) -> String {
        match self.until {
            None => "навсегда".into(),
            Some(until) => format!("ещё {}", left(until - now, ["дн", "ч", "мин"], " ")),
        }
    }

    /// Причина словами; незнакомый код — как есть. `None` — неизвестна.
    pub fn reason_text(&self) -> Option<&str> {
        let has = |part: &str| self.reason.contains(part);
        match self.reason.as_str() {
            "" => None,
            _ if has("THIRD_PARTY") || has("SCRIPT") => Some("сторонние программы"),
            code => Some(code),
        }
    }
}

/// «6 дн 4 ч», «4 ч 10 мин», «40 мин»: две старшие единицы, нулевую вторую не пишем.
/// Минуты — с округлением вверх, чтобы не было «0 мин».
pub fn left(secs: i64, [d, h, m]: [&str; 3], gap: &str) -> String {
    let minutes = (secs.max(1) + MINUTE - 1) / MINUTE;
    let (days, hours, mins) = (minutes / (24 * 60), minutes / 60 % 24, minutes % 60);
    let (first, second) = match (days, hours) {
        (0, 0) => ((mins, m), (0, m)),
        (0, _) => ((hours, h), (mins, m)),
        _ => ((days, d), (hours, h)),
    };
    let mut text = format!("{}{gap}{}", first.0, first.1);
    if second.0 > 0 {
        text.push_str(&format!(" {}{gap}{}", second.0, second.1));
    }
    text
}

/// Активный бан аккаунта (закончившийся — всё равно что его нет).
pub fn active(ban: Option<&Ban>, now: i64) -> Option<&Ban> {
    ban.filter(|ban| ban.is_active(now))
}

/// Что записать после проверки в клиенте. `None` — ничего не менять.
///
/// Вписанный вручную бан ответ «бана нет» не стирает: его для того и вписали, что клиент
/// о нём не сообщил.
pub fn after_check(known: Option<&Ban>, found: Option<Ban>) -> Option<Option<Ban>> {
    match (known, found) {
        (Some(known), Some(found)) => {
            let same = known.until == found.until && known.reason == found.reason && !known.manual;
            (!same || found.checked_at - known.checked_at >= RECHECK).then_some(Some(found))
        }
        (None, Some(found)) => Some(Some(found)),
        (Some(known), None) => (!known.manual).then_some(None),
        (None, None) => None,
    }
}

/// Кто вошёл в клиент и забанен ли он.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginInfo {
    pub puuid: String,
    pub riot_id: RiotId,
    pub ban: Option<Ban>,
}

/// `null` в JSON — то же, что поля нет.
fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct UserInfo {
    sub: String,
    acct: Acct,
    #[serde(default, deserialize_with = "or_default")]
    ban: BanData,
}

#[derive(Deserialize)]
struct Acct {
    game_name: String,
    tag_line: String,
}

#[derive(Default, Deserialize)]
struct BanData {
    #[serde(default, deserialize_with = "or_default")]
    restrictions: Vec<Restriction>,
}

#[derive(Deserialize)]
struct Restriction {
    #[serde(rename = "type", default, deserialize_with = "or_default")]
    kind: String,
    #[serde(default, deserialize_with = "or_default")]
    reason: String,
    #[serde(default, deserialize_with = "or_default")]
    scope: String,
    #[serde(default, deserialize_with = "or_default")]
    dat: RestrictionData,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestrictionData {
    #[serde(default, deserialize_with = "or_default")]
    expiration_millis: Option<i64>,
}

impl Restriction {
    /// Бан в League, который ещё не кончился. Ограничения чата и прочее — не бан.
    fn ban(&self, now: i64) -> Option<Ban> {
        if !self.kind.ends_with("_BAN") || !SCOPES.contains(&self.scope.to_lowercase().as_str()) {
            return None;
        }
        let until = match self.dat.expiration_millis {
            _ if self.kind.starts_with("PERMA") => None,
            // Временный без срока: конец неизвестен — не выдумываем, срок впишут вручную.
            None | Some(0) => return None,
            Some(millis) => Some(millis / 1000).filter(|until| until - now < FOREVER),
        };
        let ban = Ban { until, reason: self.reason.clone(), checked_at: now, manual: false };
        ban.is_active(now).then_some(ban)
    }
}

/// Разбирает `userInfo`: клиент League отдаёт его как JWT, Riot Client — как обычный JSON.
/// `None` — ответ не разобрать.
pub fn parse_user_info(text: &str, now: i64) -> Option<LoginInfo> {
    let decoded;
    let json: &[u8] = if text.trim_start().starts_with('{') {
        text.as_bytes()
    } else {
        // JWT — «заголовок.данные.подпись»; подпись не проверяем: ответ пришёл с 127.0.0.1.
        decoded = URL_SAFE_NO_PAD.decode(text.split('.').nth(1)?.trim_end_matches('=')).ok()?;
        &decoded
    };
    let info: UserInfo = serde_json::from_slice(json).ok()?;
    // Банов несколько — важен тот, что кончится последним (навсегда — позже любого).
    let ban = info
        .ban
        .restrictions
        .iter()
        .filter_map(|r| r.ban(now))
        .max_by_key(|ban| ban.until.unwrap_or(i64::MAX));
    Some(LoginInfo {
        puuid: info.sub,
        riot_id: RiotId { game_name: info.acct.game_name, tag_line: info.acct.tag_line },
        ban,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_290_000;

    fn restriction(kind: &str, scope: &str, expiration: &str) -> String {
        format!(r#"{{"type":"{kind}","reason":"R","scope":"{scope}","dat":{{"expirationMillis":{expiration},"gameData":{{}}}}}}"#)
    }

    fn user_info(restrictions: &[String]) -> String {
        format!(
            r#"{{"sub":"p-1","acct":{{"game_name":"Имя","tag_line":"RU1"}},"ban":{{"restrictions":[{}]}}}}"#,
            restrictions.join(",")
        )
    }

    fn found(restrictions: &[String]) -> Option<Ban> {
        parse_user_info(&user_info(restrictions), NOW).expect("ответ разобран").ban
    }

    fn ban(until: Option<i64>) -> Ban {
        Ban { until, reason: "R".into(), checked_at: NOW, manual: false }
    }

    #[test]
    fn reads_league_bans_only() {
        let week = NOW + 7 * DAY;
        let time = |scope| restriction("TIME_BAN", scope, &format!("{}", week * 1000));
        assert_eq!(found(&[time("lol")]), Some(ban(Some(week))));
        assert_eq!(found(&[time("riot")]), Some(ban(Some(week))));
        // Вечный бан в VALORANT (так он выглядит у живого клиента) League не касается.
        let valorant = restriction("PERMANENT_BAN", "ares", "32503723200000");
        assert_eq!(found(std::slice::from_ref(&valorant)), None);
        assert_eq!(found(&[valorant, time("lol")]), Some(ban(Some(week))));
        assert_eq!(found(&[restriction("TEXT_CHAT_RESTRICTION", "lol", "32503723200000")]), None, "чат — не бан");
        assert_eq!(found(&[restriction("TIME_BAN", "lol", &format!("{}", (NOW - 1) * 1000))]), None, "кончился");
        assert_eq!(found(&[restriction("TIME_BAN", "lol", "null")]), None, "срок неизвестен");
        assert_eq!(found(&[]), None);
    }

    #[test]
    fn permanent_ban_has_no_end_and_wins() {
        for end in ["32503723200000", "null", "0"] {
            assert_eq!(found(&[restriction("PERMANENT_BAN", "lol", end)]), Some(ban(None)), "{end}");
        }
        let time = restriction("TIME_BAN", "lol", &format!("{}", (NOW + DAY) * 1000));
        assert_eq!(found(&[restriction("PERMANENT_BAN", "lol", "null"), time]), Some(ban(None)));
    }

    #[test]
    fn reads_json_and_jwt() {
        let json = user_info(&[]);
        let jwt = format!("e30.{}.sign", URL_SAFE_NO_PAD.encode(&json));
        let info = parse_user_info(&json, NOW).unwrap();
        assert_eq!((info.puuid.as_str(), info.riot_id.to_string()), ("p-1", "Имя#RU1".to_string()));
        assert_eq!(parse_user_info(&jwt, NOW), Some(info));
        assert!(parse_user_info(r#"{"sub":"p","acct":{"game_name":"a","tag_line":"b"},"ban":null}"#, NOW).is_some());
        for bad in ["", "мусор", "a.b.c", "{}"] {
            assert_eq!(parse_user_info(bad, NOW), None, "{bad}");
        }
    }

    #[test]
    fn labels() {
        let label = |secs| {
            let ban = ban(Some(NOW + secs));
            (ban.short_label(NOW), ban.long_label(NOW))
        };
        let both = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(label(6 * DAY + 4 * HOUR), both("бан 6д 4ч", "ещё 6 дн 4 ч"));
        assert_eq!(label(14 * DAY), both("бан 14д", "ещё 14 дн"));
        assert_eq!(label(4 * HOUR + 10 * MINUTE), both("бан 4ч 10м", "ещё 4 ч 10 мин"));
        assert_eq!(label(40 * MINUTE), both("бан 40м", "ещё 40 мин"));
        assert_eq!(label(1), both("бан 1м", "ещё 1 мин"));
        assert_eq!((ban(None).short_label(NOW), ban(None).long_label(NOW)), both("бан навсегда", "навсегда"));
    }

    #[test]
    fn active_until_the_very_end() {
        let (time, forever) = (ban(Some(NOW)), ban(None));
        assert!(active(Some(&time), NOW - 1).is_some());
        assert!(active(Some(&time), NOW).is_none());
        assert!(active(Some(&forever), i64::MAX).is_some());
        assert!(active(None, NOW).is_none());
    }

    #[test]
    fn check_result_replaces_what_we_knew() {
        let known = ban(Some(NOW + DAY));
        let later = |secs| Ban { checked_at: NOW + secs, ..known.clone() };
        let manual = Ban { manual: true, ..known.clone() };
        assert_eq!(after_check(None, Some(known.clone())), Some(Some(known.clone())));
        assert_eq!(after_check(Some(&known), Some(later(60))), None, "только что записали");
        assert_eq!(after_check(Some(&known), Some(later(RECHECK))), Some(Some(later(RECHECK))));
        assert_eq!(after_check(Some(&manual), Some(known.clone())), Some(Some(known.clone())));
        assert_eq!(after_check(Some(&known), None), Some(None), "бан сняли");
        assert_eq!(after_check(Some(&manual), None), None, "вписан вручную — остаётся");
        assert_eq!(after_check(None, None), None);
    }

    #[test]
    fn reasons() {
        let text = |code: &str| Ban { reason: code.into(), ..ban(None) }.reason_text().map(str::to_string);
        assert_eq!(text(""), None);
        assert_eq!(text("UNSUPPORTED_THIRD_PARTY_TOOLS"), Some("сторонние программы".into()));
        assert_eq!(text("SOMETHING_NEW"), Some("SOMETHING_NEW".into()));
    }
}
