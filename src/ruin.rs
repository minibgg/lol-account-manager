//! Пометки «руина?» и «протащили» в «Подробностях игры»: кто сыграл настолько плохо, что
//! игра, скорее всего, проиграна из-за него («руина?») или выиграна вопреки ему («протащили»).
//!
//! Помечаем не больше одного игрока в команде — будь то союзник, соперник или сам владелец
//! аккаунта. Признаки у обеих команд одни и те же, их два:
//! - «кормил»: смертей много — и по счёту, и за минуту игры, — а KDA низкий;
//! - «похоже, вышел»: уровень намного ниже, чем у любого другого в игре.
//!
//! Пороги проверены по архиву в 1900 игр 5×5: такой игрок нашёлся больше чем в каждой третьей
//! проигравшей команде, а команды с ним проигрывали в девяти играх из десяти. Это
//! всё равно догадка: отличить тролля от неудачной игры цифры не могут, поэтому в окне
//! стоит «вероятно» и знак вопроса.
//!
//! Чистые функции без базы и окна — их легко проверить тестами.

use crate::riot::{MatchDetails, PlayerLine, TeamDetails};

/// Очереди, в которых ищем: 5×5 в Ущелье призывателей. В ARAM, URF и Арене умирают
/// намного чаще — там эти пороги ничего не значат.
const QUEUES: [i32; 8] = [400, 420, 430, 440, 480, 490, 700, 710];
/// Игры короче не оцениваем: в них мало что успевает произойти.
const MIN_DURATION_SECS: u32 = 15 * 60;

/// «Кормил»: смертей не меньше этого…
const MIN_DEATHS: u32 = 8;
/// …в среднем хотя бы одна за столько секунд…
const SECS_PER_DEATH: u32 = 3 * 60;
/// …и KDA ниже этого.
const MAX_KDA: f32 = 0.8;

/// «Похоже, вышел»: уровень хотя бы на столько ниже, чем у любого другого в игре.
/// Саппорты и проигравшие линию отстают меньше.
const LEVELS_BEHIND: u32 = 5;

/// Участие в убийствах называем причиной, если оно ниже такой доли от среднего у остальных.
const LOW_PARTICIPATION: f32 = 0.65;
/// Отставание по золоту от оппонента называем причиной, начиная с этого.
const LANE_GOLD: u32 = 1_000;

/// Тот, кто сыграл хуже всех: вероятный виновник поражения или тот, кого протащили.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ruin {
    /// Номер игрока в [`TeamDetails::players`].
    pub player: usize,
    /// Его команда победила: это «протащили», а не «руина?».
    pub won: bool,
    /// Почему он — для подсказки, каждая причина отдельной строкой.
    pub reasons: Vec<String>,
}

/// Кого пометить в команде `team`. `None` — такого нет или игру не оцениваем: ремейк,
/// слишком короткая, не 5×5 в Ущелье, победитель неизвестен.
pub fn find(team: &TeamDetails, details: &MatchDetails) -> Option<Ruin> {
    let rated = QUEUES.contains(&details.queue_id)
        && !details.remake
        && details.duration_secs >= MIN_DURATION_SECS
        && details.teams.len() == 2
        && details.teams.iter().all(|t| t.players.len() == 5);
    if !rated {
        return None;
    }
    let rivals = details.teams.iter().find(|t| t.win != team.win)?;
    (0..team.players.len())
        .map(|index| Suspect::new(index, team, rivals, details.duration_secs))
        .filter(|suspect| suspect.fed() || suspect.left())
        // Подходят двое — берём того, у кого хуже KDA, а при равном — больше смертей.
        .min_by(|a, b| {
            let (a, b) = (&a.player.stats, &b.player.stats);
            a.kda_ratio().total_cmp(&b.kda_ratio()).then(b.deaths.cmp(&a.deaths))
        })
        .map(|suspect| Ruin { player: suspect.index, won: team.win, reasons: suspect.reasons() })
}

/// Игрок и те, с кем его сравниваем.
struct Suspect<'a> {
    /// Номер в своей команде.
    index: usize,
    player: &'a PlayerLine,
    /// Остальные четверо в его команде.
    allies: Vec<&'a PlayerLine>,
    rivals: &'a TeamDetails,
    /// Убийства его команды.
    team_kills: u32,
    duration_secs: u32,
}

