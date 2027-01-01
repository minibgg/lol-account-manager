//! Карточки наказаний: за что наказали аккаунт и какие сообщения Riot к этому приложил.
//!
//! Карточку отдаёт только клиент League и только для аккаунта, в который вошли. Прошлые
//! карточки посмотреть негде, поэтому каждую увиденную запоминаем в базе.
//!
//! У функции клиента три версии (`/lol-player-behavior/v1..v3`), поля в них называются
//! по-разному, а вид ответа v3 клиент не описывает. Поэтому карточку ищем в ответе по
//! знакомым полям, а не по строгой схеме. Переписка личная: в лог её не пишем.
//!
//! Чистые функции без базы и сети — их легко проверить тестами.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Сообщения из одной игры, за которую наказали.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameChat {
    /// Номер игры без сервера; `None` — неизвестно, из какой игры эти сообщения.
    pub game_id: Option<i64>,
    pub before: Vec<String>,
    pub during: Vec<String>,
    pub after: Vec<String>,
}

impl GameChat {
    /// Сообщения по порядку: когда написано и текст.
    pub fn messages(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let stages = [("до игры", &self.before), ("в игре", &self.during), ("после", &self.after)];
        stages.into_iter().flat_map(|(stage, list)| list.iter().map(move |text| (stage, text.as_str())))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Penalty {
    /// Номер карточки; пусто — Riot его не прислал.
    pub id: String,
    /// Вид наказания, код Riot.
    pub kind: String,
    /// Причина, код Riot.
    pub reason: String,
    /// Когда закончится (unix-время, секунды); `None` — срок не во времени или неизвестен.
    pub until: Option<i64>,
    /// На сколько игр наказали; 0 — не на игры.
    pub games: i64,
    /// Игры, за которые наказали, и сообщения из них.
    pub chats: Vec<GameChat>,
    /// Текст от Riot.
    pub riot_text: String,
    /// Когда программа увидела карточку впервые.
    pub saved_at: i64,
}

impl Penalty {
    pub fn kind_text(&self) -> &str {
        match self.kind.to_uppercase() {
            kind if kind.is_empty() => "наказание",
            kind if kind.contains("CHAT") => "ограничение чата",
            kind if kind.contains("BAN") => "бан",
            _ => &self.kind,
        }
    }

    pub fn messages_count(&self) -> usize {
        self.chats.iter().map(|c| c.messages().count()).sum()
    }

    /// Та же карточка. Номер в разных версиях функции может не совпасть — тогда судим по
    /// играм: дважды за одни и те же игры одинаково не наказывают.
    fn is_same(&self, other: &Self) -> bool {
        if !self.id.is_empty() && self.id == other.id {
            return true;
        }
        let games = |p: &Self| p.chats.iter().filter_map(|c| c.game_id).collect::<Vec<_>>();
        let ours = games(self);
        if ours.is_empty() && games(other).is_empty() {
            let no_id = self.id.is_empty() || other.id.is_empty();
            return no_id && self.kind == other.kind && self.until == other.until;
        }
        self.kind == other.kind && ours == games(other)
    }
}

/// Добавить найденные карточки к известным, новые — в начало. Возвращает true, если
/// список изменился. Сообщения, которые уже есть, пустым ответом не стираем.
pub fn merge(known: &mut Vec<Penalty>, found: Vec<Penalty>) -> bool {
    let mut changed = false;
    for mut card in found {
        let Some(old) = known.iter_mut().find(|k| k.is_same(&card)) else {
            known.insert(0, card);
            changed = true;
            continue;
        };
        card.saved_at = old.saved_at;
        if card.id.is_empty() {
            card.id.clone_from(&old.id);
        }
        if card.messages_count() < old.messages_count() {
            card.chats.clone_from(&old.chats);
        }
        if card != *old {
            *old = card;
            changed = true;
        }
    }
    changed
}

/// Все карточки из ответа клиента, как бы глубоко они ни лежали.
pub fn parse(answer: &Value, now: i64) -> Vec<Penalty> {
    let mut list = Vec::new();
    collect(answer, now, &mut list);
    list
}

fn collect(value: &Value, now: i64, list: &mut Vec<Penalty>) {
    /// Хотя бы одно из этих полей есть у карточки любой версии.
    const MARKS: [&str; 4] = ["punishmentType", "punishmentReason", "punishedForReformCardChatLogs", "chatLogs"];
    match value {
        Value::Object(map) if MARKS.iter().any(|key| map.contains_key(*key)) => list.extend(card(value, now)),
        Value::Object(map) => map.values().for_each(|v| collect(v, now, list)),
        Value::Array(items) => items.iter().for_each(|v| collect(v, now, list)),
        _ => {}
    }
}

/// Число; клиент иногда присылает его строкой.
fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

fn texts(value: &Value) -> Vec<String> {
    let lines = value.as_array().into_iter().flatten().filter_map(Value::as_str);
    lines.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// `None` — карточка пустая: наказания нет.
fn card(value: &Value, now: i64) -> Option<Penalty> {
    let text = |keys: &[&str]| {
        let found = keys.iter().filter_map(|key| value[*key].as_str()).map(str::trim).find(|s| !s.is_empty());
        found.unwrap_or_default().to_string()
    };
    let until = ["punishedUntilDateMillis", "timeWhenPunishmentExpires"]
        .iter()
        .filter_map(|key| number(&value[*key]))
        .find(|n| *n > 0)
        // Единицы во второй версии поля не подписаны: миллисекунды узнаём по величине.
        .map(|n| if n > 100_000_000_000 { n / 1000 } else { n });

    let ids: Vec<i64> = ["punishedForGameIds", "gameIds"]
        .iter()
        .filter_map(|key| value[*key].as_array())
        .flatten()
        .filter_map(number)
        .filter(|id| *id > 0)
        .collect();
    let mut chats: Vec<GameChat> = value["punishedForReformCardChatLogs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|log| GameChat {
            game_id: None,
            before: texts(&log["preGameChatLogs"]),
            during: texts(&log["inGameChatLogs"]),
            after: texts(&log["postGameChatLogs"]),
        })
        .collect();
    // В первой версии переписка одним списком, без деления на «до» и «после».
    let plain = texts(&value["chatLogs"]);
    if chats.is_empty() && !plain.is_empty() {
        chats.push(GameChat { during: plain, ..GameChat::default() });
    }
    if chats.len() == ids.len() {
        for (chat, id) in chats.iter_mut().zip(&ids) {
            chat.game_id = Some(*id);
        }
    } else {
        // Чья переписка из какой игры, неизвестно — не выдумываем: игры отдельно.
        chats.retain(|chat| chat.messages().next().is_some());
        chats.extend(ids.iter().map(|id| GameChat { game_id: Some(*id), ..GameChat::default() }));
    }

    let id = value["id"].as_str().map(str::to_string).or_else(|| number(&value["id"]).map(|n| n.to_string()));
    let penalty = Penalty {
        id: id.filter(|id| id != "0").unwrap_or_default(),
        kind: text(&["punishmentType"]),
        reason: text(&["punishmentReason", "reason"]),
        until,
        games: number(&value["punishmentLengthGames"]).unwrap_or(0).max(0),
        chats,
        riot_text: text(&["playerFacingMessage"]),
        saved_at: now,
    };
    let empty = penalty.kind.is_empty() && penalty.reason.is_empty() && penalty.chats.is_empty();
    (!empty).then_some(penalty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn v2() -> Value {
        json!({
            "id": 77, "punishmentType": "CHAT_RESTRICTION", "punishmentReason": "VERBAL_ABUSE",
            "punishedUntilDateMillis": (NOW + 500) * 1000, "punishmentLengthMillis": 1, "punishmentLengthGames": 0,
            "punishedForReformCardChatLogs": [
                {"preGameChatLogs": ["раз"], "inGameChatLogs": ["два", " "], "postGameChatLogs": ["три"]},
                {"preGameChatLogs": [], "inGameChatLogs": ["четыре"], "postGameChatLogs": null}
            ],
            "punishedForGameIds": [11, 22], "playerFacingMessage": "текст"
        })
    }

    #[test]
    fn second_version_keeps_games_and_stages() {
        let list = parse(&v2(), NOW);
        assert_eq!(list.len(), 1);
        let card = &list[0];
        assert_eq!((card.id.as_str(), card.until, card.kind_text()), ("77", Some(NOW + 500), "ограничение чата"));
        assert_eq!(card.chats[0].messages().collect::<Vec<_>>(), [("до игры", "раз"), ("в игре", "два"), ("после", "три")]);
        assert_eq!(card.chats.iter().map(|c| c.game_id).collect::<Vec<_>>(), [Some(11), Some(22)]);
        assert_eq!(card.messages_count(), 4);
    }

    /// Вид ответа v3 неизвестен: карточка находится и в списке, и в словаре.
    #[test]
    fn cards_are_found_at_any_depth() {
        assert_eq!(parse(&json!([v2()]), NOW).len(), 1);
        assert_eq!(parse(&json!({"cards": {"77": v2()}}), NOW).len(), 1);
        assert_eq!(parse(&json!({}), NOW), []);
        assert_eq!(parse(&json!({"errorCode": "RPC_ERROR", "message": "Not found"}), NOW), []);
        let empty = json!({"id": 0, "punishmentType": "", "reason": "", "chatLogs": [], "gameIds": []});
        assert_eq!(parse(&empty, NOW), [], "наказания нет");
    }

    #[test]
    fn first_version_does_not_guess_the_game() {
        let answer = json!({
            "id": 5, "punishmentType": "CHAT_RESTRICTION", "reason": "R", "timeWhenPunishmentExpires": NOW,
            "punishmentLengthGames": 10, "chatLogs": ["раз", "два"], "gameIds": [11, 22]
        });
        let card = parse(&answer, NOW).remove(0);
        assert_eq!((card.until, card.games, card.messages_count()), (Some(NOW), 10, 2));
        assert_eq!(card.chats.iter().map(|c| c.game_id).collect::<Vec<_>>(), [None, Some(11), Some(22)]);
    }

    #[test]
    fn merge_adds_once_and_never_loses_messages() {
        let mut known = Vec::new();
        assert!(merge(&mut known, parse(&v2(), NOW)));
        assert!(!merge(&mut known, parse(&v2(), NOW + 60)), "та же карточка — записывать нечего");

        let mut silent = v2();
        silent["punishedForReformCardChatLogs"] = json!([]);
        assert!(!merge(&mut known, parse(&silent, NOW + 60)));
        assert_eq!((known[0].messages_count(), known[0].saved_at), (4, NOW));

        let mut other = v2();
        other["id"] = json!(78);
        other["punishedForGameIds"] = json!([33, 44]);
        assert!(merge(&mut known, parse(&other, NOW + 90)));
        assert_eq!(known.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["78", "77"], "новые первыми");
    }

    #[test]
    fn saved_card_reads_back() {
        let list = parse(&v2(), NOW);
        let json = serde_json::to_string(&list).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Penalty>>(&json).unwrap(), list);
    }
}
