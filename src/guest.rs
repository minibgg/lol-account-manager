//! Аккаунт из клиента League, которого нет в списке: ранг, последние игры и итог сессии.
//!
//! Программа запоминает его ранг, когда видит его в клиенте, и дальше считает от него.
//! Всё лежит только в памяти: в базу такой аккаунт не попадает, пока его не добавят.

use std::collections::HashMap;

use crate::history::{self, Queue, RankPoint, RankedGame};
use crate::riot::AccountSnapshot;
use crate::storage::{Account, AccountId, CachedProfile};

/// Номер такого аккаунта. В базе номера начинаются с 1, поэтому с настоящим не совпадёт.
pub const GUEST_ID: AccountId = 0;

/// Кого видели в клиенте, пока программа работает: PUUID клиента → аккаунт.
/// Зашли в другой аккаунт и вернулись — сессия продолжается.
#[derive(Debug, Default)]
pub struct Guests(HashMap<String, Account>);

impl Guests {
    pub fn get(&self, lcu_puuid: &str) -> Option<&Account> {
        self.0.get(lcu_puuid)
    }

    /// Забыть, что знали. Нужно, когда такой аккаунт удалили из списка: прежние данные о нём —
    /// с того времени, когда его там ещё не было.
    pub fn forget(&mut self, lcu_puuid: &str) {
        self.0.remove(lcu_puuid);
    }

    /// Свежие данные из клиента League. Возвращает аккаунт с историей рангов.
    pub fn record(&mut self, snapshot: AccountSnapshot, now: i64) -> Account {
        let account = self.0.entry(snapshot.puuid.clone()).or_insert_with(|| Account {
            id: GUEST_ID,
            riot_id: snapshot.riot_id.clone(),
            region: snapshot.region,
            puuid: None,
            lcu_puuid: Some(snapshot.puuid.clone()),
            note: String::new(),
            tags: Vec::new(),
            secret_ref: String::new(),
            has_login: false,
            has_password: false,
            created_at: now,
            friend: false,
            ban: None,
            cache: None,
            history: Vec::new(),
            archived_games: 0,
            ranked_games: Vec::new(),
        });
        // Как в базе: новая точка, только если ранг в очереди изменился.
        for queue in Queue::ALL {
            let Some(stats) = queue.stats(&snapshot.ranked) else {
                continue;
            };
            let last = account.history.iter().rfind(|p| p.queue == queue);
            if last.is_none_or(|last| history::has_progress(&last.stats, stats)) {
                account.history.push(RankPoint { queue, taken_at: now, stats: stats.clone() });
            }
        }
        account.riot_id = snapshot.riot_id;
        // Для сессии хватит последних игр: больше двадцати подряд не играют.
        if let Some(games) = &snapshot.matches {
            account.ranked_games = games.iter().rev().filter_map(RankedGame::from_summary).collect();
        }
        // Игры не загрузились — остаются прежние.
        let known = account.cache.take().and_then(|c| c.matches);
        account.cache = Some(CachedProfile {
            profile_icon_id: snapshot.profile_icon_id,
            summoner_level: snapshot.summoner_level,
            ranked: snapshot.ranked,
            matches: snapshot.matches.or(known),
            fetched_at: now,
        });
        account.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::{DataSource, Division, MatchSummary, RankedQueues, RankedStats, Region, RiotId, Tier};

    fn seen(puuid: &str, lp: i32, wins: u32, losses: u32) -> AccountSnapshot {
        AccountSnapshot {
            source: DataSource::Lcu,
            puuid: puuid.into(),
            riot_id: RiotId::parse("Гость#RU1").unwrap(),
            region: Region::Ru,
            profile_icon_id: 1,
            summoner_level: 100,
            ranked: RankedQueues {
                solo: Some(RankedStats { tier: Tier::Gold, division: Division::Two, lp, wins, losses: Some(losses) }),
                flex: None,
            },
            matches: None,
            details: Vec::new(),
        }
    }

    #[test]
    fn counts_the_session_from_the_first_sight() {
        let mut guests = Guests::default();
        let first = guests.record(seen("a", 37, 10, 10), 1_000);
        assert_eq!(first.session(1_000), None, "игр ещё не было");
        // Ранг не изменился — точка не добавляется.
        assert_eq!(guests.record(seen("a", 37, 10, 10), 1_500).history.len(), 1);

        guests.record(seen("a", 56, 11, 10), 3_000);
        let account = guests.record(seen("a", 40, 11, 11), 5_000);
        let session = account.session(5_000).unwrap();
        assert_eq!((session.wins(), session.losses()), (1, 1));
        assert_eq!(session.queues[0].lp, Some(3));
        assert_eq!(account.id, GUEST_ID);
    }

    /// Сыгранное до первой встречи в сессию не входит: сколько LP дали те игры, неизвестно.
    #[test]
    fn earlier_games_are_not_counted() {
        let game = |id: &str, played_at: i64, win: bool| MatchSummary {
            id: id.into(),
            win,
            remake: false,
            queue_id: 420,
            played_at,
            duration_secs: 1_800,
            stats_version: 0,
            me: Default::default(),
        };
        let mut guests = Guests::default();
        let old = game("RU_1", 7_000, true);
        let first = guests.record(AccountSnapshot { matches: Some(vec![old.clone()]), ..seen("a", 37, 10, 10) }, 10_000);
        assert_eq!(first.session(10_000), None);
        let matches = Some(vec![game("RU_2", 11_000, false), old]);
        let account = guests.record(AccountSnapshot { matches, ..seen("a", 20, 10, 11) }, 13_000);
        let session = account.session(13_000).unwrap();
        assert_eq!((session.wins(), session.losses(), session.queues[0].lp), (0, 1, Some(-17)));
        assert_eq!(session.started_at, 11_000);
    }

    #[test]
    fn accounts_do_not_mix_and_the_session_survives_a_switch() {
        let mut guests = Guests::default();
        guests.record(seen("a", 37, 10, 10), 1_000);
        assert_eq!(guests.record(seen("b", 90, 50, 40), 2_000).history.len(), 1);
        let back = guests.record(seen("a", 57, 11, 10), 3_000);
        assert_eq!(back.session(3_000).unwrap().queues[0].lp, Some(20));
        assert!(guests.get("нет такого").is_none());
        guests.forget("a");
        assert!(guests.get("a").is_none() && guests.get("b").is_some());
    }
}