impl<'a> Suspect<'a> {
    fn new(index: usize, team: &'a TeamDetails, rivals: &'a TeamDetails, duration_secs: u32) -> Self {
        Self {
            index,
            player: &team.players[index],
            allies: team.players.iter().enumerate().filter(|(i, _)| *i != index).map(|(_, p)| p).collect(),
            rivals,
            team_kills: team.kills(),
            duration_secs,
        }
    }

    /// Остальные девять игроков.
    fn others(&self) -> impl Iterator<Item = &'a PlayerLine> {
        self.allies.iter().copied().chain(&self.rivals.players)
    }

    /// Сколько смертей в среднем у остальных в команде.
    fn allies_deaths(&self) -> f32 {
        average(self.allies.iter().map(|p| p.stats.deaths as f32))
    }

    /// «Кормил».
    fn fed(&self) -> bool {
        let stats = &self.player.stats;
        stats.deaths >= MIN_DEATHS
            && stats.deaths * SECS_PER_DEATH >= self.duration_secs
            && stats.kda_ratio() < MAX_KDA
    }

    /// Самый низкий уровень среди остальных девяти.
    fn lowest_level(&self) -> u32 {
        self.others().map(|p| p.stats.champ_level).min().unwrap_or(0)
    }

    /// «Похоже, вышел». Уровень 0 — неизвестен (старая запись архива).
    fn left(&self) -> bool {
        let level = self.player.stats.champ_level;
        level > 0 && level + LEVELS_BEHIND <= self.lowest_level()
    }

    /// На сколько золота отстал от соперника на той же позиции. `None` — позиция
    /// неизвестна или на ней не по одному игроку: клиент League иногда путает линии.
    fn behind_in_lane(&self) -> Option<u32> {
        let position = &self.player.stats.position;
        if position.is_empty() || self.allies.iter().any(|p| p.stats.position == *position) {
            return None;
        }
        let rivals: Vec<&PlayerLine> = self.rivals.players.iter().filter(|p| p.stats.position == *position).collect();
        let [rival] = rivals[..] else {
            return None;
        };
        Some(rival.stats.gold.saturating_sub(self.player.stats.gold))
    }

    fn reasons(&self) -> Vec<String> {
        let stats = &self.player.stats;
        let mut reasons = Vec::new();
        if self.left() {
            reasons.push(format!(
                "Похоже, вышел из игры: уровень {}, у остальных не ниже {}",
                stats.champ_level,
                self.lowest_level()
            ));
        }
        if self.fed() {
            let place = if self.others().all(|p| p.stats.deaths < stats.deaths) {
                " — больше всех в игре"
            } else if self.allies.iter().all(|p| p.stats.deaths < stats.deaths) {
                " — больше всех в команде"
            } else {
                ""
            };
            reasons.push(format!(
                "{}{place}, у остальных в среднем {:.1}",
                deaths_count(stats.deaths),
                self.allies_deaths()
            ));
        }
        let share = |p: &PlayerLine| p.kill_participation(self.team_kills).unwrap_or(0.0);
        let (mine, others) = (share(self.player), average(self.allies.iter().map(|p| share(p))));
        if mine < LOW_PARTICIPATION * others {
            reasons.push(format!("Участие в убийствах {mine:.0}%, у остальных в среднем {others:.0}%"));
        }
        if let Some(gold) = self.behind_in_lane().filter(|gold| *gold >= LANE_GOLD) {
            reasons.push(format!("−{:.1}k золота против оппонента по линии", gold as f32 / 1000.0));
        }
        reasons
    }
}

/// Среднее; для пустого списка — 0.
fn average(values: impl ExactSizeIterator<Item = f32>) -> f32 {
    let count = values.len().max(1) as f32;
    values.sum::<f32>() / count
}

/// «8 смертей», «21 смерть», «22 смерти».
fn deaths_count(n: u32) -> String {
    let word = match (n % 10, n % 100) {
        (_, 11..=14) => "смертей",
        (1, _) => "смерть",
        (2..=4, _) => "смерти",
        _ => "смертей",
    };
    format!("{n} {word}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::PlayerStats;

    /// (позиция, убийства, смерти, помощь, уровень, золото)
    type Line = (&'static str, u32, u32, u32, u32, u32);

    fn team(win: bool, lines: [Line; 5]) -> TeamDetails {
        let players = lines.map(|(position, kills, deaths, assists, champ_level, gold)| PlayerLine {
            riot_id: None,
            is_me: false,
            stats: PlayerStats {
                position: position.into(),
                kills,
                deaths,
                assists,
                champ_level,
                gold,
                ..Default::default()
            },
        });
        TeamDetails { win, towers: 0, dragons: 0, barons: 0, players: players.into() }
    }

    /// Проигранная игра 28:14, в которой мидер (третий в первой команде) сыграл 2/11/3.
    fn game() -> MatchDetails {
        MatchDetails {
            id: "RU_1".into(),
            queue_id: 420,
            played_at: 0,
            duration_secs: 1694,
            remake: false,
            version: 0,
            teams: vec![
                team(false, [
                    ("top", 4, 7, 3, 15, 10_900),
                    ("jungle", 7, 5, 8, 15, 12_100),
                    ("middle", 2, 11, 3, 14, 8_300),
                    ("bottom", 6, 7, 5, 14, 12_300),
                    ("utility", 1, 7, 12, 12, 7_400),
                ]),
                team(true, [
                    ("top", 8, 4, 6, 17, 13_200),
                    ("jungle", 7, 5, 13, 16, 12_700),
                    ("middle", 12, 3, 9, 17, 12_900),
                    ("bottom", 9, 3, 8, 16, 14_200),
                    ("utility", 1, 5, 22, 13, 8_600),
                ]),
            ],
        }
    }

    const MID: usize = 2;

    fn mid(game: &mut MatchDetails) -> &mut PlayerStats {
        &mut game.teams[0].players[MID].stats
    }

    /// Кого пометили в команде с таким номером.
    fn found(game: &MatchDetails, team: usize) -> Option<usize> {
        find(&game.teams[team], game).map(|ruin| ruin.player)
    }

    fn reasons(game: &MatchDetails) -> Vec<String> {
        find(&game.teams[0], game).expect("в команде есть вероятный виновник").reasons
    }

    #[test]
    fn feeding_player_is_found_with_reasons() {
        let game = game();
        assert_eq!(found(&game, 0), Some(MID));
        assert_eq!(
            reasons(&game),
            [
                "11 смертей — больше всех в игре, у остальных в среднем 6.5",
                "Участие в убийствах 25%, у остальных в среднем 58%",
                "−4.6k золота против оппонента по линии",
            ]
        );
    }

    #[test]
    fn same_play_is_ruin_in_a_loss_and_carried_in_a_win() {
        let mut game = game();
        assert_eq!(found(&game, 1), None, "победители");
        // Выиграл владелец аккаунта — виновник у соперников (их команда вторая).
        game.teams.swap(0, 1);
        assert_eq!((found(&game, 0), found(&game, 1)), (None, Some(MID)));
        let ruin = find(&game.teams[1], &game).unwrap();
        assert!(!ruin.won);
        // Сыграл так же, но команда победила: причины те же, а метка другая.
        game.teams[0].win = false;
        game.teams[1].win = true;
        assert_eq!(find(&game.teams[1], &game), Some(Ruin { won: true, ..ruin }));
        assert_eq!(found(&game, 0), None, "проигравшие сыграли ровно");
    }

    /// Каждый порог «кормил» — ровно на границе: шаг дальше, и пометки уже нет.
    #[test]
    fn every_feeding_threshold_matters() {
        // (смерти, убийства + помощь, смерти союзников, секунд)
        let marked = |deaths, helped, allies: [u32; 4], duration_secs| {
            let mut game = game();
            game.duration_secs = duration_secs;
            let others = [0, 1, 3, 4];
            for (index, deaths) in others.into_iter().zip(allies) {
                game.teams[0].players[index].stats.deaths = deaths;
            }
            let mid = mid(&mut game);
            (mid.kills, mid.deaths, mid.assists) = (0, deaths, helped);
            found(&game, 0) == Some(MID)
        };
        // Не меньше 8 смертей.
        assert!(marked(8, 3, [4; 4], 1080));
        assert!(!marked(7, 3, [4; 4], 1080));
        // Сколько умирали остальные, не важно: у них может быть и столько же.
        assert!(marked(12, 3, [12; 4], 1694));
        // Хотя бы одна смерть в три минуты: 11 смертей — это 33 минуты.
        assert!(marked(11, 3, [5; 4], 1980));
        assert!(!marked(11, 3, [5; 4], 1981));
        // KDA ниже 0.8.
        assert!(marked(10, 7, [5; 4], 1694));
        assert!(!marked(10, 8, [5; 4], 1694));
    }

    #[test]
    fn player_who_left_is_found_by_level() {
        let mut game = game();
        let level = |game: &mut MatchDetails, level| {
            let mid = mid(game);
            (mid.kills, mid.deaths, mid.assists, mid.champ_level) = (0, 1, 0, level);
        };
        // Самый низкий уровень у остальных — 12 (саппорт).
        level(&mut game, 7);
        assert_eq!(found(&game, 0), Some(MID));
        assert_eq!(reasons(&game)[0], "Похоже, вышел из игры: уровень 7, у остальных не ниже 12");
        assert!(!reasons(&game).iter().any(|r| r.contains("смерт")), "одна смерть — не причина");
        level(&mut game, 8);
        assert_eq!(found(&game, 0), None, "отстал всего на 4 уровня");
        level(&mut game, 0);
        assert_eq!(found(&game, 0), None, "уровень неизвестен");
    }

    /// Подходят двое — помечаем одного: с худшим KDA, а при равном — с большим числом смертей.
    #[test]
    fn only_the_worst_of_two_is_marked() {
        let mut game = game();
        for (index, deaths) in [(1, 5), (3, 3), (4, 3)] {
            game.teams[0].players[index].stats.deaths = deaths;
        }
        let top = |game: &mut MatchDetails, kills, deaths, assists| {
            let top = &mut game.teams[0].players[0].stats;
            (top.kills, top.deaths, top.assists) = (kills, deaths, assists);
        };
        top(&mut game, 1, 10, 2);
        assert_eq!(found(&game, 0), Some(0), "0.30 против 0.45 у мидера");
        top(&mut game, 0, 10, 0);
        let mid = mid(&mut game);
        (mid.kills, mid.assists) = (0, 0);
        assert_eq!(found(&game, 0), Some(MID), "KDA равны, у мидера на смерть больше");
    }

    #[test]
    fn ranked_five_is_rated_like_solo_and_flex() {
        for queue_id in [420, 440, 710] {
            let game = MatchDetails { queue_id, ..game() };
            assert_eq!(found(&game, 0), Some(MID), "режим {queue_id}");
        }
    }

    #[test]
    fn other_modes_remakes_and_short_games_are_not_rated() {
        let changed = |change: fn(&mut MatchDetails)| {
            let mut game = game();
            change(&mut game);
            found(&game, 0)
        };
        assert_eq!(changed(|g| g.queue_id = 450), None, "ARAM");
        assert_eq!(changed(|g| g.queue_id = 1700), None, "Арена");
        assert_eq!(changed(|g| g.remake = true), None, "ремейк");
        assert_eq!(changed(|g| g.duration_secs = 900), Some(MID), "ровно 15 минут");
        assert_eq!(changed(|g| g.duration_secs = 899), None, "короче 15 минут");
        assert_eq!(changed(|g| g.teams[1].win = false), None, "победитель неизвестен");
        assert_eq!(changed(|g| drop(g.teams[0].players.pop())), None, "записаны не все игроки");
        assert_eq!(changed(|g| drop(g.teams.pop())), None, "записана одна команда");
    }

    /// Линию сравниваем, только если на позиции ровно по одному игроку.
    #[test]
    fn lane_gold_needs_a_known_opponent() {
        let lane = |game: &MatchDetails| reasons(game).iter().any(|r| r.contains("по линии"));
        let mut unknown = game();
        mid(&mut unknown).position.clear();
        let mut two_allies = game();
        two_allies.teams[0].players[0].stats.position = "middle".into();
        let mut two_rivals = game();
        two_rivals.teams[1].players[0].stats.position = "middle".into();
        let mut close = game();
        mid(&mut close).gold = 11_901;
        assert!(lane(&game()));
        for (game, why) in [
            (unknown, "позиция неизвестна"),
            (two_allies, "двое своих"),
            (two_rivals, "двое соперников"),
            (close, "отстал меньше чем на 1000"),
        ] {
            assert!(!lane(&game), "{why}");
        }
    }

    #[test]
    fn deaths_are_described_truthfully() {
        // Столько же смертей у соперника — уже не «в игре», у союзника — и не «в команде».
        let mut game = game();
        game.teams[1].players[0].stats.deaths = 11;
        assert_eq!(reasons(&game)[0], "11 смертей — больше всех в команде, у остальных в среднем 6.5");
        let jungle = &mut game.teams[0].players[1].stats;
        (jungle.kills, jungle.deaths) = (12, 11);
        for index in [0, 3, 4] {
            game.teams[0].players[index].stats.deaths = 5;
        }
        assert_eq!(reasons(&game)[0], "11 смертей, у остальных в среднем 6.5");

        let counts = [8, 11, 14, 21, 22, 25].map(deaths_count);
        assert_eq!(counts, ["8 смертей", "11 смертей", "14 смертей", "21 смерть", "22 смерти", "25 смертей"]);
    }
}
